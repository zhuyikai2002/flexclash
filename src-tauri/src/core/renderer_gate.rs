// ============================================================================
// core/renderer_gate.rs — is a renderer actually on screen?
//
// The kernel data plane (`core::ingest`) emits `/traffic` and `/logs` for one
// consumer only: the webview. That webview does not exist while the window is
// hidden to the tray (the steady state for a background proxy client), yet the
// emits kept firing — an IPC round trip per second for traffic, plus up to one
// `LogBatch` every 500 ms — waking a WebView2 process nobody is looking at.
//
// This module is the single flag every UI-only emit consults. It is a plain
// process-wide `AtomicBool` on purpose: the writers are the tray menu, the
// window-close hook, the single-instance callback and the silent-autostart
// path, all of which run on the main thread and none of which should have to
// thread a new managed-state type through their signatures.
//
// The flag says "a window is visible", not "the app is running". Proxy
// service, the kernel, TUN, geo refresh, the SQLite sampler and anomaly
// detection are deliberately *not* gated: hiding the window must never stop
// proxying traffic.
//
// Becoming visible again wakes `core::watcher`, which re-emits the full
// `AppStateSnapshot` immediately instead of letting the UI show whatever was
// true up to a second ago.
// ============================================================================

use std::sync::atomic::{AtomicBool, Ordering};

/// Starts `true`: the window is created visible unless `--silent` hid it, and
/// that decision is reported to [`set_visible`] from `lib.rs` at startup.
static VISIBLE: AtomicBool = AtomicBool::new(true);

/// True while some renderer is showing and therefore wants UI-only events.
pub fn active() -> bool {
    VISIBLE.load(Ordering::SeqCst)
}

/// Record the window's visibility. Transitioning to visible wakes the state
/// watcher so the renderer gets a fresh snapshot on its first frame back
/// rather than up to one tick later.
pub fn set_visible(visible: bool) {
    let was = VISIBLE.swap(visible, Ordering::SeqCst);
    if visible && !was {
        crate::core::watcher::request_immediate_sync();
    }
}

/// Test-only reset, so one test's visibility does not leak into another.
#[cfg(test)]
pub fn reset_for_test() {
    VISIBLE.store(true, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggles_and_reports() {
        reset_for_test();
        assert!(active());
        set_visible(false);
        assert!(!active());
        set_visible(true);
        assert!(active());
    }
}
