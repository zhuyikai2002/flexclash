//! FlexClash backend library crate.
//!
//! Wires plugins, managed state and `#[tauri::command]` handlers.
//! Mobile entry point is delegated to `main.rs`.

pub mod bindings;
mod commands;
pub mod config;
pub mod core;
pub mod error;
pub mod events;
pub mod proxy;
pub mod store;
pub mod tray;

// `commands` is private (the IPC surface is exposed through the specta
// registry, not through the module tree), but the head-less geo-data smoke
// harness needs exactly one function from it. Re-exported only when that
// harness is being built, so ordinary builds see no extra public surface.
#[cfg(feature = "geodata-smoke")]
pub use commands::geodata::run_refresh;

use crate::commands::updater::PendingUpdate;
use crate::core::shutdown::{CloseBehaviorState, ExitFlag};
use crate::core::sidecar::SidecarHandle;
use crate::core::speedtest::SpeedTestRegistry;
use crate::core::startup::{self, SilentFlag};
use crate::core::tun::TunManager;
use crate::store::queries::HistoryDb;
use std::sync::Arc;
use tauri::Manager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Release builds use `panic = "abort"`, so a panic tears the process down
    // without unwinding: no `Drop`, no `RunEvent`, no close hook. Without this
    // the `ProxyEnable=1` the user's session wrote survives, and the next boot
    // comes up pointing every WinINET client at a port nobody serves — i.e.
    // "开机会断网". The hook is the only code that still gets to run.
    std::panic::set_hook(Box::new(|info| {
        eprintln!("[panic] {info}");
        crate::core::selfheal::release_on_panic();
    }));

    // Parse silent flag *before* the Tauri builder so the managed state
    // is correct on first read from any setup hook.
    let silent = startup::parse_silent_flag();
    let silent_flag = SilentFlag::default();
    silent_flag.set(silent);

    // The renderer-facing IPC surface — every command and every type that
    // crosses the boundary — is declared once, in `bindings`. The dispatcher
    // below is built from that same list, so registering a command and typing
    // it are the same act and cannot drift apart. See `bindings.rs` for why
    // this is not done with `tauri::generate_handler!` plus a parallel
    // `collect_commands!`.
    let builder = crate::bindings::builder();
    // Take the owned dispatcher out *before* `setup` below takes `builder`:
    // `setup` must keep the builder to call `mount_events`, and
    // `invoke_handler()` only borrows `self` for the duration of the call while
    // returning a `'static` closure, so the two usages never overlap.
    let invoke_handler = builder.invoke_handler();

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        // fs / http / process are deliberately absent: neither the frontend
        // nor `src/` calls them, and each registered plugin widens the IPC
        // surface. `shell` (sidecar), `dialog`, `autostart` and
        // `clipboard-manager` are still in use.
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            // `tauri-plugin-autostart` requires a launcher for init. We use
            // MacosLauncher::LaunchAgent as the generic default; on Windows
            // the plugin ignores it and writes the registry entry instead.
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--silent"]),
        ))
        // Only one FlexClash may run at a time. Two instances would fight
        // over the reserved inbound port (7897) and both try to own the
        // system proxy, which the user experiences as "the kernel keeps
        // crashing". A second launch now hands its argv to the running
        // instance and exits.
        //
        // The callback runs *inside the already-running process* and receives
        // the **second** instance's argv. That distinction matters: a
        // `--silent` launch is the autostart hook, which explicitly did not
        // ask for a window, so it must not yank one open. A normal launch
        // means the user clicked something and expects the window back.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            if argv.iter().any(|a| a == "--silent") {
                return;
            }
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.show();
                let _ = win.unminimize();
                let _ = win.set_focus();
                // A second launch means somebody wants to *see* the app: the
                // UI-only event stream has to resume, and the state watcher is
                // nudged so the first frame back is not a stale snapshot.
                crate::core::renderer_gate::set_visible(true);
            }
        }))
        .manage(SidecarHandle::new())
        .manage(ExitFlag::default())
        .manage(CloseBehaviorState::default())
        .manage(silent_flag)
        .manage(TunManager::new())
        // `Arc` (not the bare struct) so the spawned probe pool can own a
        // handle to the run registry instead of borrowing `State<'_, _>`
        // across a `'static` future.
        .manage(Arc::new(SpeedTestRegistry::new()))
        // Verified update bytes parked between download and install.
        .manage(PendingUpdate::default())
        .setup(move |app| {
            // Install the event registry first. Every typed `emit`/`listen`
            // resolves its wire name through it, and both the kernel ingest
            // task and the sidecar's config-refresh path emit typed events from
            // here on — emitting before this runs would panic on a name lookup.
            builder.mount_events(app);

            // Controller authentication comes before anything that can write a
            // config or dial 127.0.0.1:9091. A failure here must not brick the
            // app: the fallback is a session-only secret, which is still
            // strictly better than today's empty `secret:`.
            if let Err(e) = crate::core::controller_auth::init(app.handle()) {
                eprintln!("[startup] controller auth init failed: {e}");
            }

            // The system-proxy snapshot must be reachable before
            // `reconcile_at_boot` runs: that is the code path which restores a
            // corporate proxy after an unclean exit. A missing data dir only
            // downgrades restore to "turn the proxy off", so it is non-fatal.
            match app.path().app_local_data_dir() {
                Ok(dir) => crate::proxy::init_snapshot_store(&dir),
                Err(e) => eprintln!("[startup] proxy snapshot dir unavailable: {e}"),
            }

            // macOS 26 Liquid Glass. Must run before the first paint, and on
            // the main thread (which `setup` is), because the library inserts
            // an NSGlassEffectView into the window's view hierarchy.
            //
            // Deliberately first and non-fatal: a missing material is a
            // cosmetic regression, so it must never stop the rest of startup
            // (event registry, kernel supervisor, geo scheduler) from running.
            let glass = crate::core::glass::install(app.handle());
            eprintln!("[startup] {}", glass.describe());

            let handle = app.handle().clone();
            crate::core::shutdown::install(&handle);
            // M9: hand the AppHandle to the elevate module so the
            // TUN manager can resolve the mihomo work dir at any time.
            crate::core::elevate::install(handle.clone());

            // Boot reconciliation, before anything else can read OS state.
            //
            // Two pieces of persistent state can outlive this process (a crash,
            // a `taskkill`, or Windows logging off skips every exit hook):
            //   * `ProxyEnable=1` pointing at a loopback port nobody serves —
            //     the machine was offline from boot until the user opened us,
            //     and the UI then displayed that stale value as "proxy on";
            //   * a kernel from a previous session still holding 9091, which
            //     makes the TUN health probe answer on behalf of a process we
            //     just killed ("TUN 开着但终端不走代理").
            // Repair both here, so the renderer's very first read is the truth.
            let healed = crate::core::selfheal::reconcile_at_boot(&handle);
            if !healed.notes.is_empty() {
                eprintln!(
                    "[startup] selfheal applied {} repair(s)",
                    healed.notes.len()
                );
            }

            // Phase R3: spawn the once-per-second state broadcaster.
            crate::core::watcher::spawn_state_watcher(
                &handle,
                app.state::<SidecarHandle>().inner().clone(),
            );

            // Phase 2: Rust owns the kernel data plane. One supervisor task
            // dials mihomo's `/traffic` and `/logs` WebSockets, throttles them
            // into the typed `TrafficPayload` / `LogBatch` events, and heals
            // itself across kernel restarts. Must come after `mount_events`
            // above, which installs the registry those emits resolve through.
            crate::core::ingest::spawn(&handle, app.state::<SidecarHandle>().inner().clone());

            // v0.6.x Step 1: the crash supervisor. Owns every restart decision
            // (exponential backoff + circuit breaker) so the kernel's self-healing
            // no longer depends on the renderer staying alive. Also after
            // `mount_events`, since it publishes a typed event.
            crate::core::supervisor::spawn(&handle, app.state::<SidecarHandle>().inner().clone());

            // Step 4: the geo-data refresher. Silent, self-healing, and it
            // waits out startup before its first check. Also after
            // `mount_events`, since it publishes a typed event.
            crate::commands::geodata::spawn_scheduler(&handle);

            // v0.6.x Step 4: the dead-link autopilot. It consumes the anomaly
            // stream `core::ingest` produces and silently reaps connections
            // stuck on a node that keeps failing, so the kernel re-routes
            // without the user touching anything. Managed as state (not passed
            // into `ingest::spawn`) so ingest stays correct even if this is
            // never installed — see `AnomalySink::send`.
            let (anomaly_sink, anomaly_rx) = crate::core::deadlink::AnomalySink::new();
            handle.manage(anomaly_sink);
            crate::core::deadlink::spawn(&handle, anomaly_rx);

            // M10: open the history DB at
            //   %LOCALAPPDATA%\com.flexclash.app\history.db
            // and register it as managed state so the Tauri commands
            // can borrow `State<'_, HistoryDb>`. Then spawn the
            // sampler + pruner background tasks.
            match crate::store::open(&handle) {
                Ok(db) => {
                    // Register BEFORE spawning so a `get_traffic_history`
                    // call from the UI finds the state even if the
                    // sampler hasn't written its first row yet.
                    handle.manage(db.clone());
                    match crate::store::spawn_sampler(&handle, db) {
                        Ok(sampler) => {
                            // Managed, not dropped: `reset_application` and the
                            // exit hook have to be able to stop the loop before
                            // the SQLite file is deleted under it.
                            handle.manage(sampler);
                            eprintln!("[startup] history sampler started");
                        }
                        Err(e) => eprintln!("[startup] history sampler spawn failed: {e}"),
                    }
                }
                Err(e) => {
                    // Don't brick the app on a bad path — fall back to
                    // an in-memory DB and log loudly. Data is lost on
                    // restart but the UI still works.
                    eprintln!("[startup] history db open failed: {e}, using in-memory fallback");
                    if let Ok(memdb) = HistoryDb::open_in_memory() {
                        handle.manage(memdb.clone());
                        if let Ok(sampler) = crate::store::spawn_sampler(&handle, memdb) {
                            handle.manage(sampler);
                        }
                    }
                }
            }

            // M7: apply native backdrop (Mica on Win11, Acrylic on Win10).
            #[cfg(target_os = "windows")]
            if let Some(win) = handle.get_webview_window("main") {
                crate::core::startup::apply_native_backdrop(&win);

                // Phase 9.9: 彻底禁用 WebView2 DevTools + 浏览器加速键。
                //
                // `tauri.conf.json` 的 `devtools: false` 只会调用
                // `SetAreDevToolsEnabled(false)`，但 Ctrl+Shift+I / F12 /
                // Ctrl+R / F5 这类浏览器加速键在 WebView2 浏览器进程层
                // 处理，Settings 开关未必拦得住。这里用
                // `AcceleratorKeyPressed` 事件在加速键分发前精确拦截，
                // 同时保留 Ctrl+C/V/A 等编辑快捷键。
                use windows_core::Interface;
                let _ = win.with_webview(|webview| {
                    use webview2_com::AcceleratorKeyPressedEventHandler;
                    use webview2_com::Microsoft::Web::WebView2::Win32::{
                        ICoreWebView2Settings3, COREWEBVIEW2_KEY_EVENT_KIND,
                        COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN,
                        COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN,
                    };
                    let controller = webview.controller();

                    // 1. 引擎层开关（DevTools + 浏览器加速键）。
                    if let Ok(core) = unsafe { controller.CoreWebView2() } {
                        if let Ok(settings) = unsafe { core.Settings() } {
                            let _ = unsafe { settings.SetAreDevToolsEnabled(false) };
                            if let Ok(settings3) = settings.cast::<ICoreWebView2Settings3>() {
                                let _ =
                                    unsafe { settings3.SetAreBrowserAcceleratorKeysEnabled(false) };
                            }
                        }
                    }

                    // 2. 最终防线：AcceleratorKeyPressed 精确拦截。
                    let handler =
                        AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                            let Some(args) = args else { return Ok(()) };
                            let mut kind = COREWEBVIEW2_KEY_EVENT_KIND(0);
                            unsafe {
                                args.KeyEventKind(&mut kind)?;
                            }
                            // 只处理按下事件，忽略抬起/重复。
                            if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                                && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN
                            {
                                return Ok(());
                            }
                            let mut vk: u32 = 0;
                            unsafe {
                                args.VirtualKey(&mut vk)?;
                            }

                            // 修饰键状态（Ctrl = 0x11, Shift = 0x10）。
                            use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
                            // GetKeyState 返回 i16，最高位（0x8000）置位表示按下，
                            // 对 i16 而言即负数。
                            let ctrl = unsafe { GetKeyState(0x11) } < 0;
                            let shift = unsafe { GetKeyState(0x10) } < 0;

                            let block = match vk {
                                // F12 (DevTools) / F5 (reload)：无条件拦截。
                                0x7B | 0x74 => true,
                                // I / J：Ctrl+Shift+I/J (DevTools) 或 Ctrl+I/J。
                                0x49 | 0x4A => ctrl,
                                // R / U / P：Ctrl+R / Ctrl+U / Ctrl+P。
                                0x52 | 0x55 | 0x50 => ctrl,
                                // C：仅拦截 Ctrl+Shift+C (DevTools inspect)，
                                // 保留 Ctrl+C (复制)。
                                0x43 => ctrl && shift,
                                _ => false,
                            };
                            if block {
                                unsafe {
                                    args.SetHandled(true)?;
                                }
                            }
                            Ok(())
                        }));
                    let mut token: i64 = 0;
                    if unsafe { controller.add_AcceleratorKeyPressed(&handler, &mut token) }.is_ok()
                    {
                        eprintln!("[startup] WebView2 DevTools + accelerator keys hard-blocked");
                    }
                });

                // UIPI: relax drag-and-drop / OLE data-transfer message
                // filters on the top-level HWND so that a non-elevated
                // Explorer (which is the common case for end users) can
                // still drop files onto us when we are running elevated
                // (TUN mode / dev as admin).  This is a no-op when the
                // process integrity level is already the same as the
                // source.
                if let Ok(hwnd) = win.hwnd() {
                    crate::core::uipi::relax_drag_drop_for_window(hwnd.0 as isize);
                }
            }

            // Silent boot: keep the window hidden, only the tray is visible.
            //
            // Deliberately outside the Windows block above: the autostart entry
            // launches with `--silent` on every platform, and a login-time
            // launch that pops a window is a bug, not a nicety. This only works
            // because the tray is now installed on macOS too — otherwise a
            // silent start there would leave the user with no UI at all.
            if silent {
                if let Some(win) = handle.get_webview_window("main") {
                    eprintln!("[startup] --silent detected, hiding main window");
                    let _ = win.hide();
                }
                // Autostart at login is the canonical "nobody is looking"
                // case: from the very first frame, UI-only emits are skipped.
                crate::core::renderer_gate::set_visible(false);
            }

            // M7/M9: defensive route sweep. `sweep_residual_routes` refuses to
            // run while a kernel still serves the controller port (see its
            // docs) — by this point `reconcile_at_boot` has already reclaimed
            // any leftover one, so a clean boot really is clean.
            let sweep = crate::core::startup::sweep_residual_routes();
            if !sweep.ok {
                eprintln!("[startup] route sweep reported failure (ok=false)");
            }

            // A failure here is logged, not fatal: a visible main window still
            // works, and the tray is load-bearing only once that window is
            // hidden.
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            {
                let handle = app.handle();
                // Logged to stderr, not only to the renderer's kernel log: on
                // macOS the tray is the app's only remaining surface once the
                // window is hidden, so "did it install?" has to be answerable
                // from a terminal.
                match crate::tray::install(handle) {
                    Ok(()) => eprintln!("[startup] tray installed"),
                    Err(e) => eprintln!("[startup] tray install failed: {e}"),
                }
            }
            Ok(())
        })
        .invoke_handler(invoke_handler)
        .build(tauri::generate_context!())
        .expect("error while building FlexClash")
        // Every exit path funnels through one release routine. `ExitRequested`
        // covers "last window really closed"; `Exit` covers a runtime-initiated
        // teardown. Both are idempotent, and together with the window-close hook,
        // the Windows session-end subclass and the panic hook they close every
        // way this process can stop leaving the system proxy enabled.
        .run(|handle, event| match event {
            tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit => {
                crate::core::selfheal::release_on_exit(handle);
            }
            _ => {}
        });
}
