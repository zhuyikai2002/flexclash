// ============================================================================
// core/tun.rs — M9 TUN mode state machine.
//
// What this module owns
// ---------------------
// 1. A serialised state machine (Disabled -> Enabling -> Active ->
//    Disabling) so two concurrent `enable_tun()` calls cannot race.
// 2. The sequence of side-effects when flipping TUN on:
//      a. Persist the tun block to the active config (config::profile).
//      b. Sweep residual routes (defensive).
//      c. Request elevation via core::elevate (which ShellExecuteExW's
//         the mihomo binary as a separate process, runas).
//      d. Wait for the elevated mihomo to publish its REST API on
//         EXPECTED_CONTROLLER_PORT and report TUN state via /version
//         and the runtime tun-flag.
//      e. If any step fails, roll back: re-stop the elevated child,
//         strip the tun block, sweep again, and surface the error.
// 3. The sequence when flipping TUN off:
//      a. Tell the running mihomo to reload config (PUT /configs?force=true).
//         Mihomo drops TUN on its own when the new yaml has no `tun:`.
//      b. Wait for the Wintun adapter to disappear (best-effort poll).
//      c. Sweep residual routes.
//      d. On failure, leave the config with `tun: enable: false` so a
//         subsequent boot will not loop.
//
// Why a separate `core::elevate` module
// ------------------------------------
// Elevation via `ShellExecuteExW(verb="runas")` is platform-specific,
// needs a careful handle-release, and the UAC dialog is a *blocking*
// call that must not hold the tun mutex. The TUN module owns the
// state machine; elevation only owns "spawn an elevated child and
// report its PID/port".
// ============================================================================

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::config::profile::{self, ProfileStorage, TunAdvanced, TunPatchOutcome};
use crate::core::route_guard;
use crate::error::{AppError, Result};
use crate::events::TUN_STATE_CHANGED;

/// Public TUN state, serialised both to the frontend (event payload) and
/// the `get_tun_state` Tauri command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum TunState {
    /// User has TUN off (default).
    Off,
    /// Enable request is in flight (writing config, sweeping, requesting
    /// elevation). UI should show a spinner.
    Enabling,
    /// Elevated mihomo is up and reported TUN active.
    On,
    /// Disable request is in flight (reloading config, sweeping).
    Disabling,
    /// The most recent transition failed. The user-visible reason is
    /// stored alongside (e.g. "UAC cancelled", "elevated mihomo did
    /// not become healthy in 8s"). `last_error` is a separate field
    /// so the UI can keep showing the state badge while the toast
    /// fades.
    Failed,
}

impl TunState {
    pub fn as_str(self) -> &'static str {
        match self {
            TunState::Off => "off",
            TunState::Enabling => "enabling",
            TunState::On => "on",
            TunState::Disabling => "disabling",
            TunState::Failed => "failed",
        }
    }
}

/// True while TUN owns the controller (9091) and mixed (7897) ports —
/// `Enabling` (elevated child launching) or `On` (elevated child serving).
///
/// This is the single predicate every "must not start the regular sidecar"
/// guard uses. While it is true, spawning `target/debug/mihomo` would fight
/// the elevated TUN kernel for the same sockets, and the forced exit would be
/// misclassified as a crash by the supervisor.
///
/// Returns `false` if the manager is not registered (very early boot / tests),
/// so the normal non-TUN path is never blocked.
pub fn owns_ports<R: Runtime>(app: &AppHandle<R>) -> bool {
    match app.try_state::<TunManager>() {
        Some(mgr) => {
            let state = mgr.status().state;
            let active = matches!(state, TunState::Enabling | TunState::On);
            if active {
                eprintln!("[tun-guard] owns_ports = true (state: {:?})", state);
            }
            active
        }
        None => {
            eprintln!(
                "[tun-guard] owns_ports: TunManager not managed yet (very early boot / tests)"
            );
            false
        }
    }
}

/// True only once the elevated TUN kernel is healthy and serving 9091/7897
/// (`TunState::On`).
///
/// Distinct from [`owns_ports`], which also covers the `Enabling` window where
/// the elevated child is still binding and the controller may not answer yet.
/// This is the predicate the UI/data-plane uses to decide "the kernel is up".
pub fn is_on<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.try_state::<TunManager>()
        .map(|mgr| mgr.status().state == TunState::On)
        .unwrap_or(false)
}

/// Wait — bounded — for the OS-level TUN artefacts to appear after the elevated
/// kernel reported healthy, and turn a missing one into an actionable warning.
///
/// `auto-route` publishes the adapter and the default path a moment *after* the
/// controller answers, so a single immediate check would produce false alarms;
/// three seconds is far beyond the observed install time and still short enough
/// to keep the toggle responsive.
///
/// Returns `Some(warning)` when the tunnel is not really carrying traffic. It
/// does **not** fail the transition: a kernel that answers and whose TUN is
/// half-installed is still a working proxy for WinINET clients, and forcing the
/// user back to `Failed` would be a regression. Reporting it is the point —
/// silently claiming "已启用" is what made this hard to diagnose.
fn wait_for_tun_artifacts<R: Runtime>(app: &AppHandle<R>) -> Option<String> {
    const BUDGET: std::time::Duration = std::time::Duration::from_millis(3_000);
    const STEP: std::time::Duration = std::time::Duration::from_millis(150);

    let deadline = std::time::Instant::now() + BUDGET;
    let mut seen = route_guard::tun_artifacts();
    while !seen.complete() && std::time::Instant::now() < deadline {
        std::thread::sleep(STEP);
        seen = route_guard::tun_artifacts();
    }
    if seen.complete() {
        return None;
    }

    let missing = match (seen.adapter, seen.default_path) {
        (false, false) => "虚拟网卡 flexclash-tun 和经过 TUN 的默认路由",
        (false, true) => "虚拟网卡 flexclash-tun",
        (true, false) => "经过 TUN 的默认路由（Windows 没有把公网流量发给 TUN）",
        // Unreachable: `complete()` already returned true above.
        (true, true) => "TUN 工件",
    };
    let msg = format!(
        "TUN 内核已启动，但没有检测到{missing}：只有走系统代理的程序生效，\
         终端 / WSL / 游戏等直连流量不会被接管。请查看内核日志（可能是权限或网卡未创建）。"
    );
    lifecycle_log(app, &format!("TUN artifacts missing: {msg}"));
    Some(msg)
}

#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct TunStatus {
    pub state: TunState,
    pub enabled: bool,
    pub device: String,
    pub last_error: Option<String>,
    pub last_changed_at_ms: i64,
    /// Last sweep outcome (richer than the M7 contract; UI may use the
    /// `message` field to render a small status hint).
    pub last_sweep: Option<route_guard::SweepResultFull>,
}

impl Default for TunStatus {
    fn default() -> Self {
        TunStatus {
            state: TunState::Off,
            enabled: false,
            device: profile::TUN_DEVICE.to_string(),
            last_error: None,
            last_changed_at_ms: 0,
            last_sweep: None,
        }
    }
}

/// Push one `[TUN_LIFECYCLE]` line to stderr, to the persisted
/// `runtime.log`, and to the renderer's kernel-log channel.
///
/// The crate deliberately has **no** `log` facade (and this change does not
/// add one), so the observability budget is spent on the channel that already
/// exists: `core::sidecar::SidecarHandle::push_log` + the `kernel://log`
/// event the UI renders. That means a wedged transition is visible in the
/// app itself, not only in a terminal someone has to attach.
pub fn lifecycle_log<R: Runtime>(app: &AppHandle<R>, line: &str) {
    let line = format!("[TUN_LIFECYCLE] {line}");
    eprintln!("{line}");
    if let Some(handle) = app.try_state::<crate::core::sidecar::SidecarHandle>() {
        handle.push_log(line.clone());
    }
    let _ = app.emit(crate::events::KERNEL_LOG, line);
}

/// RAII claim on the single-transition slot.
///
/// This replaces the `gate: Mutex<()>` that used to be held for the *entire*
/// `enable` / `disable` body. Those bodies shell out (`taskkill`, `route`,
/// `netsh`) and sleep for hundreds of milliseconds at a time, so holding a
/// mutex across them meant a single wedged helper froze every future TUN
/// transition *permanently*. Mutual exclusion is unchanged — it is now a
/// flag we own rather than a lock we sit on — and dropping the guard logs
/// the release, so "the transition never finished" is distinguishable from
/// "the transition never started" in the trace.
struct TransitionGuard<'a, R: Runtime> {
    flag: &'a AtomicBool,
    app: &'a AppHandle<R>,
    label: &'static str,
}

impl<'a, R: Runtime> TransitionGuard<'a, R> {
    /// Take the slot, or `None` when a transition is already running.
    fn claim(flag: &'a AtomicBool, app: &'a AppHandle<R>, label: &'static str) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self { flag, app, label })
    }
}

impl<R: Runtime> Drop for TransitionGuard<'_, R> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
        lifecycle_log(
            self.app,
            &format!("Released transition slot ({})", self.label),
        );
    }
}

/// Shared, behind-a-mutex state. All transitions go through
/// `transition()`, which is the only method that takes the lock and
/// mutates. We never hold the lock across `.await` (no async in here).
pub struct TunManager {
    inner: Mutex<TunStatus>,
    /// Single-transition token: only one `enable`/`disable` body at a time
    /// across the whole process.
    ///
    /// Deliberately an `AtomicBool` rather than a `Mutex<()>` held for the
    /// duration of a transition — see [`TransitionGuard`].
    in_flight: AtomicBool,
}

impl TunManager {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(TunStatus::default()),
            in_flight: AtomicBool::new(false),
        }
    }

    pub fn snapshot(&self) -> TunStatus {
        self.inner.lock().expect("tun mutex poisoned").clone()
    }

    fn set_state(&self, new_state: TunState, last_error: Option<String>) {
        let mut g = self.inner.lock().expect("tun mutex poisoned");
        let now = chrono::Utc::now().timestamp_millis();
        g.state = new_state;
        g.enabled = matches!(new_state, TunState::On);
        g.last_error = last_error;
        g.last_changed_at_ms = now;
        let snap = g.clone();
        drop(g);
        // Emit on a best-effort basis; if the AppHandle is gone we
        // simply skip the broadcast.
        crate::core::tun::tun_events::broadcast_state(&snap);
    }

    fn record_sweep(&self, r: route_guard::SweepResultFull) {
        let mut g = self.inner.lock().expect("tun mutex poisoned");
        g.last_sweep = Some(r);
    }

    /// Frontend-facing status read. Cheap; only clones the struct.
    pub fn status(&self) -> TunStatus {
        self.snapshot()
    }

    /// Apply the `tun: enable: true` block to the active config. Pure
    /// file I/O; does not touch the mihomo process. Exposed so the
    /// `enable_tun` Tauri command can dry-run.
    pub fn patch_config(
        &self,
        storage: &ProfileStorage,
        enable: bool,
        advanced: TunAdvanced,
    ) -> Result<TunPatchOutcome> {
        profile::inject_tun_config(storage, enable, advanced)
    }

    /// Re-stamp the `tun:` block for the "TUN Advanced" switches while TUN
    /// is already up, so a flipped switch does not have to wait for the
    /// next enable/disable cycle.
    ///
    /// Returns `Ok(None)` when the switch cannot be applied right now: TUN is
    /// not in the `On` state (then there is no running kernel to reload), or
    /// a transition currently owns the slot (then the next
    /// [`Self::enable`] stamps it anyway).
    pub fn repatch_for_advanced<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        storage: &ProfileStorage,
        advanced: TunAdvanced,
    ) -> Result<Option<TunPatchOutcome>> {
        let Some(_claim) = TransitionGuard::claim(&self.in_flight, app, "repatch-advanced") else {
            return Ok(None);
        };
        if !matches!(self.snapshot().state, TunState::On) {
            return Ok(None);
        }
        profile::inject_tun_config(storage, true, advanced).map(Some)
    }

    /// Drive a full enable transition. Must NOT be called re-entrantly
    /// — the transition slot ensures that.
    pub fn enable<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        storage: &ProfileStorage,
        advanced: TunAdvanced,
    ) -> Result<TunStatus> {
        let Some(_claim) = TransitionGuard::claim(&self.in_flight, app, "enable") else {
            return Err(AppError::Tun(
                "a TUN transition is already in flight".into(),
            ));
        };

        if matches!(self.snapshot().state, TunState::Enabling | TunState::On) {
            return Err(AppError::Tun(format!(
                "tun already {}",
                self.snapshot().state.as_str()
            )));
        }

        lifecycle_log(app, "Requesting enable…");
        self.set_state(TunState::Enabling, None);

        // 1. Sweep first so the elevated mihomo starts from a clean slate.
        let pre_sweep = route_guard::sweep_residual_routes();
        self.record_sweep(pre_sweep);

        // 2. Patch the active config.
        if let Err(e) = profile::inject_tun_config(storage, true, advanced) {
            self.set_state(TunState::Failed, Some(format!("config inject: {e}")));
            return Err(e);
        }

        // 3. Explicitly stop the regular sidecar before the elevated TUN
        //    kernel starts. `spawn_elevated_mihomo` reaps mihomo with
        //    `pkill -9`; a SIGKILL the drain task did not expect would be
        //    classified as a crash and handed to the supervisor, which would
        //    then relaunch a second kernel on the same 9091/7897 ports. Going
        //    through `sidecar::stop` arms `stop_requested`, so the exit is
        //    reported as intentional (`Clean`) and the supervisor stands
        //    down. The brief pause lets the OS release the sockets.
        if let Some(handle) = app.try_state::<crate::core::sidecar::SidecarHandle>() {
            lifecycle_log(app, "Stopping the regular sidecar before TUN takeover");
            if let Err(e) = crate::core::sidecar::stop(handle.inner().clone()) {
                eprintln!("[tun] pre-TUN sidecar stop reported: {e}");
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));

        // The sidecar's listening socket can outlive the kill. If it is still
        // there when the elevated kernel starts, the elevated child loses the
        // bind race and exits — while the health probe below would read the
        // *old* process's `/version` and report success. Wait for a clean slate.
        if !crate::core::selfheal::wait_controller_released(std::time::Duration::from_secs(3)) {
            lifecycle_log(
                app,
                "Controller port still answered 3s after stopping the sidecar — continuing; \
                 kernel ownership will be verified after launch",
            );
        }

        // 3b. Nothing may own the controller port from here on.
        //
        // The elevated child is NOT job-guarded (a UAC-spawned process cannot
        // inherit the job object), so a crash or force-kill of the app leaves it
        // running and holding 9091/7897. Launching on top of it loses the port
        // race while `wait_until_healthy` reads the **old** kernel's `/version`
        // and reports success — so the UI claims "TUN on" while the new kernel
        // is dead and nothing is routed. Reclaim first, and fail loudly if the
        // port cannot be freed.
        lifecycle_log(app, "Ensuring the controller port is free…");
        if let Err(e) = crate::core::elevate::clear_stale_kernel(std::time::Duration::from_secs(5))
        {
            let _ = profile::inject_tun_config(storage, false, advanced);
            let post = route_guard::sweep_residual_routes();
            self.record_sweep(post);
            self.set_state(TunState::Failed, Some(format!("stale kernel: {e}")));
            return Err(e);
        }

        // 4. Ask the elevate layer to launch mihomo with TUN. On UAC
        //    cancel it returns Err(ElevateCancelled); we map that to
        //    the "failed" state and roll back the config patch.
        lifecycle_log(app, "Launching the elevated TUN kernel…");
        match crate::core::elevate::spawn_elevated_mihomo::<R>(app) {
            Ok(_pid) => {
                // 5. Block (up to a budget) until the elevated mihomo
                //    is healthy. Health = /version returns 200 on the
                //    controller port. We do NOT poll /traffic here —
                //    the existing kernel manager owns that lifecycle.
                let wait =
                    crate::core::elevate::wait_until_healthy(std::time::Duration::from_secs(15));
                match wait {
                    Ok(()) => {
                        // The probe above only proves *somebody* answers on 9091.
                        // Two more checks decide whether TUN is really on:
                        //   (a) the child we spawned is still alive (it exits
                        //       immediately if it lost the port race), and
                        //   (b) the OS actually has the Wintun adapter and the
                        //       split-default routes `auto-route` installs.
                        // Both were assumed before, and both can be false while
                        // the UI happily shows "已启用".
                        if !crate::core::elevate::elevated_kernel_alive() {
                            let msg = "the elevated kernel exited right after launch \
                                       (another process may own 9091/7897)"
                                .to_string();
                            let _ = profile::inject_tun_config(storage, false, advanced);
                            let post = route_guard::sweep_residual_routes();
                            self.record_sweep(post);
                            self.set_state(TunState::Failed, Some(msg.clone()));
                            return Err(AppError::Tun(msg));
                        }
                        let artifacts = wait_for_tun_artifacts(app);
                        lifecycle_log(app, "Elevated kernel healthy — TUN on");
                        self.set_state(TunState::On, artifacts);
                        let _ = app.emit(TUN_STATE_CHANGED, self.snapshot());
                        Ok(self.snapshot())
                    }
                    Err(e) => {
                        // Roll back: stop child, strip tun, sweep, fail.
                        let _ = crate::core::elevate::stop_elevated_mihomo();
                        let _ = profile::inject_tun_config(storage, false, advanced);
                        let post = route_guard::sweep_residual_routes();
                        self.record_sweep(post);
                        let mut msg = format!("elevated mihomo not healthy: {e}");
                        if let Some(hint) = crate::core::elevate::tun_startup_hint(app) {
                            msg = format!("{msg}. {hint}");
                        }
                        self.set_state(TunState::Failed, Some(msg.clone()));
                        Err(AppError::Tun(msg))
                    }
                }
            }
            Err(e) => {
                // UAC cancel or runas failure: roll back.
                let _ = profile::inject_tun_config(storage, false, advanced);
                let post = route_guard::sweep_residual_routes();
                self.record_sweep(post);
                let mut msg = format!("elevation failed: {e}");
                if let Some(hint) = crate::core::elevate::tun_startup_hint(app) {
                    msg = format!("{msg}. {hint}");
                }
                self.set_state(TunState::Failed, Some(msg.clone()));
                Err(AppError::Tun(msg))
            }
        }
    }

    /// Drive a full disable transition.
    ///
    /// `restart_sidecar` controls what happens after the elevated TUN kernel
    /// is gone: on the normal toggle-off path the regular (non-TUN) kernel is
    /// brought back up, while `Reset Application` passes `false` because it is
    /// about to tear the whole app down and wipe the work dir.
    pub fn disable<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        storage: &ProfileStorage,
        restart_sidecar: bool,
    ) -> Result<TunStatus> {
        // No lock is held from here on: everything below is either a short
        // state mutation or an external helper with its own timeout.
        let Some(_claim) = TransitionGuard::claim(&self.in_flight, app, "disable") else {
            // A transition already owns the state machine; the old gate made
            // this an idempotent no-op and so do we.
            return Ok(self.snapshot());
        };
        if matches!(self.snapshot().state, TunState::Off | TunState::Disabling) {
            return Ok(self.snapshot());
        }

        lifecycle_log(app, "Requesting stop…");
        self.set_state(TunState::Disabling, None);

        // 1. Stop the elevated mihomo first; without it the kernel
        //    owned by `SidecarHandle` would briefly claim the port.
        //
        //    This must succeed before anything else happens. When it fails
        //    the elevated kernel is still holding 9091/7897, so restarting
        //    the regular sidecar would only produce a crash loop — bail out
        //    with the state intact and the reason surfaced.
        if let Err(e) = crate::core::elevate::stop_elevated_mihomo() {
            lifecycle_log(app, &format!("Stop failed, TUN left untouched: {e}"));
            self.set_state(TunState::On, Some(format!("stop failed: {e}")));
            return Err(e);
        }
        // Belt-and-suspenders: the kernel normally reaps its own device on
        // exit, but a SIGKILLed/crashed one can leave `flexclash-tun` behind.
        route_guard::cleanup_tun_device();

        // The terminated kernel's listening socket can outlive the kill by a few
        // milliseconds, and `route_guard::sweep_residual_routes` refuses to touch
        // the adapter/routes while anything serves the controller port. Wait for
        // it to go away, otherwise "turn TUN off" silently leaves the
        // split-default routes pointing at a device that no longer carries
        // traffic — i.e. the machine goes offline.
        //
        // A port that never frees means the sweep below is a guaranteed no-op
        // (it bails out when the controller answers), so the transition CANNOT
        // be reported as `Off`: that would claim a clean teardown while the
        // routes still point at a dead adapter, and it would let the regular
        // sidecar start into a port fight. Stay `Failed` — the state the UI
        // renders as retryable — and let the user toggle again once whatever
        // still answers is gone.
        if !crate::core::selfheal::wait_controller_released(std::time::Duration::from_secs(2)) {
            let msg = "controller port still answered after the kernel exited; \
                       residual TUN routes were not swept — stop whatever is still \
                       serving 9091 and try again"
                .to_string();
            lifecycle_log(app, &format!("Disable aborted: {msg}"));
            let post = route_guard::sweep_residual_routes();
            self.record_sweep(post);
            self.set_state(TunState::Failed, Some(msg.clone()));
            return Err(AppError::Tun(msg));
        }

        // 2. Strip the tun block. `advanced` is irrelevant here:
        //    disabling removes the whole block.
        if let Err(e) = profile::inject_tun_config(storage, false, TunAdvanced::default()) {
            self.set_state(TunState::Failed, Some(format!("config strip: {e}")));
            return Err(e);
        }

        // 3. Sweep residual routes / adapter.
        lifecycle_log(
            app,
            "Swept the tun block from config; sweeping residual routes…",
        );
        let post = route_guard::sweep_residual_routes();
        let sweep_ok = post.ok;
        let sweep_message = post.message.clone();
        self.record_sweep(post);
        if !sweep_ok {
            // Windows only: `netsh` / `route` failed, so some artefact may
            // still be in place. Publishing `Off` here would both hide that
            // fact and restart the regular sidecar while a residual default
            // route can blackhole traffic. Keep the retryable failure state.
            let msg = format!("residual route sweep failed: {sweep_message}");
            lifecycle_log(app, &format!("Disable aborted: {msg}"));
            self.set_state(TunState::Failed, Some(msg.clone()));
            return Err(AppError::Tun(msg));
        }

        // 4. On Linux the elevated TUN kernel replaced the regular sidecar
        //    (which `stop_elevated_mihomo` reaped together with every other
        //    mihomo), so bring the standard kernel back up. Spawned rather
        //    than awaited because `disable` is synchronous and may run on the
        //    async runtime; the brief pause lets the OS release port 9091.
        if restart_sidecar {
            if let Some(handle) = app.try_state::<crate::core::sidecar::SidecarHandle>() {
                let sidecar = handle.inner().clone();
                let app_for_restart = app.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = crate::core::sidecar::stop(sidecar.clone());
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    // If the user re-enabled TUN during the pause, the
                    // elevated kernel owns 9091/7897 now — do not resurrect
                    // the sidecar and start the port fight all over again.
                    if let Some(mgr) = app_for_restart.try_state::<crate::core::tun::TunManager>() {
                        if matches!(mgr.status().state, TunState::Enabling | TunState::On) {
                            return;
                        }
                    }
                    if let Err(e) = crate::core::sidecar::start(&app_for_restart, sidecar).await {
                        eprintln!("[tun] failed to restart regular sidecar after TUN disable: {e}");
                    }
                });
            }
        }

        self.set_state(TunState::Off, None);
        let _ = app.emit(TUN_STATE_CHANGED, self.snapshot());
        lifecycle_log(app, "TUN off");
        Ok(self.snapshot())
    }
}

impl Default for TunManager {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Event broadcasting helper (lives in its own sub-module so the
// `tauri::Manager` import is in one place).
// ============================================================================
pub mod tun_events {
    use super::{TunState, TunStatus};
    use crate::events::TUN_STATE_CHANGED;
    use tauri::{AppHandle, Emitter, Manager};

    /// Broadcast the current TUN status to every window. Best-effort:
    /// if the AppHandle cannot be located (e.g. very early boot), the
    /// state is still recorded in `TunManager.inner` and the next
    /// `get_tun_state` poll will pick it up.
    ///
    /// Also mirrors the **effective kernel state** onto `kernel://state`: while
    /// TUN is `On`, the elevated kernel serves 9091/7897, so the renderer's
    /// kernel store must see `Running` or it disables proxy switching, speed
    /// tests and the live traffic graph.
    pub fn broadcast_state(snap: &TunStatus) {
        if let Some(app) = try_app_handle() {
            let _ = app.emit(TUN_STATE_CHANGED, snap.clone());

            // Mirror the effective kernel state only on *terminal* TUN states.
            // `Enabling`/`Disabling` are transient: the regular sidecar's own
            // `kernel://state` events already cover that window, and emitting
            // here too would flicker Running → Stopped → Running.
            let effective = match snap.state {
                TunState::On => Some(crate::core::sidecar::KernelState::Running),
                TunState::Off | TunState::Failed => Some(
                    app.try_state::<crate::core::sidecar::SidecarHandle>()
                        .map(|h| h.state())
                        .unwrap_or(crate::core::sidecar::KernelState::Stopped),
                ),
                TunState::Enabling | TunState::Disabling => None,
            };
            if let Some(state) = effective {
                let _ = app.emit(crate::events::KERNEL_STATE, state);
            }
        }
    }

    fn try_app_handle() -> Option<AppHandle> {
        // The Manager is stored in a thread-local-free zone; we look
        // it up via a global registry that the runtime installer
        // populates once `setup` runs. See `core::elevate::install`.
        crate::core::elevate::current_app_handle()
    }
}
