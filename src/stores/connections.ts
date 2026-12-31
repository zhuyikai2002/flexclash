// ============================================================================
// stores/connections.ts — Pinia store for the M8 connection monitor.
//
// Hard performance contract:
//   * `rows` is a plain array of `markRaw`-ed ConnectionRow objects, so Vue
//     WILL NOT wrap per-row fields in a Proxy. The whole array is replaced
//     on every snapshot (cheap O(n) at 1k rows) and the consumer
//     re-renders only on identity change.
//   * `previous` counters (for speed derivation) live in a plain `Map`,
//     never reactive.
// ============================================================================

import { defineStore } from 'pinia'
import { markRaw } from 'vue'
import {
  deriveSpeeds,
  dropAllConnections,
  dropConnection,
  dropConnectionsBy,
  fetchConnectionsDelta,
  filterByHost,
  filterByProxy,
  filterByRule,
  projectConnection,
} from '@/services/connections'
import { ConnectionFrameGate, hashConnections } from '@/utils/connectionFrame'
import type { ConnectionRow } from '@/types/clash'
import type { KillReport } from '@/bindings'
import { useNoticesStore } from '@/stores/notices'

/**
 * `rows` index by id, kept outside the reactive state.
 *
 * A delta frame updates a handful of rows; finding them with `findIndex` would
 * be O(n) per row and turn a 10k-row pool into quadratic work per poll. The map
 * is rebuilt only on a full frame or after removals.
 */
const rowIndex = new Map<string, number>()

/**
 * Single in-flight frame. Concurrent callers — the pump's tick and a manual
 * refresh — share one request instead of stacking two `/connections` round
 * trips that can then resolve out of order.
 *
 * Module-scoped on purpose: a promise is a scheduling detail, and putting it
 * in reactive state would make Vue proxy it.
 */
let inflightFrame: Promise<void> | null = null

/**
 * Request ids for that single-flight slot. A response whose id has been
 * superseded (a forced refresh started after it) is dropped instead of
 * painted over the fresher frame.
 */
const frameGate = new ConnectionFrameGate()

export type PollIntervalMs = 1000 | 2000 | 5000

interface ConnectionsState {
  /** Flat rows. Each element is `markRaw`-ed to keep Vue from proxying
   *  per-row fields. The whole array is replaced on every snapshot. */
  rows: ConnectionRow[]
  /** Non-reactive per-id byte counters used by `deriveSpeeds`. */
  previousCounters: Map<string, { upload: number; download: number }>
  lastSnapshotAt: number | null
  lastFetchAt: number | null
  totalConnections: number
  uploadTotal: number
  downloadTotal: number
  searchKeyword: string
  selectedPolicyFilter: string
  pollIntervalMs: PollIntervalMs
  isPaused: boolean
  busy: boolean
  /** Hash of the last fully-projected snapshot, used to skip identical frames. */
  lastContentHash: string
  /** Sequence of the last delta frame, echoed back so Rust can diff. */
  seq: number | null
  /** True after the first fetch resolves. */
  initialised: boolean
  /**
   * Last known data is on screen but can no longer be trusted: the kernel
   * stopped being reachable since it was fetched.
   *
   * NOT the same as empty. Before this existed, a vanished controller and an
   * idle network rendered identically, which is how "the kernel died" came
   * to look like "nothing is connected".
   */
  stale: boolean
}

export const useConnectionsStore = defineStore('connections', {
  state: (): ConnectionsState => ({
    rows: [],
    previousCounters: new Map(),
    lastSnapshotAt: null,
    lastFetchAt: null,
    totalConnections: 0,
    uploadTotal: 0,
    downloadTotal: 0,
    searchKeyword: '',
    selectedPolicyFilter: '',
    pollIntervalMs: 2000,
    isPaused: false,
    busy: false,
    lastContentHash: '',
    seq: null,
    initialised: false,
    stale: false,
  }),

  getters: {
    /** Thin proxy over the unified notice channel — stores/notices.ts. */
    lastError: (): string | null =>
      useNoticesStore().latestFor('connections')?.message ?? null,
    /** Filtered rows (search keyword + policy dropdown). Iterates the
     *  source array, never allocates intermediate wrappers. */
    filteredRows(state): ConnectionRow[] {
      const kw = state.searchKeyword.trim().toLowerCase()
      const pol = state.selectedPolicyFilter
      const base = Array.isArray(state.rows) ? state.rows : []
      if (!kw && !pol) return base
      const out: ConnectionRow[] = []
      for (const r of base) {
        if (pol && r.policy !== pol) continue
        if (kw) {
          const hay =
            `${r.host} ${r.dst} ${r.destinationIP} ${r.process} ${r.processPath} ${r.policy} ${r.rule}`.toLowerCase()
          if (!hay.includes(kw)) continue
        }
        out.push(r)
      }
      return out
    },

    /** Distinct policies for the dropdown filter. */
    distinctPolicies(state): string[] {
      const set = new Set<string>()
      const rows = Array.isArray(state.rows) ? state.rows : []
      for (const r of rows) {
        if (r.policy) set.add(r.policy)
      }
      return Array.from(set).sort()
    },
  },

  actions: {
    /** Pull one frame: patch the changed rows, or replace everything on a
     *  full frame. Rust does the diffing (see `core::connections`). */
    async refresh(): Promise<void> {
      // Single-flight: a second caller joins the request already running. This
      // replaces the old `busy`-only guard, under which a manual refresh could
      // overlap a timer tick and the slower response would win.
      if (inflightFrame) return inflightFrame
      const frame = this.fetchFrame(frameGate.begin())
      inflightFrame = frame
      return frame
    },

    /**
     * One `/connections` frame.
     *
     * `seq` is the gate id `refresh` took before starting. A response that was
     * superseded while awaiting is dropped instead of painted over a fresher
     * frame, and the shared slots are only cleared while this is still the
     * newest request.
     */
    async fetchFrame(seq: number): Promise<void> {
      this.busy = true
      try {
        const delta = await fetchConnectionsDelta(this.seq)
        // Superseded while awaiting: a newer request owns the state now.
        if (!frameGate.accepts(seq)) return
        const now = Date.now()
        const dt = this.lastSnapshotAt ? now - this.lastSnapshotAt : 0
        this.lastSnapshotAt = now
        this.lastFetchAt = now
        this.seq = delta.seq

        if (delta.full) {
          // First frame, or we fell behind: rebuild from scratch.
          const projected: ConnectionRow[] = []
          for (const c of delta.full) {
            projected.push(projectConnection(c))
          }
          deriveSpeeds(projected, this.previousCounters, dt)

          const live = new Set<string>()
          rowIndex.clear()
          for (let i = 0; i < projected.length; i++) {
            live.add(projected[i].id)
            rowIndex.set(projected[i].id, i)
          }
          for (const id of Array.from(this.previousCounters.keys())) {
            if (!live.has(id)) this.previousCounters.delete(id)
          }

          // Hash-based skip: identical frame (no new traffic, no new conns)
          // means no UI re-render. We markRaw the elements so per-row fields
          // are never proxied.
          const h = hashConnections(projected)
          if (h !== this.lastContentHash) {
            this.rows = projected.map((r) => markRaw(r))
            this.lastContentHash = h
          }
        } else if (delta.ups.length > 0 || delta.removes.length > 0) {
          // O(changed): copy the array once, then patch by index.
          let rows = this.rows.slice()
          for (const c of delta.ups) {
            const row = projectConnection(c)
            deriveSpeeds([row], this.previousCounters, dt)
            const i = rowIndex.get(row.id)
            if (i === undefined) {
              rowIndex.set(row.id, rows.length)
              rows.push(markRaw(row))
            } else {
              rows[i] = markRaw(row)
            }
          }
          if (delta.removes.length > 0) {
            const gone = new Set(delta.removes)
            const kept: ConnectionRow[] = []
            for (const r of rows) {
              if (!gone.has(r.id)) kept.push(r)
            }
            rows = kept
            rowIndex.clear()
            for (let i = 0; i < rows.length; i++) rowIndex.set(rows[i].id, i)
            for (const id of gone) this.previousCounters.delete(id)
          }
          this.rows = rows
          // The patched frame is authoritative; make the next full frame
          // replace rather than be skipped by a stale hash.
          this.lastContentHash = ''
        }

        this.totalConnections = delta.total
        this.uploadTotal = delta.uploadTotal
        this.downloadTotal = delta.downloadTotal
        useNoticesStore().clearSource('connections')
        this.initialised = true
        this.stale = false
      } catch (e) {
        if (frameGate.accepts(seq)) useNoticesStore().raiseError('connections', e)
      } finally {
        if (frameGate.accepts(seq)) {
          this.busy = false
          inflightFrame = null
        }
      }
    },

    /**
     * Fetch now, superseding anything in flight.
     *
     * Deliberately does *not* clear `busy` and reuse the running request: after
     * a DELETE the caller needs a frame that includes that deletion, and the
     * in-flight one was issued before it. The superseded request keeps running
     * to completion but its payload is discarded by the gate.
     */
    async forceRefresh(): Promise<void> {
      frameGate.supersede()
      inflightFrame = null
      this.busy = false
      await this.refresh()
    },

    setSearchKeyword(kw: string): void {
      this.searchKeyword = kw
    },

    setPolicyFilter(p: string): void {
      this.selectedPolicyFilter = p
    },

    setPollInterval(ms: PollIntervalMs): void {
      this.pollIntervalMs = ms
    },

    setPaused(paused: boolean): void {
      this.isPaused = paused
    },

    /** Optimistically mark a row as closing, then DELETE it. If the API
     *  rejects (older mihomo), re-throw and roll back the flag. */
    async closeOne(id: string): Promise<void> {
      const before = this.rows
      const idx = rowIndex.get(id) ?? -1
      if (idx >= 0 && idx < before.length) {
        const next = before.slice()
        next[idx] = markRaw({ ...next[idx], closing: true })
        this.rows = next
      }
      try {
        await dropConnection(id)
        // Re-fetch to converge with server state (the row is gone).
        await this.forceRefresh()
      } catch (e) {
        // Roll back the optimistic flag.
        const cur = this.rows
        const j = rowIndex.get(id) ?? -1
        if (j >= 0 && j < cur.length) {
          const next = cur.slice()
          next[j] = markRaw({ ...next[j], closing: false })
          this.rows = next
        }
        throw e
      }
    },

    async closeAll(): Promise<void> {
      await dropAllConnections()
      // Re-fetch to converge.
      await this.forceRefresh()
    },

    /** Kill every connection sharing a host; returns the report and refreshes. */
    async closeByHost(host: string): Promise<KillReport> {
      const report = await dropConnectionsBy(filterByHost(host))
      await this.forceRefresh()
      return report
    },

    /** Kill every connection matched by a rule; returns the report and refreshes. */
    async closeByRule(rule: string): Promise<KillReport> {
      const report = await dropConnectionsBy(filterByRule(rule))
      await this.forceRefresh()
      return report
    },

    /** Kill every connection egressing through a proxy node; returns the report. */
    async closeByProxy(proxy: string): Promise<KillReport> {
      const report = await dropConnectionsBy(filterByProxy(proxy))
      await this.forceRefresh()
      return report
    },

    /**
     * Mark the current rows as possibly out of date. Called by the data pump
     * on the up -> not-up edge; the rows deliberately stay on screen.
     */
    markStale(): void {
      if (this.rows.length > 0) this.stale = true
    },

    /** Wipe in-memory counters. Call when leaving the tab. */
    reset(): void {
      // Drop any frame still in flight: its payload describes connections
      // from before the reset and must not repopulate the table.
      frameGate.supersede()
      inflightFrame = null
      this.busy = false
      this.rows = []
      rowIndex.clear()
      this.previousCounters.clear()
      this.lastSnapshotAt = null
      this.lastContentHash = ''
      this.seq = null
      this.searchKeyword = ''
      this.selectedPolicyFilter = ''
      this.stale = false
      useNoticesStore().clearSource('connections')
    },
  },
})
