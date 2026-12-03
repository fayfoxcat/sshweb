<script lang="ts">
  import { onDestroy, onMount, tick } from "svelte";
  import {
    FolderIcon,
    PlusIcon,
    ScrollTextIcon,
    ServerIcon,
    SettingsIcon,
  } from "$lib/icons";

  import { get } from "svelte/store";

  import { createLock } from "./lock";
  import { fetchAuthStatus } from "./auth";
  import type { WsClient, WsServer, WsServerConfig } from "./protocol";
  import {
    servers,
    serverIdForTarget,
    serverTargetKey,
    setServerSystem,
    toWsServerConfig,
  } from "./connections";
  import { settings } from "./settings";
  import { Srocket } from "./srocket";
  import { lang, t } from "./i18n";
  import { makeToast } from "./toast";
  import { basename } from "./path";
  import {
    AUTH_PROBE_THROTTLE_MS,
    MAX_TERMINALS,
    PANEL_STORAGE_KEY,
    SESSION_STORAGE_KEY,
  } from "./constants";
  import { createEditors, editorKey, loadEditorState } from "./session/editors";
  import { readSftpView } from "./sftpView";
  import { createSessionRuntime } from "./session/runtime";
  import { createLinkQuality, displayMs } from "./session/latency";
  import { createStatsPolling } from "./session/stats";
  import { clearSessionCommands, recordSessionCommand } from "./snippets";
  import { storageGet, storageSet } from "./storage";
  import { uuid } from "./uuid";
  import themes from "./ui/themes";
  import { createReorderDnd, droppable } from "./ui/dnd";
  import { collectDropFiles, startUpload, type DropPayload } from "./upload";
  import Tab from "./ui/Tab.svelte";
  import XTerm from "./ui/XTerm.svelte";
  import Editor from "./ui/Editor.svelte";
  import FileManager from "./ui/FileManager.svelte";
  import SnippetPanel from "./ui/SnippetPanel.svelte";
  import Servers from "./ui/Servers.svelte";
  import ServerStats from "./ui/ServerStats.svelte";
  import Settings from "./ui/Settings.svelte";

  /** One streaming UTF-8 decoder **per shell**.
   *
   *  A `chunks` payload is an arbitrary slice of the shell's byte stream, so a
   *  multi-byte character (Chinese, emoji) is routinely split across two
   *  chunks. Decoding each chunk on its own is a *non-streaming* decode: the
   *  incomplete tail becomes U+FFFD and the next chunk starts mid-character, so
   *  the terminal shows ``. `decode(bytes, { stream: true })` keeps the
   *  incomplete tail inside the decoder until the next chunk completes it.
   *
   *  Per shell, not shared: one shared streaming decoder would splice shell
   *  A's half-character into shell B's next chunk (both write into different
   *  terminals but the decoder state is global). 已知坑 85 is the same rule on
   *  the server side — a decoder must persist across reads. */
  const utf8Decoders = new Map<number, TextDecoder>();

  function decoderFor(shellId: number): TextDecoder {
    let decoder = utf8Decoders.get(shellId);
    if (!decoder) {
      decoder = new TextDecoder();
      utf8Decoders.set(shellId, decoder);
    }
    return decoder;
  }

  /** Flush a shell's decoder and forget it (shell closed / connection lost).
   *
   *  The flushed text is discarded on purpose: it is at most one incomplete
   *  character, and the terminal it belonged to is gone (or is about to be
   *  cleared by the disconnect handler). Dropping the decoder also guarantees
   *  the next stream on that id starts on a byte boundary instead of finishing
   *  a character from a previous session's bytes. */
  function releaseDecoder(shellId: number): void {
    const decoder = utf8Decoders.get(shellId);
    if (!decoder) return;
    // `decode()` with no argument flushes; the result is intentionally unused.
    decoder.decode();
    utf8Decoders.delete(shellId);
  }

  function releaseAllDecoders(): void {
    for (const shellId of [...utf8Decoders.keys()]) releaseDecoder(shellId);
  }

  let srocket = $state<Srocket<WsServer, WsClient> | null>(null);

  let sessionName = $state("");

  let connected = $state(false);
  let replaySettled = $state(false);
  let exitReason = $state<string | null>(null);
  let authProbeAt = $state(0);
  let authProbe: Promise<void> | null = null;
  let settingsOpen = $state(false);
  let openPanel = $state<"servers" | "files" | "snippets" | null>(
    storageGet<"servers" | "files" | "snippets" | null>(
      PANEL_STORAGE_KEY,
      null,
      (raw) => {
        const v = JSON.parse(raw) as string;
        return v === "servers" || v === "files" || v === "snippets" ? v : null;
      },
    ),
  );

  let serversOpen = $derived(openPanel === "servers");
  let fileManagerOpen = $derived(openPanel === "files");
  let snippetsOpen = $derived(openPanel === "snippets");

  $effect(() => {
    storageSet(PANEL_STORAGE_KEY, openPanel);
  });

  let fileManager: any;
  let snippetPanel: any;

  const writers: Record<number, (data: string) => void> = {};
  const locks: Record<number, any> = {};
  /** Terminal component refs, so the snippet panel can hand the keyboard back
   *  after typing a command in (`focusTerminal`). */
  const termRefs: Record<number, any> = {};
  /** Shells seen on the last `shells` snapshot, so the cleanup effect above can
   *  tell which ones were closed (a `$state` record would re-run it forever). */
  const recordedShells: Record<number, true> = {};

  /** Link-quality probe: browser↔server ping every second, graded together with
   *  the server's per-shell SSH round trip. Created before `rt` because the
   *  runtime's `onPong` / `onLatency` route straight into it. */
  const linkQuality = createLinkQuality();
  const link = linkQuality.store;

  const rt = createSessionRuntime({
    send: (msg) => srocket?.send(msg),
    toast: (kind, message) => makeToast({ kind, message }),
    onHello: (name) => {
      sessionName = name;
      exitReason = null;
    },
    onChunks: (shellId, chunks) => {
      // A late chunk can arrive after the shell left `shells` (closed, or a
      // reconnect replayed an empty list): its lock/writer were dropped by the
      // cleanup effect below. Re-create the lock only for a shell that is still
      // listed; otherwise drop the output — throwing here would abort
      // `rt.dispatch` for every following message.
      let lock = locks[shellId];
      if (!lock) {
        if (!shells.some(([sid]) => sid === shellId)) return;
        lock = locks[shellId] = createLock();
      }
      lock(async () => {
        await tick();
        // `tick` is what guarantees the terminal exists and bound its writer;
        // re-read it instead of trusting the state at call time.
        const write = writers[shellId];
        if (!write) return;
        // Streamed, not one-shot: a chunk boundary may fall inside a
        // multi-byte character (see `decoderFor`).
        const decoder = decoderFor(shellId);
        for (const data of chunks) {
          write(decoder.decode(data, { stream: true }));
        }
      });
    },
    onFileMessage: (message) => fileManager?.handleMessage(message),
    onCommandHistory: (sid, entries, notice) =>
      snippetPanel?.handleHistory(sid, entries, notice),
    onPwd: (shellId, path) => {
      const pending = pendingPwdUploads.get(shellId);
      // Always drop the pending payload: one reply per request, and a stale
      // payload would otherwise upload into whatever the *next* pwd reports.
      pendingPwdUploads.delete(shellId);
      if (!pending) return;
      if (!path) {
        // An empty reply means "directory unknown" (a remote shell whose
        // prompt was not parsed yet, or was never recognized — see the pwd
        // notes in §四). Silently dropping the files here made them vanish
        // with no explanation, so this reports the same failure the locate
        // button uses instead of doing nothing.
        makeToast({ kind: "info", message: t($lang, "file.toastLocatedFail") });
        return;
      }
      void uploadToTerminal(shellId, path, pending);
    },
    onPong: () => linkQuality.onPong(),
    onLatency: (shellId, ms) => linkQuality.onLatencyRemote(shellId, ms),
    onServerInfo: (shellId, info) => {
      // The server probes arch + distro on the connection the terminal just
      // opened. Bind it back to the saved row by `user@host:port` (the same key
      // the file-manager view uses) and let that persist it, so the list's
      // distro icon updates the moment a terminal connects (坑 109). A shell
      // created from an unsaved form has no row — nothing to update.
      const server = get(rt.state).shellServers[shellId];
      if (!server) return; // local shell: its row uses `/api/system`
      const id = serverIdForTarget(serverTargetKey(server));
      if (id) void setServerSystem(id, info).catch(() => {});
    },
    routeEditorData: (sid, path, data) => {
      const key = editorKey(sid, path);
      if (pendingReads.has(key) && openEditors.includes(key)) {
        editorRefs[key]?.loadFile(data);
        pendingReads.delete(key);
        return true;
      }
      return false;
    },
    routeEditorSave: (sid, path) => {
      const key = editorKey(sid, path);
      if (editorShellForKey(key) === sid && editorPathForKey(key) === path) {
        editorRefs[key]?.markSaved();
      }
    },
    openFileBrowser: (sid, cwd, key, explicit) =>
      fileManager?.browseShell(sid, cwd, key, explicit),
    onShellsListed: () => {
      for (const [shellId] of $rtState.shells) {
        locks[shellId] ??= createLock();
      }
    },
    onReplayComplete: async () => {
      await tick();
      restoreEditors();
      restoreSftpView();
      replaySettled = true;
    },
  });

  const rtState = rt.state;
  let shells = $derived($rtState.shells);
  let activeId = $derived($rtState.activeId);
  let baseTitles = $derived($rtState.baseTitles);
  let numbers = $derived($rtState.numbers);
  let shellServers = $derived($rtState.shellServers);
  let headlessShells = $derived($rtState.headlessShells);

  // ---- File editor (multi-tab) ------------------------------------------
  const editors = createEditors();
  const editorsActive = editors.active;
  let openEditors = $derived($editors.open);
  let editorPaths = $derived($editors.pathByKey);
  let editorShells = $derived($editors.shellByKey);
  let minimizedPaths = $derived($editors.minimized);
  let dirtyPaths = $derived($editors.dirty);
  let activeEditorPath = $derived($editorsActive);

  const editorRefs: Record<string, Editor> = {};
  const pendingReads: Set<string> = new Set();

  function editorShellForKey(key: string): number {
    return editorShells[key] ?? -1;
  }

  function editorPathForKey(key: string): string {
    return editorPaths[key] ?? "";
  }

  function sendRead(sid: number, path: string) {
    if (!srocket || sid < 0) return;
    pendingReads.add(editorKey(sid, path));
    srocket.send({ sftpRead: [sid, path] });
  }

  function openEditorByPath(filePath: string, sid: number) {
    if (!srocket) return;
    editors.open(filePath, sid);
    sendRead(sid, filePath);
  }

  function reloadEditor(key: string) {
    sendRead(editorShellForKey(key), editorPathForKey(key));
  }

  function activateEditor(key: string) {
    editors.activate(key);
  }

  function minimizeEditor(key: string) {
    editors.minimize(key);
  }

  function closeEditor(key: string) {
    editorRefs[key]?.markClosed();
    editors.close(key);
    delete editorRefs[key];
  }

  let editorsRestored = false;
  function restoreEditors() {
    if (editorsRestored) return;
    editorsRestored = true;
    const saved = loadEditorState();
    if (!saved || !srocket) return;
    for (const key of saved.open) {
      const path = saved.pathByKey[key] ?? "";
      const sid = saved.shellByKey[key] ?? activeId;
      if (sid < 0 || !path) continue;
      sendRead(sid, path);
    }
  }

  let viewRestored = false;
  function restoreSftpView() {
    if (viewRestored) return;
    viewRestored = true;
    const saved = readSftpView();
    if (!saved || !fileManager) return;
    const valid =
      shells.some(([sid]) => sid === saved.viewShellId) ||
      saved.viewShellId in $rtState.headlessShells;
    if (valid) {
      const server =
        $rtState.headlessShells[saved.viewShellId] ??
        $rtState.shellServers[saved.viewShellId] ??
        null;
      fileManager.applyRestoredView(
        saved.path,
        saved.viewShellId,
        serverTargetKey(server),
      );
    }
  }

  $effect(() => {
    if (connected && srocket && activeId >= 0) {
      rt.send({ setActive: activeId });
    }
  });

  const statsPolling = createStatsPolling();
  const statsByShellStore = statsPolling.byShell;

  let themeBg = $derived(themes[$settings.theme].background);

  /** Reactive inputs of the stats poller, read fresh on every tick so a tab
   *  switch or a reconnect mid-second is picked up without restarting the
   *  timer. Shared by the restart and the visibility hook. */
  const statsParams = {
    sessionName: () => sessionName,
    shellServers: () => shellServers,
    activeId: () => activeId,
    connected: () => connected,
  };

  function restartStats() {
    statsPolling.restart(statsParams);
  }

  function probeAuthAfterDisconnect() {
    const now = Date.now();
    if (authProbe || now - authProbeAt < AUTH_PROBE_THROTTLE_MS) return;
    authProbeAt = now;
    authProbe = fetchAuthStatus()
      .then(() => undefined)
      .catch(() => undefined)
      .finally(() => {
        authProbe = null;
      });
  }

  $effect(() => {
    restartStats();
  });

  $effect(() => {
    statsPolling.prune(shells.map(([sid]) => sid));
  });

  /** Keep the link-quality probe pointed at the active tab: its SSH hop is the
   *  one being graded. A tab with no server config (local shell) grades only
   *  the browser hop. */
  $effect(() => {
    linkQuality.setActiveShell(activeId >= 0 ? activeId : null);
  });

  /** Start/stop the browser-side probes with the socket, and republish
   *  `"down"` the moment it drops so the light cannot stay green while the
   *  connection is gone. */
  $effect(() => {
    const up = connected;
    if (up) {
      linkQuality.start(() => rt.send({ ping: performance.now() }));
    } else {
      linkQuality.stop();
    }
    linkQuality.setConnected(up);
  });

  /** Drop per-shell caches when a terminal is closed: its recorded commands
   *  (`snippets.ts`), its streaming decoder (`decoderFor`), its write
   *  lock/writer and its link-quality samples (`latency.ts::forget`) would
   *  otherwise leak for the lifetime of the page. The decoder is flushed (not
   *  just dropped) so a later shell reusing the id never inherits a
   *  half-decoded character. */
  $effect(() => {
    const open = new Set(shells.map(([sid]) => sid));
    for (const sid of Object.keys(recordedShells)) {
      if (!open.has(Number(sid))) {
        clearSessionCommands(Number(sid));
        releaseDecoder(Number(sid));
        linkQuality.forget(Number(sid));
        delete recordedShells[Number(sid)];
        delete termRefs[Number(sid)];
        // The bound writer closure keeps the (disposed) xterm alive, and the
        // lock only exists to serialize writes into that terminal. A chunk that
        // arrives for this sid afterwards is dropped by `onChunks`.
        delete writers[Number(sid)];
        delete locks[Number(sid)];
        // Requests that can no longer be answered: a drop-upload waiting for
        // the shell's `pwd`, and editor reads whose `sftpData` will never come.
        pendingPwdUploads.delete(Number(sid));
        for (const key of [...pendingReads]) {
          if (key.startsWith(`${sid}:`)) pendingReads.delete(key);
        }
      }
    }
    for (const sid of open) recordedShells[sid] = true;
  });

  /** Tab visibility changed: let both pollers resume/suspend (see
   *  `session/latency.ts` and `session/stats.ts`). Both skip their scheduled
   *  ticks in a hidden tab — a background tab's timers are throttled to ~1/min,
   *  so the samples would measure the browser's scheduling rather than the
   *  link or the server. */
  function onVisibilityChange() {
    linkQuality.onVisibilityChange();
    statsPolling.onVisibilityChange(statsParams);
  }

  /** Dot colour per link grade. Kept as plain CSS values (not Tailwind classes)
   *  because the grade is dynamic and the glow must match the fill exactly —
   *  `class:` variants per grade would need four pairs kept in sync. */
  const LINK_COLORS: Record<string, string> = {
    good: "rgb(16,185,129)", // emerald-500
    fair: "rgb(234,179,8)", // yellow-500
    poor: "rgb(249,115,22)", // orange-500
    bad: "rgb(239,68,68)", // red-500
    down: "rgb(239,68,68)", // red-500
  };

  function linkColor(quality: string): string {
    return LINK_COLORS[quality] ?? LINK_COLORS.good;
  }

  function linkGlow(quality: string): string {
    const c = LINK_COLORS[quality] ?? LINK_COLORS.good;
    return `0 0 9px 2px ${c.replace("rgb(", "rgba(").replace(")", ",0.55)")}`;
  }

  /** Hover text: the state plus the two hops that produced it, so the colour is
   *  explainable ("why is it orange?"). A hop with no measurement is shown as
   *  `--` rather than 0 — 0 ms would read as "perfect link".
   *
   *  The total is the **sum of the rounded parts**, not its own rounding of the
   *  unrounded sum: otherwise the tooltip can print `往返 34 ms · 浏览器 34 ms +
   *  SSH 1 ms`, and anyone checking the arithmetic concludes the light is
   *  broken. The grade still uses the unrounded values. */
  function linkTitle(): string {
    const state = $link;
    if (state.quality === "down") return t($lang, "session.disconnected");
    if (state.totalMs === null) return t($lang, "session.connected");
    const serverMs = state.serverMs === null ? null : displayMs(state.serverMs);
    // No SSH hop (local terminal): say so instead of printing "0 ms".
    const remoteMs = state.remoteMs === null ? null : displayMs(state.remoteMs);
    const total = (serverMs ?? 0) + (remoteMs ?? 0);
    const parts = [t($lang, "session.latencyTotal", { ms: total })];
    parts.push(
      t($lang, "session.latencyParts", {
        server: serverMs === null ? "--" : String(serverMs),
        remote: remoteMs === null ? "--" : String(remoteMs),
      }),
    );
    if (remoteMs === null && serverMs !== null) {
      parts.push(t($lang, "session.latencyLocal"));
    }
    return parts.join(" · ");
  }

  function tabTitle(shellId: number): string {
    const base = baseTitles[shellId] ?? t($lang, "session.tabDefault");
    const same = shells
      .filter(
        ([sid]) => (baseTitles[sid] ?? t($lang, "session.tabDefault")) === base,
      )
      .sort(([a], [b]) => a - b);
    if (same.length === 1) return base;
    const n = numbers[shellId];
    if (n) return `${base} ${n}`;
    const idx = same.findIndex(([sid]) => sid === shellId) + 1;
    return `${base} ${idx}`;
  }

  onMount(() => {
    let sessionKey = sessionStorage.getItem(SESSION_STORAGE_KEY);
    if (!sessionKey) {
      sessionKey = uuid();
      sessionStorage.setItem(SESSION_STORAGE_KEY, sessionKey);
    }
    // A background tab throttles timers to ~1/min, so its samples measure the
    // browser's scheduling, not the link — the probe skips them (see
    // `latency.ts`) until the tab is visible again.
    document.addEventListener("visibilitychange", onVisibilityChange);
    srocket = new Srocket<WsServer, WsClient>(`/api/s/${sessionKey}`, {
      onMessage(message) {
        rt.dispatch(message);
      },
      onConnect() {
        connected = true;
      },
      onDisconnect() {
        connected = false;
        replaySettled = false;
        probeAuthAfterDisconnect();
        // Every shell's stream is interrupted: flush and drop its decoder so
        // the next connection starts on a fresh byte boundary instead of
        // finishing a character that belongs to the old stream.
        releaseAllDecoders();
        for (const write of Object.values(writers)) {
          if (write) write("\x1b[2J\x1b[3J\x1b[H");
        }
        pendingReads.clear();
        statsPolling.stop();
      },
      onClose(event) {
        if (event.code === 4404) {
          exitReason = t($lang, "session.connFailed") + event.reason;
          // 4404/4500 end the session: no reconnect is attempted (see
          // `srocket.ts`), so the sockets' decoders will never be needed again.
          releaseAllDecoders();
        } else if (event.code === 4500) {
          exitReason = t($lang, "session.serverError") + event.reason;
          releaseAllDecoders();
        }
      },
    });
  });

  onDestroy(() => {
    srocket?.dispose();
    statsPolling.stop();
    linkQuality.stop();
    releaseAllDecoders();
    document.removeEventListener("visibilitychange", onVisibilityChange);
  });

  function guardLimit(): boolean {
    if (shells.length >= MAX_TERMINALS) {
      makeToast({
        kind: "error",
        message: t($lang, "session.limit", { n: MAX_TERMINALS }),
      });
      return true;
    }
    return false;
  }

  function createShell(
    name: string,
    server: WsServerConfig | null,
    cwd: string | null = null,
  ) {
    if (guardLimit()) return;
    let dir = cwd;
    if (dir === null && server) {
      const startupDir = (server.startupDir ?? "").trim();
      dir =
        startupDir === "" || startupDir === "~" || startupDir === "~/"
          ? null
          : startupDir;
    }
    rt.beginCreate(name, server, dir);
  }

  function openShellInDir(payload: { dir: string; sid: number | null }) {
    const sid = payload.sid ?? activeId;
    let server: WsServerConfig | null = null;
    if (sid >= 0) {
      server = $rtState.headlessShells[sid] ?? null;
      if (!server) server = $rtState.shellServers[sid] ?? null;
    }
    createShell(
      server ? server.name : t($lang, "session.tabDefault"),
      server,
      payload.dir,
    );
  }

  function createLocalTerminal() {
    createShell(t($lang, "session.tabDefault"), null);
  }

  function handleCreateFollowingActive() {
    const server = activeId >= 0 ? (shellServers[activeId] ?? null) : null;
    createShell(server ? server.name : t($lang, "session.tabDefault"), server);
  }

  let targetNames = $state<Record<number, string>>({});
  let shellServerKeys = $state<Record<number, string>>({});

  $effect(() => {
    const names: Record<number, string> = {};
    const keys: Record<number, string> = {};
    for (const [sid] of shells) {
      const server = shellServers[sid];
      names[sid] = server
        ? t($lang, "session.hostLabel", {
            user: server.username,
            host: server.host,
            name: server.name,
          })
        : t($lang, "session.localShell");
      keys[sid] = serverTargetKey(server ?? null);
    }
    for (const [sid, server] of Object.entries(headlessShells)) {
      names[Number(sid)] = t($lang, "session.hostLabel", {
        user: server.username,
        host: server.host,
        name: server.name,
      });
    }
    targetNames = names;
    shellServerKeys = keys;
  });

  async function connectSavedServer(serverId: string) {
    const server = $servers.servers.find((s) => s.id === serverId);
    if (!server) {
      makeToast({ kind: "error", message: t($lang, "session.serverNotFound") });
      return;
    }
    try {
      const config = toWsServerConfig(server);
      rt.setPendingOpen({ fromSid: activeId, server: config, fromList: true });
      rt.send({ sftpConnect: config });
    } catch (err) {
      console.error(err);
      makeToast({
        kind: "error",
        message: t($lang, "session.connFilesFailed"),
      });
    }
  }

  function toggleFileManager() {
    const opening = openPanel !== "files";
    if (opening) {
      fileManager?.prepareBrowse();
    }
    if (activeId >= 0 && connected && srocket) {
      rt.setPendingOpen({
        fromSid: activeId,
        server: shellServers[activeId] ?? null,
      });
      rt.send({ sftpOpen: activeId });
    }
    openPanel = openPanel === "files" ? null : "files";
  }

  function followActiveServer() {
    if (activeId < 0 || !connected || !srocket) return;
    fileManager?.prepareBrowse();
    rt.setPendingOpen({
      fromSid: activeId,
      server: shellServers[activeId] ?? null,
      follow: true,
    });
    rt.send({ sftpOpen: activeId });
  }

  function openSavedServerSftp(serverId: string) {
    fileManager?.prepareBrowse();
    connectSavedServer(serverId);
    openPanel = "files";
  }

  function openLocalSftp() {
    const local = shells.find(([sid]) => !shellServers[sid]);
    if (local) {
      rt.setPendingOpen({ fromSid: local[0], server: null });
      rt.send({ sftpOpen: local[0] });
    } else {
      rt.setPendingLocalSftp(true);
      createShell(t($lang, "session.tabDefault"), null);
    }
    fileManager?.prepareBrowse();
    openPanel = "files";
  }

  function handleClose(shellId: number) {
    rt.send({ close: shellId });
  }

  // ---- Tab drag-to-sort --------------------------------------------------
  const {
    source: tabsSource,
    over: tabsOver,
    start: tabsDragStart,
    end: tabsDragEnd,
    overTarget: tabsDragOver,
    leave: tabsDragLeave,
    drop: tabsDragDrop,
  } = createReorderDnd<number>();

  function onTabDrop(targetId: number) {
    const from = tabsDragDrop();
    if (from === null || from === targetId) return;
    const order = shells.map(([sid]) => sid);
    const fromIdx = order.indexOf(from);
    const toIdx = order.indexOf(targetId);
    if (fromIdx === -1 || toIdx === -1) return;
    order.splice(fromIdx, 1);
    order.splice(order.indexOf(targetId), 0, from);
    rt.send({ reorderShells: order });
  }

  function onStripDrop(event: DragEvent) {
    const from = get(tabsSource);
    if (from === null) return;
    const el = document.elementFromPoint(event.clientX, event.clientY);
    if (el?.closest?.("[role=tab]")) return;
    tabsDragDrop();
    const order = shells.map(([sid]) => sid);
    const fromIdx = order.indexOf(from);
    if (fromIdx === -1) return;
    order.splice(fromIdx, 1);
    order.push(from);
    rt.send({ reorderShells: order });
  }

  function handleInput(shellId: number, data: Uint8Array) {
    rt.send({ data: [shellId, data] });
  }

  function handleResize(shellId: number, rows: number, cols: number) {
    if (shellId !== activeId) return;
    rt.send({ resize: [shellId, { rows, cols }] });
  }

  // ---- Terminal drop-upload ----------------------------------------------
  const pendingPwdUploads = new Map<number, DropPayload>();

  async function uploadToTerminal(
    shellId: number,
    dir: string,
    payload: DropPayload,
  ) {
    const server = shellServers[shellId] ?? null;
    const targetName = server
      ? serverTargetKey(server)
      : t($lang, "session.localShell");
    const dropped = await collectDropFiles(payload);
    for (const { file, relPath } of dropped) {
      startUpload({
        file,
        destPath: `${dir}/${relPath}`,
        displayName: relPath,
        targetShell: shellId,
        targetName,
        socket: srocket!,
        onDone: () => {},
      });
    }
  }

  function handleTerminalDrop(shellId: number, payload: DropPayload) {
    if (
      !srocket ||
      (payload.entries.length === 0 && payload.files.length === 0)
    )
      return;
    pendingPwdUploads.set(shellId, payload);
    rt.send({ pwdRequest: shellId });
  }

  // ---- 「命令片段」 sidebar ----------------------------------------------
  /** Type saved text into the active terminal **without** a trailing Enter.
   *
   *  Multi-line commands are folded onto one line first: a `\r` would submit
   *  every earlier line immediately (the shell runs each line as it arrives),
   *  so the panel's promise — "type it in, do not run it" — can only be kept by
   *  turning the line breaks into spaces. `\r` itself is deliberately *not*
   *  sent, so the user reviews the command and presses Enter themselves. */
  function typeIntoTerminal(text: string) {
    if (activeId < 0) return;
    const single = text.replace(/\r\n?/g, "\n").replace(/\n+/g, " ");
    if (!single.trim()) return;
    rt.send({ data: [activeId, new TextEncoder().encode(single)] });
    // The click landed in the sidebar, so xterm lost focus: put the caret back
    // into the terminal, otherwise Enter (and any further typing) goes nowhere.
    termRefs[activeId]?.focus();
  }

  function toggleSnippetPanel() {
    openPanel = openPanel === "snippets" ? null : "snippets";
  }
</script>

<main class="flex h-screen flex-col overflow-hidden" style:background={themeBg}>
  <!-- Tab bar -->
  <header
    class="flex items-center gap-1 border-b border-zinc-800 bg-zinc-900 px-2 py-1.5"
  >
    <button
      class="rounded-md p-1.5 text-zinc-400 transition-colors hover:bg-zinc-800 hover:text-zinc-200"
      class:bg-zinc-800={serversOpen}
      class:text-zinc-200={serversOpen}
      onclick={() => {
        openPanel = openPanel === "servers" ? null : "servers";
      }}
      title={t($lang, "session.titleServers")}
    >
      <ServerIcon size="18" />
    </button>
    <button
      class="rounded-md p-1.5 text-zinc-400 transition-colors hover:bg-zinc-800 hover:text-zinc-200"
      class:bg-zinc-800={fileManagerOpen}
      class:text-zinc-200={fileManagerOpen}
      onclick={toggleFileManager}
      title={t($lang, "session.titleFiles")}
    >
      <FolderIcon size="18" />
    </button>
    <button
      class="rounded-md p-1.5 text-zinc-400 transition-colors hover:bg-zinc-800 hover:text-zinc-200"
      class:bg-zinc-800={snippetsOpen}
      class:text-zinc-200={snippetsOpen}
      onclick={toggleSnippetPanel}
      title={t($lang, "session.titleSnippets")}
    >
      <ScrollTextIcon size="18" />
    </button>
    <button
      class="rounded-md p-1.5 text-zinc-400 transition-colors hover:bg-zinc-800 hover:text-zinc-200"
      onclick={() => (settingsOpen = true)}
      title={t($lang, "session.titleSettings")}
    >
      <SettingsIcon size="18" />
    </button>

    <div class="mx-1 h-5 border-l border-zinc-800"></div>

    <div
      class="flex flex-1 items-center gap-1 overflow-x-auto no-scrollbar"
      role="tablist"
      aria-label={t($lang, "session.tabs")}
      use:droppable={{
        onDragOver: () => $tabsSource !== null,
        onDrop: onStripDrop,
        onDragLeave: () => {},
      }}
    >
      {#each shells as [shellId] (shellId)}
        <Tab
          variant="terminal"
          active={shellId === activeId}
          title={tabTitle(shellId)}
          closeTitle={t($lang, "session.titleCloseTab")}
          dragKey={String(shellId)}
          dragOver={$tabsOver === shellId}
          onTabDragStart={() => tabsDragStart(shellId)}
          onTabDragEnd={tabsDragEnd}
          onTabDragOver={() => tabsDragOver(shellId)}
          onTabDrop={(key) => onTabDrop(Number(key))}
          onTabDragLeave={tabsDragLeave}
          onActivate={() => rt.setActive(shellId)}
          onClose={() => handleClose(shellId)}
        >
          <span class="truncate">{tabTitle(shellId)}</span>
        </Tab>
      {/each}
      <button
        class="shrink-0 rounded-md p-1.5 text-zinc-400 transition-colors hover:bg-zinc-800 hover:text-zinc-200 disabled:opacity-50"
        onclick={handleCreateFollowingActive}
        disabled={!connected}
        title={t($lang, "session.titleNewTerminal")}
      >
        <PlusIcon size="18" />
      </button>
    </div>

    <div class="ml-auto flex shrink-0 items-center gap-2 pr-1">
      <ServerStats stats={$statsByShellStore[activeId] ?? null} />
      <!-- Connection light: green → yellow → orange → red by the round trip a
           keystroke actually travels (browser↔server + server↔SSH target), and
           red when the socket is down. See `session/latency.ts` for the
           thresholds and why the two hops are added. -->
      <div
        class="h-3.5 w-3.5 shrink-0 rounded-full ring-2 ring-black/40 transition-colors"
        style:background-color={linkColor($link.quality)}
        style:box-shadow={linkGlow($link.quality)}
        title={linkTitle()}
        aria-label={linkTitle()}
        data-quality={$link.quality}
      ></div>
    </div>
  </header>

  <Settings open={settingsOpen} on:close={() => (settingsOpen = false)} />

  <!-- Terminal area -->
  <div class="flex flex-1 overflow-hidden">
    {#if serversOpen}
      <Servers
        on:connect={(event) => {
          openPanel = null;
          const server = event.detail;
          createShell(server.name, server);
        }}
        on:openSftp={(event) => {
          openSavedServerSftp(event.detail);
        }}
        on:connectLocal={createLocalTerminal}
        on:openLocalSftp={openLocalSftp}
      />
    {/if}
    <!-- Always mounted: the saved snippets come from the store, and the history
         mode keeps its per-shell cache across open/close. -->
    <SnippetPanel
      bind:this={snippetPanel}
      {srocket}
      shellId={activeId >= 0 ? activeId : null}
      {connected}
      open={snippetsOpen}
      onTypeIn={typeIntoTerminal}
    />
    <!-- Always mounted so in-progress transfers keep working while hidden. -->
    <FileManager
      bind:this={fileManager}
      {srocket}
      {sessionName}
      shellId={activeId >= 0 ? activeId : null}
      {shellServerKeys}
      {targetNames}
      open={fileManagerOpen}
      {replaySettled}
      on:openEditor={(event) =>
        openEditorByPath(event.detail.path, event.detail.sid)}
      on:sshInDir={(event) => openShellInDir(event.detail)}
      on:locateActive={followActiveServer}
      on:followActive={followActiveServer}
    />
    <div class="relative flex-1 overflow-hidden">
      {#if exitReason !== null}
        <div
          class="absolute inset-0 flex items-center justify-center px-6 text-center text-red-400"
        >
          {exitReason}
        </div>
      {:else if shells.length === 0}
        <div
          class="absolute inset-0 flex flex-col items-center justify-center gap-4 text-zinc-400"
        >
          <p>{t($lang, "session.noTerminal")}</p>
          <button
            class="rounded-full bg-pink-700 px-6 py-2 font-medium text-white transition-colors hover:bg-pink-600 disabled:opacity-50"
            onclick={createLocalTerminal}
            disabled={!connected}
          >
            {t($lang, "session.newTerminal")}
          </button>
        </div>
      {:else}
        {#each shells as [shellId, winsize] (shellId)}
          <div
            class="absolute inset-0 p-3"
            style:background={themeBg}
            style:visibility={shellId === activeId ? "visible" : "hidden"}
          >
            <XTerm
              bind:this={termRefs[shellId]}
              rows={winsize.rows}
              cols={winsize.cols}
              active={shellId === activeId}
              bind:write={writers[shellId]}
              on:data={({ detail: data }) => handleInput(shellId, data)}
              on:resize={({ detail }) =>
                handleResize(shellId, detail.rows, detail.cols)}
              on:dropfiles={({ detail }) =>
                handleTerminalDrop(shellId, detail.payload)}
              on:submit={({ detail: command }) =>
                recordSessionCommand(shellId, command)}
            />
          </div>
        {/each}
      {/if}
    </div>
  </div>

  <!-- Editor tab bar -->
  {#if openEditors.length > 0}
    <div
      class="flex shrink-0 items-center gap-1 overflow-x-auto no-scrollbar border-t border-zinc-800 bg-zinc-900 px-2 py-1"
      role="tablist"
      aria-label={t($lang, "session.titleEditors")}
    >
      {#each openEditors as key (key)}
        {@const path = editorPathForKey(key)}
        {@const name = targetNames[editorShellForKey(key)] ?? ""}
        <Tab
          variant="editor"
          active={key === activeEditorPath}
          title={path}
          closeTitle={t($lang, "editor.closeDirtyTitle")}
          onActivate={() => activateEditor(key)}
          onClose={() => closeEditor(key)}
        >
          <span
            class="h-1 w-1 shrink-0 rounded-full"
            class:bg-amber-400={dirtyPaths.has(key)}
            class:bg-transparent={!dirtyPaths.has(key)}
          ></span>
          <span class="max-w-[110px] truncate">{basename(path)}</span>
          {#if name}
            <span
              class="shrink-0 max-w-[90px] truncate text-[9px] text-zinc-500"
              >{name}</span
            >
          {/if}
        </Tab>
      {/each}
    </div>
  {/if}

  <!-- Layered editors -->
  {#each openEditors as key, i (key)}
    {@const path = editorPathForKey(key)}
    {@const sid = editorShellForKey(key)}
    <Editor
      bind:this={editorRefs[key]}
      {srocket}
      shellId={sid >= 0 ? sid : null}
      filePath={path}
      active={!minimizedPaths.has(key)}
      zIndex={key === activeEditorPath ? 60 + openEditors.length : 60 + i}
      onMinimize={() => minimizeEditor(key)}
      onActivate={() => activateEditor(key)}
      onEditedChange={(dirty) => editors.markDirty(key, dirty)}
      onReload={() => reloadEditor(key)}
      onClose={() => closeEditor(key)}
    />
  {/each}
</main>
