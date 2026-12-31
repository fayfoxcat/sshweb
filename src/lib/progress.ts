import { writable } from "svelte/store";

export interface NavProgressState {
  /** Whether the progress bar is visible (opacity 1). */
  visible: boolean;
  /** Current width percentage in [0, 100]. */
  pct: number;
}

/**
 * Global top-navbar bottom-border progress bar store.
 *
 * Multiple overlapping async operations (delete, move, copy, extract, open
 * file, search, etc.) share one reference-counted progress bar. While at least
 * one operation is active, the bar smoothly advances from left to right; once
 * all operations finish, it snaps to 100%, holds for 1 second, and fades out
 * without affecting page layout.
 */
function createNavProgress() {
  const { subscribe, set } = writable<NavProgressState>({
    visible: false,
    pct: 0,
  });

  let active = 0;
  let pct = 0;
  let trickleTimer: ReturnType<typeof setInterval> | null = null;
  let holdTimer: ReturnType<typeof setTimeout> | null = null;
  let resetTimer: ReturnType<typeof setTimeout> | null = null;

  function clearTimers() {
    if (trickleTimer !== null) {
      clearInterval(trickleTimer);
      trickleTimer = null;
    }
    if (holdTimer !== null) {
      clearTimeout(holdTimer);
      holdTimer = null;
    }
    if (resetTimer !== null) {
      clearTimeout(resetTimer);
      resetTimer = null;
    }
  }

  function start(): () => void {
    active++;
    if (active === 1) {
      clearTimers();
      pct = 14;
      set({ visible: true, pct });
      trickleTimer = setInterval(() => {
        // Asymptotic approach toward 90% so long ops keep moving smoothly.
        const step = Math.max(0.6, (90 - pct) * 0.14);
        pct = Math.min(90, pct + step);
        set({ visible: true, pct });
      }, 160);
    }
    let finished = false;
    return () => {
      if (finished) return;
      finished = true;
      done();
    };
  }

  function done() {
    if (active <= 0) return;
    active--;
    if (active > 0) return;
    if (trickleTimer !== null) {
      clearInterval(trickleTimer);
      trickleTimer = null;
    }
    pct = 100;
    set({ visible: true, pct: 100 });
    // Keep at 100% for 1s, then fade out smoothly back to the navbar border.
    holdTimer = setTimeout(() => {
      holdTimer = null;
      set({ visible: false, pct: 100 });
      resetTimer = setTimeout(() => {
        resetTimer = null;
        if (active === 0) {
          pct = 0;
          set({ visible: false, pct: 0 });
        }
      }, 320);
    }, 1000);
  }

  return { subscribe, start, done };
}

export const navProgress = createNavProgress();
