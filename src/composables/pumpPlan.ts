// ============================================================================
// composables/pumpPlan.ts — the data pump's per-slot decision, as a pure table.
//
// `useKernelDataPump` used to decide this inline in two places (`sync` and
// `startSlot`), which is exactly why a changed poll interval did not restart
// the timer: the interval was read once at start and never compared again.
// Pulling the decision out makes "same interval keeps the phase, a different
// one restarts" a stated rule instead of an emergent one.
// ============================================================================

/**
 * - `keep`  — the slot is already running at the requested cadence.
 * - `start` — start it now (wrong interval, or not running at all).
 * - `stop`  — nothing should be polling.
 */
export type SlotPlan = 'keep' | 'start' | 'stop'

/**
 * Decide what to do with one slot.
 *
 * `runningIntervalMs` is `null` when the slot has no timer. `active` is the
 * conjunction of "kernel up", "window visible" and the task's own gate — the
 * pump computes it; this function only maps it to an action.
 */
export function planSlot(
  runningIntervalMs: number | null,
  requestedIntervalMs: number,
  active: boolean,
): SlotPlan {
  if (!active) return 'stop'
  if (runningIntervalMs === requestedIntervalMs) return 'keep'
  return 'start'
}
