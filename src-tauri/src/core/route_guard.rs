// ============================================================================
// core/route_guard.rs — M9: defensive cleanup of TUN-related artefacts.
//
// Three things can linger after a crash / force-kill / power-loss:
//   1. The Wintun virtual NIC `flexclash-tun` (visible to the OS even
//      after the owning mihomo dies).
//   2. Routing-table entries mihomo added with `auto-route`: typically
//      `0.0.0.0/1` and `128.0.0.0/1` whose next-hop points into the
//      Wintun adapter. If the adapter is gone but the routes remain, the
//      host loses all default-route traffic.
//   3. Stale DNS policy / resolver overrides (rare on Win, common on
//      macOS/Linux — Phase 1 only ships Windows, so we no-op elsewhere).
//
// `sweep_residual_routes()` is called:
//   * At app boot, from `core::startup::sweep_residual_routes()`.
//   * Before enabling TUN (so a previous session's junk is gone first).
//   * Before disabling TUN (so we don't accidentally take down the host
//     route mid-transition).
//
// All operations are defensive: if a step fails (e.g. netsh is missing
// or the adapter is still in use), we log and keep going. The contract
// is "best effort" — the function never aborts.
// ============================================================================

/// Budget for every external helper the sweep shells out to.
///
/// The sweep runs inside the TUN transition, so an unbounded helper here is
/// what used to freeze the whole app: `netsh interface set interface` blocks
/// indefinitely when the adapter is still owned by a live process.
/// Five seconds is far beyond any healthy `route`/`netsh` round-trip.
///
/// The import is gated with the constant: on a platform that shells out to
/// nothing, an unconditional `use` is itself a warning, and CI runs
/// `clippy -D warnings`.
#[cfg(target_os = "windows")]
use std::time::Duration;
#[cfg(target_os = "windows")]
const SWEEP_TIMEOUT: Duration = Duration::from_secs(5);

/// Result of a full route/adapter sweep — the rich shape, carrying the
/// per-kind breakdown plus a diagnostic message.
///
/// Named `SweepResultFull`, not `SweepResult`, because `core::startup`
/// already exports a `SweepResult` (the M7-era `{ deleted, ok }`
/// projection kept for the `sweep_residual_routes` command). Two IPC
/// types cannot share one name — specta refuses to export them both —
/// and `Full` is the suffix the renderer has always used for this shape
/// (`src/services/tun.ts`), so the generated name matches it.
#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub struct SweepResultFull {
    /// How many routing-table entries were removed.
    pub deleted_routes: u32,
    /// How many virtual NICs were neutralised (disabled) — 0 on non-Windows.
    ///
    /// Disabling, not deleting: `netsh interface delete interface` does not
    /// exist on Windows 11, and an administratively disabled Wintun adapter
    /// takes no traffic and is reused by the next TUN session. The count is
    /// therefore "sweeps that had to touch the adapter", and is idempotent —
    /// re-running the sweep reports the same single adapter rather than piling up.
    pub deleted_adapters: u32,
    /// True when the sweep completed without raising any error.
    pub ok: bool,
    /// Diagnostic message (best-effort, never an error).
    pub message: String,
}

/// Reserved Wintun device name. Must match
/// `config::profile::TUN_DEVICE` so the GUI label is consistent.
pub const TUN_DEVICE_NAME: &str = "flexclash-tun";

/// Top-level entry point. Always returns a `SweepResultFull`; never panics.
pub fn sweep_residual_routes() -> SweepResultFull {
    let mut result = SweepResultFull {
        deleted_routes: 0,
        deleted_adapters: 0,
        ok: true,
        message: String::new(),
    };

    // NEVER tear down a live tunnel.
    //
    // The boot sweep used to run unconditionally, and it was the second way
    // "TUN shows on but nothing is proxied" happened: when a previous session's
    // elevated kernel had outlived the app, deleting its Wintun adapter and
    // split-default routes left a running kernel with nothing to route. If
    // anything answers on the controller port a kernel owns those artefacts
    // right now, so the safe move is to leave them alone — the caller (boot
    // reconciliation in `core::selfheal`) reclaims the orphan first and sweeps
    // afterwards.
    if crate::core::selfheal::controller_served() {
        result.message = "skipped: a kernel is serving the controller port".into();
        return result;
    }

    #[cfg(target_os = "windows")]
    {
        if let Err(e) = sweep_routes_windows(&mut result) {
            result.ok = false;
            result.message.push_str(&format!("routes: {e}; "));
        }
        if let Err(e) = sweep_adapter_windows(&mut result) {
            result.ok = false;
            result.message.push_str(&format!("adapter: {e}; "));
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        result
            .message
            .push_str("sweep is a no-op on non-Windows (Phase 1 Windows-only)");
    }

    if result.message.is_empty() {
        result.message = if result.deleted_routes + result.deleted_adapters > 0 {
            format!(
                "cleaned {} route(s), neutralised {} adapter(s)",
                result.deleted_routes, result.deleted_adapters
            )
        } else {
            "no residual artefacts".to_string()
        };
    }
    result
}

/// Best-effort removal of the TUN link itself.
///
/// Split out from [`sweep_residual_routes`] so the TUN *disable* path can
/// delete the device the elevated kernel owned *after* that kernel is gone,
/// without the generic "fix it now" sweep ever tearing down a live TUN.
///
/// On Linux a mihomo-created TUN device is non-persistent and the kernel
/// reaps it when the owning process exits, so this is belt-and-suspenders for
/// the SIGKILL/crash case. Unprivileged callers get a non-zero `ip` exit,
/// which is a silent no-op — never an error.
pub fn cleanup_tun_device() {
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("ip")
            .args(["link", "delete", TUN_DEVICE_NAME])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(target_os = "windows")]
    {
        // A Wintun adapter is a real network device and survives the kernel that
        // created it. Left *enabled* it keeps its IP and shows up in the adapter
        // list (and in resolver / binding choices) with no routes behind it, so
        // "TUN off" is not really off. Administratively disabling it is the one
        // documented, verified way to neutralise it — `netsh interface delete
        // interface` does not exist on Windows 11 (`找不到下列命令`), which is why the
        // old sweep silently never cleaned anything up.
        //
        // Best effort and bounded: without admin rights this is a no-op, and the
        // caller still reports honestly (see `sweep_adapter_windows`).
        let _ = crate::core::proc::run_with_timeout(
            "netsh",
            &[
                "interface",
                "set",
                "interface",
                TUN_DEVICE_NAME,
                "admin=disable",
            ],
            std::time::Duration::from_secs(5),
        );
    }
    #[cfg(target_os = "macos")]
    {
        // No-op on macOS: utun interfaces are owned by the kernel process and
        // disappear with it.
    }
}

// ---------------------------------------------------------------------------
// Is the tunnel *actually* installed?
// ---------------------------------------------------------------------------

/// The two OS-level artefacts a working Windows TUN has, both of which the
/// kernel installs itself while `tun.auto-route` is on.
///
/// Reported so the TUN state machine can stop declaring `On` purely because
/// *something* answers `GET /version` on 9091 — a probe that cannot tell the
/// elevated TUN kernel apart from the plain sidecar, an orphan from a previous
/// session, or a kernel that failed to create the device. That false positive
/// is precisely "TUN 开着但终端不走代理".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TunArtifacts {
    /// The `flexclash-tun` Wintun adapter exists.
    pub adapter: bool,
    /// The host's **default path** actually goes through the tunnel.
    ///
    /// Not "the two split-default routes exist": mihomo on Windows may install
    /// either the `0.0.0.0/1` + `128.0.0.0/1` pair *or* a single `0.0.0.0/0`
    /// route with metric 0 through the adapter (observed live: `0.0.0.0/0 ->
    /// 198.18.0.2` on `198.18.0.1`). Testing for only the pair produced a
    /// false alarm — "TUN on but no routes" — on a tunnel that measurably
    /// carried traffic. The question that matters is where the OS *sends*
    /// traffic, so it is asked directly (see `default_path_is_tun`).
    pub default_path: bool,
}

impl TunArtifacts {
    /// Both artefacts present. Non-Windows hosts report `true` for both: the
    /// Linux path has no `netsh`/`route` to interrogate here and must not be
    /// failed by a Windows-shaped probe.
    pub fn complete(&self) -> bool {
        self.adapter && self.default_path
    }
}

/// Probe the live system for the TUN artefacts (see [`TunArtifacts`]).
/// Best-effort: any helper that cannot run degrades to `false` for that
/// artefact rather than erroring, so the caller can simply retry.
pub fn tun_artifacts() -> TunArtifacts {
    #[cfg(target_os = "windows")]
    {
        TunArtifacts {
            adapter: tun_adapter_present(),
            default_path: default_path_is_tun(),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        TunArtifacts {
            adapter: true,
            default_path: true,
        }
    }
}

/// ifIndex of the `flexclash-tun` adapter, from a **locale-independent** column.
///
/// `netsh interface ipv4 show interfaces` prints the table the sweep needs, and
/// although its headers are localised, the row we match is keyed on our own
/// device name and the index is the first token:
///
/// ```text
/// Idx     Met         MTU          State                Name
///  15           0        1500  connected     flexclash-tun
/// ```
///
/// (`route print`'s "Interface List" cannot be used for this: it prints the
/// adapter *description*, which Wintun reports as `Meta Tunnel`, not the name we
/// configured.)
#[cfg(target_os = "windows")]
fn tun_interface_index() -> Option<u32> {
    let out = crate::core::proc::run_with_timeout(
        "netsh",
        &["interface", "ipv4", "show", "interfaces"],
        SWEEP_TIMEOUT,
    )
    .ok()?;
    if out.timed_out || !out.success {
        return None;
    }
    out.stdout.lines().find_map(|line| {
        if !line.contains(TUN_DEVICE_NAME) {
            return None;
        }
        line.split_whitespace().next()?.parse::<u32>().ok()
    })
}

/// Does the OS route public traffic into our adapter?
///
/// This asks Windows itself (`GetBestInterface`) instead of pattern-matching a
/// route shape, so it holds whichever form `auto-route` produced, and it also
/// tells the truth when a competing default route (a VPN, a second NIC) wins and
/// TUN really is not carrying traffic.
///
/// Falls back to the routing-table heuristic if the IpHelper call is unavailable.
#[cfg(target_os = "windows")]
fn default_path_is_tun() -> bool {
    use windows::Win32::NetworkManagement::IpHelper::GetBestInterface;

    let Some(idx) = tun_interface_index() else {
        return tun_default_route_present();
    };
    // 1.1.1.1: any public destination works, and every octet is equal so the
    // byte-order question does not arise.
    let mut best: u32 = 0;
    // SAFETY: `best` is a valid out-parameter for the duration of the call.
    let rc = unsafe { GetBestInterface(0x0101_0101, &mut best) };
    if rc == 0 && best != 0 {
        best == idx
    } else {
        tun_default_route_present()
    }
}

/// Routing-table fallback for [`default_path_is_tun`]: is there a default route
/// whose next hop is a mihomo TUN address?
#[cfg(target_os = "windows")]
fn tun_default_route_present() -> bool {
    match crate::core::proc::run_with_timeout("route", &["print", "-4"], SWEEP_TIMEOUT) {
        Ok(out) if out.success => !parse_auto_route_rows(&out.stdout).is_empty(),
        _ => false,
    }
}

#[cfg(target_os = "windows")]
fn tun_adapter_present() -> bool {
    match crate::core::proc::run_with_timeout(
        "netsh",
        &["interface", "show", "interface"],
        SWEEP_TIMEOUT,
    ) {
        Ok(out) if out.success => out.stdout.lines().any(|l| l.contains(TUN_DEVICE_NAME)),
        _ => false,
    }
}
// ---------------------------------------------------------------------------
// Windows: routes
// ---------------------------------------------------------------------------

/// One split-default row from `route print -4` that we consider ours.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoRoute {
    pub destination: String,
    pub netmask: String,
    pub gateway: String,
}

/// Parse the Active Routes table of `route print -4` and return the rows
/// mihomo's `auto-route` adds.
///
/// Windows prints that table as **dotted quads**, never CIDR:
///
/// ```text
/// Network Destination        Netmask          Gateway       Interface  Metric
///           0.0.0.0        128.0.0.0         10.0.0.1         10.0.0.2     10
///        128.0.0.0        128.0.0.0         10.0.0.1         10.0.0.2     10
/// ```
///
/// So `0.0.0.0/1` is `0.0.0.0` + mask `128.0.0.0`, and `128.0.0.0/1` is
/// `128.0.0.0` + mask `128.0.0.0`.
///
/// This replaces a matcher that tested `line.starts_with("0.0.0.0/1")` —
/// a prefix `route print` can never emit. The sweep therefore matched
/// nothing, ever, and silently left the two split-default routes behind
/// after a crash. Those routes point at a Wintun adapter that no longer
/// exists, which takes the host's default route with them.
///
/// A row is only returned when the next hop looks like a TUN adapter, so a
/// real default gateway is never deleted.
#[cfg(any(target_os = "windows", test))]
pub fn parse_auto_route_rows(text: &str) -> Vec<AutoRoute> {
    let mut out = Vec::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 3 {
            continue;
        }
        let (destination, netmask, gateway) = (cols[0], cols[1], cols[2]);
        // Two shapes are ours:
        //   * the split-default pair `0.0.0.0/1` + `128.0.0.0/1`, and
        //   * a single full default `0.0.0.0/0` through the adapter, which is
        //     what mihomo actually installs on Windows (observed live:
        //     `0.0.0.0 0.0.0.0 198.18.0.2 198.18.0.1 0`).
        // Missing the second shape is why the sweep left the host's default
        // route pointing into a dead Wintun adapter after a crash, and why the
        // TUN health check cried wolf on a working tunnel.
        let is_split_default =
            (destination == "0.0.0.0" || destination == "128.0.0.0") && netmask == "128.0.0.0";
        let is_full_default = destination == "0.0.0.0" && netmask == "0.0.0.0";
        if !(is_split_default || is_full_default) {
            continue;
        }
        let next_hop_is_tun = if is_full_default {
            // Strict on purpose. A full default is the one route whose deletion
            // takes the host off the network, and `192.168.*` / `10.*` are
            // ordinary LAN gateways: matching them here would delete the real
            // default route. 198.18.0.0/15 is the benchmarking block mihomo uses
            // for its TUN address and 169.254/16 is Wintun's link-local, so
            // neither can be a legitimate physical gateway.
            gateway.starts_with("198.18.")
                || gateway.starts_with("198.19.")
                || gateway.starts_with("169.254.")
        } else {
            gateway.starts_with("169.254.")   // Wintun link-local
                || gateway.starts_with("10.0.0.")                    // Wintun default
                || gateway.starts_with("192.168.")
                || gateway.starts_with("198.18.")                    // mihomo inet4-address
                || gateway.starts_with("198.19.")
                || gateway == "0.0.0.0"
                || gateway.eq_ignore_ascii_case("on-link")
        };
        if !next_hop_is_tun {
            continue;
        }
        out.push(AutoRoute {
            destination: destination.to_string(),
            netmask: netmask.to_string(),
            gateway: gateway.to_string(),
        });
    }
    out
}

#[cfg(target_os = "windows")]
fn sweep_routes_windows(result: &mut SweepResultFull) -> std::io::Result<()> {
    // Look for the two split-default routes mihomo adds when auto-route is
    // on, then issue one `route delete` per matching row.
    let out = crate::core::proc::run_with_timeout("route", &["print", "-4"], SWEEP_TIMEOUT)?;
    if out.timed_out {
        result.ok = false;
        result.message.push_str("route print timed out; ");
        return Ok(());
    }
    if !out.success {
        // Non-fatal: return ok so the rest of the sweep still runs.
        return Ok(());
    }
    for row in parse_auto_route_rows(&out.stdout) {
        // Delete by destination + mask + gateway. The gateway is what keeps this
        // from touching a *different* `0.0.0.0/0` row: `route delete 0.0.0.0 mask
        // 0.0.0.0` alone would remove every default route, including the real
        // one, and take the host off the network.
        let del = crate::core::proc::run_with_timeout(
            "route",
            &[
                "delete",
                row.destination.as_str(),
                "mask",
                row.netmask.as_str(),
                row.gateway.as_str(),
            ],
            SWEEP_TIMEOUT,
        );
        if let Ok(d) = del {
            if d.success {
                result.deleted_routes += 1;
            } else if d.timed_out {
                result.ok = false;
                result.message.push_str("route delete timed out; ");
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Windows: Wintun virtual NIC
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
fn sweep_adapter_windows(result: &mut SweepResultFull) -> std::io::Result<()> {
    // Use `netsh interface show interface` to find a row whose name is
    // exactly "flexclash-tun". If found, disable it (see below for why the old
    // `interface delete interface` step was removed).
    let out = crate::core::proc::run_with_timeout(
        "netsh",
        &["interface", "show", "interface"],
        SWEEP_TIMEOUT,
    )?;
    if out.timed_out {
        result.ok = false;
        result.message.push_str("netsh show interface timed out; ");
        return Ok(());
    }
    if !out.success {
        return Ok(());
    }
    let mut found = false;
    for line in out.stdout.lines() {
        // The display table uses a fixed column layout, but the name
        // appears in a known position when the adapter is `Enabled`.
        // We do a simple substring match: if the device name is on the
        // line, treat as found.
        if line.contains(TUN_DEVICE_NAME) {
            found = true;
            break;
        }
    }
    if !found {
        return Ok(());
    }
    // Best-effort, admin-only, and each call is bounded — `netsh` can block
    // indefinitely while an adapter is still held open by a live process, and
    // that is exactly the hang this sweep used to inflict on the TUN transition.
    //
    // There is deliberately **no delete step**. `netsh interface delete
    // interface` does not exist (verified on Windows 11: `找不到下列命令`), and the
    // earlier code shelled out to it anyway — so every sweep "failed" silently
    // and a stale Wintun adapter survived forever. Deleting the device is not
    // needed for correctness either: an administratively **disabled** adapter
    // takes no traffic, holds no route and is reused (re-enabled) by the next
    // Wintun session under the same name. Disabling is the operation that
    // actually neutralises the leftover.
    let disable = crate::core::proc::run_with_timeout(
        "netsh",
        &[
            "interface",
            "set",
            "interface",
            TUN_DEVICE_NAME,
            "admin=disable",
        ],
        SWEEP_TIMEOUT,
    );
    match disable {
        Ok(d) if d.timed_out => {
            result.ok = false;
            result.message.push_str("netsh disable timed out; ");
        }
        Ok(d) if d.success => result.deleted_adapters += 1,
        // Honest reporting: changing an interface state requires administrator
        // rights and FlexClash runs `asInvoker`, so this is the expected outcome
        // in the common case. Silence here is what hid it.
        Ok(d) => {
            result.ok = false;
            let hint = d.stderr.trim();
            result.message.push_str(&format!(
                "netsh set interface {TUN_DEVICE_NAME} admin=disable exited {:?}{} (needs admin?); ",
                d.code,
                if hint.is_empty() {
                    String::new()
                } else {
                    format!(": {hint}")
                },
            ));
        }
        Err(e) => {
            result.ok = false;
            result
                .message
                .push_str(&format!("netsh set interface failed: {e}; "));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests (do not actually call netsh; just construct a fake SweepResultFull
// to prove the wire contract is stable).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_is_idempotent_and_returns_sensible_result() {
        // Call twice in a row: the second call must not do anything new, and the
        // type must serialise. `ok` is deliberately not asserted: on a developer
        // machine that still carries a leftover `flexclash-tun` adapter the sweep
        // legitimately reports `ok = false` (changing an interface needs admin,
        // and the app runs `asInvoker`). What must hold is that repeating it is
        // harmless and the wire shape is stable.
        let r1 = sweep_residual_routes();
        let r2 = sweep_residual_routes();
        // Repeating the sweep must never claim to have cleaned more than the
        // first pass did — the artefacts are gone (or were never removable).
        assert!(r2.deleted_routes + r2.deleted_adapters <= r1.deleted_routes + r1.deleted_adapters);
        let json = serde_json::to_string(&r1).unwrap();
        assert!(json.contains("\"deleted_routes\""));
        assert!(json.contains("\"deleted_adapters\""));
        assert!(json.contains("\"ok\""));
    }

    #[test]
    fn sweep_result_full_serialises_with_the_keys_the_ui_reads() {
        // The renderer reads `deleted_routes` / `deleted_adapters` /
        // `message` off `sweep_tun_routes` and `TunStatus.last_sweep`
        // (`src/services/tun.ts`). Guard the field names against an
        // accidental rename.
        let r = SweepResultFull {
            deleted_routes: 0,
            deleted_adapters: 0,
            ok: true,
            message: String::new(),
        };
        let v = serde_json::to_value(&r).unwrap();
        assert!(v.get("deleted_routes").is_some());
        assert!(v.get("deleted_adapters").is_some());
        assert!(v.get("ok").is_some());
        assert!(v.get("message").is_some());
        assert!(v.get("ok").unwrap().as_bool().unwrap());
    }

    /// Real `route print -4` output (dotted quads), with the two
    /// split-default routes mihomo adds while TUN is up.
    const SAMPLE_ROUTE_PRINT: &str = "\
===========================================================================
IPv4 Route Table
===========================================================================
Active Routes:
Network Destination        Netmask          Gateway       Interface  Metric
          0.0.0.0          0.0.0.0      192.168.1.1     192.168.1.20     25
          0.0.0.0        128.0.0.0         198.18.0.1       198.18.0.2      1
        127.0.0.0        255.0.0.0         On-link         127.0.0.1    331
        128.0.0.0        128.0.0.0         198.18.0.1       198.18.0.2      1
        192.168.1.0    255.255.255.0         On-link      192.168.1.20    281
        224.0.0.0        240.0.0.0         On-link         127.0.0.1    331
===========================================================================
Persistent Routes:
  None
";

    #[test]
    fn parses_the_two_split_default_routes() {
        let rows = parse_auto_route_rows(SAMPLE_ROUTE_PRINT);
        assert_eq!(
            rows.len(),
            2,
            "expected exactly the 0.0.0.0/1 + 128.0.0.0/1 pair, got {rows:?}"
        );
        assert_eq!(rows[0].destination, "0.0.0.0");
        assert_eq!(rows[0].netmask, "128.0.0.0");
        assert_eq!(rows[0].gateway, "198.18.0.1");
        assert_eq!(rows[1].destination, "128.0.0.0");
        assert_eq!(rows[1].netmask, "128.0.0.0");
    }

    #[test]
    fn never_touches_the_real_default_route() {
        // The host's own default route is `0.0.0.0 / 0.0.0.0` via the physical
        // gateway. Deleting it would take the machine off the network, so this is
        // the one assertion that must never regress.
        let rows = parse_auto_route_rows(SAMPLE_ROUTE_PRINT);
        assert!(
            rows.iter().all(|r| r.gateway != "192.168.1.1"),
            "the real gateway was selected for deletion: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.netmask == "0.0.0.0"),
            "a physical /0 default route was selected: {rows:?}"
        );
    }

    /// The table observed on Windows 11 while TUN was up and measurably working
    /// (`curl` through the tunnel returned 204 without any system proxy).
    /// Note: **no split-default pair** — mihomo installed a single full default
    /// with metric 0 through the adapter.
    const LIVE_TUN_ROUTE_PRINT: &str = "\
Interface List
 15...........................Meta Tunnel
 16...10 ff e0 cd 35 8a ......Realtek Gaming 2.5GbE Family Controller #2

IPv4 Route Table
===========================================================================
Active Routes:
Network Destination        Netmask          Gateway       Interface  Metric
          0.0.0.0          0.0.0.0      192.168.0.1     192.168.0.19     25
          0.0.0.0          0.0.0.0       198.18.0.2       198.18.0.1      0
        127.0.0.0        255.0.0.0         On-link         127.0.0.1    331
      192.168.0.0    255.255.255.0         On-link      192.168.0.19    281
===========================================================================
Persistent Routes:
  None
";

    #[test]
    fn parses_the_full_default_route_mihomo_actually_installs() {
        // Regression guard: requiring the `0.0.0.0/1 + 128.0.0.0/1` pair made the
        // sweep miss this route (so a crash left the host's default path pointing
        // into a dead adapter) and made the TUN health check report "no routes"
        // on a tunnel that was demonstrably carrying traffic.
        let rows = parse_auto_route_rows(LIVE_TUN_ROUTE_PRINT);
        assert_eq!(rows.len(), 1, "expected exactly the TUN default: {rows:?}");
        assert_eq!(rows[0].destination, "0.0.0.0");
        assert_eq!(rows[0].netmask, "0.0.0.0");
        assert_eq!(rows[0].gateway, "198.18.0.2");
    }

    #[test]
    fn a_lan_default_gateway_is_never_mistaken_for_a_full_default() {
        // The strict whitelist for the /0 shape: 10.* and 192.168.* are ordinary
        // LAN gateways, and matching them would delete the real default route.
        let lan = "          0.0.0.0          0.0.0.0       192.168.1.1     192.168.1.20     25\n\
                           0.0.0.0          0.0.0.0          10.0.0.1      10.0.0.9      10\n";
        assert!(
            parse_auto_route_rows(lan).is_empty(),
            "a physical /0 default was selected for deletion"
        );
    }

    #[test]
    fn cidr_notation_is_not_matched() {
        // Guards the exact regression this parser was written for: the old
        // code matched on a literal "0.0.0.0/1" prefix, which `route print`
        // never emits — so the sweep was a silent no-op.
        let cidr_style = "0.0.0.0/1      198.18.0.1     198.18.0.2    198.18.0.1/30    10\n\
                          128.0.0.0/1    198.18.0.1     198.18.0.2    198.18.0.1/30    10\n";
        assert!(
            parse_auto_route_rows(cidr_style).is_empty(),
            "CIDR-shaped input must not be treated as a route table row"
        );
    }

    #[test]
    fn leaves_split_defaults_on_a_foreign_gateway_alone() {
        let foreign = "          0.0.0.0        128.0.0.0          8.8.8.8      10.0.0.9      1\n\
                                128.0.0.0        128.0.0.0          8.8.8.8      10.0.0.9      1\n";
        assert!(
            parse_auto_route_rows(foreign).is_empty(),
            "deleted a non-TUN split default"
        );
    }

    #[test]
    fn parser_tolerates_a_truncated_table() {
        // `route print` is also invoked while the table is being rewritten;
        // a half-written row must be ignored rather than panic.
        assert!(parse_auto_route_rows("          0.0.0.0\n").is_empty());
        assert!(parse_auto_route_rows("").is_empty());
    }
}
