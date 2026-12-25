import { get, writable } from "svelte/store";

import { servers, serverTargetKey } from "../connections";
import { hostKeyPrompt, hostKeyPromptFromMessage } from "../hostkey";
import { tr } from "../i18n";
import type { Toast } from "../toast";
import type {
  WsClient,
  WsContainerTarget,
  WsServer,
  WsServerConfig,
  WsSystemInfo,
  WsWinsize,
} from "../protocol";

/** Terminal-tab registry state for one session (data only: the component
 *  keeps writers/locks/editor refs, which are DOM-bound). */
type ShellRuntimeState = {
  /** Open visible shells, in display order (frontmost last). */
  shells: [number, WsWinsize][];
  /** Active (visible) terminal tab. */
  activeId: number;
  /** Base display name (without dedup suffix) for each shell. */
  baseTitles: Record<number, string>;
  /** Frozen per-shell disambiguator among same-base shells (assigned at
   *  creation; closing another shell never renumbers the rest). */
  numbers: Record<number, number>;
  /** Server config used by each shell ("open SSH in directory" identity). */
  shellServers: Record<number, WsServerConfig | null>;
  /** Headless SFTP shells (no terminal tab) keyed by sid. */
  headlessShells: Record<number, WsServerConfig>;
  /** Custom display labels for container shells / container SFTP sids. */
  containerLabels: Record<number, string>;
  /** Stable per-container SFTP target keys (`container:...`) keyed by sid. */
  containerKeys: Record<number, string>;
  /** Names to assign to shells created by pending `create` requests. */
  pendingNames: string[];
  /** Server configs to assign to shells created by pending `create` requests. */
  pendingServers: (WsServerConfig | null)[];
};

const initial = (): ShellRuntimeState => ({
  shells: [],
  activeId: -1,
  baseTitles: {},
  numbers: {},
  shellServers: {},
  headlessShells: {},
  containerLabels: {},
  containerKeys: {},
  pendingNames: [],
  pendingServers: [],
});

type SftpOpenFlow = {
  fromSid: number;
  server: WsServerConfig | null;
  fromList?: boolean;
  follow?: boolean;
  targetKey?: string;
  displayName?: string;
};

/** The server redacts SSH passwords from the session replay (安全审查 M6). The
 *  browser keeps the full config it submitted; merge the replayed (redacted)
 *  config with the saved one by target so opening a new terminal on the same
 *  server still authenticates. */
function mergeReplayConfig(cfg: WsServerConfig): WsServerConfig {
  const saved = get(servers).servers.find(
    (s) => serverTargetKey(s) === serverTargetKey(cfg),
  );
  if (!saved) return cfg;
  return {
    ...cfg,
    password: saved.password || cfg.password,
    hosts: saved.hosts ?? cfg.hosts,
    proxy: saved.proxy ?? cfg.proxy,
  };
}

/** Glue the component's DOM/Browser-bound capabilities into the runtime. */
type RuntimeEnv = {
  /** Send a client message over the WebSocket (no-op when disconnected). */
  send: (msg: WsClient) => void;
  toast: (kind: Toast["kind"], message: string) => void;
  /** `hello` arrived: record the session key (HTTP URLs depend on it). */
  onHello: (sessionName: string) => void;
  /** Terminal output for a shell (routed through per-shell write locks). */
  onChunks: (shellId: number, chunks: Uint8Array[]) => void;
  /** Forward a bundle message to the file manager sidebar. */
  onFileMessage: (message: WsServer) => void;
  /** A shell's shell history arrived (`commandHistory` reply): the 「命令片段」
   *  sidebar's history mode. `notice` is set when the history file could not be
   *  read at all. */
  onCommandHistory: (
    sid: number,
    entries: string[],
    notice: string | null,
  ) => void;
  /** A shell reported its current working directory (`pwd` reply). */
  onPwd: (shellId: number, path: string) => void;
  /** A `pong` arrived (reply to our `ping`): the link-quality probe times it. */
  onPong: () => void;
  /** The server reported a shell's SSH round trip (`latency` reply), in ms.
   *  `null` = the probe timed out or the shell has no SSH hop. */
  onLatency: (shellId: number, ms: number | null) => void;
  /** A `serverInfo` message arrived: the architecture + distribution the server
   *  probed for a remote shell (坑 109). The component merges it into the saved
   *  server row, so the list's distro icon and arch chip update on connect. */
  onServerInfo: (shellId: number, info: WsSystemInfo) => void;
  /** Editor-read interception: true when the `sftpData` was consumed. `sid` is
   *  the shell the editor belongs to (a path may exist on several servers). */
  routeEditorData: (sid: number, path: string, data: Uint8Array) => boolean;
  /** Streaming editor-read chunk for larger files (`sftpDataChunk`). */
  routeEditorChunk: (
    sid: number,
    path: string,
    offset: number,
    total: number,
    data: Uint8Array,
    done: boolean,
  ) => boolean;
  /** Tail preview reply routed to the matching Editor instance (`sftpTailResult`). */
  routeEditorTail: (
    sid: number,
    reqId: number,
    path: string,
    data: Uint8Array,
    fileSize: number,
    truncated: boolean,
  ) => boolean;
  /** Clear loading state on editors waiting for a tail reply when the server
   *  reports a tail failure. */
  routeEditorTailError: () => void;
  /** A save (`sftpWrite`) was acknowledged: reset the editor's diff baseline
   *  and clear its "modified" indicator for `sid:path`. */
  routeEditorSave: (sid: number, path: string) => void;
  /** A browse target resolved: open/rebind the file manager. `key` is the
   *  server identity (`user@host:port` or "local") the view is bound to.
   *  `explicit` is true only for server-list opens (a specific server target);
   *  terminal / follow opens pass false so a stale result (the active terminal
   *  moved on while the probe was in flight) is discarded. */
  openFileBrowser: (
    sid: number,
    cwd: string,
    key: string,
    explicit: boolean,
  ) => void;
  /** A new shell list arrived (create per-shell write locks here). */
  onShellsListed: () => void;
  /** The reconnect replay has finished (the last state message `activeShell`
   *  was applied): shell ids / active tab are stable, safe to restore
   *  editor tabs and the file-manager view. */
  onReplayComplete: () => void;
};

/** Terminal-registry + message router for the session WebSocket.
 *
 *  Shell creation naming, active-tab selection, headless SFTP bookkeeping and
 *  the editor-read interception all flow through `dispatch()`, keeping the
 *  component down to DOM glue (writers/locks/stats/panels). */
export function createSessionRuntime(env: RuntimeEnv) {
  const state = writable<ShellRuntimeState>(initial());
  let prevIds: number[] = [];
  let pendingSftpOpen: SftpOpenFlow | null = null;
  let pendingLocalSftp = false;
  /** True while the reconnect replay has not finished; `onReplayComplete` is
   *  fired once per attach when the last state message is applied. */
  let replayDone = true;
  /** Remote-server shells awaiting their first terminal output: sid → server
   *  name. A success toast fires once the shell produces output (i.e. the SSH
   *  connection is really up); failures are reported by the server's `error`
   *  message instead, so this map is simply dropped for them. */
  const pendingConnects = new Map<number, string>();

  /** Record a headless SFTP shell's server config under its sid (used by both
   *  the `sftpShell` announce and the `sftpOpenResult` bookkeeping). */
  function registerHeadlessShell(sid: number, server: WsServerConfig) {
    state.update((s) => ({
      ...s,
      headlessShells: { ...s.headlessShells, [sid]: server },
    }));
  }

  function registerContainerMeta(sid: number, label: string, key: string) {
    state.update((s) => ({
      ...s,
      containerLabels: { ...s.containerLabels, [sid]: label },
      containerKeys: { ...s.containerKeys, [sid]: key },
    }));
  }

  let pendingContainerMeta: ({ label: string; key: string } | null)[] = [];

  return {
    state,

    /** Send a client message (adds nothing else). */
    send: env.send,

    /** Remember up-front names/server configs for shells about to be created
     *  (consumed by the next `Shells` broadcast), then send `create`. */
    beginCreate(
      name: string,
      server: WsServerConfig | null,
      cwd: string | null = null,
    ) {
      pendingContainerMeta.push(null);
      state.update((s) => ({
        ...s,
        pendingNames: [...s.pendingNames, name],
        pendingServers: [...s.pendingServers, server],
      }));
      env.send({ create: [0, 0, server, cwd, name] });
    },

    /** Spawn a container terminal tab attached to `container` on `hostSid`'s
     *  host (`null` = local host). */
    beginCreateContainer(
      hostSid: number | null,
      hostServer: WsServerConfig | null,
      container: WsContainerTarget,
      label: string,
      targetKey: string,
    ) {
      pendingContainerMeta.push({ label, key: targetKey });
      state.update((s) => ({
        ...s,
        pendingNames: [...s.pendingNames, label],
        pendingServers: [...s.pendingServers, hostServer],
      }));
      env.send({ createContainer: [hostSid, container, label] });
    },

    /** Spawn a container terminal tab inside the container owned by `sid`,
     *  starting in `cwd`. */
    beginCreateContainerInDir(
      sid: number,
      hostServer: WsServerConfig | null,
      label: string,
      targetKey: string,
      cwd: string,
    ) {
      pendingContainerMeta.push({ label, key: targetKey });
      state.update((s) => ({
        ...s,
        pendingNames: [...s.pendingNames, label],
        pendingServers: [...s.pendingServers, hostServer],
      }));
      env.send({ createContainerInDir: [sid, cwd] });
    },

    /** Set the in-flight SFTP open request (component-driven). */
    setPendingOpen(flow: SftpOpenFlow | null) {
      pendingSftpOpen = flow;
    },

    /** Mark a pending "本机 SFTP" (open once the local shell is announced). */
    setPendingLocalSftp(value: boolean) {
      pendingLocalSftp = value;
    },

    /** Set the active (visible) terminal tab (user click / auto-switch). */
    setActive(sid: number) {
      state.update((s) => ({ ...s, activeId: sid }));
    },

    /** Reorder the visible terminal tabs optimistically and persist to the
     *  server so the FLIP drag animation never snaps back for a frame while
     *  waiting for the server's `Shells` broadcast. */
    reorderShells(order: number[]) {
      let changed = false;
      state.update((s) => {
        const byId = new Map(s.shells);
        const next: [number, WsWinsize][] = [];
        for (const sid of order) {
          const winsize = byId.get(sid);
          if (winsize !== undefined) {
            next.push([sid, winsize]);
            byId.delete(sid);
          }
        }
        for (const entry of byId.entries()) next.push(entry);
        changed =
          next.length === s.shells.length &&
          next.some(([sid], idx) => sid !== s.shells[idx]?.[0]);
        if (!changed) return s;
        prevIds = next.map(([sid]) => sid);
        return { ...s, shells: next };
      });
      if (changed) {
        env.send({ reorderShells: order });
      }
    },

    /** Route one server message. All mutations are state-store updates. */
    dispatch(message: WsServer) {
      if (message.hello) {
        env.onHello(message.hello);
        env.toast("success", tr("session.connectedToast"));
        // A new attach: its replay will follow; mark it unfinished.
        replayDone = false;
        return;
      }
      if (message.chunks) {
        const [shellId, chunks] = message.chunks;
        // First terminal output marks a server connection as established:
        // report success exactly once, then stream the output.
        const name = pendingConnects.get(shellId);
        if (name !== undefined) {
          pendingConnects.delete(shellId);
          env.toast("success", tr("session.connectedServer", { name }));
        }
        env.onChunks(shellId, chunks);
        return;
      }
      if (message.shells) {
        this.applyShells(message.shells);
        return;
      }
      if (message.shellsConfig) {
        // Reconnect replay: restore each visible remote shell's server config
        // (credentials were redacted server-side; re-merge the saved ones).
        const configs = message.shellsConfig;
        state.update((s) => {
          const shellServers = { ...s.shellServers };
          for (const [sid, cfg] of configs)
            shellServers[sid] = mergeReplayConfig(cfg);
          return { ...s, shellServers };
        });
        return;
      }
      if (message.headlessShells) {
        // Reconnect replay: replace the headless SFTP table so closed/stale
        // entries (and their cached credentials) are not retained across sessions.
        state.update((s) => ({ ...s, headlessShells: {} }));
        for (const [sid, cfg] of message.headlessShells) {
          registerHeadlessShell(sid, mergeReplayConfig(cfg));
        }
        return;
      }
      if (message.activeShell !== undefined) {
        const sid = message.activeShell;
        state.update((s) => ({ ...s, activeId: sid }));
        // The replay's last state message: shell ids and the active tab are
        // now stable, so the component can restore editor tabs / file view.
        if (!replayDone) {
          replayDone = true;
          env.onReplayComplete();
        }
        return;
      }
      if (message.sftpShell) {
        const sid = message.sftpShell;
        if (pendingSftpOpen?.displayName && pendingSftpOpen?.targetKey) {
          registerContainerMeta(
            sid,
            pendingSftpOpen.displayName,
            pendingSftpOpen.targetKey,
          );
        } else if (pendingSftpOpen?.server) {
          registerHeadlessShell(sid, pendingSftpOpen.server);
        }
        return;
      }
      if (message.sftpOpenResult) {
        this.applySftpOpenResult(message.sftpOpenResult);
        return;
      }
      if (message.sftpData) {
        // `sftpData` is the editor-read reply only; nothing else listens for
        // it (the file manager handles list/ok/error below).
        const [sid, name, bytes] = message.sftpData;
        env.routeEditorData(sid, name, bytes);
        return;
      }
      if (message.sftpDataChunk) {
        const [sid, name, offset, total, bytes, done] = message.sftpDataChunk;
        env.routeEditorChunk(sid, name, offset, total, bytes, done);
        return;
      }
      if (message.shellsMeta) {
        // Reconnect replay: restore tab titles (empty labels keep the default).
        const meta = message.shellsMeta;
        state.update((s) => {
          const baseTitles = { ...s.baseTitles };
          for (const [sid, label] of meta) {
            if (label) baseTitles[sid] = label;
          }
          return { ...s, baseTitles };
        });
        return;
      }
      if (message.sftpOk) {
        // An `sftpOk` also acknowledges a whole-file editor save (`sftpWrite`);
        // reset that editor's diff baseline before the file manager processes
        // the ack (upload chunks / move-copy batch / list refresh).
        const [sid, path] = message.sftpOk;
        env.routeEditorSave(sid, path);
        env.onFileMessage(message);
        return;
      }
      if (message.sftpWriteOk) {
        // A chunked-upload ack carries the written offset; route it to the
        // file manager's upload bookkeeping (never a whole-file save).
        env.onFileMessage(message);
        return;
      }
      if (message.sftpUploadOk) {
        // The server verified a finished upload against its size on disk —
        // the only message that marks a chunked upload complete.
        env.onFileMessage(message);
        return;
      }
      if (message.sftpCopyProgress) {
        // Remote-copy progress: route to the file manager's progress line.
        env.onFileMessage(message);
        return;
      }
      if (message.sftpRemoveDone) {
        // Batched multi-select delete: one summary reply (removed / failed).
        // It must reach the file manager explicitly — it is neither a listing
        // nor an `error`, so the fall-through below would drop it.
        env.onFileMessage(message);
        return;
      }
      if (message.sftpSuggest) {
        // Path-bar autocomplete reply: same sidebar, same router. It is a
        // *suggestion* reply (never an error), so it must not be mistaken for
        // a listing by the upload/bookkeeping paths above.
        env.onFileMessage(message);
        return;
      }
      if (message.sftpTailResult) {
        const [sid, reqId, path, bytes, fileSize, truncated] =
          message.sftpTailResult;
        env.routeEditorTail(sid, reqId, path, bytes, fileSize, truncated);
        return;
      }
      if (message.sftpProps || message.sftpSearchResult) {
        env.onFileMessage(message);
        return;
      }
      if (message.pwd) {
        const [sid, path] = message.pwd;
        // The file manager's "locate terminal directory" button listens for
        // the same replies (需要和拖放上传的 pwd 握手共享这条通道,见 FileManager):
        // the component decides by its own pending-request bookkeeping.
        env.onFileMessage(message);
        env.onPwd(sid, path);
        return;
      }
      if (message.commandHistory) {
        // The shell's history file (read server-side): routed to the snippet
        // sidebar's history mode, which drops replies for a shell it is no
        // longer showing.
        const [sid, entries, notice] = message.commandHistory;
        env.onCommandHistory(sid, entries, notice ?? null);
        return;
      }
      if (message.pong !== undefined) {
        // Link-quality probe reply: the component times it against its own
        // send stamp (routed through the runtime so the socket stays in one
        // place).
        env.onPong();
        return;
      }
      if (message.latency) {
        const [sid, ms] = message.latency;
        env.onLatency(sid, ms ?? null);
        return;
      }
      if (message.serverInfo) {
        // Architecture + distribution of the target, probed on the connection
        // this shell just opened. Routed to the server store so the list's
        // distro icon and arch chip update without reopening the terminal.
        const [sid, info] = message.serverInfo;
        env.onServerInfo(sid, info);
        return;
      }
      if (message.sftpList || message.error) {
        if (message.error?.startsWith("尾部预览失败")) {
          env.routeEditorTailError();
        }
        env.onFileMessage(message);
      }
    },

    /** Consume pending create names/servers for newly added shells. */
    applyShells(shells: [number, WsWinsize][]) {
      const newIds = shells.map(([shellId]) => shellId);
      const added = newIds.filter((shellId) => !prevIds.includes(shellId));
      state.update((s) => {
        const baseTitles = { ...s.baseTitles };
        const shellServers = { ...s.shellServers };
        const containerLabels = { ...s.containerLabels };
        const containerKeys = { ...s.containerKeys };
        const numbers = { ...s.numbers };
        const pendingNames = [...s.pendingNames];
        const pendingServers = [...s.pendingServers];
        const defaultTitle =
          get(servers).local.name.trim() || tr("session.tabDefault");
        for (const shellId of added) {
          const base = pendingNames.shift() ?? defaultTitle;
          const server = pendingServers.shift() ?? null;
          const ctrMeta = pendingContainerMeta.shift() ?? null;
          baseTitles[shellId] = base;
          if (ctrMeta) {
            containerLabels[shellId] = ctrMeta.label;
            containerKeys[shellId] = ctrMeta.key;
          }
          let maxNo = 0;
          for (const [id] of shells) {
            if (
              (baseTitles[id] ?? defaultTitle) === base ||
              (server === null &&
                !ctrMeta &&
                !shellServers[id] &&
                !containerKeys[id])
            ) {
              maxNo = Math.max(maxNo, numbers[id] ?? 0);
            }
          }
          numbers[shellId] = maxNo + 1;
          shellServers[shellId] = server;
          if (ctrMeta) pendingConnects.set(shellId, ctrMeta.label);
          else if (server) pendingConnects.set(shellId, server.name);
        }
        // Prune closed shells so tab metadata and plaintext server credentials
        // are released as soon as a terminal closes.
        const keepIds = new Set(newIds);
        for (const key of Object.keys(baseTitles)) {
          if (!keepIds.has(Number(key))) delete baseTitles[Number(key)];
        }
        for (const key of Object.keys(numbers)) {
          if (!keepIds.has(Number(key))) delete numbers[Number(key)];
        }
        for (const key of Object.keys(shellServers)) {
          if (!keepIds.has(Number(key))) delete shellServers[Number(key)];
        }
        // A pending server connection whose shell vanished before producing
        // any output failed — the server's `error` message reports it, so just
        // forget the success toast.
        for (const sid of [...pendingConnects.keys()]) {
          if (!keepIds.has(sid)) pendingConnects.delete(sid);
        }
        let activeId = s.activeId;
        if (added.length > 0) {
          // A new terminal was created; switch to it.
          activeId = added[added.length - 1];
        } else if (!newIds.includes(activeId)) {
          // The active terminal was closed; fall back to the last one.
          activeId = newIds[newIds.length - 1] ?? -1;
        }
        return {
          ...s,
          shells,
          activeId,
          baseTitles,
          numbers,
          shellServers,
          containerLabels,
          containerKeys,
          pendingNames,
          pendingServers,
        };
      });
      prevIds = newIds;
      env.onShellsListed();
      if (pendingLocalSftp) {
        // "本机 SFTP" clicked before any local shell existed; wait for the
        // created shell to be announced, then open its file system.
        pendingLocalSftp = false;
        const local = newIds.find((sid) => !get(state).shellServers[sid]);
        if (local !== undefined) {
          pendingSftpOpen = { fromSid: local, server: null, fromList: true };
          env.send({ sftpOpen: local });
        }
      }
    },

    /** Resolve the `sftpOpenResult`: bookkeep headless shells and rebind the
     *  file manager to the resolved target (keyed by its server). */
    applySftpOpenResult(result: [number, string, string, string | null]) {
      const [sid, cwd, , notice] = result;
      const flow = pendingSftpOpen;
      pendingSftpOpen = null;
      let serverName: string | null = flow?.displayName ?? null;
      if (flow?.displayName && flow?.targetKey) {
        registerContainerMeta(sid, flow.displayName, flow.targetKey);
      } else if (flow?.server) {
        serverName = flow.server.name;
        registerHeadlessShell(sid, flow.server);
      }
      const key =
        flow?.targetKey ??
        get(state).containerKeys[sid] ??
        serverTargetKey(flow?.server ?? null);
      env.openFileBrowser(sid, cwd, key, !!flow?.fromList);
      if (notice) {
        // A changed host key arrives as the notice text (已知坑 80). It is not
        // an `error` message, so the file manager never sees it: the re-trust
        // dialog has to be opened here. It replaces the toast rather than
        // accompanying it — the dialog repeats the text in full and adds the
        // way out.
        const hostKey = hostKeyPromptFromMessage(notice);
        if (hostKey) {
          hostKeyPrompt.set(hostKey);
        } else {
          env.toast("info", notice);
        }
      } else if (serverName && flow?.fromList) {
        // Only the server-list SFTP button reports an opening toast; the
        // terminal's file-manager toggle is silent (it follows the active
        // terminal's server).
        env.toast(
          "success",
          tr("session.connectedFiles", { name: serverName }),
        );
      }
    },
  };
}
