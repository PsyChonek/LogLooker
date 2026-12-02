<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue';
import { useI18n } from 'vue-i18n';
import type { Outcome } from 'tauri-plugin-agent-bridge-api';
import { useAgentActivity } from '@/composables/useAgentActivity';
import AgentBridgeDialog from '@/components/AgentBridgeDialog.vue';
import {
  formatDuration,
  formatElapsed,
  indicatorView,
  progressPercent,
} from '@/utils/agentActivity';

const RECENT_SHOWN = 5;

const { t } = useI18n();
const { activity: agentActivity } = useAgentActivity();
const settings = ref<InstanceType<typeof AgentBridgeDialog> | null>(null);

const now = ref(Date.now());
const open = ref(false);

function openSettings() {
  open.value = false;
  void settings.value?.open();
}
let timer: ReturnType<typeof setInterval> | undefined;

onMounted(() => {
  timer = setInterval(() => (now.value = Date.now()), 500);
});
onBeforeUnmount(() => clearInterval(timer));

const view = computed(() => indicatorView(agentActivity.value, now.value));
const first = computed(() => view.value.running[0] ?? null);
const waiting = computed(() => first.value?.phase === 'confirming');
const visible = computed(
  () => open.value || view.value.running.length > 0 || !!view.value.finished,
);
const recent = computed(() => agentActivity.value.recent.slice(0, RECENT_SHOWN));

const OUTCOME_CLASS: Record<Outcome, string> = {
  ok: 'text-green-600 dark:text-green-400',
  error: 'text-red-600 dark:text-red-400',
  denied: 'text-amber-600 dark:text-amber-400',
};

const pillClass = computed(() => {
  if (waiting.value)
    return 'border-amber-300 bg-amber-50 text-amber-800 dark:border-amber-500/40 dark:bg-amber-950 dark:text-amber-200';
  const finished = view.value.finished;
  if (!first.value && finished && finished.outcome !== 'ok')
    return 'border-red-200 bg-red-50 text-red-700 dark:border-red-500/40 dark:bg-red-950 dark:text-red-300';
  return 'border-violet-200 bg-white text-gray-700 dark:border-violet-500/40 dark:bg-gray-800 dark:text-gray-200';
});

const headline = computed(() => {
  const call = first.value;
  if (call) {
    const key =
      call.phase === 'confirming'
        ? 'agentBridge.indicator.confirming'
        : 'agentBridge.indicator.running';
    return t(key, { tool: call.tool });
  }
  const finished = view.value.finished;
  if (!finished) return t('agentBridge.indicator.title');
  if (finished.outcome === 'ok')
    return t('agentBridge.indicator.done', {
      tool: finished.tool,
      duration: formatDuration(finished.durationMs),
    });
  return t(`agentBridge.indicator.${finished.outcome === 'error' ? 'failed' : 'declined'}`, {
    tool: finished.tool,
  });
});

const firstPercent = computed(() => progressPercent(first.value?.progress ?? null));
const firstDetail = computed(() => {
  const call = first.value;
  if (!call) return null;
  const parts = [formatElapsed(now.value - call.startedMs)];
  if (call.progress?.message) parts.push(call.progress.message);
  else if (firstPercent.value !== null) parts.push(`${firstPercent.value} %`);
  return parts.join(' - ');
});
</script>

<template>
  <div
    v-if="visible"
    class="fixed right-4 bottom-4 z-40 flex w-96 flex-col items-end gap-2"
  >
    <div
      v-if="open"
      class="w-full rounded-lg border border-gray-200 bg-white dark:border-gray-700 dark:bg-gray-800 overflow-hidden text-xs shadow-lg"
      role="dialog"
      :aria-label="t('agentBridge.indicator.title')"
    >
      <div
        class="flex items-center justify-between border-b border-gray-100 px-3 py-2 dark:border-gray-700"
      >
        <span class="font-semibold text-gray-700 dark:text-gray-200">{{
          t('agentBridge.indicator.title')
        }}</span>
        <span class="flex items-center gap-3">
          <button
            class="text-blue-600 hover:text-blue-800 dark:text-blue-400 dark:hover:text-blue-300"
            @click="openSettings"
          >
            {{ t('agentBridge.indicator.settings') }}
          </button>
          <button
            class="text-gray-400 hover:text-gray-600 dark:hover:text-gray-200"
            :aria-label="t('agentBridge.indicator.close')"
            @click="open = false"
          >
            &times;
          </button>
        </span>
      </div>

      <div class="max-h-72 overflow-auto">
        <p
          v-if="!view.running.length"
          class="px-3 py-2 text-gray-400"
        >
          {{ t('agentBridge.indicator.nothingRunning') }}
        </p>
        <div
          v-for="call in view.running"
          :key="call.id"
          class="border-b border-gray-100 px-3 py-2 dark:border-gray-700"
        >
          <div class="flex items-baseline gap-2">
            <span class="font-mono font-medium text-gray-800 dark:text-gray-100">{{
              call.tool
            }}</span>
            <span
              v-if="call.phase === 'confirming'"
              class="rounded bg-amber-100 px-1 text-[10px] font-semibold text-amber-700 dark:bg-amber-500/15 dark:text-amber-300"
            >{{ t('agentBridge.indicator.waiting') }}</span>
            <span class="ml-auto text-gray-400 tabular-nums">{{
              formatElapsed(now - call.startedMs)
            }}</span>
          </div>
          <p
            v-if="call.client"
            class="text-gray-400"
          >
            {{ t('agentBridge.indicator.client', { client: call.client }) }}
          </p>
          <p
            v-if="call.progress?.message"
            class="mt-0.5 text-gray-600 dark:text-gray-300"
          >
            {{ call.progress.message }}
          </p>
          <div
            v-if="call.phase === 'running'"
            class="mt-1.5 h-1 overflow-hidden rounded bg-gray-100 dark:bg-gray-700"
          >
            <div
              v-if="progressPercent(call.progress) !== null"
              class="h-full bg-violet-500 transition-all"
              :style="{ width: `${progressPercent(call.progress)}%` }"
            />
            <div
              v-else
              class="h-full w-1/3 animate-pulse bg-violet-400"
            />
          </div>
          <p
            class="mt-1 truncate font-mono text-[11px] text-gray-400"
            :title="call.args"
          >
            {{ call.args }}
          </p>
        </div>

        <div
          v-if="recent.length"
          class="px-3 py-2"
        >
          <p class="mb-1 font-medium text-gray-500">
            {{ t('agentBridge.indicator.recent') }}
          </p>
          <ul class="space-y-0.5">
            <li
              v-for="entry in recent"
              :key="entry.id"
              class="flex gap-2"
            >
              <span class="truncate font-mono">{{ entry.tool }}</span>
              <span
                class="shrink-0"
                :class="OUTCOME_CLASS[entry.outcome]"
              >{{
                t(`agentBridge.outcome.${entry.outcome}`)
              }}</span>
              <span class="ml-auto shrink-0 text-gray-400 tabular-nums">{{
                formatDuration(entry.durationMs)
              }}</span>
            </li>
          </ul>
        </div>
      </div>
    </div>

    <button
      class="flex max-w-full items-center gap-2 rounded-full border px-3 py-1.5 text-xs shadow-md transition-colors"
      :class="pillClass"
      role="status"
      aria-live="polite"
      :title="t('agentBridge.indicator.toggle')"
      @click="open = !open"
    >
      <span
        v-if="first"
        class="relative flex h-2.5 w-2.5 shrink-0"
      >
        <span
          class="absolute inline-flex h-full w-full animate-ping rounded-full opacity-60"
          :class="waiting ? 'bg-amber-400' : 'bg-violet-400'"
        />
        <span
          class="relative inline-flex h-2.5 w-2.5 rounded-full"
          :class="waiting ? 'bg-amber-500' : 'bg-violet-500'"
        />
      </span>
      <span
        v-else
        class="h-2.5 w-2.5 shrink-0 rounded-full"
        :class="view.finished && view.finished.outcome !== 'ok' ? 'bg-red-500' : 'bg-green-500'"
      />
      <span class="flex min-w-0 flex-col items-start text-left">
        <span class="flex max-w-full gap-1 font-medium">
          <span class="truncate">{{ headline }}</span>
          <span
            v-if="view.running.length > 1"
            class="shrink-0 font-normal opacity-70"
          >{{
            t('agentBridge.indicator.more', { n: view.running.length - 1 })
          }}</span>
        </span>
        <span
          v-if="firstDetail"
          class="max-w-full truncate opacity-70"
        >{{ firstDetail }}</span>
        <span
          v-if="firstPercent !== null"
          class="mt-1 h-1 w-40 overflow-hidden rounded bg-violet-100 dark:bg-violet-500/20"
        >
          <span
            class="block h-full bg-violet-500"
            :style="{ width: `${firstPercent}%` }"
          />
        </span>
      </span>
    </button>
  </div>
  <!-- Outside the v-if: the dialog stays open after the indicator hides. -->
  <AgentBridgeDialog ref="settings" />
</template>
