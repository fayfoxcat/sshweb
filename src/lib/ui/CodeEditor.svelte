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
    /** Light mode (big file): no language grammar, no highlighting, no search
     *  panel and no line diff. Decided by the **parent** from the decoded text
     *  before the content is handed over, because a big file's content arrives
     *  after this component mounts — see `Editor.svelte::loadContent`. */
    light?: boolean;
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

  // Diff decoration state (module refs set during setup).
  let Decoration: any;
  let RangeSet: any;
  let updateDecorations: any;
  let RangeSetBuilder: any;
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
   *  text (a fresh load from disk). */
  export function setDoc(text: string) {
    applyText(text, true);
  }

  /** Replace the document content, keeping the diff baseline intact. Used to
   *  restore an unsaved draft over freshly-loaded disk content, so the diff
   *  still shows the draft against the on-disk version. */
  export function replaceDoc(text: string) {
    applyText(text, false);
  }

  /** Apply `text` to the document. `resetBaseline` also resets the diff
   *  baseline; see [`Self::setDoc`] / [`Self::replaceDoc`]. */
  function applyText(text: string, resetBaseline: boolean) {
    text = normalizeText(text);
    docText = text;
    if (resetBaseline) {
      setBaselineText(text);
    }
    if (view) {
      view.dispatch({
        changes: { from: 0, to: view.state.doc.length, insert: text },
      });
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

  /** Toggle the search/replace panel on and off. A no-op in light mode: the
   *  panel is not part of the light-mode view at all. */
  export function toggleSearch() {
    view?.focus();
    if (view && searchMod && !lightMode) {
      if (searchMod.searchPanelOpen(view.state))
        searchMod.closeSearchPanel(view);
      else openSearchPanelCmd?.(view);
    }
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
    const { EditorState, StateEffect, StateField } = stateMod;
    RangeSet = stateMod.RangeSet;
    RangeSetBuilder = stateMod.RangeSetBuilder;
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

    const searchInput = document.createElement("input");
    searchInput.setAttribute("main-field", "true");
    searchInput.type = "text";
    searchInput.placeholder = tr("editor.findPlaceholder");
    searchInput.value = getSearchQuery(view.state).search;
    searchInput.addEventListener("input", () => {
      view.dispatch({
        effects: setSearchQuery.of(
          new SearchQuery({
            search: searchInput.value,
            caseSensitive: caseBtn.classList.contains("active"),
            regexp: regexBtn.classList.contains("active"),
          }),
        ),
      });
    });
    searchInput.addEventListener("keydown", (e: KeyboardEvent) => {
      if (e.key === "Enter") {
        e.preventDefault();
        findNext(view);
      } else if (e.key === "Escape") {
        e.preventDefault();
        closeSearchPanel(view);
      }
    });

    const caseBtn = makeToggleBtn(tr("editor.caseSensitive"), "Aa");
    const regexBtn = makeToggleBtn(tr("editor.regexp"), ".*");
    caseBtn.addEventListener("click", () => {
      caseBtn.classList.toggle("active");
      searchInput.dispatchEvent(new Event("input"));
    });
    regexBtn.addEventListener("click", () => {
      regexBtn.classList.toggle("active");
      searchInput.dispatchEvent(new Event("input"));
    });

    const replaceRow = document.createElement("div");
    replaceRow.className = "sshweb-search-row";
    const replaceInput = document.createElement("input");
    replaceInput.type = "text";
    replaceInput.placeholder = tr("editor.replacePlaceholder");
    replaceInput.addEventListener("input", () => {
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
    });
    const replaceOne = makeActionBtn(tr("editor.replaceOne"), () =>
      replaceNext(view),
    );
    const replaceAllBtn = makeActionBtn(tr("editor.replaceAll"), () =>
      replaceAll(view),
    );

    // Prev/Next buttons.
    const prevBtn = makeActionBtn("↑", () => findPrevious(view));
    const nextBtn = makeActionBtn("↓", () => findNext(view));

    const searchRow = document.createElement("div");
    searchRow.className = "sshweb-search-row";
    searchRow.append(searchInput, caseBtn, regexBtn, prevBtn, nextBtn);
    replaceRow.append(replaceInput, replaceOne, replaceAllBtn);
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
        if (!update.docChanged && !update.selectionSet) return;
        const q = getSearchQuery(view.state);
        searchInput.value = q.search;
        replaceInput.value = q.replace;
      },
      destroy() {
        // The panel is removed by the library; nothing to clean up here.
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

    // Take the document from the live view (the user may have typed since the
    // last `applyText`); `docText` is only the pre-mount / last-applied copy.
    const text = view ? view.state.doc.toString() : docText;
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
      const open = lightMode ? false : searchMod_.searchPanelOpen(update.state);
      if (open !== searchOpen) {
        searchOpen = open;
        onSearchOpenChange(open);
      }
      if (update.selectionSet || update.docChanged) {
        if (update.docChanged) {
          // Incrementally update per-line diff flags from this exact change.
          lineFlags = applyDocChanges(
            update.startState.doc,
            update.state.doc,
            update.changes,
            lineFlags,
          );
          const dirty = isDocDirty(update.state.doc);
          // Back to the on-disk content (e.g. undo) -> nothing is modified.
          if (!dirty) lineFlags = new Map();
          onEditedChange(dirty);
          if (!lightMode) refreshDecorations();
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
      keymap.of([...defaultKeymap, ...historyKeymap]),
      updateListener,
    ];

    if (!isLight) {
      extensions.push(
        keymap.of(searchMod_.searchKeymap),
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
      extensions: [
        ...extensions,
        ...(isLight
          ? []
          : [searchMod_.search({ top: true, createPanel: createSearchPanel })]),
        ...langExt,
      ],
    });

    // Tear down the previous view only once the new one can be built, and
    // keep the caret where it was.
    view?.destroy();
    view = new EditorView({ state, parent: containerEl! });
    lightMode = isLight;
    if (!isLight) refreshDecorations();
    // A rebuild drops the search panel with the old view; report that to the
    // toolbar so its button does not stay highlighted.
    if (isLight && searchOpen) {
      searchOpen = false;
      onSearchOpenChange(false);
    }

    const head = Math.min(Math.max(0, selectionHead), state.doc.length);
    view.dispatch({ selection: { anchor: head } });
    // Keep the keyboard where it was: a rebuild triggered by the light flip
    // happens while the user may already be typing.
    if (hadFocus) view.focus();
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
    .sshweb-search-panel input[type="text"] {
      flex: 1;
      min-width: 0;
      background: #1c1c1c;
      color: #e4e4e7;
      border: 1px solid #52525b;
      border-radius: 4px;
      padding: 4px 8px;
      font-size: 12px;
      outline: none;
    }
    .sshweb-search-panel input[type="text"]:focus {
      border-color: #818cf8;
    }
    .sshweb-search-panel button {
      background: #262626;
      color: #a1a1aa;
      border: 1px solid #3f3f46;
      border-radius: 4px;
      padding: 3px 8px;
      font-size: 12px;
      line-height: 1;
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
