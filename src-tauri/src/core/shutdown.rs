// ============================================================================
// core/shutdown.rs — Application-exit coordination.
//
// Background-resident behaviour (M6):
//   - The "X" button on the window MUST NOT terminate the kernel or the
//     user-space proxy settings. Instead the window is hidden and the app
//     keeps running in the system tray so traffic continues to flow.
//   - The only way to *actually* exit is via the tray "Quit" menu item,
//     which sets a global flag and then triggers a second close.
//
// Order of operations on a real exit:
//   1. Restore the Windows system proxy (idempotent, even when the user
//      never enabled it). MUST run *before* the sidecar dies, otherwise
//      the user's browser sees `ERR_PROXY_CONNECTION_FAILED` for ~200ms.
//   2. Kill the mihomo sidecar gracefully.
//   3. `hard_cleanup` (taskkill fallback) for any zombie children.
// ============================================================================

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tauri::{AppHandle, Manager, Runtime, WindowEvent};

use crate::proxy;
use crate::tray;

/// Global flag: when true, the next `CloseRequested` performs a real exit
/// (proxy restore + sidecar kill + drop window). When false, the close is
/// intercepted and the window is hidden (background-resident behaviour).
#[derive(Default, Clone)]
pub struct ExitFlag(pub Arc<AtomicBool>);

impl ExitFlag {
    pub fn request(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn should_exit(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// What the user chose under Settings → General → "On window close".
///
/// `ExitFlag` alone answers "did *this particular* close come from the tray's
/// Quit item?" — it is a one-shot. This is the standing preference instead:
/// when true, *every* window close is a real exit.
///
/// Persistence deliberately lives in the renderer (localStorage), and the
/// renderer pushes the value here on change and again at cold start — the
/// same shape as the autokill runtime override. The default is `false`, which
/// matches the frontend default, so a renderer that never reports keeps the
/// historical hide-to-tray behaviour rather than suddenly exiting.
#[derive(Default, Clone)]
pub struct CloseBehaviorState(pub Arc<AtomicBool>);

impl CloseBehaviorState {
    /// `true` = closing the window exits the app; `false` = hide to tray.
    pub fn set_exit_on_close(&self, exit: bool) {
        self.0.store(exit, Ordering::SeqCst);
    }
    pub fn exit_on_close(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Install window-close hook. Call once from `setup`.
pub fn install<R: Runtime>(app: &AppHandle<R>) {
    install_window_close_hook(app);
}

fn install_window_close_hook<R: Runtime>(app: &AppHandle<R>) {
    let Some(win) = app.get_webview_window("main") else {
        return;
    };
    let app_handle = app.clone();
    win.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            // Two independent reasons to really exit:
            //   * `ExitFlag`  — this close was triggered by the tray's Quit
            //     item (one-shot, set immediately before the close).
            //   * `CloseBehaviorState` — the user asked for "exit" in
            //     Settings, so *any* close is final.
            let want_exit = app_handle
                .try_state::<ExitFlag>()
                .map(|s| s.should_exit())
                .unwrap_or(false)
                || app_handle
                    .try_state::<CloseBehaviorState>()
                    .map(|s| s.exit_on_close())
                    .unwrap_or(false);

            if !want_exit {
                // User clicked "X" (or system forced close). Stay alive in
                // the tray instead of tearing the app down. This keeps the
                // proxy up, the kernel running, and lets the user reopen
                // the window with one tray click.
                eprintln!("[shutdown] CloseRequested intercepted -> hide to tray");
                api.prevent_close();
                if let Some(w) = app_handle.get_webview_window("main") {
                    let _ = w.hide();
                }
                // Hidden window = no consumer for traffic logs / live rates.
                // The proxy service, kernel, TUN and sampler stay up.
                crate::core::renderer_gate::set_visible(false);
                return;
            }

            // Real exit path.
            eprintln!("[shutdown] CloseRequested (real exit) — running cleanup");

            // Release everything this process owns, in one place, so the close
            // hook, the Tauri `RunEvent` handler and the Windows session-end
            // hook can never disagree about what "exit" means: system proxy
            // restored first (before the kernel dies, so no WinINET consumer
            // ever sees a proxy on a closed port), then the elevated TUN kernel
            // retired, then the sidecar killed and hard-cleaned up. Idempotent
            // and bounded, so running it twice is harmless.
            perform_exit(&app_handle);
        }
    });
}

/// Everything a real exit has to do, in order.
///
/// Public because the tray's Quit item runs it directly instead of going
/// through `Window::close()`: on macOS closing the last window does not quit
/// the process, so relying on the close hook would leave a headless app in the
/// menu bar. Both callers end up here, so the ordering below only has to be
/// right once.
///
/// The ordering itself lives in `selfheal::release_on_exit` (proxy restore →
/// retire the elevated TUN kernel → sidecar kill → hard cleanup), shared with
/// the Tauri `RunEvent::Exit` handler. Duplicating the sequence here is what
/// previously let the two paths drift apart: an elevated kernel retired only on
/// one of them keeps 9091/7897 forever.
pub fn perform_exit<R: Runtime>(app: &AppHandle<R>) {
    crate::core::selfheal::release_on_exit(app);

    // Refresh the tray icon so the last visible state in the system tray
    // reflects "idle" (proxy restored, sidecar gone, TUN also Off after the
    // proxy restore unless an elevated child is still around — in which
    // case update_tray_icon still picks the right state).
    if let Err(e) = tray::update_tray_icon(app) {
        eprintln!("[shutdown] final tray icon refresh failed: {e}");
    }
}

// ---------------------------------------------------------------------------
// Read-only helpers used by the UI layer (commands/proxy.rs).
// ---------------------------------------------------------------------------

/// Current effective system-proxy state. Not part of the shutdown path.
pub fn current_system_proxy_state() -> Option<proxy::ProxyStatus> {
    proxy::query_system_proxy_status()
}
