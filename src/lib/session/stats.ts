import { writable } from "svelte/store";

import { withBase } from "../base";
import { STATS_POLL_MS } from "../constants";
import type { WsServerConfig } from "../protocol";

/** System statistics for one terminal's server. */
export type StatsData = {
  cpu: number;
  memory: number;
  disk?: number;
  gpu?: number | null;
  load?: string;
  up: number;
  down: number;
  time: number;
};

/** Accessors for the reactive values that drive the stats poller. The
 *  component reads them at each tick / restart, so a mid-timer change to the
 *  session key or the active shell's server config is picked up without
 *  restarting the timer. */
type StatsParams = {
  sessionName: () => string;
  shellServers: () => Record<number, WsServerConfig | null>;
  activeId: () => number;
  connected: () => boolean;
};

/** Give up on an unanswered `/api/stats` after this long (ms).
 *
 *  A request that never answers would otherwise hold the single in-flight slot
 *  forever and freeze the panel on its last numbers — the same reason the link
 *  probe has `STALE_PROBE_MS`. Shorter than the generic API timeout: these are
 *  cheap one-second samples, and a missed one is simply skipped. */
const STALE_STATS_MS = 5000;

/** Polls `/api/stats` once per second for the active shell. Remote shells
 *  report the stats of their SSH host; local shells keep reporting the machine
 *  running sshweb-server. Only the active shell is polled; the timer restarts
 *  when the active tab or the connection state changes.
 *
 *  The ticks are guarded like the link-quality probe (`session/latency.ts`):
 *  hidden tabs skip them (a background tab's timers are throttled to ~1/min,
 *  so the samples would be noise, and the panel is invisible anyway), and only
 *  one request may be in flight — otherwise a slow answer resolves out of
 *  order and the displayed numbers jump backwards. */
export function createStatsPolling() {
  const byShell = writable<Record<number, StatsData>>({});
  let timer: ReturnType<typeof setInterval> | null = null;
  /** When the single in-flight request was started, or `null` when idle. */
  let inflightAt: number | null = null;
  let inflightCtrl: AbortController | null = null;
  let visible = true;

  async function pollOnce(params: StatsParams, force = false) {
    // Never ask without a live socket or an active shell: a disconnected
    // session has no stats to show, and `/api/stats` would just fail (or,
    // worse, report the machine running sshweb as if it were the tab's host).
    if (!params.connected()) return;
    const activeId = params.activeId();
    if (activeId < 0) return;
    // Scheduled ticks are skipped in a hidden tab; the *first* sample is
    // forced, so a page opened in the background (restored tab, another
    // window) does not stay blank until a `visibilitychange` arrives.
    if (!visible && !force) return;
    // One request at a time (see the doc comment). A request older than
    // `STALE_STATS_MS` is aborted before starting its replacement.
    const now = performance.now();
    if (inflightAt !== null && now - inflightAt < STALE_STATS_MS) return;
    inflightCtrl?.abort();
    const ctrl = new AbortController();
    inflightCtrl = ctrl;
    const sessionName = params.sessionName();
    const shellServers = params.shellServers();
    // The mount prefix belongs here, not in `fetch`: the poller bypasses
    // `api.ts::request` (it needs its own abort controller), so it would
    // otherwise hit the proxy's root (已知坑 125).
    const url = withBase(
      sessionName && shellServers[activeId]
        ? `/api/stats?session=${encodeURIComponent(
            sessionName,
          )}&sid=${activeId}`
        : "/api/stats",
    );
    inflightAt = now;
    try {
      const res = await fetch(url, { signal: ctrl.signal });
      if (ctrl.signal.aborted || res.status !== 200) return;
      const data = await res.json();
      if (ctrl.signal.aborted) return;
      // Stored under the id the request was made for, which is the shell the
      // numbers belong to — switching tabs while it was in flight does not
      // misattribute them.
      byShell.update((m) => ({
        ...m,
        [activeId]: {
          cpu: data.cpu,
          memory: data.memory,
          disk: typeof data.disk === "number" ? data.disk : undefined,
          gpu: typeof data.gpu === "number" ? data.gpu : null,
          load: typeof data.load === "string" ? data.load : "",
          up: data.up,
          down: data.down,
          time: data.time,
        },
      }));
    } catch {
      // Ignore transient/aborted failures; keep the previous values.
    } finally {
      // Only release the slot if it is still this request's: a request that
      // outlived `STALE_STATS_MS` may already have been superseded, and
      // clearing the newer marker would allow a second one in flight.
      if (inflightAt === now) {
        inflightAt = null;
        inflightCtrl = null;
      }
    }
  }

  /** Restart the 1s poller for the current active shell (no-op when there is
   *  no active shell or the connection is down). */
  function restart(params: StatsParams) {
    if (timer) {
      clearInterval(timer);
      timer = null;
    }
    if (params.activeId() >= 0 && params.connected()) {
      visible = document.visibilityState !== "hidden";
      // Force the first sample (see `pollOnce`).
      void pollOnce(params, true);
      timer = setInterval(() => void pollOnce(params), STATS_POLL_MS);
    }
  }

  /** Stop the poller (on disconnect / unmount). */
  function stop() {
    if (timer) {
      clearInterval(timer);
      timer = null;
    }
    inflightCtrl?.abort();
    inflightCtrl = null;
    inflightAt = null;
  }

  /** Track tab visibility the way the link probe does: skipping hidden ticks,
   *  then taking one sample as soon as the tab is visible again. */
  function onVisibilityChange(params?: StatsParams) {
    visible = document.visibilityState !== "hidden";
    // Take a sample immediately on becoming visible: a scheduled tick could be
    // up to a second away, and the panel would otherwise keep pre-hide numbers.
    if (visible && params && timer !== null) void pollOnce(params, true);
  }

  /** Drop stats for shells that no longer exist (closed tabs), so a long
   *  session doesn't accumulate stale records. Only the active shell is
   *  polled, but switching tabs leaves the previous shell's entry behind. */
  function prune(activeIds: number[]) {
    const keep = new Set(activeIds);
    byShell.update((m) => {
      const next: Record<number, StatsData> = {};
      for (const [id, data] of Object.entries(m)) {
        const sid = Number(id);
        if (keep.has(sid)) next[sid] = data;
      }
      return next;
    });
  }

  return { byShell, restart, stop, prune, onVisibilityChange };
}
