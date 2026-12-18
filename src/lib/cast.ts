/**
 * @file Pure TypeScript parser and timeline helper for asciinema v2 (`.cast`)
 * terminal recordings. Zero external dependencies.
 */

export type CastEvent = {
  /** Original elapsed time in seconds since recording start. */
  rawTime: number;
  /** Playback time in seconds (with optional idle-gap clamping applied). */
  time: number;
  /** Terminal output chunk. */
  data: string;
};

export type CastRecording = {
  title: string;
  width: number;
  height: number;
  timestamp: number | null;
  events: CastEvent[];
  /** Total playback duration in seconds under the current idle limit. */
  duration: number;
  /** Uncompressed original duration in seconds. */
  rawDuration: number;
};

/** Parse an asciinema v2 `.cast` text payload. Throws an Error if the header
 *  is missing or not version 2. */
export function parseCast(
  raw: string,
  fallbackTitle = "recording.cast",
  idleLimitSec: number | null = 2,
): CastRecording {
  const lines = raw.split(/\r?\n/);
  let headerIdx = -1;
  let header: Record<string, unknown> | null = null;

  for (let i = 0; i < lines.length; i++) {
    const trimmed = lines[i].trim();
    if (!trimmed) continue;
    try {
      const parsed = JSON.parse(trimmed);
      if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
        header = parsed as Record<string, unknown>;
        headerIdx = i;
        break;
      }
    } catch {
      throw new Error("无效的 .cast 文件（文件头 JSON 解析失败）");
    }
  }

  if (!header || header.version !== 2) {
    throw new Error("仅支持 asciinema v2 格式的 .cast 录屏文件");
  }

  const width =
    typeof header.width === "number" &&
    header.width >= 10 &&
    header.width <= 500
      ? Math.round(header.width)
      : 80;
  const height =
    typeof header.height === "number" &&
    header.height >= 4 &&
    header.height <= 200
      ? Math.round(header.height)
      : 24;
  const timestamp =
    typeof header.timestamp === "number" && Number.isFinite(header.timestamp)
      ? header.timestamp
      : null;
  const title =
    typeof header.title === "string" && header.title.trim()
      ? header.title.trim()
      : fallbackTitle;

  const rawEvents: Array<{ rawTime: number; data: string }> = [];
  for (let i = headerIdx + 1; i < lines.length; i++) {
    const trimmed = lines[i].trim();
    if (!trimmed) continue;
    try {
      const tuple = JSON.parse(trimmed);
      if (
        Array.isArray(tuple) &&
        tuple.length >= 3 &&
        typeof tuple[0] === "number" &&
        Number.isFinite(tuple[0]) &&
        tuple[1] === "o" &&
        typeof tuple[2] === "string"
      ) {
        rawEvents.push({ rawTime: Math.max(0, tuple[0]), data: tuple[2] });
      }
    } catch {
      // Skip truncated trailing line (e.g. from an interrupted capture).
    }
  }

  rawEvents.sort((a, b) => a.rawTime - b.rawTime);
  const events = applyIdleLimit(rawEvents, idleLimitSec);
  const rawDuration =
    rawEvents.length > 0 ? rawEvents[rawEvents.length - 1].rawTime : 0;
  const duration = events.length > 0 ? events[events.length - 1].time : 0;

  return {
    title,
    width,
    height,
    timestamp,
    events,
    duration,
    rawDuration,
  };
}

/** Rebuild playback timestamps with an optional max-idle cap (in seconds). */
export function applyIdleLimit(
  rawEvents: ReadonlyArray<{ rawTime: number; data: string }>,
  idleLimitSec: number | null,
): CastEvent[] {
  const out: CastEvent[] = [];
  let prevRaw = 0;
  let accTime = 0;
  for (const ev of rawEvents) {
    const delta = Math.max(0, ev.rawTime - prevRaw);
    const clamped =
      idleLimitSec !== null && idleLimitSec > 0
        ? Math.min(delta, idleLimitSec)
        : delta;
    accTime += clamped;
    prevRaw = ev.rawTime;
    out.push({ rawTime: ev.rawTime, time: accTime, data: ev.data });
  }
  return out;
}

/** Recompute a recording's playback timestamps when the user toggles idle-gap
 *  compression without re-parsing the original JSONL. */
export function retimeCast(
  rec: CastRecording,
  idleLimitSec: number | null,
): CastRecording {
  const events = applyIdleLimit(rec.events, idleLimitSec);
  const duration = events.length > 0 ? events[events.length - 1].time : 0;
  return { ...rec, events, duration };
}

/** Format seconds as `mm:ss` (or `h:mm:ss` for recordings >= 1 hour). */
export function formatCastTime(sec: number): string {
  const total = Math.max(0, Math.floor(sec));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const mm = String(m).padStart(2, "0");
  const ss = String(s).padStart(2, "0");
  return h > 0 ? `${h}:${mm}:${ss}` : `${mm}:${ss}`;
}
