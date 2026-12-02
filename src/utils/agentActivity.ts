import type {
  ActivityEntry,
  AgentActivity,
  Progress,
  RunningCall,
} from 'tauri-plugin-agent-bridge-api';

/** How long the outcome of a finished call stays on screen. */
export const LINGER_MS = 4000;

export interface IndicatorView {
  /** Calls in flight. Calls waiting for confirmation come first, then by arrival. */
  running: RunningCall[];
  /** The last finished call while it is fresh and nothing else runs. */
  finished: ActivityEntry | null;
}

export function indicatorView(
  activity: AgentActivity,
  now: number,
  lingerMs = LINGER_MS,
): IndicatorView {
  const rank = (call: RunningCall) => (call.phase === 'confirming' ? 0 : 1);
  const running = [...activity.running].sort((a, b) => rank(a) - rank(b) || a.id - b.id);
  const last = activity.recent[0] ?? null;
  const fresh = last !== null && now - last.timestampMs < lingerMs;
  return { running, finished: running.length === 0 && fresh ? last : null };
}

/** Whole percent done, or null when the tool did not say how much work there is. */
export function progressPercent(progress: Progress | null): number | null {
  if (!progress?.total) return null;
  const percent = Math.round((progress.progress / progress.total) * 100);
  return Math.min(100, Math.max(0, percent));
}

/** Time since a call started: "12 s", then "1:05". */
export function formatElapsed(ms: number): string {
  const seconds = Math.max(0, Math.floor(ms / 1000));
  if (seconds < 60) return `${seconds} s`;
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`;
}

/** How long a finished call took: "350 ms", "1.2 s", "1:05". */
export function formatDuration(ms: number): string {
  if (ms < 1000) return `${Math.max(0, Math.round(ms))} ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)} s`;
  return formatElapsed(ms);
}
