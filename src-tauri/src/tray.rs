// ============================================================================
// tray.rs — System tray integration (Tauri 2.x).
//
// Provides:
//   - A right-click context menu:
//       * Show / hide main window
//       * Toggle system proxy (check menu item, reflects current state)
//       * Quit (triggers the same CloseRequested path so shutdown runs)
//   - Left-click: toggle window visibility (hide-to-tray UX).
//   - DYNAMIC ICON: the tray icon swaps between `tray-active.png`
//     (neon cat) and `tray-idle.png` (graphite cat) depending on
//     whether the system proxy AND/OR TUN mode is currently active.
//     Tooltip text updates to match.
//
// State coordination:
//   The proxy check state is updated in two places:
//     1. When the proxy is toggled from the tray menu (immediate).
//     2. When the user toggles from the dashboard (via the
//        `SYSTEM_PROXY_CHANGED` event we emit in `commands::proxy`).
//   The single source of truth is the registry; both code paths emit
//   `SYSTEM_PROXY_CHANGED` so listeners re-read the registry and
//   update UI.
//   The tray icon also subscribes to `TUN_STATE_CHANGED` so a TUN
//   flip swaps the icon on its own.
//
// PLATFORM DIFFERENCES (Windows vs macOS) — the two are not the same UX:
//
//   * Icon. Windows gets the coloured cat (`tray-{active,idle}.png`).
//     macOS gets *template* images (`tray-mac-{active,idle}.png`): AppKit
//     masks the bitmap by alpha and tints it for the light/dark menu bar, so
//     colour is discarded and only the silhouette survives. That is why the
//     macOS pair is drawn as solid-vs-outline — shape, not colour, carries
//     the state (see the SVG headers).
//   * Left click. On Windows it toggles the window; on macOS the status item
//     opens the menu instead. Menu-bar items that swallow the click and hide
//     the window feel broken, so `show_menu_on_left_click(true)` is macOS-only
//     and `handle_tray_event` deliberately ignores left clicks there.
// ============================================================================

// Tray is mounted on Windows and macOS only (see lib.rs setup). On any other
// target the whole module is dead code — silence the lints instead of
// cfg-gating every item.
#![cfg_attr(
    not(any(target_os = "windows", target_os = "macos")),
    allow(dead_code, unused_imports)
)]

use std::sync::Arc;
use std::sync::Mutex;

use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder, TrayIconEvent};
// Only Windows has a left-click that we handle ourselves; gating the import
// keeps `-D warnings` green on macOS builds.
#[cfg(target_os = "windows")]
use tauri::tray::{MouseButton, MouseButtonState};
use tauri::{AppHandle, Emitter, Listener, Manager, Runtime, Wry};

use crate::core::shutdown::ExitFlag;
use crate::error::AppError;
use crate::events::{KERNEL_LOG, SYSTEM_PROXY_CHANGED, TUN_STATE_CHANGED};
use crate::proxy;

const ID_SHOW: &str = "tray_show";
const ID_TOGGLE: &str = "tray_toggle_proxy";
const ID_QUIT: &str = "tray_quit";

// --- Menu copy -----------------------------------------------------------
// The tray menu is built by Rust, so it cannot read the renderer's i18n
// bundle — but it must not contradict the UI's language either. Both locales
// live here and the renderer tells us which one is active (see
// `set_tray_language`), which mutates the existing items instead of
// rebuilding the menu.
//
// Anything not `en*` falls back to Chinese, matching the i18n default.
struct TrayStrings {
    show: &'static str,
    proxy: &'static str,
    quit: &'static str,
}

const STRINGS_ZH: TrayStrings = TrayStrings {
    show: "显示 / 隐藏面板",
    proxy: "系统代理",
    quit: "退出 FlexClash",
};

const STRINGS_EN: TrayStrings = TrayStrings {
    show: "Show / hide panel",
    proxy: "System proxy",
    quit: "Quit FlexClash",
};

fn strings_for(lang: &str) -> &'static TrayStrings {
    if lang.eq_ignore_ascii_case("en-US") || lang.eq_ignore_ascii_case("en") {
        &STRINGS_EN
    } else {
        &STRINGS_ZH
    }
}

// --- Icons (embedded at compile time so the bundle doesn't depend on
//     the working directory of the launcher).  Generated from
//     src-tauri/icons/tray-*.svg via `node tools/svg-to-png.cjs`
//     (uses @resvg/resvg-js).
//
//     Two *families*, not two files: Windows wants a coloured 32 px bitmap,
//     macOS wants a 64 px template (alpha-only, tinted by AppKit, drawn at
//     18 pt). Only the pair matching the build target is compiled in.
// -------------------------------------------------------------------------
#[cfg(target_os = "windows")]
const ICON_ON_PNG: &[u8] = include_bytes!("../icons/tray-active.png");
#[cfg(target_os = "windows")]
const ICON_OFF_PNG: &[u8] = include_bytes!("../icons/tray-idle.png");

#[cfg(target_os = "macos")]
const ICON_ON_PNG: &[u8] = include_bytes!("../icons/tray-mac-active.png");
#[cfg(target_os = "macos")]
const ICON_OFF_PNG: &[u8] = include_bytes!("../icons/tray-mac-idle.png");

const TOOLTIP_ACTIVE: &str = "FlexClash - 代理已连接";
const TOOLTIP_IDLE: &str = "FlexClash - 直连模式";

/// Container for handles the tray code needs to access from event
/// callbacks. Tray APIs only exist on the desktop Wry runtime, so the
/// concrete type is fixed here (the tray ships on Windows and macOS).
#[derive(Default)]
pub struct TrayHandles {
    pub toggle_item: Arc<Mutex<Option<CheckMenuItem<Wry>>>>,
    pub show_item: Arc<Mutex<Option<MenuItem<Wry>>>>,
    /// Kept alongside the others so `set_tray_language` can re-label every
    /// item when the renderer switches locale.
    pub quit_item: Arc<Mutex<Option<MenuItem<Wry>>>>,
    /// The TrayIcon itself, so we can call `set_icon` / `set_tooltip`
    /// at runtime. Built once in `install()` and stashed here.
    pub tray_icon: Arc<Mutex<Option<TrayIcon<Wry>>>>,
}

impl TrayHandles {
    /// Kept for API consistency with the rest of the codebase
    /// (`TunManager::new()`, `SidecarHandle::new()`, ...).
    pub fn new() -> Self {
        Self::default()
    }
}

// ============================================================================
// update_tray_icon — public sync helper, called from every state-change
// site.  Decision matrix:
//
//     proxy enabled?   TUN On?   icon
//     ----------------------------------
//     false            false     idle
//     true             false     active
//     false            true      active
//     true             true      active
//
// We re-load both icons from the embedded bytes every time, which is
// cheap (the bytes are already in .rodata) and means we never need to
// worry about handle / path lifetimes.
//
// On unsupported targets this is a no-op (the tray is only installed on
// Windows/macOS) so commands can call it unconditionally.
// ============================================================================
#[cfg(any(target_os = "windows", target_os = "macos"))]
pub fn update_tray_icon<R: Runtime>(app: &AppHandle<R>) -> Result<(), AppError> {
    update_tray_icon_impl(app)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub fn update_tray_icon<R: Runtime>(app: &AppHandle<R>) -> Result<(), AppError> {
    let _ = app;
    Ok(())
}

/// Is traffic actually flowing through us right now?
///
/// Both "system proxy" and "TUN" route traffic to the kernel, so either one
/// makes the tray read as connected. The kernel alone does not: it can be
/// started long before either path is switched on, and showing a "connected"
/// icon then would be a lie about the user's traffic.
#[cfg(any(target_os = "windows", target_os = "macos"))]
fn is_active<R: Runtime>(app: &AppHandle<R>) -> bool {
    let proxy_on = proxy::query_system_proxy_status()
        .map(|s| s.enabled)
        .unwrap_or(false);
    let tun_on = app
        .try_state::<crate::core::tun::TunManager>()
        .map(|m| m.snapshot().state == crate::core::tun::TunState::On)
        .unwrap_or(false);
    proxy_on || tun_on
}

/// `(bitmap, tooltip)` for a given connection state, in the flavour the
/// current platform expects. See the ICON_*_PNG notes above for why these
/// are not the same files.
#[cfg(any(target_os = "windows", target_os = "macos"))]
fn icon_for(active: bool) -> (&'static [u8], &'static str) {
    if active {
        (ICON_ON_PNG, TOOLTIP_ACTIVE)
    } else {
        (ICON_OFF_PNG, TOOLTIP_IDLE)
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn update_tray_icon_impl<R: Runtime>(app: &AppHandle<R>) -> Result<(), AppError> {
    let (png, tooltip) = icon_for(is_active(app));

    let handles = app
        .try_state::<TrayHandles>()
        .ok_or_else(|| AppError::Tray("TrayHandles not managed".into()))?;
    let icon: Image<'_> =
        Image::from_bytes(png).map_err(|e| AppError::Tray(format!("decode tray png: {e}")))?;

    let g = handles.tray_icon.lock().expect("tray handles poisoned");
    if let Some(tray) = g.as_ref() {
        // macOS: the template flag and the bitmap must be applied in ONE call.
        // `set_icon` followed by `set_icon_as_template` re-draws the status
        // item twice and flashes the untinted (black-on-black) silhouette.
        // Windows: plain `set_icon`, there is no template concept.
        apply_icon(tray, icon, tooltip)?;
    }
    Ok(())
}

/// Apply `icon` to `tray`, marking it as a template image on macOS.
#[cfg(any(target_os = "windows", target_os = "macos"))]
fn apply_icon(tray: &TrayIcon<Wry>, icon: Image<'_>, tooltip: &str) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    {
        tray.set_icon_with_as_template(Some(icon), true)
            .map_err(|e| AppError::Tray(format!("set tray icon: {e}")))?;
    }
    #[cfg(target_os = "windows")]
    {
        tray.set_icon(Some(icon))
            .map_err(|e| AppError::Tray(format!("set tray icon: {e}")))?;
    }
    // Keep the tooltip on both platforms: Windows renders it above the tray
    // icon, and on macOS `tray-icon` maps it onto `NSView.toolTip`, which
    // AppKit shows on hover. It is the only place the connection state is
    // spelled out in words rather than as a silhouette.
    tray.set_tooltip(Some(tooltip))
        .map_err(|e| AppError::Tray(format!("set tray tooltip: {e}")))?;
    Ok(())
}

/// Re-label the tray menu for `lang`.
///
/// Called when the renderer switches locale (and once at cold start). The
/// items are mutated in place rather than rebuilt, so the menu keeps its
/// identity — and, more importantly, its check state — across a switch.
///
/// A no-op off Windows/macOS, where the tray is never installed, so commands
/// can call it unconditionally.
pub fn set_tray_language<R: Runtime>(app: &AppHandle<R>, lang: &str) -> Result<(), AppError> {
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (app, lang);
        Ok(())
    }
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        set_tray_language_impl(app, lang)
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn set_tray_language_impl<R: Runtime>(app: &AppHandle<R>, lang: &str) -> Result<(), AppError> {
    let s = strings_for(lang);
    let handles = app
        .try_state::<TrayHandles>()
        .ok_or_else(|| AppError::Tray("TrayHandles not managed".into()))?;

    if let Some(item) = handles
        .show_item
        .lock()
        .expect("tray handles poisoned")
        .as_ref()
    {
        item.set_text(s.show)
            .map_err(|e| AppError::Tray(format!("set show label: {e}")))?;
    }
    if let Some(item) = handles
        .toggle_item
        .lock()
        .expect("tray handles poisoned")
        .as_ref()
    {
        item.set_text(s.proxy)
            .map_err(|e| AppError::Tray(format!("set proxy label: {e}")))?;
    }
    if let Some(item) = handles
        .quit_item
        .lock()
        .expect("tray handles poisoned")
        .as_ref()
    {
        item.set_text(s.quit)
            .map_err(|e| AppError::Tray(format!("set quit label: {e}")))?;
    }
    Ok(())
}

/// Build and install the tray icon + context menu.
#[cfg(any(target_os = "windows", target_os = "macos"))]
pub fn install(app: &AppHandle<Wry>) -> Result<(), AppError> {
    install_impl(app)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub fn install<R: tauri::Runtime>(_app: &AppHandle<R>) -> Result<(), AppError> {
    Ok(())
}

// Only the two desktop platforms have a tray, and this function calls
// `icon_for` / `is_active`, which are gated to exactly those two. Without this
// attribute the Linux build fails to *resolve* them (`E0425: cannot find
// function is_active`) — `allow(dead_code)` at the module top cannot help,
// because this is not a lint but a name-resolution error.
#[cfg(any(target_os = "windows", target_os = "macos"))]
fn install_impl(app: &AppHandle<Wry>) -> Result<(), AppError> {
    // Build the menu. The tray exists before the renderer has told us its
    // locale, so it starts in the i18n default (zh-CN); the renderer then
    // calls `set_tray_language` at cold start and on every switch.
    let s = strings_for("zh-CN");

    let show_item = MenuItem::with_id(app, ID_SHOW, s.show, true, None::<&str>)
        .map_err(|e| AppError::Tray(format!("build show item: {e}")))?;

    // Initial proxy state from registry.
    let initial_checked = proxy::query_system_proxy_status()
        .map(|s| s.enabled)
        .unwrap_or(false);
    let toggle_item =
        CheckMenuItem::with_id(app, ID_TOGGLE, s.proxy, true, initial_checked, None::<&str>)
            .map_err(|e| AppError::Tray(format!("build toggle item: {e}")))?;

    let quit_item = MenuItem::with_id(app, ID_QUIT, s.quit, true, None::<&str>)
        .map_err(|e| AppError::Tray(format!("build quit item: {e}")))?;

    let sep = PredefinedMenuItem::separator(app)
        .map_err(|e| AppError::Tray(format!("build separator: {e}")))?;

    let menu = Menu::with_items(app, &[&show_item, &sep, &toggle_item, &sep, &quit_item])
        .map_err(|e| AppError::Tray(format!("build menu: {e}")))?;

    // Stash handles so we can update the check state later.
    let handles = TrayHandles::new();
    {
        let mut g = handles.toggle_item.lock().expect("tray handles poisoned");
        *g = Some(toggle_item.clone());
    }
    {
        let mut g = handles.show_item.lock().expect("tray handles poisoned");
        *g = Some(show_item.clone());
    }
    {
        let mut g = handles.quit_item.lock().expect("tray handles poisoned");
        *g = Some(quit_item.clone());
    }
    app.manage(handles);

    // Build the icon from the *current* state rather than the bundle icon:
    // seeding with `default_window_icon()` shows the full-colour app icon for
    // one frame and, on macOS, a 512 px colour image in the menu bar, which is
    // both wrong-looking and expensive to tint. `update_tray_icon` below then
    // re-applies the same state, so this is purely the first paint.
    let (initial_png, initial_tooltip) = icon_for(is_active(app));
    let initial_icon = Image::from_bytes(initial_png)
        .map_err(|e| AppError::Tray(format!("decode initial tray png: {e}")))?;

    let builder = TrayIconBuilder::with_id("main")
        .tooltip(initial_tooltip)
        .icon(initial_icon)
        .menu(&menu)
        .on_menu_event(|app, event: MenuEvent| {
            handle_menu_event(app, event);
        })
        .on_tray_icon_event(|tray, event| {
            handle_tray_event(tray.app_handle().clone(), event);
        });

    // macOS: template image (AppKit tints it for the menu bar) and the menu
    // opens on left click, which is what a status item is expected to do.
    // Windows: coloured bitmap, and left click toggles the window while the
    // menu stays on right click.
    #[cfg(target_os = "macos")]
    let builder = builder.icon_as_template(true).show_menu_on_left_click(true);
    #[cfg(target_os = "windows")]
    let builder = builder.show_menu_on_left_click(false);

    let tray = builder
        .build(app)
        .map_err(|e| AppError::Tray(format!("build tray icon: {e}")))?;

    // Stash the TrayIcon handle so update_tray_icon can mutate it.
    {
        let state = app.state::<TrayHandles>();
        let mut g = state.tray_icon.lock().expect("tray handles poisoned");
        *g = Some(tray);
    }

    // Subscribe to SYSTEM_PROXY_CHANGED + TUN_STATE_CHANGED so the
    // icon stays in sync with whatever flipped the underlying state.
    subscribe_proxy_state(app);
    subscribe_tun_state(app);

    // First paint: read current state and pick the right icon now.
    if let Err(e) = update_tray_icon(app) {
        let _ = app.emit(
            KERNEL_LOG,
            format!("[tray] initial icon update failed: {e}"),
        );
    }

    let _ = app.emit(KERNEL_LOG, "[tray] installed");
    Ok(())
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn handle_menu_event(app: &AppHandle<Wry>, event: MenuEvent) {
    match event.id().as_ref() {
        ID_SHOW => toggle_window_visibility(app),
        ID_TOGGLE => {
            // Flip the proxy state. We do NOT pre-flip the menu item —
            // we wait for the `SYSTEM_PROXY_CHANGED` event to echo the
            // new state back. This keeps the menu and the registry in
            // sync via a single source of truth.
            //
            // The port is the reserved mixed-port, the same value the renderer
            // passes and the same one mihomo is launched with — never a magic
            // literal here, or a tuned build would silently point the OS at a
            // port nothing listens on.
            let port = crate::config::profile::RESERVED_MIXED_PORT;
            let currently_on = proxy::query_system_proxy_status()
                .map(|s| s.enabled)
                .unwrap_or(false);
            let r = if currently_on {
                proxy::disable_system_proxy()
            } else {
                proxy::set_system_proxy(port)
            };
            if let Err(e) = r {
                let _ = app.emit(KERNEL_LOG, format!("[tray] proxy toggle failed: {e}"));
                return;
            }
            let new_state = !currently_on;
            let _ = app.emit(
                SYSTEM_PROXY_CHANGED,
                serde_json::json!({
                    "enabled": new_state,
                    "port": if new_state { Some(port) } else { None },
                    "source": "tray",
                }),
            );
        }
        ID_QUIT => {
            // Real exit. This does NOT go through `Window::close()`: on macOS
            // closing the last window leaves the process alive (that is normal
            // Cocoa behaviour), so the cleanup hook would run and the app would
            // keep sitting in the menu bar with no window — the worst of both.
            // Run the teardown directly and then exit, which is deterministic
            // on every platform.
            //
            // `ExitFlag` is still armed first so that a concurrent close event
            // racing this one takes the "real exit" branch instead of hiding
            // the window.
            if let Some(flag) = app.try_state::<ExitFlag>() {
                flag.request();
            }
            crate::core::shutdown::perform_exit(app);
            app.exit(0);
        }
        _ => {}
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn handle_tray_event(app: AppHandle<Wry>, event: TrayIconEvent) {
    // macOS: the status item opens the menu on left click
    // (`show_menu_on_left_click(true)` above), so hiding the window on the same
    // gesture would fight the menu that just appeared. The "显示 / 隐藏面板"
    // item covers that action instead.
    #[cfg(target_os = "macos")]
    let _ = app;

    if let TrayIconEvent::Click {
        button,
        button_state,
        ..
    } = event
    {
        #[cfg(target_os = "windows")]
        if button == MouseButton::Left && button_state == MouseButtonState::Up {
            toggle_window_visibility(&app);
        }
        #[cfg(target_os = "macos")]
        {
            let _ = (button, button_state);
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn toggle_window_visibility(app: &AppHandle<Wry>) {
    if let Some(win) = app.get_webview_window("main") {
        if win.is_visible().unwrap_or(false) {
            let _ = win.hide();
            // Stop paying for UI-only events while nobody is looking. The
            // kernel, proxy, TUN and the history sampler keep running.
            crate::core::renderer_gate::set_visible(false);
        } else {
            let _ = win.show();
            let _ = win.set_focus();
            let _ = win.unminimize();
            crate::core::renderer_gate::set_visible(true);
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn subscribe_proxy_state(app: &AppHandle<Wry>) {
    let app_for_task = app.clone();
    tauri::async_runtime::spawn(async move {
        let app_for_cb = app_for_task.clone();
        let _ = app_for_task.listen_any(SYSTEM_PROXY_CHANGED, move |event| {
            #[derive(serde::Deserialize)]
            struct P {
                enabled: bool,
            }
            if let Ok(p) = serde_json::from_str::<P>(event.payload()) {
                if let Some(state) = app_for_cb.try_state::<TrayHandles>() {
                    if let Some(item) = state.toggle_item.lock().expect("poisoned").as_ref() {
                        let _ = item.set_checked(p.enabled);
                    }
                }
                // Swap the icon / tooltip.
                if let Err(e) = update_tray_icon(&app_for_cb) {
                    let _ = app_for_cb.emit(
                        KERNEL_LOG,
                        format!("[tray] icon update on proxy change failed: {e}"),
                    );
                }
            }
        });
    });
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn subscribe_tun_state(app: &AppHandle<Wry>) {
    let app_for_task = app.clone();
    tauri::async_runtime::spawn(async move {
        let app_for_cb = app_for_task.clone();
        let _ = app_for_task.listen_any(TUN_STATE_CHANGED, move |_event| {
            // The payload is the full TunStatus; we don't need to parse
            // it because `update_tray_icon` re-reads the canonical state
            // from the TunManager. Just re-paint the icon.
            if let Err(e) = update_tray_icon(&app_for_cb) {
                let _ = app_for_cb.emit(
                    KERNEL_LOG,
                    format!("[tray] icon update on tun change failed: {e}"),
                );
            }
        });
    });
}

// ============================================================================
// Icon assets are generated artifacts (`node tools/svg-to-png.cjs`), and their
// failure mode is silent: re-render with the wrong settings and the tray ships
// a solid square, an invisible glyph, or two states that look identical. There
// is no compile error for "wrong pixels", so assert the properties each
// platform's renderer actually depends on.
//
// Coordinates below are in the SVG's 32x32 viewBox, scaled to the bitmap.
// ============================================================================
#[cfg(all(test, any(target_os = "windows", target_os = "macos")))]
mod tests {
    use super::*;

    /// Decode without holding the caller to a lifetime: `from_bytes` copies the
    /// pixels into an owned buffer.
    fn decode(png: &'static [u8]) -> Image<'static> {
        Image::from_bytes(png).expect("embedded tray png must decode")
    }

    // Only the macOS shape test samples individual pixels; on Windows the
    // size and bitmap-identity tests are enough, so these would be dead code
    // there (and `-D warnings` turns that into a build failure).
    #[cfg(target_os = "macos")]
    fn alpha_at(img: &Image<'_>, x: u32, y: u32) -> u8 {
        let idx = ((y * img.width() + x) * 4 + 3) as usize;
        img.rgba()[idx]
    }

    /// Scale a viewBox coordinate to the bitmap.
    #[cfg(target_os = "macos")]
    fn vb(img: &Image<'_>, v: u32) -> u32 {
        v * img.width() / 32
    }

    #[test]
    fn embedded_icons_are_the_size_the_platform_draws() {
        // Windows: 32 px bitmap, drawn 1:1. macOS: 64 px template, scaled by
        // tray-icon to an 18 pt status item (36 px at 2x).
        let expected = if cfg!(target_os = "macos") { 64 } else { 32 };
        for png in [ICON_ON_PNG, ICON_OFF_PNG] {
            let img = decode(png);
            assert_eq!(
                (img.width(), img.height()),
                (expected, expected),
                "unexpected icon dimensions"
            );
        }
    }

    #[test]
    fn the_two_states_are_not_the_same_bitmap() {
        // A copy-paste slip here would make "connected" and "disconnected" look
        // identical, which is worse than no icon at all.
        assert_ne!(ICON_ON_PNG, ICON_OFF_PNG);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn template_icons_are_black_on_transparent() {
        // AppKit masks template images by alpha and discards colour, so an
        // opaque icon becomes a solid tile and a fully transparent one becomes
        // nothing at all.
        for png in [ICON_ON_PNG, ICON_OFF_PNG] {
            let img = decode(png);
            let px = img.rgba();
            let n = (img.width() * img.height()) as usize;

            let mut any_clear = false;
            let mut any_solid = false;
            for i in 0..n {
                match px[i * 4 + 3] {
                    0 => any_clear = true,
                    255 => any_solid = true,
                    _ => {}
                }
                if px[i * 4 + 3] > 0 {
                    assert_eq!(
                        (px[i * 4], px[i * 4 + 1], px[i * 4 + 2]),
                        (0, 0, 0),
                        "template images must be pure black; AppKit only reads alpha"
                    );
                }
            }
            assert!(
                any_clear,
                "icon has no transparent pixel: renders a solid tile"
            );
            assert!(any_solid, "icon is fully transparent: renders nothing");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn template_states_differ_by_fill_not_just_shape() {
        // Connected = solid body with the eyes punched out; disconnected =
        // hollow body with solid eyes. Sampling the body centre and one eye
        // pins that relationship, which no colour difference can rescue on a
        // template image.
        let on = decode(ICON_ON_PNG);
        let off = decode(ICON_OFF_PNG);

        // Body centre (16, 18) in viewBox units.
        let (cx, cy) = (vb(&on, 16), vb(&on, 18));
        // Left eye (12, 18).
        let (ex, ey) = (vb(&on, 12), vb(&on, 18));

        assert_eq!(
            alpha_at(&on, cx, cy),
            255,
            "connected icon body must be filled"
        );
        assert_eq!(
            alpha_at(&on, ex, ey),
            0,
            "connected icon must have an eye hole"
        );

        assert_eq!(
            alpha_at(&off, cx, cy),
            0,
            "disconnected icon body must be hollow"
        );
        assert_eq!(
            alpha_at(&off, ex, ey),
            255,
            "disconnected icon must have a solid eye"
        );

        let img_w = off.width();
        assert_eq!(
            img_w,
            on.width(),
            "the two states must be rendered at one size"
        );
    }
}
