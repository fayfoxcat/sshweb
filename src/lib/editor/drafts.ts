import {
  EDITOR_DRAFT_PERSIST_MS,
  EDITOR_DRAFT_TTL_MS,
  EDITOR_DRAFTS_KEY,
} from "$lib/constants";
import type { Encoding as DraftEncoding } from "$lib/encoding";
import { storageGet, storageSet } from "$lib/storage";

/** One unsaved draft, exactly as stored in `EDITOR_DRAFTS_KEY`. */
export type Draft = { text: string; encoding: DraftEncoding; savedAt: number };

let draftCache: Record<string, Draft> | null = null;
let draftDirty = false;
let draftFlushTimer: ReturnType<typeof setTimeout> | null = null;
let draftFlushedAt = 0;

/** Wipe the in-memory draft cache and remove persisted drafts from
 *  sessionStorage (called on logout / auth revocation). */
export function clearEditorDraftCache(): void {
  if (draftFlushTimer !== null) {
    clearTimeout(draftFlushTimer);
    draftFlushTimer = null;
  }
  draftCache = null;
  draftDirty = false;
  try {
    sessionStorage.removeItem(EDITOR_DRAFTS_KEY);
  } catch {
    // ignore storage errors
  }
}

/** Write the cache to sessionStorage now, cancelling a pending coalesced
 *  write. No-op when nothing changed. */
export function flushDrafts(): void {
  if (draftFlushTimer !== null) {
    clearTimeout(draftFlushTimer);
    draftFlushTimer = null;
  }
  if (!draftDirty || draftCache === null) return;
  storageSet(EDITOR_DRAFTS_KEY, draftCache);
  draftDirty = false;
  draftFlushedAt = Date.now();
}

function scheduleDraftFlush(): void {
  draftDirty = true;
  if (draftFlushTimer !== null) return;
  const wait = Math.max(
    0,
    EDITOR_DRAFT_PERSIST_MS - (Date.now() - draftFlushedAt),
  );
  draftFlushTimer = setTimeout(() => {
    draftFlushTimer = null;
    flushDrafts();
  }, wait);
}

/** The shared draft table, read (and pruned of expired drafts) on first use. */
export function readDrafts(): Record<string, Draft> {
  if (draftCache !== null) return draftCache;
  let dropped = false;
  const now = Date.now();
  draftCache = storageGet<Record<string, Draft>>(
    EDITOR_DRAFTS_KEY,
    {},
    (raw) => {
      const all = JSON.parse(raw) as Record<string, Draft>;
      const fresh: Record<string, Draft> = {};
      for (const [p, d] of Object.entries(all)) {
        const stale =
          d &&
          typeof d.savedAt === "number" &&
          now - d.savedAt > EDITOR_DRAFT_TTL_MS;
        if (d && !stale) {
          fresh[p] = d;
        } else {
          dropped = true;
        }
      }
      return fresh;
    },
  );
  if (dropped) {
    draftDirty = true;
    flushDrafts();
  }
  return draftCache;
}

/** Replace the shared table and schedule its coalesced write. */
export function writeDrafts(drafts: Record<string, Draft>): void {
  draftCache = drafts;
  scheduleDraftFlush();
}
