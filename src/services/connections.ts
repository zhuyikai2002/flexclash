// ============================================================================
// services/connections.ts — M8: connection monitor service layer.
//
// Wraps the Mihomo `/connections` façade commands with:
//   * Typed response parsing
//   * Connection → ConnectionRow projection (flatten metadata)
//   * Frame-to-frame byte counters used by the store to derive speed
// ============================================================================

import { commands } from '@/bindings'
import {
  closeAllConnections,
  killConnection,
  killConnectionsBy,
} from '@/services/clash'
import { unwrap } from '@/utils/tauri-bridge'
import type { Connection, ConnectionRow } from '@/types/clash'
import type {
  ConnectionFilter,
  ConnectionInfo,
  ConnectionsDelta,
  KillReport,
} from '@/bindings'

/** Pull one delta frame: only what changed since `since`, or the whole live
 *  set when `since` is null or the caller missed a frame.
 *
 *  Rust owns the diff, so a 10k-connection pool no longer ships its entire
 *  JSON across IPC on every poll. */
export async function fetchConnectionsDelta(
  since: number | null,
): Promise<ConnectionsDelta> {
  return await unwrap(await commands.getConnectionsDelta(since))
}

/** Drop a single connection by id. Throws if mihomo does not support
 *  per-id deletion (older builds) so the UI can fall back to close-all. */
export async function dropConnection(id: string): Promise<void> {
  try {
    await killConnection(id)
  } catch (e) {
    // Surface the error so the caller can decide on a fallback.
    throw e
  }
}

/** Drop every connection matching a typed filter; returns the kill report. */
export async function dropConnectionsBy(filter: ConnectionFilter): Promise<KillReport> {
  return await killConnectionsBy(filter)
}

/** A `ConnectionFilter` scoped to a single host (all other fields wildcard). */
export function filterByHost(host: string): ConnectionFilter {
  return { host, process: null, rule: null, proxy: null, destination: null }
}

/** A `ConnectionFilter` scoped to a single matched rule. */
export function filterByRule(rule: string): ConnectionFilter {
  return { host: null, process: null, rule, proxy: null, destination: null }
}

/** A `ConnectionFilter` scoped to a single egress proxy (node name). */
export function filterByProxy(proxy: string): ConnectionFilter {
  return { host: null, process: null, rule: null, proxy, destination: null }
}

/** Drop all connections. */
export async function dropAllConnections(): Promise<void> {
  await closeAllConnections()
}

/** Project a raw `Connection` into a flat `ConnectionRow` for the UI. */
export function projectConnection(c: Connection | ConnectionInfo): ConnectionRow {
  const meta = c.metadata
  // `ConnectionInfo` (the delta payload) only carries `metadata`; the older
  // flat fields exist on the hand-authored `Connection` type and are read as
  // an optional fallback so one projection serves both shapes.
  const legacy = c as Partial<Connection>
  const host = (meta?.host || legacy.host || legacy.dstIP || legacy.dst || '').trim()
  const process = (meta?.process || '').trim()
  const processPath = (meta?.processPath || '').trim()
  const src = legacy.src || (meta ? `${meta.sourceIP}:${meta.sourcePort}` : '')
  const dst = legacy.dst || (meta ? `${meta.destinationIP}:${meta.destinationPort}` : '')
  const sourceIP = meta?.sourceIP || legacy.srcIP || ''
  const sourcePort = meta?.sourcePort || ''
  const destinationIP = meta?.destinationIP || legacy.dstIP || ''
  const destinationPort = meta?.destinationPort || ''
  const chains = Array.isArray(c.chains) ? c.chains : []
  const policy = chains.length ? chains[chains.length - 1] : ''
  return {
    id: c.id,
    host,
    process,
    processPath,
    src,
    dst,
    sourceIP,
    sourcePort,
    destinationIP,
    destinationPort,
    network: (meta?.network || legacy.network || 'tcp') as ConnectionRow['network'],
    type: (meta?.type || legacy.type || 'Unknown') as ConnectionRow['type'],
    chains,
    rule: c.rule || '',
    policy,
    upload: Number(c.upload) || 0,
    download: Number(c.download) || 0,
    uploadSpeed: 0,
    downloadSpeed: 0,
    start: c.start || '',
  }
}

/** Compute a cheap content hash used to skip identical frames. */
export function hashConnections(rows: ConnectionRow[]): string {
  if (rows.length === 0) return '0:0:0'
  // Count + totals + max-id (cheap stable signature, not cryptographic).
  let totalUp = 0
  let totalDown = 0
  let maxId = ''
  for (const r of rows) {
    totalUp += r.upload
    totalDown += r.download
    if (r.id > maxId) maxId = r.id
  }
  return `${rows.length}:${totalUp}:${totalDown}:${maxId}`
}

/** Derive per-row speed by diffing against the previous frame. */
export function deriveSpeeds(
  current: ConnectionRow[],
  previous: Map<string, { upload: number; download: number }>,
  dtMs: number,
): void {
  if (dtMs <= 0) return
  for (const row of current) {
    const prev = previous.get(row.id)
    if (prev) {
      const dUp = Math.max(0, row.upload - prev.upload)
      const dDown = Math.max(0, row.download - prev.download)
      // bytes/sec
      row.uploadSpeed = (dUp * 1000) / dtMs
      row.downloadSpeed = (dDown * 1000) / dtMs
    }
    previous.set(row.id, { upload: row.upload, download: row.download })
  }
}
