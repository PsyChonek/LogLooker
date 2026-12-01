/**
 * Time navigation over a time-sorted result: what the user typed, and the log
 * timestamp it points at. Log timestamps are naive wall-clock readings
 * (`2026-11-30T14:03:22.123456`), so arithmetic on them is done as if they were
 * UTC - the backend sorts them the same way, without any zone.
 */

interface ClockTime {
  hours: number;
  minutes: number;
  seconds: number;
}

interface CalendarDay {
  year: number;
  month: number;
  day: number;
}

/** A move relative to the current row, to a time of day on the current row's
 * day, or to a specific date and time. */
export type TimeJump =
  | { kind: 'relative'; ms: number }
  | ({ kind: 'clock' } & ClockTime)
  | ({ kind: 'datetime' } & CalendarDay & ClockTime);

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

const TIME = String.raw`(\d{1,2}):(\d{2})(?::(\d{2}))?`;
// 2026-11-30 14:05[:30], also with the ISO `T`
const ISO_DATETIME = new RegExp(String.raw`^(\d{4})-(\d{1,2})-(\d{1,2})(?:t|\s+)${TIME}$`);
// 30.11.2026 14:05[:30], as dates are written here
const DOTTED_DATETIME = new RegExp(String.raw`^(\d{1,2})\.\s*(\d{1,2})\.\s*(\d{4})\s+${TIME}$`);
const CLOCK = new RegExp(`^${TIME}$`);

function clockTime(hours: string, minutes: string, seconds = '0'): ClockTime | null {
  const time = { hours: Number(hours), minutes: Number(minutes), seconds: Number(seconds) };
  return time.hours > 23 || time.minutes > 59 || time.seconds > 59 ? null : time;
}

function calendarDay(year: string, month: string, day: string): CalendarDay | null {
  const parsed = { year: Number(year), month: Number(month), day: Number(day) };
  // Date.UTC rolls 31.2. over into March; a real date survives the round trip
  const check = new Date(Date.UTC(parsed.year, parsed.month - 1, parsed.day));
  return check.getUTCMonth() === parsed.month - 1 && check.getUTCDate() === parsed.day
    ? parsed
    : null;
}

function dateTime(day: CalendarDay | null, time: ClockTime | null): TimeJump | null {
  return day && time ? { kind: 'datetime', ...day, ...time } : null;
}

/**
 * Reads a jump: `+30s`, `-2m`, `1h30m`, `-90` (bare number = seconds), a time
 * of day `14:05` / `14:05:30`, or a date and time `2026-11-30 14:05` /
 * `30.11.2026 14:05:30`. Null when the text is none of these.
 */
export function parseTimeJump(input: string): TimeJump | null {
  const spaced = input.trim().toLowerCase();
  if (!spaced) return null;

  const iso = ISO_DATETIME.exec(spaced);
  if (iso) return dateTime(calendarDay(iso[1], iso[2], iso[3]), clockTime(iso[4], iso[5], iso[6]));
  const dotted = DOTTED_DATETIME.exec(spaced);
  if (dotted) {
    return dateTime(
      calendarDay(dotted[3], dotted[2], dotted[1]),
      clockTime(dotted[4], dotted[5], dotted[6]),
    );
  }

  const text = spaced.replace(/\s+/g, '');
  const clock = CLOCK.exec(text);
  if (clock) {
    const time = clockTime(clock[1], clock[2], clock[3]);
    return time && { kind: 'clock', ...time };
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

/** The value a minute-precision picker holds (`2026-11-30T14:05`) as a jump. */
export function pickerJump(value: string): TimeJump | null {
  return /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/.test(value) ? parseTimeJump(value) : null;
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
 * A wall time as shown in the UI, back on the log clock. `offsetMinutes` is the
 * service's log clock (see formatLogTime); null means its times are shown raw,
 * so the wall time already is a raw log time.
 */
function shownToNaive(
  { year, month, day }: CalendarDay,
  { hours, minutes, seconds }: ClockTime,
  offsetMinutes: number | null,
  utc: boolean,
): string {
  const asUtc = Date.UTC(year, month - 1, day, hours, minutes, seconds);
  if (offsetMinutes === null) return msToNaive(asUtc);
  const instant = utc ? asUtc : new Date(year, month - 1, day, hours, minutes, seconds).getTime();
  return msToNaive(instant + offsetMinutes * 60_000);
}

/** The day a naive log timestamp is shown on, on the clock the UI shows. */
function shownDay(raw: number, offsetMinutes: number | null, utc: boolean): CalendarDay {
  if (offsetMinutes === null || utc) {
    const day = new Date(raw - (offsetMinutes ?? 0) * 60_000);
    return { year: day.getUTCFullYear(), month: day.getUTCMonth() + 1, day: day.getUTCDate() };
  }
  const day = new Date(raw - offsetMinutes * 60_000);
  return { year: day.getFullYear(), month: day.getMonth() + 1, day: day.getDate() };
}

/**
 * The naive log timestamp `jump` points at. Relative and clock jumps measure
 * from `anchor`, the current row's timestamp; a date and time stands alone.
 *
 * Clock and date-time jumps are read on the clock the UI shows (`utc`, or this
 * machine's), and put back on the log clock with `offsetMinutes`.
 */
export function resolveTimeJump(
  anchor: string | null,
  jump: TimeJump,
  offsetMinutes: number | null,
  utc: boolean,
): string | null {
  if (jump.kind === 'datetime') return shownToNaive(jump, jump, offsetMinutes, utc);
  const raw = anchor ? naiveToMs(anchor) : null;
  if (raw === null) return null;
  if (jump.kind === 'relative') return msToNaive(raw + jump.ms);
  return shownToNaive(shownDay(raw, offsetMinutes, utc), jump, offsetMinutes, utc);
}
