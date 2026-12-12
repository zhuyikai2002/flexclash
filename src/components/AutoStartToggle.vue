<script setup lang="ts">
/**
 * AutoStartToggle — login autostart on/off card.
 *
 * The mechanism differs per platform, and the copy has to follow it or the
 * card lies to the user:
 *   - Windows: `HKCU\...\Run\FlexClash` (registry), launched with a
 *     filtered token, so TUN still needs UAC.
 *   - Linux: `~/.config/autostart/flexclash.desktop`.
 *   - macOS: a LaunchAgent plist in `~/Library/LaunchAgents/`, launched
 *     with the user's own token — there is no UAC on macOS at all, and TUN
 *     needs a passwordless `sudo` rule instead.
 */
import { onMounted, computed } from 'vue'
import { Power } from 'lucide-vue-next'
import { useDesktopStore } from '@/stores/desktop'
import { useI18n } from '@/composables/useI18n'
import { detectPlatform } from '@/utils/platform'
import ToggleCard from './ToggleCard.vue'

const store = useDesktopStore()
const { t } = useI18n()
const platform = detectPlatform()

onMounted(async () => {
  if (!store.initialised) {
    await store.init()
  }
})

const enabled = computed(() => store.enabled)
const busy = computed(() => store.busy)
const errMsg = computed(() => store.lastError)
const silent = computed(() => store.silent)

const detail = computed(() => {
  if (silent.value) {
    return t('time.just_now')
  }
  return ''
})

const description = computed(() =>
  platform === 'macos'
    ? t('dashboard.toggles.autostart.description_macos')
    : t('dashboard.toggles.autostart.description'),
)

const hint = computed(() => {
  switch (platform) {
    case 'macos':
      // Written by `tauri-plugin-autostart`; the filename is the package
      // name, not the bundle identifier. Showing the registry path here
      // (the old behaviour) sent macOS users looking in the wrong place.
      return t('dashboard.toggles.autostart.hint_macos')
    case 'linux':
      return '~/.config/autostart/flexclash.desktop'
    default:
      return 'HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run\\FlexClash'
  }
})

async function flip() {
  try {
    await store.toggle()
  } catch (e) {
    console.error('[autostart] toggle failed', e)
  }
}
</script>

<template>
  <ToggleCard
    :enabled="enabled"
    :busy="busy"
    :icon="Power"
    :title="t('dashboard.toggles.autostart.title')"
    :description="description"
    :detail="detail"
    :error="errMsg"
    :hint="hint"
    accent="indigo"
    @toggle="flip"
  />
</template>
