<!-- @component Add / edit SSH server dialog extracted from Servers.svelte. -->
<script lang="ts">
  import { ChevronDownIcon, TrashIcon } from "$lib/icons";
  import type { WsSystemInfo } from "$lib/protocol";
  import { archTitle, distroTitle } from "$lib/distro";
  import { DEFAULT_SOCKS_PORT, DEFAULT_SSH_PORT } from "$lib/constants";
  import {
    addServer,
    effectivePassword,
    joinProxy,
    joinSocks5Tunnel,
    servers,
    setServerSystem,
    splitProxy,
    splitSocks5Tunnel,
    testServerConnection,
    updateServer,
    type ProxyFormFields,
    type ServerConfig,
    type ServerInput,
    type Socks5FormFields,
  } from "$lib/connections";
  import { TERMINAL_ENCODINGS } from "$lib/encoding";
  import { hostKeyPrompt, hostKeyPromptFrom } from "$lib/hostkey";
  import { lang, t, type MessageKey } from "$lib/i18n";
  import { createKey, installKey, keys } from "$lib/keys";
  import { makeToast, toastError } from "$lib/toast";
  import { copyText } from "$lib/clipboard";
  import OverlayMenu from "./OverlayMenu.svelte";
  import PromptDialog from "./PromptDialog.svelte";
  import JumpAuthInput from "./JumpAuthInput.svelte";
  import StartupSnippet from "./StartupSnippet.svelte";
  import DistroIcon from "./DistroIcon.svelte";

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

  type ServerForm = Omit<ServerInput, "proxy" | "socks5Tunnel"> &
    ProxyFormFields &
    Socks5FormFields;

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

  interface Props {
    open?: boolean;
    editing?: ServerConfig | null;
    onClose?: () => void;
  }

  let { open = false, editing = null, onClose = () => {} }: Props = $props();

  let keySelectWidth = $state(0);
  let keyFpMax = $derived(Math.max(8, Math.floor((keySelectWidth - 48) / 7)));

  /** Single conversion point for string → number inputs (已知坑 43). */
  function inputValue(event: Event, spec: FieldSpec): string | number {
    const value = (event.currentTarget as HTMLInputElement).value;
    return spec.type === "number" ? Number(value) : value;
  }

  function shortFingerprint(fp: string, max: number): string {
    return fp.length > max ? `${fp.slice(0, max)}…` : fp;
  }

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
      group: "",
      env: "",
      note: "",
      protocol: "ssh",
      baudRate: 115200,
      authMethod: "password",
      keyId: "",
    };
  }

  let existingGroups = $derived(
    [
      ...new Set(
        $servers.servers.map((s) => s.group.trim()).filter((g) => g.length > 0),
      ),
    ].sort(),
  );

  let form = $state<ServerForm & Record<string, any>>(blankForm());
  let macMenuOpen = $state(false);
  let keyNameOpen = $state(false);
  let installPwdOpen = $state(false);
  let testing = $state(false);
  let formSystem = $state<WsSystemInfo | null>(null);

  // Re-initialize form whenever the dialog opens (or switches target server).
  let prevOpen = false;
  let prevEditId: string | null = null;
  $effect(() => {
    const editId = editing?.id ?? null;
    if (open && (!prevOpen || editId !== prevEditId)) {
      macMenuOpen = false;
      if (editing) {
        formSystem = editing.system ?? null;
        form = {
          ...blankForm(),
          name: editing.name,
          host: editing.host,
          port: editing.port,
          username: editing.username,
          password: editing.password,
          encoding: editing.encoding || "utf-8",
          hosts: editing.hosts ?? [],
          ...splitProxy(editing.proxy),
          ...splitSocks5Tunnel(editing.socks5Tunnel),
          macs:
            (editing.macs ?? []).length > 0
              ? editing.macs
              : [...MAC_ALGORITHMS],
          startup: editing.startup ?? "",
          startupDir: editing.startupDir ?? "",
          group: editing.group ?? "",
          env: editing.env ?? "",
          note: editing.note ?? "",
          protocol:
            (editing.protocol ?? "ssh").toLowerCase() === "serial"
              ? "serial"
              : (editing.protocol ?? "ssh").toLowerCase() === "telnet"
                ? "telnet"
                : "ssh",
          baudRate: editing.baudRate ?? 115200,
          authMethod: (editing.authMethod as "password" | "key") || "password",
          keyId: editing.keyId ?? "",
        };
      } else {
        form = blankForm();
        formSystem = null;
      }
    }
    prevOpen = open;
    prevEditId = editId;
  });

  function cancelForm() {
    macMenuOpen = false;
    formSystem = null;
    onClose();
  }

  function toggleMac(algo: string) {
    if (form.macs.includes(algo)) {
      form.macs = form.macs.filter((m) => m !== algo);
    } else {
      form.macs = [...form.macs, algo];
    }
  }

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
      group: form.group,
      env: form.env,
      note: form.note,
      protocol:
        form.protocol === "serial"
          ? "serial"
          : form.protocol === "telnet"
            ? "telnet"
            : "ssh",
      baudRate:
        form.protocol === "serial"
          ? Number(form.baudRate) || 115200
          : undefined,
      authMethod: form.authMethod,
      keyId: form.keyId,
    };
  }

  function formError(): string | null {
    const isTelnet = form.protocol === "telnet";
    const isSerial = form.protocol === "serial";
    if (!form.host || (!isTelnet && !isSerial && !form.username)) {
      return isSerial
        ? t($lang, "servers.errSerialDevice")
        : t($lang, "servers.errHostUser");
    }
    if (!isTelnet && !isSerial && form.authMethod === "key" && !form.keyId) {
      return t($lang, "servers.errKeyRequired");
    }
    return null;
  }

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
    if (form.protocol === "telnet" || form.protocol === "serial") return false;
    if (form.authMethod === "password" && !resolvedPassword()) {
      makeToast({ kind: "error", message: t($lang, "servers.errPassword") });
      return true;
    }
    return false;
  }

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

  async function doInstall(password: string) {
    installPwdOpen = false;
    try {
      const input = buildInput();
      if (input.authMethod !== "key" && password) input.password = password;
      // The form keeps an empty string for「没有选中密钥」(never null); the wire
      // type allows null, so normalize here instead of widening the form type.
      const message = await installKey(input, form.keyId ?? "");
      makeToast({ kind: "success", message });
    } catch (err) {
      toastError(err);
    }
  }

  function startInstall() {
    if (guardForm()) return;
    if (form.authMethod === "key") {
      void doInstall("");
      return;
    }
    const saved = resolvedPassword();
    if (saved) void doInstall(saved);
    else installPwdOpen = true;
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
      formSystem = result.system ?? null;
      if (formSystem && editing) void setServerSystem(editing.id, formSystem);
    } catch (err) {
      const prompt = hostKeyPromptFrom(err);
      if (prompt) hostKeyPrompt.set(prompt);
      else toastError(err);
    } finally {
      testing = false;
    }
  }

  async function submitForm() {
    if (guardForm()) return;
    if (!editing && guardPassword()) return;
    const input = buildInput();
    try {
      if (editing) {
        await updateServer(editing.id, input);
        makeToast({
          kind: "success",
          message: t($lang, "servers.updated", { name: form.name }),
        });
      } else {
        const added = await addServer(input);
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
</script>

{#snippet fieldGrid(fields: FieldSpec[], cols: 2 | 3 | 4)}
  <div
    class="grid gap-3 {cols === 4
      ? 'grid-cols-2 sm:grid-cols-4'
      : cols === 2
        ? 'grid-cols-2'
        : 'grid-cols-3'}"
  >
    {#each fields as f (f.labelKey)}
      {@const key = f.key}
      <label class="field">
        <span>{t($lang, f.labelKey)}</span>
        {#if f.select === "auth"}
          <select class="input-base" bind:value={form.authMethod}>
            <option value="password">{t($lang, "servers.authPassword")}</option>
            <option value="key">{t($lang, "servers.authKey")}</option>
          </select>
        {:else if f.select === "encoding"}
          <select class="input-base" bind:value={form.encoding}>
            {#each TERMINAL_ENCODINGS as enc}
              <option value={enc}>{enc}</option>
            {/each}
          </select>
        {:else if f.select === "proxyKind"}
          <select class="input-base" bind:value={form.proxyKind}>
            <option value="http">HTTP</option>
            <option value="socks5">SOCKS5</option>
          </select>
        {:else if key}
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
{/snippet}

<OverlayMenu
  title={editing ? t($lang, "servers.editTitle") : t($lang, "servers.addTitle")}
  showCloseButton
  maxWidth={920}
  fixedHeight
  {open}
  on:close={cancelForm}
>
  <form
    class="flex min-h-0 flex-1 flex-col gap-3"
    onsubmit={(event) => {
      event.preventDefault();
      void submitForm();
    }}
  >
    <div class="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto pr-1">
      <!-- Common metadata (always visible across protocols) -->
      <div class="section">
        <div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
          <label class="field">
            <span>{t($lang, "servers.labelGroup")}</span>
            <input
              class="input-base"
              type="text"
              list="sshweb-server-groups"
              bind:value={form.group}
              placeholder={t($lang, "servers.phGroup")}
            />
            <datalist id="sshweb-server-groups">
              {#each existingGroups as g}
                <option value={g}></option>
              {/each}
            </datalist>
          </label>
          <label class="field">
            <span>{t($lang, "servers.labelEnv")}</span>
            <select class="input-base" bind:value={form.env}>
              <option value="">{t($lang, "servers.envNone")}</option>
              <option value="prod">{t($lang, "servers.envProd")}</option>
              <option value="staging">{t($lang, "servers.envStaging")}</option>
              <option value="dev">{t($lang, "servers.envDev")}</option>
            </select>
          </label>
          <label class="field">
            <span>{t($lang, "servers.labelNote")}</span>
            <input
              class="input-base"
              type="text"
              bind:value={form.note}
              placeholder={t($lang, "servers.phNote")}
            />
          </label>
        </div>

        <div class="flex items-center gap-2 pt-1 text-xs">
          <span class="text-zinc-400">{t($lang, "servers.labelProtocol")}</span>
          <div class="tab-strip inline-flex">
            <button
              type="button"
              class="tab-btn {form.protocol !== 'telnet' &&
              form.protocol !== 'serial'
                ? 'tab-btn-active'
                : ''}"
              onclick={() => {
                form.protocol = "ssh";
                if (form.port === 23) form.port = DEFAULT_SSH_PORT;
              }}
            >
              SSH
            </button>
            <button
              type="button"
              class="tab-btn {form.protocol === 'telnet'
                ? 'tab-btn-active'
                : ''}"
              onclick={() => {
                form.protocol = "telnet";
                if (form.port === DEFAULT_SSH_PORT) form.port = 23;
              }}
            >
              Telnet
            </button>
            <button
              type="button"
              class="tab-btn {form.protocol === 'serial'
                ? 'tab-btn-active'
                : ''}"
              onclick={() => {
                form.protocol = "serial";
                if (!form.baudRate) form.baudRate = 115200;
              }}
            >
              Serial
            </button>
          </div>
        </div>

        {#if form.protocol === "serial"}
          <div class="grid grid-cols-2 gap-3 sm:grid-cols-4">
            <label class="field">
              <span>{t($lang, "servers.labelName")}</span>
              <input
                class="input-base"
                type="text"
                bind:value={form.name}
                placeholder={t($lang, "servers.phName")}
              />
            </label>
            <label class="field">
              <span>{t($lang, "servers.serialDevice")}</span>
              <input
                class="input-base font-mono"
                type="text"
                bind:value={form.host}
                placeholder="/dev/ttyUSB0"
              />
            </label>
            <label class="field">
              <span>{t($lang, "servers.serialBaud")}</span>
              <select class="input-base font-mono" bind:value={form.baudRate}>
                {#each [1200, 2400, 4800, 9600, 19200, 38400, 57600, 115200, 230400] as b}
                  <option value={b}>{b}</option>
                {/each}
              </select>
            </label>
            <label class="field">
              <span>{t($lang, "servers.labelEncoding")}</span>
              <select class="input-base" bind:value={form.encoding}>
                {#each TERMINAL_ENCODINGS as enc}
                  <option value={enc}>{enc}</option>
                {/each}
              </select>
            </label>
          </div>
        {:else if form.protocol === "telnet"}
          <div class="grid grid-cols-2 gap-3 sm:grid-cols-4">
            <label class="field">
              <span>{t($lang, "servers.labelName")}</span>
              <input
                class="input-base"
                type="text"
                bind:value={form.name}
                placeholder={t($lang, "servers.phName")}
              />
            </label>
            <label class="field">
              <span>{t($lang, "servers.labelHost")}</span>
              <input
                class="input-base"
                type="text"
                bind:value={form.host}
                placeholder="192.168.1.10"
              />
            </label>
            <label class="field">
              <span>{t($lang, "servers.labelPort")}</span>
              <input
                class="input-base"
                type="number"
                min="1"
                max="65535"
                bind:value={form.port}
              />
            </label>
            <label class="field">
              <span>{t($lang, "servers.labelEncoding")}</span>
              <select class="input-base" bind:value={form.encoding}>
                {#each TERMINAL_ENCODINGS as enc}
                  <option value={enc}>{enc}</option>
                {/each}
              </select>
            </label>
            <label class="field">
              <span>{t($lang, "servers.labelUser")}</span>
              <input
                class="input-base"
                type="text"
                bind:value={form.username}
                placeholder="admin"
              />
            </label>
          </div>
        {:else}
          <!-- SSH Row 1: 名称 / 主机 / 端口 / 终端编码 -->
          <div class="grid grid-cols-2 gap-3 sm:grid-cols-4">
            <label class="field">
              <span>{t($lang, "servers.labelName")}</span>
              <input
                class="input-base"
                type="text"
                bind:value={form.name}
                placeholder={t($lang, "servers.phName")}
              />
            </label>
            <label class="field">
              <span>{t($lang, "servers.labelHost")}</span>
              <input
                class="input-base"
                type="text"
                bind:value={form.host}
                placeholder="192.168.1.10"
              />
            </label>
            <label class="field">
              <span>{t($lang, "servers.labelPort")}</span>
              <input
                class="input-base"
                type="number"
                min="1"
                max="65535"
                bind:value={form.port}
              />
            </label>
            <label class="field">
              <span>{t($lang, "servers.labelEncoding")}</span>
              <select class="input-base" bind:value={form.encoding}>
                {#each TERMINAL_ENCODINGS as enc}
                  <option value={enc}>{enc}</option>
                {/each}
              </select>
            </label>
          </div>

          <!-- SSH Row 2: 认证方式 / 用户名 / 密码(或密钥) / 启动目录 -->
          <div class="grid grid-cols-2 gap-3 sm:grid-cols-4">
            <label class="field">
              <span>{t($lang, "servers.authMethod")}</span>
              <select class="input-base" bind:value={form.authMethod}>
                <option value="password"
                  >{t($lang, "servers.authPassword")}</option
                >
                <option value="key">{t($lang, "servers.authKey")}</option>
              </select>
            </label>
            <label class="field">
              <span>{t($lang, "servers.labelUser")}</span>
              <input
                class="input-base"
                type="text"
                bind:value={form.username}
                placeholder="root"
              />
            </label>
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
              <label class="field">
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
            {/if}
            <label class="field">
              <span>{t($lang, "servers.startupDirLabel")}</span>
              <input
                class="input-base"
                bind:value={form.startupDir}
                placeholder={t($lang, "servers.startupDirPlaceholder")}
              />
            </label>
          </div>

          {#if form.authMethod !== "password"}
            <div class="flex items-center justify-end gap-2">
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
          {/if}
        {/if}
      </div>

      {#if form.protocol !== "telnet" && form.protocol !== "serial"}
        <div class="section">
          <div class="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <div class="min-w-0">
              <StartupSnippet bind:value={form.startup} />
            </div>
            <div class="flex min-w-0 flex-col gap-1.5">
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
                        : t($lang, "servers.macSelected", {
                            n: form.macs.length,
                          })}
                  </span>
                </button>
                <ChevronDownIcon
                  size="14"
                  class="pointer-events-none absolute right-2.5 top-1/2 -translate-y-1/2 text-zinc-500"
                />
                {#if macMenuOpen}
                  <div
                    class="absolute left-0 right-0 top-full z-20 mt-1 max-h-48 overflow-y-auto rounded-md border border-zinc-700 bg-zinc-900 py-1 shadow-lg"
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
          </div>
        </div>

        <!-- Jump host chain -->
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
          {/if}
        </div>

        <!-- Outbound proxy -->
        <div class="section">
          <label class="flex items-center gap-2">
            <input
              type="checkbox"
              class="accent-indigo-500"
              bind:checked={form.proxyEnabled}
            />
            <p class="section-title">{t($lang, "servers.proxy")}</p>
          </label>
          {#if form.proxyEnabled}
            {@render fieldGrid(PROXY_FIELDS.slice(0, 4), 4)}
            {@render fieldGrid(PROXY_FIELDS.slice(4), 2)}
          {/if}
        </div>

        <!-- Inbound SOCKS5 tunnel -->
        <div class="section">
          <label class="flex items-center gap-2">
            <input
              type="checkbox"
              class="accent-indigo-500"
              bind:checked={form.socks5Enabled}
            />
            <p class="section-title">{t($lang, "servers.socks5Tunnel")}</p>
          </label>
          {#if form.socks5Enabled}
            {@render fieldGrid(SOCKS5_FIELDS, 3)}
          {/if}
        </div>
      {/if}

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
    </div>

    <div class="flex shrink-0 justify-end gap-2 border-t border-zinc-800 pt-3">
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

<style lang="postcss">
  .btn-test {
    @apply inline-flex items-center justify-center gap-1.5 rounded-md border border-emerald-700/60 bg-emerald-950/50 px-3.5 py-1.5 text-sm font-medium text-emerald-200 transition-colors hover:bg-emerald-900/60 disabled:cursor-not-allowed disabled:opacity-50;
  }

  .btn-mini {
    @apply inline-flex shrink-0 items-center justify-center gap-1 whitespace-nowrap rounded-md border border-zinc-700/80 bg-zinc-800/80 px-2.5 py-2 text-xs font-medium text-zinc-200 transition-colors hover:bg-zinc-700;
  }

  .section {
    @apply flex flex-col gap-2 rounded-lg border border-zinc-800 bg-zinc-800/20 p-3;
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
