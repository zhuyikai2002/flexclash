// ============================================================================
// utils/connectionFrame.ts — pure frame bookkeeping for the connections poll.
//
// Why these live on their own
// ---------------------------
// Both are *pure*: no pinia, no Tauri, no DOM. That is what makes the two
// contracts below testable without a component harness (the repo has no
// frontend test runner), and it keeps the store's action bodies about state,
// not about arithmetic.
//
// Deliberately no runtime imports: `ConnectionRow` is type-only, so a Node
// type-stripping test can import this file directly.
// ============================================================================

import type { ConnectionRow } from '@/types/clash'

/**
 * Monotonic request gate for one polled resource.
 *
 * `begin()` issues the id for a request, `accepts(id)` decides whether its
 * result may still land, and `supersede()` invalidates everything in flight.
 *
 * Without it, two overlapping `/connections` fetches race: the slower one wins
 * and the UI paints an *older* frame than the one it already showed. The old
 * code's `busy` flag made that rarer but not impossible — `forceRefresh()`
 * cleared `busy` precisely so a manual refresh could start while a poll was
 * still in flight.
 */
export class ConnectionFrameGate {
  #current = 0

  /** Take the id for a new request. */
  begin(): number {
    this.#current += 1
    return this.#current
  }

  /** Invalidate every outstanding request (a forced refresh is starting). */
  supersede(): void {
    this.#current += 1
  }

  /** True when this request is still the newest one. */
  accepts(seq: number): boolean {
    return seq === this.#current
  }
}

/** FNV-1a over the fields that, together, describe what the row shows. */
function fnv1a(seed: number, value: string): number {
  let h = seed >>> 0
  for (let i = 0; i < value.length; i += 1) {
    h ^= value.charCodeAt(i)
    h = Math.imul(h, 0x01000193) >>> 0
  }
  return h
}

/**
 * Content signature of a fully-projected frame, used to skip a repaint when
 * the kernel returns an identical snapshot.
 *
 * The previous version hashed only `count + totals + max(id)`. That is not a
 * content signature: a pool whose connections were replaced one-for-one (same
 * size, same accumulated bytes mid-flight, same lexicographically largest id)
 * hashed identically, and the UI kept rendering rows that no longer existed.
 * Folding every id plus the fields that actually drive rendering — policy,
 * rule, destination, network, per-row byte counters, and the local "closing"
 * flag — makes an unchanged hash mean "nothing visible changed".
 *
 * Still O(n) string work, never cryptographic: it runs once per *full* frame,
 * which Rust only sends when the delta cache is cold.
 */
export function hashConnections(rows: ConnectionRow[]): string {
  if (rows.length === 0) return '0:0:0:0'
  let totalUp = 0
  let totalDown = 0
  let h = 0x811c9dc5
  for (const r of rows) {
    totalUp += r.upload
    totalDown += r.download
    h = fnv1a(h, r.id)
    h = fnv1a(h, r.policy)
    h = fnv1a(h, r.rule)
    h = fnv1a(h, r.dst)
    h = fnv1a(h, r.network)
    h = fnv1a(h, r.closing ? '1' : '0')
    // Byte counters change on almost every frame, and they are rendered as
    // per-row speeds; leaving them out would resurrect the old bug for any
    // frame whose totals happen to be equal.
    h = fnv1a(h, String(r.upload))
    h = fnv1a(h, String(r.download))
  }
  return `${rows.length}:${totalUp}:${totalDown}:${h.toString(36)}`
}
