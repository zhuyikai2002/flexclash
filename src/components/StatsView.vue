<script setup lang="ts">
// ============================================================================
// StatsView — M10 /rules + traffic history composite view.
// Splitting it out keeps RulesView/TrafficHistoryChart reusable from
// anywhere (e.g. a future "Reports" tab in settings).
// ============================================================================

import { onBeforeUnmount, onMounted } from 'vue'
import { useHistoryStore } from '@/stores/history'
import TrafficHistoryChart from './TrafficHistoryChart.vue'
import RulesView from './RulesView.vue'

// The history poll lives exactly as long as this view is mounted. It used to
// run from the app root, so the dashboard — or a hidden window — paid a
// SQLite read + IPC round trip every 15 s for a chart nobody was looking at.
const history = useHistoryStore()

onMounted(() => {
  void history.init()
})
onBeforeUnmount(() => {
  history.dispose()
})
</script>

<template>
  <div class="space-y-6">
    <TrafficHistoryChart />
    <RulesView />
  </div>
</template>
