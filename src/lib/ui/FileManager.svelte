<script lang="ts">
  import { createEventDispatcher, onDestroy, onMount, tick } from "svelte";
  import { cubicOut } from "svelte/easing";
  import { fly, slide } from "svelte/transition";
  import {
    ChevronsUpIcon,
    FileSearchIcon,
    FolderIcon,
    LocateIcon,
    RefreshCwIcon,
    SearchIcon,
    XIcon,
  } from "$lib/icons";

  import type {
    WsClient,
    WsServer,
    WsSftpEntry,
    WsSftpSearchHit,
  } from "$lib/protocol";
  import { makeToast } from "$lib/toast";
  import { navProgress } from "$lib/progress";
  import { extractSftpArchive } from "$lib/ops";
  import { hostKeyPrompt, hostKeyPromptFromMessage } from "$lib/hostkey";
  import { lang, t } from "$lib/i18n";
  import type { Srocket } from "$lib/srocket";
  import { formatMode, formatSize } from "$lib/format";
  import { joinPath, parentOf, basename } from "$lib/path";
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
  import { servers, serverTargetKey } from "$lib/connections";
  import { clearSftpView, writeSftpView } from "$lib/sftpView";
  import { sidebarResize } from "./dragResize";
  import { draggable, droppable } from "./dnd";
  import { enterEscape } from "./shortcuts";
  import { noop } from "./a11y";
  import ConfirmDialog from "./ConfirmDialog.svelte";
  import PromptDialog from "./PromptDialog.svelte";
  import ContextMenu from "./ContextMenu.svelte";
  import UploadPanel from "./UploadPanel.svelte";
  import FileTooltip from "./FileTooltip.svelte";
  import FilePathBar from "./FilePathBar.svelte";
  import type { FilePropsState } from "./FilePropsDialog.svelte";
  import type { CastFileInput } from "./CastPlayerDialog.svelte";
  import Sidebar from "./Sidebar.svelte";

  const dispatch = createEventDispatcher<{
    sshInDir: { dir: string; sid: number | null; key: string | null };
    openEditor: { path: string; sid: number; line?: number; tail?: boolean };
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
  let searchRegex = $state(false);
  let searchTrimmed = $derived(searchQuery.trim());
  let searchResult = $derived.by(
    (): { items: WsSftpEntry[]; invalid: boolean } => {
      if (!searchTrimmed) return { items: entries, invalid: false };
      if (searchRegex) {
        try {
          const re = new RegExp(searchTrimmed, "i");
          return {
            items: entries.filter((e) => re.test(e.name)),
            invalid: false,
          };
        } catch {
          return { items: [], invalid: true };
        }
      }
      const q = searchTrimmed.toLowerCase();
      return {
        items: entries.filter((e) => e.name.toLowerCase().includes(q)),
        invalid: false,
      };
    },
  );
  let filtered = $derived(searchResult.items);
  let searchRegexInvalid = $derived(searchResult.invalid);
  let visibleEntries = $derived(filtered.slice(0, MAX_FILE_ROWS));

  let pathBar: FilePathBar | undefined;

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
  let propsDialog = $state<FilePropsState | null>(null);
  let nextPropsReqId = 0;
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
  let knownStartupDirs = new Map<string, string>();
  let startupDirsInitialized = false;
  /** Keys whose configured startupDir / local home changed in this page: the
   *  next `browseShell` for them must jump to the server-reported initial path
   *  instead of reusing a cached directory. */
  let staleStartKeys = new Set<string>();
  let activeKey = $derived(
    shellId != null ? (shellServerKeys[shellId] ?? null) : null,
  );
  let prevActiveKey = $state<string | null>(null);
  let prevFollowOpen = $state(false);
  /** Target key of an explicit browse that is not "follow the active
   *  terminal" (e.g. a container opened from the monitor, whose host may be a
   *  different terminal). While the open announcement is in flight the
   *  follow-active effect must not dispatch `followActive` for the still
   *  active terminal and steal the pending open (已知坑 129). Cleared by
   *  `applyBrowse`. */
  let pinnedBrowseKey: string | null = null;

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
    pinnedBrowseKey = null;
    navDir = "fade";
    restoreScrollOnLoad = false;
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
      // Switching the active terminal cancels any pending explicit-browse pin:
      // following the newly active terminal takes over again.
      if (activeKey !== prevActiveKey) pinnedBrowseKey = null;
      prevActiveKey = activeKey;
      prevFollowOpen = open;
      if (
        open &&
        replaySettled &&
        activeKey !== null &&
        activeKey !== currentKey &&
        pinnedBrowseKey === null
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

  $effect(() => {
    const next = new Map<string, string>();
    next.set("local", ($servers.local.home ?? "").trim());
    for (const s of $servers.servers) {
      const k = serverTargetKey(s);
      const dir = (s.startupDir ?? "").trim();
      if (!next.has(k) || dir) next.set(k, dir);
    }
    if (startupDirsInitialized) {
      for (const [k, dir] of next) {
        const prev = knownStartupDirs.get(k);
        if (prev !== undefined && prev !== dir) {
          views.delete(k);
          staleStartKeys.add(k);
          if (currentKey === k) {
            clearSftpView();
          }
        }
      }
    }
    knownStartupDirs = next;
    startupDirsInitialized = true;
  });

  export function browseShell(
    sid: number,
    initialPath: string,
    key: string,
    explicit = true,
  ) {
    if (!explicit && key !== activeKey) {
      return;
    }
    const forceInitial = explicit || staleStartKeys.has(key);
    staleStartKeys.delete(key);
    if (currentKey === key && !forceInitial) {
      const changed = viewShellId !== sid;
      viewShellId = sid;
      if (changed) {
        entries = [];
        listTruncated = false;
      }
      refresh();
      return;
    }
    if (forceInitial) {
      const target = initialPath || "/";
      saveView();
      views.set(key, { sid, path: target });
      applyBrowse(key, sid, target);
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

  export function prepareBrowse(pinnedKey: string | null = null) {
    loading = true;
    listTruncated = false;
    entries = [];
    clearViewState();
    pinnedBrowseKey = pinnedKey;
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

  /** Direction of the latest directory transition ("in" = deeper/forward,
   *  "out" = parent/back, "fade" = jump/locate/server switch). */
  let navDir = $state<"in" | "out" | "fade">("fade");
  /** Incremented only when `applyListing` delivers a *different* shell/path
   *  than what is currently rendered, so in-place refreshes after rename/delete
   *  do not replay the slide animation or reset scroll position. */
  let listEpoch = $state(0);
  let renderedLocation = "";

  function refresh() {
    if (!srocket || viewShellId === null) return;
    loading = true;
    listTruncated = false;
    srocket.send({ sftpList: [viewShellId, path] });
  }

  const MAX_NAV_HISTORY = 200;
  const MAX_SCROLL_SNAPSHOTS = 100;

  /** Per-directory scroll snapshot (`serverKey:path` → `{ scrollTop, signature }`)
   *  saved when leaving a directory so returning to a parent restores the exact
   *  scroll position whenever its listing is unchanged. */
  let scrollSnapshots = new Map<
    string,
    { scrollTop: number; signature: string }
  >();
  let restoreScrollOnLoad = false;

  function listingSignature(list: WsSftpEntry[]): string {
    return list.map((e) => `${e.isDir ? "d" : "f"}:${e.name}`).join("\0");
  }

  function scrollSnapshotKey(dirPath: string): string {
    return `${currentKey ?? ""}:${dirPath}`;
  }

  function isAncestorDir(ancestor: string, descendant: string): boolean {
    if (ancestor === descendant) return false;
    if (ancestor === "/") return descendant.startsWith("/");
    return descendant.startsWith(`${ancestor}/`);
  }

  function saveScrollSnapshot() {
    if (!listEl || currentKey === null || searchQuery.trim() !== "") return;
    const key = scrollSnapshotKey(path);
    scrollSnapshots.delete(key);
    scrollSnapshots.set(key, {
      scrollTop: listEl.scrollTop,
      signature: listingSignature(entries),
    });
    if (scrollSnapshots.size > MAX_SCROLL_SNAPSHOTS) {
      const oldest = scrollSnapshots.keys().next().value;
      if (oldest !== undefined) scrollSnapshots.delete(oldest);
    }
  }

  function navigateTo(
    newPath: string,
    pushTo: "history" | "forward",
    dir: "in" | "out" | "fade" = "fade",
  ) {
    saveScrollSnapshot();
    restoreScrollOnLoad = dir === "out" || isAncestorDir(newPath, path);
    if (pushTo === "history") {
      history.push(path);
      if (history.length > MAX_NAV_HISTORY) history.shift();
    } else {
      forward.push(path);
      if (forward.length > MAX_NAV_HISTORY) forward.shift();
    }
    navDir = dir;
    path = newPath;
    clearViewState();
    refresh();
  }

  function enterDir(name: string) {
    navigateTo(join(path, name), "history", "in");
  }

  function goUp() {
    if (path === "/") return;
    navigateTo(parentOf(path), "history", "out");
  }

  function goBack() {
    if (history.length === 0) return;
    navigateTo(history.pop()!, "forward", "out");
  }

  function goForward() {
    if (forward.length === 0) return;
    navigateTo(forward.pop()!, "history", "in");
  }

  function onMouseNav(event: MouseEvent) {
    if (event.button !== 3 && event.button !== 4) return;
    event.preventDefault();
    if (event.type === "mousedown") {
      if (event.button === 3) goBack();
      else goForward();
    }
  }

  function sendSuggestRequest(dir: string, prefix: string) {
    if (!srocket || viewShellId === null) return;
    srocket.send({ sftpSuggest: [viewShellId, dir, prefix] });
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
  const SCROLL_TOP_THRESHOLD = 160;
  let showScrollTop = $state(false);

  function onListScroll() {
    showScrollTop = (listEl?.scrollTop ?? 0) > SCROLL_TOP_THRESHOLD;
  }

  function scrollToTop() {
    listEl?.scrollTo({ top: 0, behavior: "smooth" });
  }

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

  function beginMoveCopy(total: number, kind: "move" | "copy") {
    moveCopyBatch = { kind, total };
    copyBytesByFrom = new Map();
    pendingBatchProgress?.();
    pendingBatchProgress = navProgress.start();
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
    const pairs: [string, string][] = paths.map((from) => [
      from,
      join(targetDir, basename(from)),
    ]);
    beginMoveCopy(pairs.length, mode === "cut" ? "move" : "copy");
    if (mode === "cut") {
      srocket.send({ sftpRenameMany: [viewShellId, pairs] });
      clipboard = null;
    } else {
      srocket.send({ sftpCopyMany: [viewShellId, pairs] });
    }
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
    dispatch("sshInDir", {
      dir: target,
      sid: viewShellId,
      key: currentKey,
    });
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
      case "properties":
        openProperties();
        break;
      case "tail":
        openTail();
        break;
      case "grep":
        openGrep();
        break;
      case "playCast":
        void openPlayCast();
        break;
      case "extract":
        void extractSelected();
        break;
    }
  }

  const EXTRACT_EXTS = [
    ".tar.gz",
    ".tgz",
    ".tar.bz2",
    ".tbz2",
    ".tar.xz",
    ".txz",
    ".tar",
    ".zip",
    ".gz",
    ".7z",
    ".rar",
  ];

  let canExtractSelected = $derived.by(() => {
    if (selected.size !== 1) return false;
    const name = [...selected][0];
    const e = entries.find((x) => x.name === name);
    if (!e || e.isDir) return false;
    const lower = e.name.toLowerCase();
    return EXTRACT_EXTS.some((ext) => lower.endsWith(ext));
  });

  async function extractSelected() {
    if (viewShellId === null || !sessionName || selected.size !== 1) return;
    const name = [...selected][0];
    const e = entries.find((x) => x.name === name);
    if (!e || e.isDir) return;
    const done = navProgress.start();
    try {
      await extractSftpArchive({
        session: sessionName,
        sid: viewShellId,
        path: join(path, e.name),
      });
      makeToast({
        kind: "success",
        message: t($lang, "file.extractDone", { name: e.name }),
      });
      refresh();
    } catch (err) {
      makeToast({
        kind: "error",
        message: err instanceof Error ? err.message : String(err),
      });
    } finally {
      done();
    }
  }

  // ---- Built-in .cast playback from SFTP ---------------------------------
  const MAX_CAST_PREVIEW_BYTES = 16 * 1024 * 1024;
  let castPlayerInput = $state<CastFileInput | null>(null);

  let canPlayCastSelected = $derived.by(() => {
    if (selected.size !== 1) return false;
    const name = [...selected][0];
    const e = entries.find((x) => x.name === name);
    return Boolean(e && !e.isDir && e.name.toLowerCase().endsWith(".cast"));
  });

  async function openPlayCast() {
    if (viewShellId === null || !sessionName || selected.size !== 1) return;
    const name = [...selected][0];
    const e = entries.find((x) => x.name === name);
    if (!e || e.isDir) return;
    if (e.size > MAX_CAST_PREVIEW_BYTES) {
      makeToast({
        kind: "error",
        message: t($lang, "cast.tooLarge"),
      });
      return;
    }
    const targetPath = join(path, e.name);
    const url = `${sftpHttpPath(sessionName, viewShellId)}/download?path=${encodeURIComponent(
      targetPath,
    )}`;
    try {
      const res = await fetch(url, { credentials: "same-origin" });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const content = await res.text();
      castPlayerInput = { name: e.name, content };
    } catch (err) {
      makeToast({
        kind: "error",
        message: err instanceof Error ? err.message : String(err),
      });
    }
  }

  // ---- Server-side Find/Grep state --------------------------------------
  let grepReqSeq = 0;
  let grepDialog = $state<{
    reqId: number;
    sid: number;
    rootPath: string;
    loading: boolean;
    hits: WsSftpSearchHit[];
    truncated: boolean;
  } | null>(null);

  let canTailSelected = $derived.by(() => {
    if (selected.size !== 1) return false;
    const name = [...selected][0];
    const e = entries.find((x) => x.name === name);
    return Boolean(e && !e.isDir);
  });

  function openTail() {
    if (!srocket || viewShellId === null || selected.size !== 1) return;
    const name = [...selected][0];
    const e = entries.find((x) => x.name === name);
    if (!e || e.isDir) return;
    dispatch("openEditor", {
      path: join(path, e.name),
      sid: viewShellId,
      tail: true,
    });
  }

  function openGrep() {
    if (viewShellId === null) return;
    const root = ctxEntry && ctxEntry.isDir ? join(path, ctxEntry.name) : path;
    grepDialog = {
      reqId: 0,
      sid: viewShellId,
      rootPath: root,
      loading: false,
      hits: [],
      truncated: false,
    };
  }

  function runGrep(
    root: string,
    query: string,
    contentMode: boolean,
    regexMode: boolean,
  ) {
    if (!srocket || !grepDialog) return;
    const reqId = ++grepReqSeq;
    grepDialog = {
      ...grepDialog,
      reqId,
      rootPath: root,
      loading: true,
      hits: [],
      truncated: false,
    };
    srocket.send({
      sftpSearch: [grepDialog.sid, reqId, root, query, contentMode, regexMode],
    });
  }

  function handleChmod(targetPath: string, mode: number, recursive: boolean) {
    if (!srocket || viewShellId === null) return;
    srocket.send({ sftpChmod: [viewShellId, targetPath, mode, recursive] });
    makeToast({
      kind: "success",
      message: t($lang, "file.chmodApplied", {
        mode: mode.toString(8).padStart(3, "0"),
      }),
    });
  }

  function openProperties() {
    if (viewShellId === null) return;
    const selectedEntries = [...selected]
      .map((name) => entries.find((x) => x.name === name))
      .filter((e): e is WsSftpEntry => Boolean(e));

    // Single regular file: all metadata is already in the listing.
    if (selectedEntries.length === 1 && !selectedEntries[0].isDir) {
      propsDialog = {
        reqId: null,
        sid: viewShellId,
        location: path,
        entries: selectedEntries,
        loading: false,
        stats: null,
      };
      return;
    }

    // Multiple files with no directories: total size & count are known locally.
    if (selectedEntries.length > 1 && selectedEntries.every((e) => !e.isDir)) {
      const totalSize = selectedEntries.reduce((sum, e) => sum + e.size, 0);
      propsDialog = {
        reqId: null,
        sid: viewShellId,
        location: path,
        entries: selectedEntries,
        loading: false,
        stats: {
          totalSize,
          fileCount: selectedEntries.length,
          dirCount: 0,
          truncated: false,
          mode: 0,
        },
      };
      return;
    }

    // Single folder, current directory, or multi-select containing folders:
    // ask the server for recursive counts and total size.
    const reqId = ++nextPropsReqId;
    const targetPaths =
      selectedEntries.length === 0
        ? [path]
        : selectedEntries.map((e) => join(path, e.name));
    propsDialog = {
      reqId,
      sid: viewShellId,
      location: path,
      entries: selectedEntries,
      loading: Boolean(srocket),
      stats: null,
    };
    srocket?.send({ sftpProps: [viewShellId, reqId, targetPaths] });
  }

  // ---- Drag & drop move -------------------------------------------------
  let dragSourceNames = $state<string[]>([]);
  let dropTargetName = $state<string | null>(null);
  let dropUpActive = $state(false);
  let externalDragOver = $state(false);
  let externalDragDepth = 0;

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
    const pairs: [string, string][] = dragSourceNames.map((name) => [
      join(path, name),
      join(targetDir, name),
    ]);
    beginMoveCopy(pairs.length, "move");
    srocket.send({ sftpRenameMany: [viewShellId, pairs] });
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
    externalDragDepth = 0;
    externalDragOver = false;
    if (event?.dataTransfer?.files?.length) {
      const payload = readDropPayload(event.dataTransfer);
      void uploadDropped(payload, join(path, entry.name));
      return;
    }
    if (!entry.isDir || dragSourceNames.includes(entry.name)) return;
    moveInto(join(path, entry.name));
  }

  function onUpRowDrop(event?: DragEvent) {
    externalDragDepth = 0;
    externalDragOver = false;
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

  let pendingDeleteProgress: (() => void) | null = null;
  let pendingBatchProgress: (() => void) | null = null;

  function confirmDelete() {
    if (!deleteTarget || !srocket || viewShellId === null) return;
    const names = deleteTarget;
    pendingDeleteProgress?.();
    pendingDeleteProgress = navProgress.start();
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
    } else if (message.sftpBatchDone) {
      applyBatchDone(message.sftpBatchDone);
    } else if (message.sftpSuggest) {
      const [suggestShell, suggestDir, suggestPrefix, names] =
        message.sftpSuggest;
      // Only the view the box is editing: another server's reply must never
      // complete this path (the panel can be rebound while a request is out).
      if (suggestShell === viewShellId) {
        pathBar?.applySuggestions(suggestDir, suggestPrefix, names);
      }
    } else if (message.sftpProps) {
      const [propsShell, reqId, info] = message.sftpProps;
      if (
        propsDialog &&
        propsDialog.sid === propsShell &&
        propsDialog.reqId === reqId
      ) {
        propsDialog = { ...propsDialog, loading: false, stats: info };
      }
    } else if (message.sftpSearchResult) {
      const [searchShell, reqId, hits, truncated] = message.sftpSearchResult;
      if (
        grepDialog &&
        grepDialog.sid === searchShell &&
        grepDialog.reqId === reqId
      ) {
        grepDialog = {
          ...grepDialog,
          loading: false,
          hits,
          truncated,
        };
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
    const loc = `${viewShellId ?? -1}:${listPath}`;
    const moved = renderedLocation !== "" && renderedLocation !== loc;
    renderedLocation = loc;
    const sorted = sortEntries(list);
    entries = sorted;
    listTruncated = truncated;
    loading = false;
    focusIndex = -1;
    if (moved) {
      listEpoch += 1;
      const shouldRestore = restoreScrollOnLoad;
      restoreScrollOnLoad = false;
      const snap = shouldRestore
        ? scrollSnapshots.get(scrollSnapshotKey(listPath))
        : undefined;
      if (snap && snap.signature === listingSignature(sorted)) {
        // Restore after Svelte flushes the new rows into DOM; setting scrollTop
        // synchronously would clamp against the old (possibly shorter) child list.
        const targetTop = snap.scrollTop;
        const epoch = listEpoch;
        void tick().then(() => {
          if (listEl && listEpoch === epoch) {
            listEl.scrollTop = targetTop;
            showScrollTop = targetTop > SCROLL_TOP_THRESHOLD;
          }
        });
      } else if (listEl) {
        listEl.scrollTop = 0;
        showScrollTop = false;
      }
    } else {
      restoreScrollOnLoad = false;
    }
    if (pendingList && pendingList.path === listPath) {
      resolvePendingList(list);
    }
  }

  function applyAck([savedShell, savedPath]: [number, string]) {
    if (!onUploadAck(savedShell, savedPath)) {
      if (savedShell === viewShellId) {
        refresh();
      }
    }
  }

  /** `sftpBatchDone`: single summary reply for `sftpRenameMany` / `sftpCopyMany`
   *  (已知坑 123). Replaces per-item `sftpOk` fan-out so >8 items never hit
   *  `MAX_CONCURRENT_OPS`. */
  function applyBatchDone([shell, kind, succeeded, failures, failed]: [
    number,
    "move" | "copy",
    string[],
    string[],
    number,
  ]) {
    pendingBatchProgress?.();
    pendingBatchProgress = null;
    moveCopyBatch = null;
    copyBytesByFrom = new Map();
    const detail = failures.join("; ");
    const okCount = succeeded.length;
    if (failed === 0) {
      makeToast({
        kind: "success",
        message: t(
          $lang,
          kind === "move" ? "file.toastPasteMoved" : "file.toastPasteCopied",
          { n: okCount },
        ),
      });
    } else {
      const message =
        okCount === 0
          ? t(
              $lang,
              kind === "move" ? "file.toastMoveFailed" : "file.toastCopyFailed",
              { n: failed, detail },
            )
          : t(
              $lang,
              kind === "move"
                ? "file.toastMovePartial"
                : "file.toastCopyPartial",
              { ok: okCount, failed, detail },
            );
      makeToast({ kind: "error", message });
    }
    if (shell === viewShellId) refresh();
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
    pendingDeleteProgress?.();
    pendingDeleteProgress = null;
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
    if (message.startsWith("获取属性失败") && propsDialog?.loading) {
      propsDialog = { ...propsDialog, loading: false };
    }
    if (message.startsWith("搜索失败") && grepDialog?.loading) {
      grepDialog = { ...grepDialog, loading: false };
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

  onDestroy(() => {
    clearLocateTimer();
    hideHover();
    resolvePendingList();
  });

  function onSidebarDragEnter(event: DragEvent) {
    if (event.dataTransfer?.types?.includes("Files")) {
      event.preventDefault();
      externalDragDepth++;
      externalDragOver = true;
    }
  }

  function onSidebarDragOver(event: DragEvent) {
    if (event.dataTransfer?.types?.includes("Files")) {
      event.preventDefault();
      event.dataTransfer.dropEffect = "copy";
      externalDragOver = true;
    }
  }

  function onSidebarDragLeave() {
    if (externalDragDepth > 0) externalDragDepth--;
    if (externalDragDepth === 0) externalDragOver = false;
  }

  function onSidebarDrop(event: DragEvent) {
    externalDragDepth = 0;
    externalDragOver = false;
    if (event.dataTransfer?.files?.length) {
      event.preventDefault();
      const payload = readDropPayload(event.dataTransfer);
      void uploadDropped(payload, path);
    }
  }
</script>

<Sidebar resize={sidebarResize} {open} showHandle={open}>
  <!-- Path bar + refresh -->
  <FilePathBar
    bind:this={pathBar}
    {path}
    {loading}
    onRefresh={refresh}
    onNavigate={(target) => navigateTo(target, "history", "fade")}
    onRequestSuggest={sendSuggestRequest}
  />

  {#if moveCopyBatch?.kind === "copy" && copyBytesTotal > 0}
    <div
      class="flex h-6 items-center gap-2 border-b border-indigo-900/40 bg-indigo-900/10 px-3 text-[11px] text-indigo-300"
      transition:slide={{ duration: 150, easing: cubicOut }}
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
      class="min-w-0 flex-1 bg-transparent text-xs outline-none placeholder:text-zinc-600 {searchRegexInvalid
        ? 'text-red-400'
        : 'text-zinc-300'}"
      placeholder={entries.length > MAX_FILE_ROWS
        ? t($lang, "file.searchN", { n: entries.length })
        : t($lang, "file.searchHint", {
            target:
              targetNames[viewShellId ?? -1] ?? t($lang, "file.currentSession"),
          })}
      title={searchRegexInvalid
        ? t($lang, "file.searchRegexInvalid")
        : undefined}
      onkeydown={(event) => {
        if (event.key === "Escape") {
          event.stopPropagation();
          searchQuery = "";
        }
      }}
    />
    {#if searchQuery}
      <button
        type="button"
        class="shrink-0 text-zinc-500 transition-colors hover:text-zinc-200"
        onclick={() => (searchQuery = "")}
        title={t($lang, "file.titleClearSearch")}
      >
        <XIcon size="12" />
      </button>
    {/if}
    <button
      type="button"
      class="shrink-0 rounded px-1 py-0.5 font-mono text-[11px] leading-none transition-colors {searchRegexInvalid
        ? 'bg-red-900/60 text-red-200 ring-1 ring-red-500/60'
        : searchRegex
          ? 'bg-indigo-600 text-white'
          : 'text-zinc-500 hover:bg-zinc-700/60 hover:text-zinc-200'}"
      onclick={() => (searchRegex = !searchRegex)}
      aria-pressed={searchRegex}
      title={searchRegexInvalid
        ? t($lang, "file.searchRegexInvalid")
        : t($lang, "file.searchRegex")}
    >
      .*
    </button>
    <button
      type="button"
      class="shrink-0 rounded p-1 text-zinc-500 transition-colors hover:bg-zinc-700/60 hover:text-zinc-200 disabled:cursor-not-allowed disabled:opacity-40"
      onclick={() => {
        ctxEntry = null;
        openGrep();
      }}
      disabled={viewShellId === null}
      title={t($lang, "file.titleGrep")}
      aria-label={t($lang, "file.titleGrep")}
    >
      <FileSearchIcon size="13" />
    </button>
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
      transition:slide={{ duration: 150, easing: cubicOut }}
    >
      {t($lang, "file.truncated")}
    </div>
  {/if}

  <!-- File list -->
  <div class="relative flex min-h-0 flex-1 flex-col">
    <div
      class="fm-list relative flex-1 overflow-y-auto outline-none transition-opacity duration-150"
      class:opacity-60={loading}
      bind:this={listEl}
      tabindex="0"
      role="listbox"
      aria-label={t($lang, "file.list")}
      onscroll={onListScroll}
      onkeydown={onKeydown}
      onclick={onListClick}
      onmousedown={onMouseNav}
      onmouseup={onMouseNav}
      onauxclick={onMouseNav}
      ondragenter={onSidebarDragEnter}
      ondragover={onSidebarDragOver}
      ondragleave={onSidebarDragLeave}
      ondrop={onSidebarDrop}
      oncontextmenu={(event) => {
        ctxEntry = null;
        openCtxMenu(event);
      }}
    >
      {#if externalDragOver}
        <div class="pointer-events-none sticky top-0 z-20 h-0">
          <div
            class="mx-2 mt-1 rounded-md border-2 border-dashed border-indigo-400/80 bg-indigo-500/15 px-3 py-1.5 text-center text-xs text-indigo-200 backdrop-blur-sm"
            transition:fly={{ y: -6, duration: 140, easing: cubicOut }}
          >
            {t($lang, "file.titleUploadMenu")}
          </div>
        </div>
      {/if}
      {#if loading && entries.length === 0}
        <div class="flex items-center gap-2 px-3 py-2 text-xs text-zinc-500">
          <RefreshCwIcon size="12" class="animate-spin" />
          {t($lang, "file.loading")}
        </div>
      {/if}
      {#key listEpoch}
        <div class="fm-dir-{navDir}">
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
            {@const isDragged = dragSourceNames.includes(entry.name)}
            <div
              data-idx={idx}
              role="option"
              tabindex="-1"
              aria-selected={selected.has(entry.name)}
              draggable="true"
              class="group flex cursor-pointer select-none items-center gap-2 px-3 py-1.5 text-sm transition-all duration-150 {selected.has(
                entry.name,
              )
                ? 'bg-[#2A4371] text-zinc-100 shadow-[inset_3px_0_0_0_#60a5fa]'
                : 'text-zinc-300 hover:bg-zinc-800'} {dropTargetName ===
              entry.name
                ? 'bg-sky-600/40 shadow-[inset_3px_0_0_0_#7dd3fc]'
                : ''} {isDragged ? 'opacity-40' : ''}"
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

              {#if !entry.isDir}
                <span
                  class="fm-size shrink-0 whitespace-nowrap text-right text-xs tabular-nums text-zinc-500"
                >
                  {formatSize(entry.size)}
                </span>
              {/if}

              <span
                class="fm-mode w-16 shrink-0 text-right font-mono text-[10px] text-zinc-600"
              >
                {formatMode(entry.mode)}
              </span>
            </div>
          {/each}
        </div>
      {/key}
    </div>
    {#if showScrollTop}
      <button
        type="button"
        class="absolute bottom-3 right-3 z-20 flex h-7 w-7 items-center justify-center rounded-full border border-zinc-700/80 bg-zinc-900/90 text-zinc-300 shadow-lg backdrop-blur-sm transition-colors hover:border-zinc-500 hover:bg-zinc-800 hover:text-zinc-100"
        onclick={scrollToTop}
        title={t($lang, "file.scrollToTop")}
        aria-label={t($lang, "file.scrollToTop")}
        transition:fly={{ y: 8, duration: 140, easing: cubicOut }}
      >
        <ChevronsUpIcon size="15" />
      </button>
    {/if}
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
      canTail={canTailSelected}
      canPlayCast={canPlayCastSelected}
      canExtract={canExtractSelected}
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

{#if propsDialog !== null}
  {#await import("./FilePropsDialog.svelte") then { default: FilePropsDialog }}
    <FilePropsDialog
      state={propsDialog}
      onClose={() => (propsDialog = null)}
      onChmod={handleChmod}
    />
  {/await}
{/if}

{#if grepDialog !== null}
  {#await import("./FileSearchDialog.svelte") then { default: FileSearchDialog }}
    <FileSearchDialog
      open={true}
      rootPath={grepDialog.rootPath ?? path}
      loading={grepDialog.loading ?? false}
      hits={grepDialog.hits ?? []}
      truncated={grepDialog.truncated ?? false}
      onSearch={runGrep}
      onOpenHit={(hitPath, line) => {
        if (grepDialog) {
          dispatch("openEditor", {
            path: hitPath,
            sid: grepDialog.sid,
            line: line > 0 ? line : undefined,
          });
        }
      }}
      onClose={() => (grepDialog = null)}
    />
  {/await}
{/if}

{#if castPlayerInput !== null}
  {#await import("./CastPlayerDialog.svelte") then { default: CastPlayerDialog }}
    <CastPlayerDialog
      open={true}
      initialCast={castPlayerInput}
      onClose={() => (castPlayerInput = null)}
    />
  {/await}
{/if}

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

  @keyframes fm-dir-in {
    from {
      opacity: 0;
      transform: translateX(14px);
    }
    to {
      opacity: 1;
      transform: translateX(0);
    }
  }

  @keyframes fm-dir-out {
    from {
      opacity: 0;
      transform: translateX(-14px);
    }
    to {
      opacity: 1;
      transform: translateX(0);
    }
  }

  @keyframes fm-dir-fade {
    from {
      opacity: 0;
      transform: translateY(5px);
    }
    to {
      opacity: 1;
      transform: translateY(0);
    }
  }

  .fm-dir-in {
    animation: fm-dir-in 160ms cubic-bezier(0.16, 1, 0.3, 1);
  }

  .fm-dir-out {
    animation: fm-dir-out 160ms cubic-bezier(0.16, 1, 0.3, 1);
  }

  .fm-dir-fade {
    animation: fm-dir-fade 150ms cubic-bezier(0.16, 1, 0.3, 1);
  }
</style>
