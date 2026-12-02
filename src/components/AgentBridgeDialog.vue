<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref } from 'vue';
import { useI18n } from 'vue-i18n';
import {
  getActivity,
  getStatus,
  onActivity,
  regenerateToken,
  setAutoApprove,
  setEnabled,
  setPort,
  type ActivityEntry,
  type Status,
} from 'tauri-plugin-agent-bridge-api';
import BaseCheckbox from '@/components/BaseCheckbox.vue';
import { maskToken } from '@/utils/agentBridge';
import { useAgentBridge } from '@/composables/useAgentBridge';

const { t } = useI18n();
const { setStatus } = useAgentBridge();

const ACTIVITY_SHOWN = 15;

const dialog = ref<HTMLDialogElement | null>(null);
const status = ref<Status | null>(null);
const activity = ref<ActivityEntry[]>([]);
const busy = ref(false);
const error = ref<string | null>(null);
const portInput = ref('');
const showCommand = ref(false);
const copied = ref(false);
let stopActivity: (() => void) | null = null;
let previousFocus: HTMLElement | null = null;

const statusText = computed(() => {
  const current = status.value;
  if (!current) return '';
  if (current.error) return t('agentBridge.statusError', { error: current.error });
  if (current.running) return t('agentBridge.statusRunning', { port: current.port });
  return t('agentBridge.statusOff');
});

const recentActivity = computed(() => activity.value.slice(-ACTIVITY_SHOWN).reverse());

// The command carries the token, so it stays masked until asked for
const maskedCommand = computed(() => {
  const command = status.value?.claudeCommand ?? '';
  return showCommand.value ? command : maskToken(command);
});

async function run(action: () => Promise<void>) {
  busy.value = true;
  error.value = null;
  try {
    await action();
  } catch (e) {
    error.value = String(e);
  } finally {
    busy.value = false;
  }
}

function apply(next: Status) {
  status.value = next;
  setStatus(next);
  portInput.value = String(next.port);
}

function toggleEnabled(enabled: boolean) {
  return run(async () => apply(await setEnabled(enabled)));
}

function applyPort() {
  const port = Number(portInput.value);
  if (!Number.isInteger(port) || port < 1024 || port > 65535) {
    error.value = t('agentBridge.portInvalid');
    return;
  }
  if (port === status.value?.port) return;
  return run(async () => apply(await setPort(port)));
}

function regenerate() {
  return run(async () => {
    apply(await regenerateToken());
    copied.value = false;
  });
}

function toggleAutoApprove(tool: string, allowed: boolean) {
  return run(async () => apply(await setAutoApprove(tool, allowed)));
}

async function copyCommand() {
  const command = status.value?.claudeCommand;
  if (!command) return;
  try {
    await navigator.clipboard.writeText(command);
    copied.value = true;
  } catch (e) {
    error.value = String(e);
  }
}

function formatTime(timestampMs: number) {
  return new Date(timestampMs).toLocaleTimeString();
}

async function open() {
  previousFocus = document.activeElement as HTMLElement | null;
  showCommand.value = false;
  copied.value = false;
  dialog.value?.showModal();
  await run(async () => {
    apply(await getStatus());
    activity.value = await getActivity();
    stopActivity ??= await onActivity((entry) => {
      activity.value = [...activity.value.slice(-199), entry];
    });
  });
}

function close() {
  stopActivity?.();
  stopActivity = null;
  dialog.value?.close();
  void nextTick(() => {
    if (previousFocus?.isConnected) previousFocus.focus();
  });
}

onBeforeUnmount(() => stopActivity?.());

defineExpose({ open });
</script>

<template>
  <Teleport to="body">
    <dialog
      ref="dialog"
      aria-labelledby="agent-bridge-title"
      class="m-auto w-[calc(100%-2rem)] max-w-2xl max-h-[calc(100%-2rem)] rounded-lg border border-gray-200 bg-white p-6 text-gray-800 shadow-xl backdrop:bg-black/40 dark:border-gray-700 dark:bg-gray-800 dark:text-gray-100"
      @cancel.prevent="close"
    >
      <h2
        id="agent-bridge-title"
        class="mb-2 text-lg font-semibold"
      >
        {{ t('agentBridge.title') }}
      </h2>
      <p class="mb-4 text-sm text-gray-500 dark:text-gray-400">
        {{ t('agentBridge.intro') }}
      </p>

      <div class="space-y-4 text-sm">
        <div class="flex flex-wrap items-center gap-3">
          <div class="flex rounded-md bg-gray-100 dark:bg-gray-700 p-0.5 text-xs">
            <button
              v-for="option in [
                { value: false, label: t('agentBridge.off') },
                { value: true, label: t('agentBridge.on') },
              ]"
              :key="String(option.value)"
              :disabled="busy || !status"
              :aria-pressed="status?.enabled === option.value"
              :class="[
                'px-2.5 py-1 rounded transition-colors disabled:opacity-50',
                status?.enabled === option.value
                  ? 'bg-white dark:bg-gray-800 text-gray-800 dark:text-gray-100 font-medium shadow-sm'
                  : 'text-gray-500 dark:text-gray-400 hover:text-gray-700 dark:hover:text-gray-200',
              ]"
              @click="toggleEnabled(option.value)"
            >
              {{ option.label }}
            </button>
          </div>
          <span
            role="status"
            aria-live="polite"
            :class="
              status?.error
                ? 'text-red-600 dark:text-red-400'
                : status?.running
                  ? 'text-green-700 dark:text-green-400'
                  : 'text-gray-500 dark:text-gray-400'
            "
          >
            {{ statusText }}
          </span>
        </div>

        <div class="flex items-center gap-2">
          <label
            for="agent-bridge-port"
            class="text-xs text-gray-500 dark:text-gray-400"
          >{{ t('agentBridge.port') }}</label>
          <input
            id="agent-bridge-port"
            v-model="portInput"
            type="number"
            min="1024"
            max="65535"
            :disabled="busy || !status"
            class="w-24 px-2 py-1 rounded text-xs border border-gray-200 dark:border-gray-600 bg-white dark:bg-gray-800 text-gray-800 dark:text-gray-100 disabled:opacity-50"
            @keydown.enter="applyPort"
            @change="applyPort"
          >
          <span class="text-xs text-gray-400 dark:text-gray-500">{{ t('agentBridge.portHint') }}</span>
        </div>

        <div class="pt-3 border-t border-gray-100 dark:border-gray-700">
          <div class="mb-1 text-xs font-medium text-gray-600 dark:text-gray-300">
            {{ t('agentBridge.connect') }}
          </div>
          <template v-if="status?.claudeCommand">
            <code
              class="block break-all rounded bg-gray-100 dark:bg-gray-900 px-2 py-1.5 font-mono text-xs text-gray-700 dark:text-gray-300"
            >{{ maskedCommand }}</code>
            <div class="mt-2 flex flex-wrap gap-2">
              <button
                class="px-2.5 py-1 rounded text-xs border border-gray-200 dark:border-gray-600 text-gray-600 dark:text-gray-300 hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors disabled:opacity-50"
                @click="copyCommand"
              >
                {{ copied ? t('agentBridge.copied') : t('agentBridge.copy') }}
              </button>
              <button
                class="px-2.5 py-1 rounded text-xs border border-gray-200 dark:border-gray-600 text-gray-600 dark:text-gray-300 hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors"
                @click="showCommand = !showCommand"
              >
                {{ showCommand ? t('agentBridge.hideToken') : t('agentBridge.showToken') }}
              </button>
              <button
                class="px-2.5 py-1 rounded text-xs border border-gray-200 dark:border-gray-600 text-gray-600 dark:text-gray-300 hover:bg-gray-100 dark:hover:bg-gray-700 transition-colors disabled:opacity-50"
                :disabled="busy"
                :title="t('agentBridge.regenerateHint')"
                @click="regenerate"
              >
                {{ t('agentBridge.regenerate') }}
              </button>
            </div>
            <p class="mt-1 text-[11px] text-gray-400 dark:text-gray-500">
              {{ t('agentBridge.connectHint') }}
            </p>
          </template>
          <p
            v-else
            class="text-xs text-gray-500 dark:text-gray-400"
          >
            {{ t('agentBridge.connectAfterEnable') }}
          </p>
        </div>

        <div
          v-if="status"
          class="pt-3 border-t border-gray-100 dark:border-gray-700"
        >
          <div class="mb-1 text-xs font-medium text-gray-600 dark:text-gray-300">
            {{ t('agentBridge.tools') }}
          </div>
          <ul class="space-y-1">
            <li
              v-for="tool in status.tools"
              :key="tool.name"
              class="flex items-center gap-2 text-xs"
            >
              <span
                class="w-12 shrink-0 rounded px-1.5 py-0.5 text-center text-[10px] font-medium uppercase"
                :class="
                  tool.access === 'write'
                    ? 'bg-amber-100 text-amber-800 dark:bg-amber-900/40 dark:text-amber-300'
                    : 'bg-gray-100 text-gray-600 dark:bg-gray-700 dark:text-gray-300'
                "
              >{{ tool.access === 'write' ? t('agentBridge.write') : t('agentBridge.read') }}</span>
              <span
                class="font-mono text-gray-700 dark:text-gray-200"
                :title="tool.description"
              >{{ tool.name }}</span>
              <BaseCheckbox
                v-if="tool.access === 'write'"
                class="ml-auto text-gray-500 dark:text-gray-400"
                :model-value="tool.autoApprove"
                :disabled="busy"
                @update:model-value="(allowed: boolean) => toggleAutoApprove(tool.name, allowed)"
              >
                {{ t('agentBridge.autoApprove') }}
              </BaseCheckbox>
            </li>
          </ul>
        </div>

        <div
          v-if="status"
          class="pt-3 border-t border-gray-100 dark:border-gray-700"
        >
          <div class="mb-1 text-xs font-medium text-gray-600 dark:text-gray-300">
            {{ t('agentBridge.activity') }}
          </div>
          <p
            v-if="recentActivity.length === 0"
            class="text-xs text-gray-400 dark:text-gray-500"
          >
            {{ t('agentBridge.noActivity') }}
          </p>
          <ul
            v-else
            class="max-h-40 space-y-0.5 overflow-y-auto font-mono text-[11px]"
          >
            <li
              v-for="entry in recentActivity"
              :key="entry.id"
              class="flex gap-2"
              :title="entry.error ?? entry.args"
            >
              <span class="shrink-0 text-gray-400 dark:text-gray-500">{{ formatTime(entry.timestampMs) }}</span>
              <span class="shrink-0 text-gray-700 dark:text-gray-200">{{ entry.tool }}</span>
              <span
                class="shrink-0"
                :class="
                  entry.outcome === 'ok'
                    ? 'text-green-700 dark:text-green-400'
                    : entry.outcome === 'denied'
                      ? 'text-amber-700 dark:text-amber-400'
                      : 'text-red-600 dark:text-red-400'
                "
              >{{ t(`agentBridge.outcome.${entry.outcome}`) }}</span>
              <span class="shrink-0 text-gray-400 dark:text-gray-500">{{ entry.durationMs }} ms</span>
              <span class="truncate text-gray-500 dark:text-gray-400">{{ entry.error ?? entry.args }}</span>
            </li>
          </ul>
        </div>
      </div>

      <p
        v-if="error"
        role="alert"
        class="mt-3 text-sm text-red-700 dark:text-red-300"
      >
        {{ error }}
      </p>
      <div class="mt-6 flex justify-end">
        <button
          autofocus
          class="rounded-md border border-gray-300 px-4 py-2 text-sm focus-visible:outline-2 focus-visible:outline-blue-600 dark:border-gray-600"
          @click="close"
        >
          {{ t('agentBridge.close') }}
        </button>
      </div>
    </dialog>
  </Teleport>
</template>
