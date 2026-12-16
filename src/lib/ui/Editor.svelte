<script module lang="ts">
  import {
    EDITOR_DRAFT_PERSIST_MS,
    EDITOR_DRAFT_TTL_MS,
    EDITOR_DRAFTS_KEY,
  } from "$lib/constants";
  import type { Encoding as DraftEncoding } from "$lib/encoding";
  import { storageGet, storageSet } from "$lib/storage";

  /** One unsaved draft, exactly as stored in `EDITOR_DRAFTS_KEY`. */
  type Draft = { text: string; encoding: DraftEncoding; savedAt: number };

  /** The whole draft table, parsed **once per page** and then kept in memory.
   *
   *  Module scope, not a component field: several editors are open at once and
   *  all share the single storage key, so a per-instance copy would let one
   *  editor's write drop another's draft (and closing an editor must not drop
   *  the table it borrowed).
   *
   *  Why not read/write through to `sessionStorage` on every call: the table may
   *  hold several drafts of up to `EDITOR_DRAFT_MAX_BYTES` each, and the
   *  save-on-edit path runs on a 400 ms debounce — that was `JSON.parse` +
   *  `JSON.stringify` of a multi-megabyte string per keystroke burst. The parse
   *  now happens once, the serialization is coalesced to one write per
   *  `EDITOR_DRAFT_PERSIST_MS`, and unload handlers flush synchronously.
   *
   *  Storage format is unchanged (`EDITOR_DRAFTS_KEY` → `{ [key]: Draft }`), so
   *  tables written by an older page load are read as-is. */
  let draftCache: Record<string, Draft> | null = null;
  /** The cache is newer than `sessionStorage` (a coalesced write is pending). */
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
  function flushDrafts(): void {
    if (draftFlushTimer !== null) {
      clearTimeout(draftFlushTimer);
      draftFlushTimer = null;
    }
    if (!draftDirty || draftCache === null) return;
    storageSet(EDITOR_DRAFTS_KEY, draftCache);
    draftDirty = false;
    draftFlushedAt = Date.now();
  }

  /** Mark the cache dirty and guarantee it reaches sessionStorage within
   *  `EDITOR_DRAFT_PERSIST_MS` (one timer, so N saves in a burst → 1 write). */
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
  function readDrafts(): Record<string, Draft> {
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
    // Expired drafts are dropped for good on first read (the pruned table is
    // written back), at most once per page load.
    if (dropped) {
      draftDirty = true;
      flushDrafts();
    }
    return draftCache;
  }

  /** Replace the shared table and schedule its coalesced write. */
  function writeDrafts(drafts: Record<string, Draft>): void {
    draftCache = drafts;
    scheduleDraftFlush();
  }
</script>

<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import {
    CheckIcon,
    ChevronDownIcon,
    CornerUpLeftIcon,
    CornerUpRightIcon,
    MinusIcon,
    RefreshCwIcon,
    RotateCcwIcon,
    SaveIcon,
    SearchIcon,
    XIcon,
  } from "$lib/icons";

  import type { WsClient, WsServer } from "$lib/protocol";
  import { lang, t } from "$lib/i18n";
  import { makeToast } from "$lib/toast";
  import type { Srocket } from "$lib/srocket";
  import {
    createStreamDecoder,
    decodeBytes,
    encodeText,
    ENCODINGS,
    type Encoding,
  } from "$lib/encoding";
  import { formatSize } from "$lib/format";
  import { basename } from "$lib/path";
  import {
    EDITOR_DRAFT_MAX_BYTES,
    LIGHT_MODE_LINE_LIMIT,
  } from "$lib/constants";
  import { editorKey } from "$lib/session/editors";
  import CodeEditor from "./CodeEditor.svelte";
  import ConfirmDialog from "./ConfirmDialog.svelte";
  import { createPointerDrag } from "./dragResize";

  interface Props {
    srocket: Srocket<WsServer, WsClient> | null;
    shellId: number | null;
    filePath: string;
    active?: boolean;
    /** Stacking order: higher = on top (multi-window layering). */
    zIndex?: number;
    onClose?: () => void;
    onMinimize?: () => void;
    /** Called when the user clicks this window (bring-to-front). */
    onActivate?: () => void;
    /** Called when the edited/dirty state changes (for the tab indicator). */
    onEditedChange?: (dirty: boolean) => void;
    /** Called to re-read the file from disk. */
    onReload?: () => void;
  }

  let {
    srocket,
    shellId,
    filePath,
    active = true,
    zIndex = 60,
    onClose = () => {},
    onMinimize = () => {},
    onActivate = () => {},
    onEditedChange = () => {},
    onReload = () => {},
  }: Props = $props();

  let encoding = $state<Encoding>("utf-8");
  let encodingMenu = $state(false);

  let edited = $state(false);
  /** Light mode (big file: no highlighting / diff, search stays enabled, 坑 5).
   *  Decided from the **decoded text** as soon as the bytes arrive —
   *  `CodeEditor` cannot decide this itself: it mounts before the read reply
   *  and its content is handed over afterwards. `null` = no content decoded
   *  yet. */
  let lightMode = $state<boolean | null>(null);
  let cursorLine = $state(1);
  let cursorCol = $state(1);
  let editor: CodeEditor;
  /** Whether the search/replace panel is open (drives the toolbar button). */
  let searchOpen = $state(false);

  // Window position / size (centered at 80% initially, then draggable).
  let winW = $state(Math.round(window.innerWidth * 0.8));
  let winH = $state(Math.round(window.innerHeight * 0.8));
  let posX = $state(0);
  let posY = $state(0);
  let draggingWin = $state(false);
  let resizingWin = $state(false);
  let dragStartMX = 0;
  let dragStartMY = 0;
  let dragStartX = 0;
  let dragStartY = 0;
  let resizeStartMX = 0;
  let resizeStartMY = 0;
  let resizeStartW = 0;
  let resizeStartH = 0;

  /** Window drag (title bar) and resize share one pointer-capture state
   *  machine (`createPointerDrag`), each with its own active gate. */
  const winDrag = createPointerDrag({
    start(event: PointerEvent) {
      if ((event.target as HTMLElement).closest("button, input, select")) {
        return false;
      }
      draggingWin = true;
      dragStartMX = event.clientX;
      dragStartMY = event.clientY;
      dragStartX = posX;
      dragStartY = posY;
      onActivate();
      event.preventDefault();
      return true;
    },
    move(event: PointerEvent) {
      posX = dragStartX + (event.clientX - dragStartMX);
      posY = dragStartY + (event.clientY - dragStartMY);
    },
    end() {
      draggingWin = false;
    },
  });

  const resizeDrag = createPointerDrag({
    start(event: PointerEvent) {
      resizingWin = true;
      resizeStartMX = event.clientX;
      resizeStartMY = event.clientY;
      resizeStartW = winW;
      resizeStartH = winH;
      event.preventDefault();
      event.stopPropagation();
      return true;
    },
    move(event: PointerEvent) {
      winW = Math.max(320, resizeStartW + (event.clientX - resizeStartMX));
      winH = Math.max(200, resizeStartH + (event.clientY - resizeStartMY));
    },
    end() {
      resizingWin = false;
    },
  });

  let pendingBytes = $state<Uint8Array | null>(null);
  let pendingJumpLine = $state<number | null>(null);
  let loading = $state(true);
  /** Non-null while a large file (> 256 KiB) is streaming chunks in the
   *  background after the first screen has already rendered. */
  let streamState = $state<{ loaded: number; total: number } | null>(null);
  let streamChunks: Uint8Array[] = [];
  let streamBytes = 0;
  let streamLineCount = 1;
  let streamDecode: ((chunk: Uint8Array, done: boolean) => string) | null =
    null;

  /** Files larger than 512 KiB start directly in light mode on chunk 0 so we
   *  never build a full-mode view only to tear it down mid-stream. */
  const STREAM_LIGHT_BYTES = 512 * 1024;

  /** Fast newline counter without allocating a `split("\n")` array. */
  function countNewlinesUpTo(text: string, stopAt: number): number {
    let count = 0;
    let idx = -1;
    while ((idx = text.indexOf("\n", idx + 1)) !== -1) {
      if (++count >= stopAt) return count;
    }
    return count;
  }

  function exceedsLineLimit(text: string, limit: number): boolean {
    return countNewlinesUpTo(text, limit) >= limit;
  }

  // ---- Unsaved-draft persistence (survives a browser refresh) -----------
  // The table itself lives in this component's **module script** (shared by
  // every editor, parsed once, written back on a coalescing timer).
  /** Composite draft key: `sid:path` — the same path on different servers is
   *  a different file, so drafts must not collide across servers. */
  function draftKey(): string {
    return editorKey(shellId ?? -1, filePath);
  }
  function saveDraft() {
    // Only persist genuinely edited, already-loaded buffers: unedited remote
    // files (e.g. `.env`, keys, configs) must never be dumped to sessionStorage
    // on pagehide/beforeunload, nor may an unloaded buffer save `""`.
    if (!edited || pendingBytes === null) return;
    const text = editor?.getDoc() ?? "";
    if (text.length > EDITOR_DRAFT_MAX_BYTES) return; // skip huge files
    const drafts = { ...readDrafts() };
    drafts[draftKey()] = { text, encoding, savedAt: Date.now() };
    writeDrafts(drafts);
  }
  function clearDraft() {
    if (draftTimer) {
      clearTimeout(draftTimer);
      draftTimer = null;
    }
    const drafts = readDrafts();
    if (drafts[draftKey()]) {
      const next = { ...drafts };
      delete next[draftKey()];
      // No forced flush: the pending coalesced write serializes `draftCache`,
      // which no longer holds this draft, so waiting for the timer cannot
      // resurrect it (and a discard is not worth a multi-megabyte write).
      writeDrafts(next);
    }
  }
  let draftTimer: ReturnType<typeof setTimeout> | null = null;
  /** True while `loadContent` runs: loading disk content (via `setDoc`)
   *  reports `dirty=false` through the CodeMirror listener, which must NOT
   *  clear the unsaved draft — the draft is overlaid right after by
   *  `restoreDraft`. Only a real user undo-to-clean clears the draft. */
  let suppressingClear = false;

  // Flush the pending debounce **and** the coalesced storage write on
  // refresh/unload so the latest keystroke survives. `pagehide` is the reliable
  // one (it also fires for bfcache/mobile navigations); `beforeunload` stays for
  // browsers that skip it. Both run synchronously, which is why `flushDrafts`
  // writes directly instead of waiting for its timer.
  onMount(() => {
    const flush = () => {
      saveDraft();
      flushDrafts();
    };
    window.addEventListener("beforeunload", flush);
    window.addEventListener("pagehide", flush);
    return () => {
      window.removeEventListener("beforeunload", flush);
      window.removeEventListener("pagehide", flush);
    };
  });
  onDestroy(() => {
    // The debounce belongs to this instance: dropping it is all the cleanup the
    // component needs (`closeEditor` already called `markClosed` → `clearDraft`
    // before unmounting). The shared table is deliberately left alone — other
    // editors may have pending drafts in the same cache.
    if (draftTimer) {
      clearTimeout(draftTimer);
      draftTimer = null;
    }
  });

  // ---- Load content ------------------------------------------------------
  function loadContent(data: Uint8Array) {
    loading = false;
    streamState = null;
    streamChunks = [];
    streamBytes = 0;
    streamDecode = null;
    pendingBytes = data;
    const text = decodeBytes(data, encoding);
    // Decide the editor mode **before** handing the text over: passing
    // `lightMode` into `setDoc` ensures `CodeEditor` never dispatches a big
    // file into a full-mode view right before rebuilding in light mode.
    lightMode = exceedsLineLimit(text, LIGHT_MODE_LINE_LIMIT);
    suppressingClear = true;
    setEdited(false);
    editor?.setDoc(text, lightMode);
    restoreDraft();
    suppressingClear = false;
    if (pendingJumpLine !== null) {
      const target = pendingJumpLine;
      pendingJumpLine = null;
      requestAnimationFrame(() => editor?.jumpToLine(target));
    }
  }

  /** Progressive chunk handler for files > 256 KiB (`sftpDataChunk`):
   *  renders the first chunk immediately and appends remaining chunks in the
   *  background, unlocking save once the final chunk arrives. */
  function loadChunk(
    offset: number,
    total: number,
    chunk: Uint8Array,
    done: boolean,
  ) {
    if (offset === 0) {
      loading = false;
      pendingBytes = null;
      streamChunks = [chunk];
      streamBytes = chunk.length;
      streamDecode = createStreamDecoder(encoding);
      const firstText = streamDecode(chunk, done);
      streamLineCount = 1 + countNewlinesUpTo(firstText, LIGHT_MODE_LINE_LIMIT);
      lightMode =
        total > STREAM_LIGHT_BYTES || streamLineCount > LIGHT_MODE_LINE_LIMIT;
      suppressingClear = true;
      setEdited(false);
      editor?.beginStream(firstText, lightMode);
      if (done) {
        finalizeStream();
      } else {
        streamState = { loaded: chunk.length, total };
      }
      return;
    }

    if (!streamDecode) return;
    streamChunks.push(chunk);
    streamBytes += chunk.length;
    const chunkText = streamDecode(chunk, done);
    if (!lightMode) {
      streamLineCount += countNewlinesUpTo(
        chunkText,
        LIGHT_MODE_LINE_LIMIT + 1 - streamLineCount,
      );
      if (streamLineCount > LIGHT_MODE_LINE_LIMIT) lightMode = true;
    }
    editor?.appendStream(chunkText);
    if (done) {
      finalizeStream();
      if (pendingJumpLine !== null) {
        const target = pendingJumpLine;
        pendingJumpLine = null;
        requestAnimationFrame(() => editor?.jumpToLine(target));
      }
    } else {
      streamState = {
        loaded: streamBytes,
        total: Math.max(total, streamBytes),
      };
    }
  }

  function finalizeStream() {
    const merged = new Uint8Array(streamBytes);
    let pos = 0;
    for (const part of streamChunks) {
      merged.set(part, pos);
      pos += part.length;
    }
    pendingBytes = merged;
    streamChunks = [];
    streamBytes = 0;
    streamDecode = null;
    streamState = null;
    editor?.finishStream();
    restoreDraft();
    suppressingClear = false;
  }

  /** Overlay an unsaved draft (if any) on freshly-loaded disk content. */
  function restoreDraft() {
    const drafts = readDrafts();
    let draft = drafts[draftKey()];
    if (!draft && drafts[filePath]) {
      // Legacy table entry keyed by plain path: migrate it to `sid:path` once.
      draft = drafts[filePath];
      const next = { ...drafts };
      delete next[filePath];
      next[draftKey()] = draft;
      writeDrafts(next);
    }
    if (!draft) return;
    if (draft.encoding !== encoding) encoding = draft.encoding;
    editor?.replaceDoc(draft.text);
    setEdited(true);
  }

  function handleEditedChange(dirty: boolean) {
    setEdited(dirty);
    if (dirty) {
      if (draftTimer) clearTimeout(draftTimer);
      draftTimer = setTimeout(saveDraft, 400);
    } else if (!suppressingClear) {
      clearDraft();
    }
  }

  function setEdited(value: boolean) {
    if (edited !== value) {
      edited = value;
      onEditedChange(value);
    }
  }

  // ---- Save / revert / close --------------------------------------------
  let confirmOpen = $state(false);
  let confirmTitle = $state("");
  let confirmMessage = $state("");
  let confirmDanger = $state(false);
  let confirmAction: "revert" | "close" | "encoding" | null = null;
  let pendingEncoding: Encoding = "utf-8";

  function askConfirm(
    title: string,
    message: string,
    action: "revert" | "close" | "encoding",
    danger = false,
    enc?: Encoding,
  ) {
    confirmTitle = title;
    confirmMessage = message;
    confirmAction = action;
    confirmDanger = danger;
    if (enc) pendingEncoding = enc;
    confirmOpen = true;
  }

  function onConfirmResult() {
    switch (confirmAction) {
      case "revert":
        doRevert();
        break;
      case "close":
        onClose();
        break;
      case "encoding":
        doChangeEncoding(pendingEncoding);
        break;
    }
    confirmAction = null;
    confirmOpen = false;
  }

  function save() {
    if (!srocket || shellId === null) return;
    if (!edited) return;
    const text = editor?.getDoc() ?? "";
    const bytes = encodeText(text, encoding);
    savePending = true;
    saveText = text;
    srocket.send({ sftpWrite: [shellId, filePath, bytes] });
  }

  function revert() {
    if (edited) {
      askConfirm(
        t($lang, "editor.revertTitle"),
        t($lang, "editor.revertMessage"),
        "revert",
      );
    } else {
      doRevert();
    }
  }

  /** Discard unsaved edits and re-read the file from disk. */
  function doRevert() {
    clearDraft();
    savePending = false;
    saveText = "";
    loading = true;
    streamState = null;
    streamChunks = [];
    streamBytes = 0;
    streamDecode = null;
    setEdited(false);
    onReload();
    makeToast({ kind: "info", message: t($lang, "editor.reloaded") });
  }

  function close() {
    if (edited) {
      askConfirm(
        t($lang, "editor.closeDirtyTitle"),
        t($lang, "editor.closeDirtyMessage"),
        "close",
        true,
      );
    } else {
      onClose();
    }
  }

  /** Called when this editor's tab is closed: discard any unsaved draft. */
  export function markClosed() {
    clearDraft();
  }

  /** Jump cursor & viewport to 1-based `line` (deferred if still loading/streaming). */
  export function jumpToLine(line: number) {
    if (line < 1) return;
    if (loading || streamState !== null) {
      pendingJumpLine = line;
      return;
    }
    requestAnimationFrame(() => editor?.jumpToLine(line));
  }

  // ---- Undo / redo ------------------------------------------------------
  function undo() {
    editor?.undo();
  }

  function redo() {
    editor?.redo();
  }

  // ---- Encoding change ---------------------------------------------------
  function changeEncoding(enc: Encoding) {
    encodingMenu = false;
    if (enc === encoding) return;
    if (edited) {
      askConfirm(
        t($lang, "editor.encodingTitle"),
        t($lang, "editor.encodingMessage"),
        "encoding",
        false,
        enc,
      );
      return;
    }
    doChangeEncoding(enc);
  }

  function doChangeEncoding(enc: Encoding) {
    encoding = enc;
    if (pendingBytes) loadContent(pendingBytes);
  }

  // ---- Public API --------------------------------------------------------
  export function loadFile(data: Uint8Array) {
    loadContent(data);
  }

  export function loadFileChunk(
    offset: number,
    total: number,
    chunk: Uint8Array,
    done: boolean,
  ) {
    loadChunk(offset, total, chunk, done);
  }

  /** Reset the diff baseline and clear the "modified" indicator when the
   *  server acknowledges a save (`sftpOk`). */
  let savePending = false;
  let saveText = "";
  export function markSaved() {
    if (!savePending) return;
    savePending = false;
    const saved = saveText;
    saveText = "";
    const text = editor?.getDoc() ?? "";
    editor?.setBaseline(saved);
    setEdited(text !== saved);
    if (text === saved) clearDraft();
    makeToast({ kind: "success", message: t($lang, "editor.saved") });
  }

  function fileName(): string {
    return basename(filePath);
  }

  /** File size in human form; `-` until the content bytes have arrived. */
  let fileSizeText = $derived(
    pendingBytes
      ? formatSize(pendingBytes.length)
      : streamState
        ? formatSize(streamState.total)
        : "-",
  );
</script>

<div
  class="pointer-events-none fixed left-0 right-0 flex items-center justify-center"
  style:top="42px"
  style:bottom="32px"
  style:z-index={zIndex}
  style:display={active ? undefined : "none"}
>
  <div
    class="pointer-events-auto relative flex flex-col overflow-hidden rounded-lg border bg-[#111] text-zinc-200 transition-[box-shadow,border-color] duration-150 {draggingWin ||
    resizingWin
      ? 'border-indigo-500/70 shadow-[0_24px_60px_rgba(0,0,0,0.75)] select-none'
      : 'border-zinc-700 shadow-2xl'}"
    style:width={`${winW}px`}
    style:height={`${winH}px`}
    style:transform={`translate(${posX}px, ${posY}px)`}
  >
    <!-- Title bar (drag handle) -->
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div
      class="flex items-center gap-1.5 border-b border-zinc-800 bg-zinc-900 px-3 py-1.5 {draggingWin
        ? 'cursor-grabbing'
        : 'cursor-grab'}"
      onpointerdown={winDrag.onStart}
      onpointermove={winDrag.onMove}
      onpointerup={winDrag.onEnd}
      onpointercancel={winDrag.onEnd}
    >
      <button
        class="icon-btn"
        onclick={close}
        onpointerdown={(e) => e.stopPropagation()}
        title={t($lang, "editor.close")}
      >
        <XIcon size="16" />
      </button>
      <button
        class="icon-btn"
        onclick={onMinimize}
        onpointerdown={(e) => e.stopPropagation()}
        title={t($lang, "editor.minimize")}
      >
        <MinusIcon size="16" />
      </button>
      <span class="max-w-[240px] truncate font-medium">{fileName()}</span>

      {#if edited}
        <span class="flex items-center gap-1 text-xs text-amber-400">
          <span class="h-1.5 w-1.5 rounded-full bg-amber-400"></span>{t(
            $lang,
            "editor.modified",
          )}
        </span>
      {/if}

      {#if lightMode}
        <span
          class="rounded bg-amber-900/40 px-1.5 py-0.5 text-[10px] text-amber-300"
          title={t($lang, "editor.lightTitle")}>{t($lang, "editor.light")}</span
        >
      {/if}

      <div class="flex-1"></div>

      <!-- Encoding selector -->
      <div class="relative">
        <button
          class="icon-btn flex items-center gap-1"
          onclick={() => (encodingMenu = !encodingMenu)}
          onpointerdown={(e) => e.stopPropagation()}
          disabled={streamState !== null}
          title={t($lang, "editor.encoding")}
        >
          <span class="text-xs uppercase">{encoding}</span>
          <ChevronDownIcon size="12" />
        </button>
        {#if encodingMenu}
          <div
            class="absolute right-0 top-full z-10 mt-1 w-36 rounded-md border border-zinc-700 bg-zinc-900 py-1 shadow-lg"
          >
            {#each ENCODINGS as enc}
              <button
                class="flex w-full items-center justify-between px-3 py-1 text-left text-xs hover:bg-zinc-800"
                onclick={() => changeEncoding(enc)}
              >
                <span class="uppercase">{enc}</span>
                {#if encoding === enc}
                  <CheckIcon size="12" class="text-indigo-400" />
                {/if}
              </button>
            {/each}
          </div>
        {/if}
      </div>

      <button
        class="icon-btn"
        onclick={undo}
        onpointerdown={(e) => e.stopPropagation()}
        title={t($lang, "editor.undo")}
      >
        <CornerUpLeftIcon size="16" />
      </button>
      <button
        class="icon-btn"
        onclick={redo}
        onpointerdown={(e) => e.stopPropagation()}
        title={t($lang, "editor.redo")}
      >
        <CornerUpRightIcon size="16" />
      </button>
      <button
        class="icon-btn"
        onclick={revert}
        onpointerdown={(e) => e.stopPropagation()}
        disabled={streamState !== null}
        title={t($lang, "editor.revert")}
      >
        <RotateCcwIcon size="16" />
      </button>
      <button
        class="icon-btn"
        class:bg-zinc-700={searchOpen}
        class:text-zinc-100={searchOpen}
        onclick={() => editor?.toggleSearch()}
        onpointerdown={(e) => e.stopPropagation()}
        title={t($lang, "editor.search")}
      >
        <SearchIcon size="16" />
      </button>
      <button
        class="icon-btn flex items-center gap-1 text-emerald-400 hover:bg-emerald-900/40 disabled:opacity-40"
        onclick={save}
        onpointerdown={(e) => e.stopPropagation()}
        disabled={!edited || streamState !== null}
        title={t($lang, "editor.save")}
      >
        <SaveIcon size="16" />
        <span class="text-xs">{t($lang, "editor.save")}</span>
      </button>
    </div>

    <!-- Editor -->
    <div class="min-h-0 flex-1 overflow-hidden">
      <CodeEditor
        bind:this={editor}
        {filePath}
        light={lightMode ?? false}
        onEditedChange={handleEditedChange}
        onCursorChange={(line, col) => {
          cursorLine = line;
          cursorCol = col;
        }}
        onSearchOpenChange={(open) => (searchOpen = open)}
      />
    </div>

    <!-- Status bar -->
    <div
      class="flex items-center gap-4 border-t border-zinc-800 bg-zinc-900 px-3 py-1 text-xs text-zinc-400"
    >
      <span class="max-w-[520px] truncate">{filePath}</span>
      {#if streamState}
        <span class="inline-flex items-center gap-1 text-indigo-300">
          <RefreshCwIcon size="11" class="animate-spin" />
          {t($lang, "editor.loadingProgress", {
            loaded: formatSize(streamState.loaded),
            total: formatSize(streamState.total),
          })}
        </span>
      {:else if loading && pendingBytes === null}
        <span class="inline-flex items-center gap-1 text-zinc-400">
          <RefreshCwIcon size="11" class="animate-spin" />
          {t($lang, "editor.loading")}
        </span>
      {:else if lightMode}
        <span class="text-amber-400">{t($lang, "editor.lightStatus")}</span>
      {/if}
      <div class="flex-1"></div>
      <span
        >{t($lang, "editor.lineCol", {
          line: cursorLine,
          col: cursorCol,
        })}</span
      >
      <span class="uppercase">{encoding}</span>
      <span>{fileSizeText}</span>
    </div>

    <!-- Resize handle -->
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div
      class="absolute bottom-0 right-0 h-5 w-5 cursor-nwse-resize"
      onpointerdown={resizeDrag.onStart}
      onpointermove={resizeDrag.onMove}
      onpointerup={resizeDrag.onEnd}
      onpointercancel={resizeDrag.onEnd}
    ></div>
  </div>
</div>

<ConfirmDialog
  open={confirmOpen}
  title={confirmTitle}
  message={confirmMessage}
  danger={confirmDanger}
  on:confirm={onConfirmResult}
  on:cancel={() => {
    confirmAction = null;
    confirmOpen = false;
  }}
/>
