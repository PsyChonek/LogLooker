import { ref } from 'vue';
import { watchActivity, type AgentActivity } from 'tauri-plugin-agent-bridge-api';

// Running and recent agent calls (newest first), shared by every component.
const activity = ref<AgentActivity>({ running: [], recent: [] });
let started = false;

export function useAgentActivity() {
  if (!started) {
    started = true;
    // Outside Tauri (plain browser dev) the plugin is not there; nothing to show.
    watchActivity((current) => (activity.value = current)).catch(() => undefined);
  }
  return { activity };
}
