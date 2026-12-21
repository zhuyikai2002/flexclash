// ============================================================================
// proxy/windows.rs — Windows system-proxy implementation.
//
// Talks to:
//   HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings
//     ProxyEnable   (DWORD32)  0 / 1
//     ProxyServer   (REG_SZ)   "127.0.0.1:7897"
//     ProxyOverride (REG_SZ)   "localhost;127.*;10.*;172.16.*;192.168.*;<local>"
//
// Then calls `InternetSetOptionW(NULL, INTERNET_OPTION_SETTINGS_CHANGED, ...)`
// + `INTERNET_OPTION_REFRESH` to force all WinINET consumers (Edge, Chrome,
// Spotify, Outlook, the Settings app, …) to drop their cached proxy state.
//
// Refs:
//   - https://learn.microsoft.com/en-us/windows/win32/wininet/option-flags
//   - https://learn.microsoft.com/en-us/windows/win32/api/wininet/nf-wininet-internetsetoptionw
// ============================================================================

use windows::Win32::Networking::WinInet::{
    InternetSetOptionW, INTERNET_OPTION_REFRESH, INTERNET_OPTION_SETTINGS_CHANGED,
};
use winreg::enums::*;
use winreg::RegKey;

use super::{
    endpoint, keep_previous_if_ours, parse_proxy_server, ProxySnapshot, ProxyStatus, WindowsProxy,
    DEFAULT_PROXY_OVERRIDE, POST_WRITE_SETTLE, SNAPSHOT_VERSION,
};

const INTERNET_SETTINGS_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

// ---------------------------------------------------------------------------
// Public surface
// ---------------------------------------------------------------------------

/// Read the three values FlexClash may overwrite.
///
/// `ProxyOverride` is included on purpose: writing our default bypass list
/// over an organisation's `*.corp.example` is a silent policy break, and the
/// only way to undo it is to have saved it first.
fn read_registry(key: &RegKey) -> WindowsProxy {
    WindowsProxy {
        enabled: key.get_value("ProxyEnable").unwrap_or(0),
        server: key.get_value("ProxyServer").unwrap_or_default(),
        override_rules: key.get_value("ProxyOverride").unwrap_or_default(),
    }
}

fn write_registry(key: &RegKey, state: &WindowsProxy) -> Result<(), String> {
    // Order matters on some Windows versions: server + bypass BEFORE the
    // enable flip, or WinINET can briefly observe a half-configured state.
    key.set_value("ProxyServer", &state.server)
        .map_err(|e| format!("set ProxyServer: {e}"))?;
    key.set_value("ProxyOverride", &state.override_rules)
        .map_err(|e| format!("set ProxyOverride: {e}"))?;
    key.set_value("ProxyEnable", &state.enabled)
        .map_err(|e| format!("set ProxyEnable: {e}"))?;
    Ok(())
}

pub fn set_system_proxy(port: u16) -> Result<(), String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey(INTERNET_SETTINGS_PATH)
        .map_err(|e| format!("open HKCU Internet Settings: {e}"))?;

    let server = endpoint(port);
    let current = read_registry(&key);

    // If the live value is already ours, a previous session never cleaned up
    // and `current` is our write, not the user's configuration. Keep what the
    // existing snapshot recorded instead of overwriting it with our own value.
    let live_is_ours = current.enabled == 1 && current.server.trim() == server;
    let previous = keep_previous_if_ours(
        super::load_snapshot().and_then(|s| s.windows),
        current.clone(),
        live_is_ours,
    );

    let snapshot = ProxySnapshot {
        version: SNAPSHOT_VERSION,
        captured_at: chrono::Utc::now().to_rfc3339(),
        ours: server.clone(),
        windows: Some(previous.clone()),
        ..Default::default()
    };
    // Record before writing: a crash between these two lines then still leaves
    // enough information to restore on the next boot.
    if let Err(e) = super::save_snapshot(&snapshot) {
        eprintln!(
            "[proxy] WARNING: could not persist the proxy snapshot: {e}; \
             enabling without a rollback point"
        );
    }

    let ours = WindowsProxy {
        enabled: 1,
        server,
        override_rules: DEFAULT_PROXY_OVERRIDE.to_string(),
    };
    if let Err(e) = write_registry(&key, &ours) {
        // Partial write: put the previous state back rather than leaving a
        // half-configured registry behind.
        if let Err(rb) = write_registry(&key, &previous) {
            eprintln!("[proxy] rollback of HKCU proxy failed too: {rb}");
        } else {
            super::clear_snapshot();
        }
        return Err(e);
    }

    notify_wininet()
}

/// Disable the system proxy. Idempotent — safe to call when already off.
pub fn disable_system_proxy() -> Result<(), String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey(INTERNET_SETTINGS_PATH)
        .map_err(|e| format!("open HKCU Internet Settings: {e}"))?;

    let current = read_registry(&key);
    let snapshot = super::load_snapshot();
    let is_ours = snapshot
        .as_ref()
        .is_some_and(|s| s.version == SNAPSHOT_VERSION)
        && current.enabled == 1
        && snapshot
            .as_ref()
            .is_some_and(|s| current.server.trim() == s.ours);

    if is_ours {
        if let Some(previous) = snapshot.as_ref().and_then(|s| s.windows.clone()) {
            // We are still the active proxy: put the user's own configuration
            // back, including the bypass list.
            write_registry(&key, &previous)?;
            super::clear_snapshot();
            return notify_wininet();
        }
    } else if snapshot.is_some() {
        // The user (or another client) changed the proxy while we ran. Turning
        // their setting back into whatever was here before *our* session would
        // be a second unauthorised edit — leave the registry alone and just
        // discard the stale record.
        super::clear_snapshot();
    }

    // No snapshot, or nothing of ours left to restore: only flip the switch.
    // `ProxyServer` is left in place so a re-enable can reuse it and so other
    // software writing the same key is not disturbed.
    let zero: u32 = 0;
    key.set_value("ProxyEnable", &zero)
        .map_err(|e| format!("clear ProxyEnable: {e}"))?;

    notify_wininet()
}

pub fn query_system_proxy_status() -> Option<ProxyStatus> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu.open_subkey(INTERNET_SETTINGS_PATH).ok()?;
    let enable: u32 = key.get_value("ProxyEnable").unwrap_or(0);
    let server: String = key.get_value("ProxyServer").unwrap_or_default();
    let override_rules: String = key.get_value("ProxyOverride").unwrap_or_default();
    // Only treat as "set" if the user enabled it AND the server parses
    // (i.e. "host:port"). A naked `ProxyEnable=1` with no server is
    // garbage from some other installer and we should not present it.
    if enable == 1 {
        parse_proxy_server(&server)?;
    }
    Some(ProxyStatus {
        enabled: enable == 1,
        server,
        override_rules,
    })
}

// ---------------------------------------------------------------------------
// WinINET refresh — broadcast the proxy change to all listening apps.
// ---------------------------------------------------------------------------

fn notify_wininet() -> Result<(), String> {
    // Wait briefly for the registry to settle. Without this, some apps
    // (notably Edge) occasionally read the OLD value after the notification.
    std::thread::sleep(POST_WRITE_SETTLE);

    // Passing `None` for the HINTERNET is the documented way to broadcast
    // to all WinINET clients. Both flags must be sent.
    unsafe {
        InternetSetOptionW(None, INTERNET_OPTION_SETTINGS_CHANGED, None, 0)
            .map_err(|e| format!("InternetSetOptionW(SETTINGS_CHANGED) failed: {e}"))?;
        InternetSetOptionW(None, INTERNET_OPTION_REFRESH, None, 0)
            .map_err(|e| format!("InternetSetOptionW(REFRESH) failed: {e}"))?;
    }
    Ok(())
}
