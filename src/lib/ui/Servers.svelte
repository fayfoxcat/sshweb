<script lang="ts">
  import { createEventDispatcher, onMount } from "svelte";
  import {
    ChevronDownIcon,
    CopyIcon,
    EditIcon,
    FolderIcon,
    PlusIcon,
    ServerIcon,
    TerminalIcon,
    TrashIcon,
    ZapIcon,
  } from "$lib/icons";

  import type { WsServerConfig, WsSystemInfo } from "$lib/protocol";
  import { archLabel, archTitle, distroTitle } from "$lib/distro";
  import { DEFAULT_SSH_PORT, DEFAULT_SOCKS_PORT } from "$lib/constants";
  import {
    addServer,
    deleteServer,
    duplicateServer,
    effectivePassword,
    fetchLocalSystem,
    joinProxy,
    joinSocks5Tunnel,
    moveServer,
    servers,
    serverTargetKey,
    setServerSystem,
    splitProxy,
    splitSocks5Tunnel,
    testServerConnection,
    toWsServerConfig,
    updateServer,
    type ServerConfig,
    type ServerInput,
    type ProxyFormFields,
    type Socks5FormFields,
  } from "$lib/connections";
  import { TERMINAL_ENCODINGS } from "$lib/encoding";
  import { hostKeyPrompt, hostKeyPromptFrom } from "$lib/hostkey";
  import { lang, t, type MessageKey } from "$lib/i18n";
  import { createKey, installKey, keys } from "$lib/keys";
  import { makeToast, toastError } from "$lib/toast";
  import { copyText } from "$lib/clipboard";
  import {
    loadProxies,
    LOCAL_PROXY_KEY,
    proxies,
    startLocalProxy,
    startProxy,
    stopProxy,
    type ProxyStatus,
  } from "$lib/proxies";
  import { sidebarResize } from "./dragResize";
  import { createReorderDnd, draggable, droppable } from "./dnd";
  import OverlayMenu from "./OverlayMenu.svelte";
  import ConfirmDialog from "./ConfirmDialog.svelte";
  import PromptDialog from "./PromptDialog.svelte";
  import JumpAuthInput from "./JumpAuthInput.svelte";
  import StartupSnippet from "./StartupSnippet.svelte";
  import LocalSettingsDialog from "./LocalSettingsDialog.svelte";
  import DistroIcon from "./DistroIcon.svelte";
  import Sidebar from "./Sidebar.svelte";

  const dispatch = createEventDispatcher<{
    connect: WsServerConfig;
    openSftp: string;
    connectLocal: void;
    openLocalSftp: void;
  }>();

  /** Available MAC (message authentication code) algorithms. */
  const MAC_ALGORITHMS = [
    "hmac-sha2-512-etm",
    "hmac-sha2-256-etm",
    "hmac-sha2-512",
    "hmac-sha2-256",
    "hmac-sha1",
    "hmac-sha1-96",
    "hmac-md5",
  ];

  /** Available terminal encodings. */
  const ENCODINGS = TERMINAL_ENCODINGS;

  /** Add/edit form state. The proxy / SOCKS5 tunnel objects are split into
   *  per-input fields (`ProxyFormFields` / `Socks5FormFields`) and reassembled
   *  by `buildInput()` via `joinProxy` / `joinSocks5Tunnel`. */
  type ServerForm = Omit<ServerInput, "proxy" | "socks5Tunnel"> &
    ProxyFormFields &
    Socks5FormFields;

  /** Descriptor for a plain add/edit form field, rendered by the `{#each}`
   *  grids below. `key` binds `form[key]` (text/number/password inputs);
   *  `select` picks one of the fixed-option selects. `labelKey` /
   *  `placeholderKey` are literal dictionary keys (not `string`), so a typo in
   *  the tables below fails `npm run check` instead of falling back to the raw
   *  key at runtime. */
  type FieldSpec = {
    key?: string;
    labelKey: MessageKey;
    type?: "text" | "number" | "password";
    placeholder?: string;
    placeholderKey?: MessageKey;
    min?: number;
    max?: number;
    select?: "auth" | "encoding" | "proxyKind";
  };

  /** 密钥下拉框可用宽度(经 `bind:clientWidth` 绑定),用于按宽度截断指纹。 */
  let keySelectWidth = $state(0);
  /** 按下拉框宽度动态计算指纹可显示字符数。 */
  let keyFpMax = $derived(Math.max(8, Math.floor((keySelectWidth - 48) / 7)));

  /** 字段网格手动取值入口(见坑 43):runes 下 `bind:value` 已可与动态 `type` 同用(编译无告警),
   *  这里仍用 `value`+`oninput` 只为把 string→number 转换收口到本函数单点;
   *  `spec.type === "number"` 返回 Number(value)(port 等 u16 字段),勿混用 bind:value 丢转换。 */
  function inputValue(event: Event, spec: FieldSpec): string | number {
    const value = (event.currentTarget as HTMLInputElement).value;
    return spec.type === "number" ? Number(value) : value;
  }

  /** Compact fingerprint for the key dropdown. */
  function shortFingerprint(fp: string, max: number): string {
    return fp.length > max ? `${fp.slice(0, max)}…` : fp;
  }

  // Form dialog state for adding/editing a server.
  let editing = $state<ServerConfig | null>(null);
  let formOpen = $state(false);
  /** The add/edit form. `Record<string, any>` intersection lets the
   *  descriptor-driven field grids index `form[spec.key]`. */
  let form = $state<ServerForm & Record<string, any>>(blankForm());
  let macMenuOpen = $state(false);
  let keyNameOpen = $state(false);
  let installPwdOpen = $state(false);
  let testing = $state(false);
  /** Architecture + distribution probed by the last 测试连接 of this form
   *  (坑 109). Kept on the side because `ServerInput` deliberately has no
   *  `system` field: the add flow carries it from here into `addServer`, and
   *  editing writes it straight through with `setServerSystem`. */
  let formSystem = $state<WsSystemInfo | null>(null);
  /** 「本机」设置对话框(已知坑 81)。本机没有服务器配置,只有这一份四项设置。 */
  let localSettingsOpen = $state(false);
  /** Architecture + distribution of the sshweb host itself, for the 「本机」
   *  row (坑 109). Loaded once when the panel mounts; `null` until then and on
   *  failure, where the row simply shows the fallback icon. */
  let localSystem = $state<WsSystemInfo | null>(null);

  /** Basic connection fields. */
  const BASIC_FIELDS: FieldSpec[] = [
    {
      key: "name",
      labelKey: "servers.labelName",
      placeholderKey: "servers.phName",
    },
    { key: "host", labelKey: "servers.labelHost", placeholder: "192.168.1.10" },
    {
      key: "port",
      labelKey: "servers.labelPort",
      type: "number",
      min: 1,
      max: 65535,
    },
    { key: "username", labelKey: "servers.labelUser", placeholder: "root" },
    { select: "auth", labelKey: "servers.authMethod" },
    { select: "encoding", labelKey: "servers.labelEncoding" },
  ];

  /** 连接代理 (出站) 字段。 */
  const PROXY_FIELDS: FieldSpec[] = [
    { select: "proxyKind", labelKey: "servers.proxyType" },
    {
      key: "proxyHost",
      labelKey: "servers.labelHost",
      placeholder: "127.0.0.1",
    },
    {
      key: "proxyPort",
      labelKey: "servers.labelPort",
      type: "number",
      min: 1,
      max: 65535,
    },
    { key: "proxyUser", labelKey: "servers.proxyUser" },
    { key: "proxyPass", labelKey: "servers.proxyPass", type: "password" },
  ];

  /** SOCKS5 隧道 (入站) 字段。 */
  const SOCKS5_FIELDS: FieldSpec[] = [
    {
      key: "socks5Port",
      labelKey: "servers.socks5Port",
      type: "number",
      min: 1,
      max: 65535,
      placeholder: String(DEFAULT_SOCKS_PORT),
    },
    {
      key: "socks5User",
      labelKey: "servers.socks5User",
      placeholderKey: "servers.socks5UserPlaceholder",
    },
    { key: "socks5Pass", labelKey: "servers.socks5Pass", type: "password" },
  ];

  /** Blank form values for adding a new server. */
  function blankForm(): ServerForm {
    return {
      name: "",
      host: "",
      port: DEFAULT_SSH_PORT,
      username: "",
      password: "",
      encoding: "utf-8",
      hosts: [],
      ...splitProxy(null),
      ...splitSocks5Tunnel(undefined),
      macs: [...MAC_ALGORITHMS],
      startup: "",
      startupDir: "",
      authMethod: "password",
      keyId: "",
    };
  }

  function startAdd() {
    editing = null;
    form = blankForm();
    formSystem = null;
    formOpen = true;
  }

  /** Validate the form's required connection fields. */
  function formError(): string | null {
    if (!form.host || !form.username) {
      return t($lang, "servers.errHostUser");
    }
    if (form.authMethod === "key" && !form.keyId) {
      return t($lang, "servers.errKeyRequired");
    }
    return null;
  }

  function startEdit(server: ServerConfig) {
    editing = server;
    formSystem = server.system ?? null;
    form = {
      ...blankForm(),
      name: server.name,
      host: server.host,
      port: server.port,
      username: server.username,
      password: server.password,
      encoding: server.encoding || "utf-8",
      hosts: server.hosts ?? [],
      ...splitProxy(server.proxy),
      ...splitSocks5Tunnel(server.socks5Tunnel),
      macs: (server.macs ?? []).length > 0 ? server.macs : [...MAC_ALGORITHMS],
      startup: server.startup ?? "",
      startupDir: server.startupDir ?? "",
      authMethod: (server.authMethod as "password" | "key") || "password",
      keyId: server.keyId ?? "",
    };
    formOpen = true;
  }

  function cancelForm() {
    formOpen = false;
    editing = null;
    formSystem = null;
  }

  /** Toggle a MAC algorithm in the selection, preserving order. */
  function toggleMac(algo: string) {
    if (form.macs.includes(algo)) {
      form.macs = form.macs.filter((m) => m !== algo);
    } else {
      form.macs = [...form.macs, algo];
    }
  }

  /** Collect the current form values into a server input. */
  function buildInput(): ServerInput {
    return {
      name: form.name,
      host: form.host,
      port: form.port,
      username: form.username,
      password: form.password,
      encoding: form.encoding,
      hosts: form.hosts,
      proxy: joinProxy(form),
      socks5Tunnel: joinSocks5Tunnel(form),
      macs: form.macs,
      startup: form.startup,
      startupDir: form.startupDir,
      authMethod: form.authMethod,
      keyId: form.keyId,
    };
  }

  /** Copy the selected key's public part to the clipboard. */
  async function copyPublicKey() {
    const key = $keys.find((k) => k.id === form.keyId);
    if (!key) {
      makeToast({ kind: "error", message: t($lang, "servers.errKeyRequired") });
      return;
    }
    const ok = await copyText(key.publicKey);
    makeToast({
      kind: ok ? "success" : "error",
      message: ok
        ? t($lang, "servers.keyCopyOk")
        : t($lang, "servers.keyCopyFail"),
    });
  }

  /** Generate a new server-side key and select it. */
  async function doGenerateKey(raw: string) {
    keyNameOpen = false;
    try {
      const key = await createKey(raw.trim());
      form.keyId = key.id;
      makeToast({
        kind: "success",
        message: t($lang, "servers.keyGenOk", { name: key.name }),
      });
    } catch (err) {
      makeToast({
        kind: "error",
        message: t($lang, "servers.keyGenFail", {
          error: (err as Error).message,
        }),
      });
    }
  }

  /** Install the selected key's public part onto the target server. */
  async function doInstall(password: string) {
    installPwdOpen = false;
    try {
      const input = buildInput();
      if (input.authMethod !== "key" && password) {
        input.password = password;
      }
      const message = await installKey(input, form.keyId);
      makeToast({ kind: "success", message });
    } catch (err) {
      toastError(err);
    }
  }

  /** Toast the form's validation error and report whether it is invalid. */
  function guardForm(): boolean {
    const error = formError();
    if (error) {
      makeToast({ kind: "error", message: error });
      return true;
    }
    return false;
  }

  function resolvedPassword(): string {
    return effectivePassword(form.password, editing?.password ?? "");
  }

  function guardPassword(): boolean {
    if (form.authMethod === "password" && !resolvedPassword()) {
      makeToast({ kind: "error", message: t($lang, "servers.errPassword") });
      return true;
    }
    return false;
  }

  function startInstall() {
    if (guardForm()) return;
    if (form.authMethod === "key") {
      doInstall("");
      return;
    }
    const saved = resolvedPassword();
    if (saved) {
      doInstall(saved);
    } else {
      installPwdOpen = true;
    }
  }

  async function testConnection() {
    if (guardForm()) return;
    const cfg = buildInput();
    if (form.authMethod === "password") {
      if (guardPassword()) return;
      cfg.password = resolvedPassword();
    }
    testing = true;
    try {
      const result = await testServerConnection(cfg);
      makeToast({ kind: "success", message: result.message });
      // The probe ran on this very connection, so the list's icon and arch
      // chip can be right *before* the server is ever saved (坑 109). Keep the
      // value for the add flow (the row does not exist yet); when editing, the
      // row already exists, so write it straight through.
      formSystem = result.system ?? null;
      if (formSystem && editing) void setServerSystem(editing.id, formSystem);
    } catch (err) {
      // A changed host key has its own dialog carrying both fingerprints — a
      // toast would only repeat the text with no way forward (已知坑 80).
      const prompt = hostKeyPromptFrom(err);
      if (prompt) {
        hostKeyPrompt.set(prompt);
      } else {
        toastError(err);
      }
    } finally {
      testing = false;
    }
  }

  async function submitForm() {
    if (guardForm()) return;
    if (!editing && guardPassword()) return;
    const input = buildInput();
    // A failed write must not close the dialog or clear the form: the user
    // would lose every field they just typed and get nothing but a toast. The
    // success path (and its toasts) is unchanged.
    try {
      if (editing) {
        await updateServer(editing.id, input);
        makeToast({
          kind: "success",
          message: t($lang, "servers.updated", { name: form.name }),
        });
      } else {
        const added = await addServer(input);
        // A 测试连接 done before saving probed the target already; carry that
        // value onto the new row so the list shows the right icon at once
        // (坑 109). Without it the row starts with the fallback icon until the
        // first terminal connect.
        if (formSystem) void setServerSystem(added.id, formSystem);
        makeToast({
          kind: "success",
          message: t($lang, "servers.added", { name: form.name }),
        });
      }
    } catch (err) {
      toastError(err);
      return;
    }
    cancelForm();
  }

  function connectTo(server: ServerConfig) {
    dispatch("connect", toWsServerConfig(server));
  }

  function browseSftp(server: ServerConfig) {
    dispatch("openSftp", server.id);
  }

  let deleteTarget = $state<ServerConfig | null>(null);

  function requestDelete(server: ServerConfig) {
    deleteTarget = server;
  }

  async function confirmDelete() {
    if (!deleteTarget) return;
    const target = deleteTarget;
    // Keep the confirmation open on failure: closing it would suggest the row
    // is gone while the server still has it (and the list would not change).
    try {
      await deleteServer(target.id);
    } catch (err) {
      toastError(err);
      return;
    }
    makeToast({
      kind: "info",
      message: t($lang, "servers.deleted", { name: target.name }),
    });
    deleteTarget = null;
  }

  /** Duplicate the server, creating a copy with a "副本" suffix. */
  async function copyServer(server: ServerConfig) {
    let copy: ServerConfig | null;
    try {
      copy = await duplicateServer(server.id);
    } catch (err) {
      toastError(err);
      return;
    }
    if (copy) {
      makeToast({
        kind: "success",
        message: t($lang, "servers.duplicated", { name: copy.name }),
      });
    }
  }

  // ---- SOCKS5 隧道开关(列表快捷启停,运行时仅内存) ------------------------
  function proxyOf(server: ServerConfig): ProxyStatus | undefined {
    return $proxies.find((p) => p.serverKey === serverTargetKey(server));
  }

  function proxyDisabled(server: ServerConfig): boolean {
    return !server.socks5Tunnel;
  }

  async function toggleProxy(server: ServerConfig) {
    if (proxyDisabled(server)) return;
    const status = proxyOf(server);
    if (status) {
      try {
        await stopProxy(status.serverKey);
        makeToast({
          kind: "info",
          message: t($lang, "servers.socks5Stopped", { name: server.name }),
        });
      } catch (err) {
        toastError(err);
      }
      return;
    }
    try {
      const started = await startProxy(
        toWsServerConfig(server),
        server.socks5Tunnel?.port ?? DEFAULT_SOCKS_PORT,
      );
      makeToast({
        kind: "success",
        message: t($lang, "servers.socks5Started", {
          name: server.name,
          port: started.port,
        }),
      });
    } catch (err) {
      toastError(err);
    }
  }

  // ---- 本机直连代理开关(与上面的服务器隧道各自独立) ----------------------
  // 用独立的 `toggleLocalProxy`/`localProxy`,不把 `proxyOf`/`toggleProxy` 改成
  // 收 `ServerConfig`：本机根本没有 `ServerConfig`,而那两个是服务器行的热路径。
  let localProxy = $derived(
    $proxies.find((p) => p.serverKey === LOCAL_PROXY_KEY),
  );

  function localProxyDisabled(): boolean {
    return !$servers.local.socks5Tunnel;
  }

  async function toggleLocalProxy() {
    if (localProxyDisabled()) return;
    if (localProxy) {
      try {
        await stopProxy(LOCAL_PROXY_KEY);
        makeToast({
          kind: "info",
          message: t($lang, "servers.socks5DirectStopped"),
        });
      } catch (err) {
        toastError(err);
      }
      return;
    }
    try {
      const started = await startLocalProxy($servers.local.socks5Tunnel);
      makeToast({
        kind: "success",
        message: t($lang, "servers.socks5DirectStarted", {
          port: started.port,
        }),
      });
    } catch (err) {
      toastError(err);
    }
  }

  // 面板每次打开时刷新隧道运行状态；「本机」那一行的架构/发行版也在这里读一次
  // (服务端读 `/etc/os-release`，坑 109)。失败就保持 `null` —— 行上会显示
  // Tux 兜底图标，不影响任何操作。
  onMount(() => {
    void loadProxies().catch(() => {});
    void fetchLocalSystem()
      .then((info) => (localSystem = info))
      .catch(() => {});
  });

  // ---- Drag-to-reorder ---------------------------------------------------
  const {
    over: serversOver,
    start: serversDragStart,
    end: serversDragEnd,
    overTarget: serversDragOver,
    leave: serversDragLeave,
    drop: serversDragDrop,
  } = createReorderDnd<string>();

  async function onRowDrop(server: ServerConfig) {
    const from = serversDragDrop();
    if (from === null || from === server.id) return;
    // A rejected reorder leaves the list exactly as it was, so the only thing
    // to do is say why (the row would otherwise look "stuck" for no reason).
    try {
      await moveServer(from, server.id);
    } catch (err) {
      toastError(err);
    }
  }
</script>

<Sidebar resize={sidebarResize} open showHandle={true}>
  <!-- Header -->
  <div class="flex items-center gap-2 border-b border-zinc-800 px-3 py-2">
    <ServerIcon size="16" class="text-zinc-400" />
    <span class="flex-1 text-sm font-medium text-zinc-200"
      >{t($lang, "servers.title")}</span
    >
    <button
      class="icon-btn"
      onclick={startAdd}
      title={t($lang, "servers.addTitle")}
    >
      <PlusIcon size="16" />
    </button>
  </div>

  <!-- Server list -->
  <div class="no-scrollbar flex-1 overflow-y-auto p-2">
    <div class="flex flex-col gap-2">
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <div
        class="flex items-center gap-2 rounded-md border border-emerald-900/40 bg-zinc-900 px-2.5 py-2"
        title={t($lang, "servers.localDesc")}
        ondblclick={() => dispatch("connectLocal")}
      >
        <span class="shrink-0" title={distroTitle(localSystem)}>
          <DistroIcon system={localSystem} />
        </span>
        <div class="min-w-0 flex-1">
          <p class="truncate text-sm text-zinc-200">
            {t($lang, "servers.local")}
          </p>
          <p
            class="flex min-w-0 items-center gap-1 truncate text-xs text-zinc-500"
          >
            {#if archLabel(localSystem)}
              <span
                class="shrink-0 rounded bg-zinc-800 px-1 text-[10px] leading-4 text-zinc-400"
                title={archTitle(localSystem)}>{archLabel(localSystem)}</span
              >
            {/if}
            <span class="truncate">{t($lang, "servers.localDesc")}</span>
          </p>
        </div>
        <!-- svelte-ignore a11y_no_static_element_interactions -->
        <div
          class="flex shrink-0 items-center gap-0.5"
          ondblclick={(event) => event.stopPropagation()}
        >
          <button
            class="icon-btn-sm text-sky-400 hover:bg-sky-900/40"
            title={t($lang, "servers.newLocal")}
            onclick={() => dispatch("connectLocal")}
          >
            <TerminalIcon size="14" />
          </button>
          <button
            class="icon-btn-sm text-yellow-400 hover:bg-yellow-900/40"
            title={t($lang, "servers.openLocal")}
            onclick={() => dispatch("openLocalSftp")}
          >
            <FolderIcon size="14" />
          </button>
          <button
            class="icon-btn-sm"
            title={t($lang, "servers.localEdit")}
            onclick={() => (localSettingsOpen = true)}
          >
            <EditIcon size="14" />
          </button>
          <!-- ⚡ 本机直连 SOCKS5 代理开关 -->
          <span
            title={localProxy
              ? t($lang, "servers.socks5DirectStop", { port: localProxy.port })
              : localProxyDisabled()
                ? t($lang, "servers.socks5DirectNeedConfig")
                : t($lang, "servers.socks5DirectStart")}
            class="inline-flex"
          >
            <button
              class="icon-btn-sm {localProxyDisabled()
                ? 'cursor-not-allowed opacity-40'
                : localProxy
                  ? '!text-emerald-300 !bg-emerald-900/40 hover:!bg-emerald-900/60'
                  : ''}"
              disabled={localProxyDisabled()}
              onclick={() => toggleLocalProxy()}
            >
              <ZapIcon size="14" />
            </button>
          </span>
        </div>
      </div>

      {#if $servers.servers.length === 0}
        <div class="p-4 text-center text-sm text-zinc-500">
          {t($lang, "servers.empty")}
        </div>
      {:else}
        {#each $servers.servers as server (server.id)}
          {@const proxy = $proxies.find(
            (p) => p.serverKey === serverTargetKey(server),
          )}
          <!-- svelte-ignore a11y_no_static_element_interactions -->
          <div
            class="group flex items-center gap-2 rounded-md border border-zinc-800 bg-zinc-900 px-2.5 py-2 transition-colors hover:bg-zinc-800 {$serversOver ===
            server.id
              ? 'border-indigo-500/70 shadow-[inset_2px_0_0_0_#6366f1]'
              : ''}"
            use:droppable={{
              onDragOver: () => serversDragOver(server.id),
              onDrop: () => {
                void onRowDrop(server);
              },
              onDragLeave: serversDragLeave,
            }}
            ondblclick={() => connectTo(server)}
          >
            <span
              draggable="true"
              class="cursor-grab transition-opacity hover:opacity-80 active:cursor-grabbing"
              title={t($lang, "servers.sortHint")}
              use:draggable={{
                key: server.id,
                onStart: () => serversDragStart(server.id),
                onEnd: serversDragEnd,
              }}
            >
              <DistroIcon system={server.system} />
            </span>
            <div class="min-w-0 flex-1">
              <div class="flex items-center gap-1.5">
                <p class="truncate text-sm text-zinc-200">{server.name}</p>
              </div>
              <p class="flex min-w-0 items-center gap-1 text-xs text-zinc-500">
                {#if archLabel(server.system)}
                  <span
                    class="shrink-0 rounded bg-zinc-800 px-1 text-[10px] leading-4 text-zinc-400"
                    title={archTitle(server.system)}
                    >{archLabel(server.system)}</span
                  >
                {/if}
                <span class="truncate" title={serverTargetKey(server)}
                  >{serverTargetKey(server)}</span
                >
              </p>
            </div>
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <div
              class="flex shrink-0 items-center gap-0.5"
              ondblclick={(event) => event.stopPropagation()}
            >
              <button
                class="icon-btn-sm text-sky-400 hover:bg-sky-900/40"
                title={t($lang, "servers.connect")}
                onclick={() => connectTo(server)}
              >
                <TerminalIcon size="14" />
              </button>
              <button
                class="icon-btn-sm text-yellow-400 hover:bg-yellow-900/40"
                title={t($lang, "servers.ftp")}
                onclick={() => browseSftp(server)}
              >
                <FolderIcon size="14" />
              </button>
              <button
                class="icon-btn-sm"
                title={t($lang, "servers.edit")}
                onclick={() => startEdit(server)}
              >
                <EditIcon size="14" />
              </button>
              <button
                class="icon-btn-sm"
                title={t($lang, "servers.copy")}
                onclick={() => copyServer(server)}
              >
                <CopyIcon size="14" />
              </button>
              <!-- ⚡ 隧道开关 -->
              <span
                title={proxy
                  ? t($lang, "servers.socks5StopAt", { port: proxy.port })
                  : proxyDisabled(server)
                    ? t($lang, "servers.socks5NeedConfig")
                    : t($lang, "servers.socks5Start")}
                class="inline-flex"
              >
                <button
                  class="icon-btn-sm {proxyDisabled(server)
                    ? 'cursor-not-allowed opacity-40'
                    : proxy
                      ? '!text-emerald-300 !bg-emerald-900/40 hover:!bg-emerald-900/60'
                      : ''}"
                  disabled={proxyDisabled(server)}
                  onclick={() => toggleProxy(server)}
                >
                  <ZapIcon size="14" />
                </button>
              </span>
              <button
                class="icon-btn-sm text-red-400 hover:bg-red-900/40"
                title={t($lang, "servers.delete")}
                onclick={() => requestDelete(server)}
              >
                <TrashIcon size="14" />
              </button>
            </div>
          </div>
        {/each}
      {/if}
    </div>
  </div>
</Sidebar>

<!-- Add / edit server form dialog -->
<OverlayMenu
  title={editing ? t($lang, "servers.editTitle") : t($lang, "servers.addTitle")}
  showCloseButton
  maxWidth={672}
  open={formOpen}
  on:close={cancelForm}
>
  <form
    class="flex flex-col gap-4"
    onsubmit={(event) => {
      event.preventDefault();
      void submitForm();
    }}
  >
    <div class="section">
      <div class="grid grid-cols-3 gap-3">
        {#each BASIC_FIELDS as f (f.labelKey)}
          {@const key = f.key}
          <label class="field">
            <span>{t($lang, f.labelKey)}</span>
            {#if f.select === "auth"}
              <select class="input-base" bind:value={form.authMethod}>
                <option value="password"
                  >{t($lang, "servers.authPassword")}</option
                >
                <option value="key">{t($lang, "servers.authKey")}</option>
              </select>
            {:else if f.select === "encoding"}
              <select class="input-base" bind:value={form.encoding}>
                {#each ENCODINGS as enc}
                  <option value={enc}>{enc}</option>
                {/each}
              </select>
            {:else if key}
              <input
                class="input-base"
                type={f.type ?? "text"}
                value={form[key]}
                oninput={(e) => (form[key] = inputValue(e, f))}
                min={f.min}
                max={f.max}
                placeholder={f.placeholder ??
                  (f.placeholderKey ? t($lang, f.placeholderKey) : undefined)}
              />
            {/if}
          </label>
        {/each}
      </div>

      {#if form.authMethod === "password"}
        <label class="field">
          <span>{t($lang, "servers.labelPassword")}</span>
          <input
            class="input-base"
            type="password"
            autocomplete="off"
            bind:value={form.password}
            placeholder={editing
              ? t($lang, "servers.keepPwd")
              : t($lang, "servers.sshPwd")}
          />
        </label>
      {:else}
        <!-- 密钥认证 -->
        <div class="flex flex-col gap-2">
          <div class="flex items-end gap-2">
            <label class="field min-w-0 flex-1">
              <span>{t($lang, "servers.labelKey")}</span>
              <select
                class="input-base"
                bind:value={form.keyId}
                bind:clientWidth={keySelectWidth}
              >
                <option value="">{t($lang, "servers.selectKey")}</option>
                {#each $keys as k}
                  <option value={k.id}
                    >{k.name} · {shortFingerprint(
                      k.fingerprint,
                      keyFpMax,
                    )}</option
                  >
                {/each}
              </select>
            </label>
            <button
              type="button"
              class="btn-mini"
              onclick={copyPublicKey}
              title={t($lang, "servers.copyPubkey")}
              >{t($lang, "servers.copyPubkey")}</button
            >
            <button
              type="button"
              class="btn-mini"
              onclick={() => (keyNameOpen = true)}
              title={t($lang, "servers.genKey")}
              >{t($lang, "servers.genKey")}</button
            >
            <button
              type="button"
              class="btn-mini"
              onclick={startInstall}
              title={t($lang, "servers.installKey")}
              >{t($lang, "servers.installKey")}</button
            >
          </div>
          {#if $keys.length === 0}
            <p class="text-xs text-zinc-500">{t($lang, "servers.noKeys")}</p>
          {/if}
        </div>
      {/if}
    </div>

    <div class="section">
      <label class="field">
        <span>{t($lang, "servers.startupDirLabel")}</span>
        <input
          class="input-base"
          bind:value={form.startupDir}
          placeholder={t($lang, "servers.startupDirPlaceholder")}
        />
      </label>
      <p class="section-desc">{t($lang, "servers.startupDirDesc")}</p>
    </div>

    <div class="section">
      <StartupSnippet bind:value={form.startup} />
    </div>

    <div class="section">
      <p class="section-title">{t($lang, "servers.mac")}</p>
      <div class="relative">
        <button
          type="button"
          class="input-base flex items-center pr-8"
          onclick={() => (macMenuOpen = !macMenuOpen)}
        >
          <span class="min-w-0 flex-1 truncate">
            {form.macs.length === MAC_ALGORITHMS.length
              ? t($lang, "servers.macAll")
              : form.macs.length === 0
                ? t($lang, "servers.macDefault")
                : t($lang, "servers.macSelected", { n: form.macs.length })}
          </span>
        </button>
        <ChevronDownIcon
          size="14"
          class="pointer-events-none absolute right-2.5 top-1/2 -translate-y-1/2 text-zinc-500"
        />
        {#if macMenuOpen}
          <div
            class="absolute left-0 right-0 top-full z-20 mt-1 max-h-48 overflow-y-auto rounded-md border border-zinc-700 bg-zinc-900 py-1 shadow-lg no-scrollbar"
          >
            {#each MAC_ALGORITHMS as algo}
              <label
                class="flex cursor-pointer items-center gap-2 px-3 py-1 text-sm text-zinc-300 hover:bg-zinc-800"
              >
                <input
                  type="checkbox"
                  class="accent-indigo-500"
                  checked={form.macs.includes(algo)}
                  onchange={() => toggleMac(algo)}
                />
                <span class="truncate font-mono text-xs">{algo}</span>
              </label>
            {/each}
          </div>
        {/if}
      </div>
    </div>

    <!-- 主机链 -->
    <div class="section">
      <div class="flex items-center justify-between">
        <div>
          <p class="section-title">{t($lang, "servers.chain")}</p>
          <p class="section-desc">{t($lang, "servers.chainDesc")}</p>
        </div>
        <button
          type="button"
          class="btn-secondary"
          onclick={() =>
            (form.hosts = [
              ...form.hosts,
              {
                host: "",
                port: DEFAULT_SSH_PORT,
                username: "",
                password: "",
              },
            ])}
        >
          {t($lang, "servers.chainAdd")}
        </button>
      </div>
      {#if form.hosts.length > 0}
        {#each form.hosts as jump, i (i)}
          <div class="jump-row">
            <input
              class="input-base min-w-0 flex-[3]"
              placeholder={t($lang, "servers.labelHost")}
              bind:value={jump.host}
            />
            <input
              class="input-base !w-[5.3rem] shrink-0"
              type="number"
              placeholder={t($lang, "servers.labelPort")}
              bind:value={jump.port}
            />
            <input
              class="input-base min-w-0 flex-[2]"
              placeholder={t($lang, "servers.labelUser")}
              bind:value={jump.username}
            />
            <div class="min-w-0 flex-[3]">
              <JumpAuthInput
                keys={$keys}
                bind:password={jump.password}
                bind:keyId={jump.keyId}
                placeholder={t($lang, "servers.jumpAuthPlaceholder")}
              />
            </div>
            <button
              type="button"
              class="icon-btn-sm shrink-0 text-red-400"
              onclick={() =>
                (form.hosts = form.hosts.filter((_, j) => j !== i))}
              title={t($lang, "servers.chainRemove")}
            >
              <TrashIcon size="14" />
            </button>
          </div>
        {/each}
      {:else}
        <p class="text-xs text-zinc-600">{t($lang, "servers.chainEmpty")}</p>
      {/if}
    </div>

    <!-- 连接代理 -->
    <div class="section">
      <label class="flex items-center gap-2">
        <input
          type="checkbox"
          class="accent-indigo-500"
          bind:checked={form.proxyEnabled}
        />
        <p class="section-title">{t($lang, "servers.proxy")}</p>
      </label>
      <p class="section-desc">{t($lang, "servers.proxyHint")}</p>
      {#if form.proxyEnabled}
        <div class="grid grid-cols-3 gap-3">
          {#each PROXY_FIELDS.slice(0, 3) as f (f.labelKey)}
            {@const key = f.key}
            <label class="field">
              <span>{t($lang, f.labelKey)}</span>
              {#if f.select === "proxyKind"}
                <select class="input-base" bind:value={form.proxyKind}>
                  <option value="http">HTTP</option>
                  <option value="socks5">SOCKS5</option>
                </select>
              {:else if key}
                <input
                  class="input-base"
                  type={f.type ?? "text"}
                  value={form[key]}
                  oninput={(e) => (form[key] = inputValue(e, f))}
                  min={f.min}
                  max={f.max}
                  placeholder={f.placeholder ??
                    (f.placeholderKey ? t($lang, f.placeholderKey) : undefined)}
                />
              {/if}
            </label>
          {/each}
        </div>
        <div class="grid grid-cols-2 gap-3">
          {#each PROXY_FIELDS.slice(3) as f (f.labelKey)}
            {@const key = f.key}
            <label class="field">
              <span>{t($lang, f.labelKey)}</span>
              {#if key}
                <input
                  class="input-base"
                  type={f.type ?? "text"}
                  autocomplete={f.type === "password" ? "off" : undefined}
                  value={form[key]}
                  oninput={(e) => (form[key] = inputValue(e, f))}
                />
              {/if}
            </label>
          {/each}
        </div>
      {/if}
    </div>

    <!-- SOCKS5 隧道 -->
    <div class="section">
      <label class="flex items-center gap-2">
        <input
          type="checkbox"
          class="accent-indigo-500"
          bind:checked={form.socks5Enabled}
        />
        <p class="section-title">{t($lang, "servers.socks5Tunnel")}</p>
      </label>
      <p class="section-desc">{t($lang, "servers.socks5TunnelHint")}</p>
      {#if form.socks5Enabled}
        <div class="grid grid-cols-3 gap-3">
          {#each SOCKS5_FIELDS as f (f.labelKey)}
            {@const key = f.key}
            <label class="field">
              <span>{t($lang, f.labelKey)}</span>
              {#if key}
                <input
                  class="input-base"
                  type={f.type ?? "text"}
                  autocomplete={f.type === "password" ? "off" : undefined}
                  value={form[key]}
                  oninput={(e) => (form[key] = inputValue(e, f))}
                  min={f.min}
                  max={f.max}
                  placeholder={f.placeholder ??
                    (f.placeholderKey ? t($lang, f.placeholderKey) : undefined)}
                />
              {/if}
            </label>
          {/each}
        </div>
        <p class="section-desc">{t($lang, "servers.socks5PortHint")}</p>
      {/if}
    </div>

    <!-- 测试连接探测到的架构/发行版(坑 109):让用户看到「测试」到底读到了什么,
         而不是只相信列表图标变了。未测试/探测失败时整块不出现。 -->
    {#if formSystem}
      <div
        class="flex items-center gap-2 rounded-md border border-zinc-800 bg-zinc-900/60 px-2.5 py-1.5"
        data-testid="servers-system"
      >
        <DistroIcon system={formSystem} />
        <div class="min-w-0 flex-1">
          <p
            class="truncate text-xs text-zinc-300"
            title={distroTitle(formSystem)}
          >
            {distroTitle(formSystem) || t($lang, "servers.systemUnknown")}
          </p>
          <p class="truncate text-[11px] text-zinc-500">
            {t($lang, "servers.systemArch")}: {archTitle(formSystem) ||
              t($lang, "servers.systemUnknown")}
          </p>
        </div>
      </div>
    {/if}

    <div class="flex justify-end gap-2">
      <button type="button" class="btn-secondary" onclick={cancelForm}
        >{t($lang, "common.cancel")}</button
      >
      <button
        type="button"
        class="btn-test"
        onclick={testConnection}
        disabled={testing}
        title={t($lang, "servers.test")}
      >
        {testing ? t($lang, "servers.testing") : t($lang, "servers.test")}
      </button>
      <button type="submit" class="btn-primary">
        {editing ? t($lang, "common.save") : t($lang, "servers.addBtn")}
      </button>
    </div>
  </form>

  <!-- Prompt dialogs are kept here (inside the OverlayMenu) for co-location. -->
  <PromptDialog
    open={keyNameOpen}
    title={t($lang, "servers.keyNameTitle")}
    message={t($lang, "servers.keyNameMessage")}
    label={t($lang, "servers.keyNameLabel")}
    placeholder={t($lang, "servers.keyNamePh")}
    confirmText={t($lang, "common.ok")}
    on:confirm={(event) => doGenerateKey(event.detail)}
    on:cancel={() => (keyNameOpen = false)}
  />

  <PromptDialog
    open={installPwdOpen}
    title={t($lang, "servers.keyInstallTitle")}
    message={t($lang, "servers.keyInstallMessage", {
      host: form.host || form.username,
    })}
    label={t($lang, "servers.keyInstallLabel")}
    type="password"
    confirmText={t($lang, "servers.keyInstallBtn")}
    on:confirm={(event) => doInstall(event.detail)}
    on:cancel={() => (installPwdOpen = false)}
  />
</OverlayMenu>

<ConfirmDialog
  open={deleteTarget !== null}
  title={deleteTarget ? t($lang, "servers.delTitle") : ""}
  message={deleteTarget
    ? t($lang, "servers.delMessage", { name: deleteTarget.name })
    : ""}
  danger
  confirmText={t($lang, "common.delete")}
  on:confirm={confirmDelete}
  on:cancel={() => (deleteTarget = null)}
/>

<LocalSettingsDialog
  open={localSettingsOpen}
  on:close={() => (localSettingsOpen = false)}
/>

<style lang="postcss">
  .btn-secondary {
    @apply rounded-md px-3 py-1.5 text-sm text-zinc-300 transition-colors hover:bg-zinc-700;
  }

  .btn-test {
    @apply inline-flex items-center gap-1 rounded-md px-3 py-1.5 text-sm font-medium text-emerald-300 transition-colors hover:bg-emerald-900/40 disabled:cursor-not-allowed disabled:opacity-50;
  }

  .btn-mini {
    @apply inline-flex shrink-0 items-center gap-1 whitespace-nowrap rounded-md border border-zinc-700 px-2 py-2.5 text-xs text-zinc-300 transition-colors hover:bg-zinc-700 hover:text-zinc-100;
  }

  .section {
    @apply rounded-lg border border-zinc-800 bg-zinc-800/20 p-3 flex flex-col gap-2;
  }

  .section-title {
    @apply text-sm font-medium text-zinc-200;
  }

  .section-desc {
    @apply text-xs text-zinc-500;
  }

  .jump-row {
    @apply flex items-center gap-1.5;
  }
</style>
