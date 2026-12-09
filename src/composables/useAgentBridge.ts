import { ref } from 'vue';
import {
  getStatus,
  watchActivity,
  type AgentActivity,
  type Status,
} from 'tauri-plugin-agent-bridge-api';

// Shared by the header badge, the activity indicator and the AI access dialog:
// running and recent agent calls (newest first) and the bridge status.
const activity = ref<AgentActivity>({ running: [], recent: [] });
const status = ref<Status | null>(null);
let started = false;
let opener: (() => Promise<void> | void) | null = null;

function start() {
  if (started) return;
  started = true;
  // Outside Tauri (plain browser dev) the plugin is not there; nothing to show.
  watchActivity((current) => (activity.value = current)).catch(() => undefined);
  getStatus()
    .then((current) => (status.value = current))
    .catch(() => undefined);
}

/** The AI access dialog registers here, so anything can open the one instance. */
function registerSettingsOpener(open: () => Promise<void> | void) {
  opener = open;
}

function openSettings() {
  void opener?.();
}

/** The dialog reports every status it receives, so the badge follows its changes. */
function setStatus(next: Status) {
  status.value = next;
}

export function useAgentBridge() {
  start();
  return { activity, status, setStatus, registerSettingsOpener, openSettings };
}
