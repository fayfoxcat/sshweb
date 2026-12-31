<script lang="ts">
  import { onDestroy, onMount, tick } from "svelte";
  import { flip } from "svelte/animate";
  import { cubicOut } from "svelte/easing";
  import {
    BoxIcon,
    Columns2Icon,
    FolderIcon,
    PlusIcon,
    RadioIcon,
    ScrollTextIcon,
    ServerIcon,
    SettingsIcon,
    ShieldAlertIcon,
    SquareIcon,
  } from "$lib/icons";

  import { get } from "svelte/store";

  import { createLock } from "./lock";
  import { fetchAuthStatus } from "./auth";
  import type {
    WsClient,
    WsContainerTarget,
    WsServer,
    WsServerConfig,
  } from "./protocol";
  import {
    servers,
    serverIdForTarget,
    serverTargetKey,
    setServerSystem,
    toWsServerConfig,
  } from "./connections";
  import { settings } from "./settings";
  import { withBase } from "./base";
  import { Srocket } from "./srocket";
  import { lang, t } from "./i18n";
  import { navProgress } from "./progress";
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
  import { createShellDecoders } from "./session/decoders";
  import { createSessionRuntime } from "./session/runtime";
  import {
    createLinkQuality,
    formatLinkTitle,
    linkColor,
    linkGlow,
  } from "./session/latency";
  import { createStatsPolling } from "./session/stats";
  import { clearSessionCommands, recordSessionCommand } from "./snippets";
  import { storageGet, storageSet } from "./storage";
  import { uuid } from "./uuid";
  import themes from "./ui/themes";
  import { applyPreviewOrder, createReorderDnd, droppable } from "./ui/dnd";
  import {
    abortAllUploads,
    abortUploadsForShell,
    collectDropFiles,
    startUpload,
    type DropPayload,
  } from "./upload";
  import Tab from "./ui/Tab.svelte";
  import XTerm from "./ui/XTerm.svelte";
  import FileManager from "./ui/FileManager.svelte";
  import Servers from "./ui/Servers.svelte";
  import ServerStats from "./ui/ServerStats.svelte";
  import ConfirmDialog from "./ui/ConfirmDialog.svelte";
  import type { TerminalShortcutAction } from "./shortcuts";

  const decoders = createShellDecoders();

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
  let snippetsMounted = $state(false);

  $effect(() => {
    if (snippetsOpen && !snippetsMounted) snippetsMounted = true;
  });

  $effect(() => {
    storageSet(PANEL_STORAGE_KEY, openPanel);
  });

  let fileManager: any;
  let snippetPanel = $state<any>(undefined);

  const writers: Record<number, (data: string) => void> = {};
  const locks: Record<number, any> = {};
  /** Terminal component refs, so the snippet panel can hand the keyboard back
   *  after typing a command in (`focusTerminal`). */
  const termRefs: Record<number, any> = {};
  /** Terminal pane wrapper elements for directional tab-switch animation. */
  const termPaneEls: Record<number, HTMLDivElement | undefined> = {};
  let lastAnimatedSid = -1;
  let lastAnimatedIdx = -1;

  $effect(() => {
    const sid = activeId;
    const idx = shells.findIndex(([id]) => id === sid);
    if (sid >= 0 && sid !== lastAnimatedSid) {
      const dir =
        lastAnimatedIdx >= 0 && idx >= 0 && idx < lastAnimatedIdx ? -1 : 1;
      const shouldAnimate = lastAnimatedSid >= 0;
      lastAnimatedSid = sid;
      lastAnimatedIdx = idx;
      if (shouldAnimate) {
        const el = termPaneEls[sid];
        if (el) {
          el.classList.remove("tab-slide-left", "tab-slide-right");
          void el.offsetWidth;
          el.classList.add(dir >= 0 ? "tab-slide-left" : "tab-slide-right");
        }
      }
    } else if (sid < 0) {
      lastAnimatedSid = -1;
      lastAnimatedIdx = -1;
    }
  });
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
        for (const data of chunks) {
          write(decoders.decode(shellId, data));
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
        finishReadProgress(key);
        return true;
      }
      return false;
    },
    routeEditorChunk: (sid, path, offset, total, data, done) => {
      const key = editorKey(sid, path);
      if (pendingReads.has(key) && openEditors.includes(key)) {
        editorRefs[key]?.loadFileChunk(offset, total, data, done);
        if (done) {
          pendingReads.delete(key);
          finishReadProgress(key);
        }
        return true;
      }
      return false;
    },
    routeEditorTail: (sid, reqId, path, data, fileSize, truncated) => {
      const key = editorKey(sid, path);
      if (pendingTailReqs.get(key) === reqId && openEditors.includes(key)) {
        pendingTailReqs.delete(key);
        finishReadProgress(key);
        editorRefs[key]?.loadTail(data, fileSize, truncated);
        return true;
      }
      return false;
    },
    routeEditorTailError: () => {
      for (const key of pendingTailReqs.keys()) {
        editorRefs[key]?.onTailError();
        finishReadProgress(key);
      }
      pendingTailReqs.clear();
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
  let containerLabels = $derived($rtState.containerLabels);
  let containerKeys = $derived($rtState.containerKeys);

  // ---- File editor (multi-tab) ------------------------------------------
  const editors = createEditors();
  const editorsActive = editors.active;
  let openEditors = $derived($editors.open);
  let editorPaths = $derived($editors.pathByKey);
  let editorShells = $derived($editors.shellByKey);
  let minimizedPaths = $derived($editors.minimized);
  let dirtyPaths = $derived($editors.dirty);
  let tailPaths = $derived($editors.tail);
  let activeEditorPath = $derived($editorsActive);

  const editorRefs: Record<string, any> = {};
  let EditorComponent = $state<any>(null);
  let editorLoadPromise: Promise<any> | null = null;

  function ensureEditorComponent(): Promise<any> {
    if (EditorComponent) return Promise.resolve(EditorComponent);
    if (!editorLoadPromise) {
      editorLoadPromise = import("./ui/Editor.svelte").then((m) => {
        EditorComponent = m.default;
        return m.default;
      });
    }
    return editorLoadPromise;
  }
  const pendingReads: Set<string> = new Set();
  const pendingTailReqs: Map<string, number> = new Map();
  let tailReqSeq = 0;

  function editorShellForKey(key: string): number {
    return editorShells[key] ?? -1;
  }

  function editorPathForKey(key: string): string {
    return editorPaths[key] ?? "";
  }

  const readProgressDone = new Map<string, () => void>();
  function startReadProgress(key: string) {
    finishReadProgress(key);
    readProgressDone.set(key, navProgress.start());
  }
  function finishReadProgress(key: string) {
    const done = readProgressDone.get(key);
    if (done) {
      readProgressDone.delete(key);
      done();
    }
  }

  function sendRead(sid: number, path: string) {
    if (!srocket || sid < 0) return;
    const key = editorKey(sid, path);
    pendingReads.add(key);
    startReadProgress(key);
    srocket.send({ sftpRead: [sid, path] });
  }

  function sendTail(sid: number, path: string, maxBytes: number) {
    if (!srocket || sid < 0) return;
    const reqId = ++tailReqSeq;
    const key = editorKey(sid, path);
    pendingTailReqs.set(key, reqId);
    startReadProgress(key);
    srocket.send({ sftpTail: [sid, reqId, path, maxBytes] });
  }

  function openEditorByPath(
    filePath: string,
    sid: number,
    line?: number,
    tail = false,
  ) {
    if (!srocket) return;
    const key = editorKey(sid, filePath);
    const alreadyOpen = openEditors.includes(key);
    if (tail) {
      editors.open(filePath, sid, true);
      void ensureEditorComponent().then(async () => {
        await tick();
        if (alreadyOpen) {
          editorRefs[key]?.enterTailMode();
        } else {
          sendTail(sid, filePath, 64 * 1024);
        }
      });
      return;
    }
    editors.open(filePath, sid);
    void ensureEditorComponent().then(async () => {
      await tick();
      if (!alreadyOpen) {
        sendRead(sid, filePath);
      }
      if (line && line > 0) {
        editorRefs[key]?.jumpToLine(line);
      }
    });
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
    pendingTailReqs.delete(key);
    editorRefs[key]?.markClosed();
    editors.close(key);
    delete editorRefs[key];
  }

  let editorsRestored = false;
  function restoreEditors() {
    if (editorsRestored) return;
    editorsRestored = true;
    const saved = loadEditorState();
    if (!saved || !srocket || saved.open.length === 0) return;
    void ensureEditorComponent().then(async () => {
      await tick();
      for (const key of saved.open) {
        const path = saved.pathByKey[key] ?? "";
        const sid = saved.shellByKey[key] ?? activeId;
        if (sid < 0 || !path) continue;
        if (saved.tail.has(key)) {
          sendTail(sid, path, 64 * 1024);
        } else {
          sendRead(sid, path);
        }
      }
    });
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
      const closedSid = Number(sid);
      if (!open.has(closedSid)) {
        clearSessionCommands(closedSid);
        snippetPanel?.forgetShell(closedSid);
        abortUploadsForShell(closedSid);
        decoders.release(closedSid);
        linkQuality.forget(closedSid);
        delete recordedShells[closedSid];
        delete termRefs[closedSid];
        delete termPaneEls[closedSid];
        // The bound writer closure keeps the (disposed) xterm alive, and the
        // lock only exists to serialize writes into that terminal. A chunk that
        // arrives for this sid afterwards is dropped by `onChunks`.
        delete writers[closedSid];
        delete locks[closedSid];
        // Requests that can no longer be answered: a drop-upload waiting for
        // the shell's `pwd`, and editor reads whose `sftpData` will never come.
        pendingPwdUploads.delete(closedSid);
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

  function linkTitle(): string {
    return formatLinkTitle($link, (key, vars) => t($lang, key, vars));
  }

  function localTabBase(): string {
    return $servers.local.name.trim() || t($lang, "session.tabDefault");
  }

  function localTargetName(): string {
    return $servers.local.name.trim() || t($lang, "session.localShell");
  }

  function shellBaseTitle(shellId: number): string {
    if (!shellServers[shellId]) return localTabBase();
    return baseTitles[shellId] ?? t($lang, "session.tabDefault");
  }

  function tabTitle(shellId: number): string {
    const base = shellBaseTitle(shellId);
    const same = shells
      .filter(([sid]) => shellBaseTitle(sid) === base)
      .sort(([a], [b]) => a - b);
    if (same.length === 1) return base;
    const n = numbers[shellId];
    if (n) return `${base} ${n}`;
    const idx = same.findIndex(([sid]) => sid === shellId) + 1;
    return `${base} ${idx}`;
  }

  onMount(() => {
    let sessionKey = sessionStorage.getItem(SESSION_STORAGE_KEY);
    if (!sessionKey || !/^[A-Za-z0-9_-]{8,128}$/.test(sessionKey)) {
      sessionKey = uuid();
      sessionStorage.setItem(SESSION_STORAGE_KEY, sessionKey);
    }
    // A background tab throttles timers to ~1/min, so its samples measure the
    // browser's scheduling, not the link — the probe skips them (see
    // `latency.ts`) until the tab is visible again.
    document.addEventListener("visibilitychange", onVisibilityChange);
    srocket = new Srocket<WsServer, WsClient>(
      // `Srocket` turns a leading `/` into `ws(s)://<host><path>`, so the mount
      // prefix has to be part of the path (已知坑 125).
      withBase(`/api/s/${encodeURIComponent(sessionKey)}`),
      {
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
          decoders.releaseAll();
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
            decoders.releaseAll();
          } else if (event.code === 4500) {
            exitReason = t($lang, "session.serverError") + event.reason;
            decoders.releaseAll();
          }
        },
      },
    );
  });

  onDestroy(() => {
    abortAllUploads();
    srocket?.dispose();
    statsPolling.stop();
    linkQuality.stop();
    decoders.releaseAll();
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

  function openShellInDir(payload: {
    dir: string;
    sid: number | null;
    key: string | null;
  }) {
    const sid = payload.sid ?? activeId;
    if (sid >= 0 && payload.key?.startsWith("container:")) {
      if (guardLimit() || !connected || !srocket) return;
      const hostServer =
        $rtState.headlessShells[sid] ?? $rtState.shellServers[sid] ?? null;
      const label =
        targetNames[sid] ||
        containerLabels[sid] ||
        payload.key.split(":").pop() ||
        "container";
      rt.beginCreateContainerInDir(
        sid,
        hostServer,
        label,
        payload.key,
        payload.dir,
      );
      return;
    }
    let server: WsServerConfig | null = null;
    if (sid >= 0) {
      server = $rtState.headlessShells[sid] ?? null;
      if (!server) server = $rtState.shellServers[sid] ?? null;
    }
    createShell(server ? server.name : localTabBase(), server, payload.dir);
  }

  function createLocalTerminal() {
    createShell(localTabBase(), null);
  }

  function handleCreateFollowingActive() {
    const server = activeId >= 0 ? (shellServers[activeId] ?? null) : null;
    createShell(server ? server.name : localTabBase(), server);
  }

  let targetNames = $state<Record<number, string>>({});
  let shellServerKeys = $state<Record<number, string>>({});

  $effect(() => {
    const names: Record<number, string> = {};
    const keys: Record<number, string> = {};
    const localName = localTargetName();
    for (const [sid] of shells) {
      const server = shellServers[sid];
      names[sid] =
        containerLabels[sid] ??
        (server
          ? t($lang, "session.hostLabel", {
              user: server.username,
              host: server.host,
              name: server.name,
            })
          : localName);
      keys[sid] = containerKeys[sid] ?? serverTargetKey(server ?? null);
    }
    for (const [sid, server] of Object.entries(headlessShells)) {
      const id = Number(sid);
      names[id] =
        containerLabels[id] ??
        t($lang, "session.hostLabel", {
          user: server.username,
          host: server.host,
          name: server.name,
        });
    }
    for (const [sid, label] of Object.entries(containerLabels)) {
      const id = Number(sid);
      if (!names[id]) names[id] = label;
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
        targetKey: containerKeys[activeId],
        displayName: containerLabels[activeId],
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
      targetKey: containerKeys[activeId],
      displayName: containerLabels[activeId],
      follow: true,
    });
    rt.send({ sftpOpen: activeId });
  }

  function containerKeyFor(ctr: WsContainerTarget): string {
    const hostServer = activeId >= 0 ? (shellServers[activeId] ?? null) : null;
    return `container:${serverTargetKey(hostServer)}:${ctr.runtime}:${ctr.id}`;
  }

  function openContainerTerminal(ctr: WsContainerTarget) {
    if (guardLimit() || !connected || !srocket) return;
    const hostSid = activeId >= 0 ? activeId : null;
    const hostServer = activeId >= 0 ? (shellServers[activeId] ?? null) : null;
    const label = `🐳 ${ctr.name || ctr.id}`;
    rt.beginCreateContainer(
      hostSid,
      hostServer,
      ctr,
      label,
      containerKeyFor(ctr),
    );
    monitorOpen = false;
  }

  function openContainerSftp(ctr: WsContainerTarget) {
    if (!connected || !srocket) return;
    const hostSid = activeId >= 0 ? activeId : null;
    const hostServer = activeId >= 0 ? (shellServers[activeId] ?? null) : null;
    const displayName = `🐳 ${ctr.name || ctr.id}`;
    const targetKey = containerKeyFor(ctr);
    // Pin the container target so the follow-active effect (which would
    // otherwise dispatch `sftpOpen` for the still-active terminal when the
    // panel opens) cannot overwrite this pending container open.
    fileManager?.prepareBrowse(targetKey);
    rt.setPendingOpen({
      fromSid: activeId,
      server: hostServer,
      fromList: true,
      targetKey,
      displayName,
    });
    rt.send({ containerSftpOpen: [hostSid, ctr] });
    openPanel = "files";
    monitorOpen = false;
  }

  function openSavedServerSftp(serverId: string) {
    const server = $servers.servers.find((s) => s.id === serverId);
    const targetKey = server ? serverTargetKey(toWsServerConfig(server)) : null;
    // Pin the target key so opening a closed file panel does not let
    // follow-active steal the pending SFTP open (已知坑 129).
    fileManager?.prepareBrowse(targetKey);
    connectSavedServer(serverId);
    openPanel = "files";
  }

  function openLocalSftp() {
    const local = shells.find(([sid]) => !shellServers[sid]);
    if (local) {
      rt.setPendingOpen({ fromSid: local[0], server: null, fromList: true });
      rt.send({ sftpOpen: local[0] });
    } else {
      rt.setPendingLocalSftp(true);
      createShell(localTabBase(), null);
    }
    fileManager?.prepareBrowse("local");
    openPanel = "files";
  }

  function handleClose(shellId: number) {
    rt.send({ close: shellId });
  }

  // ---- Tab drag-to-sort (live FLIP preview) ------------------------------
  const {
    source: tabsSource,
    over: tabsOver,
    preview: tabsPreview,
    start: tabsDragStart,
    end: tabsDragEnd,
    overTarget: tabsDragOver,
    moveToEnd: tabsMoveToEnd,
    leave: tabsDragLeave,
    drop: tabsDragDrop,
  } = createReorderDnd<number>("x");

  let displayShells = $derived(
    applyPreviewOrder(shells, ([sid]) => sid, $tabsPreview),
  );

  function commitTabOrder() {
    const result = tabsDragDrop();
    if (!result) return;
    rt.reorderShells(result.order);
  }

  function onStripDragOver(event: DragEvent): boolean {
    if ($tabsSource === null) return false;
    const el = document.elementFromPoint(event.clientX, event.clientY);
    if (!el?.closest?.("[role=tab]")) {
      tabsMoveToEnd();
    }
    return true;
  }

  // ---- Editor tab drag-to-sort (live FLIP preview) -----------------------
  const {
    source: editorTabsSource,
    over: editorTabsOver,
    preview: editorTabsPreview,
    start: editorTabsDragStart,
    end: editorTabsDragEnd,
    overTarget: editorTabsDragOver,
    moveToEnd: editorTabsMoveToEnd,
    leave: editorTabsDragLeave,
    drop: editorTabsDragDrop,
  } = createReorderDnd<string>("x");

  let displayEditors = $derived(
    applyPreviewOrder(openEditors, (key) => key, $editorTabsPreview),
  );

  function commitEditorTabOrder() {
    const result = editorTabsDragDrop();
    if (!result) return;
    editors.reorder(result.order);
  }

  function onEditorStripDragOver(event: DragEvent): boolean {
    if ($editorTabsSource === null) return false;
    const el = document.elementFromPoint(event.clientX, event.clientY);
    if (!el?.closest?.("[role=tab]")) {
      editorTabsMoveToEnd();
    }
    return true;
  }

  function handleInput(shellId: number, data: Uint8Array) {
    rt.send({ data: [shellId, data] });
    if (broadcastMode && broadcastTargets.has(shellId)) {
      const openIds = new Set(shells.map(([sid]) => sid));
      for (const targetSid of broadcastTargets) {
        if (targetSid !== shellId && openIds.has(targetSid)) {
          rt.send({ data: [targetSid, data] });
        }
      }
    }
  }

  function handleResize(shellId: number, rows: number, cols: number) {
    if (shellId !== activeId && shellId !== effectiveSplitId) return;
    rt.send({ resize: [shellId, { rows, cols }] });
  }

  // ---- Split pane, Broadcast input, Recording, Danger guard, Monitor ----
  let splitShellId = $state<number | null>(null);
  let splitDropSide = $state<"left" | "right" | null>(null);
  let monitorOpen = $state(false);
  let broadcastMode = $state(false);
  let broadcastTargets = $state<Set<number>>(new Set());
  let recordingShells = $state<Record<number, boolean>>({});
  let dangerPrompt = $state<{
    sid: number;
    command: string;
    pattern: string;
  } | null>(null);

  let effectiveSplitId = $derived.by(() => {
    if (splitShellId === null) return null;
    if (splitShellId === activeId) return null;
    return shells.some(([sid]) => sid === splitShellId) ? splitShellId : null;
  });

  function refitVisibleTerminals(rightSid: number | null) {
    requestAnimationFrame(() => {
      termRefs[activeId]?.refit();
      if (rightSid !== null) termRefs[rightSid]?.refit();
    });
  }

  function toggleSplitPane() {
    if (effectiveSplitId !== null) {
      splitShellId = null;
      refitVisibleTerminals(null);
      return;
    }
    const other = shells.find(([sid]) => sid !== activeId);
    if (!other) {
      makeToast({ kind: "info", message: t($lang, "session.splitNeedTwo") });
      return;
    }
    splitShellId = other[0];
    refitVisibleTerminals(other[0]);
  }

  /** Dragging a terminal tab into the terminal viewport drops it into left/right split. */
  function onTermAreaDragOver(event: DragEvent) {
    if ($tabsSource === null || shells.length < 2) return;
    if (event.dataTransfer?.types?.includes("Files")) return;
    event.preventDefault();
    if (event.dataTransfer) event.dataTransfer.dropEffect = "move";
    const el = event.currentTarget as HTMLElement;
    const rect = el.getBoundingClientRect();
    splitDropSide =
      event.clientX - rect.left < rect.width / 2 ? "left" : "right";
  }

  function onTermAreaDragLeave(event: DragEvent) {
    const el = event.currentTarget as HTMLElement;
    const related = event.relatedTarget as Node | null;
    if (related && el.contains(related)) return;
    splitDropSide = null;
  }

  function onTermAreaDrop(event: DragEvent) {
    const dragged = $tabsSource;
    const side = splitDropSide;
    splitDropSide = null;
    if (dragged === null || !side || shells.length < 2) return;
    if (event.dataTransfer?.types?.includes("Files")) return;
    event.preventDefault();
    event.stopPropagation();
    tabsDragEnd();

    if (side === "right") {
      if (dragged !== activeId) {
        splitShellId = dragged;
        refitVisibleTerminals(dragged);
      } else {
        const other = shells.find(([sid]) => sid !== dragged);
        if (other) {
          rt.setActive(other[0]);
          splitShellId = dragged;
          refitVisibleTerminals(dragged);
        }
      }
    } else {
      if (dragged !== activeId) {
        const prevActive = activeId;
        rt.setActive(dragged);
        splitShellId = prevActive >= 0 ? prevActive : null;
        refitVisibleTerminals(splitShellId);
      } else if (effectiveSplitId === null) {
        const other = shells.find(([sid]) => sid !== dragged);
        if (other) {
          splitShellId = other[0];
          refitVisibleTerminals(other[0]);
        }
      }
    }
  }

  function toggleBroadcastMode() {
    broadcastMode = !broadcastMode;
    if (broadcastMode) {
      broadcastTargets = new Set(shells.map(([sid]) => sid));
    }
  }

  function toggleBroadcastTarget(sid: number) {
    const next = new Set(broadcastTargets);
    if (next.has(sid)) next.delete(sid);
    else next.add(sid);
    broadcastTargets = next;
  }

  function shellEnv(sid: number): string {
    const cfg = shellServers[sid];
    if (!cfg) return "";
    if (cfg.env) return cfg.env;
    const key = serverTargetKey(cfg);
    const saved = $servers.servers.find((s) => serverTargetKey(s) === key);
    return saved?.env ?? "";
  }

  let activeIsProd = $derived(activeId >= 0 && shellEnv(activeId) === "prod");
  let activeRecording = $derived(
    activeId >= 0 && Boolean(recordingShells[activeId]),
  );

  function toggleShellRecording(sid: number) {
    if (sid < 0) return;
    const started = termRefs[sid]?.toggleRecording();
    if (started !== undefined) {
      makeToast({
        kind: started ? "info" : "success",
        message: started
          ? t($lang, "session.castStarted")
          : t($lang, "session.castSaved"),
      });
    }
  }

  function exportShellLog(sid: number) {
    if (sid < 0) return;
    termRefs[sid]?.exportLog();
    makeToast({ kind: "success", message: t($lang, "session.logExported") });
  }

  function handleTerminalShortcut(
    sid: number,
    action: Exclude<TerminalShortcutAction, "search">,
  ) {
    if (action === "record") toggleShellRecording(sid);
    else if (action === "exportLog") exportShellLog(sid);
    else if (action === "split") toggleSplitPane();
    else if (action === "broadcast") toggleBroadcastMode();
  }

  // ---- Terminal drop-upload ----------------------------------------------
  const pendingPwdUploads = new Map<number, DropPayload>();

  async function uploadToTerminal(
    shellId: number,
    dir: string,
    payload: DropPayload,
  ) {
    const server = shellServers[shellId] ?? null;
    const targetName = server ? serverTargetKey(server) : localTargetName();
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
    class="relative flex shrink-0 items-center gap-1 border-b border-zinc-800 bg-zinc-900/60 px-2 py-[0.34rem]"
  >
    <!-- Non-layout-shifting bottom progress line for async operations -->
    <div
      class="pointer-events-none absolute inset-x-0 bottom-0 z-20 h-[2px] overflow-hidden transition-opacity duration-300"
      style:opacity={$navProgress.visible ? 1 : 0}
      aria-hidden="true"
    >
      <div
        class="h-full bg-gradient-to-r from-indigo-500 via-sky-400 to-emerald-400 transition-[width] duration-200 ease-out"
        style:width={`${$navProgress.pct}%`}
      ></div>
    </div>
    <button
      class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-zinc-400 transition-colors hover:bg-zinc-800 hover:text-zinc-200"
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
      class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-zinc-400 transition-colors hover:bg-zinc-800 hover:text-zinc-200"
      class:bg-zinc-800={fileManagerOpen}
      class:text-zinc-200={fileManagerOpen}
      onclick={toggleFileManager}
      title={t($lang, "session.titleFiles")}
    >
      <FolderIcon size="18" />
    </button>
    <button
      class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-zinc-400 transition-colors hover:bg-zinc-800 hover:text-zinc-200"
      class:bg-zinc-800={snippetsOpen}
      class:text-zinc-200={snippetsOpen}
      onclick={toggleSnippetPanel}
      title={t($lang, "session.titleSnippets")}
    >
      <ScrollTextIcon size="18" />
    </button>
    <button
      class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-zinc-400 transition-colors hover:bg-zinc-800 hover:text-zinc-200"
      onclick={() => (settingsOpen = true)}
      title={t($lang, "session.titleSettings")}
    >
      <SettingsIcon size="18" />
    </button>

    <div class="mx-1 h-5 border-l border-zinc-800"></div>

    <div
      class="flex h-7 flex-1 items-center gap-1 overflow-x-auto overflow-y-hidden no-scrollbar"
      role="tablist"
      aria-label={t($lang, "session.tabs")}
      use:droppable={{
        onDragOver: onStripDragOver,
        onDrop: commitTabOrder,
        onDragLeave: () => {},
      }}
    >
      {#each displayShells as [shellId] (shellId)}
        {@const tabEnv = shellEnv(shellId)}
        <div
          class="flex shrink-0"
          animate:flip={{ duration: 180, easing: cubicOut }}
        >
          <Tab
            variant="terminal"
            active={shellId === activeId}
            title={tabTitle(shellId)}
            closeTitle={t($lang, "session.titleCloseTab")}
            dragKey={String(shellId)}
            dragging={$tabsSource === shellId}
            dragOver={$tabsOver === shellId}
            onTabDragStart={() =>
              tabsDragStart(
                shellId,
                shells.map(([sid]) => sid),
              )}
            onTabDragEnd={() => {
              tabsDragEnd();
              splitDropSide = null;
            }}
            onTabDragOver={(_key, event) => tabsDragOver(shellId, event)}
            onTabDrop={commitTabOrder}
            onTabDragLeave={tabsDragLeave}
            onActivate={() => rt.setActive(shellId)}
            onClose={() => handleClose(shellId)}
          >
            {#if tabEnv === "prod"}
              <span
                class="h-1.5 w-1.5 shrink-0 rounded-full bg-red-500"
                title="PROD"
              ></span>
            {/if}
            {#if containerKeys[shellId] || containerLabels[shellId] || tabTitle(shellId).startsWith("🐳")}
              <span
                class="inline-flex shrink-0 items-center text-cyan-400"
                title={t($lang, "session.containerTabBadge")}
              >
                <BoxIcon size="12" />
              </span>
            {/if}
            <span class="truncate">{tabTitle(shellId)}</span>
          </Tab>
        </div>
      {/each}
      <button
        class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-zinc-400 transition-colors hover:bg-zinc-800 hover:text-zinc-200 disabled:opacity-50"
        onclick={handleCreateFollowingActive}
        disabled={!connected}
        title={t($lang, "session.titleNewTerminal")}
      >
        <PlusIcon size="18" />
      </button>
    </div>

    <div class="ml-auto flex shrink-0 items-center gap-2 pr-1">
      {#if activeRecording}
        <button
          type="button"
          class="inline-flex items-center gap-1 rounded-full border border-red-500/60 bg-red-950/70 px-2 py-0.5 font-mono text-[10px] font-semibold text-red-300 transition-colors hover:bg-red-900/70"
          onclick={() => toggleShellRecording(activeId)}
          title={t($lang, "session.toolRecordStop")}
        >
          <SquareIcon size="8" class="animate-pulse fill-current" />
          <span>REC</span>
        </button>
      {/if}
      <!-- Clickable server status bar + connection quality light: clicking
           anywhere on CPU/Mem/Disk/Load/Net/Time or the latency dot opens the
           detailed Server Monitor & Health modal. -->
      <button
        type="button"
        class="group flex shrink-0 cursor-pointer items-center gap-2 rounded-md px-1.5 py-0.5 text-left transition-colors hover:bg-zinc-800/80 focus:outline-none focus-visible:ring-1 focus-visible:ring-indigo-400"
        onclick={() => (monitorOpen = true)}
        title={`${linkTitle()} · ${t($lang, "monitor.clickHint")}`}
        aria-label={t($lang, "monitor.title")}
        data-quality={$link.quality}
      >
        <ServerStats stats={$statsByShellStore[activeId] ?? null} />
        <span
          class="h-3.5 w-3.5 shrink-0 rounded-full ring-2 ring-black/40 transition-transform group-hover:scale-110"
          style:background-color={linkColor($link.quality)}
          style:box-shadow={linkGlow($link.quality)}
        ></span>
      </button>
    </div>
  </header>

  {#if settingsOpen}
    {#await import("./ui/Settings.svelte") then { default: Settings }}
      <Settings open={settingsOpen} on:close={() => (settingsOpen = false)} />
    {/await}
  {/if}

  <!-- Terminal area -->
  <div class="flex flex-1 overflow-hidden">
    <Servers
      open={serversOpen}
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
    <!-- Lazily loaded on first open, then kept mounted so history cache survives
         open/close toggles without bloating initial page JS. -->
    {#if snippetsMounted}
      {#await import("./ui/SnippetPanel.svelte") then { default: SnippetPanel }}
        <SnippetPanel
          bind:this={snippetPanel}
          {srocket}
          shellId={activeId >= 0 ? activeId : null}
          {connected}
          open={snippetsOpen}
          onTypeIn={typeIntoTerminal}
        />
      {/await}
    {/if}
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
        openEditorByPath(
          event.detail.path,
          event.detail.sid,
          event.detail.line,
          event.detail.tail,
        )}
      on:sshInDir={(event) => openShellInDir(event.detail)}
      on:locateActive={followActiveServer}
      on:followActive={followActiveServer}
    />
    <div class="relative flex flex-1 flex-col overflow-hidden">
      {#if activeIsProd}
        <div
          class="flex shrink-0 items-center gap-2 border-b border-red-800/70 bg-red-950/75 px-3 py-1 text-xs text-red-200"
        >
          <ShieldAlertIcon size="14" class="shrink-0 text-red-400" />
          <span class="font-semibold uppercase tracking-wide">PROD</span>
          <span class="truncate">{t($lang, "session.prodBanner")}</span>
        </div>
      {/if}
      {#if broadcastMode && shells.length > 0}
        <div
          class="flex shrink-0 flex-wrap items-center gap-2 border-b border-violet-800/60 bg-violet-950/60 px-3 py-1 text-xs text-violet-200"
        >
          <RadioIcon size="13" class="shrink-0 text-violet-400" />
          <span class="font-medium">{t($lang, "session.broadcastActive")}</span>
          <div class="flex flex-wrap items-center gap-1.5">
            {#each displayShells as [sid] (sid)}
              <label
                class="inline-flex cursor-pointer items-center gap-1 rounded border px-1.5 py-0.5 text-[11px] {broadcastTargets.has(
                  sid,
                )
                  ? 'border-violet-500/70 bg-violet-900/60 text-white'
                  : 'border-zinc-700 bg-zinc-900/70 text-zinc-400'}"
              >
                <input
                  type="checkbox"
                  class="h-3 w-3 accent-violet-500"
                  checked={broadcastTargets.has(sid)}
                  onchange={() => toggleBroadcastTarget(sid)}
                />
                <span class="max-w-[110px] truncate">{tabTitle(sid)}</span>
              </label>
            {/each}
          </div>
          <button
            type="button"
            class="ml-auto rounded bg-violet-800/70 px-2 py-0.5 text-[11px] text-violet-100 hover:bg-violet-700"
            onclick={() => (broadcastMode = false)}
          >
            {t($lang, "common.close")}
          </button>
        </div>
      {/if}
      {#if effectiveSplitId !== null}
        <div
          class="flex shrink-0 items-center justify-between border-b border-zinc-800 bg-zinc-900/90 px-3 py-1 text-[11px] text-zinc-400"
        >
          <span class="truncate">
            {t($lang, "session.splitLeft")}:
            <strong class="text-zinc-200">{tabTitle(activeId)}</strong>
          </span>
          <div class="flex items-center gap-2">
            <span>{t($lang, "session.splitRight")}:</span>
            <select
              class="rounded border border-zinc-700 bg-zinc-950 px-1.5 py-0.5 text-[11px] text-zinc-200 outline-none"
              value={effectiveSplitId}
              onchange={(e) => {
                splitShellId = Number(e.currentTarget.value);
                requestAnimationFrame(() =>
                  termRefs[splitShellId ?? -1]?.refit(),
                );
              }}
            >
              {#each displayShells.filter(([sid]) => sid !== activeId) as [sid] (sid)}
                <option value={sid}>{tabTitle(sid)}</option>
              {/each}
            </select>
            <button
              type="button"
              class="rounded bg-zinc-800 px-1.5 py-0.5 text-zinc-300 hover:bg-zinc-700"
              onclick={toggleSplitPane}
            >
              {t($lang, "session.splitExit")}
            </button>
          </div>
        </div>
      {/if}
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <div
        class="relative flex-1 overflow-hidden"
        ondragover={onTermAreaDragOver}
        ondragleave={onTermAreaDragLeave}
        ondrop={onTermAreaDrop}
      >
        {#if splitDropSide !== null && $tabsSource !== null}
          <div
            class="pointer-events-none absolute inset-y-2 z-30 flex flex-col items-center justify-center gap-2 rounded-lg border-2 border-dashed border-indigo-400/80 bg-indigo-500/15 text-indigo-200 backdrop-blur-[1px] transition-all {splitDropSide ===
            'left'
              ? 'left-2 right-1/2 mr-1'
              : 'left-1/2 right-2 ml-1'}"
          >
            <Columns2Icon size="24" />
            <span class="text-xs font-medium">
              {splitDropSide === "left"
                ? t($lang, "session.splitDropLeft")
                : t($lang, "session.splitDropRight")}
            </span>
          </div>
        {/if}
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
            {@const isPrimary = shellId === activeId}
            {@const isSecondary =
              effectiveSplitId !== null && shellId === effectiveSplitId}
            {@const visible = isPrimary || isSecondary}
            <div
              bind:this={termPaneEls[shellId]}
              class="absolute p-3 {isSecondary
                ? 'border-l border-zinc-800'
                : ''}"
              style:top="0"
              style:bottom="0"
              style:left={effectiveSplitId !== null && isSecondary
                ? "50%"
                : "0"}
              style:width={effectiveSplitId !== null && visible
                ? "50%"
                : "100%"}
              style:background={themeBg}
              style:visibility={visible ? "visible" : "hidden"}
              style:z-index={visible ? 1 : 0}
            >
              <XTerm
                bind:this={termRefs[shellId]}
                rows={winsize.rows}
                cols={winsize.cols}
                active={isPrimary}
                isProd={shellEnv(shellId) === "prod"}
                dangerGuard={$servers.dangerGuard}
                title={tabTitle(shellId)}
                onRecordingChange={(rec) => {
                  recordingShells = { ...recordingShells, [shellId]: rec };
                }}
                bind:write={writers[shellId]}
                on:data={({ detail: data }) => handleInput(shellId, data)}
                on:resize={({ detail }) =>
                  handleResize(shellId, detail.rows, detail.cols)}
                on:dropfiles={({ detail }) =>
                  handleTerminalDrop(shellId, detail.payload)}
                on:submit={({ detail: command }) =>
                  recordSessionCommand(shellId, command)}
                on:dangerCommand={({ detail }) => {
                  dangerPrompt = {
                    sid: shellId,
                    command: detail.command,
                    pattern: detail.pattern,
                  };
                }}
                on:shortcutAction={({ detail: action }) =>
                  handleTerminalShortcut(shellId, action)}
              />
            </div>
          {/each}
        {/if}
      </div>
    </div>
  </div>

  <!-- Editor tab bar -->
  {#if openEditors.length > 0}
    <div
      class="flex shrink-0 items-center gap-1 overflow-x-auto no-scrollbar border-t border-zinc-800 bg-zinc-900 px-2 py-1"
      role="tablist"
      aria-label={t($lang, "session.titleEditors")}
      use:droppable={{
        onDragOver: onEditorStripDragOver,
        onDrop: commitEditorTabOrder,
        onDragLeave: () => {},
      }}
    >
      {#each displayEditors as key (key)}
        {@const path = editorPathForKey(key)}
        {@const name = targetNames[editorShellForKey(key)] ?? ""}
        <div
          class="flex shrink-0"
          animate:flip={{ duration: 180, easing: cubicOut }}
        >
          <Tab
            variant="editor"
            active={key === activeEditorPath}
            title={path}
            closeTitle={t($lang, "editor.closeDirtyTitle")}
            dragKey={key}
            dragging={$editorTabsSource === key}
            dragOver={$editorTabsOver === key}
            onTabDragStart={() => editorTabsDragStart(key, openEditors)}
            onTabDragEnd={editorTabsDragEnd}
            onTabDragOver={(_k, event) => editorTabsDragOver(key, event)}
            onTabDrop={commitEditorTabOrder}
            onTabDragLeave={editorTabsDragLeave}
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
        </div>
      {/each}
    </div>
  {/if}

  <!-- Layered editors (lazily loaded on first file open) -->
  {#if EditorComponent}
    {#each openEditors as key, i (key)}
      {@const path = editorPathForKey(key)}
      {@const sid = editorShellForKey(key)}
      <EditorComponent
        bind:this={editorRefs[key]}
        {srocket}
        shellId={sid >= 0 ? sid : null}
        filePath={path}
        active={!minimizedPaths.has(key)}
        initialTail={tailPaths.has(key)}
        zIndex={key === activeEditorPath ? 60 + openEditors.length : 60 + i}
        onMinimize={() => minimizeEditor(key)}
        onActivate={() => activateEditor(key)}
        onEditedChange={(dirty: boolean) => editors.markDirty(key, dirty)}
        onTailModeChange={(isTail: boolean) => editors.setTail(key, isTail)}
        onTailRequest={(maxBytes: number) => sendTail(sid, path, maxBytes)}
        onReload={() => reloadEditor(key)}
        onClose={() => closeEditor(key)}
      />
    {/each}
  {/if}
  {#if monitorOpen}
    {#await import("./ui/ServerMonitorDialog.svelte") then { default: ServerMonitorDialog }}
      <ServerMonitorDialog
        open={monitorOpen}
        {sessionName}
        {activeId}
        targetLabel={activeId >= 0
          ? tabTitle(activeId)
          : $servers.local.name.trim() || t($lang, "servers.local")}
        stats={$statsByShellStore[activeId] ?? null}
        linkState={$link}
        onOpenContainerTerminal={openContainerTerminal}
        onOpenContainerSftp={openContainerSftp}
        onClose={() => (monitorOpen = false)}
      />
    {/await}
  {/if}

  <ConfirmDialog
    open={dangerPrompt !== null}
    title={t($lang, "session.dangerTitle")}
    message={dangerPrompt
      ? t($lang, "session.dangerMsg", { cmd: dangerPrompt.command })
      : ""}
    danger
    confirmText={t($lang, "session.dangerRunAnyway")}
    on:confirm={() => {
      if (dangerPrompt) {
        termRefs[dangerPrompt.sid]?.confirmDangerEnter();
      }
      dangerPrompt = null;
    }}
    on:cancel={() => {
      const sid = dangerPrompt?.sid;
      dangerPrompt = null;
      if (sid !== undefined) termRefs[sid]?.focus();
    }}
  />
</main>
