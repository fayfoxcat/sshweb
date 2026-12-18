<!-- @component Server Monitor modal opened by clicking the status bar's
     server status area. Tabs: Overview (CPU/Mem/Disk/Network/Latency),
     Processes, Containers (Docker / Podman / nerdctl). -->
<script lang="ts">
  import { onDestroy } from "svelte";
  import {
    FolderIcon,
    HardDriveIcon,
    PauseIcon,
    PlayIcon,
    RefreshCwIcon,
    RotateCcwIcon,
    SearchIcon,
    ServerIcon,
    SquareIcon,
    TerminalIcon,
    XIcon,
  } from "$lib/icons";

  import { formatRateUnit, formatRateValue, formatSize } from "$lib/format";
  import { lang, t } from "$lib/i18n";
  import {
    fetchHostContainers,
    fetchHostDetail,
    runContainerAction,
    type ContainerDetail,
    type HostContainers,
    type HostDetail,
  } from "$lib/ops";
  import type { WsContainerTarget } from "$lib/protocol";
  import { linkColor, linkGlow, type LinkState } from "$lib/session/latency";
  import type { StatsData } from "$lib/session/stats";
  import { makeToast, toastError } from "$lib/toast";
  import Dialog from "./Dialog.svelte";

  interface Props {
    open: boolean;
    sessionName: string;
    activeId: number;
    targetLabel: string;
    stats: StatsData | null;
    linkState: LinkState;
    onOpenContainerTerminal?: (ctr: WsContainerTarget) => void;
    onOpenContainerSftp?: (ctr: WsContainerTarget) => void;
    onClose: () => void;
  }

  let {
    open,
    sessionName,
    activeId,
    targetLabel,
    stats,
    linkState,
    onOpenContainerTerminal,
    onOpenContainerSftp,
    onClose,
  }: Props = $props();

  type MonitorTab = "overview" | "processes" | "containers";
  const MONITOR_TABS: readonly MonitorTab[] = [
    "overview",
    "processes",
    "containers",
  ];
  let activeTab = $state<MonitorTab>("overview");
  let tabDirection = $state<1 | -1>(1);

  function switchMonitorTab(next: MonitorTab) {
    if (next === activeTab) return;
    tabDirection =
      MONITOR_TABS.indexOf(next) >= MONITOR_TABS.indexOf(activeTab) ? 1 : -1;
    activeTab = next;
    if (next === "containers" && !containersLoaded && !containersLoading) {
      void loadContainers();
    }
  }

  // ---- Host detail (Overview + Processes) --------------------------------
  let detail = $state<HostDetail | null>(null);
  let detailLoading = $state(false);
  let detailError = $state("");
  let autoRefresh = $state(false);
  let procFilter = $state("");
  let procSort = $state<"cpu" | "mem">("cpu");
  let refreshTimer: ReturnType<typeof setInterval> | null = null;

  // ---- Container monitor (Docker / Podman / nerdctl) ---------------------
  let containersData = $state<HostContainers | null>(null);
  let containersLoading = $state(false);
  let containersError = $state("");
  let containersLoaded = false;
  let ctrFilter = $state("");
  let ctrStateFilter = $state<"all" | "running" | "stopped">("all");
  let ctrSort = $state<"cpu" | "mem" | "name">("cpu");
  let busyContainerIds = $state<Record<string, boolean>>({});

  async function handleContainerAction(
    c: ContainerDetail,
    action: "start" | "stop" | "restart",
  ) {
    const runtime = containersData?.runtime;
    if (!runtime || busyContainerIds[c.id]) return;
    busyContainerIds = { ...busyContainerIds, [c.id]: true };
    try {
      await runContainerAction({
        session: sessionName,
        sid: activeId >= 0 ? activeId : null,
        runtime,
        containerId: c.id,
        action,
      });
      const actKey =
        action === "start"
          ? "monitor.ctrActStart"
          : action === "stop"
            ? "monitor.ctrActStop"
            : "monitor.ctrActRestart";
      makeToast({
        kind: "success",
        message: t($lang, "monitor.ctrActionDone", {
          name: c.name || c.id,
          action: t($lang, actKey),
        }),
      });
      await loadContainers(true);
    } catch (err) {
      toastError(err);
    } finally {
      const next = { ...busyContainerIds };
      delete next[c.id];
      busyContainerIds = next;
    }
  }

  function toContainerTarget(c: ContainerDetail): WsContainerTarget | null {
    const runtime = containersData?.runtime;
    if (!runtime) return null;
    return {
      runtime,
      id: c.id,
      name: c.name || c.id,
    };
  }

  async function loadDetail(silent = false) {
    if (!silent) {
      detailLoading = true;
      detailError = "";
    }
    try {
      detail = await fetchHostDetail(
        sessionName,
        activeId >= 0 ? activeId : null,
      );
      detailError = "";
    } catch (err) {
      detailError = err instanceof Error ? err.message : String(err);
      if (!silent) toastError(err);
    } finally {
      detailLoading = false;
    }
  }

  async function loadContainers(silent = false) {
    if (!silent) {
      containersLoading = true;
      containersError = "";
    }
    try {
      containersData = await fetchHostContainers(
        sessionName,
        activeId >= 0 ? activeId : null,
      );
      containersLoaded = true;
      containersError = "";
    } catch (err) {
      containersError = err instanceof Error ? err.message : String(err);
      if (!silent) toastError(err);
    } finally {
      containersLoading = false;
    }
  }

  function refreshActive() {
    if (activeTab === "containers") {
      void loadContainers();
    } else {
      void loadDetail();
    }
  }

  function stopAuto() {
    if (refreshTimer) {
      clearInterval(refreshTimer);
      refreshTimer = null;
    }
  }

  let prevOpen = false;
  let prevTargetKey = "";
  $effect(() => {
    const key = `${sessionName}:${activeId}`;
    if (open && (!prevOpen || key !== prevTargetKey)) {
      prevTargetKey = key;
      detail = null;
      detailError = "";
      containersData = null;
      containersError = "";
      containersLoaded = false;
      void loadDetail();
      if (activeTab === "containers") void loadContainers();
    } else if (!open && prevOpen) {
      autoRefresh = false;
      containersLoaded = false;
      stopAuto();
    }
    prevOpen = open;
  });

  $effect(() => {
    if (!open || !autoRefresh) {
      stopAuto();
      return;
    }
    stopAuto();
    refreshTimer = setInterval(() => {
      if (activeTab === "containers") {
        if (!containersLoading) void loadContainers(true);
      } else if (!detailLoading) {
        void loadDetail(true);
      }
    }, 3000);
    return () => stopAuto();
  });

  onDestroy(stopAuto);

  let filteredProcesses = $derived.by(() => {
    const list = detail?.processes ?? [];
    const q = procFilter.trim().toLowerCase();
    const filtered = q
      ? list.filter(
          (p) =>
            String(p.pid).includes(q) ||
            p.user.toLowerCase().includes(q) ||
            p.command.toLowerCase().includes(q),
        )
      : [...list];
    filtered.sort((a, b) =>
      procSort === "cpu" ? b.cpu - a.cpu : b.mem - a.mem,
    );
    return filtered;
  });

  let containerCounts = $derived.by(() => {
    const list = containersData?.containers ?? [];
    let running = 0;
    for (const c of list) {
      if (c.state === "running") running += 1;
    }
    return {
      total: list.length,
      running,
      stopped: list.length - running,
    };
  });

  let filteredContainers = $derived.by(() => {
    const list = containersData?.containers ?? [];
    const q = ctrFilter.trim().toLowerCase();
    const filtered = list.filter((c) => {
      if (ctrStateFilter === "running" && c.state !== "running") return false;
      if (ctrStateFilter === "stopped" && c.state === "running") return false;
      if (!q) return true;
      return (
        c.name.toLowerCase().includes(q) ||
        c.image.toLowerCase().includes(q) ||
        c.id.toLowerCase().includes(q) ||
        c.ports.toLowerCase().includes(q)
      );
    });
    filtered.sort((a, b) => {
      if (ctrSort === "name") return a.name.localeCompare(b.name);
      if (ctrSort === "mem") {
        return b.memPercent - a.memPercent || a.name.localeCompare(b.name);
      }
      const runDiff =
        (b.state === "running" ? 1 : 0) - (a.state === "running" ? 1 : 0);
      if (runDiff !== 0) return runDiff;
      return b.cpuPercent - a.cpuPercent || a.name.localeCompare(b.name);
    });
    return filtered;
  });

  let activeLoading = $derived(
    activeTab === "containers" ? containersLoading : detailLoading,
  );

  function containerStateBadge(state: string): { dot: string; pill: string } {
    if (state === "running") {
      return {
        dot: "bg-emerald-400",
        pill: "bg-emerald-950/60 text-emerald-300",
      };
    }
    if (state === "paused" || state === "restarting") {
      return {
        dot: "bg-amber-400",
        pill: "bg-amber-950/60 text-amber-300",
      };
    }
    if (state === "dead") {
      return {
        dot: "bg-red-400",
        pill: "bg-red-950/60 text-red-300",
      };
    }
    return {
      dot: "bg-zinc-500",
      pill: "bg-zinc-800/80 text-zinc-400",
    };
  }

  function fmtKb(kb: number): string {
    return formatSize(kb * 1024);
  }

  function barColor(pct: number): string {
    if (pct >= 90) return "bg-red-500";
    if (pct >= 75) return "bg-amber-400";
    return "bg-emerald-500";
  }

  function pctTextColor(pct: number | null): string {
    if (pct === null) return "text-zinc-500";
    if (pct >= 90) return "text-red-400 font-semibold";
    if (pct >= 75) return "text-amber-300";
    return "text-zinc-200";
  }

  let liveCpu = $derived(stats?.cpu ?? 0);
  let liveMem = $derived(detail?.memory.percent ?? stats?.memory ?? 0);
  let liveUp = $derived(stats?.up ?? 0);
  let liveDown = $derived(stats?.down ?? 0);
  let totalRtt = $derived(
    linkState.serverMs !== null
      ? Math.round(linkState.serverMs + (linkState.remoteMs ?? 0))
      : null,
  );
</script>

<Dialog {open} {onClose} z={75} panelClass="w-full max-w-[73rem] px-4">
  <div
    class="flex h-[82vh] w-full flex-col overflow-hidden rounded-lg border border-zinc-700 bg-zinc-900 shadow-2xl"
  >
    <!-- Header -->
    <div
      class="flex flex-wrap items-center justify-between gap-2 border-b border-zinc-800 px-4 py-2.5"
    >
      <div class="flex min-w-0 items-center gap-2">
        <span
          class="h-2.5 w-2.5 shrink-0 rounded-full"
          style:background-color={linkColor(linkState.quality)}
          style:box-shadow={linkGlow(linkState.quality)}
        ></span>
        <h3 class="truncate text-sm font-medium text-zinc-100">
          {t($lang, "monitor.title")}
        </h3>
        <span
          class="truncate rounded bg-zinc-800 px-2 py-0.5 font-mono text-[11px] text-zinc-300"
        >
          {detail?.name || targetLabel}
        </span>
        {#if totalRtt !== null}
          <span class="font-mono text-[11px] text-zinc-400">
            {totalRtt}ms
            {#if linkState.serverMs !== null && linkState.remoteMs !== null}
              <span class="text-zinc-500">
                ({Math.round(linkState.serverMs)}+{Math.round(
                  linkState.remoteMs,
                )})
              </span>
            {/if}
          </span>
        {/if}
      </div>

      <div class="flex items-center gap-1.5">
        <button
          type="button"
          class={autoRefresh
            ? "btn-primary-sm !bg-emerald-700 hover:!bg-emerald-600"
            : "btn-secondary-sm"}
          onclick={() => (autoRefresh = !autoRefresh)}
        >
          {#if autoRefresh}
            <PauseIcon size="12" />
          {:else}
            <PlayIcon size="12" />
          {/if}
          <span>{t($lang, "monitor.autoRefresh")}</span>
        </button>
        <button
          type="button"
          disabled={activeLoading}
          class="btn-secondary-sm"
          onclick={refreshActive}
        >
          <RefreshCwIcon
            size="12"
            class={activeLoading ? "animate-spin" : ""}
          />
          <span>{t($lang, "file.tailRefresh")}</span>
        </button>
        <button
          type="button"
          class="icon-btn"
          onclick={onClose}
          title={t($lang, "common.close")}
        >
          <XIcon size="16" />
        </button>
      </div>
    </div>

    <!-- Tabs -->
    <div class="border-b border-zinc-800 bg-zinc-950/60 px-4 py-2">
      <div class="tab-strip inline-flex">
        {#each [{ id: "overview", label: t($lang, "monitor.tabOverview") }, { id: "processes", label: t($lang, "monitor.tabProcesses") }, { id: "containers", label: t($lang, "monitor.tabContainers") }] as tab}
          <button
            type="button"
            class="tab-btn {activeTab === tab.id ? 'tab-btn-active' : ''}"
            onclick={() => switchMonitorTab(tab.id as MonitorTab)}
          >
            {tab.label}
          </button>
        {/each}
      </div>
    </div>

    <!-- Body -->
    <div
      class="min-h-0 flex-1 overflow-y-auto p-4"
      style="scrollbar-gutter: stable;"
    >
      {#key activeTab}
        <div class={tabDirection >= 0 ? "tab-slide-left" : "tab-slide-right"}>
          {#if activeTab === "overview"}
            {#if detailLoading && !detail}
              <div
                class="flex items-center justify-center gap-2 py-12 text-xs text-zinc-400"
              >
                <RefreshCwIcon size="14" class="animate-spin" />
                <span>{t($lang, "common.loading")}</span>
              </div>
            {:else}
              {#if detailError}
                <p
                  class="mb-3 rounded border border-red-900/60 bg-red-950/40 px-3 py-2 text-xs text-red-300"
                >
                  {detailError}
                </p>
              {/if}

              <!-- Host summary strip -->
              <div class="mb-4 grid grid-cols-2 gap-2.5 sm:grid-cols-4 text-xs">
                <div
                  class="rounded-md border border-zinc-800 bg-zinc-950/70 p-2.5"
                >
                  <p class="text-[11px] text-zinc-500">
                    {t($lang, "monitor.hostname")}
                  </p>
                  <p
                    class="mt-0.5 truncate font-mono text-zinc-200"
                    title={detail?.hostname}
                  >
                    {detail?.hostname || "-"}
                  </p>
                </div>
                <div
                  class="rounded-md border border-zinc-800 bg-zinc-950/70 p-2.5"
                >
                  <p class="text-[11px] text-zinc-500">
                    {t($lang, "monitor.kernel")}
                  </p>
                  <p
                    class="mt-0.5 truncate font-mono text-zinc-200"
                    title={detail?.kernel}
                  >
                    {detail?.kernel || "-"}
                  </p>
                </div>
                <div
                  class="rounded-md border border-zinc-800 bg-zinc-950/70 p-2.5"
                >
                  <p class="text-[11px] text-zinc-500">
                    {t($lang, "monitor.uptime")}
                  </p>
                  <p class="mt-0.5 truncate font-mono text-zinc-200">
                    {detail?.uptime || "-"}
                  </p>
                </div>
                <div
                  class="rounded-md border border-zinc-800 bg-zinc-950/70 p-2.5"
                >
                  <p class="text-[11px] text-zinc-500">
                    {t($lang, "monitor.loadAvg")}
                  </p>
                  <p class="mt-0.5 truncate font-mono text-zinc-200">
                    {detail?.load || stats?.load || "-"}
                  </p>
                </div>
              </div>

              <!-- CPU / Memory / Live Network cards -->
              <div class="mb-4 grid grid-cols-1 gap-3 md:grid-cols-3 text-xs">
                <!-- CPU -->
                <div
                  class="rounded-md border border-zinc-800 bg-zinc-950/70 p-3"
                >
                  <div class="flex items-center justify-between">
                    <span class="font-medium text-zinc-300">CPU</span>
                    <span class="font-mono text-zinc-100">
                      {liveCpu.toFixed(1)}%
                    </span>
                  </div>
                  <div
                    class="mt-2 h-2 w-full overflow-hidden rounded-full bg-zinc-800"
                  >
                    <div
                      class="h-full transition-all duration-300 {barColor(
                        liveCpu,
                      )}"
                      style:width={`${Math.min(100, Math.max(0, liveCpu))}%`}
                    ></div>
                  </div>
                  <p class="mt-2 text-[11px] text-zinc-500">
                    {t($lang, "monitor.cores", { n: detail?.cpuCores ?? 1 })}
                  </p>
                </div>

                <!-- Memory -->
                <div
                  class="rounded-md border border-zinc-800 bg-zinc-950/70 p-3"
                >
                  <div class="flex items-center justify-between">
                    <span class="font-medium text-zinc-300">
                      {t($lang, "stats.mem")}
                    </span>
                    <span class="font-mono text-zinc-100">
                      {liveMem.toFixed(1)}%
                    </span>
                  </div>
                  <div
                    class="mt-2 h-2 w-full overflow-hidden rounded-full bg-zinc-800"
                  >
                    <div
                      class="h-full transition-all duration-300 {barColor(
                        liveMem,
                      )}"
                      style:width={`${Math.min(100, Math.max(0, liveMem))}%`}
                    ></div>
                  </div>
                  <p class="mt-2 font-mono text-[11px] text-zinc-500">
                    {#if detail && detail.memory.totalKb > 0}
                      {fmtKb(detail.memory.usedKb)} / {fmtKb(
                        detail.memory.totalKb,
                      )}
                      {#if detail.memory.swapTotalKb > 0}
                        · Swap {fmtKb(detail.memory.swapUsedKb)}/{fmtKb(
                          detail.memory.swapTotalKb,
                        )}
                      {/if}
                    {:else}
                      -
                    {/if}
                  </p>
                </div>

                <!-- Network live rate -->
                <div
                  class="rounded-md border border-zinc-800 bg-zinc-950/70 p-3"
                >
                  <div class="flex items-center justify-between">
                    <span class="font-medium text-zinc-300">
                      {t($lang, "stats.net")}
                    </span>
                    <span class="font-mono text-[11px] text-zinc-400">
                      {totalRtt !== null ? `RTT ${totalRtt}ms` : "-"}
                    </span>
                  </div>
                  <div
                    class="mt-2 flex items-center justify-between font-mono text-xs"
                  >
                    <span class="text-emerald-300">
                      ↑ {formatRateValue(liveUp)}
                      {formatRateUnit(liveUp)}
                    </span>
                    <span class="text-sky-300">
                      ↓ {formatRateValue(liveDown)}
                      {formatRateUnit(liveDown)}
                    </span>
                  </div>
                  <p class="mt-2 text-[11px] text-zinc-500">
                    {#if linkState.serverMs !== null}
                      {linkState.remoteMs !== null
                        ? t($lang, "session.latencyParts", {
                            server: Math.round(linkState.serverMs),
                            remote: Math.round(linkState.remoteMs),
                          })
                        : t($lang, "session.latencyLocal")}
                    {:else}
                      {t($lang, "session.disconnected")}
                    {/if}
                  </p>
                </div>
              </div>

              <!-- Disks -->
              <div
                class="mb-4 rounded-md border border-zinc-800 bg-zinc-950/60"
              >
                <div
                  class="flex items-center gap-1.5 border-b border-zinc-800 px-3 py-2 text-xs font-medium text-zinc-300"
                >
                  <HardDriveIcon size="13" class="text-amber-400" />
                  <span>{t($lang, "monitor.disks")}</span>
                </div>
                {#if !detail || detail.disks.length === 0}
                  <p class="px-3 py-3 text-xs text-zinc-500">-</p>
                {:else}
                  <div class="divide-y divide-zinc-800/60">
                    {#each detail.disks as d (d.mount)}
                      <div
                        class="grid grid-cols-[minmax(80px,1fr)_minmax(100px,1.2fr)_140px_90px] items-center gap-2 px-3 py-2 text-xs"
                      >
                        <span
                          class="truncate font-mono text-zinc-200"
                          title={d.mount}
                        >
                          {d.mount}
                        </span>
                        <span
                          class="truncate font-mono text-[11px] text-zinc-500"
                          title={d.fs}
                        >
                          {d.fs}
                        </span>
                        <span
                          class="text-right font-mono text-[11px] text-zinc-400"
                        >
                          {fmtKb(d.usedKb)} / {fmtKb(d.sizeKb)}
                        </span>
                        <div class="flex items-center gap-1.5">
                          <div
                            class="h-1.5 flex-1 overflow-hidden rounded-full bg-zinc-800"
                          >
                            <div
                              class="h-full {barColor(d.percent)}"
                              style:width={`${Math.min(100, d.percent)}%`}
                            ></div>
                          </div>
                          <span
                            class="w-8 text-right font-mono text-[11px] {pctTextColor(
                              d.percent,
                            )}"
                          >
                            {d.percent.toFixed(0)}%
                          </span>
                        </div>
                      </div>
                    {/each}
                  </div>
                {/if}
              </div>

              <!-- Network interfaces -->
              <div class="rounded-md border border-zinc-800 bg-zinc-950/60">
                <div
                  class="flex items-center gap-1.5 border-b border-zinc-800 px-3 py-2 text-xs font-medium text-zinc-300"
                >
                  <ServerIcon size="13" class="text-sky-400" />
                  <span>{t($lang, "monitor.netIfaces")}</span>
                </div>
                {#if !detail || detail.networks.length === 0}
                  <p class="px-3 py-3 text-xs text-zinc-500">-</p>
                {:else}
                  <div class="divide-y divide-zinc-800/60 text-xs">
                    {#each detail.networks as net (net.iface)}
                      <div
                        class="flex items-center justify-between gap-3 px-3 py-1.5 font-mono"
                      >
                        <span class="text-zinc-200">{net.iface}</span>
                        <div class="flex items-center gap-4 text-[11px]">
                          <span class="text-sky-300"
                            >RX {formatSize(net.rxBytes)}</span
                          >
                          <span class="text-emerald-300"
                            >TX {formatSize(net.txBytes)}</span
                          >
                        </div>
                      </div>
                    {/each}
                  </div>
                {/if}
              </div>
            {/if}
          {:else if activeTab === "processes"}
            <div class="mb-3 flex flex-wrap items-center gap-2 text-xs">
              <div
                class="flex min-w-[180px] flex-1 items-center gap-1.5 rounded border border-zinc-700 bg-zinc-950 px-2.5 py-1.5"
              >
                <SearchIcon size="13" class="shrink-0 text-zinc-500" />
                <input
                  type="text"
                  bind:value={procFilter}
                  placeholder={t($lang, "monitor.procFilterPh")}
                  class="min-w-0 flex-1 bg-transparent text-xs text-zinc-100 outline-none placeholder:text-zinc-600"
                />
              </div>
              <div class="tab-strip">
                <button
                  type="button"
                  class="tab-btn {procSort === 'cpu' ? 'tab-btn-active' : ''}"
                  onclick={() => (procSort = "cpu")}
                >
                  CPU%
                </button>
                <button
                  type="button"
                  class="tab-btn {procSort === 'mem' ? 'tab-btn-active' : ''}"
                  onclick={() => (procSort = "mem")}
                >
                  MEM%
                </button>
              </div>
            </div>

            {#if detailLoading && !detail}
              <div
                class="flex items-center justify-center gap-2 py-12 text-xs text-zinc-400"
              >
                <RefreshCwIcon size="14" class="animate-spin" />
                <span>{t($lang, "common.loading")}</span>
              </div>
            {:else if filteredProcesses.length === 0}
              <div class="py-10 text-center text-xs text-zinc-500">
                {t($lang, "monitor.procEmpty")}
              </div>
            {:else}
              <div
                class="overflow-x-auto rounded-md border border-zinc-800 bg-zinc-950/60"
              >
                <table
                  class="w-full border-collapse text-left font-mono text-xs"
                >
                  <thead
                    class="border-b border-zinc-800 bg-zinc-950 text-[11px] text-zinc-400"
                  >
                    <tr>
                      <th class="px-2.5 py-2 font-medium">PID</th>
                      <th class="px-2.5 py-2 font-medium">USER</th>
                      <th class="px-2.5 py-2 text-right font-medium">CPU%</th>
                      <th class="px-2.5 py-2 text-right font-medium">MEM%</th>
                      <th class="px-2.5 py-2 text-right font-medium">RSS</th>
                      <th class="px-2.5 py-2 font-medium">COMMAND</th>
                    </tr>
                  </thead>
                  <tbody class="divide-y divide-zinc-800/60">
                    {#each filteredProcesses as p (p.pid)}
                      <tr class="hover:bg-zinc-800/40">
                        <td class="px-2.5 py-1.5 text-zinc-400">{p.pid}</td>
                        <td class="px-2.5 py-1.5 text-zinc-300">{p.user}</td>
                        <td
                          class="px-2.5 py-1.5 text-right tabular-nums {pctTextColor(
                            p.cpu,
                          )}"
                        >
                          {p.cpu.toFixed(1)}
                        </td>
                        <td
                          class="px-2.5 py-1.5 text-right tabular-nums {pctTextColor(
                            p.mem,
                          )}"
                        >
                          {p.mem.toFixed(1)}
                        </td>
                        <td
                          class="px-2.5 py-1.5 text-right tabular-nums text-zinc-400"
                        >
                          {fmtKb(p.rssKb)}
                        </td>
                        <td
                          class="max-w-[360px] select-text truncate px-2.5 py-1.5 text-zinc-200"
                          title={p.command}
                        >
                          {p.command}
                        </td>
                      </tr>
                    {/each}
                  </tbody>
                </table>
              </div>
            {/if}
          {:else}
            <!-- Containers tab -->
            {#if containersLoading && !containersData}
              <div
                class="flex items-center justify-center gap-2 py-12 text-xs text-zinc-400"
              >
                <RefreshCwIcon size="14" class="animate-spin" />
                <span>{t($lang, "common.loading")}</span>
              </div>
            {:else}
              {#if containersError || containersData?.error}
                <p
                  class="mb-3 rounded border border-red-900/60 bg-red-950/40 px-3 py-2 font-mono text-xs text-red-300"
                >
                  {containersError || containersData?.error}
                </p>
              {/if}

              {#if !containersData?.runtime && !containersError && !containersData?.error}
                <div class="py-12 text-center text-xs text-zinc-500">
                  {t($lang, "monitor.ctrNoRuntime")}
                </div>
              {:else if containersData?.runtime}
                <!-- Summary strip -->
                <div
                  class="mb-3 grid grid-cols-2 gap-2.5 sm:grid-cols-4 text-xs"
                >
                  <div
                    class="rounded-md border border-zinc-800 bg-zinc-950/70 p-2.5"
                  >
                    <p class="text-[11px] text-zinc-500">
                      {t($lang, "monitor.ctrRuntime")}
                    </p>
                    <p class="mt-0.5 font-mono uppercase text-sky-300">
                      {containersData.runtime}
                    </p>
                  </div>
                  <div
                    class="rounded-md border border-zinc-800 bg-zinc-950/70 p-2.5"
                  >
                    <p class="text-[11px] text-zinc-500">
                      {t($lang, "monitor.ctrTotal")}
                    </p>
                    <p class="mt-0.5 font-mono text-zinc-100 tabular-nums">
                      {containerCounts.total}
                    </p>
                  </div>
                  <div
                    class="rounded-md border border-zinc-800 bg-zinc-950/70 p-2.5"
                  >
                    <p class="text-[11px] text-zinc-500">
                      {t($lang, "monitor.ctrRunning")}
                    </p>
                    <p class="mt-0.5 font-mono text-emerald-300 tabular-nums">
                      {containerCounts.running}
                    </p>
                  </div>
                  <div
                    class="rounded-md border border-zinc-800 bg-zinc-950/70 p-2.5"
                  >
                    <p class="text-[11px] text-zinc-500">
                      {t($lang, "monitor.ctrStopped")}
                    </p>
                    <p class="mt-0.5 font-mono text-zinc-400 tabular-nums">
                      {containerCounts.stopped}
                    </p>
                  </div>
                </div>

                <!-- Filter & Sort toolbar -->
                <div class="mb-3 flex flex-wrap items-center gap-2 text-xs">
                  <div
                    class="flex min-w-[180px] flex-1 items-center gap-1.5 rounded border border-zinc-700 bg-zinc-950 px-2.5 py-1.5"
                  >
                    <SearchIcon size="13" class="shrink-0 text-zinc-500" />
                    <input
                      type="text"
                      bind:value={ctrFilter}
                      placeholder={t($lang, "monitor.ctrFilterPh")}
                      class="min-w-0 flex-1 bg-transparent text-xs text-zinc-100 outline-none placeholder:text-zinc-600"
                    />
                  </div>
                  <div class="tab-strip">
                    <button
                      type="button"
                      class="tab-btn {ctrStateFilter === 'all'
                        ? 'tab-btn-active'
                        : ''}"
                      onclick={() => (ctrStateFilter = "all")}
                    >
                      {t($lang, "monitor.ctrAll")}
                    </button>
                    <button
                      type="button"
                      class="tab-btn {ctrStateFilter === 'running'
                        ? 'tab-btn-active'
                        : ''}"
                      onclick={() => (ctrStateFilter = "running")}
                    >
                      {t($lang, "monitor.ctrRunning")}
                    </button>
                    <button
                      type="button"
                      class="tab-btn {ctrStateFilter === 'stopped'
                        ? 'tab-btn-active'
                        : ''}"
                      onclick={() => (ctrStateFilter = "stopped")}
                    >
                      {t($lang, "monitor.ctrStopped")}
                    </button>
                  </div>
                  <div class="tab-strip">
                    <button
                      type="button"
                      class="tab-btn {ctrSort === 'cpu'
                        ? 'tab-btn-active'
                        : ''}"
                      onclick={() => (ctrSort = "cpu")}
                    >
                      CPU%
                    </button>
                    <button
                      type="button"
                      class="tab-btn {ctrSort === 'mem'
                        ? 'tab-btn-active'
                        : ''}"
                      onclick={() => (ctrSort = "mem")}
                    >
                      MEM%
                    </button>
                    <button
                      type="button"
                      class="tab-btn {ctrSort === 'name'
                        ? 'tab-btn-active'
                        : ''}"
                      onclick={() => (ctrSort = "name")}
                    >
                      {t($lang, "monitor.ctrSortName")}
                    </button>
                  </div>
                </div>

                {#if filteredContainers.length === 0}
                  <div class="py-10 text-center text-xs text-zinc-500">
                    {t($lang, "monitor.ctrEmpty")}
                  </div>
                {:else}
                  <div
                    class="overflow-x-auto rounded-md border border-zinc-800 bg-zinc-950/60"
                  >
                    <table
                      class="w-full min-w-[920px] table-fixed border-collapse text-left text-xs"
                    >
                      <colgroup>
                        <col class="w-[22%]" />
                        <col class="w-[10%]" />
                        <col class="w-[7%]" />
                        <col class="w-[14%]" />
                        <col class="w-[14%]" />
                        <col class="w-[18%]" />
                        <col class="w-[15%]" />
                      </colgroup>
                      <thead
                        class="border-b border-zinc-800 bg-zinc-950 text-[11px] text-zinc-400"
                      >
                        <tr>
                          <th class="whitespace-nowrap px-2.5 py-2 font-medium">
                            {t($lang, "monitor.ctrColContainer")}
                          </th>
                          <th class="whitespace-nowrap px-2.5 py-2 font-medium">
                            {t($lang, "monitor.ctrColState")}
                          </th>
                          <th
                            class="whitespace-nowrap px-2.5 py-2 text-right font-medium"
                          >
                            CPU%
                          </th>
                          <th
                            class="whitespace-nowrap px-2.5 py-2 text-right font-medium"
                          >
                            {t($lang, "monitor.ctrColMem")}
                          </th>
                          <th class="whitespace-nowrap px-2.5 py-2 font-medium">
                            {t($lang, "monitor.ctrColIo")}
                          </th>
                          <th class="whitespace-nowrap px-2.5 py-2 font-medium">
                            {t($lang, "monitor.ctrColPorts")}
                          </th>
                          <th
                            class="whitespace-nowrap px-2.5 py-2 text-right font-medium"
                          >
                            {t($lang, "monitor.ctrColActions")}
                          </th>
                        </tr>
                      </thead>
                      <tbody class="divide-y divide-zinc-800/60">
                        {#each filteredContainers as c (c.id)}
                          {@const badge = containerStateBadge(c.state)}
                          {@const isRunning = c.state === "running"}
                          {@const busy = !!busyContainerIds[c.id]}
                          <tr class="hover:bg-zinc-800/40">
                            <td class="px-2.5 py-2">
                              <div class="flex items-center gap-1.5">
                                <span
                                  class="select-text truncate font-medium text-zinc-100"
                                  title={c.name}
                                >
                                  {c.name}
                                </span>
                                <span
                                  class="shrink-0 rounded bg-zinc-800 px-1 py-0.5 font-mono text-[10px] text-zinc-400"
                                >
                                  {c.id}
                                </span>
                              </div>
                              <div
                                class="mt-0.5 select-text truncate font-mono text-[11px] text-zinc-500"
                                title={c.image}
                              >
                                {c.image}
                              </div>
                            </td>
                            <td class="px-2.5 py-2">
                              <span
                                class="inline-flex max-w-full items-center gap-1 rounded px-1.5 py-0.5 text-[11px] {badge.pill}"
                                title={c.status || c.state}
                              >
                                <span
                                  class="h-1.5 w-1.5 shrink-0 rounded-full {badge.dot}"
                                ></span>
                                <span class="truncate">{c.state || "-"}</span>
                              </span>
                              <div
                                class="mt-0.5 truncate text-[10px] text-zinc-500"
                                title={c.status}
                              >
                                {c.status || "-"}
                              </div>
                            </td>
                            <td
                              class="whitespace-nowrap px-2.5 py-2 text-right font-mono tabular-nums {isRunning
                                ? pctTextColor(c.cpuPercent)
                                : 'text-zinc-500'}"
                            >
                              {isRunning ? `${c.cpuPercent.toFixed(1)}%` : "-"}
                            </td>
                            <td class="px-2.5 py-2 text-right font-mono">
                              {#if isRunning && c.memUsage}
                                <div
                                  class="tabular-nums {pctTextColor(
                                    c.memPercent,
                                  )}"
                                >
                                  {c.memPercent.toFixed(1)}%
                                </div>
                                <div
                                  class="mt-0.5 truncate text-[10px] text-zinc-500"
                                  title={c.memUsage}
                                >
                                  {c.memUsage}
                                </div>
                              {:else}
                                <span class="text-zinc-500">-</span>
                              {/if}
                            </td>
                            <td class="px-2.5 py-2 font-mono text-[10px]">
                              {#if isRunning && (c.netIo || c.blockIo)}
                                <div
                                  class="truncate text-sky-300/90"
                                  title={`Net: ${c.netIo}${c.pids > 0 ? ` · PIDs: ${c.pids}` : ""}`}
                                >
                                  N: {c.netIo || "-"}
                                </div>
                                <div
                                  class="mt-0.5 truncate text-amber-300/80"
                                  title={`Block: ${c.blockIo}${c.pids > 0 ? ` · PIDs: ${c.pids}` : ""}`}
                                >
                                  B: {c.blockIo || "-"}
                                </div>
                              {:else}
                                <span class="text-zinc-500">-</span>
                              {/if}
                            </td>
                            <td
                              class="px-2.5 py-2 font-mono text-[11px] text-zinc-400"
                            >
                              <div
                                class="select-text truncate"
                                title={c.ports || undefined}
                              >
                                {c.ports || "-"}
                              </div>
                            </td>
                            <td class="whitespace-nowrap px-2.5 py-2">
                              <div class="flex items-center justify-end gap-1">
                                {#if isRunning}
                                  <button
                                    type="button"
                                    disabled={busy}
                                    class="icon-btn !h-6 !w-6 text-red-400 hover:!bg-red-950/60 hover:text-red-300 disabled:opacity-40"
                                    title={t($lang, "monitor.ctrStop")}
                                    onclick={() =>
                                      void handleContainerAction(c, "stop")}
                                  >
                                    <SquareIcon size="12" />
                                  </button>
                                {:else}
                                  <button
                                    type="button"
                                    disabled={busy}
                                    class="icon-btn !h-6 !w-6 text-emerald-400 hover:!bg-emerald-950/60 hover:text-emerald-300 disabled:opacity-40"
                                    title={t($lang, "monitor.ctrStart")}
                                    onclick={() =>
                                      void handleContainerAction(c, "start")}
                                  >
                                    <PlayIcon size="12" />
                                  </button>
                                {/if}
                                <button
                                  type="button"
                                  disabled={busy}
                                  class="icon-btn !h-6 !w-6 text-amber-400 hover:!bg-amber-950/60 hover:text-amber-300 disabled:opacity-40"
                                  title={t($lang, "monitor.ctrRestart")}
                                  onclick={() =>
                                    void handleContainerAction(c, "restart")}
                                >
                                  <RotateCcwIcon
                                    size="12"
                                    class={busy ? "animate-spin" : ""}
                                  />
                                </button>
                                <button
                                  type="button"
                                  disabled={!isRunning || busy}
                                  class="icon-btn !h-6 !w-6 text-sky-400 hover:!bg-sky-950/60 hover:text-sky-300 disabled:opacity-30"
                                  title={isRunning
                                    ? t($lang, "monitor.ctrTerminal")
                                    : t($lang, "monitor.ctrNeedRunning")}
                                  onclick={() => {
                                    const target = toContainerTarget(c);
                                    if (target)
                                      onOpenContainerTerminal?.(target);
                                  }}
                                >
                                  <TerminalIcon size="12" />
                                </button>
                                <button
                                  type="button"
                                  disabled={!isRunning || busy}
                                  class="icon-btn !h-6 !w-6 text-emerald-400 hover:!bg-emerald-950/60 hover:text-emerald-300 disabled:opacity-30"
                                  title={isRunning
                                    ? t($lang, "monitor.ctrFiles")
                                    : t($lang, "monitor.ctrNeedRunning")}
                                  onclick={() => {
                                    const target = toContainerTarget(c);
                                    if (target) onOpenContainerSftp?.(target);
                                  }}
                                >
                                  <FolderIcon size="12" />
                                </button>
                              </div>
                            </td>
                          </tr>
                        {/each}
                      </tbody>
                    </table>
                  </div>
                {/if}
              {/if}
            {/if}
          {/if}
        </div>
      {/key}
    </div>
  </div>
</Dialog>
