/**
 * Time navigation over a time-sorted result: what the user typed, and the log
 * timestamp it points at. Log timestamps are naive wall-clock readings
 * (`2026-11-30T14:03:22.123456`), so arithmetic on them is done as if they were
 * UTC - the backend sorts them the same way, without any zone.
 */

/** A move relative to the current row, or to a time of day on the current row's day. */
export type TimeJump =
  | { kind: 'relative'; ms: number }
  | { kind: 'clock'; hours: number; minutes: number; seconds: number };

const UNIT_MS: Record<string, number> = {
  ms: 1,
  s: 1000,
  sec: 1000,
  m: 60_000,
  min: 60_000,
  h: 3_600_000,
  d: 86_400_000,
};

// Longer units first, so `ms` and `min` are not read as `m`
const PART = /(\d+(?:\.\d+)?)(ms|sec|min|s|m|h|d)/y;

/**
 * Reads a jump: `+30s`, `-2m`, `1h30m`, `-90` (bare number = seconds), or a time
 * of day `14:05` / `14:05:30`. Null when the text is none of these.
 */
export function parseTimeJump(input: string): TimeJump | null {
  const text = input.trim().toLowerCase().replace(/\s+/g, '');
  if (!text) return null;

  const clock = /^(\d{1,2}):(\d{2})(?::(\d{2}))?$/.exec(text);
  if (clock) {
    const [hours, minutes, seconds] = [clock[1], clock[2], clock[3] ?? '0'].map(Number);
    if (hours > 23 || minutes > 59 || seconds > 59) return null;
    return { kind: 'clock', hours, minutes, seconds };
  }

  const sign = text.startsWith('-') ? -1 : 1;
  const body = text.replace(/^[+-]/, '');
  if (!body) return null;
  if (/^\d+(\.\d+)?$/.test(body)) return { kind: 'relative', ms: sign * Number(body) * 1000 };

  let total = 0;
  PART.lastIndex = 0;
  while (PART.lastIndex < body.length) {
    const match = PART.exec(body);
    if (!match) return null;
    total += Number(match[1]) * UNIT_MS[match[2]];
  }
  return { kind: 'relative', ms: sign * total };
}

const NAIVE = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.(\d+))?$/;

/** A naive log timestamp as milliseconds, read as if it were UTC. Null if unparseable. */
export function naiveToMs(timestamp: string): number | null {
  const match = NAIVE.exec(timestamp);
  if (!match) return null;
  const [year, month, day, hour, minute, second] = match.slice(1, 7).map(Number);
  const millis = Number((match[7] ?? '').padEnd(3, '0').slice(0, 3));
  return Date.UTC(year, month - 1, day, hour, minute, second, millis);
}

/** Milliseconds back to a naive timestamp the backend parses (`2026-11-30T14:03:22.123`). */
export function msToNaive(ms: number): string {
  return new Date(ms).toISOString().slice(0, 23);
}

/**
 * The naive log timestamp `jump` points at, starting from the row at `anchor`.
 *
 * A clock time is read on the clock the UI shows (`utc`, or this machine's) and
 * on the day the anchor row is shown on there. `offsetMinutes` is the anchor
 * service's log clock (see formatLogTime); null means its times are shown raw,
 * so the typed time is taken as a raw log time too.
 */
export function resolveTimeJump(
  anchor: string,
  jump: TimeJump,
  offsetMinutes: number | null,
  utc: boolean,
): string | null {
  const raw = naiveToMs(anchor);
  if (raw === null) return null;
  if (jump.kind === 'relative') return msToNaive(raw + jump.ms);

  const { hours, minutes, seconds } = jump;
  if (offsetMinutes === null) {
    const day = new Date(raw);
    return msToNaive(
      Date.UTC(day.getUTCFullYear(), day.getUTCMonth(), day.getUTCDate(), hours, minutes, seconds),
    );
  }
  const shown = new Date(raw - offsetMinutes * 60_000);
  const instant = utc
    ? Date.UTC(
        shown.getUTCFullYear(),
        shown.getUTCMonth(),
        shown.getUTCDate(),
        hours,
        minutes,
        seconds,
      )
    : new Date(
        shown.getFullYear(),
        shown.getMonth(),
        shown.getDate(),
        hours,
        minutes,
        seconds,
      ).getTime();
  return msToNaive(instant + offsetMinutes * 60_000);
}
