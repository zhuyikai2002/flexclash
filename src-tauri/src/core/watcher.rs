// ============================================================================
// core/watcher.rs — Unified background state watcher (Phase R3).
//
// A single long-lived task pushes a compact `AppStateSnapshot` to the
// renderer once per second on `app-state://sync`. The frontend *projects*
// the snapshot into its stores; it no longer needs background timers /
// probes for kernel health, system-proxy state, or outbound mode.
//
// Collection strategy:
//   * kernel_online        — from the sidecar lifecycle state (no probe).
//   * system_proxy_active  — platform query, deliberately once every
//                            `PROXY_POLL_TICKS` seconds rather than every
//                            tick: on macOS this shells out to `networksetup`
//                            (and `route`), far too expensive for 1 Hz over
//                            the life of the process. External changes show
//                            up with a few seconds of lag; the in-app toggle
//                            still updates immediately via its own command.
//   * current_mode         — GET /configs `mode` (only while online).
//
// SCOPE — what this deliberately does NOT do any more
// --------------------------------------------------
// Until Phase 2 this also derived `upload_speed` / `download_speed` by
// diffing `/connections` byte totals *once per second*, which meant a second
// HTTP poll per tick competing with the WebSocket ingest and a second,
// disagreeing notion of "current speed". The kernel's own `/traffic` stream is
// the authoritative source for those rates, and `core::ingest` now owns it, so
// the derivation is gone: one source, no duplicate poll, one fewer field pair
// to keep in step.
// ============================================================================

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Serialize;
use specta::Type;
use tauri::{AppHandle, Emitter, Runtime};

use crate::core::sidecar::{KernelState, SidecarHandle};

/// Event emitted once per second with the full app state snapshot.
pub const APP_STATE_SYNC: &str = "app-state://sync";

const TICK: Duration = Duration::from_secs(1);
const HTTP_TIMEOUT: Duration = Duration::from_millis(800);
/// System-proxy state is polled once every N one-second ticks. See the module
/// docs for why this is not part of the 1 Hz loop.
const PROXY_POLL_TICKS: u64 = 5;

/// Woken by `core::renderer_gate` when the window becomes visible again, so
/// the renderer's first frame back gets a fresh snapshot instead of waiting
/// up to a second for the next tick.
static WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Set by [`request_immediate_sync`]; cleared by the loop, which then emits
/// unconditionally. A one-shot flag rather than relying on `notify_waiters`
/// alone: that notification is lost if it lands while the loop is not parked
/// on `WAKE`, and the whole point is that a window becoming visible gets a
/// snapshot now, not up to a heartbeat later.
static FORCE_NEXT: AtomicBool = AtomicBool::new(false);

/// Hearts between unconditional emits. An unchanged snapshot is suppressed at
/// 1 Hz, but never for longer than this: a renderer that subscribes late (or
/// lost an event) recovers on its own, and the frontend's cross-check keeps
/// getting a reference point.
const HEARTBEAT_TICKS: u32 = 10;

/// Ask the watcher to publish a snapshot on its next loop iteration.
///
/// Called when a hidden window is shown again. `notify_waiters` is
/// deliberately lossy: if the watcher happens to be between loops the next
/// one-second tick covers the gap anyway, and a queued permit would only add
/// a second redundant emit.
pub fn request_immediate_sync() {
    FORCE_NEXT.store(true, Ordering::SeqCst);
    WAKE.notify_waiters();
}

/// Lightweight snapshot broadcast to the renderer each tick.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct AppStateSnapshot {
    /// Mihomo sidecar is up (Running state — no network probe needed).
    pub kernel_online: bool,
    /// System proxy currently active (platform query).
    pub system_proxy_active: bool,
    /// Outbound mode: rule / global / direct.
    pub current_mode: String,
}

async fn fetch_mode() -> Option<String> {
    // The controller requires the shared bearer token: an anonymous GET
    // answers 401 and the mode would silently stay at its previous value.
    // `controller_client` also supplies the no-proxy client, which is
    // mandatory for a loopback request.
    let resp = crate::core::controller_client::get("/configs")
        .timeout(HTTP_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: serde_json::Value = resp.json().await.ok()?;
    v.get("mode").and_then(|x| x.as_str()).map(String::from)
}

/// Publication decision for the 1 Hz snapshot.
///
/// A `app-state://sync` emit is an IPC wake-up in the renderer, and on a quiet
/// machine every field is identical tick after tick. So: emit on change, emit
/// when forced (window became visible again), and emit a heartbeat every
/// [`HEARTBEAT_TICKS`] ticks so a late subscriber is never left without a
/// snapshot — the failure mode that made "never re-broadcast" unsafe.
#[derive(Debug, Default)]
struct SnapshotCache {
    last: Option<AppStateSnapshot>,
    ticks_since_emit: u32,
}

impl SnapshotCache {
    fn decide(&mut self, snap: &AppStateSnapshot, forced: bool) -> bool {
        self.ticks_since_emit = self.ticks_since_emit.saturating_add(1);
        let changed = self.last.as_ref() != Some(snap);
        let heartbeat = self.ticks_since_emit >= HEARTBEAT_TICKS;
        if !(changed || forced || heartbeat) {
            return false;
        }
        self.last = Some(snap.clone());
        self.ticks_since_emit = 0;
        true
    }
}

/// Spawn the once-per-second state broadcaster. `sidecar` drives the
/// online flag; `app` is used to emit events to every webview.
pub fn spawn_state_watcher<R: Runtime>(app: &AppHandle<R>, sidecar: SidecarHandle) {
    let app = app.clone();
    let sidecar = sidecar.clone();

    tauri::async_runtime::spawn(async move {
        let mut mode = String::from("rule");
        let mut proxy_active = false;
        let mut ticks: u64 = 0;
        let mut published = SnapshotCache::default();

        loop {
            // Either the normal one-second cadence, or an explicit nudge from
            // a window that just became visible again.
            tokio::select! {
                _ = tokio::time::sleep(TICK) => {}
                _ = WAKE.notified() => {}
            }

            // Nothing to publish while the window is hidden: the snapshot has
            // exactly one consumer (the renderer's projection store), and an
            // emit per second is an IPC wake-up per second for a WebView2
            // process that is parked in the tray. Skipping the body also
            // skips the `/configs` poll and the periodic system-proxy query.
            //
            // `renderer_gate::set_visible(true)` wakes this loop through
            // `WAKE`, so the first frame after un-hiding gets a fresh snapshot
            // instead of a stale one.
            if !crate::core::renderer_gate::active() {
                continue;
            }

            // Read *after* the gate: a nudge that arrives while hidden stays
            // pending and is consumed by the first visible tick.
            let forced = FORCE_NEXT.swap(false, Ordering::SeqCst);
            ticks = ticks.wrapping_add(1);

            // `effective_state` folds in TUN ownership: while the elevated
            // TUN kernel serves the controller it counts as online even though
            // the regular sidecar handle is `Stopped`.
            let online =
                crate::core::sidecar::effective_state(&app, &sidecar) == KernelState::Running;

            // Off the runtime thread: a wedged `networksetup` can block for
            // its whole 5 s budget (three calls per query on macOS). A failed
            // query keeps the previous value rather than reporting "off".
            if ticks % PROXY_POLL_TICKS == 0 {
                if let Ok(Some(status)) =
                    tauri::async_runtime::spawn_blocking(crate::proxy::query_system_proxy_status)
                        .await
                {
                    proxy_active = status.enabled;
                }
            }

            if online {
                if let Some(m) = fetch_mode().await {
                    mode = m;
                }
            }

            let snap = AppStateSnapshot {
                kernel_online: online,
                system_proxy_active: proxy_active,
                current_mode: mode.clone(),
            };
            if published.decide(&snap, forced) {
                let _ = app.emit(APP_STATE_SYNC, snap);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(online: bool, proxy: bool, mode: &str) -> AppStateSnapshot {
        AppStateSnapshot {
            kernel_online: online,
            system_proxy_active: proxy,
            current_mode: mode.to_string(),
        }
    }

    #[test]
    fn first_snapshot_is_always_published() {
        let mut cache = SnapshotCache::default();
        assert!(cache.decide(&snap(true, false, "rule"), false));
    }

    #[test]
    fn identical_snapshots_are_suppressed_until_the_heartbeat() {
        let mut cache = SnapshotCache::default();
        let s = snap(true, false, "rule");
        assert!(cache.decide(&s, false));
        for _ in 1..HEARTBEAT_TICKS {
            assert!(!cache.decide(&s, false), "unchanged tick must not emit");
        }
        assert!(
            cache.decide(&s, false),
            "the heartbeat must still publish an unchanged snapshot"
        );
    }

    #[test]
    fn any_field_change_is_published_immediately() {
        let mut cache = SnapshotCache::default();
        assert!(cache.decide(&snap(true, false, "rule"), false));
        assert!(cache.decide(&snap(false, false, "rule"), false));
        assert!(cache.decide(&snap(false, true, "rule"), false));
        assert!(cache.decide(&snap(false, true, "global"), false));
    }

    #[test]
    fn a_forced_emit_ignores_the_cache_and_restarts_the_heartbeat() {
        let mut cache = SnapshotCache::default();
        let s = snap(true, false, "rule");
        assert!(cache.decide(&s, false));
        assert!(cache.decide(&s, true), "a visible window forces a snapshot");
        // The forced emit counts as a publication, so the heartbeat restarts.
        for _ in 1..HEARTBEAT_TICKS {
            assert!(!cache.decide(&s, false));
        }
        assert!(cache.decide(&s, false));
    }
}
