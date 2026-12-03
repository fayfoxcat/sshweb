<script lang="ts">
  import { createEventDispatcher, onMount } from "svelte";
  import {
    FolderIcon,
    LocateIcon,
    RefreshCwIcon,
    SearchIcon,
    XIcon,
  } from "$lib/icons";

  import type { WsClient, WsServer, WsSftpEntry } from "$lib/protocol";
  import { makeToast } from "$lib/toast";
  import { hostKeyPrompt, hostKeyPromptFromMessage } from "$lib/hostkey";
  import { lang, t } from "$lib/i18n";
  import type { Srocket } from "$lib/srocket";
  import { formatMode, formatSize } from "$lib/format";
  import { joinPath, parentOf, basename, splitCompletion } from "$lib/path";
  import { fileType } from "$lib/fileicons";
  import {
    collectDropFiles,
    onUploadAck,
    onUploadError,
    onUploadVerified,
    readDropPayload,
    startUpload,
    type DropPayload,
  } from "$lib/upload";
  import {
    archiveNameFor,
    sftpHttpPath,
    triggerBrowserDownload,
  } from "$lib/file/download";
  import { copyText } from "$lib/clipboard";
  import { MAX_FILE_ROWS, TOOLTIP_DELAY_MS } from "$lib/constants";
  import { writeSftpView } from "$lib/sftpView";
  import { sidebarResize } from "./dragResize";
  import { draggable, droppable } from "./dnd";
  import { enterEscape } from "./shortcuts";
  import { noop } from "./a11y";
  import ConfirmDialog from "./ConfirmDialog.svelte";
  import PromptDialog from "./PromptDialog.svelte";
  import ContextMenu from "./ContextMenu.svelte";
  import UploadPanel from "./UploadPanel.svelte";
  import FileTooltip from "./FileTooltip.svelte";
  import Sidebar from "./Sidebar.svelte";

  const dispatch = createEventDispatcher<{
    sshInDir: { dir: string; sid: number | null };
    openEditor: { path: string; sid: number };
    followActive: void;
    /** Bind the panel to the active terminal's server (used by the locate
     *  button when the view currently shows another server, so there is no
     *  browse session to list the terminal's directory with). */
    locateActive: void;
  }>();

  const join = joinPath;

  interface Props {
    srocket: Srocket<WsServer, WsClient> | null;
    shellId: number | null;
    shellServerKeys?: Record<number, string>;
    sessionName?: string;
    targetNames?: Record<number, string>;
    open?: boolean;
    replaySettled?: boolean;
  }

  let {
    srocket,
    shellId,
    shellServerKeys = {},
    sessionName = "",
    targetNames = {},
    open = true,
    replaySettled = false,
  }: Props = $props();

  // ---- State -------------------------------------------------------------
  let path = $state("/");
  let entries = $state<WsSftpEntry[]>([]);
  let listTruncated = $state(false);
  let loading = $state(false);
  let history = $state<string[]>([]);
  let forward = $state<string[]>([]);

  let searchQuery = $state("");
  let query = $derived(searchQuery.trim().toLowerCase());
  let filtered = $derived(
    query
      ? entries.filter((e) => e.name.toLowerCase().includes(query))
      : entries,
  );
  let visibleEntries = $derived(filtered.slice(0, MAX_FILE_ROWS));

  let editingPath = $state(false);
  let pathDraft = $state("/");
  let pathInput = $state<HTMLInputElement>();

  /** Path-bar autocomplete (坑 111): the directory the dropdown lists, the
   *  subdirectory names the server returned for it, and the highlighted row.
   *  The dropdown only exists while the path is being edited, and every reply
   *  is matched against the box's current text before it is shown (see
   *  [`applySuggestions`]) — keystrokes outpace SFTP round trips. */
  let suggestions = $state<string[]>([]);
  let suggestIndex = $state(-1);
  let suggestTimer: ReturnType<typeof setTimeout> | null = null;

  let renamingName = $state<string | null>(null);
  let renameValue = $state("");
  let renameInput = $state<HTMLInputElement>();

  let fileInput = $state<HTMLInputElement>();
  let folderInput = $state<HTMLInputElement>();

  let selected = $state<Set<string>>(new Set());
  let anchorName = $state<string | null>(null);

  let hoverEntry = $state<WsSftpEntry | null>(null);
  let hoverX = $state(0);
  let hoverY = $state(0);

  let deleteTarget = $state<string[] | null>(null);
  let promptDialog = $state<{ kind: "file" | "dir"; title: string } | null>(
    null,
  );
  let promptValue = $state("");

  function sortEntries(list: WsSftpEntry[]): WsSftpEntry[] {
    return [...list].sort((a, b) => {
      if (a.isDir !== b.isDir) return a.isDir ? -1 : 1;
      return a.name.localeCompare(b.name);
    });
  }

  let viewShellId = $state<number | null>(null);
  let views = new Map<string, { sid: number; path: string }>();
  let currentKey = $state<string | null>(null);
  let activeKey = $derived(
    shellId != null ? (shellServerKeys[shellId] ?? null) : null,
  );
  let prevActiveKey = $state<string | null>(null);
  let prevFollowOpen = $state(false);

  function saveView() {
    if (currentKey !== null && viewShellId !== null) {
      views.set(currentKey, { sid: viewShellId, path });
    }
  }

  function resolvePendingList(entries: WsSftpEntry[] = []) {
    if (pendingList) {
      pendingList.resolve(entries);
      pendingList = null;
    }
  }

  /** A `pwdRequest` the locate button is waiting on (the active terminal's
   *  sid), so replies meant for the drop-upload handshake are never mistaken
   *  for it — and so the button can show it is working. */
  let locatePending = $state<number | null>(null);
  let locateTimer: ReturnType<typeof setTimeout> | null = null;
  /** Give up on an unanswered locate request (e.g. the terminal was closed
   *  between the click and the reply) instead of spinning forever. */
  const LOCATE_TIMEOUT_MS = 10000;

  /** Set when a locate had to rebind the panel to the active terminal first:
   *  the pwd is re-asked once that view is actually browsable. */
  let relocateAfterBind = $state(false);

  /** Whether the locate action has a terminal to ask and a view to jump. */
  let canLocate = $derived(shellId !== null && activeKey !== null);
  let locating = $derived(locatePending !== null);

  function applyBrowse(key: string, sid: number, targetPath: string) {
    const serverChanged = currentKey !== key;
    viewShellId = sid;
    currentKey = key;
    path = targetPath;
    if (serverChanged) {
      history = [];
      entries = [];
      listTruncated = false;
    }
    clearViewState();
    resolvePendingList();
    refresh();
  }

  $effect(() => {
    if (activeKey !== prevActiveKey || (open && !prevFollowOpen)) {
      prevActiveKey = activeKey;
      prevFollowOpen = open;
      if (
        open &&
        replaySettled &&
        activeKey !== null &&
        activeKey !== currentKey
      ) {
        const saved = views.get(activeKey);
        if (saved) {
          saveView();
          applyBrowse(activeKey, saved.sid, saved.path);
        } else {
          saveView();
          // The panel has no view of this server yet: the follow flow announces
          // the browse start, and a locate that triggered it must resume there.
          dispatch("followActive");
        }
      }
    }
  });

  $effect(() => {
    if (viewShellId != null) saveView();
  });

  /** Resume a locate that had to rebind the panel first: as soon as the panel
   *  really lists the active terminal's server, ask that terminal for its
   *  directory again (the first reply would have been for the old view). */
  $effect(() => {
    if (!relocateAfterBind) return;
    if (currentKey === null || viewShellId === null) return;
    if (currentKey !== activeKey) return;
    relocateAfterBind = false;
    requestPwd();
  });

  $effect(() => {
    if (
      activeKey === currentKey &&
      activeKey === "local" &&
      shellId !== null &&
      viewShellId !== null &&
      viewShellId !== shellId &&
      shellServerKeys[shellId] === "local"
    ) {
      viewShellId = shellId;
      refresh();
    }
  });

  function clearViewState() {
    forward = [];
    selected = new Set();
    anchorName = null;
    searchQuery = "";
  }

  export function browseShell(
    sid: number,
    initialPath: string,
    key: string,
    explicit = true,
  ) {
    if (!explicit && key !== activeKey) {
      return;
    }
    if (currentKey === key) {
      const changed = viewShellId !== sid;
      viewShellId = sid;
      if (changed) {
        entries = [];
        listTruncated = false;
      }
      refresh();
      return;
    }
    const saved = views.get(key);
    saveView();
    if (saved) {
      applyBrowse(key, sid, saved.path);
    } else {
      const target = initialPath || "/";
      views.set(key, { sid, path: target });
      applyBrowse(key, sid, target);
    }
  }

  export function prepareBrowse() {
    loading = true;
    listTruncated = false;
    entries = [];
    clearViewState();
  }

  export function applyRestoredView(p: string, sid: number, key: string) {
    saveView();
    views.set(key, { sid, path: p });
    applyBrowse(key, sid, p);
    prevActiveKey = activeKey;
  }

  $effect(() => {
    if (viewShellId != null) writeSftpView(path, viewShellId);
  });

  /** Ask the **active terminal** for its working directory: a local shell
   *  answers from `/proc/<pid>/cwd`, a remote one from its prompt-parsed cwd.
   *  Never ask the headless SFTP shell — it has no runner task, so a
   *  `pwdRequest` sent to it would be dropped. The reply is routed to
   *  `onPwd` → `jumpToTerminalDir`. */
  function requestPwd() {
    if (!srocket || shellId === null) {
      makeToast({ kind: "info", message: t($lang, "file.toastLocatedFail") });
      return;
    }
    clearLocateTimer();
    locatePending = shellId;
    locateTimer = setTimeout(() => {
      locatePending = null;
      locateTimer = null;
    }, LOCATE_TIMEOUT_MS);
    srocket.send({ pwdRequest: shellId });
  }

  function clearLocateTimer() {
    if (locateTimer !== null) {
      clearTimeout(locateTimer);
      locateTimer = null;
    }
  }

  /** `pwd` reply: the terminal's directory — jump the list there. */
  function jumpToTerminalDir(replyShellId: number, replyPath: string) {
    if (locatePending === null || replyShellId !== locatePending) return;
    // The active tab may have switched servers while the request was in flight:
    // then this path belongs to a shell the panel is no longer showing.
    if (replyShellId !== shellId) {
      locatePending = null;
      clearLocateTimer();
      return;
    }
    locatePending = null;
    clearLocateTimer();
    if (!replyPath) {
      // An empty reply means "unknown": a remote shell whose prompt has not
      // been parsed yet (or was never recognized). There is nothing to jump to.
      makeToast({ kind: "info", message: t($lang, "file.toastLocatedFail") });
      return;
    }
    revealDirectory(replyPath);
  }

  /** Jump the list to `targetPath`. When the panel already lists it, reload it
   *  instead of re-navigating (a click that changes nothing would look broken);
   *  otherwise navigate — first binding the panel to the active terminal if it
   *  browsed another server, since an unbound view has no shell to list with. */
  function revealDirectory(targetPath: string) {
    if (activeKey === null) {
      makeToast({ kind: "info", message: t($lang, "file.toastLocatedFail") });
      return;
    }
    if (currentKey !== activeKey || viewShellId === null) {
      // Remember the intent: `applyBrowse` (or the follow-active flow) calls
      // back here once the panel actually browses the terminal's shell.
      relocateAfterBind = true;
      dispatch("locateActive");
      return;
    }
    relocateAfterBind = false;
    if (path === targetPath) {
      refresh();
      return;
    }
    navigateTo(targetPath, "history");
  }

  /** Reveal the current terminal's working directory in this list — the
   *  IDE-style "scroll to the open file" action (button right of the search
   *  box). Reuses the existing `pwdRequest` protocol: a local shell answers from
   *  `/proc/<pid>/cwd`, a remote one from its prompt-parsed cwd. */
  export function locateTerminalDir() {
    if (!srocket || shellId === null || activeKey === null) return;
    // Not bound to the terminal's server yet: bind first, then re-ask (the
    // reply would otherwise be for a shell this panel is not listing).
    if (currentKey !== activeKey || viewShellId === null) {
      relocateAfterBind = true;
      dispatch("locateActive");
      return;
    }
    requestPwd();
  }

  function refresh() {
    if (!srocket || viewShellId === null) return;
    loading = true;
    listTruncated = false;
    srocket.send({ sftpList: [viewShellId, path] });
  }

  function navigateTo(newPath: string, pushTo: "history" | "forward") {
    if (pushTo === "history") history.push(path);
    else forward.push(path);
    path = newPath;
    clearViewState();
    refresh();
  }

  function enterDir(name: string) {
    navigateTo(join(path, name), "history");
  }

  function goUp() {
    if (path === "/") return;
    navigateTo(parentOf(path), "history");
  }

  function goBack() {
    if (history.length === 0) return;
    navigateTo(history.pop()!, "forward");
  }

  function goForward() {
    if (forward.length === 0) return;
    navigateTo(forward.pop()!, "history");
  }

  function onMouseNav(event: MouseEvent) {
    if (event.button !== 3 && event.button !== 4) return;
    event.preventDefault();
    if (event.type === "mousedown") {
      if (event.button === 3) goBack();
      else goForward();
    }
  }

  /** Current text of the path box.
   *
   *  Read from the **element** when it exists, not from `pathDraft`: with
   *  `bind:value` plus an `oninput` handler Svelte 5 does not guarantee which
   *  runs first, so the state variable can still hold the previous keystroke
   *  when the handler fires. The bound variable is the fallback for the frame
   *  in which the element is not mounted yet. */
  function draftText(): string {
    return (pathInput?.value ?? pathDraft).trim();
  }

  /** Ask the server what completes the draft's last segment (坑 111).
   *
   *  Debounced: one request per burst of keystrokes, because every reply is a
   *  directory read on the shell's host (SFTP round trip for a remote shell).
   *  Requests are only sent for a `viewShellId`: an unbound panel has no shell
   *  to list with, and pressing the request into a random sid would be dropped
   *  server-side (坑 24). */
  function requestSuggestions() {
    if (suggestTimer !== null) {
      clearTimeout(suggestTimer);
      suggestTimer = null;
    }
    if (!srocket || viewShellId === null || !editingPath) {
      suggestions = [];
      suggestIndex = -1;
      return;
    }
    const draft = draftText();
    const { dir, prefix } = splitCompletion(
      draft.startsWith("/") ? draft : `/${draft}`,
    );
    suggestTimer = setTimeout(() => {
      suggestTimer = null;
      if (!srocket || viewShellId === null) return;
      srocket.send({ sftpSuggest: [viewShellId, dir, prefix] });
    }, 150);
  }

  /** `sftpSuggest` reply: adopt it only when it answers the **current** text of
   *  the box. The reply echoes both the directory and the prefix it was for, so
   *  a slow answer for `/var/lo` cannot repaint the list while the user has
   *  already typed `/var/log/` (keystrokes easily outpace an SFTP round trip). */
  function applySuggestions(dir: string, prefix: string, names: string[]) {
    if (!editingPath) return;
    const draft = draftText();
    const current = splitCompletion(
      draft.startsWith("/") ? draft : `/${draft}`,
    );
    if (current.dir !== dir || current.prefix !== prefix) return;
    suggestions = names;
    suggestIndex = -1;
  }

  /** Complete the draft with `name` and keep the dropdown open (the user may
   *  keep descending), like a shell's tab completion. */
  function applySuggestion(name: string) {
    const draft = draftText();
    const { dir } = splitCompletion(
      draft.startsWith("/") ? draft : `/${draft}`,
    );
    pathDraft = dir === "/" ? `/${name}/` : `${dir}/${name}/`;
    if (pathInput) pathInput.value = pathDraft;
    suggestions = [];
    suggestIndex = -1;
    requestSuggestions();
    requestAnimationFrame(() => pathInput?.focus());
  }

  function clearSuggestions() {
    suggestions = [];
    suggestIndex = -1;
    if (suggestTimer !== null) {
      clearTimeout(suggestTimer);
      suggestTimer = null;
    }
  }

  /** Arrow / Enter / Escape handling for the open dropdown. Returns true when
   *  the key belonged to the dropdown (the caller then skips path commit). */
  function suggestKeydown(event: KeyboardEvent): boolean {
    if (suggestions.length === 0) return false;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const delta = event.key === "ArrowDown" ? 1 : -1;
      suggestIndex =
        suggestIndex === -1
          ? delta > 0
            ? 0
            : suggestions.length - 1
          : (suggestIndex + delta + suggestions.length) % suggestions.length;
      // Keep the highlighted row inside the popup's scroll view: the list has
      // no scrollbar (`.no-scrollbar`), so the wheel and these arrows are the
      // only ways down — without this the selection could walk off the bottom
      // edge invisibly.
      //
      // Measured with `getBoundingClientRect()` deltas, **not** `offsetTop`:
      // the rows' `offsetParent` is the absolutely-positioned popup itself, so
      // `row.offsetTop` is already relative to it and subtracting
      // `list.offsetTop` (relative to the bar) would scroll to the wrong
      // place.
      requestAnimationFrame(() => {
        const list = document.getElementById("fm-path-suggest");
        const row = list?.querySelector<HTMLElement>(
          `[data-suggest-idx="${suggestIndex}"]`,
        );
        if (!list || !row) return;
        const lr = list.getBoundingClientRect();
        const rr = row.getBoundingClientRect();
        // Row position in the list's own scroll coordinates.
        const top = rr.top - lr.top + list.scrollTop;
        const bottom = top + rr.height;
        if (top < list.scrollTop) list.scrollTop = top;
        else if (bottom > list.scrollTop + list.clientHeight) {
          list.scrollTop = bottom - list.clientHeight;
        }
      });
      return true;
    }
    if (event.key === "Tab" && suggestIndex >= 0) {
      event.preventDefault();
      applySuggestion(suggestions[suggestIndex]);
      return true;
    }
    return false;
  }

  function startEditPath() {
    pathDraft = path;
    editingPath = true;
    suggestions = [];
    suggestIndex = -1;
    requestAnimationFrame(() => {
      pathInput?.focus();
      pathInput?.select();
    });
  }

  function commitPath() {
    if (!editingPath) return;
    // Read the box (not `pathDraft`): the blur that triggers this may fire
    // before Svelte flushed the last keystroke into the bound variable.
    const target = draftText();
    editingPath = false;
    clearSuggestions();
    if (!target) return;
    // Trailing slashes are the autocomplete's own doing (`/var/log/` after a
    // completion); `navigateTo` compares the path verbatim, so normalize.
    const normalized = target.replace(/\/+$/, "") || "/";
    if (normalized === path) return;
    navigateTo(
      normalized.startsWith("/") ? normalized : `/${normalized}`,
      "history",
    );
  }

  // ---- Selection ---------------------------------------------------------
  function isSelected(name: string): boolean {
    return selected.has(name);
  }

  function selectOnly(name: string) {
    selected = new Set([name]);
    anchorName = name;
  }

  function toggleSelect(name: string) {
    selected = new Set(selected);
    if (selected.has(name)) selected.delete(name);
    else selected.add(name);
    anchorName = name;
  }

  function rangeSelect(name: string) {
    // The range is built from the **rendered** rows (`visibleEntries`), not the
    // full listing: the DOM only shows the filtered/truncated slice, so a
    // range computed over `entries` would silently select rows the user cannot
    // see — and Delete would then remove files that were never on screen.
    const names = visibleEntries.map((e) => e.name);
    const from = anchorName ? names.indexOf(anchorName) : 0;
    const to = names.indexOf(name);
    if (from === -1 || to === -1) return;
    const [lo, hi] = from < to ? [from, to] : [to, from];
    selected = new Set(names.slice(lo, hi + 1));
  }

  /** Clear the selection when the click lands on empty list space (anywhere
   *  that is not a row). Rows match `[role="option"]`, so their own handlers
   *  are unaffected — this only fills the gap they leave. */
  function onListClick(event: MouseEvent) {
    const target = event.target instanceof Element ? event.target : null;
    if (target?.closest('[role="option"]')) return;
    if (selected.size === 0) return;
    selected = new Set();
    anchorName = null;
  }

  /** Keyboard focus, as an index into the **rendered** rows (`visibleEntries`)
   *  — the same list `data-idx` numbers and the arrow keys walk. Indexing the
   *  unfiltered `entries` here was a real defect: with a search filter active
   *  or a directory longer than `MAX_FILE_ROWS`, the highlighted index pointed
   *  at a different row than the one on screen, so Enter/Space/F2/Delete acted
   *  on a file the user could not see (and could delete the wrong one). */
  let focusIndex = $state(-1);
  let listEl = $state<HTMLDivElement>();

  /** Reset the keyboard cursor whenever the rendered rows change (a new listing,
   *  a search-filter edit, truncation), so an index from the previous rows is
   *  never resolved against the new ones. The bare read of `visibleEntries` is
   *  what subscribes this effect to that list — the effect tracks exactly what
   *  it reads (Svelte 5), so it must read the derived value itself. */
  $effect(() => {
    void visibleEntries;
    focusIndex = -1;
  });

  /** The entry under the keyboard cursor, if it is still on screen. */
  function focusedEntry(): WsSftpEntry | undefined {
    if (focusIndex < 0 || focusIndex >= visibleEntries.length) return undefined;
    return visibleEntries[focusIndex];
  }

  /** Selected names that are currently **rendered**.
   *
   *  A name can be selected and then hidden by a search filter (the selection
   *  is not cleared when the filter changes). Acting on the raw `selected` set
   *  would then delete or rename a row the list is not showing — precisely the
   *  "Delete removed a file I could not see" failure. Keyboard actions
   *  therefore resolve against the rendered rows only; a mouse-driven action
   *  (context menu) still uses the selection it visibly came from. */
  function visibleSelection(): string[] {
    const shown = new Set(visibleEntries.map((e) => e.name));
    return [...selected].filter((name) => shown.has(name));
  }

  function moveFocus(delta: number) {
    if (visibleEntries.length === 0) {
      focusIndex = -1;
      return;
    }
    if (focusIndex === -1) focusIndex = 0;
    else
      focusIndex = Math.min(
        visibleEntries.length - 1,
        Math.max(0, focusIndex + delta),
      );
    const el = listEl?.querySelector<HTMLElement>(`[data-idx="${focusIndex}"]`);
    el?.scrollIntoView({ block: "nearest" });
  }

  function onKeydown(event: KeyboardEvent) {
    if (renamingName !== null || overwriteDialog) return;
    switch (event.key) {
      case "ArrowDown":
        event.preventDefault();
        moveFocus(1);
        if (!event.shiftKey && !event.ctrlKey) {
          const e = focusedEntry();
          if (e) selectOnly(e.name);
        }
        break;
      case "ArrowUp":
        event.preventDefault();
        moveFocus(-1);
        if (!event.shiftKey && !event.ctrlKey) {
          const e = focusedEntry();
          if (e) selectOnly(e.name);
        }
        break;
      case "Enter": {
        const e = focusedEntry();
        if (e?.isDir) enterDir(e.name);
        break;
      }
      case " ": {
        const e = focusedEntry();
        if (e) {
          event.preventDefault();
          toggleSelect(e.name);
        }
        break;
      }
      case "F2": {
        // Keyboard rename targets the rendered rows only (see
        // `visibleSelection`): a selection left over from before a search
        // filter must not rename a hidden file.
        const names = visibleSelection();
        if (names.length === 1) startRename(names[0]);
        break;
      }
      case "Delete":
      case "Backspace": {
        const names = visibleSelection();
        if (names.length > 0) {
          event.preventDefault();
          deleteSelected(names);
        }
        break;
      }
      case "a":
      case "A":
        if (event.ctrlKey || event.metaKey) {
          event.preventDefault();
          // Only the rows that are actually rendered: selecting the whole
          // listing would include files a search filter or MAX_FILE_ROWS is
          // hiding, and the very next Delete would remove them unseen.
          selected = new Set(visibleEntries.map((e) => e.name));
        }
        break;
      case "c":
      case "C":
        if (event.ctrlKey || event.metaKey) {
          event.preventDefault();
          copySelected();
        }
        break;
      case "x":
      case "X":
        if (event.ctrlKey || event.metaKey) {
          event.preventDefault();
          cutSelected();
        }
        break;
      case "v":
      case "V":
        if (event.ctrlKey || event.metaKey) {
          event.preventDefault();
          void pasteClipboard(keyboardPasteTargetDir());
        }
        break;
    }
  }

  // ---- Clipboard ---------------------------------------------------------
  let clipboard = $state<{ paths: string[]; mode: "copy" | "cut" } | null>(
    null,
  );
  let overwriteDialog = $state<{
    targetDir: string;
    conflicts: string[];
  } | null>(null);
  /** Overwrite-conflict preview + message (single call site; kept here so the
   *  i18n separator / overflow suffix stay in one place). */
  let overwriteNames = $derived(
    (overwriteDialog?.conflicts ?? []).map((p) => basename(p)),
  );
  let overwritePreview = $derived(
    overwriteNames.length <= 4
      ? overwriteNames.join(t($lang, "file.zipSeparator"))
      : `${overwriteNames.slice(0, 4).join(t($lang, "file.zipSeparator"))}…`,
  );
  let overwriteMessage = $derived(
    overwriteNames.length > 0
      ? t($lang, "file.overwriteMessage", {
          n: overwriteNames.length,
          names: overwritePreview,
        })
      : "",
  );
  let pendingList: {
    path: string;
    resolve: (entries: WsSftpEntry[]) => void;
  } | null = null;
  let moveCopyBatch = $state<{
    kind: "move" | "copy";
    total: number;
    remaining: Set<string>;
  } | null>(null);
  /** Bytes copied so far, per source path, for the copy progress line.
   *
   *  Replaced **immutably** on every update (`new Map(old).set(...)`), never
   *  mutated in place: Svelte 5 does not proxy `Map`, so an in-place `.set()`
   *  is invisible to reactivity and `copyBytesTotal` would stay at 0 forever —
   *  the progress row simply never appeared (已知坑 71's progress reporting
   *  was wired up but never rendered). */
  let copyBytesByFrom = $state(new Map<string, number>());
  let copyBytesTotal = $derived(
    [...copyBytesByFrom.values()].reduce((a, b) => a + b, 0),
  );

  function setCopyProgress(from: string, bytes: number) {
    copyBytesByFrom = new Map(copyBytesByFrom).set(from, bytes);
  }

  /** Drop one source path's progress (immutably — see `copyBytesByFrom`). */
  function clearCopyProgress(from: string) {
    if (!copyBytesByFrom.has(from)) return;
    const next = new Map(copyBytesByFrom);
    next.delete(from);
    copyBytesByFrom = next;
  }

  function beginMoveCopy(froms: string[], kind: "move" | "copy") {
    moveCopyBatch = { kind, total: froms.length, remaining: new Set(froms) };
    copyBytesByFrom = new Map();
  }

  function setClipboard(mode: "copy" | "cut") {
    if (selected.size === 0) return;
    clipboard = {
      paths: [...selected].map((name) => join(path, name)),
      mode,
    };
    makeToast({
      kind: "info",
      message: t(
        $lang,
        mode === "copy" ? "file.toastClipCopied" : "file.toastClipCut",
      ),
    });
  }

  function copySelected() {
    setClipboard("copy");
  }

  function cutSelected() {
    setClipboard("cut");
  }

  function pasteTargetDir(): string {
    if (ctxEntry?.isDir) return join(path, ctxEntry.name);
    return path;
  }

  function keyboardPasteTargetDir(): string {
    if (selected.size === 1) {
      const name = [...selected][0];
      const e = entries.find((x) => x.name === name);
      if (e?.isDir) return join(path, e.name);
    }
    return path;
  }

  function resolveTargetEntries(
    targetDir: string,
    shell: number,
  ): Promise<WsSftpEntry[]> {
    if (targetDir === path) return Promise.resolve(entries);
    return new Promise((resolve) => {
      pendingList = { path: targetDir, resolve };
      srocket?.send({ sftpList: [shell, targetDir] });
    });
  }

  async function pasteClipboard(targetDir: string) {
    if (!clipboard || clipboard.paths.length === 0) return;
    if (!srocket || viewShellId === null) return;
    const shell = viewShellId;
    const existing = await resolveTargetEntries(targetDir, shell);
    const conflicts = clipboard.paths.filter((from) =>
      existing.some((e) => e.name === basename(from)),
    );
    if (conflicts.length > 0) {
      overwriteDialog = { targetDir, conflicts };
      return;
    }
    doPaste(targetDir, clipboard.paths);
  }

  function doPaste(targetDir: string, paths: string[]) {
    if (paths.length === 0) return;
    if (!clipboard || !srocket || viewShellId === null) return;
    const { mode } = clipboard;
    beginMoveCopy(paths, mode === "cut" ? "move" : "copy");
    for (const from of paths) {
      const name = basename(from);
      const to = join(targetDir, name);
      if (mode === "cut") {
        srocket.send({ sftpRename: [viewShellId, from, to] });
      } else {
        srocket.send({ sftpCopy: [viewShellId, from, to] });
      }
    }
    if (mode === "cut") clipboard = null;
  }

  async function copyAbsolutePath() {
    let text: string;
    if (selected.size === 0) {
      text = path;
    } else {
      text = [...selected].map((name) => join(path, name)).join("\n");
    }
    const ok = await copyText(text);
    makeToast({
      kind: ok ? "success" : "error",
      message: ok
        ? t($lang, "file.toastCopyPath")
        : t($lang, "file.toastCopyFail"),
    });
  }

  function sshInCurrentDir() {
    const target =
      ctxEntry && ctxEntry.isDir ? join(path, ctxEntry.name) : path;
    dispatch("sshInDir", { dir: target, sid: viewShellId });
  }

  // ---- Custom context menu ----------------------------------------------
  let ctxMenu = $state<{ x: number; y: number } | null>(null);
  let ctxEntry = $state<WsSftpEntry | null>(null);

  function openCtxMenu(event: MouseEvent) {
    event.preventDefault();
    ctxMenu = { x: event.clientX, y: event.clientY };
  }

  function closeCtxMenu() {
    ctxMenu = null;
  }

  function handleCtxAction(action: string) {
    switch (action) {
      case "newFile":
        newFile();
        break;
      case "newDir":
        mkdir();
        break;
      case "uploadFiles":
        fileInput?.click();
        break;
      case "uploadFolder":
        folderInput?.click();
        break;
      case "rename":
        if (selected.size === 1) startRename([...selected][0]);
        break;
      case "copy":
        copySelected();
        break;
      case "cut":
        cutSelected();
        break;
      case "paste":
        void pasteClipboard(pasteTargetDir());
        break;
      case "download":
        downloadSelected();
        break;
      case "delete":
        deleteSelected();
        break;
      case "copyPath":
        copyAbsolutePath();
        break;
      case "sshInDir":
        sshInCurrentDir();
        break;
    }
  }

  // ---- Drag & drop move -------------------------------------------------
  let dragSourceNames: string[] = [];
  let dropTargetName = $state<string | null>(null);
  let dropUpActive = $state(false);

  function onEntryDragStart(name: string) {
    if (!isSelected(name)) selectOnly(name);
    dragSourceNames = [...selected];
  }

  function onEntryDragEnd() {
    dragSourceNames = [];
    dropTargetName = null;
    dropUpActive = false;
  }

  function moveInto(targetDir: string) {
    if (!srocket || viewShellId === null || dragSourceNames.length === 0)
      return;
    if (targetDir === path) return;
    beginMoveCopy(
      dragSourceNames.map((name) => join(path, name)),
      "move",
    );
    for (const name of dragSourceNames) {
      srocket.send({
        sftpRename: [viewShellId, join(path, name), join(targetDir, name)],
      });
    }
    selected = new Set();
  }

  function onDropTargetDragOver(
    entry: WsSftpEntry,
    event?: DragEvent,
  ): boolean {
    if (event?.dataTransfer?.types?.includes("Files")) {
      dropTargetName = entry.name;
      return true;
    }
    if (dragSourceNames.length === 0 || !entry.isDir) return false;
    dropTargetName = entry.name;
    return true;
  }

  function onDropTargetDragLeave() {
    dropTargetName = null;
  }

  function onDropTargetDrop(entry: WsSftpEntry, event?: DragEvent) {
    if (event?.dataTransfer?.files?.length) {
      const payload = readDropPayload(event.dataTransfer);
      void uploadDropped(payload, join(path, entry.name));
      return;
    }
    if (!entry.isDir || dragSourceNames.includes(entry.name)) return;
    moveInto(join(path, entry.name));
  }

  function onUpRowDrop(event?: DragEvent) {
    if (event?.dataTransfer?.files?.length) {
      const payload = readDropPayload(event.dataTransfer);
      void uploadDropped(payload, parentOf(path));
      return;
    }
    if (dragSourceNames.length === 0 || path === "/") return;
    moveInto(parentOf(path));
  }

  function onUpRowDragOver(event?: DragEvent): boolean {
    if (event?.dataTransfer?.types?.includes("Files")) {
      dropUpActive = true;
      return true;
    }
    dropUpActive = dragSourceNames.length > 0 && path !== "/";
    return dropUpActive;
  }

  function onUpRowDragLeave() {
    dropUpActive = false;
  }

  // ---- Actions -----------------------------------------------------------
  function download(entry: WsSftpEntry) {
    if (viewShellId === null || !sessionName) return;
    const targetPath = join(path, entry.name);
    triggerBrowserDownload(
      `${sftpHttpPath(sessionName, viewShellId)}/download?path=${encodeURIComponent(
        targetPath,
      )}`,
      entry.name,
    );
  }

  function downloadSelected() {
    if (selected.size === 0) return;
    if (viewShellId === null || !sessionName) return;
    const selectedEntries = [...selected]
      .map((name) => entries.find((x) => x.name === name))
      .filter((e): e is WsSftpEntry => Boolean(e));
    if (selectedEntries.length === 1 && selectedEntries[0].isDir === false) {
      download(selectedEntries[0]);
      return;
    }
    if (selectedEntries.length === 0) {
      makeToast({ kind: "error", message: t($lang, "file.toastNothing") });
      return;
    }
    const name = archiveNameFor(selectedEntries);
    const paths = selectedEntries.map((e) => join(path, e.name));
    // Always keep each selected item's own name as the archive's top-level
    // entry — including a single folder, so extracting `web-ui` produces a
    // `web-ui/` directory instead of scattering its contents into wherever the
    // archive happened to be unpacked (the old `flat=1` behaviour; users read
    // that as "the folder was not created", 已知坑 102).
    const url = `${sftpHttpPath(sessionName, viewShellId)}/archive?${[
      ...paths.map((p) => `path=${encodeURIComponent(p)}`),
      `filename=${encodeURIComponent(name)}`,
    ].join("&")}`;
    triggerBrowserDownload(url, name);
  }

  /** Ask to delete the selection (or an explicit subset).
   *
   *  Keyboard callers pass `visibleSelection()`; the context-menu/button path
   *  passes nothing and keeps deleting whatever the user selected with the
   *  mouse (those rows were visible when they were clicked). */
  function deleteSelected(names?: string[]) {
    if (!srocket || viewShellId === null) return;
    const targets = names ?? [...selected];
    if (targets.length === 0) return;
    deleteTarget = targets;
  }

  function confirmDelete() {
    if (!deleteTarget || !srocket || viewShellId === null) return;
    const names = deleteTarget;
    // **One** `sftpRemoveMany` for the whole selection, not one `sftpRemove`
    // per row: the server caps concurrent operations per session
    // (`MAX_CONCURRENT_OPS = 8`), so a selection of nine or more rows used to
    // have the extras refused with 「删除失败：操作过多，请稍后再试」 and the
    // batch could never complete (已知坑 123). The reply is a single
    // `sftpRemoveDone`.
    srocket.send({
      sftpRemoveMany: [
        viewShellId,
        names.map((name) => {
          const e = entries.find((x) => x.name === name);
          return [join(path, name), e ? e.isDir : false] as [string, boolean];
        }),
      ],
    });
    selected = new Set();
    deleteTarget = null;
  }

  function openEditor(entry: WsSftpEntry) {
    if (!srocket || viewShellId === null) return;
    dispatch("openEditor", { path: join(path, entry.name), sid: viewShellId });
  }

  function startRename(name: string) {
    renamingName = name;
    renameValue = name;
    selectOnly(name);
    requestAnimationFrame(() => renameInput?.select());
  }

  function cancelRename() {
    renamingName = null;
  }

  function commitRename() {
    if (renamingName === null) return;
    const oldName = renamingName;
    const newName = renameValue.trim();
    renamingName = null;
    if (!newName || newName === oldName) return;
    if (!srocket || viewShellId === null) return;
    srocket.send({
      sftpRename: [viewShellId, join(path, oldName), join(path, newName)],
    });
  }

  function openPrompt(kind: "file" | "dir") {
    promptDialog = {
      kind,
      title: t(
        $lang,
        kind === "dir" ? "file.newDirTitle" : "file.newFileTitle",
      ),
    };
    promptValue = "";
  }

  function mkdir() {
    openPrompt("dir");
  }

  function newFile() {
    openPrompt("file");
  }

  function confirmPrompt(name: string) {
    if (!promptDialog || !srocket || viewShellId === null) return;
    const { kind } = promptDialog;
    promptDialog = null;
    const trimmed = name.trim();
    if (!trimmed) return;
    if (kind === "dir") {
      srocket.send({ sftpMkdir: [viewShellId, join(path, trimmed)] });
    } else {
      srocket.send({
        sftpWrite: [viewShellId, join(path, trimmed), new Uint8Array()],
      });
    }
  }

  function upload(file: File, destPath: string, displayName: string) {
    if (!srocket || viewShellId === null) return;
    startUpload({
      file,
      destPath,
      displayName,
      targetShell: viewShellId,
      targetName: targetNames[viewShellId] ?? "",
      socket: srocket,
      onDone: refresh,
    });
  }

  function uploadIntoDir(files: File[], folder = false) {
    for (const file of files) {
      if (folder && file.webkitRelativePath) {
        const parts = file.webkitRelativePath.split("/");
        const top = parts[0];
        const rest = parts.slice(1).join("/");
        upload(file, join(join(path, top), rest), file.webkitRelativePath);
      } else {
        upload(file, join(path, file.name), file.name);
      }
    }
  }

  function uploadFiles(files: File[]) {
    uploadIntoDir(files);
  }

  function uploadFolder(files: File[]) {
    uploadIntoDir(files, true);
  }

  function handleInputChange(event: Event, fn: (files: File[]) => void) {
    const input = event.currentTarget as HTMLInputElement;
    fn(input.files ? [...input.files] : []);
    input.value = "";
  }

  function handleFilesChange(event: Event) {
    handleInputChange(event, uploadFiles);
  }

  function handleFolderChange(event: Event) {
    handleInputChange(event, uploadFolder);
  }

  async function uploadDropped(
    payload: DropPayload,
    targetDir: string,
  ): Promise<void> {
    const dropped = await collectDropFiles(payload);
    for (const { file, relPath } of dropped) {
      upload(file, join(targetDir, relPath), relPath);
    }
  }

  function folderPicker(node: HTMLInputElement) {
    (node as unknown as { webkitdirectory: boolean }).webkitdirectory = true;
    return {};
  }

  export function handleMessage(message: WsServer) {
    if (message.sftpList) {
      const [listShell, listPath, list, truncated] = message.sftpList;
      if (listShell === viewShellId && listPath === path) {
        applyListing(list, truncated, listPath);
      } else if (
        pendingList &&
        listShell === viewShellId &&
        listPath === pendingList.path
      ) {
        resolvePendingList(list);
      }
    } else if (message.pwd) {
      const [replyShell, replyPath] = message.pwd;
      jumpToTerminalDir(replyShell, replyPath);
    } else if (message.sftpOk) {
      applyAck(message.sftpOk);
    } else if (message.sftpWriteOk) {
      applyWriteAck(message.sftpWriteOk);
    } else if (message.sftpUploadOk) {
      const [savedShell, savedPath, savedSize] = message.sftpUploadOk;
      if (!onUploadVerified(savedShell, savedPath, savedSize)) {
        // Unknown to the upload bookkeeping — an upload started in another
        // FileManager (or one already gone); just show where it landed.
        if (savedShell === viewShellId) refresh();
      }
    } else if (message.sftpCopyProgress) {
      const [, copyFrom, copyBytes] = message.sftpCopyProgress;
      setCopyProgress(copyFrom, copyBytes);
    } else if (message.sftpRemoveDone) {
      applyRemoveDone(message.sftpRemoveDone);
    } else if (message.sftpSuggest) {
      const [suggestShell, suggestDir, suggestPrefix, names] =
        message.sftpSuggest;
      // Only the view the box is editing: another server's reply must never
      // complete this path (the panel can be rebound while a request is out).
      if (suggestShell === viewShellId) {
        applySuggestions(suggestDir, suggestPrefix, names);
      }
    } else if (message.error) {
      applyError(message.error);
    }
  }

  function applyListing(
    list: WsSftpEntry[],
    truncated: boolean,
    listPath: string,
  ) {
    entries = sortEntries(list);
    listTruncated = truncated;
    loading = false;
    focusIndex = -1;
    if (pendingList && pendingList.path === listPath) {
      resolvePendingList(list);
    }
  }

  function applyAck([savedShell, savedPath]: [number, string]) {
    if (!onUploadAck(savedShell, savedPath)) {
      const batch = moveCopyBatch;
      if (batch && batch.remaining.delete(savedPath)) {
        clearCopyProgress(savedPath);
        if (batch.remaining.size === 0) {
          moveCopyBatch = null;
          copyBytesByFrom = new Map();
          makeToast({
            kind: "success",
            message: t(
              $lang,
              batch.kind === "move"
                ? "file.toastPasteMoved"
                : "file.toastPasteCopied",
              { n: batch.total },
            ),
          });
        }
      }
      if (savedShell === viewShellId) {
        refresh();
      }
    }
  }

  function applyWriteAck([savedShell, savedPath, offset]: [
    number,
    string,
    number,
  ]) {
    onUploadAck(savedShell, savedPath, offset);
  }

  /** `sftpRemoveDone`: the batch delete's single summary reply.
   *
   *  Two halves, reported together: `removed` (paths that are gone) and
   *  `failures` (the first few failure lines) with `failed` being the real
   *  count. A partial delete is never silent — the old per-path `sftpOk`
   *  accounting showed *a* success toast as soon as the acks stopped coming,
   *  even when half the selection was still there. */
  function applyRemoveDone([shell, removed, failures, failed]: [
    number,
    string[],
    string[],
    number,
  ]) {
    const detail = failures.join("; ");
    const okCount = removed.length;
    if (failed === 0) {
      makeToast({
        kind: "success",
        message:
          okCount === 1
            ? t($lang, "file.toastDeleted", { name: basename(removed[0]) })
            : t($lang, "file.toastDeletedMany", { n: okCount }),
      });
    } else {
      const message =
        okCount === 0
          ? t($lang, "file.toastDeleteFailed", {
              n: failed,
              detail,
            })
          : t($lang, "file.toastDeletedPartial", {
              ok: okCount,
              failed,
              detail,
            });
      makeToast({ kind: "error", message });
    }
    if (shell === viewShellId) refresh();
  }

  function applyError(message: string) {
    resolvePendingList();
    // A connect failure caused by a changed host key: the text already names
    // both fingerprints, and re-trusting is the only way forward (已知坑 80).
    // The message carries the target identity, so the dialog never has to
    // guess which server is meant — and it replaces the toast, which would
    // only repeat the same text with no way out.
    const hostKey = hostKeyPromptFromMessage(message);
    if (hostKey) {
      hostKeyPrompt.set(hostKey);
    } else {
      makeToast({ kind: "error", message });
    }
    loading = false;
    onUploadError(message);
    if (message.startsWith("重命名失败") || message.startsWith("复制失败")) {
      moveCopyBatch = null;
      copyBytesByFrom = new Map();
    }
  }

  onMount(() => {
    refresh();
  });

  let hoverTimer: ReturnType<typeof setTimeout> | null = null;
  let hoverTarget: WsSftpEntry | null = null;
  /** Latest pointer position (clamped to the viewport). The delayed callback
   *  reads this rather than the `MouseEvent` that armed it: the pointer keeps
   *  moving inside the row while the delay runs (`mousemove` events are not
   *  stored anywhere else). */
  let hoverPoint = { x: 0, y: 0 };
  function trackHoverPoint(event: MouseEvent) {
    hoverPoint = {
      x: Math.min(event.clientX + 12, window.innerWidth - 260),
      y: event.clientY + 12,
    };
  }

  /** `mousemove` on a row.
   *
   *  The delay must be armed **once per row**: restarting the 500 ms timer on
   *  every `mousemove` means it never fires while the pointer moves inside the
   *  row (which is the normal way to reach it), so the tooltip never appeared
   *  at all. Only a change of row restarts it; within the same row the pending
   *  timer is left alone and just the coordinates are refreshed. */
  function showHover(event: MouseEvent, entry: WsSftpEntry) {
    trackHoverPoint(event);
    if (hoverEntry === entry) {
      hoverX = hoverPoint.x;
      hoverY = hoverPoint.y;
      return;
    }
    const sameRow = hoverTarget === entry;
    hoverTarget = entry;
    if (sameRow && hoverTimer !== null) return;
    if (hoverTimer) clearTimeout(hoverTimer);
    hoverTimer = setTimeout(() => {
      hoverTimer = null;
      if (hoverTarget !== entry) return; // the pointer left this row meanwhile
      hoverEntry = entry;
      hoverX = hoverPoint.x;
      hoverY = hoverPoint.y;
    }, TOOLTIP_DELAY_MS);
  }

  function hideHover() {
    hoverTarget = null;
    if (hoverTimer) {
      clearTimeout(hoverTimer);
      hoverTimer = null;
    }
    hoverEntry = null;
  }

  function onSidebarDragOver(event: DragEvent) {
    if (event.dataTransfer?.types?.includes("Files")) {
      event.preventDefault();
      event.dataTransfer.dropEffect = "copy";
    }
  }

  function onSidebarDrop(event: DragEvent) {
    if (event.dataTransfer?.files?.length) {
      event.preventDefault();
      const payload = readDropPayload(event.dataTransfer);
      void uploadDropped(payload, path);
    }
  }
</script>

<Sidebar resize={sidebarResize} {open} showHandle={open}>
  <!-- Path bar + refresh -->
  <div class="flex h-9 items-center gap-1 border-b border-zinc-800 px-3">
    <button
      class="shrink-0 text-zinc-400 transition-colors hover:text-zinc-200"
      onclick={refresh}
      title={t($lang, "file.titleRefresh")}
    >
      <RefreshCwIcon size="16" />
    </button>
    {#if editingPath}
      <!-- Path autocomplete (坑 111): the dropdown hangs under the input, which
           is why this wrapper is `relative`. Every row completes **into** the
           box (directories only, trailing slash kept) instead of navigating, so
           typing `/var/lo` can be finished to `/var/log/` in place. -->
      <div class="relative ml-1 min-w-0 flex-1">
        <!-- Same field treatment as the search box below (`bg-transparent`,
             no border, `text-xs text-zinc-300`, no padding trick): the path bar
             is an inline text field of the sidebar, not a boxed form control.
             Only the monospace face is kept — the path is read as code, and
             switching font when the box opens would shift the text under the
             caret. -->
        <input
          bind:this={pathInput}
          bind:value={pathDraft}
          class="min-w-0 w-full bg-transparent font-mono text-xs text-zinc-300 outline-none placeholder:text-zinc-600"
          role="combobox"
          aria-autocomplete="list"
          aria-expanded={suggestions.length > 0}
          aria-controls="fm-path-suggest"
          oninput={requestSuggestions}
          onkeydown={(event) => {
            if (event.key === "Escape") {
              event.preventDefault();
              event.stopPropagation();
              // Escape closes the dropdown first; a second one cancels editing.
              if (suggestions.length > 0) clearSuggestions();
              else editingPath = false;
              return;
            }
            if (suggestKeydown(event)) return;
            if (event.key === "Enter") {
              event.preventDefault();
              event.stopPropagation();
              if (suggestIndex >= 0 && suggestions[suggestIndex]) {
                applySuggestion(suggestions[suggestIndex]);
              } else {
                commitPath();
              }
            }
          }}
          onblur={() => {
            // A row click uses mousedown+preventDefault, so the input keeps
            // focus and this only fires for a real click elsewhere.
            commitPath();
          }}
        />
        {#if suggestions.length > 0}
          <!-- `tabindex="-1"` (not 0): focus stays in the input — the list is
               the combobox popup and is driven by Arrow/Enter there, so it must
               never take the caret. The a11y rule only asks that an interactive
               role be reachable, and the input's `aria-controls` points here.
               `onmousedown` keeps the click inside the popup from tearing it
               down through the input's blur-before-click.
               `no-scrollbar` (app.css): the list still scrolls with the wheel
               and ArrowDown, but a scrollbar would eat a third of the narrow
               sidebar's width and look like a second panel. -->
          <div
            id="fm-path-suggest"
            class="no-scrollbar absolute left-0 right-0 top-full z-30 mt-0.5 max-h-56 overflow-y-auto rounded-md border border-zinc-700 bg-zinc-900 py-1 shadow-xl"
            role="listbox"
            tabindex="-1"
            onmousedown={(event) => event.stopPropagation()}
          >
            {#each suggestions as name, idx (name)}
              <button
                type="button"
                role="option"
                data-suggest-idx={idx}
                aria-selected={idx === suggestIndex}
                class="flex w-full items-center gap-1.5 px-2 py-1 text-left font-mono text-xs transition-colors {idx ===
                suggestIndex
                  ? 'bg-indigo-600/50 text-zinc-100'
                  : 'text-zinc-300 hover:bg-zinc-800'}"
                onmousedown={(event) => {
                  // Keep the input focused: a blur would commit the path and
                  // tear the dropdown down before this click could apply.
                  event.preventDefault();
                  applySuggestion(name);
                }}
              >
                <FolderIcon size="12" class="shrink-0 text-amber-400" />
                <span class="truncate">{name}</span>
              </button>
            {/each}
          </div>
        {/if}
      </div>
    {:else}
      <button
        class="ml-1 flex-1 truncate text-left font-mono text-xs text-zinc-300 hover:text-zinc-100"
        onclick={startEditPath}
        title={t($lang, "file.titleEditPath")}
      >
        {path}
      </button>
    {/if}
  </div>

  {#if moveCopyBatch?.kind === "copy" && copyBytesTotal > 0}
    <div
      class="flex h-6 items-center gap-2 border-b border-indigo-900/40 bg-indigo-900/10 px-3 text-[11px] text-indigo-300"
    >
      <span>{t($lang, "file.copyProgressLabel")}</span>
      <span class="ml-auto font-mono">{formatSize(copyBytesTotal)}</span>
    </div>
  {/if}

  <!-- Search row -->
  <div class="flex h-8 items-center gap-1 border-b border-zinc-800 px-3">
    <SearchIcon size="13" class="shrink-0 text-zinc-500" />
    <input
      bind:value={searchQuery}
      class="min-w-0 flex-1 bg-transparent text-xs text-zinc-300 outline-none placeholder:text-zinc-600"
      placeholder={entries.length > MAX_FILE_ROWS
        ? t($lang, "file.searchN", { n: entries.length })
        : t($lang, "file.searchHint", {
            target:
              targetNames[viewShellId ?? -1] ?? t($lang, "file.currentSession"),
          })}
      onkeydown={(event) => {
        if (event.key === "Escape") {
          event.stopPropagation();
          searchQuery = "";
        }
      }}
    />
    {#if searchQuery}
      <button
        class="shrink-0 text-zinc-500 transition-colors hover:text-zinc-200"
        onclick={() => (searchQuery = "")}
        title={t($lang, "file.titleClearSearch")}
      >
        <XIcon size="12" />
      </button>
    {/if}
    <!-- Locate the current terminal's directory (IDE-style "reveal in
         explorer"): a target-in-crosshair glyph, right-most in the search row.
         Disabled when there is no terminal to ask or the replay has not settled
         (a stale shell id would ask a session that no longer exists). -->
    <button
      class="shrink-0 rounded p-1 text-zinc-500 transition-colors hover:bg-zinc-700/60 hover:text-zinc-200 disabled:cursor-not-allowed disabled:opacity-40"
      onclick={locateTerminalDir}
      disabled={!canLocate || !replaySettled}
      title={t($lang, "file.titleLocate")}
      aria-label={t($lang, "file.titleLocate")}
    >
      <LocateIcon
        size="13"
        class={locating ? "animate-spin text-indigo-300" : ""}
      />
    </button>
  </div>

  {#if listTruncated}
    <div
      class="border-b border-amber-900/40 bg-amber-900/20 px-3 py-1 text-[10px] text-amber-300"
      title={t($lang, "file.truncated")}
    >
      {t($lang, "file.truncated")}
    </div>
  {/if}

  <!-- File list -->
  <div
    class="fm-list no-scrollbar flex-1 overflow-y-auto outline-none transition-opacity duration-150"
    class:opacity-60={loading}
    bind:this={listEl}
    tabindex="0"
    role="listbox"
    aria-label={t($lang, "file.list")}
    onkeydown={onKeydown}
    onclick={onListClick}
    onmousedown={onMouseNav}
    onmouseup={onMouseNav}
    onauxclick={onMouseNav}
    ondragover={onSidebarDragOver}
    ondrop={onSidebarDrop}
    oncontextmenu={(event) => {
      ctxEntry = null;
      openCtxMenu(event);
    }}
  >
    {#if loading && entries.length === 0}
      <div class="flex items-center gap-2 px-3 py-2 text-xs text-zinc-500">
        <RefreshCwIcon size="12" class="animate-spin" />
        {t($lang, "file.loading")}
      </div>
    {/if}
    {#if path !== "/"}
      <div
        class="flex cursor-pointer select-none items-center gap-2 px-3 py-1.5 text-sm text-zinc-400 transition-colors hover:bg-zinc-800 {dropUpActive
          ? 'bg-indigo-600/40 shadow-[inset_3px_0_0_0_#818cf8]'
          : ''}"
        role="button"
        tabindex="-1"
        ondblclick={goUp}
        onkeydown={noop}
        use:droppable={{
          onDragOver: onUpRowDragOver,
          onDrop: onUpRowDrop,
          onDragLeave: onUpRowDragLeave,
        }}
        title={t($lang, "file.upDir")}
      >
        <FolderIcon size="16" class="shrink-0 text-amber-400" />
        <span class="flex-1 truncate font-mono">...</span>
      </div>
    {/if}

    {#each visibleEntries as entry, idx (entry.name)}
      {@const type = fileType(entry.name)}
      <div
        data-idx={idx}
        role="option"
        tabindex="-1"
        aria-selected={selected.has(entry.name)}
        draggable="true"
        class="group flex cursor-pointer select-none items-center gap-2 px-3 py-1.5 text-sm transition-colors {selected.has(
          entry.name,
        )
          ? 'bg-[#2A4371] text-zinc-100 shadow-[inset_3px_0_0_0_#60a5fa]'
          : 'text-zinc-300 hover:bg-zinc-800'} {dropTargetName === entry.name
          ? 'bg-sky-600/40 shadow-[inset_3px_0_0_0_#7dd3fc]'
          : ''}"
        onkeydown={noop}
        use:draggable={{
          key: entry.name,
          onStart: onEntryDragStart,
          onEnd: onEntryDragEnd,
        }}
        use:droppable={{
          onDragOver: (event) => onDropTargetDragOver(entry, event),
          onDrop: (event) => onDropTargetDrop(entry, event),
          onDragLeave: onDropTargetDragLeave,
        }}
        onclick={(event) => {
          if (event.ctrlKey || event.metaKey) toggleSelect(entry.name);
          else if (event.shiftKey) rangeSelect(entry.name);
          else selectOnly(entry.name);
        }}
        oncontextmenu={(event) => {
          event.preventDefault();
          event.stopPropagation();
          if (event.ctrlKey || event.metaKey) toggleSelect(entry.name);
          else if (event.shiftKey) rangeSelect(entry.name);
          else if (!isSelected(entry.name)) selectOnly(entry.name);
          ctxEntry = entry;
          openCtxMenu(event);
        }}
        ondblclick={() => {
          if (entry.isDir) enterDir(entry.name);
          else openEditor(entry);
        }}
        onmousemove={(e) => showHover(e, entry)}
        onmouseleave={hideHover}
      >
        {#if entry.isDir}
          <FolderIcon size="16" class="shrink-0 text-amber-400" />
        {:else}
          {@const Icon = type.icon}
          <Icon size="16" class={`shrink-0 ${type.color}`} />
        {/if}

        {#if renamingName === entry.name}
          <input
            bind:this={renameInput}
            bind:value={renameValue}
            class="flex-1 rounded border border-indigo-500 bg-zinc-900 px-1 py-0.5 text-sm text-zinc-100 outline-none"
            use:enterEscape={{
              onEnter: commitRename,
              onEscape: cancelRename,
              stopPropagation: true,
            }}
            onclick={(event) => event.stopPropagation()}
            onblur={commitRename}
          />
        {:else}
          <span
            class="min-w-0 flex-1 truncate"
            class:text-sky-300={entry.isLink}
          >
            {entry.name}
          </span>
        {/if}

        <span
          class="fm-mode w-16 shrink-0 ml-1.5 font-mono text-[10px] text-zinc-600"
        >
          {formatMode(entry.mode)}
        </span>

        <span class="fm-size w-20 shrink-0 text-right text-xs text-zinc-500">
          {entry.isDir ? "" : formatSize(entry.size)}
        </span>
      </div>
    {/each}
  </div>

  {#if hoverEntry}
    <FileTooltip entry={hoverEntry} x={hoverX} y={hoverY} />
  {/if}

  {#if ctxMenu}
    <ContextMenu
      x={ctxMenu.x}
      y={ctxMenu.y}
      selectedCount={selected.size}
      canPaste={!!clipboard && clipboard.paths.length > 0}
      pasteMove={clipboard?.mode === "cut"}
      pasteTargetName={ctxEntry?.isDir ? ctxEntry.name : null}
      onClose={closeCtxMenu}
      onAction={handleCtxAction}
    />
  {/if}

  <UploadPanel />
</Sidebar>

<input
  type="file"
  multiple
  class="hidden"
  bind:this={fileInput}
  onchange={handleFilesChange}
/>
<input
  type="file"
  multiple
  class="hidden"
  bind:this={folderInput}
  use:folderPicker
  onchange={handleFolderChange}
/>

<ConfirmDialog
  open={deleteTarget !== null}
  title={t($lang, "file.delTitle")}
  message={deleteTarget
    ? t($lang, "file.delMessage", { n: deleteTarget.length })
    : ""}
  danger
  confirmText={t($lang, "common.delete")}
  on:confirm={confirmDelete}
  on:cancel={() => (deleteTarget = null)}
/>

<PromptDialog
  open={promptDialog !== null}
  title={promptDialog?.title ?? ""}
  message={promptDialog?.kind === "dir"
    ? t($lang, "file.newDirMsg")
    : t($lang, "file.newFileMsg")}
  label={promptDialog?.kind === "dir"
    ? t($lang, "file.newDirLabel")
    : t($lang, "file.newFileLabel")}
  bind:value={promptValue}
  placeholder={promptDialog?.kind === "dir"
    ? t($lang, "file.newDirPh")
    : t($lang, "file.newFilePh")}
  confirmText={t($lang, "common.ok")}
  on:confirm={(event) => confirmPrompt(event.detail)}
  on:cancel={() => (promptDialog = null)}
/>

<ConfirmDialog
  open={overwriteDialog !== null}
  title={t($lang, "file.overwriteTitle")}
  message={overwriteMessage}
  middleText={t($lang, "file.skipBtn")}
  confirmText={t($lang, "file.overwriteBtn")}
  on:confirm={() => {
    if (overwriteDialog && clipboard) {
      doPaste(overwriteDialog.targetDir, clipboard.paths);
    }
    overwriteDialog = null;
  }}
  on:middle={() => {
    if (overwriteDialog && clipboard) {
      const skip = new Set(overwriteDialog.conflicts);
      doPaste(
        overwriteDialog.targetDir,
        clipboard.paths.filter((p) => !skip.has(p)),
      );
    }
    overwriteDialog = null;
  }}
  on:cancel={() => (overwriteDialog = null)}
/>

<svelte:window onclick={closeCtxMenu} />

<style lang="postcss">
  /* The list — not the <aside> — carries the container: `container-type`
     implies layout containment, which would make the sidebar the containing
     block for the viewport-fixed FileTooltip rendered as its sibling. */
  .fm-list {
    container-type: inline-size;
  }

  /* Rows drop their fixed columns in reverse priority order as the sidebar
     narrows, so the name — the only identifying column — always keeps room:
     mode goes first (near-constant, and the icon already tells dir from file;
     links are tinted), then size (still in the hover tooltip). Thresholds are
     the widths at which the name would otherwise fall under ~110px. */
  @container (max-width: 330px) {
    .fm-mode {
      display: none;
    }
  }

  @container (max-width: 250px) {
    .fm-size {
      display: none;
    }
  }
</style>
