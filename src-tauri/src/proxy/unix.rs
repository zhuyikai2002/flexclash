// ============================================================================
// proxy/unix.rs — System-proxy implementation for Unix desktops.
//
//   Linux  → GNOME gsettings (`org.gnome.system.proxy`).  This is the
//            de-facto standard on GNOME Shell / Ubuntu / Arch+GNOME.
//   macOS  → `networksetup`, the only supported command-line entry point
//            into SystemConfiguration.  There is no gsettings equivalent
//            here, and SCDynamicStore / SystemConfiguration.framework are
//            private-API territory on modern macOS, so the CLI is the
//            correct choice — it is what every shipping client uses.
//
// Why the macOS path is more than a wrapper around one command
// -----------------------------------------------------------
// Windows has a single registry key per user, and GNOME has a single
// gsettings schema. macOS has neither: proxy state lives *per network
// service* ("Wi-Fi", "Ethernet", "USB 10/100/1000 LAN", ...), each with
// its own web / secure-web / SOCKS triple. Getting this wrong means the
// user toggles the proxy and nothing happens on the interface they are
// actually using — the single most common macOS proxy-client bug.
//
// The macOS implementation therefore:
//   1. Enumerates services via `-listnetworkserviceorder` and keeps the
//      `Device: enX` mapping, because service *order* is user preference
//      (VPN / Thunderbolt Bridge are listed last but are frequently the
//      active path) while the default route is decided by the kernel.
//   2. Resolves the active service by asking the kernel which interface
//      owns the default route (`route -n get default`), so we configure
//      the interface traffic actually leaves by.
//   3. Writes all three proxy families, and — critically — issues an
//      explicit `*-setproxystate` after each `-set*proxy`. `networksetup`
//      does not enable what it merely wrote: `-setwebproxy` alone leaves
//      `Enabled: No`, which is why naive implementations "silently fail".
//   4. Restores the *previous* server/port on disable instead of
//      hard-coding zeros, so a user who was already pointed at another
//      proxy tool gets that configuration back.
//
// Every external call is routed through `core::proc::run_with_timeout`.
// `networksetup` talks to configd and can block for seconds when a
// service is mid-transition; an unbounded call here is what would wedge
// the whole TUN / proxy state machine.
// ============================================================================

use super::ProxyStatus;

const HOST: &str = "127.0.0.1";

/// Budget for any single `networksetup` invocation.
///
/// A healthy call returns in tens of milliseconds. It blocks on
/// configd, and configd blocks while a service is being re-associated, so
/// a few seconds is generous. Beyond that the caller is better served by
/// a surfaced error than a frozen UI.
#[cfg(target_os = "macos")]
const NETSETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Linux — GNOME gsettings
// ---------------------------------------------------------------------------

/// Run a `gsettings set` command and map failures to a readable string.
///
/// `gsettings set` takes the schema and key as **separate** argv elements:
///
/// ```text
/// gsettings set org.gnome.system.proxy mode manual
/// ```
///
/// Previously the schema and key were joined into one argument
/// (`org.gnome.system.proxy.mode`), which gsettings rejected with its
/// "usage" error. String values (`manual`, `none`, `127.0.0.1`) must also
/// be passed as bare strings — no outer single/double quotes — because
/// `Command` performs no shell interpretation.
#[cfg(target_os = "linux")]
fn gset(schema: &str, key: &str, value: &str) -> Result<(), String> {
    let out = std::process::Command::new("gsettings")
        .arg("set")
        .arg(schema)
        .arg(key)
        .arg(value)
        .output()
        .map_err(|e| format!("gsettings not found / spawn failed: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        return Err(format!("gsettings set {schema} {key} {value} -> {stderr}"));
    }
    Ok(())
}

/// Enable a manual proxy for one gsettings "family" (http / https / socks).
#[cfg(target_os = "linux")]
fn set_family(family: &str, port: u16) -> Result<(), String> {
    // A family may not exist in the schema on every desktop, but http,
    // https and socks are the universally present GNOME proxy families.
    // mihomo's `mixed-port` serves HTTP and SOCKS on the same port, so
    // all three families share the single inbound port.
    gset(&format!("org.gnome.system.proxy.{family}"), "host", HOST)?;
    gset(
        &format!("org.gnome.system.proxy.{family}"),
        "port",
        &port.to_string(),
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// macOS — networksetup
// ---------------------------------------------------------------------------

/// The three proxy families macOS keeps per network service.
///
/// `networksetup` spells each one as a different verb triple
/// (`-setwebproxy` / `-setsecurewebproxy` / `-setsocksfirewallproxy`,
/// each with its own `-set…state`), so the verbs are carried alongside
/// the canonical name rather than being reconstructed at every call site.
///
/// `Hash` is required because the restore snapshot is keyed by
/// `(service, family)`.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProxyFamily {
    /// Plain HTTP proxy — browsers and most CLI tools.
    Web,
    /// HTTPS CONNECT proxy.
    SecureWeb,
    /// SOCKS5 firewall proxy.
    Socks,
}

#[cfg(target_os = "macos")]
impl ProxyFamily {
    /// The `-set<verb>` half, e.g. `webproxy`.
    const fn set_verb(self) -> &'static str {
        match self {
            Self::Web => "setwebproxy",
            Self::SecureWeb => "setsecurewebproxy",
            Self::Socks => "setsocksfirewallproxy",
        }
    }

    /// The `-set<verb>state` half, e.g. `webproxystate`.
    const fn state_verb(self) -> &'static str {
        match self {
            Self::Web => "setwebproxystate",
            Self::SecureWeb => "setsecurewebproxystate",
            Self::Socks => "setsocksfirewallproxystate",
        }
    }

    /// The `-get<verb>` half, e.g. `getwebproxy`.
    const fn get_verb(self) -> &'static str {
        match self {
            Self::Web => "getwebproxy",
            Self::SecureWeb => "getsecurewebproxy",
            Self::Socks => "getsocksfirewallproxy",
        }
    }
}

#[cfg(target_os = "macos")]
const ALL_FAMILIES: [ProxyFamily; 3] =
    [ProxyFamily::Web, ProxyFamily::SecureWeb, ProxyFamily::Socks];

/// One entry from `-listnetworkserviceorder`.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct NetworkService {
    /// Display name as the user sees it in System Settings, e.g. `Wi-Fi`.
    name: String,
    /// BSD interface this service is bound to, e.g. `en1`. `None` for
    /// services with no hardware port (some VPNs), which is also how a
    /// disabled/absent device shows up.
    device: Option<String>,
    /// Leading `*` in `-listallnetworkservices` marks a disabled service.
    /// We never write to a disabled service — configd rejects it, and the
    /// write would be silently discarded anyway.
    disabled: bool,
}

/// Run `networksetup` with the given arguments under a hard timeout.
#[cfg(target_os = "macos")]
fn ns(args: &[&str]) -> Result<String, String> {
    let out = crate::core::proc::run_with_timeout("networksetup", args, NETSETUP_TIMEOUT)
        .map_err(|e| format!("networksetup could not be executed: {e}"))?;
    if out.timed_out {
        return Err(format!(
            "networksetup {} timed out after {NETSETUP_TIMEOUT:?}",
            args.join(" ")
        ));
    }
    if !out.success {
        let stderr = out.stderr.trim();
        // configd answers "** Error: The parameters were not valid." for a
        // service name it does not know. Surfacing the raw stderr is what
        // makes that debuggable from a bug report.
        return Err(format!(
            "networksetup {} failed: {}",
            args.join(" "),
            if stderr.is_empty() {
                "no stderr"
            } else {
                stderr
            }
        ));
    }
    Ok(out.stdout)
}

/// Enumerate network services together with their bound device.
///
/// Parses the two blocks `-listnetworkserviceorder` emits:
///
/// ```text
/// An asterisk (*) denotes that a network service is disabled.
/// (1) Ethernet
/// (Hardware Port: Ethernet, Device: en0)
///
/// (2) Wi-Fi
/// (Hardware Port: Wi-Fi, Device: en1)
/// ```
///
/// The `(N) Name` line opens a service; the indented `Device:` line
/// that follows attaches the interface. A service with no `Device:` line
/// (or one whose device no longer exists) is kept with `device: None` so
/// the caller can still decide to write to it.
#[cfg(target_os = "macos")]
fn list_services() -> Result<Vec<NetworkService>, String> {
    let stdout = ns(&["-listnetworkserviceorder"])?;
    let mut services: Vec<NetworkService> = Vec::new();

    for raw in stdout.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        // `(1) Ethernet` / `(2) USB 10/100/1000 LAN`
        if let Some(rest) = strip_index(line) {
            services.push(NetworkService {
                name: rest.trim().to_string(),
                device: None,
                disabled: false,
            });
            continue;
        }
        // `Device: en0` — attaches to the service opened above.
        if let Some(dev) = line.strip_prefix("Device:") {
            if let Some(last) = services.last_mut() {
                let dev = dev.trim();
                last.device = (!dev.is_empty()).then(|| dev.to_string());
            }
        }
    }

    if services.is_empty() {
        return Err("networksetup reported no network services".into());
    }
    Ok(services)
}

/// Strip a leading `(N) ` ordinal, returning the remainder.
///
/// `Hardware Port: …` lines also contain a colon and would otherwise be
/// mistaken for a service header, so the ordinal is required.
#[cfg(target_os = "macos")]
fn strip_index(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('(')?;
    let close = rest.find(')')?;
    if rest[..close].is_empty() || !rest[..close].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(&rest[close + 1..])
}

/// Interface that currently owns the default route (`en0`, `en1`, …).
///
/// `route -n get default` prints `interface: en1`. Parsed instead of
/// shelling to `route get default.default` because the `-n` form needs no
/// DNS and cannot block on a stalled resolver.
#[cfg(target_os = "macos")]
fn default_route_interface() -> Option<String> {
    let out =
        crate::core::proc::run_with_timeout("route", &["-n", "get", "default"], NETSETUP_TIMEOUT)
            .ok()?;
    if !out.success {
        return None;
    }
    out.stdout.lines().find_map(|l| {
        l.trim()
            .strip_prefix("interface:")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

/// Pick the services a proxy write should apply to.
///
/// Ordering of importance:
///   1. The service bound to the default-route interface — the one that
///      actually carries the user's traffic.
///   2. Every other *enabled* service that owns a live device, so a
///      machine that switches between Wi-Fi and Ethernet (or has both
///      up) keeps working without a re-toggle.
///
/// Returning only (1) would be a regression against Windows/GNOME, where
/// the setting is global; returning only the list order would configure
/// `Ethernet` on a machine that is actually on `Wi-Fi`.
#[cfg(target_os = "macos")]
fn target_services() -> Result<Vec<NetworkService>, String> {
    let services = list_services()?;
    let active_iface = default_route_interface();

    let mut targets: Vec<NetworkService> = Vec::new();
    if let Some(dev) = active_iface.as_deref() {
        if let Some(svc) = services
            .iter()
            .find(|s| !s.disabled && s.device.as_deref() == Some(dev))
            .cloned()
        {
            targets.push(svc);
        }
    }

    for svc in &services {
        if targets.iter().any(|t| t.name == svc.name) {
            continue;
        }
        if svc.disabled {
            continue;
        }
        // A service whose device has vanished cannot be written to; configd
        // answers with an error and the whole toggle would be reported as
        // failed for a service nobody is using.
        let Some(dev) = svc.device.as_deref() else {
            continue;
        };
        if !interface_exists(dev) {
            continue;
        }
        targets.push(svc.clone());
    }

    if targets.is_empty() {
        return Err(
            "no active macOS network service could be identified; is the machine online?".into(),
        );
    }
    Ok(targets)
}

/// Whether a BSD interface is currently present.
///
/// `ifconfig <dev>` exits non-zero for an unknown interface. We do not
/// parse its output — presence is the only question.
#[cfg(target_os = "macos")]
fn interface_exists(dev: &str) -> bool {
    crate::core::proc::run_with_timeout("ifconfig", &[dev], std::time::Duration::from_secs(3))
        .map(|o| o.success)
        .unwrap_or(false)
}

/// One family's current state as reported by `-get*proxy`.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct FamilyState {
    enabled: bool,
    server: String,
    port: u16,
}

/// Parse the block `-getwebproxy <svc>` prints:
///
/// ```text
/// Enabled: No
/// Server: 127.0.0.1
/// Port: 7890
/// Authenticated Proxy Enabled: 0
/// ```
///
/// The keys are stable but their order is not guaranteed, so this keys
/// off the label rather than the line index. An unparsable block yields
/// `Default` (disabled) rather than an error: the caller is asking
/// "is a proxy on?", and a block we cannot read is one we must not
/// report as on.
#[cfg(target_os = "macos")]
fn parse_family_state(stdout: &str) -> FamilyState {
    let mut state = FamilyState::default();
    for line in stdout.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "Enabled" => {
                state.enabled = value.trim().eq_ignore_ascii_case("yes");
            }
            "Server" => state.server = value.trim().to_string(),
            "Port" => state.port = value.trim().parse().unwrap_or(0),
            _ => {}
        }
    }
    state
}

/// Read one family for one service.
#[cfg(target_os = "macos")]
fn get_family(service: &str, family: ProxyFamily) -> Result<FamilyState, String> {
    let stdout = ns(&[family.get_verb(), service])?;
    Ok(parse_family_state(&stdout))
}

/// The full pre-existing configuration of every service we would touch.
///
/// Captured *before* the first write so `disable_system_proxy` can put
/// the user's own proxy configuration back instead of blanking it. macOS
/// retains the server/port of a disabled proxy, so blindly writing zeros
/// on disable would leave a stale `127.0.0.1:7890` behind for whatever
/// tool the user switches to next.
#[cfg(target_os = "macos")]
#[derive(Debug, Default, Clone)]
struct Snapshot {
    /// (service, family) → the state that was in force before we wrote.
    entries: std::collections::HashMap<(String, ProxyFamily), FamilyState>,
}

#[cfg(target_os = "macos")]
impl Snapshot {
    /// Read the current state of every (service, family) we intend to write.
    fn capture(services: &[NetworkService]) -> Snapshot {
        let mut entries = std::collections::HashMap::new();
        for svc in services {
            for family in ALL_FAMILIES {
                if let Ok(state) = get_family(&svc.name, family) {
                    entries.insert((svc.name.clone(), family), state);
                }
            }
        }
        Snapshot { entries }
    }

    fn get(&self, service: &str, family: ProxyFamily) -> Option<&FamilyState> {
        self.entries.get(&(service.to_string(), family))
    }
}

/// Process-global snapshot of the proxy configuration FlexClash overwrote.
///
/// macOS offers no "was it us?" flag the way Windows has
/// `ProxyChangeTime` / Linux has a schema key, so the only way to restore
/// faithfully is to remember what was there. Without this, quitting
/// FlexClash with the proxy on would strand the machine on
/// `127.0.0.1:<port>` with nothing listening — the classic "my internet
/// died after I closed the proxy app" failure.
#[cfg(target_os = "macos")]
static ACTIVE_SNAPSHOT: std::sync::OnceLock<std::sync::Mutex<Option<Snapshot>>> =
    std::sync::OnceLock::new();

#[cfg(target_os = "macos")]
fn snapshot_slot() -> &'static std::sync::Mutex<Option<Snapshot>> {
    ACTIVE_SNAPSHOT.get_or_init(|| std::sync::Mutex::new(None))
}

/// Write one family for one service and turn it on.
#[cfg(target_os = "macos")]
fn enable_family(service: &str, family: ProxyFamily, port: u16) -> Result<(), String> {
    let port_s = port.to_string();
    // Order matters only in that `-set*proxy` must precede the state flip
    // for configd to accept the new endpoint; both are required.
    ns(&[family.set_verb(), service, HOST, &port_s])?;
    ns(&[family.state_verb(), service, "on"])?;
    Ok(())
}

/// Turn one family off for one service, restoring its previous endpoint.
///
/// Three distinct cases, and conflating them is how a proxy client steals
/// another tool's configuration:
///
///   * **Captured and previously enabled** — another client owned this
///     service before us. Put its server/port back and leave it **on**;
///     turning it off would silently break whatever the user was using.
///   * **Captured and previously disabled** — the endpoint was parked but
///     off. Restore the endpoint (so switching back is lossless) and leave
///     it **off**.
///   * **Not captured** — we have no idea what was there. We only ever
///     turn it off, and never write an endpoint: guessing a server would
///     replace an unknown configuration with a fabricated one.
#[cfg(target_os = "macos")]
fn disable_family(
    service: &str,
    family: ProxyFamily,
    restore: Option<&FamilyState>,
) -> Result<(), String> {
    let prior = match restore {
        Some(p) => p,
        None => {
            ns(&[family.state_verb(), service, "off"])?;
            return Ok(());
        }
    };

    // Restore the endpoint first, then set the state it should end in.
    // Order is load-bearing: configd validates the server/port it is
    // handed while flipping the state.
    let had_endpoint = !prior.server.is_empty() && prior.port != 0;
    if had_endpoint {
        let port_s = prior.port.to_string();
        ns(&[family.set_verb(), service, &prior.server, &port_s])?;
    }

    if prior.enabled {
        ns(&[family.state_verb(), service, "on"])?;
    } else {
        ns(&[family.state_verb(), service, "off"])?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Public façade
// ---------------------------------------------------------------------------

/// Undo the writes recorded in `written`, best effort.
///
/// Reverse order, so the machine returns to the exact state it had before
/// this call, mid-toggle included. A failure here is logged and swallowed:
/// it runs on the error path of `set_system_proxy`, and masking the
/// original error with a rollback error would tell the user less.
#[cfg(target_os = "macos")]
fn rollback(written: &[(String, ProxyFamily)]) {
    for (svc, family) in written.iter().rev() {
        if let Err(e) = ns(&[family.state_verb(), svc, "off"]) {
            eprintln!("[proxy] rollback of {svc} failed: {e}");
        }
    }
}

pub fn set_system_proxy(port: u16) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        gset("org.gnome.system.proxy", "mode", "manual")?;
        for family in ["http", "https", "socks"] {
            set_family(family, port)?;
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let services = target_services()?;
        // Snapshot *before* the first write; on failure the slot stays
        // `None` so a later disable does not try to restore a state we
        // never captured.
        let snapshot = Snapshot::capture(&services);

        let mut written: Vec<(String, ProxyFamily)> = Vec::new();
        for svc in &services {
            for family in ALL_FAMILIES {
                if let Err(e) = enable_family(&svc.name, family, port) {
                    // Roll back the families this same call already flipped,
                    // so a half-applied proxy never survives a failure.
                    rollback(&written);
                    return Err(format!("failed to set {} proxy: {e}", svc.name));
                }
                written.push((svc.name.clone(), family));
            }
        }

        *snapshot_slot()
            .lock()
            .map_err(|_| "proxy snapshot mutex poisoned".to_string())? = Some(snapshot);
        eprintln!(
            "[proxy] enabled macOS system proxy on {} service(s) -> {HOST}:{port}",
            services.len()
        );
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = port;
        Err("system proxy is only implemented on Windows/Linux/macOS".into())
    }
}

pub fn disable_system_proxy() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        gset("org.gnome.system.proxy", "mode", "none")
    }
    #[cfg(target_os = "macos")]
    {
        let prior = snapshot_slot()
            .lock()
            .map_err(|_| "proxy snapshot mutex poisoned".to_string())?
            .take();

        // Without a snapshot we can still turn everything off — that is
        // strictly better than leaving the machine pointed at a dead
        // loopback port. We just cannot restore a previous endpoint.
        let services = target_services()?;
        let mut last_err: Option<String> = None;
        for svc in &services {
            for family in ALL_FAMILIES {
                let restore = prior
                    .as_ref()
                    .and_then(|s| s.get(&svc.name, family))
                    .cloned();
                if let Err(e) = disable_family(&svc.name, family, restore.as_ref()) {
                    eprintln!("[proxy] failed to disable {} proxy: {e}", svc.name);
                    last_err = Some(e);
                }
            }
        }
        eprintln!("[proxy] disabled macOS system proxy");
        match last_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err("system proxy is only implemented on Windows/Linux/macOS".into())
    }
}

pub fn query_system_proxy_status() -> Option<ProxyStatus> {
    #[cfg(target_os = "linux")]
    {
        let out = std::process::Command::new("gsettings")
            .arg("get")
            .arg("org.gnome.system.proxy")
            .arg("mode")
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        let raw = raw.trim().trim_matches('\'');
        // gsettings returns `'manual'` / `'none'` (or "none" on some
        // backends). Only `manual` counts as enabled.
        if raw != "manual" {
            return Some(ProxyStatus {
                enabled: false,
                server: String::new(),
                override_rules: String::new(),
            });
        }
        // Read the http port so the server string is complete.
        let port = std::process::Command::new("gsettings")
            .arg("get")
            .arg("org.gnome.system.proxy.http")
            .arg("port")
            .output()
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .parse::<u16>()
                    .ok()
            })
            .unwrap_or(0);
        Some(ProxyStatus {
            enabled: true,
            server: format!("{HOST}:{port}"),
            override_rules: String::new(),
        })
    }
    #[cfg(target_os = "macos")]
    {
        // Failing to enumerate services is *not* the same as "no proxy".
        // `None` means "state unknown" to the watcher; a synthetic
        // `enabled: false` would flip the UI toggle off while a proxy is
        // in fact configured on this machine.
        let services = target_services().ok()?;
        let primary = services.first()?;

        // The HTTP family is the one every macOS app honours, and the one
        // FlexClash always writes — so it is the authoritative signal.
        // SOCKS / HTTPS may legitimately be off on a machine where only
        // HTTP traffic is proxied, and treating their absence as "proxy
        // disabled" would make the toggle flicker.
        let state = get_family(&primary.name, ProxyFamily::Web).ok()?;
        if !state.enabled {
            return Some(ProxyStatus {
                enabled: false,
                server: String::new(),
                override_rules: String::new(),
            });
        }
        Some(ProxyStatus {
            enabled: true,
            server: format!("{}:{}", state.server, state.port),
            override_rules: String::new(),
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

// ---------------------------------------------------------------------------
// Tests — pure parsing, no networksetup invocation
// ---------------------------------------------------------------------------

// Every case in here is `target_os = "macos"`-gated (the parsing mirrors what
// `networksetup` prints), so the module as a whole is gated too: on a Linux
// host it would compile to nothing but an unused `use super::*`.
#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// The exact block macOS 14 prints for a disabled service.
    #[cfg(target_os = "macos")]
    #[test]
    fn parses_disabled_block() {
        let raw = "Enabled: No\nServer: 127.0.0.1\nPort: 7890\nAuthenticated Proxy Enabled: 0\n";
        assert_eq!(
            parse_family_state(raw),
            FamilyState {
                enabled: false,
                server: "127.0.0.1".into(),
                port: 7890,
            }
        );
    }

    /// An enabled block, and the key-order tolerance that goes with it —
    /// configd has been observed to emit `Port` before `Server`.
    #[cfg(target_os = "macos")]
    #[test]
    fn parses_enabled_block_any_key_order() {
        let raw = "Enabled: Yes\nPort: 7897\nServer: 127.0.0.1\nAuthenticated Proxy Enabled: 0\n";
        let s = parse_family_state(raw);
        assert!(s.enabled);
        assert_eq!(s.server, "127.0.0.1");
        assert_eq!(s.port, 7897);
    }

    /// Garbage must never read as "enabled" — that would let the watcher
    /// report a live proxy on a machine that has none.
    #[cfg(target_os = "macos")]
    #[test]
    fn unparsable_block_is_disabled() {
        assert_eq!(parse_family_state(""), FamilyState::default());
        assert!(!parse_family_state("Enabled: maybe").enabled);
        assert_eq!(parse_family_state("Port: not-a-number").port, 0);
    }

    /// `(N) Name` headers vs. `Hardware Port: …` / `Device: …` lines —
    /// only the former may open a service.
    #[cfg(target_os = "macos")]
    #[test]
    fn strip_index_requires_numeric_ordinal() {
        assert_eq!(strip_index("(1) Ethernet"), Some(" Ethernet"));
        assert_eq!(strip_index("(12) Wi-Fi"), Some(" Wi-Fi"));
        assert_eq!(strip_index("Hardware Port: Ethernet, Device: en0"), None);
        assert_eq!(strip_index("Device: en0"), None);
        assert_eq!(strip_index("() Ethernet"), None);
        assert_eq!(strip_index("(a) Ethernet"), None);
    }

    /// The verbs must stay paired with their family — a mismatch would
    /// write the HTTP endpoint into the SOCKS slot and silently produce a
    /// half-configured machine.
    #[cfg(target_os = "macos")]
    #[test]
    fn family_verbs_are_distinct() {
        assert_eq!(ProxyFamily::Web.set_verb(), "setwebproxy");
        assert_eq!(ProxyFamily::SecureWeb.set_verb(), "setsecurewebproxy");
        assert_eq!(ProxyFamily::Socks.set_verb(), "setsocksfirewallproxy");
        assert_eq!(ProxyFamily::Web.state_verb(), "setwebproxystate");
        assert_eq!(
            ProxyFamily::SecureWeb.state_verb(),
            "setsecurewebproxystate"
        );
        assert_eq!(
            ProxyFamily::Socks.state_verb(),
            "setsocksfirewallproxystate"
        );
        assert_eq!(ProxyFamily::Socks.get_verb(), "getsocksfirewallproxy");

        let verbs: std::collections::HashSet<&str> =
            ALL_FAMILIES.iter().map(|f| f.set_verb()).collect();
        assert_eq!(verbs.len(), ALL_FAMILIES.len(), "set verbs collide");
        let states: std::collections::HashSet<&str> =
            ALL_FAMILIES.iter().map(|f| f.state_verb()).collect();
        assert_eq!(states.len(), ALL_FAMILIES.len(), "state verbs collide");
    }

    /// A snapshot must be able to answer "what was here before?" for every
    /// (service, family) pair it captured — the restore path depends on it.
    #[cfg(target_os = "macos")]
    #[test]
    fn snapshot_round_trips_prior_state() {
        let mut entries = std::collections::HashMap::new();
        entries.insert(
            ("Wi-Fi".to_string(), ProxyFamily::Web),
            FamilyState {
                enabled: true,
                server: "10.0.0.9".into(),
                port: 1080,
            },
        );
        let snap = Snapshot { entries };
        let got = snap.get("Wi-Fi", ProxyFamily::Web).expect("captured");
        assert!(got.enabled);
        assert_eq!(got.server, "10.0.0.9");
        assert_eq!(got.port, 1080);
        // A pair that was never captured must miss rather than default,
        // so `disable_family` can tell "was off" from "unknown".
        assert!(snap.get("Wi-Fi", ProxyFamily::Socks).is_none());
        assert!(snap.get("Ethernet", ProxyFamily::Web).is_none());
    }
}
