// ============================================================================
// stores/kernel.ts — Pinia store for the Mihomo sidecar lifecycle.
//
// Responsibilities:
//   - Mirror the Rust-side `KernelState` enum onto the frontend.
//   - Subscribe to the sidecar's lifecycle events (`kernel://state`,
//     `kernel://log`, `kernel://terminated`) plus the two *typed* events that
//     replaced their string counterparts: `events.configRefreshPayload` and
//     the batched `events.logBatch`.
//   - Drive the health probe (through the Rust façade, not a direct socket).
//
// State machine:
//   backend `KernelState` is single-writer on the Rust side.
//   The store here is read-mostly; it only writes when an event arrives or a
//   local command (start/stop/restart) resolves.
//
// Type contract (per spec):
//   `KernelStoreState` describes the *public* reactive state exposed by
//   this store. The string-union type `KernelState` is the single source
//   of truth for the kernel's lifecycle position and is imported from
//   `@/types/clash` (where the frontend-wide types live).
//   Internal-only fields (event teardown list, latest error) are kept
//   outside the interface so the public contract is tight and small.
// ============================================================================

import { defineStore } from 'pinia'
import { useNoticesStore } from '@/stores/notices'
import { commands, events, type KernelState } from '@/bindings'
import {
  call,
  guardInTauri,
  inTauri,
  safeListen,
  safeListenEvent,
  type UnlistenFn,
} from '@/utils/tauri-bridge'

import { getVersion, MIHOMO_BASE_URL, pollUntil, isAlive } from '@/services/clash'
import { getTunState } from '@/services/tun'

/**
 * The renderer's single answer to "can we talk to the kernel right now?"
 *
 * Before this, three fields could each claim to answer that question and
 * nothing arbitrated between them: `state` (pushed by Rust), `probeStatus`
 * (our own REST probe) and `appstate.online` (Rust's 1 s snapshot). They
 * disagreed routinely — Rust says `running` while the port is not yet bound,
 * or the probe fails while the supervisor is mid-restart — and every component
 * picked a different one to believe.
 *
 * `availability` is derived, never written, and it is the only field the UI
 * should branch on:
 *   * `up`       — Rust says running and nothing contradicts it;
 *   * `degraded` — Rust says running but our own probe failed, i.e. the
 *                  process is there and the controller is not answering;
 *   * `down`     — Rust says it is not running.
 */
export type KernelAvailability = 'up' | 'degraded' | 'down'

/**
 * The store's public lifecycle field.
 *
 * `KernelState` is the generated binding for the Rust enum; the extra
 * `'unknown'` is *renderer-only* — the sentinel held before
 * `get_kernel_state` has answered. The backend never reports it, which is why
 * it is not part of the generated type.
 */
export type KernelUiState = KernelState | 'unknown'

interface ConfigRefreshNotice {
  fromPort: number | null
  toPort: number
}

/** Schema-bumped notice — user should restart the kernel. */
interface SchemaBumpedNotice {
  fromVersion: number
  toVersion: number
  fromPort: number | null
  toPort: number
  /** When true, the UI should render a more prominent "restart now" CTA. */
  needsRestart: boolean
}

/**
 * Public reactive state of the kernel store.
 *
 * The string-union field `state` is the only place that mirrors the
 * Rust `KernelState` enum; everything else is presentation / health
 * data derived from REST probes.
 */
export interface KernelStoreState {
  state: KernelUiState
  version: string | null
  endpoint: string
  probeStatus: 'idle' | 'probing' | 'healthy' | 'error'
  probeLatencyMs: number | null
  recentLogs: string[]
  configRefresh: ConfigRefreshNotice | null
  schemaBumped: SchemaBumpedNotice | null
}

const LOG_CAP = 120

// ---------------------------------------------------------------------------
// Internal (non-public) state.  Kept module-scoped because nothing in the
// UI cares about them, and they avoid cluttering the public interface.
// `_unlisteners` is a plain `let` because Tauri unlisten handles are
// imperative, not reactive. There is deliberately no `lastError` ref here
// any more: it reads through the unified notice channel (stores/notices.ts),
// which is what finally makes `kernel.lastError` renderable at all.
// ---------------------------------------------------------------------------
let _unlisteners: UnlistenFn[] = []

/**
 * Anti-flicker hysteresis timer.  A crash (`crashed`) is, in the normal case,
 * followed within a few hundred ms by `recovering` — the Rust supervisor's
 * auto-restart.  Committing the UI to "crashed" during that gap makes the
 * status badge flash rose→amber→green.  Instead we debounce: only paint
 * `crashed` if the supervisor does NOT start recovering within
 * `CRASH_SETTLE_MS` (which is exactly the circuit-breaker-trip case, where the
 * kernel stays down and the error banner *should* appear).
 */
let _crashSettleTimer: ReturnType<typeof setTimeout> | null = null
const CRASH_SETTLE_MS = 400

export const useKernelStore = defineStore('kernel', {
  state: (): KernelStoreState => ({
    state: 'unknown',
    version: null,
    endpoint: MIHOMO_BASE_URL,
    probeStatus: 'idle',
    probeLatencyMs: null,
    recentLogs: [],
    configRefresh: null,
    schemaBumped: null,
  }),

  getters: {
    isRunning: (s): boolean => s.state === 'running',
    /**
     * The single truth about reachability — see `KernelAvailability`.
     *
     * `probing` counts as `up` on purpose: the port is being dialled and the
     * answer is not in yet, and treating that as degraded would blank the
     * proxy grid for the whole cold-start window on every single launch.
     */
    availability: (s): KernelAvailability => {
      if (s.state !== 'running') return 'down'
      return s.probeStatus === 'error' ? 'degraded' : 'up'
    },
    /** The gate every data-driven view should use. */
    isUp(): boolean {
      return this.availability === 'up'
    },
    /** Rust thinks it is up, we cannot reach it. Renders as `stale` (5.3). */
    isDegraded(): boolean {
      return this.availability === 'degraded'
    },
    isTransitioning: (s): boolean =>
      s.state === 'starting' || s.state === 'stopping' || s.state === 'recovering',
    /** Latest error message, or `null` when no error is pending. */
    lastError: (): string | null =>
      useNoticesStore().latestFor('kernel')?.message ?? null,
  },

  actions: {
    /**
     * Append log lines, keeping only the newest `LOG_CAP`.
     *
     * The log panel is a fixed-height, 120-line window, so a batch of 4096
     * kernel lines has exactly 120 useful outcomes. The old code pushed every
     * line into the reactive array and then spliced the front off — thousands
     * of proxy traps, thousands of `splice` array moves, and one render for
     * every intermediate state. Here the formatting happens *after* the trim
     * (call sites pass at most `LOG_CAP` entries) and the whole result is
     * assigned once, which is a single reactive trigger.
     */
    appendLogs(lines: string[]): void {
      if (lines.length === 0) return
      const tail = lines.length > LOG_CAP ? lines.slice(-LOG_CAP) : lines
      const merged = this.recentLogs.concat(tail)
      this.recentLogs = merged.length > LOG_CAP ? merged.slice(-LOG_CAP) : merged
    },

    /** Called once on app mount. Subscribes events + syncs initial state. */
    async init(): Promise<void> {
      await this.subscribeEvents()
      try {
        if (inTauri('get_kernel_state')) this.state = await commands.getKernelState()
      } catch (e) {
        useNoticesStore().raise('kernel', 'error', String(e))
      }
      // If the kernel is already running (post-restart, autostart) we still
      // need to poll until mihomo actually binds 9091 — otherwise the first
      // proxies / traffic calls would race the bind and fail noisily. The
      // backoff window is 5s (10 × 500ms), enough for cold start.
      if (this.state === 'running') {
        await this.probeWithBackoff()
      } else {
        // Even if Rust says "stopped", mihomo may already be binding; try
        // a single cheap probe and let the user click "start" if it fails.
        const v = await isAlive(1500)
        if (v) {
          this.state = 'running'
          await this.probeWithBackoff()
        }
      }
    },

    /**
     * Idempotent auto-start used by the dashboard's background daemon.
     *
     * Behavior:
     *   - If Rust says the kernel is already running or starting, no-op.
     *   - Otherwise call `start()` and let the `kernel://state` event
     *     stream drive the rest.
     *
     * The dashboard no longer surfaces start/stop buttons; the user
     * doesn't have to think about kernel lifecycle.  This is the
     * single entry point the App.vue mount flow uses.
     */
    async ensureRunning(): Promise<void> {
      // Never start the regular kernel while TUN owns the controller/mixed
      // ports — the elevated TUN kernel IS the kernel in that mode. This runs
      // on every webview mount (including dev HMR), which is exactly when the
      // app would otherwise resurrect `target/debug/mihomo` behind TUN's back.
      // The Rust side (`start_kernel` + `sidecar::start`) guards too; this is
      // the cheap first line of defence.
      try {
        const t = await getTunState()
        if (t.state === 'enabling' || t.state === 'on') return
      } catch {
        // fall through — the Rust guard is authoritative
      }
      try {
        if (inTauri('get_kernel_state')) {
          const s = await commands.getKernelState()
          if (s === 'running' || s === 'starting') {
            this.state = s
            return
          }
        }
      } catch {
        // fall through to start()
      }
      try {
        await this.start()
        // Wait up to 5s for mihomo to actually bind 9091.  This is the
        // cold-start window: download MMDB geoip (~10s worst case on
        // first run) but the bind usually lands in <1s.
        await this.probeWithBackoff()
      } catch (e) {
        // Already raised on the notice channel by `start()`.
        // eslint-disable-next-line no-console
        console.warn('[kernel] auto-start failed:', e)
      }
    },

    /**
     * Crash recovery is owned by the Rust supervisor (`core/supervisor`), NOT
     * this store.  The backend applies exponential backoff + circuit breaker
     * and emits `events.supervisorEvent`; the frontend only consumes the
     * resulting `kernel://state` stream and the structured error event.  There
     * is deliberately no restart-on-crash logic here anymore — the kernel must
     * keep healing itself even when this window is closed or destroyed.
     */

    async subscribeEvents(): Promise<void> {
      // Idempotent: if already subscribed, do nothing.
      if (_unlisteners.length > 0) return

      _unlisteners.push(
        await safeListen<KernelState>('kernel://state', (e) => {
          const s = e.payload
          // Any real transition cancels a pending crash settle.
          if (_crashSettleTimer) {
            clearTimeout(_crashSettleTimer)
            _crashSettleTimer = null
          }
          if (s === 'crashed') {
            // Hysteresis: only commit to the error UI if the supervisor does
            // not start recovering within the settle window.
            _crashSettleTimer = setTimeout(() => {
              this.state = 'crashed'
              this.probeStatus = 'idle'
              this.probeLatencyMs = null
              _crashSettleTimer = null
            }, CRASH_SETTLE_MS)
            return
          }
          this.state = s
          if (s === 'running') {
            void this.probe()
          } else if (s === 'stopped' || s === 'recovering') {
            this.probeStatus = 'idle'
            this.probeLatencyMs = null
          }
        }),
      )

      _unlisteners.push(
        await safeListen<string>('kernel://log', (e) => {
          this.appendLogs([e.payload])
        }),
      )

      _unlisteners.push(
        // Typed event: `ConfigRefreshPayload` (Rust `core::sidecar`). Replaces
        // the retired `kernel://config-refreshed` string channel and, with it,
        // the hand-written mirror this file used to carry at the bottom.
        await safeListenEvent(events.configRefreshPayload, (e) => {
          if (e.payload.kind === 'port_changed') {
            this.configRefresh = {
              fromPort: e.payload.from_port,
              toPort: e.payload.to_port,
            }
          } else if (e.payload.kind === 'schema_bumped') {
            // Surface a prominent restart-required notice.  The dashboard
            // renders an amber banner with a "Restart" CTA.
            //
            // `from_version` / `to_version` are non-optional in the
            // discriminated union for this variant, so the old defensive
            // `?? 0` fallbacks are gone — the type system now guarantees them.
            this.schemaBumped = {
              fromVersion: e.payload.from_version,
              toVersion: e.payload.to_version,
              fromPort: e.payload.from_port,
              toPort: e.payload.to_port,
              needsRestart: true,
            }
            this.appendLogs([
              `[config] schema bumped v${e.payload.from_version} → v${e.payload.to_version} — restart kernel to apply`,
            ])
          }
        }),
      )

      _unlisteners.push(
        // Typed event: batched mihomo logs (Rust `core::ingest`, one push per
        // 500 ms). The `kernel://log` channel above still carries FlexClash's
        // own `[sidecar]` / `[ingest]` banners; this one carries the kernel's.
        await safeListenEvent(events.logBatch, (e) => {
          // Trim *before* formatting: formatting all 4096 lines to keep the
          // last 120 is 3976 wasted template strings per burst.
          const kept = e.payload.length > LOG_CAP ? e.payload.slice(-LOG_CAP) : e.payload
          this.appendLogs(kept.map((entry) => `[${entry.level}] ${entry.message}`))
        }),
      )

      _unlisteners.push(
        await safeListen<{ code: number | null; signal: number | null }>(
          'kernel://terminated',
          (e) => {
            this.appendLogs([
              `[terminated] code=${e.payload.code ?? 'null'} signal=${e.payload.signal ?? 'null'}`,
            ])
            // No restart decision here — the Rust supervisor owns recovery.
          },
        ),
      )

      _unlisteners.push(
        // Typed event: supervisor lifecycle (Rust `core::supervisor`).
        // `gave_up` carries the circuit-breaker reason, surfaced to the
        // dashboard's error banner; the detailed lines already arrive on
        // `kernel://log` as `[supervisor] …` banners.
        await safeListenEvent(events.supervisorEvent, (e) => {
          if (e.payload.kind === 'gave_up') {
            useNoticesStore().raise('kernel', 'error', e.payload.reason)
          }
        }),
      )
    },

    /** Probe the frontend API. Updates version + latency on success. */
    async probe(): Promise<void> {
      this.probeStatus = 'probing'
      const t0 = performance.now()
      try {
        const ver = await getVersion()
        this.version = ver.version
        this.probeLatencyMs = Math.round(performance.now() - t0)
        this.probeStatus = 'healthy'
        useNoticesStore().clearSource('kernel')
      } catch (e) {
        this.probeStatus = 'error'
        this.probeLatencyMs = null
        useNoticesStore().raiseError('kernel', e)
      }
    },

    /**
     * Poll `GET /version` every 500ms up to 10 times (5s backoff window).
     * Designed to ride out mihomo's cold-start: even after Rust flips
     * `state → running`, the TCP port 9091 may not be bound for another
     * 500-1500ms (especially on first launch when the MMDB geoip file
     * is being downloaded).
     *
     * On success: mark `healthy` and set `version`.
     * On total failure: mark `error` and surface the most recent
     * transport-level reason (CORS / refused / timeout) so the user
     * knows whether the problem is theirs or the kernel's.
     */
    async probeWithBackoff(): Promise<void> {
      this.probeStatus = 'probing'
      const t0 = performance.now()
      const result = await pollUntil(
        () => isAlive(2000).then((ok) => (ok ? true : null)),
        { intervalMs: 500, maxAttempts: 10, label: 'mihomo/version' },
      )
      if (result.ok) {
        try {
          const ver = await getVersion(2000)
          this.version = ver.version
          this.probeLatencyMs = Math.round(performance.now() - t0)
          this.probeStatus = 'healthy'
          useNoticesStore().clearSource('kernel')
        } catch (e) {
          // Shouldn't happen — `isAlive` just passed — but be defensive.
          this.probeStatus = 'error'
          this.probeLatencyMs = null
          useNoticesStore().raiseError('kernel', e)
        }
      } else {
        this.probeStatus = 'error'
        this.probeLatencyMs = null
        const reason = result.lastError?.message ?? 'mihomo unreachable after 5s'
        const message = `${reason} (tried ${result.attempts} times)`
        useNoticesStore().raise('kernel', 'error', message)
        // eslint-disable-next-line no-console
        console.warn(`[kernel] probeWithBackoff failed: ${message}`)
      }
    },

    async start(): Promise<void> {
      useNoticesStore().clearSource('kernel')
      try {
        guardInTauri('start_kernel')
        this.state = await call(commands.startKernel())
        // start() itself only flips state to Starting; Running arrives via event.
      } catch (e) {
        useNoticesStore().raise('kernel', 'error', String(e))
        throw e
      }
    },

    async stop(): Promise<void> {
      useNoticesStore().clearSource('kernel')
      try {
        guardInTauri('stop_kernel')
        this.state = await call(commands.stopKernel())
      } catch (e) {
        useNoticesStore().raise('kernel', 'error', String(e))
        throw e
      }
    },

    async restart(): Promise<void> {
      useNoticesStore().clearSource('kernel')
      this.version = null
      this.probeLatencyMs = null
      try {
        guardInTauri('restart_kernel')
        this.state = await call(commands.restartKernel())
        // Mihomo needs ~1-2s to rebind 9091. Use the full backoff window
        // instead of a fixed 700ms sleep so MMDB download / Wintun init
        // don't trip a false "unreachable".
        await this.probeWithBackoff()
      } catch (e) {
        useNoticesStore().raise('kernel', 'error', String(e))
        throw e
      }
    },

    /** Tear down all Tauri event listeners (used by HMR / tests). */
    dispose(): void {
      for (const u of _unlisteners) {
        try { u() } catch { /* noop */ }
      }
      _unlisteners = []
      if (_crashSettleTimer) {
        clearTimeout(_crashSettleTimer)
        _crashSettleTimer = null
      }
    },
  },
})
