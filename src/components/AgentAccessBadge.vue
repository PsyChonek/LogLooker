<script setup lang="ts">
import { computed } from 'vue';
import { useI18n } from 'vue-i18n';
import { useAgentBridge } from '@/composables/useAgentBridge';

// Heroicons cpu-chip, outline.
const CHIP_ICON =
  'M8.25 3v1.5M4.5 8.25H3m18 0h-1.5M4.5 12H3m18 0h-1.5m-15 3.75H3m18 0h-1.5M8.25 19.5V21M12 3v1.5m0 15V21m3.75-18v1.5m0 15V21m-9-1.5h10.5a2.25 2.25 0 0 0 2.25-2.25V6.75a2.25 2.25 0 0 0-2.25-2.25H6.75A2.25 2.25 0 0 0 4.5 6.75v10.5a2.25 2.25 0 0 0 2.25 2.25Zm.75-12h9v9h-9v-9Z';

const { t } = useI18n();
const { status, activity, openSettings } = useAgentBridge();

const busy = computed(() => activity.value.running.length > 0);
const state = computed(() => {
  const current = status.value;
  if (current?.error) return 'error';
  return current?.running ? 'on' : 'off';
});

const title = computed(() => {
  if (busy.value) return t('agentBridge.badge.busy');
  if (state.value === 'error') {
    return t('agentBridge.badge.error', { error: status.value?.error ?? '' });
  }
  return t(state.value === 'on' ? 'agentBridge.badge.on' : 'agentBridge.badge.off');
});

const DOT = { on: 'bg-green-500', off: 'bg-gray-400', error: 'bg-red-500' } as const;
</script>

<template>
  <button
    v-if="status"
    type="button"
    class="flex items-center gap-2 rounded-md border px-2.5 py-1 text-sm transition-colors"
    :class="
      state === 'on'
        ? 'border-violet-200 bg-violet-50 text-violet-700 hover:bg-violet-100 dark:border-violet-500/40 dark:bg-violet-500/10 dark:text-violet-300 dark:hover:bg-violet-500/20'
        : 'border-gray-200 text-gray-500 hover:bg-gray-100 dark:border-gray-700 dark:text-gray-400 dark:hover:bg-gray-700'
    "
    :title="title"
    :aria-label="title"
    @click="openSettings"
  >
    <svg
      class="h-4 w-4 shrink-0"
      fill="none"
      viewBox="0 0 24 24"
      stroke="currentColor"
      stroke-width="1.6"
      aria-hidden="true"
    >
      <path
        stroke-linecap="round"
        stroke-linejoin="round"
        :d="CHIP_ICON"
      />
    </svg>
    {{ t('agentBridge.badge.label') }}
    <span class="relative flex h-2 w-2">
      <span
        v-if="busy"
        class="absolute inline-flex h-full w-full animate-ping rounded-full bg-violet-400 opacity-75"
      />
      <span
        class="relative inline-flex h-2 w-2 rounded-full"
        :class="busy ? 'bg-violet-500' : DOT[state]"
      />
    </span>
  </button>
</template>
