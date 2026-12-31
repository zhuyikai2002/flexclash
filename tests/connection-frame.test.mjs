// ============================================================================
// tests/connection-frame.test.mjs — node:test coverage for the two pure
// helpers behind the connections poll (no test runner, no dependencies).
//
// The repo has no frontend test runner, and adding one would mean a devDependency
// plus a lockfile change. These modules are deliberately dependency-free, so
// Node's own type stripping can import them:
//
//   node --experimental-strip-types tests/connection-frame.test.mjs
// ============================================================================

import test from 'node:test'
import assert from 'node:assert/strict'

import { ConnectionFrameGate, hashConnections } from '../src/utils/connectionFrame.ts'
import { planSlot } from '../src/composables/pumpPlan.ts'

/** Minimal row; `hashConnections` only reads the fields the UI renders. */
function row(overrides = {}) {
  return {
    id: 'id-1',
    policy: 'Proxy',
    rule: 'Rule',
    dst: 'example.com:443',
    network: 'tcp',
    closing: undefined,
    upload: 100,
    download: 200,
    ...overrides,
  }
}

test('a superseded response is rejected, the newest one is accepted', () => {
  const gate = new ConnectionFrameGate()
  const first = gate.begin()
  const second = gate.begin()

  assert.equal(gate.accepts(first), false, 'the older response must be dropped')
  assert.equal(gate.accepts(second), true)
})

test('a forced refresh invalidates everything already in flight', () => {
  const gate = new ConnectionFrameGate()
  const polling = gate.begin()
  gate.supersede()
  const forced = gate.begin()

  assert.equal(gate.accepts(polling), false)
  assert.equal(gate.accepts(forced), true)
})

test('identical frames hash identically', () => {
  const frame = [row(), row({ id: 'id-2', upload: 1, download: 2 })]
  assert.equal(hashConnections(frame), hashConnections(frame.map((r) => ({ ...r }))))
})

test('same count, same totals, same max id — different content — is a different hash', () => {
  // This is the exact shape the old `count:totals:max-id` signature collided
  // on: a pool replaced one-for-one where accumulated bytes happen to match.
  const before = [
    row({ id: 'a', policy: 'Node A', dst: 'one.example:443' }),
    row({ id: 'b', policy: 'Node B', dst: 'two.example:443' }),
  ]
  const after = [
    row({ id: 'a', policy: 'Node B', dst: 'one.example:443' }),
    row({ id: 'b', policy: 'Node A', dst: 'two.example:443' }),
  ]

  const totalUp = before.reduce((s, r) => s + r.upload, 0)
  const totalDown = before.reduce((s, r) => s + r.download, 0)
  assert.equal(after.length, before.length)
  assert.equal(after.reduce((s, r) => s + r.upload, 0), totalUp)
  assert.equal(after.reduce((s, r) => s + r.download, 0), totalDown)
  assert.equal(Math.max(...after.map((r) => r.id)), Math.max(...before.map((r) => r.id)))

  assert.notEqual(hashConnections(after), hashConnections(before))
})

test('a different id set with unchanged totals is a different hash', () => {
  const before = [row({ id: 'x' }), row({ id: 'y' })]
  const after = [row({ id: 'x' }), row({ id: 'z' })]
  assert.notEqual(hashConnections(after), hashConnections(before))
})

test('per-row counters and the local closing flag are part of the signature', () => {
  const base = [row()]
  assert.notEqual(hashConnections([row({ upload: 101 })]), hashConnections(base))
  assert.notEqual(hashConnections([row({ download: 201 })]), hashConnections(base))
  assert.notEqual(hashConnections([row({ closing: true })]), hashConnections(base))
})

test('an empty frame keeps its own stable signature', () => {
  assert.equal(hashConnections([]), '0:0:0:0')
})

test('a changed poll interval restarts the slot instead of keeping the old timer', () => {
  assert.equal(planSlot(2000, 2000, true), 'keep')
  assert.equal(planSlot(2000, 1000, true), 'start')
  assert.equal(planSlot(5000, 2000, true), 'start')
  assert.equal(planSlot(null, 2000, true), 'start')
})

test('an inactive slot stops regardless of its cadence', () => {
  assert.equal(planSlot(2000, 2000, false), 'stop')
  assert.equal(planSlot(null, 2000, false), 'stop')
})
