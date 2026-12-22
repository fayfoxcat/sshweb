<!-- @component Pure CodeMirror 6 wrapper.
  Owns editor lifecycle, language selection, line diff decorations, cursor
  tracking, and search/undo/redo. The surrounding EditorWindow handles the
  chrome (title bar, encoding, save, window drag/resize).
-->
<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { browser } from "$app/environment";

  import { tr } from "$lib/i18n";
  import { applyDocChanges, type DiffStatus } from "$lib/editor/diff";

  interface Props {
    filePath?: string;
    /** Light mode (big file): no language grammar, no highlighting and no line
     *  diff (search/replace stays available). Decided by the **parent** from
     *  the decoded text before the content is handed over, because a big file's
     *  content arrives after this component mounts — see
     *  `Editor.svelte::loadContent`. */
    light?: boolean;
    /** External read-only lock (used by Tail preview mode so a partial slice
     *  can never be edited or saved back over a full file). */
    readOnly?: boolean;
    /** Called on doc change with the current edited/dirty state. */
    onEditedChange?: (dirty: boolean) => void;
    /** Called when the cursor moves. */
    onCursorChange?: (line: number, col: number) => void;
    /** Called when the search/replace panel opens or closes (drives the
     *  toolbar search button's active state). */
    onSearchOpenChange?: (open: boolean) => void;
  }

  let {
    filePath = "",
    light = false,
    readOnly = false,
    onEditedChange = () => {},
    onCursorChange = () => {},
    onSearchOpenChange = () => {},
  }: Props = $props();

  // CodeMirror internals.
  let view: any = null;
  let containerEl = $state<HTMLDivElement>();

  /** Document text (also the pending doc until the view is created). */
  let docText = "";
  /** Snapshot of the original document for diffing. */
  let originalText = docText;
  /** Length of `originalText`: lets the dirty check answer "clean" from the
   *  doc length alone instead of stringifying the whole document per keystroke. */
  let originalLength = 0;
  /** Per-line diff flags keyed by current-doc line numbers (incremental). */
  let lineFlags: Map<number, DiffStatus> = new Map();

  /** The mode the current view was built with (`light` is a prop and may flip
   *  while the component is mounted; see the rebuild effect below). */
  let lightMode = $state(false);
  /** Bumped on every (re)build so an older, slower build can bail out. */
  let buildSeq = 0;
  /** True while `build()` is awaiting async imports so `appendStream` buffers
   *  into `docText` instead of dispatching to the soon-to-be-replaced view. */
  let rebuilding = false;
  /** True while progressive file chunks are still arriving (editor is
   *  read-only so the user can browse/search the first screen without editing
   *  a half-loaded buffer). */
  let streaming = false;
  /** Tracks a trailing `\r` across chunk boundaries so split `\r\n` never
   *  turns into `\n\n`. */
  let streamEndedWithCR = false;
  /** Suppresses `applyDocChanges` during programmatic `setDoc`/stream appends. */
  let suppressingDiff = false;

  // Diff decoration state (module refs set during setup).
  let Decoration: any;
  let RangeSet: any;
  let updateDecorations: any;
  let RangeSetBuilder: any;
  let readOnlyComp: any = null;
  let undoCmd: any;
  let redoCmd: any;
  let openSearchPanelCmd: any;
  /** The `@codemirror/search` module (set during setup; used by toggle). */
  let searchMod: any = null;
  /** Whether the search/replace panel is currently open. */
  let searchOpen = false;
  /** Modules loaded once; a light-mode rebuild reuses them. */
  let loaded: any = null;

  // ---- Public API --------------------------------------------------------
  /** Normalize line endings to `\n`. CodeMirror 6 normalizes CRLF/CR to LF
   *  internally (DefaultSplit), so the diff baseline must match, otherwise
   *  the unedited file would be treated as fully changed. */
  function normalizeText(text: string): string {
    return text.replace(/\r\n?/g, "\n");
  }

  export function getDoc(): string {
    return view ? view.state.doc.toString() : docText;
  }

  /** Replace the document content, resetting the diff baseline to the new
   *  text (a fresh load from disk). Passing `targetLight` avoids dispatching a
   *  large file into a full-mode view right before the light-mode rebuild. */
  export function setDoc(text: string, targetLight?: boolean) {
    streaming = false;
    streamEndedWithCR = false;
    applyText(text, true, targetLight);
  }

  /** Replace the document content, keeping the diff baseline intact. Used to
   *  restore an unsaved draft over freshly-loaded disk content, so the diff
   *  still shows the draft against the on-disk version. */
  export function replaceDoc(text: string) {
    applyText(text, false);
  }

  /** Start a progressive stream with the first decoded chunk: renders the first
   *  screen immediately in read-only mode while remaining chunks arrive. */
  export function beginStream(firstText: string, targetLight: boolean) {
    streaming = true;
    streamEndedWithCR = firstText.endsWith("\r");
    const normalized = normalizeText(firstText);
    docText = normalized;
    setBaselineText(normalized);
    if (view && !rebuilding && lightMode === targetLight) {
      suppressingDiff = true;
      view.dispatch({
        changes: { from: 0, to: view.state.doc.length, insert: normalized },
        effects:
          readOnlyComp && loaded
            ? readOnlyComp.reconfigure(loaded.EditorState.readOnly.of(true))
            : undefined,
      });
      suppressingDiff = false;
      if (!lightMode) refreshDecorations();
    }
  }

  /** Append a subsequent decoded chunk to the end of the streaming document
   *  (O(log N) rope insert; keeps scroll position and cursor intact). */
  export function appendStream(chunkText: string) {
    let raw = chunkText;
    if (streamEndedWithCR && raw.startsWith("\n")) {
      raw = raw.slice(1);
    }
    streamEndedWithCR = raw.endsWith("\r");
    const normalized = normalizeText(raw);
    if (!normalized) return;
    docText += normalized;
    originalText = docText;
    originalLength = docText.length;
    if (view && !rebuilding) {
      suppressingDiff = true;
      view.dispatch({
        changes: { from: view.state.doc.length, insert: normalized },
      });
      suppressingDiff = false;
    }
  }

  /** Effective read-only state: either progressive streaming or external lock. */
  function effectiveReadOnly(): boolean {
    return streaming || readOnly;
  }

  /** True when the viewport is already scrolled near the bottom (used by Tail
   *  auto-refresh to avoid yanking the user away while reading older lines). */
  export function isNearBottom(threshold = 48): boolean {
    const el = view?.scrollDOM as HTMLElement | undefined;
    if (!el) return true;
    return el.scrollHeight - el.scrollTop - el.clientHeight <= threshold;
  }

  /** Scroll the editor viewport to the very bottom. */
  export function scrollToBottom() {
    if (!view) return;
    requestAnimationFrame(() => {
      const el = view?.scrollDOM as HTMLElement | undefined;
      if (el) el.scrollTop = el.scrollHeight;
    });
  }

  /** Update the document in Tail mode without resetting user scroll unless
   *  `stickToBottom` is requested. */
  export function setTailDoc(
    text: string,
    targetLight: boolean,
    stickToBottom: boolean,
  ) {
    streaming = false;
    streamEndedWithCR = false;
    const normalized = normalizeText(text);
    docText = normalized;
    setBaselineText(normalized);
    if (targetLight !== lightMode) {
      if (stickToBottom) pendingScrollBottom = true;
      return;
    }
    if (view && !rebuilding) {
      const scrollEl = view.scrollDOM as HTMLElement;
      const prevTop = scrollEl.scrollTop;
      suppressingDiff = true;
      view.dispatch({
        changes: { from: 0, to: view.state.doc.length, insert: normalized },
        effects:
          readOnlyComp && loaded
            ? readOnlyComp.reconfigure(
                loaded.EditorState.readOnly.of(effectiveReadOnly()),
              )
            : undefined,
      });
      suppressingDiff = false;
      if (stickToBottom) {
        scrollToBottom();
      } else {
        requestAnimationFrame(() => {
          if (view?.scrollDOM) view.scrollDOM.scrollTop = prevTop;
        });
      }
    }
  }

  let pendingScrollBottom = false;

  /** Finalize the progressive stream and unlock editing without rebuilding the
   *  view. */
  export function finishStream() {
    streaming = false;
    streamEndedWithCR = false;
    originalText = docText;
    originalLength = docText.length;
    lineFlags = new Map();
    if (view && !rebuilding && readOnlyComp && loaded) {
      view.dispatch({
        effects: readOnlyComp.reconfigure(
          loaded.EditorState.readOnly.of(effectiveReadOnly()),
        ),
      });
    }
  }

  /** Apply `text` to the document. `resetBaseline` also resets the diff
   *  baseline; see [`Self::setDoc`] / [`Self::replaceDoc`]. */
  function applyText(
    text: string,
    resetBaseline: boolean,
    targetLight?: boolean,
  ) {
    text = normalizeText(text);
    docText = text;
    if (resetBaseline) {
      setBaselineText(text);
    }
    // Mode is about to flip: skip dispatching into the old view (which would
    // parse the grammar and compute diffs on a big file only to destroy it).
    if (targetLight !== undefined && targetLight !== lightMode) return;
    if (view && !rebuilding) {
      suppressingDiff = resetBaseline;
      view.dispatch({
        changes: { from: 0, to: view.state.doc.length, insert: text },
        effects:
          readOnlyComp && loaded
            ? readOnlyComp.reconfigure(
                loaded.EditorState.readOnly.of(effectiveReadOnly()),
              )
            : undefined,
      });
      suppressingDiff = false;
      if (!lightMode) refreshDecorations();
    }
  }

  /** Update the diff baseline (on-disk content) without touching the doc. */
  export function setBaseline(text: string) {
    setBaselineText(normalizeText(text));
    if (!lightMode) refreshDecorations();
  }

  function setBaselineText(text: string) {
    originalText = text;
    originalLength = text.length;
    lineFlags = new Map();
  }

  export function undo() {
    view?.focus();
    undoCmd?.(view);
  }

  export function redo() {
    view?.focus();
    redoCmd?.(view);
  }

  /** Toggle the search/replace panel on and off (available in both normal and
   *  light mode). */
  export function toggleSearch() {
    view?.focus();
    if (view && searchMod) {
      if (searchMod.searchPanelOpen(view.state))
        searchMod.closeSearchPanel(view);
      else openSearchPanelCmd?.(view);
    }
  }

  /** Scroll and place the cursor at 1-based `lineNumber`. */
  export function jumpToLine(lineNumber: number) {
    if (!view || lineNumber < 1) return;
    const total = view.state.doc.lines;
    const clamped = Math.min(Math.max(1, Math.floor(lineNumber)), total);
    const info = view.state.doc.line(clamped);
    view.dispatch({
      selection: { anchor: info.from, head: info.to },
      scrollIntoView: true,
    });
    view.focus();
  }

  // ---- Diff decorations --------------------------------------------------
  function refreshDecorations() {
    if (!view || !Decoration || lightMode) return;
    const builder = new RangeSetBuilder();
    const total = view.state.doc.lines;
    // Only the flagged lines need a decoration; iterating every line of a
    // large document on each keystroke was pure overhead. The builder
    // requires positions in ascending order, hence the sort of the keys.
    const lines = [...lineFlags.keys()].sort((a, b) => a - b);
    for (const line of lines) {
      const status = lineFlags.get(line);
      if (!status || line < 1 || line > total) continue;
      const from = view.state.doc.line(line).from;
      builder.add(from, from, Decoration.line({ class: `cm-diff-${status}` }));
    }
    view.dispatch({ effects: updateDecorations.of(builder.finish()) });
  }

  // ---- Setup -------------------------------------------------------------
  /** Load the CodeMirror modules once (a rebuild reuses them). */
  async function loadModules() {
    if (loaded) return loaded;
    const viewMod = await import("@codemirror/view");
    const {
      EditorView,
      lineNumbers,
      highlightActiveLine,
      keymap,
      drawSelection,
    } = viewMod;
    Decoration = viewMod.Decoration;
    const stateMod = await import("@codemirror/state");
    const { Compartment, EditorState, StateEffect, StateField } = stateMod;
    RangeSet = stateMod.RangeSet;
    RangeSetBuilder = stateMod.RangeSetBuilder;
    readOnlyComp = new Compartment();
    const commandsMod = await import("@codemirror/commands");
    const { history, defaultKeymap, historyKeymap, undo, redo } = commandsMod;
    const searchMod_ = await import("@codemirror/search");
    searchMod = searchMod_;
    const languageMod = await import("@codemirror/language");
    undoCmd = undo;
    redoCmd = redo;
    openSearchPanelCmd = searchMod_.openSearchPanel;
    updateDecorations = StateEffect.define();
    loaded = {
      EditorView,
      EditorState,
      StateField,
      lineNumbers,
      highlightActiveLine,
      keymap,
      drawSelection,
      history,
      defaultKeymap,
      historyKeymap,
      searchMod_,
      languageMod,
    };
    return loaded;
  }

  /** Dark, on-theme search/replace panel (the default CodeMirror panel uses
   *  light input styling that clashes with the rest of the app). */
  function createSearchPanel(view: any) {
    const {
      setSearchQuery,
      getSearchQuery,
      closeSearchPanel,
      findNext,
      findPrevious,
      replaceNext,
      replaceAll,
      SearchQuery,
    } = searchMod;
    const dom = document.createElement("div");
    dom.className = "sshweb-search-panel";

    const SEARCH_DEBOUNCE_MS = 150;
    let commitTimer: ReturnType<typeof setTimeout> | null = null;

    const searchInput = document.createElement("input");
    searchInput.setAttribute("main-field", "true");
    searchInput.type = "text";
    searchInput.placeholder = tr("editor.findPlaceholder");
    searchInput.value = getSearchQuery(view.state).search;

    const caseBtn = makeToggleBtn(tr("editor.caseSensitive"), "Aa");
    const regexBtn = makeToggleBtn(tr("editor.regexp"), ".*");

    const replaceRow = document.createElement("div");
    replaceRow.className = "sshweb-search-row";
    const replaceInput = document.createElement("input");
    replaceInput.type = "text";
    replaceInput.placeholder = tr("editor.replacePlaceholder");
    replaceInput.value = getSearchQuery(view.state).replace;

    function clearCommitTimer() {
      if (commitTimer !== null) {
        clearTimeout(commitTimer);
        commitTimer = null;
      }
    }

    function commitQuery() {
      clearCommitTimer();
      view.dispatch({
        effects: setSearchQuery.of(
          new SearchQuery({
            search: searchInput.value,
            replace: replaceInput.value,
            caseSensitive: caseBtn.classList.contains("active"),
            regexp: regexBtn.classList.contains("active"),
          }),
        ),
      });
    }

    function scheduleQuery() {
      clearCommitTimer();
      commitTimer = setTimeout(commitQuery, SEARCH_DEBOUNCE_MS);
    }

    searchInput.addEventListener("input", scheduleQuery);
    searchInput.addEventListener("keydown", (e: KeyboardEvent) => {
      if (e.key === "Enter") {
        e.preventDefault();
        commitQuery();
        findNext(view);
      } else if (e.key === "Escape") {
        e.preventDefault();
        clearCommitTimer();
        closeSearchPanel(view);
      }
    });

    caseBtn.addEventListener("click", () => {
      caseBtn.classList.toggle("active");
      commitQuery();
    });
    regexBtn.addEventListener("click", () => {
      regexBtn.classList.toggle("active");
      commitQuery();
    });

    replaceInput.addEventListener("input", scheduleQuery);
    const replaceOne = makeActionBtn(tr("editor.replaceOne"), () => {
      commitQuery();
      replaceNext(view);
    });
    const replaceAllBtn = makeActionBtn(tr("editor.replaceAll"), () => {
      commitQuery();
      replaceAll(view);
    });

    // Prev/Next buttons.
    const prevBtn = makeActionBtn("↑", () => {
      commitQuery();
      findPrevious(view);
    });
    const nextBtn = makeActionBtn("↓", () => {
      commitQuery();
      findNext(view);
    });

    const searchActions = document.createElement("div");
    searchActions.className =
      "sshweb-search-actions sshweb-search-actions--find";
    searchActions.append(caseBtn, regexBtn, prevBtn, nextBtn);

    const replaceActions = document.createElement("div");
    replaceActions.className =
      "sshweb-search-actions sshweb-search-actions--replace";
    replaceActions.append(replaceOne, replaceAllBtn);

    const searchRow = document.createElement("div");
    searchRow.className = "sshweb-search-row";
    searchRow.append(searchInput, searchActions);
    replaceRow.append(replaceInput, replaceActions);
    dom.append(searchRow, replaceRow);

    return {
      dom,
      mount() {
        // CodeMirror calls this once the panel is attached to the editor:
        // focus (and select) the search field so typing goes straight into
        // the query instead of staying in the editor. The default panel does
        // the same via its own `mount`.
        searchInput.focus();
        searchInput.select();
      },
      update(update: any) {
        if (
          (!update.docChanged && !update.selectionSet) ||
          commitTimer !== null
        )
          return;
        const q = getSearchQuery(view.state);
        searchInput.value = q.search;
        replaceInput.value = q.replace;
      },
      destroy() {
        clearCommitTimer();
      },
    } as unknown as any;

    function makeToggleBtn(title: string, label: string) {
      const b = document.createElement("button");
      b.className = "sshweb-search-toggle";
      b.textContent = label;
      b.title = title;
      return b;
    }

    function makeActionBtn(title: string, onClick: () => void) {
      const b = document.createElement("button");
      b.className = "sshweb-search-action";
      b.textContent = title;
      b.title = title;
      b.addEventListener("click", (e: MouseEvent) => {
        e.preventDefault();
        onClick();
      });
      return b;
    }
  }

  /** Create the CodeMirror view for `isLight`, replacing any existing one.
   *
   *  Used for the initial setup and for the (rare) `light` flip: a big file's
   *  bytes arrive *after* mount, so the mode is not known when the view is
   *  first created. Rebuilding keeps the text/baseline (both are owned here,
   *  not by the view), so no re-read from the server and no content loss. */
  async function build(isLight: boolean, selectionHead = 0) {
    const seq = ++buildSeq;
    rebuilding = true;
    const mods = await loadModules();
    // Language support is skipped in light mode (`坑 5`: big files stay
    // unhighlighted) — and requested before the state exists, so a slow
    // grammar import cannot paint a half-built editor.
    let langExt: any = [];
    if (!isLight) {
      const { languageForPath } = await import("$lib/editor/languages");
      const lang = await languageForPath(filePath);
      if (lang) langExt = [lang];
    }
    if (seq !== buildSeq) return; // superseded by a newer build
    // The prop may have flipped while the modules were loading; restart with
    // the value that is current now rather than building a stale mode.
    if (light !== isLight) {
      void build(light, selectionHead);
      return;
    }

    // While streaming, `docText` is authoritative (chunks may have arrived
    // while `build` awaited dynamic imports); otherwise take the live view.
    const text = streaming || !view ? docText : view.state.doc.toString();
    docText = text;
    const hadFocus = Boolean(view?.hasFocus);

    const {
      EditorView,
      EditorState,
      StateField,
      lineNumbers,
      highlightActiveLine,
      keymap,
      drawSelection,
      history,
      defaultKeymap,
      historyKeymap,
      searchMod_,
      languageMod,
    } = mods;

    // Line diff decorations via a state field.
    const diffField = StateField.define({
      create: () => RangeSet.empty,
      update(value: any, tr: any) {
        value = value.map(tr.changes);
        for (const e of tr.effects) {
          if (e.is(updateDecorations)) value = e.value;
        }
        return value;
      },
      provide: (f: any) => EditorView.decorations.from(f),
    });

    // Track cursor + dirty state (and the search panel open/close state).
    const updateListener = EditorView.updateListener.of((update: any) => {
      const open = searchMod_.searchPanelOpen(update.state);
      if (open !== searchOpen) {
        searchOpen = open;
        onSearchOpenChange(open);
      }
      if (update.selectionSet || update.docChanged) {
        if (update.docChanged) {
          if (!lightMode && !suppressingDiff) {
            // Incrementally update per-line diff flags from this exact change.
            lineFlags = applyDocChanges(
              update.startState.doc,
              update.state.doc,
              update.changes,
              lineFlags,
            );
          }
          if (!streaming && !readOnly && !suppressingDiff) {
            const dirty = isDocDirty(update.state.doc);
            // Back to the on-disk content (e.g. undo) -> nothing is modified.
            if (!dirty) lineFlags = new Map();
            onEditedChange(dirty);
            if (!lightMode && !suppressingDiff) refreshDecorations();
          }
        } else {
          const head = update.state.selection.main.head;
          const line = update.state.doc.lineAt(head);
          onCursorChange(line.number, head - line.from + 1);
        }
      }
    });

    const extensions: any[] = [
      lineNumbers(),
      history(),
      drawSelection(),
      readOnlyComp.of(EditorState.readOnly.of(effectiveReadOnly())),
      keymap.of([
        ...defaultKeymap,
        ...historyKeymap,
        ...searchMod_.searchKeymap,
      ]),
      searchMod_.search({ top: true, createPanel: createSearchPanel }),
      updateListener,
    ];

    if (!isLight) {
      extensions.push(
        highlightActiveLine(),
        // Fallback theme for legacy StreamLanguage grammars (shell/nginx/
        // properties); modern lang-* packages bring their own highlighting.
        languageMod.syntaxHighlighting(languageMod.defaultHighlightStyle, {
          fallback: true,
        }),
        diffField,
      );
    }

    const state = EditorState.create({
      doc: text,
      extensions: [...extensions, ...langExt],
    });

    // Tear down the previous view only once the new one can be built, and
    // keep the caret where it was.
    view?.destroy();
    view = new EditorView({ state, parent: containerEl! });
    lightMode = isLight;
    rebuilding = false;
    if (!isLight) refreshDecorations();
    // A rebuild drops the search panel with the old view; report that to the
    // toolbar so its button does not stay highlighted.
    if (searchOpen) {
      searchOpen = false;
      onSearchOpenChange(false);
    }

    const head = Math.min(Math.max(0, selectionHead), state.doc.length);
    view.dispatch({ selection: { anchor: head } });
    // Keep the keyboard where it was: a rebuild triggered by the light flip
    // happens while the user may already be typing.
    if (hadFocus) view.focus();
    if (pendingScrollBottom) {
      pendingScrollBottom = false;
      scrollToBottom();
    }
  }

  /** Dirty when the doc differs from the on-disk baseline. The length check is
   *  a cheap "definitely dirty" fast path — stringifying a multi-MB document
   *  on every keystroke is not free. Equal lengths still fall through to the
   *  exact comparison (an edit can preserve the length). */
  function isDocDirty(doc: any): boolean {
    if (doc.length !== originalLength) return true;
    return doc.toString() !== originalText;
  }

  onMount(() => {
    if (browser) void build(light);
  });

  // `light` is decided by the parent from the decoded file size, but the file
  // content arrives after mount, so the first build may have used the wrong
  // mode. Rebuild when it flips — keeping the document, the diff baseline and
  // the caret, so nothing is re-read from the server and no tab loses content.
  $effect(() => {
    const want = light;
    if (!view || want === lightMode) return;
    const head = view.state.selection.main.head;
    void build(want, head);
  });

  // Sync external readOnly toggles without rebuilding the CodeMirror view.
  $effect(() => {
    const want = streaming || readOnly;
    if (!view || !readOnlyComp || !loaded) return;
    view.dispatch({
      effects: readOnlyComp.reconfigure(loaded.EditorState.readOnly.of(want)),
    });
  });

  onDestroy(() => {
    buildSeq++; // cancel a build still in flight
    view?.destroy();
  });
</script>

<div class="h-full w-full" bind:this={containerEl}></div>

<svelte:head>
  <style>
    .cm-editor {
      height: 100%;
      font-size: 13px;
      background: #111 !important;
      color: #e4e4e7;
    }
    .cm-editor .cm-content {
      font-family: "Fira Code VF", ui-monospace, monospace;
    }
    .cm-editor.cm-focused {
      outline: none;
    }
    .cm-editor .cm-cursor,
    .cm-editor .cm-dropCursor {
      border-left: 2px solid #e4e4e7 !important;
    }
    .cm-editor .cm-cursorLayer {
      animation: none !important;
    }
    .cm-editor .cm-selectionBackground {
      background: rgba(99, 102, 241, 0.3) !important;
    }
    .cm-gutters {
      background: #161616 !important;
      color: #52525b;
      border-right: 1px solid #71717a !important;
    }
    .cm-editor .cm-lineNumbers .cm-gutterElement {
      min-width: 40px;
      padding: 0 16px 0 12px;
      text-align: right;
    }
    .cm-activeLine {
      background: rgba(255, 255, 255, 0.03) !important;
    }
    .cm-activeLineGutter {
      background: rgba(255, 255, 255, 0.04) !important;
    }
    .cm-diff-added {
      box-shadow: inset 3px 0 0 rgba(34, 197, 94, 0.8);
    }
    .cm-diff-modified {
      box-shadow: inset 3px 0 0 rgba(59, 130, 246, 0.8);
    }
    /* Custom dark search/replace panel (matches the app theme). Kill the
       default CodeMirror panel border (the visible white line) too. */
    .cm-panels-top,
    .cm-panels-bottom {
      border: 0 !important;
    }
    .sshweb-search-panel {
      display: flex;
      flex-direction: column;
      gap: 6px;
      padding: 8px;
      background: #161616;
    }
    .sshweb-search-row {
      display: flex;
      align-items: center;
      gap: 6px;
    }
    .sshweb-search-actions {
      display: grid;
      gap: 4px;
      width: 148px;
      flex-shrink: 0;
    }
    .sshweb-search-actions--find {
      grid-template-columns: repeat(4, 1fr);
    }
    .sshweb-search-actions--replace {
      grid-template-columns: 1fr 1.45fr;
    }
    .sshweb-search-panel input[type="text"] {
      flex: 1;
      min-width: 0;
      height: 26px;
      box-sizing: border-box;
      background: #1c1c1c;
      color: #e4e4e7;
      border: 1px solid #52525b;
      border-radius: 4px;
      padding: 0 8px;
      font-size: 12px;
      line-height: 24px;
      outline: none;
    }
    .sshweb-search-panel input[type="text"]:focus {
      border-color: #818cf8;
    }
    .sshweb-search-panel button {
      display: inline-flex;
      align-items: center;
      justify-content: center;
      height: 26px;
      box-sizing: border-box;
      background: #262626;
      color: #a1a1aa;
      border: 1px solid #3f3f46;
      border-radius: 4px;
      padding: 0 6px;
      font-size: 12px;
      line-height: 1;
      white-space: nowrap;
      cursor: pointer;
    }
    .sshweb-search-panel button:hover {
      background: #3f3f46;
      color: #e4e4e7;
    }
    .sshweb-search-panel button.sshweb-search-toggle.active {
      background: #4f46e5;
      color: #fff;
      border-color: #4f46e5;
    }
  </style>
</svelte:head>
