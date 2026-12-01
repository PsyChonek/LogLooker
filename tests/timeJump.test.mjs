import assert from 'node:assert/strict';
import test from 'node:test';
import {
  msToNaive,
  naiveToMs,
  parseTimeJump,
  pickerJump,
  resolveTimeJump,
} from '../src/utils/timeJump.ts';

test('relative jumps read signs, units and compound durations', () => {
  assert.deepEqual(parseTimeJump('+30s'), { kind: 'relative', ms: 30_000 });
  assert.deepEqual(parseTimeJump('-2m'), { kind: 'relative', ms: -120_000 });
  assert.deepEqual(parseTimeJump('1h30m'), { kind: 'relative', ms: 5_400_000 });
  assert.deepEqual(parseTimeJump(' - 1 min 15 sec '), { kind: 'relative', ms: -75_000 });
  assert.deepEqual(parseTimeJump('500ms'), { kind: 'relative', ms: 500 });
  assert.deepEqual(parseTimeJump('-90'), { kind: 'relative', ms: -90_000 });
});

test('a time of day is a clock jump', () => {
  assert.deepEqual(parseTimeJump('14:05'), { kind: 'clock', hours: 14, minutes: 5, seconds: 0 });
  assert.deepEqual(parseTimeJump('7:05:30'), { kind: 'clock', hours: 7, minutes: 5, seconds: 30 });
});

test('a date and time is a jump to that moment', () => {
  const expected = { kind: 'datetime', year: 2026, month: 11, day: 30, hours: 14, minutes: 5 };
  assert.deepEqual(parseTimeJump('2026-11-30 14:05'), { ...expected, seconds: 0 });
  assert.deepEqual(parseTimeJump('2026-11-30T14:05:30'), { ...expected, seconds: 30 });
  assert.deepEqual(parseTimeJump('30.11.2026 14:05:30'), { ...expected, seconds: 30 });
  assert.deepEqual(parseTimeJump('30. 11. 2026 14:05'), { ...expected, seconds: 0 });
  assert.deepEqual(pickerJump('2026-11-30T14:05'), { ...expected, seconds: 0 });
  assert.equal(pickerJump(''), null);
});

test('anything else is refused', () => {
  for (const text of [
    '',
    '+',
    'abc',
    '10x',
    '25:00',
    '12:60',
    '1m abc',
    's',
    '2026-02-30 10:00',
    '31.04.2026 10:00',
    '2026-11-30 24:00',
  ]) {
    assert.equal(parseTimeJump(text), null, text);
  }
});

test('naive timestamps round-trip through milliseconds', () => {
  const ms = naiveToMs('2026-11-30T14:03:22.123456');
  assert.equal(msToNaive(ms), '2026-11-30T14:03:22.123');
  assert.equal(naiveToMs('2026-11-30T14:03:22'), Date.UTC(2026, 10, 30, 14, 3, 22));
  assert.equal(naiveToMs('not a time'), null);
});

test('relative jumps cross minute and day boundaries', () => {
  const jump = parseTimeJump('+90s');
  assert.equal(resolveTimeJump('2026-11-30T23:59:00', jump, 0, true), '2026-12-01T00:00:30.000');
});

test('a clock jump lands on the anchor day as shown, then back on the log clock', () => {
  const jump = parseTimeJump('09:00');
  // The log clock runs 60 minutes ahead of UTC: 00:30 on the log is 23:30 UTC the day before
  assert.equal(resolveTimeJump('2026-11-30T00:30:00', jump, 60, true), '2026-11-29T10:00:00.000');
  // Unknown log clock: the typed time is a raw log time on the raw day
  assert.equal(resolveTimeJump('2026-11-30T00:30:00', jump, null, true), '2026-11-30T09:00:00.000');
});

test('a date and time needs no anchor row and lands on the log clock', () => {
  const jump = parseTimeJump('2026-11-29 23:30');
  assert.equal(resolveTimeJump(null, jump, 60, true), '2026-11-30T00:30:00.000');
  assert.equal(resolveTimeJump(null, jump, null, true), '2026-11-29T23:30:00.000');
  // Relative and clock jumps still need one
  assert.equal(resolveTimeJump(null, parseTimeJump('+30s'), 0, true), null);
});
