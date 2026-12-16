<script lang="ts">
  import { createEventDispatcher, onMount } from "svelte";
  import { flip } from "svelte/animate";
  import { cubicOut } from "svelte/easing";
  import {
    ActivityIcon,
    ArrowLeftRightIcon,
    ChevronDownIcon,
    ChevronRightIcon,
    CopyIcon,
    EditIcon,
    FolderIcon,
    PlayIcon,
    PlusIcon,
    SearchIcon,
    ServerIcon,
    TerminalIcon,
    TrashIcon,
    XIcon,
    ZapIcon,
  } from "$lib/icons";

  import type { WsServerConfig, WsSystemInfo } from "$lib/protocol";
  import { archLabel, archTitle, distroTitle } from "$lib/distro";
  import { DEFAULT_SOCKS_PORT } from "$lib/constants";
  import {
    deleteServer,
    duplicateServer,
    fetchLocalSystem,
    reorderServers,
    servers,
    serverTargetKey,
    toWsServerConfig,
    type ServerConfig,
  } from "$lib/connections";
  import { lang, t } from "$lib/i18n";
  import { hostKeyPrompt, hostKeyPromptFrom } from "$lib/hostkey";
  import { makeToast, toastError } from "$lib/toast";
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
  import {
    applyPreviewOrder,
    createReorderDnd,
    draggable,
    droppable,
  } from "./dnd";
  import ConfirmDialog from "./ConfirmDialog.svelte";
  import LocalSettingsDialog from "./LocalSettingsDialog.svelte";
  import ServerFormDialog from "./ServerFormDialog.svelte";
  import BatchExecDialog from "./BatchExecDialog.svelte";
  import HealthCheckDialog from "./HealthCheckDialog.svelte";
  import PortForwardDialog from "./PortForwardDialog.svelte";
  import DistroIcon from "./DistroIcon.svelte";
  import Sidebar from "./Sidebar.svelte";

  const dispatch = createEventDispatcher<{
    connect: WsServerConfig;
    openSftp: string;
    connectLocal: void;
    openLocalSftp: void;
  }>();

  interface Props {
    open?: boolean;
  }

  let { open = true }: Props = $props();

  let editing = $state<ServerConfig | null>(null);
  let formOpen = $state(false);
  let localSettingsOpen = $state(false);
  let batchOpen = $state(false);
  let healthOpen = $state(false);
  let forwardOpen = $state(false);
  let localSystem = $state<WsSystemInfo | null>(null);
  let deleteTarget = $state<ServerConfig | null>(null);
  let filterQuery = $state("");
  let collapsedGroups = $state<Set<string>>(new Set());

  function toggleGroupCollapse(group: string) {
    const next = new Set(collapsedGroups);
    if (next.has(group)) next.delete(group);
    else next.add(group);
    collapsedGroups = next;
  }

  function envBadgeClass(env: string): string {
    if (env === "prod")
      return "bg-red-900/70 text-red-200 border border-red-700/50";
    if (env === "staging")
      return "bg-amber-900/60 text-amber-200 border border-amber-700/50";
    if (env === "dev")
      return "bg-sky-900/60 text-sky-200 border border-sky-700/50";
    return "";
  }

  function startAdd() {
    editing = null;
    formOpen = true;
  }

  function startEdit(server: ServerConfig) {
    editing = server;
    formOpen = true;
  }

  function closeForm() {
    formOpen = false;
    editing = null;
  }

  function connectTo(server: ServerConfig) {
    dispatch("connect", toWsServerConfig(server));
  }

  function browseSftp(server: ServerConfig) {
    dispatch("openSftp", server.id);
  }

  async function confirmDelete() {
    if (!deleteTarget) return;
    const target = deleteTarget;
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

  // ---- SOCKS5 tunnel toggles ---------------------------------------------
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
      const prompt = hostKeyPromptFrom(err);
      if (prompt) hostKeyPrompt.set(prompt);
      else toastError(err);
    }
  }

  let localProxy = $derived(
    $proxies.find((p) => p.serverKey === LOCAL_PROXY_KEY),
  );
  let localProxyDisabled = $derived(!$servers.local.socks5Tunnel);

  async function toggleLocalProxy() {
    if (localProxyDisabled) return;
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
      const prompt = hostKeyPromptFrom(err);
      if (prompt) hostKeyPrompt.set(prompt);
      else toastError(err);
    }
  }

  onMount(() => {
    void fetchLocalSystem()
      .then((info) => (localSystem = info))
      .catch(() => {});
  });

  // Refresh active SOCKS5 tunnel statuses whenever the sidebar opens.
  let prevOpen = false;
  $effect(() => {
    if (open && !prevOpen) {
      void loadProxies().catch(() => {});
    }
    prevOpen = open;
  });

  // ---- Drag-to-reorder (live FLIP preview) -------------------------------
  const {
    source: serversSource,
    over: serversOver,
    preview: serversPreview,
    start: serversDragStart,
    end: serversDragEnd,
    overTarget: serversDragOver,
    leave: serversDragLeave,
    drop: serversDragDrop,
  } = createReorderDnd<string>("y");

  let displayServers = $derived(
    applyPreviewOrder($servers.servers, (s) => s.id, $serversPreview),
  );

  let filteredServers = $derived.by(() => {
    const q = filterQuery.trim().toLowerCase();
    if (!q) return displayServers;
    return displayServers.filter(
      (s) =>
        s.name.toLowerCase().includes(q) ||
        s.host.toLowerCase().includes(q) ||
        s.username.toLowerCase().includes(q) ||
        s.group.toLowerCase().includes(q) ||
        s.env.toLowerCase().includes(q) ||
        s.note.toLowerCase().includes(q),
    );
  });

  let hasGroups = $derived(
    $servers.servers.some((s) => s.group.trim().length > 0),
  );
  let canReorder = $derived(!filterQuery.trim() && !hasGroups);

  let groupedServers = $derived.by(() => {
    if (!hasGroups) return [] as Array<{ name: string; items: ServerConfig[] }>;
    const map = new Map<string, ServerConfig[]>();
    const ungrouped: ServerConfig[] = [];
    for (const s of filteredServers) {
      const g = s.group.trim();
      if (!g) {
        ungrouped.push(s);
      } else {
        const list = map.get(g);
        if (list) list.push(s);
        else map.set(g, [s]);
      }
    }
    const out = [...map.entries()].map(([name, items]) => ({ name, items }));
    if (ungrouped.length > 0) {
      out.push({ name: "", items: ungrouped });
    }
    return out;
  });

  async function commitServerOrder() {
    const result = serversDragDrop();
    if (!result) return;
    try {
      await reorderServers(result.order);
    } catch (err) {
      const prompt = hostKeyPromptFrom(err);
      if (prompt) hostKeyPrompt.set(prompt);
      else toastError(err);
    }
  }
</script>

<Sidebar resize={sidebarResize} {open} showHandle={open}>
  <!-- Header -->
  <div class="flex items-center gap-1.5 border-b border-zinc-800 px-3 py-2">
    <ServerIcon size="16" class="shrink-0 text-zinc-400" />
    <span class="min-w-0 flex-1 truncate text-sm font-medium text-zinc-200"
      >{t($lang, "servers.title")}</span
    >
    <button
      class="icon-btn"
      onclick={() => (batchOpen = true)}
      title={t($lang, "ops.batchTitle")}
    >
      <PlayIcon size="14" />
    </button>
    <button
      class="icon-btn"
      onclick={() => (healthOpen = true)}
      title={t($lang, "ops.healthTitle")}
    >
      <ActivityIcon size="14" />
    </button>
    <button
      class="icon-btn"
      onclick={() => (forwardOpen = true)}
      title={t($lang, "ops.fwdTitle")}
    >
      <ArrowLeftRightIcon size="14" />
    </button>
    <button
      class="icon-btn"
      onclick={startAdd}
      title={t($lang, "servers.addTitle")}
    >
      <PlusIcon size="16" />
    </button>
  </div>

  <!-- Search filter -->
  <div class="flex h-8 items-center gap-1.5 border-b border-zinc-800 px-3">
    <SearchIcon size="13" class="shrink-0 text-zinc-500" />
    <input
      bind:value={filterQuery}
      class="min-w-0 flex-1 bg-transparent text-xs text-zinc-200 outline-none placeholder:text-zinc-600"
      placeholder={t($lang, "servers.searchPh")}
      onkeydown={(e) => {
        if (e.key === "Escape") {
          e.stopPropagation();
          filterQuery = "";
        }
      }}
    />
    {#if filterQuery}
      <button
        type="button"
        class="text-zinc-500 hover:text-zinc-200"
        onclick={() => (filterQuery = "")}
      >
        <XIcon size="12" />
      </button>
    {/if}
  </div>

  <!-- Server list -->
  <div class="no-scrollbar flex-1 overflow-y-auto p-2">
    <div class="flex flex-col gap-2">
      <!-- Local machine row -->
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
            {$servers.local.name.trim() || t($lang, "servers.local")}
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
          <span
            title={localProxy
              ? t($lang, "servers.socks5DirectStop", { port: localProxy.port })
              : localProxyDisabled
                ? t($lang, "servers.socks5DirectNeedConfig")
                : t($lang, "servers.socks5DirectStart")}
            class="inline-flex"
          >
            <button
              class="icon-btn-sm {localProxyDisabled
                ? 'cursor-not-allowed opacity-40'
                : localProxy
                  ? '!bg-emerald-900/40 !text-emerald-300 hover:!bg-emerald-900/60'
                  : ''}"
              disabled={localProxyDisabled}
              onclick={() => toggleLocalProxy()}
            >
              <ZapIcon size="14" />
            </button>
          </span>
        </div>
      </div>

      {#snippet serverRow(server: ServerConfig)}
        {@const proxy = $proxies.find(
          (p) => p.serverKey === serverTargetKey(server),
        )}
        {@const isDragging = $serversSource === server.id}
        <!-- svelte-ignore a11y_no_static_element_interactions -->
        <div
          draggable={canReorder ? "true" : "false"}
          class="group flex items-center gap-2 rounded-md border px-2.5 py-2 transition-all duration-150 {isDragging
            ? 'cursor-grabbing scale-[0.98] border-dashed border-indigo-400/80 bg-indigo-500/10 opacity-45'
            : $serversOver === server.id
              ? 'border-indigo-500/70 bg-zinc-800/90 shadow-[inset_2px_0_0_0_#6366f1]'
              : server.env === 'prod'
                ? (canReorder ? 'cursor-grab ' : '') +
                  'border-red-900/50 bg-zinc-900 hover:bg-zinc-800'
                : (canReorder ? 'cursor-grab ' : '') +
                  'border-zinc-800 bg-zinc-900 hover:bg-zinc-800'}"
          use:draggable={{
            key: server.id,
            onStart: (_key, event) => {
              if (!canReorder) return false;
              if ((event.target as HTMLElement | null)?.closest("button")) {
                return false;
              }
              serversDragStart(
                server.id,
                $servers.servers.map((s) => s.id),
              );
              return true;
            },
            onEnd: serversDragEnd,
          }}
          use:droppable={{
            onDragOver: (event) =>
              canReorder ? serversDragOver(server.id, event) : false,
            onDrop: () => {
              if (canReorder) void commitServerOrder();
            },
            onDragLeave: serversDragLeave,
          }}
          ondblclick={() => connectTo(server)}
          title={server.note || undefined}
        >
          <span
            class="shrink-0 transition-opacity hover:opacity-80"
            title={canReorder ? t($lang, "servers.sortHint") : undefined}
          >
            <DistroIcon system={server.system} />
          </span>
          <div class="min-w-0 flex-1">
            <div class="flex items-center gap-1.5">
              <p class="truncate text-sm text-zinc-200">{server.name}</p>
              {#if server.env}
                <span
                  class="shrink-0 rounded px-1 text-[9px] font-semibold uppercase leading-4 {envBadgeClass(
                    server.env,
                  )}"
                >
                  {server.env}
                </span>
              {/if}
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
            {#if server.note}
              <p class="truncate text-[11px] text-zinc-500">{server.note}</p>
            {/if}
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
                    ? '!bg-emerald-900/40 !text-emerald-300 hover:!bg-emerald-900/60'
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
              onclick={() => (deleteTarget = server)}
            >
              <TrashIcon size="14" />
            </button>
          </div>
        </div>
      {/snippet}

      {#if $servers.servers.length === 0}
        <div class="p-4 text-center text-sm text-zinc-500">
          {t($lang, "servers.empty")}
        </div>
      {:else if filteredServers.length === 0}
        <div class="p-4 text-center text-xs text-zinc-500">
          {t($lang, "servers.noMatch")}
        </div>
      {:else if hasGroups}
        {#each groupedServers as grp (grp.name || "__ungrouped")}
          {@const gKey = grp.name || "__ungrouped"}
          {@const collapsed = collapsedGroups.has(gKey)}
          <div class="flex flex-col gap-1.5">
            <button
              type="button"
              class="flex items-center gap-1 rounded px-1 py-0.5 text-left text-[11px] font-medium text-zinc-400 hover:bg-zinc-800/60 hover:text-zinc-200"
              onclick={() => toggleGroupCollapse(gKey)}
            >
              {#if collapsed}
                <ChevronRightIcon size="12" />
              {:else}
                <ChevronDownIcon size="12" />
              {/if}
              <span class="truncate">
                {grp.name || t($lang, "servers.ungrouped")}
              </span>
              <span class="ml-auto text-[10px] text-zinc-500">
                {grp.items.length}
              </span>
            </button>
            {#if !collapsed}
              {#each grp.items as server (server.id)}
                {@render serverRow(server)}
              {/each}
            {/if}
          </div>
        {/each}
      {:else}
        {#each filteredServers as server (server.id)}
          <div animate:flip={{ duration: 200, easing: cubicOut }}>
            {@render serverRow(server)}
          </div>
        {/each}
      {/if}
    </div>
  </div>
</Sidebar>

<ServerFormDialog open={formOpen} {editing} onClose={closeForm} />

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

<BatchExecDialog open={batchOpen} onClose={() => (batchOpen = false)} />
<HealthCheckDialog open={healthOpen} onClose={() => (healthOpen = false)} />
<PortForwardDialog open={forwardOpen} onClose={() => (forwardOpen = false)} />
