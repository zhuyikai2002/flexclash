// ============================================================================
// stores/updater.ts — Pinia store for the in-app updater (v0.5.x UX).
//
// Owns the update state machine and the single progress listener, so both the
// settings card and the cold-start dialog read the same authoritative state
// and never re-attach competing listeners.
//
//   idle -> checking -> available -> downloading -> ready -> installing
//                     \-> uptodate                 \-> error (any step)
//
// `ready` is the deliberate "downloaded, waiting for the user" stop: the
// settings button and the startup dialog take different next steps from it.
// ============================================================================

import { defineStore } from 'pinia'
import type { UpdateInfo, UpdateMode } from '@/bindings'
import { useNoticesStore } from '@/stores/notices'
import { useSettingsStore } from '@/stores/settings'
import {
  checkUpdate,
  downloadUpdate,
  getUpdateMode,
  installUpdate,
  listenProgress,
} from '@/services/updater'

export type UpdaterPhase =
  | 'idle'
  | 'checking'
  | 'uptodate'
  | 'available'
  | 'downloading'
  | 'ready'
  | 'installing'
  | 'error'

interface UpdaterState {
  phase: UpdaterPhase
  info: UpdateInfo | null
  /** Download progress 0..100 (0 while unknown). */
  progress: number
  /** Whether the cold-start "update available" dialog should be open. */
  promptOpen: boolean
  /** Guards the progress listener against double-attach. */
  listening: boolean
  /** How this build was installed. Defaults to `selfUpdate` so the UI stays
   *  functional before the mode resolves; a package-managed install flips it
   *  and hides the download/install affordances. */
  updateMode: UpdateMode
}

export const useUpdaterStore = defineStore('updater', {
  state: (): UpdaterState => ({
    phase: 'idle',
    info: null,
    progress: 0,
    promptOpen: false,
    listening: false,
    updateMode: 'selfUpdate',
  }),

  getters: {
    /** Thin proxy over the unified notice channel — stores/notices.ts. */
    error: (): string | null => useNoticesStore().latestFor('updater')?.message ?? null,
    isBusy: (s): boolean =>
      s.phase === 'checking' || s.phase === 'downloading' || s.phase === 'installing',
    isReady: (s): boolean => s.phase === 'ready',
    /** False when the distro package manager owns the binary — the in-app
     *  updater would fail on permissions, so we offer upgrade guidance only. */
    canSelfUpdate: (s): boolean => s.updateMode === 'selfUpdate',
    /** `v0.5.0` or empty when nothing is known. */
    versionLabel: (s): string => (s.info ? `v${s.info.version}` : ''),
  },

  actions: {
    /** Attach the live `updater://progress` listener exactly once. */
    async attachProgress(): Promise<void> {
      if (this.listening) return
      this.listening = true
      await listenProgress((p) => {
        this.progress =
          p.total && p.total > 0
            ? Math.min(100, Math.round((p.downloaded / p.total) * 100))
            : 0
      })
    },

    /** Cold start: attach the listener, resolve the install mode, then check
     *  silently. Never nags the user over a network error — that only surfaces
     *  in the settings card. */
    async init(): Promise<void> {
      await this.resolveMode()
      await this.attachProgress()
      await this.check({ silent: true })
    },

    /** Ask the backend how this build was installed. Failure is non-fatal: we
     *  keep the optimistic `selfUpdate` default and let the install path
     *  produce the authoritative error. */
    async resolveMode(): Promise<void> {
      try {
        this.updateMode = await getUpdateMode()
      } catch {
        // Keep default; the Rust side still refuses unsafe installs.
      }
    },

    async check(opts: { silent?: boolean } = {}): Promise<void> {
      if (this.isBusy) return
      this.phase = 'checking'
      useNoticesStore().clearSource('updater')
      try {
        const info = await checkUpdate(useSettingsStore().updateSource)
        if (info) {
          this.info = info
          this.phase = 'available'
          // Only nag on cold start when we can actually act on it; a
          // package-managed user would just get a button that refuses.
          if (opts.silent && this.canSelfUpdate) this.promptOpen = true
        } else {
          this.info = null
          this.phase = 'uptodate'
        }
      } catch (e) {
        this.phase = 'error'
        useNoticesStore().raiseError('updater', e)
      }
    },

    /** Download + verify; resolves once parked on the Rust side (`ready`).
     *  Rejects on failure so the dialog can distinguish "now install" from
     *  "show the error". */
    async download(): Promise<void> {
      if (this.phase === 'downloading' || this.phase === 'installing') return
      if (!this.canSelfUpdate) return
      this.phase = 'downloading'
      this.progress = 0
      useNoticesStore().clearSource('updater')
      try {
        const info = await downloadUpdate(useSettingsStore().updateSource)
        this.info = info
        this.progress = 100
        this.phase = 'ready'
      } catch (e) {
        this.phase = 'error'
        useNoticesStore().raiseError('updater', e)
        throw e
      }
    },

    /** Launch the installer. On Windows this exits the app; returning here
     *  means the platform deferred the swap, so we stay in `ready`. */
    async install(): Promise<void> {
      if (this.phase !== 'ready') return
      if (!this.canSelfUpdate) return
      this.phase = 'installing'
      useNoticesStore().clearSource('updater')
      try {
        await installUpdate()
        this.phase = 'ready'
      } catch (e) {
        this.phase = 'error'
        useNoticesStore().raiseError('updater', e)
        throw e
      }
    },

    /** "Remind me later": hide the prompt but keep the update available for
     *  the settings card. */
    dismissPrompt(): void {
      this.promptOpen = false
    },
  },
})
