import assert from 'node:assert/strict';
import test from 'node:test';
import {
  formatDuration,
  formatElapsed,
  indicatorView,
  LINGER_MS,
  progressPercent,
} from '../src/utils/agentActivity.ts';

function call(id, phase = 'running') {
  return {
    id,
    tool: `tool_${id}`,
    access: 'read',
    args: '{}',
    client: 'claude-code',
    phase,
    startedMs: 0,
    progress: null,
  };
}

function entry(id, timestampMs) {
  return {
    id,
    tool: `tool_${id}`,
    access: 'read',
    args: '{}',
    durationMs: 120,
    outcome: 'ok',
    error: null,
    timestampMs,
  };
}

test('calls waiting for confirmation come first', () => {
  const view = indicatorView({ running: [call(1), call(3, 'confirming'), call(2)], recent: [] }, 0);
  assert.deepEqual(
    view.running.map((c) => c.id),
    [3, 1, 2],
  );
  assert.equal(view.finished, null);
});

test('the last finished call shows only while fresh and nothing runs', () => {
  const recent = [entry(5, 10_000), entry(4, 9_000)];
  assert.equal(indicatorView({ running: [], recent }, 10_500).finished?.id, 5);
  assert.equal(indicatorView({ running: [], recent }, 10_000 + LINGER_MS).finished, null);
  assert.equal(indicatorView({ running: [call(6)], recent }, 10_500).finished, null);
  assert.equal(indicatorView({ running: [], recent: [] }, 0).finished, null);
});

test('progress becomes a clamped percentage when the total is known', () => {
  assert.equal(progressPercent(null), null);
  assert.equal(progressPercent({ progress: 3, total: null, message: 'x' }), null);
  assert.equal(progressPercent({ progress: 1, total: 3, message: null }), 33);
  assert.equal(progressPercent({ progress: 5, total: 3, message: null }), 100);
});

test('elapsed time and durations read naturally', () => {
  assert.equal(formatElapsed(-5), '0 s');
  assert.equal(formatElapsed(12_900), '12 s');
  assert.equal(formatElapsed(65_000), '1:05');
  assert.equal(formatDuration(350), '350 ms');
  assert.equal(formatDuration(1_240), '1.2 s');
  assert.equal(formatDuration(125_000), '2:05');
});
