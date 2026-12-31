<script setup lang="ts">
/**
 * App.vue — FlexClash root component (Phase 8: dashboard IA refactor).
 *
 *   ┌─────┬────────────────────────────────────────────┐
 *   │     │  <main class="app-main flex-1 min-w-0 …">  │
 *   │  S  │     <p-6> scroll-area                      │
 *   │  i  │       tab content                          │
 *   │  d  │                                            │
 *   │  e  │   dashboard =                              │
 *   │  b  │     Row 1: SystemProxy | Tun | AutoStart   │
 *   │  a  │     Row 2: OutboundMode (left)             │
 *   │  r  │             + ActiveProfile (right)        │
 *   │     │     Row 3: NetworkStats                    │
 *   │     │     Row 4: Traffic (only if running)       │
 *   │     │                                            │
 *   └─────┴────────────────────────────────────────────┘
 *
 * The .app-root / .app-aside / .app-main shell is defined in
 * `style.css`.  The sidebar's <aside> wrapper now lives in THIS
 * file (so the layout chrome and the chrome-state live in one
 * place); Sidebar.vue provides just the inner content.
 */
import { onMounted, onUnmounted, ref } from 'vue'
import { safeListen, safeListenEvent, type UnlistenFn } from '@/utils/tauri-bridge'

import { useKernelStore } from '@/stores/kernel'
import { useProxiesStore } from '@/stores/proxies'
import { useProfilesStore } from '@/stores/profiles'
import { useProxyStore } from '@/stores/proxy'
import { useDesktopStore } from '@/stores/desktop'
import { useConnectionsStore } from '@/stores/connections'
import { useTunStore } from '@/stores/tun'
import { useAppStateStore } from '@/stores/appstate'
import { useUpdaterStore } from '@/stores/updater'
import { useAnomaliesStore } from '@/stores/anomalies'
import { useSettingsStore } from '@/stores/settings'
import { events, type AppStateSnapshot } from '@/bindings'
import { getLocale } from '@/i18n'
import {
  pushCloseBehavior,
  readCloseBehavior,
  setTrayLanguage,
} from '@/services/desktop'

import Sidebar from '@/components/Sidebar.vue'
import TrafficCard from '@/components/TrafficCard.vue'
import ProxyGroups from '@/components/ProxyGroups.vue'
import ProfileManager from '@/components/ProfileManager.vue'
import SubscribeDialog from '@/components/SubscribeDialog.vue'
import SystemProxyToggle from '@/components/SystemProxyToggle.vue'
import AutoStartToggle from '@/components/AutoStartToggle.vue'
import SilentAutostartToggle from '@/components/SilentAutostartToggle.vue'
import TunModeToggle from '@/components/TunModeToggle.vue'
import OutboundModeSwitcher from '@/components/OutboundModeSwitcher.vue'
import ActiveProfileCard from '@/components/ActiveProfileCard.vue'
import NetworkStatsCard from '@/components/NetworkStatsCard.vue'
import ConnectionsView from '@/components/ConnectionsView.vue'
import StatsView from '@/components/StatsView.vue'
import SettingsView from '@/components/SettingsView.vue'
import UpdateDialog from '@/components/UpdateDialog.vue'
import ToastHost from '@/components/ToastHost.vue'

const kernel = useKernelStore()
const proxies = useProxiesStore()
const profiles = useProfilesStore()
const sysproxy = useProxyStore()
const desktop = useDesktopStore()
const conns = useConnectionsStore()
const tun = useTunStore()
const appstate = useAppStateStore()
const settings = useSettingsStore()
const updater = useUpdaterStore()
const anomalies = useAnomaliesStore()

type TabId = 'dashboard' | 'proxies' | 'connections' | 'profiles' | 'stats' | 'settings'
const tab = ref<TabId>('dashboard')
const dialogOpen = ref(false)

let unlistenTun: UnlistenFn | null = null

function openConnections() {
  tab.value = 'connections'
}

onMounted(async () => {
  // Cold-start replay of the low-performance preference. Synchronous part (the
  // CSS class) lands before the first paint this app controls; the native
  // material is dropped over IPC in parallel. Defaults to off, i.e. the
  // unchanged look for everyone who never touched the switch.
  settings.applyPerformanceModeAtBoot()

  await kernel.init()
  void kernel.ensureRunning()

  // Phase R3: single point of truth — Rust pushes a 1s state snapshot;
  // we project it straight into the appstate store.
  const unlistenState = await safeListen<AppStateSnapshot>(
    'app-state://sync',
    (e) => appstate.apply(e.payload),
  )
  appstate.addListener(unlistenState)

  // Phase 2: live rates now ride a *typed* tauri-specta event off Rust's
  // own `/traffic` socket (core/ingest.rs, ≈1 Hz). No frontend socket is
  // opened; the renderer only projects the sample into reactive state.
  const unlistenTraffic = await safeListenEvent(events.trafficPayload, (e) => {
    appstate.applyTraffic(e.payload)
  })
  appstate.addListener(unlistenTraffic)

  profiles.attach()
  void profiles.refresh()
  void sysproxy.init()
  void desktop.init()
  await tun.init()
  unlistenTun = await safeListen('tun://state-changed', (e) => {
    tun.onStateChanged(e.payload as Parameters<typeof tun.onStateChanged>[0])
  })
  // Traffic history is NOT started here: it is polled only while the Stats tab
  // is mounted (StatsView), so a background dashboard costs no history IPC.
  //
  // Subscribe to the typed anomaly stream (DNS / TLS / dial failures) so fatal
  // ones can surface as toasts and all of them land in the diagnostics ring.
  anomalies.init()
  // Cold-start update check: silent, non-blocking. If a newer release is
  // found, the updater store raises `promptOpen` and UpdateDialog takes over.
  void updater.init()

  // Cold-start replay of the two session-scoped mirrors Rust keeps:
  //   * the close-window preference (the CloseRequested hook reads it, so a
  //     value only held in localStorage would never take effect), and
  //   * the tray menu's language — the tray is built by Rust before the
  //     renderer even exists, so it starts in the i18n default.
  void pushCloseBehavior(readCloseBehavior())
  void setTrayLanguage(getLocale())
})

onUnmounted(() => {
  if (unlistenTun) unlistenTun()
  appstate.release()
  anomalies.dispose()
  kernel.dispose()
})
</script>

<template>
  <div class="app-root h-screen w-screen">
    <!-- ============== Sidebar (slim left rail, 68px) ============== -->
    <aside
      class="app-aside w-[68px] min-w-[68px] max-w-[68px] h-full flex-shrink-0 z-30"
    >
      <Sidebar
        v-model="tab"
        :kernel-state="kernel.state"
        :conn-count="kernel.isUp ? conns.totalConnections : 0"
        :profile-count="profiles.profiles.length"
      />
    </aside>

    <!-- ============== Main content (flex-1, scrollable) ============== -->
    <main class="app-main flex-1 min-w-0 h-full overflow-y-auto z-10 p-6 scroll-smooth">
      <div class="mx-auto max-w-7xl space-y-6">
        <!-- ============== Dashboard tab (Phase 8 IA) ============== -->
        <div v-if="tab === 'dashboard'" class="space-y-6">
          <!-- Row 1: four system-control hero cards.
               The two autostart cards are mutually exclusive in the
               backend, so they sit side by side to make the choice
               legible rather than hiding one behind a submenu. -->
          <section class="grid grid-cols-1 sm:grid-cols-2 xl:grid-cols-4 gap-3">
            <SystemProxyToggle />
            <TunModeToggle />
            <AutoStartToggle />
            <SilentAutostartToggle />
          </section>

          <!-- Row 2: outbound mode switcher + active profile card -->
          <section class="grid grid-cols-1 lg:grid-cols-2 gap-3">
            <OutboundModeSwitcher />
            <ActiveProfileCard />
          </section>

          <!-- Row 3: network stats (only meaningful once the kernel is up) -->
          <NetworkStatsCard @open-connections="openConnections" />

          <!-- Row 4: live traffic — only when the kernel is up -->
          <TrafficCard v-if="kernel.isUp" />
        </div><!-- /Dashboard tab -->

        <!-- ============== Proxies tab (full-width node grid) ============== -->
        <div v-else-if="tab === 'proxies'" class="space-y-6">
          <ProxyGroups v-if="kernel.isUp" />
          <div
            v-else
            class="rounded-2xl border border-dashed border-white/10 bg-white/[0.02] p-12 text-center"
          >
            <div class="text-zinc-400 text-sm">Start the kernel to see proxy groups.</div>
          </div>
        </div>

        <div v-else-if="tab === 'profiles'" class="space-y-6">
          <ProfileManager @open-subscribe="dialogOpen = true" />
        </div>

        <div v-else-if="tab === 'connections'" class="space-y-6">
          <ConnectionsView :active="tab === 'connections'" />
        </div>

        <div v-else-if="tab === 'stats'" class="space-y-6">
          <StatsView />
        </div>

        <div v-else-if="tab === 'settings'" class="space-y-6">
          <SettingsView />
        </div>

        <SubscribeDialog :open="dialogOpen" @close="dialogOpen = false" />

        <!-- Cold-start update prompt; self-managed via the updater store. -->
        <UpdateDialog />

        <!-- Global toast stack (anomaly alerts, kill reports). -->
        <ToastHost />

        <footer class="text-center text-xs text-zinc-600 pt-4">
          Rust owns the mihomo data plane — kernel state, logs and live rates arrive as typed events.
        </footer>
      </div>
    </main>
  </div>
</template>
