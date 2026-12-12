// ============================================================================
// core/uipi.rs — Windows UIPI (User Interface Privilege Isolation) relax.
//
// PROBLEM
//   When FlexClash runs elevated (TUN mode requires admin, and we are often
//   launched from an elevated PowerShell during dev), Windows' UIPI blocks
//   drag-and-drop from a non-elevated source — i.e. a normal Explorer
//   window can no longer drop files onto us. The user gets the 🚫 cursor
//   and `tauri://drag-drop` never fires.
//
// FIX
//   `ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, None)` registers
//   an explicit allow-list entry for the given window handle. We relax the
//   three message IDs that participate in OS-level drag-and-drop / OLE
//   data transfer:
//
//     WM_DROPFILES      0x0233  — classic Win32 drag-drop
//     WM_COPYDATA       0x004A  — generic 32-bit data send
//     WM_COPYGLOBALDATA 0x0049  — used by the shell for global data
//                                  transfer (the modern Explorer drag path)
//
//   Doing this on the TOP-LEVEL HWND of the Tauri webview window is
//   sufficient — WebView2's child window inherits the filter, and the
//   Tauri runtime already re-broadcasts the resulting `WM_DROPFILES`
//   as `tauri://drag-drop` for the JS layer.
//
// SAFETY
//   `ChangeWindowMessageFilterEx` is a per-thread, per-HWND call. We
//   invoke it on the main UI thread during `setup`, once per window.
//   Failing the call is non-fatal — Tauri continues to start, drag/drop
//   just may be restricted in elevated windows.
// ============================================================================

#[cfg(target_os = "windows")]
pub fn relax_drag_drop_for_window(hwnd: isize) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{ChangeWindowMessageFilterEx, MSGFLT_ALLOW};

    // Canonical Win32 message IDs.
    const WM_DROPFILES: u32 = 0x0233;
    const WM_COPYDATA: u32 = 0x004A;
    const WM_COPYGLOBALDATA: u32 = 0x0049;

    let handle = HWND(hwnd as *mut _);

    // We swallow the result of every `ChangeWindowMessageFilterEx` call.
    // It can fail on the very first invocation with `ERROR_ACCESS_DENIED`
    // for older builds of Windows 10 if the process was just elevated,
    // and the second call (issued by the OS on `WM_DROPFILES`) is what
    // really matters. Logging a warning is enough — the user will see
    // it in the terminal and can decide whether to investigate.
    unsafe {
        for msg in [WM_DROPFILES, WM_COPYDATA, WM_COPYGLOBALDATA] {
            if let Err(e) = ChangeWindowMessageFilterEx(handle, msg, MSGFLT_ALLOW, None) {
                eprintln!(
                    "[uipi] ChangeWindowMessageFilterEx(hwnd={hwnd:#x}, msg=0x{msg:04X}) -> {e}"
                );
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn relax_drag_drop_for_window(_hwnd: isize) {
    // No-op on non-Windows platforms.
}

// ---------------------------------------------------------------------------
// Session-end hook (WM_ENDSESSION)
// ---------------------------------------------------------------------------

/// Install a `WM_ENDSESSION` subclass on the main window so the process can
/// restore the system proxy before Windows tears it down.
///
/// WHY: a normal close runs `core::shutdown`'s hook, but logoff / shutdown /
/// restart never sends `CloseRequested` — the process is simply terminated. The
/// `ProxyEnable=1` written by "turn on the system proxy" therefore survived the
/// session, and the next boot started with a system proxy pointing at a port
/// nobody serves: **the machine has no network until FlexClash is opened and the
/// toggle is flipped by hand**. This subclass is the last chance to put the
/// registry (and therefore the next boot) back to direct.
///
/// `WM_ENDSESSION` (not `WM_QUERYENDSESSION`) is deliberate: a query can still
/// be cancelled, and restoring the proxy for a shutdown that does not happen
/// would silently drop the user's proxy mid-session.
///
/// Returns whether the hook was installed. Failing is non-fatal.
#[cfg(target_os = "windows")]
pub fn install_session_end_hook(hwnd: isize) -> bool {
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};

    /// Canonical `WM_ENDSESSION`. Spelled out rather than imported so the hook
    /// keeps compiling across `windows` crate feature tweaks.
    const WM_ENDSESSION: u32 = 0x0016;
    /// Unique subclass id; comctl32 keys subclasses per-HWND by this value.
    const SUBCLASS_ID: usize = 0x4643_5345; // "FCSE"

    unsafe extern "system" fn session_end_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        if msg == WM_ENDSESSION && wparam.0 != 0 {
            // `wparam != 0` means the session is really ending. Do the release
            // synchronously: there is no time for a spawned task, and this is
            // the only moment the registry is still ours to write.
            eprintln!("[shutdown] WM_ENDSESSION — releasing the system proxy");
            crate::core::selfheal::release_on_panic();
        }
        // SAFETY: pass-through for every other message; required for the
        // native window procedure to keep working (titlebar, drag, etc.).
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    // SAFETY: the HWND belongs to our own window and stays alive for the
    // process lifetime; the subclass proc is a plain `extern "system"` fn that
    // does not capture anything.
    let ok = unsafe {
        SetWindowSubclass(HWND(hwnd as *mut _), Some(session_end_proc), SUBCLASS_ID, 0).as_bool()
    };
    if !ok {
        eprintln!("[uipi] SetWindowSubclass(WM_ENDSESSION) failed for hwnd={hwnd:#x}");
    }
    ok
}

#[cfg(not(target_os = "windows"))]
pub fn install_session_end_hook(_hwnd: isize) -> bool {
    false
}
