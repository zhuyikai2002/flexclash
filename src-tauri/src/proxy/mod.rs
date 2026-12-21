//! proxy — Cross-platform system proxy abstraction.
//!
//! Phase 1 implementation lives entirely on Windows (M5). Other OSes
//! provide stub implementations that succeed without effect so the rest
//! of the app can still compile and run in dev mode.

use std::time::Duration;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod unix;

/// Public façade. On Windows this delegates to the Win32 / WinINET path;
/// on other platforms it returns a `Unsupported` result so the UI can
/// surface a clear "not implemented" toast.
pub fn set_system_proxy(port: u16) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        windows::set_system_proxy(port)
    }
    #[cfg(not(target_os = "windows"))]
    {
        unix::set_system_proxy(port)
    }
}

pub fn disable_system_proxy() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        windows::disable_system_proxy()
    }
    #[cfg(not(target_os = "windows"))]
    {
        unix::disable_system_proxy()
    }
}

/// Read the current effective system-proxy state from the registry.
/// Returns:
///   * `Some((true,  "host:port"))` if a proxy is currently set
///   * `Some((false, ...))` if the user has explicitly disabled it
///   * `None` if the keys are missing entirely
pub fn query_system_proxy_status() -> Option<ProxyStatus> {
    #[cfg(target_os = "windows")]
    {
        windows::query_system_proxy_status()
    }
    #[cfg(not(target_os = "windows"))]
    {
        unix::query_system_proxy_status()
    }
}

/// Convenience: parse "host:port" into `(host, port)`.
pub fn parse_proxy_server(s: &str) -> Option<(&str, u16)> {
    let (h, p) = s.rsplit_once(':')?;
    let port = p.parse::<u16>().ok()?;
    Some((h, port))
}

/// Port of a **loopback** `host:port` proxy endpoint, or `None`.
///
/// This is how the app recognises *its own* proxy setting: FlexClash only ever
/// points the system proxy at a local kernel (`127.0.0.1:<mixed-port>`), so a
/// loopback `ProxyServer` is by definition ours — and a non-loopback one
/// belongs to somebody else and must never be touched by the self-healing
/// paths in `core::selfheal` (see the bug it fixes: a stale `ProxyEnable=1`
/// left behind by an unclean exit took the whole machine off the network on the
/// next boot, and the app then *displayed* that stale registry value as "proxy
/// is on").
pub fn loopback_endpoint_port(server: &str) -> Option<u16> {
    let (host, port) = parse_proxy_server(server.trim())?;
    let host = host.trim().trim_matches(|c| c == '[' || c == ']');
    let is_loopback = host.eq_ignore_ascii_case("localhost")
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false);
    is_loopback.then_some(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_loopback_endpoints() {
        assert_eq!(loopback_endpoint_port("127.0.0.1:7897"), Some(7897));
        assert_eq!(loopback_endpoint_port("localhost:7897"), Some(7897));
        assert_eq!(loopback_endpoint_port("[::1]:7897"), Some(7897));
        assert_eq!(loopback_endpoint_port("  127.0.0.1:7897  "), Some(7897));
    }

    #[test]
    fn ignores_foreign_or_malformed_servers() {
        // A corporate proxy or a LAN address is not ours to touch.
        assert_eq!(loopback_endpoint_port("10.0.0.5:3128"), None);
        assert_eq!(loopback_endpoint_port("proxy.corp.example:8080"), None);
        assert_eq!(loopback_endpoint_port("127.0.0.1"), None);
        assert_eq!(loopback_endpoint_port(""), None);
    }
}

#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub struct ProxyStatus {
    /// Whether the user has the system proxy enabled (ProxyEnable=1).
    pub enabled: bool,
    /// Raw "host:port" string. May be empty even when `enabled` is true
    /// (rare but possible on freshly-built Windows images).
    pub server: String,
    /// Current `ProxyOverride` (bypass rules) — informational only.
    pub override_rules: String,
}

/// Default bypass list we apply when we *enable* the proxy. Keeps LAN
/// resources reachable and avoids routing the loopback to mihomo.
pub const DEFAULT_PROXY_OVERRIDE: &str = "localhost;127.*;10.*;172.16.*;192.168.*;<local>";

/// Extra time we wait between writing the registry and refreshing WinINET.
/// 200ms is enough for HKCU writes to settle on Windows 10/11.
pub const POST_WRITE_SETTLE: Duration = Duration::from_millis(200);

// ---------------------------------------------------------------------------
// Durable snapshot
// ---------------------------------------------------------------------------
//
// The previous implementation kept the "what was here before us" state in
// process memory (macOS) or not at all (Windows/Linux). That is enough for a
// clean toggle, but every way a process can *not* exit cleanly — crash, force
// kill, power loss, an OS logout with no `CloseRequested` — lost it. The user
// was then left either on a dead loopback port or with a corporate proxy that
// had been silently replaced and could never be put back.
//
// The snapshot now lives next to the app data as `proxy-snapshot.json`:
//   * written *before* the first OS write, so a crash mid-toggle still leaves
//     a recoverable record;
//   * flushed with fsync + rename, owner-only on Unix;
//   * keyed by `ours` (the loopback endpoint we wrote), so a later restore can
//     tell "still our value" from "the user changed it while we ran" and never
//     clobber the latter.

pub const SNAPSHOT_FILE: &str = "proxy-snapshot.json";
const SNAPSHOT_VERSION: u32 = 1;

/// What the OS proxy configuration looked like before FlexClash wrote it.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ProxySnapshot {
    /// Schema version. A file from an unknown future version is ignored.
    pub version: u32,
    /// RFC-3339 timestamp, for diagnostics only.
    pub captured_at: String,
    /// The loopback endpoint we wrote, e.g. `127.0.0.1:7897`.
    pub ours: String,
    /// macOS: one entry per (network service, proxy family) we touched.
    #[serde(default)]
    pub services: Vec<ServiceProxy>,
    /// Windows: the three HKCU values we replaced.
    #[serde(default)]
    pub windows: Option<WindowsProxy>,
    /// Linux/GNOME: mode + the per-family endpoint we replaced.
    #[serde(default)]
    pub linux: Option<LinuxProxy>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServiceProxy {
    /// `networksetup` service name, e.g. `Wi-Fi`.
    pub service: String,
    /// `web` / `secure` / `socks`.
    pub family: String,
    pub enabled: bool,
    pub server: String,
    pub port: u16,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WindowsProxy {
    pub enabled: u32,
    pub server: String,
    pub override_rules: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LinuxProxy {
    pub mode: String,
    pub http_host: String,
    pub http_port: u16,
    pub https_host: String,
    pub https_port: u16,
    pub socks_host: String,
    pub socks_port: u16,
    /// Raw `gsettings get … ignore-hosts` text (`['localhost', …]`).
    #[serde(default)]
    pub ignore_hosts: String,
}

/// `<app local data>/proxy-snapshot.json`, set once from `setup`.
static SNAPSHOT_PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// One-shot record of "the user had our proxy on when the process went away".
///
/// Distinct from [`ProxySnapshot`] on purpose. The snapshot answers "what was
/// there before us"; this answers "should we turn it back on". An installer
/// relaunch has to disable the proxy (a dead loopback during the swap would
/// strand every app that respects it), so the snapshot is consumed by that
/// disable. Without this marker the user comes back to a client that forgot
/// its own proxy setting.
const RESUME_FILE: &str = "proxy-resume.json";

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeIntent {
    /// Where the request came from, for the log line (`update`, `quit`, …).
    pub reason: String,
    /// Port to point the system proxy at once the kernel is up again.
    pub port: u16,
}

fn resume_path() -> Option<std::path::PathBuf> {
    snapshot_path().map(|p| p.with_file_name(RESUME_FILE))
}

/// Record that the system proxy should be re-enabled once the kernel is back.
///
/// Best effort: a failure only costs the user one click, so it is logged at
/// the call site rather than turned into an error.
pub fn mark_resume(reason: &str, port: u16) -> Result<(), String> {
    let path = resume_path().ok_or_else(|| "proxy snapshot store not initialised".to_string())?;
    mark_resume_at(&path, reason, port)
}

/// [`mark_resume`] with an explicit path, so tests do not have to rely on the
/// process-global store (whose `OnceLock` only accepts one directory).
fn mark_resume_at(path: &std::path::Path, reason: &str, port: u16) -> Result<(), String> {
    let body = serde_json::to_vec_pretty(&ResumeIntent {
        reason: reason.to_string(),
        port,
    })
    .map_err(|e| format!("serialise proxy resume intent: {e}"))?;

    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &body).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
}

/// Consume the resume intent, if any.
///
/// Taking (deleting) it is the whole point: a relaunch must restore the proxy
/// exactly once. A stale marker would otherwise re-enable the proxy on every
/// later boot, including one where the user deliberately turned it off.
pub fn take_resume() -> Option<ResumeIntent> {
    take_resume_at(&resume_path()?)
}

/// [`take_resume`] with an explicit path (tests).
fn take_resume_at(path: &std::path::Path) -> Option<ResumeIntent> {
    let raw = std::fs::read_to_string(path).ok()?;
    // Remove even when the body is unparseable: a corrupt marker must not
    // survive to the next boot.
    let _ = std::fs::remove_file(path);
    serde_json::from_str(&raw).ok()
}

/// Forget a pending intent (used when the user turns the proxy off first).
pub fn clear_resume() {
    if let Some(path) = resume_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// Register the snapshot location. Call once from `setup`, before
/// `selfheal::reconcile_at_boot` (which reads it to restore an unclean exit).
pub fn init_snapshot_store(app_local_data_dir: &std::path::Path) {
    let _ = SNAPSHOT_PATH.set(app_local_data_dir.join(SNAPSHOT_FILE));
}

pub fn snapshot_path() -> Option<std::path::PathBuf> {
    SNAPSHOT_PATH.get().cloned()
}

/// `127.0.0.1:<port>` — the only endpoint FlexClash ever writes.
pub fn endpoint(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

/// True when the live system proxy is still the value we wrote.
///
/// This is the guard that stops a restore from overwriting a proxy the user
/// (or another client) configured *while FlexClash was running*: if the value
/// is no longer ours, the snapshot is history, not a rollback target.
pub fn is_ours(snapshot: &ProxySnapshot, current: &ProxyStatus) -> bool {
    current.enabled && current.server.trim() == snapshot.ours
}

pub fn load_snapshot() -> Option<ProxySnapshot> {
    load_snapshot_from(&snapshot_path()?)
}

pub fn load_snapshot_from(path: &std::path::Path) -> Option<ProxySnapshot> {
    let raw = std::fs::read_to_string(path).ok()?;
    let snapshot: ProxySnapshot = serde_json::from_str(&raw).ok()?;
    (snapshot.version == SNAPSHOT_VERSION).then_some(snapshot)
}

pub fn save_snapshot(snapshot: &ProxySnapshot) -> Result<(), String> {
    let path = snapshot_path().ok_or_else(|| "proxy snapshot store not initialised".to_string())?;
    save_snapshot_to(&path, snapshot)
}

pub fn save_snapshot_to(path: &std::path::Path, snapshot: &ProxySnapshot) -> Result<(), String> {
    use std::io::Write as _;

    let body = serde_json::to_vec_pretty(snapshot)
        .map_err(|e| format!("serialise proxy snapshot: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|e| format!("create {}: {e}", tmp.display()))?;
        file.write_all(&body)
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
        file.sync_all()
            .map_err(|e| format!("fsync {}: {e}", tmp.display()))?;
    }
    std::fs::rename(&tmp, path)
        .map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), path.display()))?;
    Ok(())
}

pub fn clear_snapshot() {
    if let Some(path) = snapshot_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// Drop a snapshot that no longer describes the machine.
///
/// Called at boot: if the live proxy is not our value any more (the user set
/// their own, or turned it off), the snapshot must not be consulted later —
/// restoring it would overwrite a deliberate change.
pub fn prune_stale_snapshot() -> Option<String> {
    let snapshot = load_snapshot()?;
    let current = query_system_proxy_status();
    let stale = current.as_ref().map_or(true, |c| !is_ours(&snapshot, c));
    if stale {
        clear_snapshot();
        Some(format!(
            "discarded a proxy snapshot that no longer matched the live system proxy (was {})",
            snapshot.ours
        ))
    } else {
        None
    }
}

/// Pick the value to keep for one slot when we are about to write again.
///
/// If the live value is already ours (a previous session never cleaned up),
/// the *older* snapshot holds the user's real configuration; taking the live
/// value would record our own write as "the original" and lose it forever.
pub fn keep_previous_if_ours<T: Clone>(previous: Option<T>, current: T, live_is_ours: bool) -> T {
    match (previous, live_is_ours) {
        (Some(prev), true) => prev,
        _ => current,
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    fn path() -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "flexclash-resume-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(RESUME_FILE);
        (dir, file)
    }

    #[test]
    fn resume_intent_is_consumed_exactly_once() {
        let (dir, file) = path();
        mark_resume_at(&file, "update", 7897).unwrap();

        let intent = take_resume_at(&file).expect("marker must be readable");
        assert_eq!(intent.reason, "update");
        assert_eq!(intent.port, 7897);

        // A second boot must not re-enable the proxy on its own.
        assert!(
            take_resume_at(&file).is_none(),
            "the marker must be single-use"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_corrupt_marker_is_still_consumed() {
        let (dir, file) = path();
        std::fs::write(&file, b"{not json").unwrap();
        assert!(take_resume_at(&file).is_none());
        assert!(
            !file.exists(),
            "an unparseable marker must not survive to the next boot"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    fn temp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "flexclash-proxy-{tag}-{}.json",
            uuid::Uuid::new_v4().simple()
        ))
    }

    fn sample() -> ProxySnapshot {
        ProxySnapshot {
            version: SNAPSHOT_VERSION,
            captured_at: "2026-12-22T00:00:00Z".into(),
            ours: endpoint(7897),
            services: vec![ServiceProxy {
                service: "Wi-Fi".into(),
                family: "web".into(),
                enabled: true,
                server: "10.0.0.5".into(),
                port: 3128,
            }],
            windows: Some(WindowsProxy {
                enabled: 1,
                server: "10.0.0.5:3128".into(),
                override_rules: "*.corp.example".into(),
            }),
            linux: Some(LinuxProxy {
                mode: "manual".into(),
                http_host: "10.0.0.5".into(),
                http_port: 3128,
                ..Default::default()
            }),
        }
    }

    #[test]
    fn round_trips_through_disk() {
        let path = temp_path("roundtrip");
        save_snapshot_to(&path, &sample()).unwrap();
        let loaded = load_snapshot_from(&path).unwrap();
        assert_eq!(loaded.ours, endpoint(7897));
        assert_eq!(loaded.services.len(), 1);
        assert_eq!(loaded.windows.unwrap().server, "10.0.0.5:3128");
        assert_eq!(loaded.linux.unwrap().http_port, 3128);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "snapshot holds the user's proxy config");
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn rejects_unknown_version_and_garbage() {
        let path = temp_path("version");
        let mut snap = sample();
        snap.version = SNAPSHOT_VERSION + 1;
        save_snapshot_to(&path, &snap).unwrap();
        assert!(load_snapshot_from(&path).is_none());

        std::fs::write(&path, "not json").unwrap();
        assert!(load_snapshot_from(&path).is_none());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn is_ours_requires_the_exact_endpoint_and_enabled() {
        let snap = sample();
        assert!(is_ours(
            &snap,
            &ProxyStatus {
                enabled: true,
                server: endpoint(7897),
                override_rules: String::new(),
            }
        ));
        // Same server but disabled by the user: no longer ours to restore.
        assert!(!is_ours(
            &snap,
            &ProxyStatus {
                enabled: false,
                server: endpoint(7897),
                override_rules: String::new(),
            }
        ));
        assert!(!is_ours(
            &snap,
            &ProxyStatus {
                enabled: true,
                server: "10.0.0.5:3128".into(),
                override_rules: String::new(),
            }
        ));
    }

    #[test]
    fn previous_value_wins_only_when_the_live_value_is_ours() {
        let previous = Some("10.0.0.5:3128".to_string());
        assert_eq!(
            keep_previous_if_ours(previous.clone(), endpoint(7897), true),
            "10.0.0.5:3128"
        );
        assert_eq!(
            keep_previous_if_ours(previous, "10.0.0.9:8080".into(), false),
            "10.0.0.9:8080"
        );
        assert_eq!(
            keep_previous_if_ours(None, endpoint(7897), true),
            endpoint(7897)
        );
    }
}
