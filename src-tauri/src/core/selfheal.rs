// ============================================================================
// core/selfheal.rs — reconcile OS-level state that must never outlive us.
//
// THE BUG THIS MODULE EXISTS FOR
// ------------------------------
// FlexClash writes two pieces of *persistent* OS state while it runs:
//
//   1. `HKCU\...\Internet Settings\ProxyEnable = 1` + `ProxyServer =
//      127.0.0.1:7897`   (the system proxy), and
//   2. a Wintun adapter plus split-default routes (TUN mode).
//
// Both survive the process. `core::shutdown` restores them on a *clean* exit,
// but a crash, a `taskkill`, or Windows logging off (no `CloseRequested`, the
// process is simply torn down) skips that handler entirely. The next boot then
// starts with `ProxyEnable=1` pointing at a port nothing is listening on, so
// **the machine has no network until the user opens FlexClash** — and when they
// do, the UI faithfully displays the stale registry value as "proxy is on",
// which reads like the app turned the proxy on by itself.
//
// Two independent defences, because either one alone leaves a window:
//
//   * `release_on_exit` — restore the proxy from every exit path we can hook
//     (`RunEvent::Exit`, `RunEvent::ExitRequested`, a Windows session-end
//     subclass, and the panic hook).
//   * `reconcile_at_boot` — on the next start, before the UI reads anything,
//     detect the residue and repair it: a loopback proxy nobody is serving is
//     ours and is stale, so it is switched off; a kernel that is still holding
//     the controller port from a previous session is reclaimed so the state
//     machine starts from a clean slate.
//
// Both are deliberately conservative: a *non-loopback* `ProxyServer` (corporate
// proxy, LAN) belongs to somebody else and is never touched.
// ============================================================================

use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::config::profile::RESERVED_CONTROLLER;
use crate::core::elevate;
use crate::core::sidecar::{self, SidecarHandle};
use crate::events::SYSTEM_PROXY_CHANGED;
use crate::proxy;

/// Connect timeout for every liveness probe in this module. Loopback
/// connects either succeed in microseconds or fail immediately; anything
/// slower than this is not a kernel we want to wait on.
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// How long boot reconciliation waits for a leftover kernel to let go of the
/// controller port before giving up and telling the user.
const RECLAIM_BUDGET: Duration = Duration::from_secs(5);

/// Is anything answering TCP on the reserved controller port (`127.0.0.1:9091`)?
///
/// Deliberately a bare TCP connect rather than `GET /version`: this is asked
/// by `route_guard` on every sweep and by boot reconciliation, and the only
/// question that matters is "does somebody own this port".
pub fn controller_served() -> bool {
    addr_served(RESERVED_CONTROLLER)
}

/// Is `port` served on loopback?
pub fn loopback_served(port: u16) -> bool {
    addr_served(&format!("127.0.0.1:{port}"))
}

fn addr_served(addr: &str) -> bool {
    let Ok(sa) = addr.parse::<SocketAddr>() else {
        return false;
    };
    TcpStream::connect_timeout(&sa, PROBE_TIMEOUT).is_ok()
}

/// Block (bounded) until nothing answers on the controller port.
///
/// Needed right after a kernel is terminated: `TerminateProcess` returns before
/// the OS finishes closing its listening socket, and `route_guard` refuses to
/// sweep while the port is served. Without this pause, "关闭 TUN" could leave the
/// split-default routes behind — a leftover `0.0.0.0/1` route pointing at a
/// dead adapter is exactly the network blackout this module exists to prevent.
///
/// Returns `true` when the port is free.
pub fn wait_controller_released(budget: Duration) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        if !controller_served() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---------------------------------------------------------------------------
// Boot reconciliation
// ---------------------------------------------------------------------------

/// What `reconcile_at_boot` did, for the boot log.
#[derive(Debug, Default, Clone)]
pub struct BootReport {
    /// A stale loopback system proxy was switched off.
    pub released_proxy: bool,
    /// A kernel left over from a previous session was reclaimed.
    pub reclaimed_kernel: bool,
    /// Human-readable lines explaining each action (empty when clean).
    pub notes: Vec<String>,
}

impl BootReport {
    fn clean() -> Self {
        Self::default()
    }
}

/// Repair state left behind by an unclean exit. Call this **first** in
/// `setup`, before the renderer can read `get_system_proxy_status` / the
/// per-second `app-state://sync` snapshot — otherwise the UI briefly (or
/// permanently) shows the stale value as fact.
pub fn reconcile_at_boot<R: Runtime>(app: &AppHandle<R>) -> BootReport {
    let mut report = BootReport::clean();

    if let Some(note) = release_stale_system_proxy() {
        report.released_proxy = true;
        report.notes.push(note);
    }
    // A snapshot whose value is no longer ours (the user set their own proxy
    // or turned it off) must not be consulted later, or the next toggle would
    // restore a configuration from a previous session instead of the current
    // one. `release_stale_system_proxy` already cleared it when it restored.
    if let Some(note) = proxy::prune_stale_snapshot() {
        report.notes.push(note);
    }
    if let Some(note) = reclaim_orphan_kernel() {
        report.reclaimed_kernel = true;
        report.notes.push(note);
    }

    for note in &report.notes {
        let line = format!("[selfheal] {note}");
        eprintln!("{line}");
        if let Some(h) = app.try_state::<SidecarHandle>() {
            h.push_log(line.clone());
        }
        let _ = app.emit(crate::events::KERNEL_LOG, line);
    }
    if report.released_proxy {
        // The renderer may already be mounted in a warm-start scenario; this
        // is what keeps the toggle honest.
        let _ = app.emit(
            SYSTEM_PROXY_CHANGED,
            serde_json::json!({
                "enabled": false,
                "port": Option::<u16>::None,
                "source": "selfheal",
            }),
        );
    }
    report
}

/// Switch the system proxy off when it is provably residue.
///
/// "Provably" means all three of:
///   * `ProxyEnable = 1`,
///   * `ProxyServer` is a **loopback** endpoint (so FlexClash wrote it — see
///     `proxy::loopback_endpoint_port`), and
///   * nothing is listening on that port (so the loopback proxy has no backend
///     and every WinINET consumer is dead in the water).
///
/// If something *is* listening we leave it alone: a live endpoint means the
/// setting is doing its job, and "the app is not running" is not proof that the
/// proxy is stale.
pub fn release_stale_system_proxy() -> Option<String> {
    let status = proxy::query_system_proxy_status()?;
    if !status.enabled {
        return None;
    }
    let port = proxy::loopback_endpoint_port(&status.server)?;
    if loopback_served(port) {
        return None;
    }
    match proxy::disable_system_proxy() {
        Ok(()) => Some(format!(
            "released a stale system proxy: ProxyEnable=1 -> 127.0.0.1:{port}, \
             but nothing is listening there (left behind by an unclean exit). \
             Network restored."
        )),
        Err(e) => Some(format!(
            "FAILED to release the stale system proxy (127.0.0.1:{port}): {e}. \
             The machine may stay offline until this is fixed by hand."
        )),
    }
}

/// Kill a kernel that is still holding the controller port at startup.
///
/// A leftover kernel is never something *this* process launched (we are in
/// `setup`, nothing has started yet) and the app is single-instance, so it is
/// always a previous session's residue. Leaving it in place is what produced
/// two separate failures: the TUN state machine's `/version` probe mistook it
/// for the kernel it had just spawned ("TUN is on" while nothing was routed),
/// and `sidecar::start` lost the port race and crash-looped.
pub fn reclaim_orphan_kernel() -> Option<String> {
    if !controller_served() {
        return None;
    }
    match elevate::clear_stale_kernel_quiet(RECLAIM_BUDGET) {
        Ok(()) => Some(format!(
            "reclaimed a kernel left over from a previous session \
             ({RESERVED_CONTROLLER} was still bound)"
        )),
        Err(e) => Some(format!("{RESERVED_CONTROLLER} is already in use: {e}")),
    }
}

// ---------------------------------------------------------------------------
// Exit release
// ---------------------------------------------------------------------------

/// Restore every piece of persistent OS state this process owns. Idempotent and
/// bounded: safe to call from several exit paths in a row.
///
/// Order matters and mirrors `core::shutdown`: the system proxy is released
/// *before* the kernel dies, so no WinINET consumer ever sees a proxy pointing
/// at a closed port.
pub fn release_on_exit<R: Runtime>(app: &AppHandle<R>) {
    if let Err(e) = proxy::disable_system_proxy() {
        eprintln!("[selfheal] WARNING: could not restore the system proxy: {e}");
    }

    // The elevated TUN kernel is *not* in the job object (job assignment cannot
    // cross the UAC boundary), so it has to be retired explicitly or it keeps
    // 9091/7897 and its routes after we are gone.
    if let Err(e) = elevate::stop_elevated_mihomo() {
        eprintln!("[selfheal] elevated kernel stop reported: {e}");
    }

    // Stop writing history before anything below removes files. Bounded: the
    // sampler polls its cancel flag inside its own sleep, so this normally
    // returns in well under a second; the timeout only guarantees we do not
    // hang the exit path on a wedged SQLite call.
    if let Some(state) = app.try_state::<crate::store::sampler::SamplerHandle>() {
        let sampler = state.inner().clone();
        if !sampler.cancel_and_wait_blocking(std::time::Duration::from_millis(750)) {
            eprintln!("[selfheal] history sampler did not stop within 750 ms; continuing exit");
        }
    }

    if let Some(state) = app.try_state::<SidecarHandle>() {
        let handle = state.inner().clone();
        let _ = handle.try_kill();
    }
    sidecar::hard_cleanup();
}

/// Panic-path release: same work, no `AppHandle` required.
///
/// Release builds use `panic = "abort"`, so a panic tears the process down
/// without unwinding — the hook is the only chance to put the registry back.
pub fn release_on_panic() {
    let _ = proxy::disable_system_proxy();
    sidecar::hard_cleanup();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_rejects_garbage_and_closed_ports() {
        assert!(!addr_served("not-an-address"));
        // Port 1 on loopback is not going to be listening in a test sandbox.
        assert!(!addr_served("127.0.0.1:1"));
    }

    #[test]
    fn boot_report_default_is_clean() {
        let r = BootReport::clean();
        assert!(!r.released_proxy);
        assert!(!r.reclaimed_kernel);
        assert!(r.notes.is_empty());
    }
}
