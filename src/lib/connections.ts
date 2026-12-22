import { get, writable } from "svelte/store";

import { request } from "./api";
import { DEFAULT_SOCKS_PORT, DEFAULT_SSH_PORT } from "./constants";
import { tr } from "./i18n";
import { clearLegacyServers, readLegacyServers } from "./legacy";
import { uuid } from "./uuid";
import type {
  CommandSnippet,
  DangerGuardConfig,
  WsJumpHost,
  WsProxyConfig,
  WsServerConfig,
  WsSocks5Tunnel,
  WsSystemInfo,
} from "./protocol";

/** A saved SSH configuration held in memory after server-side authentication.
 *  `WsServerConfig` already requires the base connection fields; only the
 *  id + persisted defaults are layered on top. */
export type ServerConfig = WsServerConfig & {
  id: string;
  encoding: string;
  hosts: WsJumpHost[];
  proxy: WsProxyConfig | null;
  macs: string[];
  authMethod: string;
  startupDir: string;
  group: string;
  env: string;
  note: string;
  /** 目标机的架构与发行版(服务端探测,坑 109)。服务器列表用它显示 28px 发行版
   *  图标与架构标签;**服务端加密配置是唯一事实来源**,浏览器只是把它带回来。 */
  system: WsSystemInfo | null;
};

/** Form / wire input for creating or updating a server: the saved config
 *  minus the id, with the form-only fields required. Derived from
 *  `ServerConfig` so adding a persisted field cannot silently drift between
 *  the two shapes.
 *
 *  `system` is **omitted** on purpose: it is not editable in the form, it is
 *  written by the connection probes (`setServerSystem`) and merged by the
 *  server on every save (see `config.rs::save_settings`), so an edit can never
 *  clobber the list's icon. */
export type ServerInput = Omit<ServerConfig, "id" | "system"> & {
  startup: string;
  keyId: string | null;
};

/** 服务器面板里「本机」那一行的设置（已知坑 81）。它是**服务端**状态：终端与
 *  文件浏览器都跑在 sshweb 那台机器上，所以家目录必须是服务端路径，配置也持久化
 *  在服务端的加密配置里（`ServerSettings.local`）——前端只是编辑与回送它。 */
export type LocalSettings = {
  /** 「本机」显示名称（服务器列表标题、默认本机终端标签与文件管理目标名）。
   *  空 = 使用前端默认多语言名称（「本机」/「终端」/「本地终端」）。 */
  name: string;
  /** 启动命令：新建本地终端后逐行"敲"进去的片段（与服务器的 `startup` 同义）。 */
  startup: string;
  /** 终端编码（与服务器的 `encoding` 同义；本机终端输出/输入的转码）。 */
  encoding: string;
  /** 家目录：新建本地终端与「本机文件系统」的默认起始目录。空 = 现状
   *  （终端用服务端进程的工作目录，文件浏览用其 `current_dir()`）。 */
  home: string;
  /** SOCKS5 直连代理偏好（本机端口，不走 SSH）。缺省 = 不开启。 */
  socks5Tunnel?: WsSocks5Tunnel;
  /** 分组名（可选）。 */
  group: string;
  /** 环境标签（`""` / `"prod"` / `"staging"` / `"dev"`）。 */
  env: string;
  /** 备注信息（可选）。 */
  note: string;
};

export type ServerSettings = {
  servers: ServerConfig[];
  local: LocalSettings;
  /** 命令片段（「命令片段」侧栏里保存的命令）。**全局共享**、不分服务器；
   *  服务端存在加密配置的 `snippets` 段里（`config.rs::CommandSnippet`）。 */
  snippets: CommandSnippet[];
  /** Whether TOTP 2FA is enabled on the server (read-only flag; managed via `/api/totp/*`). */
  totpEnabled: boolean;
  /** High-risk terminal command guard rules (persisted in encrypted config). */
  dangerGuard: DangerGuardConfig;
};

/** Built-in high-risk command patterns matching the Rust backend defaults. */
export function defaultDangerPatterns(): string[] {
  return [
    String.raw`\brm\s+-[a-zA-Z]*[rf][a-zA-Z]*\s+(/|\*|~|\.\.)`,
    String.raw`\bmkfs(\.[a-z0-9]+)?\b`,
    String.raw`\bdd\s+.*\bof=/dev/`,
    String.raw`\b(reboot|shutdown|poweroff|halt|init\s+[06])\b`,
    String.raw`\bdrop\s+(database|table|schema)\b`,
    String.raw`\biptables\s+-F\b`,
  ];
}

/** Default DangerGuardConfig matching the server defaults. */
export function defaultDangerGuard(): DangerGuardConfig {
  return {
    enabled: true,
    prodOnly: false,
    patterns: defaultDangerPatterns(),
  };
}

function normalizeDangerGuard(
  raw?: Partial<DangerGuardConfig> | null,
): DangerGuardConfig {
  if (!raw) return defaultDangerGuard();
  return {
    enabled: typeof raw.enabled === "boolean" ? raw.enabled : true,
    prodOnly: typeof raw.prodOnly === "boolean" ? raw.prodOnly : false,
    patterns: Array.isArray(raw.patterns)
      ? raw.patterns.filter((p): p is string => typeof p === "string")
      : defaultDangerPatterns(),
  };
}

/** A blank 「本机」设置，matching the server's own defaults. */
export function defaultLocalSettings(): LocalSettings {
  return {
    name: "",
    startup: "",
    encoding: "utf-8",
    home: "",
    socks5Tunnel: undefined,
    group: "",
    env: "",
    note: "",
  };
}

/** Normalize a partial (or absent) local-settings shape from the API. */
function localSettings(values?: {
  name?: string;
  startup?: string;
  encoding?: string;
  home?: string;
  socks5Tunnel?: WsSocks5Tunnel;
  group?: string;
  env?: string;
  note?: string;
}): LocalSettings {
  return {
    name: typeof values?.name === "string" ? values.name.trim() : "",
    startup: values?.startup ?? "",
    encoding: values?.encoding || "utf-8",
    home: values?.home ?? "",
    socks5Tunnel: values?.socks5Tunnel ?? undefined,
    group: typeof values?.group === "string" ? values.group.trim() : "",
    env: typeof values?.env === "string" ? values.env.trim() : "",
    note: typeof values?.note === "string" ? values.note.trim() : "",
  };
}

const serverStore = writable<ServerSettings>({
  servers: [],
  local: defaultLocalSettings(),
  snippets: [],
  totpEnabled: false,
  dangerGuard: defaultDangerGuard(),
});

/** Authenticated server configurations. No SSH secrets are persisted in the browser. */
export const servers = serverStore;

/** Clear all in-memory server credentials/settings (called on logout / auth loss). */
export function resetServers(): void {
  serverStore.set({
    servers: [],
    local: defaultLocalSettings(),
    snippets: [],
    totpEnabled: false,
    dangerGuard: defaultDangerGuard(),
  });
}

/** Normalize a partial server shape into a full `ServerConfig`. */
function serverConfig(values: {
  id: string;
  name?: string;
  host: string;
  port?: number;
  username: string;
  password?: string;
  encoding?: string;
  hosts?: WsJumpHost[];
  proxy?: WsProxyConfig | null;
  macs?: string[];
  startup?: string;
  startupDir?: string;
  group?: string;
  env?: string;
  note?: string;
  authMethod?: string | null;
  keyId?: string | null;
  socks5Tunnel?: WsSocks5Tunnel | null;
  system?: WsSystemInfo | null;
}): ServerConfig {
  return {
    id: values.id,
    name: values.name || values.host,
    host: values.host,
    port: Number(values.port) || DEFAULT_SSH_PORT,
    username: values.username,
    password: values.password ?? "",
    encoding: values.encoding || "utf-8",
    hosts: values.hosts ?? [],
    proxy: values.proxy ?? null,
    macs: values.macs ?? [],
    startup: values.startup ?? "",
    startupDir: values.startupDir ?? "",
    group: typeof values.group === "string" ? values.group.trim() : "",
    env: typeof values.env === "string" ? values.env.trim() : "",
    note: typeof values.note === "string" ? values.note.trim() : "",
    authMethod: values.authMethod || "password",
    keyId: values.keyId ?? undefined,
    socks5Tunnel: values.socks5Tunnel ?? undefined,
    system: values.system ?? null,
  };
}

/** Strip the browser-side id, producing the WebSocket wire format. Accepts a
 *  saved `ServerConfig` (with id) or a form/input shape without one. */
export function toWsServerConfig(
  server: WsServerConfig & { id?: string },
): WsServerConfig {
  const rest = { ...server } as Partial<ServerConfig>;
  delete rest.id;
  return rest as WsServerConfig;
}

/** Stable identity of a server for the file-manager view binding:
 *  `user@host:port`, or `"local"` for a local shell. All terminals of one
 *  server share a single SFTP view (server-side the browse target is a
 *  per-server headless shell), so the view is keyed by server, not by sid. */
export function serverTargetKey(server: WsServerConfig | null): string {
  if (!server) return "local";
  const proto = (server.protocol ?? "ssh").toLowerCase();
  if (proto === "serial") {
    return `serial://${server.host}@${server.baudRate ?? 115200}`;
  }
  if (proto === "telnet") {
    return server.username?.trim()
      ? `telnet://${server.username}@${server.host}:${server.port}`
      : `telnet://${server.host}:${server.port}`;
  }
  return `${server.username}@${server.host}:${server.port}`;
}

/** Flat form fields for the outbound proxy (the `proxy` object split one
 *  field per input; reassembled by [`joinProxy`]). */
export type ProxyFormFields = {
  proxyEnabled: boolean;
  proxyKind: "http" | "socks5";
  proxyHost: string;
  proxyPort: number;
  proxyUser: string;
  proxyPass: string;
};

/** Flat form fields for the SOCKS5 tunnel (inbound; see [`joinSocks5Tunnel`]). */
export type Socks5FormFields = {
  socks5Enabled: boolean;
  socks5Port: number;
  socks5User: string;
  socks5Pass: string;
};

/** Split a saved `proxy` object into the flat form fields (single source for
 *  the blank / edit form; null → all fields at their defaults). */
export function splitProxy(proxy: WsProxyConfig | null): ProxyFormFields {
  return {
    proxyEnabled: !!proxy,
    proxyKind: proxy?.kind ?? "http",
    proxyHost: proxy?.host ?? "",
    proxyPort: proxy?.port ?? DEFAULT_SOCKS_PORT,
    proxyUser: proxy?.username ?? "",
    proxyPass: proxy?.password ?? "",
  };
}

/** Split a saved `socks5Tunnel` into the flat form fields. */
export function splitSocks5Tunnel(
  tunnel: WsSocks5Tunnel | null | undefined,
): Socks5FormFields {
  return {
    socks5Enabled: !!tunnel,
    socks5Port: tunnel?.port ?? DEFAULT_SOCKS_PORT,
    socks5User: tunnel?.username ?? "",
    socks5Pass: tunnel?.password ?? "",
  };
}

/** Reassemble the flat proxy fields into a `WsProxyConfig`, or null when
 *  disabled. Ports are normalized (empty / 0 / invalid fall back to the
 *  default, avoiding NaN serialization errors). */
export function joinProxy(flat: ProxyFormFields): WsProxyConfig | null {
  if (!flat.proxyEnabled) return null;
  return {
    kind: flat.proxyKind,
    host: flat.proxyHost,
    port: Number(flat.proxyPort) || DEFAULT_SOCKS_PORT,
    username: flat.proxyUser,
    password: flat.proxyPass,
  };
}

/** Reassemble the flat SOCKS5 fields into a `WsSocks5Tunnel`, or undefined
 *  when disabled. Ports are normalized like [`joinProxy`]. */
export function joinSocks5Tunnel(
  flat: Socks5FormFields,
): WsSocks5Tunnel | undefined {
  if (!flat.socks5Enabled) return undefined;
  return {
    port: Number(flat.socks5Port) || DEFAULT_SOCKS_PORT,
    username: flat.socks5User,
    password: flat.socks5Pass,
  };
}

/** The effective SSH password: the form's value, falling back to the saved
 *  server's when editing (a blank form password preserves the saved one).
 *  Shared by `updateServer` and the form's test/install flows. */
export function effectivePassword(inputPwd: string, savedPwd: string): string {
  return inputPwd || savedPwd;
}

/** The shape `GET /api/config` (and `/api/config/import`) answers with: the
 *  persisted sections, tolerantly typed because the caller normalizes them. */
type SettingsPayload = {
  servers?: Array<WsServerConfig & { id: string }>;
  local?: Parameters<typeof localSettings>[0];
  snippets?: CommandSnippet[];
  totpEnabled?: boolean;
  dangerGuard?: Partial<DangerGuardConfig> | null;
};

/** Normalize the settings payload from the API. Every section the store holds
 *  must be carried through here — this rebuilds the whole object, so a section
 *  left out is silently dropped from the store (已知坑 81). */
function normalizeSettings(value: SettingsPayload): ServerSettings {
  const configs = Array.isArray(value.servers)
    ? value.servers.map(serverConfig)
    : [];
  // A snippet without a usable id or command is not renderable: drop it here
  // rather than letting an empty card into the sidebar.
  const snippets = (Array.isArray(value.snippets) ? value.snippets : [])
    .filter(
      (s): s is CommandSnippet =>
        Boolean(s) && typeof s.command === "string" && s.command.trim() !== "",
    )
    .map((s) => ({ id: s.id || uuid(), command: s.command }));
  return {
    servers: configs,
    local: localSettings(value.local),
    snippets,
    totpEnabled: Boolean(value.totpEnabled),
    dangerGuard: normalizeDangerGuard(value.dangerGuard),
  };
}

/** Tail of the write chain: every mutation runs after the previous one has
 *  finished (see [`mutate`]). */
let writeQueue: Promise<unknown> = Promise.resolve();

/** Run `task` after all previously queued writes, keeping the chain alive even
 *  when a task rejects (the caller still sees the rejection). */
function enqueueWrite<T>(task: () => Promise<T>): Promise<T> {
  const run = writeQueue.then(task);
  writeQueue = run.then(
    () => {},
    () => {},
  );
  return run;
}

/** `PUT /api/config` + adopt the result as the store value.
 *
 *  Only ever called from [`mutate`]: the payload is the full intended state,
 *  and the server merges it section-wise (known pitfalls 81/109). */
async function persist(next: ServerSettings): Promise<void> {
  await request<void>("/api/config", {
    method: "PUT",
    body: JSON.stringify(next),
  });
  serverStore.set(next);
}

/** Apply one mutation to the live store, then persist it — **serialized**.
 *
 *  Every write used to do "read the store → build the next state → PUT → set
 *  the store". Two of them running at once (e.g. an async `setServerSystem`
 *  from a `serverInfo` probe while the user saves or deletes a server) each
 *  built their payload from the same snapshot, so whichever PUT landed last
 *  silently dropped the other's change. Now the read *and* the write happen
 *  inside the queue, so each task sees the state the previous one stored.
 *
 *  `build` returns `{ next, result }`; returning `next: null` means "nothing to
 *  change" (no request is sent at all). */
function mutate<T>(
  build: (current: ServerSettings) => {
    next: ServerSettings | null;
    result: T;
  },
): Promise<T> {
  return enqueueWrite(async () => {
    const { next, result } = build(get(serverStore));
    if (next) await persist(next);
    return result;
  });
}

/** Load the authenticated configuration.
 *
 *  Runs through the same queue as the writes: the store is replaced wholesale
 *  here, so a load racing a save/delete would otherwise be able to drop the
 *  in-flight mutation (or be dropped by it).
 *
 *  One-time migration: when the server store is still empty and the old
 *  browser store (`sshx-servers-store`) still holds servers, they are
 *  decrypted and imported via `/api/config/import` before the key is cleared.
 *  Otherwise the server-side settings are used as-is. */
export function loadServers(): Promise<void> {
  return enqueueWrite(async () => {
    const remote = await request<SettingsPayload>("/api/config");
    if (remote.servers?.length) {
      clearLegacyServers();
      serverStore.set(normalizeSettings(remote));
      return;
    }
    const legacy = await readLegacyServers();
    if (legacy) {
      const imported = await request<SettingsPayload>("/api/config/import", {
        method: "POST",
        body: JSON.stringify({
          servers: legacy.map((s) => serverConfig({ ...s })),
        }),
      });
      clearLegacyServers();
      serverStore.set(normalizeSettings(imported));
      return;
    }
    // No remote servers and no legacy store: the (already-empty) server list is
    // correct, but the store must still adopt the payload — it also carries the
    // 「本机」设置, which would otherwise stay at its defaults on an instance with
    // no servers at all (i.e. exactly the fresh install that configures them
    // first). See 已知坑 81.
    clearLegacyServers();
    serverStore.set(normalizeSettings(remote));
  });
}

/** Add and persist a server configuration. */
export async function addServer(input: ServerInput): Promise<ServerConfig> {
  return mutate((current) => {
    const config = serverConfig({ id: uuid(), ...input });
    return {
      next: { ...current, servers: [...current.servers, config] },
      result: config,
    };
  });
}

/** Update a server. An empty password preserves the current SSH password. */
export async function updateServer(
  id: string,
  input: ServerInput,
): Promise<void> {
  await mutate((current) => {
    const existing = current.servers.find((server) => server.id === id);
    if (!existing) throw new Error(tr("session.serverNotFound"));
    const updated = serverConfig({
      id,
      name: input.name || input.host,
      host: input.host,
      port: input.port,
      username: input.username,
      password: effectivePassword(input.password, existing.password),
      encoding: input.encoding || existing.encoding,
      hosts: input.hosts ?? existing.hosts,
      proxy: input.proxy,
      macs: input.macs ?? existing.macs,
      startup: input.startup ?? existing.startup,
      startupDir: input.startupDir ?? existing.startupDir ?? "",
      group: input.group ?? existing.group ?? "",
      env: input.env ?? existing.env ?? "",
      note: input.note ?? existing.note ?? "",
      authMethod: input.authMethod || existing.authMethod || "password",
      keyId: input.keyId ?? null,
      socks5Tunnel: input.socks5Tunnel,
      // Not part of the form: an edit must keep whatever the last probe found,
      // otherwise every save would flash the list's icon back to the fallback.
      system: existing.system ?? null,
    });
    return {
      next: {
        ...current,
        servers: current.servers.map((server) =>
          server.id === id ? updated : server,
        ),
      },
      result: undefined,
    };
  });
}

/** Replace a saved server's probed architecture/distribution and persist it.
 *
 *  Called after a connection probe (the connection test, or a terminal's
 *  `serverInfo` message). The whole store goes back for the same reason as
 *  [`updateLocalSettings`] — `PUT /api/config` is a partial merge.
 *
 *  A no-op when the row is gone (the server was deleted while a probe was in
 *  flight) or the value is unchanged, so a chatty probe does not rewrite the
 *  encrypted config on every terminal open. */
export async function setServerSystem(
  id: string,
  system: WsSystemInfo,
): Promise<void> {
  await mutate((current) => {
    const existing = current.servers.find((server) => server.id === id);
    // Gone (deleted while the probe was in flight) or unchanged: nothing to
    // write. The no-op is decided inside the queue, against the state the
    // previous write left behind.
    if (!existing || sameSystem(existing.system, system)) {
      return { next: null, result: undefined };
    }
    return {
      next: {
        ...current,
        servers: current.servers.map((server) =>
          server.id === id ? { ...server, system } : server,
        ),
      },
      result: undefined,
    };
  });
}

/** Find the saved server id for a `user@host:port` target (the key the WS
 *  probe replies and `/api/test-connection` are addressed by). */
export function serverIdForTarget(target: string): string | null {
  const found = get(serverStore).servers.find(
    (server) => serverTargetKey(server) === target,
  );
  return found?.id ?? null;
}

/** Whether two probe results describe the same target (all four fields). */
function sameSystem(
  a: WsSystemInfo | null | undefined,
  b: WsSystemInfo,
): boolean {
  if (!a) return false;
  return (
    a.arch === b.arch &&
    a.machine === b.machine &&
    a.distro === b.distro &&
    a.distroName === b.distroName
  );
}

/** Delete a server. */
export async function deleteServer(id: string): Promise<void> {
  await mutate((current) => ({
    next: {
      ...current,
      servers: current.servers.filter((server) => server.id !== id),
    },
    result: undefined,
  }));
}

/** Replace the 「本机」设置. The full store (servers included) is sent back so
 *  the server-side partial merge keeps both sections intact (已知坑 81). */
export async function updateLocalSettings(local: LocalSettings): Promise<void> {
  await mutate((current) => ({
    next: { ...current, local },
    result: undefined,
  }));
}

/** Update the high-risk terminal command guard settings and persist. */
export async function updateDangerGuard(
  dangerGuard: DangerGuardConfig,
): Promise<void> {
  await mutate((current) => ({
    next: { ...current, dangerGuard },
    result: undefined,
  }));
}

/** Update the local `totpEnabled` flag after toggling TOTP via `/api/totp/*`. */
export function setTotpEnabledState(enabled: boolean): void {
  serverStore.update((current) => ({ ...current, totpEnabled: enabled }));
}

/** Append a saved command snippet and persist it. The whole store goes back for
 *  the same reason as [`updateLocalSettings`]: `PUT /api/config` is a partial
 *  merge, and a payload that omits a section must not be the one that drops it
 *  (已知坑 81). Resolves the stored snippet (it carries the generated id). */
export async function addSnippet(command: string): Promise<CommandSnippet> {
  return mutate((current) => {
    const snippet: CommandSnippet = { id: uuid(), command };
    return {
      next: { ...current, snippets: [...current.snippets, snippet] },
      result: snippet,
    };
  });
}

/** Replace one saved snippet's command in place and persist. Keeps the id so a
 *  card being edited stays the same card (and so any toast/undo referencing the
 *  old text still resolves). The whole store goes back for the same reason as
 *  [`addSnippet`] (已知坑 81). */
export async function updateSnippet(
  id: string,
  command: string,
): Promise<void> {
  await mutate((current) => {
    if (!current.snippets.some((snippet) => snippet.id === id)) {
      return { next: null, result: undefined };
    }
    return {
      next: {
        ...current,
        snippets: current.snippets.map((snippet) =>
          snippet.id === id ? { ...snippet, command } : snippet,
        ),
      },
      result: undefined,
    };
  });
}

/** Delete one saved snippet by id and persist. Deleting the last snippet sends
 *  an explicit empty list — the server distinguishes that from "section
 *  omitted", so the deletion sticks (see `config.rs::SaveSettingsRequest`). */
export async function deleteSnippet(id: string): Promise<void> {
  await mutate((current) => ({
    next: {
      ...current,
      snippets: current.snippets.filter((snippet) => snippet.id !== id),
    },
    result: undefined,
  }));
}

/** Put a deleted snippet back at the position it had, for the delete toast's
 *  undo action. Re-inserted by index (not appended) so undo restores the list
 *  the user was looking at instead of moving the card to the end. */
export async function restoreSnippet(
  snippet: CommandSnippet,
  index: number,
): Promise<void> {
  await mutate((current) => {
    if (current.snippets.some((s) => s.id === snippet.id)) {
      return { next: null, result: undefined };
    }
    const snippets = [...current.snippets];
    snippets.splice(Math.max(0, Math.min(index, snippets.length)), 0, snippet);
    return { next: { ...current, snippets }, result: undefined };
  });
}

/** Duplicate a server, appending a visible copy suffix. */
export async function duplicateServer(
  id: string,
): Promise<ServerConfig | null> {
  return mutate((current) => {
    const source = current.servers.find((server) => server.id === id);
    if (!source) return { next: null, result: null };
    const copy: ServerConfig = {
      ...source,
      id: uuid(),
      name: `${source.name}${tr("common.copySuffix")}`,
      hosts: source.hosts.map((host) => ({ ...host })),
      proxy: source.proxy ? { ...source.proxy } : null,
    };
    return {
      next: { ...current, servers: [...current.servers, copy] },
      result: copy,
    };
  });
}

/** Reorder the saved server list to match `order` (an array of server ids).
 *  Updates the store immediately before persisting so the FLIP drag animation
 *  never snaps back for a frame while the PUT is in flight; rolls back on
 *  error. */
export async function reorderServers(order: string[]): Promise<void> {
  const prev = get(serverStore);
  const byId = new Map(prev.servers.map((s) => [s.id, s]));
  const reordered: ServerConfig[] = [];
  for (const id of order) {
    const s = byId.get(id);
    if (s) {
      reordered.push(s);
      byId.delete(id);
    }
  }
  for (const rest of byId.values()) reordered.push(rest);
  if (
    reordered.length === prev.servers.length &&
    reordered.every((s, i) => s.id === prev.servers[i].id)
  ) {
    return;
  }
  serverStore.set({ ...prev, servers: reordered });
  try {
    await mutate((current) => {
      const map = new Map(current.servers.map((s) => [s.id, s]));
      const nextServers: ServerConfig[] = [];
      for (const id of order) {
        const s = map.get(id);
        if (s) {
          nextServers.push(s);
          map.delete(id);
        }
      }
      for (const rest of map.values()) nextServers.push(rest);
      return {
        next: { ...current, servers: nextServers },
        result: undefined,
      };
    });
  } catch (err) {
    serverStore.set(prev);
    throw err;
  }
}

/** Move a server into `group` (empty string = ungrouped) and optionally apply
 *  a new list `order` atomically without touching credentials or other fields. */
export async function moveServerToGroup(
  id: string,
  group: string,
  order?: string[],
): Promise<void> {
  const prev = get(serverStore);
  const trimmedGroup = group.trim();
  const apply = (list: ServerConfig[]): ServerConfig[] => {
    const map = new Map(list.map((s) => [s.id, s]));
    const nextList: ServerConfig[] = [];
    if (order && order.length > 0) {
      for (const sid of order) {
        const s = map.get(sid);
        if (s) {
          nextList.push(s.id === id ? { ...s, group: trimmedGroup } : s);
          map.delete(sid);
        }
      }
      for (const rest of map.values()) {
        nextList.push(rest.id === id ? { ...rest, group: trimmedGroup } : rest);
      }
      return nextList;
    }
    return list.map((s) => (s.id === id ? { ...s, group: trimmedGroup } : s));
  };
  const optimistic = apply(prev.servers);
  serverStore.set({ ...prev, servers: optimistic });
  try {
    await mutate((current) => ({
      next: { ...current, servers: apply(current.servers) },
      result: undefined,
    }));
  } catch (err) {
    serverStore.set(prev);
    throw err;
  }
}

/** Test an (possibly unsaved) server configuration by having the server open an
 *  SSH transport connection and authenticate. Resolves to the server's message
 *  plus the architecture/distribution it probed **on that connection** (`null`
 *  when the probe could not run) — that is what makes the list's icon update on
 *  测试连接, i.e. before the server is ever saved (坑 109). Throws with a
 *  readable reason on failure; a host-key change throws an `ApiError` whose
 *  body carries both fingerprints (已知坑 80). */
export async function testServerConnection(
  server: ServerInput,
): Promise<TestConnectionResult> {
  return request<TestConnectionResult>("/api/test-connection", {
    method: "POST",
    body: JSON.stringify({ server }),
  });
}

/** What `POST /api/test-connection` answers with. */
export type TestConnectionResult = {
  message: string;
  /** Probed architecture + distribution of the target, when it could be read. */
  system?: WsSystemInfo | null;
};

/** Architecture + distribution of the machine running sshweb-server, for the
 *  「本机」 row of the server list. Read from `/etc/os-release` server-side. */
export async function fetchLocalSystem(): Promise<WsSystemInfo> {
  return request<WsSystemInfo>("/api/system");
}

/** Drop a target's recorded SSH host key fingerprint, so the next connection is
 *  treated as a first connect and records whatever the server presents
 *  (已知坑 80) — the "重新信任" action.
 *
 *  `target` is the `user@host:port` form fingerprints are stored under, i.e.
 *  exactly what `serverTargetKey` returns. Only call this after the user has
 *  seen both fingerprints and confirmed the change is expected. */
export async function forgetHostKey(target: string): Promise<void> {
  await request<void>("/api/host-keys/forget", {
    method: "POST",
    body: JSON.stringify({ target }),
  });
}
