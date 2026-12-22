type Sid = number; // u32

/** Size of a terminal window, see the Rust version. */
export type WsWinsize = {
  rows: number;
  cols: number;
};

/** A single entry in an SFTP directory listing, see the Rust version. */
export type WsSftpEntry = {
  name: string;
  isDir: boolean;
  /** True for symlinks (rendered as their target kind, but highlighted). */
  isLink: boolean;
  size: number;
  /** Last modification / creation time (Unix seconds); the server serializes
   *  `Option<u64>` **without** `skip_serializing_if`, so an unknown time arrives
   *  as CBOR `null` rather than an absent key. */
  modified?: number | null;
  created?: number | null;
  /** Unix permission bits of the displayed target (incl. type bits). */
  mode: number;
};

/** Aggregated properties for one or more SFTP paths, see the Rust version. */
export type WsSftpProps = {
  totalSize: number;
  fileCount: number;
  dirCount: number;
  truncated: boolean;
  modified?: number | null;
  created?: number | null;
  mode: number;
};

/** One hit returned by server-side recursive SFTP search (`sftpSearchResult`). */
export type WsSftpSearchHit = {
  path: string;
  /** 1-based line number (`0` for filename-only matches). */
  line: number;
  /** Trimmed matching line preview (empty for filename-only matches). */
  text: string;
};

/** Configuration for the terminal high-risk command guard. */
export type DangerGuardConfig = {
  enabled: boolean;
  prodOnly: boolean;
  patterns: string[];
};

/** Server message type, see the Rust version. */
export type WsServer = {
  hello?: string;
  shells?: [Sid, WsWinsize][];
  chunks?: [Sid, Uint8Array[]];
  sftpList?: [Sid, string, WsSftpEntry[], boolean];
  sftpOk?: [Sid, string];
  /** A chunked-upload write (`sftpWriteAt`) succeeded: echoes the written byte
   *  offset so the client can deduplicate retried chunks and resume exactly
   *  where the server acknowledged. */
  sftpWriteOk?: [Sid, string, number];
  /** A chunked upload finished **and was verified**: the server stat'ed the
   *  file and its size on disk equals the total that was uploaded (echoed
   *  here). Only this means the file is complete — see `upload.ts`. */
  sftpUploadOk?: [Sid, string, number];
  sftpData?: [Sid, string, Uint8Array];
  /** Streaming chunk of an editor read for files > 64 KiB (64 KiB first
   *  chunk, 256 KiB subsequent chunks): `[sid, path, offset, totalSize, bytes, done]`. */
  sftpDataChunk?: [Sid, string, number, number, Uint8Array, boolean];
  sftpShell?: Sid;
  /** Result of an `sftpOpen` / `sftpConnect` probe: [sid to browse, initial
   *  directory, effective user, optional notice explaining a fallback]. */
  sftpOpenResult?: [Sid, string, string, string | null];
  /** Per-shell tab labels (sid → title), replayed on reconnect so titles
   *  survive a browser refresh. */
  shellsMeta?: [Sid, string][];
  /** Per-shell remote server configs (visible shells), replayed on reconnect
   *  so stats / ssh-in-dir / file-follow identity survive a refresh. */
  shellsConfig?: [Sid, WsServerConfig][];
  /** Headless SFTP shells and their server configs, replayed on reconnect. */
  headlessShells?: [Sid, WsServerConfig][];
  /** The active terminal tab, replayed on reconnect. */
  activeShell?: Sid;
  /** Reply to a `pwdRequest`: the shell's current working directory (empty
   *  when it could not be determined). Used to upload dropped files to the
   *  terminal's current directory. */
  pwd?: [Sid, string];
  /** Reply to a `sftpSuggest`: [shell, the directory asked for, the prefix asked
   *  for, matching **subdirectory** names, sorted]. The two echoes let the
   *  client drop a stale answer (keystrokes outpace replies); an empty list
   *  covers every "nothing to offer" case (missing/unreadable directory while
   *  the user is still typing, a file instead of a directory, no match) — the
   *  path box never errors. */
  sftpSuggest?: [Sid, string, string, string[]];
  /** Progress of an in-flight remote `sftpCopy`: [shell, source path,
   *  cumulative bytes copied so far], sent throttled for the progress line. */
  sftpCopyProgress?: [Sid, string, number];
  /** Outcome of a `sftpRemoveMany` (multi-select delete): [shell, removed
   *  paths, failure lines, total failure count]. One summary message instead of
   *  one `sftpOk` per row — a wide selection would otherwise flood the bounded
   *  outbound queue. The failure lines are capped; `failed` is the real count. */
  sftpRemoveDone?: [Sid, string[], string[], number];
  /** Outcome of a `sftpRenameMany` or `sftpCopyMany` (bulk move/copy):
   *  [shell, kind ("move" | "copy"), succeeded source paths, failure lines,
   *  total failure count]. */
  sftpBatchDone?: [Sid, "move" | "copy", string[], string[], number];
  /** Reply to a `commandHistoryRequest`: the shell's history entries, **most
   *  recent first**, deduplicated and capped, plus a notice when the history
   *  file could not be read at all (an empty list *with* a notice is an error;
   *  an empty list without one means the shell has no history file yet). */
  commandHistory?: [Sid, string[], string | null];
  /** Reply to a `ping`: the browser's own timestamp echoed back. The client
   *  measures its round trip (see `session/latency.ts`). */
  pong?: number;
  /** Server → SSH target round trip for a shell, in milliseconds. `null` when
   *  that shell has no SSH hop (local terminal) or the probe is unanswered. */
  latency?: [Sid, number | null];
  /** Architecture + distribution of a remote shell's target, probed on the
   *  connection that was opened for that shell. Persisted into the saved
   *  server config so the list keeps its distro icon across reloads. */
  serverInfo?: [Sid, WsSystemInfo];
  /** Reply to a `sftpProps`: `[sid, reqId, info]` with recursive counts, total
   *  byte size, and single-target timestamps/mode. */
  sftpProps?: [Sid, number, WsSftpProps];
  /** Reply to a `sftpTail`: `[sid, reqId, path, bytes, fileSize, truncated]`. */
  sftpTailResult?: [Sid, number, string, Uint8Array, number, boolean];
  /** Reply to a `sftpSearch`: `[sid, reqId, hits, truncated]`. */
  sftpSearchResult?: [Sid, number, WsSftpSearchHit[], boolean];
  error?: string;
};

/** Architecture + distribution of an SSH target (see `sysinfo.rs`). */
export type WsSystemInfo = {
  /** Short display label: `x86_64`, `x86`, `ARM64`, `ARM`, `RISC-V64`, … */
  arch: string;
  /** Raw `uname -m` (`armv7l`, `i686`, …) — tooltip only. */
  machine: string;
  /** Icon id: the file stem of `static/distro/<id>.svg` (`tux` when unknown). */
  distro: string;
  /** Human-readable distribution name (`PRETTY_NAME`) — tooltip only. */
  distroName: string;
};

/** A single SSH jump host in a chain (ProxyJump), see the Rust version. */
export type WsJumpHost = {
  host: string;
  port: number;
  username: string;
  password: string;
  /** ID of a saved server-side SSH key (public-key auth); empty/absent means
   *  password authentication with `password`. */
  keyId?: string | null;
};

/** Proxy configuration for reaching the SSH target, see the Rust version. */
export type WsProxyConfig = {
  kind: "http" | "socks5";
  host: string;
  port: number;
  username: string;
  password: string;
};

/** SOCKS5 隧道偏好（入站代理到远程内网；运行时由服务端监听）。 */
export type WsSocks5Tunnel = {
  /** 本地监听端口偏好（0 = 自动分配）。 */
  port: number;
  /** SOCKS5 认证用户名（可选；空 = 无认证）。 */
  username?: string;
  /** SOCKS5 认证密码（可选；username 非空时生效）。 */
  password?: string;
};

/** Remote SSH server connection parameters, see the Rust version. */
export type WsServerConfig = {
  name: string;
  host: string;
  port: number;
  username: string;
  password: string;
  encoding?: string;
  hosts?: WsJumpHost[];
  proxy?: WsProxyConfig | null;
  macs?: string[];
  /** Commands typed into the shell once the terminal starts (one per line). */
  startup?: string;
  /** 启动目录(初始目录):新建终端在此启动、首次打开 SFTP 也在此浏览。
   *  留空或 `~` = SSH 用户主目录;支持绝对路径或相对路径(相对路径以该用户
   *  主目录为基准,如 `project` 即主目录下的 `project`)。 */
  startupDir?: string;
  /** Optional server group label for sidebar folding and batch selection. */
  group?: string;
  /** Optional environment tag: `""` | `"prod"` | `"staging"` | `"dev"`. */
  env?: string;
  /** Optional free-form operator note displayed in the server list. */
  note?: string;
  /** Connection protocol: `"ssh"` (default / absent), `"telnet"`, or `"serial"`. */
  protocol?: string | null;
  /** Serial baud rate when `protocol === "serial"` (default 115200). */
  baudRate?: number | null;
  /** Authentication method: "password" (default) or "key". Serialized by the
   *  server as `Option<String>` with `#[serde(default)]` and **no**
   *  `skip_serializing_if`, so the field is always on the wire and may be
   *  `null` (absent = password auth). */
  authMethod?: string | null;
  /** ID of a saved server-side SSH key used for public-key authentication.
   *  Same wire shape as `authMethod`: always present, `null` when unset. */
  keyId?: string | null;
  /** SOCKS5 隧道偏好（本机开放端口，访问远程内网服务）。 */
  socks5Tunnel?: WsSocks5Tunnel;
  /** 目标机的架构与发行版（服务端探测后回传给前端持久化，服务端加密配置里
   *  也有一份，供 CLI 与回放使用）。缺省 = 还没探测过。 */
  system?: WsSystemInfo | null;
};

/** Container identity targeted for interactive exec or SFTP browsing. */
export type WsContainerTarget = {
  runtime: string;
  id: string;
  name: string;
};

/** Client message type, see the Rust version. */
export type WsClient = {
  /** `create(x, y, serverConfig, cwd, label)` — `label` is the tab's base
   *  display title, persisted server-side so it survives a refresh. */
  create?: [
    number,
    number,
    WsServerConfig | null,
    string | null,
    string | null,
  ];
  sftpConnect?: WsServerConfig;
  /** Open SFTP for a terminal shell, following its current directory/user. */
  sftpOpen?: Sid;
  /** Set the active (visible) terminal tab. */
  setActive?: Sid;
  /** Reorder the terminal tabs (a permutation of the current sids); the
   *  server applies it and rebroadcasts `Shells` in the new order. */
  reorderShells?: Sid[];
  close?: Sid;
  resize?: [Sid, WsWinsize];
  data?: [Sid, Uint8Array];
  sftpList?: [Sid, string];
  sftpRead?: [Sid, string];
  sftpWrite?: [Sid, string, Uint8Array];
  sftpWriteAt?: [Sid, string, number, Uint8Array];
  /** Every chunk of a chunked upload was written; `total` is the uploaded
   *  size. The server verifies the file size on disk and answers with
   *  `sftpUploadOk` (or an error, deleting the partial file). */
  sftpUploadDone?: [Sid, string, number];
  /** Abandon an in-flight chunked upload: the server deletes the partial file.
   *  Queued behind the chunks, so it cannot be undone by a chunk in flight. */
  sftpUploadAbort?: [Sid, string];
  sftpMkdir?: [Sid, string];
  sftpRemove?: [Sid, string, boolean];
  /** Delete several paths in one operation (`(path, isDirectory)` pairs) —
   *  the file manager's multi-select delete. The server walks them
   *  sequentially inside a **single** spawned operation and answers with one
   *  `sftpRemoveDone`; sending N `sftpRemove`s instead hits the per-session
   *  concurrent-operation cap (8) and the rest fail with 操作过多. */
  sftpRemoveMany?: [Sid, [string, boolean][]];
  sftpRename?: [Sid, string, string];
  /** Move several `[from, to]` pairs in one operation; replies with `sftpBatchDone`. */
  sftpRenameMany?: [Sid, [string, string][]];
  sftpCopy?: [Sid, string, string];
  /** Copy several `[from, to]` pairs in one operation; replies with `sftpBatchDone`. */
  sftpCopyMany?: [Sid, [string, string][]];
  /** Ask a shell for its current working directory (for uploading a dragged
   *  file to the terminal's `pwd`). The server replies with `pwd`. */
  pwdRequest?: Sid;
  /** Ask the server which **subdirectories** of `path` start with `prefix` —
   *  the file manager's path-bar autocomplete. The directory may not exist
   *  yet (the user is still typing); the reply is then simply an empty list. */
  sftpSuggest?: [Sid, string, string];
  /** Ask the server for the shell's shell history (the 「命令片段」 sidebar's
   *  history mode). The server reads the history file on the shell's host and
   *  replies with `commandHistory`. */
  commandHistoryRequest?: Sid;
  /** Liveness/latency probe: the server echoes the number back as `pong`. The
   *  number is `performance.now()` — opaque to the server. Not tied to a shell:
   *  it measures the shared browser↔server socket only. */
  ping?: number;
  /** Compute properties (recursive counts, total size, metadata) for one or
   *  more paths in a shell; `number` is an opaque request id echoed back. */
  sftpProps?: [Sid, number, string[]];
  /** Change Unix permissions on a path: `[sid, path, mode, recursive]`. */
  sftpChmod?: [Sid, string, number, boolean];
  /** Read the tail of a file for live viewing: `[sid, reqId, path, maxBytes]`. */
  sftpTail?: [Sid, number, string, number];
  /** Recursively search files or contents under root:
   *  `[sid, reqId, root, query, contentMode, regexMode]`. */
  sftpSearch?: [Sid, number, string, string, boolean, boolean];
  /** Open a new interactive terminal tab attached to a container on the host of
   *  `hostSid` (`null` = local host): `[hostSid, container, label]`. */
  createContainer?: [Sid | null, WsContainerTarget, string | null];
  /** Open a headless SFTP browser for a container on the host of `hostSid`
   *  (`null` = local host): `[hostSid, container]`. */
  containerSftpOpen?: [Sid | null, WsContainerTarget];
  /** Open a new interactive terminal tab inside the container owned by `sid`,
   *  starting in `cwd`: `[sid, cwd]`. */
  createContainerInDir?: [Sid, string];
};

/** A command saved in the 「命令片段」 sidebar, stored server-side in the
 *  encrypted config (global: the same snippet types into any terminal). */
export type CommandSnippet = {
  /** Stable identifier (browser-generated UUID). */
  id: string;
  /** The command text as the user typed it (may span several lines). */
  command: string;
};
