<!-- @component Server Monitor modal opened by clicking the status bar's
     server status area. Tabs: Overview (CPU/Mem/Disk/Network/Latency),
     Processes, Containers (Docker / Podman / nerdctl). -->
<script lang="ts">
  import { onDestroy } from "svelte";
  import {
    EditIcon,
    ExternalLinkIcon,
    FolderIcon,
    HardDriveIcon,
    PauseIcon,
    PlayIcon,
    RefreshCwIcon,
    RotateCcwIcon,
    ScrollTextIcon,
    SearchIcon,
    ServerIcon,
    SquareIcon,
    TerminalIcon,
    XIcon,
  } from "$lib/icons";
  import { navProgress } from "$lib/progress";

  import { withBase } from "$lib/base";
  import { copyText } from "$lib/clipboard";
  import { formatRateUnit, formatRateValue, formatSize } from "$lib/format";
  import { lang, t } from "$lib/i18n";
  import {
    createContainerProxy,
    fetchDiskDetail,
    fetchHostConnections,
    fetchHostContainers,
    fetchHostDetail,
    fetchHostServices,
    fetchServiceLogs,
    runContainerAction,
    runServiceAction,
    type ConnectionEntry,
    type ContainerDetail,
    type DiskDetail,
    type DiskSmartDetail,
    type HostContainers,
    type HostDetail,
    type HostServices,
    type ServiceItem,
  } from "$lib/ops";
  import type { WsContainerTarget } from "$lib/protocol";
  import { linkColor, linkGlow, type LinkState } from "$lib/session/latency";
  import type { StatsData } from "$lib/session/stats";
  import { makeToast, toastError } from "$lib/toast";
  import ConfirmDialog from "./ConfirmDialog.svelte";
  import Dialog from "./Dialog.svelte";
  import MonitorConnectionsTab from "./monitor/MonitorConnectionsTab.svelte";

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

  type MonitorTab =
    "overview" | "services" | "processes" | "containers" | "connections";
  const MONITOR_TABS: readonly MonitorTab[] = [
    "overview",
    "services",
    "processes",
    "containers",
    "connections",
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
    } else if (next === "services" && !servicesLoaded && !servicesLoading) {
      void loadServices();
    } else if (
      next === "connections" &&
      !connectionsLoaded &&
      !connectionsLoading
    ) {
      void loadConnections();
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
  let confirmContainerAction = $state<{
    container: ContainerDetail;
    action: "stop" | "restart";
  } | null>(null);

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

  let gpuInfo = $derived(detail?.gpu ?? null);
  let gpuPct = $derived(
    stats?.gpu !== undefined && stats?.gpu !== null
      ? stats.gpu
      : (gpuInfo?.utilization ?? null),
  );

  function toContainerTarget(c: ContainerDetail): WsContainerTarget | null {
    const runtime = containersData?.runtime;
    if (!runtime) return null;
    return {
      runtime,
      id: c.id,
      name: c.name || c.id,
    };
  }

  // ---- Container batch selection, logs viewer & config editor ------------
  let selectedContainerIds = $state<Set<string>>(new Set());
  let batchContainerBusy = $state(false);
  let confirmBatchContainerAction = $state<"stop" | "restart" | null>(null);
  let logsContainerTarget = $state<{
    runtime: string;
    id: string;
    name: string;
  } | null>(null);
  let editContainerTarget = $state<{
    runtime: string;
    id: string;
    name: string;
  } | null>(null);

  function isAllFilteredContainersSelected(): boolean {
    return (
      filteredContainers.length > 0 &&
      filteredContainers.every((c) => selectedContainerIds.has(c.id))
    );
  }

  function toggleContainerSelect(id: string) {
    const next = new Set(selectedContainerIds);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    selectedContainerIds = next;
  }

  function toggleSelectAllContainers() {
    if (isAllFilteredContainersSelected()) {
      selectedContainerIds = new Set();
    } else {
      selectedContainerIds = new Set(filteredContainers.map((c) => c.id));
    }
  }

  async function runBatchContainerAction(action: "start" | "stop" | "restart") {
    const runtime = containersData?.runtime;
    if (!runtime || selectedContainerIds.size === 0 || batchContainerBusy)
      return;
    const ids = [...selectedContainerIds];
    batchContainerBusy = true;
    const done = navProgress.start();
    let ok = 0;
    try {
      await Promise.all(
        ids.map(async (id) => {
          busyContainerIds = { ...busyContainerIds, [id]: true };
          try {
            await runContainerAction({
              session: sessionName || undefined,
              sid: activeId >= 0 ? activeId : undefined,
              runtime,
              containerId: id,
              action,
            });
            ok++;
          } catch (err) {
            toastError(err);
          } finally {
            const next = { ...busyContainerIds };
            delete next[id];
            busyContainerIds = next;
          }
        }),
      );
      makeToast({
        kind: ok === ids.length ? "success" : "info",
        message: t($lang, "monitor.ctrBatchDone", { ok, total: ids.length }),
      });
      selectedContainerIds = new Set();
      await loadContainers(true);
    } finally {
      batchContainerBusy = false;
      done();
    }
  }

  /** Extract unique published host ports from Docker/Podman port strings
   *  (e.g. `0.0.0.0:8080->80/tcp, :::8080->80/tcp` → `[8080]`). */
  function parsePublishedPorts(ports: string): number[] {
    if (!ports) return [];
    const seen = new Set<number>();
    const re = /:(\d+)->/g;
    let m: RegExpExecArray | null;
    while ((m = re.exec(ports)) !== null) {
      const p = Number(m[1]);
      if (Number.isInteger(p) && p > 0 && p <= 65535) seen.add(p);
    }
    return [...seen].sort((a, b) => a - b);
  }

  let portPicker = $state<{
    name: string;
    ports: number[];
    host?: string | null;
  } | null>(null);
  let customPortInput = $state("");

  // ---- Disk SMART detail modal -------------------------------------------
  let diskDetailTarget = $state<DiskDetail | null>(null);
  let diskDetailData = $state<DiskSmartDetail | null>(null);
  let selectedDiskIdx = $state(0);
  let diskDetailLoading = $state(false);
  let diskDetailError = $state("");

  let activeDiskView = $derived.by(() => {
    if (!diskDetailData) return null;
    const list = diskDetailData.disks;
    if (list && list.length > 0) {
      return list[selectedDiskIdx] ?? list[0];
    }
    return diskDetailData;
  });

  async function openDiskDetail(d: DiskDetail) {
    diskDetailTarget = d;
    diskDetailData = null;
    selectedDiskIdx = 0;
    diskDetailError = "";
    diskDetailLoading = true;
    try {
      diskDetailData = await fetchDiskDetail(
        sessionName,
        activeId >= 0 ? activeId : null,
        d.fs,
        d.mount,
      );
    } catch (err) {
      diskDetailError = err instanceof Error ? err.message : String(err);
    } finally {
      diskDetailLoading = false;
    }
  }

  function closeDiskDetail() {
    diskDetailTarget = null;
    diskDetailData = null;
    selectedDiskIdx = 0;
    diskDetailError = "";
    diskDetailLoading = false;
  }

  function tempTextColor(temp: number | null | undefined): string {
    if (temp === null || temp === undefined) return "text-zinc-500";
    if (temp >= 75) return "text-red-400";
    if (temp >= 60) return "text-amber-300";
    return "text-emerald-300";
  }

  function healthBadgeCls(health: string): string {
    const h = health.trim().toLowerCase();
    if (h === "passed" || h === "ok" || h === "healthy" || h === "verified") {
      return "border-emerald-800/60 bg-emerald-950/70 text-emerald-300";
    }
    if (h.includes("fail") || h.includes("unhealthy") || h.includes("warn")) {
      return "border-red-800/60 bg-red-950/70 text-red-300";
    }
    return "border-zinc-700 bg-zinc-800 text-zinc-300";
  }

  async function openProxyPort(
    label: string,
    port: number,
    host?: string | null,
  ) {
    portPicker = null;
    try {
      const res = await createContainerProxy({
        session: sessionName,
        sid: activeId >= 0 ? activeId : null,
        host: host || undefined,
        port,
        label,
      });
      window.open(withBase(res.url), "_blank", "noopener");
    } catch (err) {
      toastError(err);
    }
  }

  function handleVisitPorts(
    label: string,
    ports: number[],
    host?: string | null,
  ) {
    if (ports.length === 0) {
      makeToast({ kind: "info", message: t($lang, "monitor.ctrNoPorts") });
      return;
    }
    if (ports.length === 1) {
      void openProxyPort(label, ports[0], host);
      return;
    }
    portPicker = { name: label, ports, host };
  }

  function containerVisitTarget(c: ContainerDetail): {
    ports: number[];
    host: string | null;
  } {
    const pub = parsePublishedPorts(c.ports);
    if (pub.length > 0) return { ports: pub, host: null };
    const listen = c.listenPorts ?? [];
    return { ports: listen, host: c.proxyHost ?? null };
  }

  function containerPortsDisplay(c: ContainerDetail): string {
    if (c.ports) return c.ports;
    const listen = c.listenPorts ?? [];
    if (listen.length === 0) return "";
    const prefix = c.proxyHost ? `${c.proxyHost}:` : "host:";
    return listen.map((p) => `${prefix}${p}`).join(", ");
  }

  function handleVisitContainer(c: ContainerDetail) {
    const { ports, host } = containerVisitTarget(c);
    if (ports.length === 0) {
      customPortInput = "";
      portPicker = { name: c.name || c.id, ports: [], host };
      return;
    }
    customPortInput = "";
    handleVisitPorts(c.name || c.id, ports, host);
  }

  // ---- Systemd services & journal logs -----------------------------------
  let servicesData = $state<HostServices | null>(null);
  let servicesLoading = $state(false);
  let servicesError = $state("");
  let servicesLoaded = false;
  let svcFilter = $state("");
  let svcStateFilter = $state<"all" | "active" | "failed" | "inactive">("all");
  let busyServiceUnits = $state<Record<string, boolean>>({});
  let svcLogUnit = $state<string | null>(null);
  let svcLogText = $state("");
  let svcLogLoading = $state(false);
  let svcLogError = $state("");

  async function loadServices(silent = false) {
    if (!silent) {
      servicesLoading = true;
      servicesError = "";
    }
    try {
      servicesData = await fetchHostServices(
        sessionName,
        activeId >= 0 ? activeId : null,
      );
      servicesLoaded = true;
      servicesError = "";
    } catch (err) {
      servicesError = err instanceof Error ? err.message : String(err);
      if (!silent) toastError(err);
    } finally {
      servicesLoading = false;
    }
  }

  async function handleServiceAction(
    svc: ServiceItem,
    action: "start" | "stop" | "restart",
  ) {
    if (busyServiceUnits[svc.unit]) return;
    busyServiceUnits = { ...busyServiceUnits, [svc.unit]: true };
    try {
      await runServiceAction({
        session: sessionName,
        sid: activeId >= 0 ? activeId : null,
        unit: svc.unit,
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
        message: t($lang, "monitor.svcActionDone", {
          unit: svc.unit,
          action: t($lang, actKey),
        }),
      });
      await loadServices(true);
    } catch (err) {
      toastError(err);
    } finally {
      const next = { ...busyServiceUnits };
      delete next[svc.unit];
      busyServiceUnits = next;
    }
  }

  async function openServiceLogs(unit: string) {
    svcLogUnit = unit;
    svcLogText = "";
    svcLogError = "";
    svcLogLoading = true;
    try {
      const res = await fetchServiceLogs(
        sessionName,
        activeId >= 0 ? activeId : null,
        unit,
        150,
      );
      svcLogText = res.logs;
    } catch (err) {
      svcLogError = err instanceof Error ? err.message : String(err);
    } finally {
      svcLogLoading = false;
    }
  }

  function closeServiceLogs() {
    svcLogUnit = null;
    svcLogText = "";
    svcLogError = "";
    svcLogLoading = false;
  }

  let filteredServices = $derived.by(() => {
    const list = servicesData?.services ?? [];
    const q = svcFilter.trim().toLowerCase();
    return list.filter((s) => {
      if (svcStateFilter === "active" && s.active !== "active") return false;
      if (svcStateFilter === "failed" && s.active !== "failed") return false;
      if (
        svcStateFilter === "inactive" &&
        (s.active === "active" || s.active === "failed")
      ) {
        return false;
      }
      if (!q) return true;
      return (
        s.unit.toLowerCase().includes(q) ||
        s.description.toLowerCase().includes(q) ||
        s.sub.toLowerCase().includes(q) ||
        (s.ports ?? []).some((p) => String(p).includes(q))
      );
    });
  });

  function serviceStateBadge(active: string): string {
    if (active === "active") {
      return "border-emerald-800/60 bg-emerald-950/70 text-emerald-300";
    }
    if (active === "failed") {
      return "border-red-800/60 bg-red-950/70 text-red-300";
    }
    return "border-zinc-700 bg-zinc-800/80 text-zinc-400";
  }

  // ---- Access records (connections + owning program/exe) -----------------
  type RecordedConnection = ConnectionEntry & { key: string; seenAt: number };
  let connectionsList = $state<RecordedConnection[]>([]);
  let connectionsLoading = $state(false);
  let connectionsError = $state("");
  let connectionsLoaded = false;
  let connIpFilter = $state("");
  let connPortFilter = $state("");
  let connDirFilter = $state<"all" | "inbound" | "outbound" | "listen">("all");
  const connectionMap = new Map<string, RecordedConnection>();

  async function loadConnections(silent = false) {
    if (!silent) {
      connectionsLoading = true;
      connectionsError = "";
    }
    try {
      const res = await fetchHostConnections(
        sessionName,
        activeId >= 0 ? activeId : null,
      );
      const now = res.timestamp || Math.floor(Date.now() / 1000);
      for (const entry of res.entries) {
        const key = `${entry.proto}|${entry.direction}|${entry.localPort}|${entry.remoteAddr}|${entry.remotePort}|${entry.pid}`;
        const existing = connectionMap.get(key);
        connectionMap.set(key, {
          ...entry,
          key,
          seenAt: existing ? existing.seenAt : now,
        });
      }
      // Keep the most recent 1000 records bounded.
      const all = [...connectionMap.values()].sort(
        (a, b) => b.seenAt - a.seenAt,
      );
      if (all.length > 1000) {
        for (const old of all.slice(1000)) connectionMap.delete(old.key);
      }
      connectionsList = all.slice(0, 1000);
      connectionsLoaded = true;
      connectionsError = "";
    } catch (err) {
      connectionsError = err instanceof Error ? err.message : String(err);
      if (!silent) toastError(err);
    } finally {
      connectionsLoading = false;
    }
  }

  const CONN_PAGE_SIZE = 80;
  let connVisibleCount = $state(CONN_PAGE_SIZE);

  let filteredConnections = $derived.by(() => {
    const ipQ = connIpFilter.trim().toLowerCase();
    const portQ = connPortFilter.trim();
    return connectionsList.filter((c) => {
      if (connDirFilter !== "all" && c.direction !== connDirFilter) {
        return false;
      }
      if (
        ipQ &&
        !c.remoteAddr.toLowerCase().includes(ipQ) &&
        !c.localAddr.toLowerCase().includes(ipQ)
      ) {
        return false;
      }
      if (
        portQ &&
        !String(c.localPort).includes(portQ) &&
        !String(c.remotePort).includes(portQ)
      ) {
        return false;
      }
      return true;
    });
  });

  let visibleConnections = $derived(
    filteredConnections.slice(0, connVisibleCount),
  );

  $effect(() => {
    void connIpFilter;
    void connPortFilter;
    void connDirFilter;
    connVisibleCount = CONN_PAGE_SIZE;
  });

  function handleBodyScroll(e: Event) {
    const el = e.currentTarget as HTMLElement;
    const nearBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 120;
    if (!nearBottom) return;
    if (
      activeTab === "connections" &&
      connVisibleCount < filteredConnections.length
    ) {
      connVisibleCount = Math.min(
        filteredConnections.length,
        connVisibleCount + CONN_PAGE_SIZE,
      );
    } else if (
      activeTab === "processes" &&
      procVisibleCount < filteredProcesses.length
    ) {
      procVisibleCount = Math.min(
        filteredProcesses.length,
        procVisibleCount + PROC_PAGE_SIZE,
      );
    }
  }

  function formatEpochTime(sec: number): string {
    if (!sec) return "-";
    const d = new Date(sec * 1000);
    return d.toLocaleTimeString(undefined, { hour12: false });
  }

  async function copyCell(value: string) {
    const trimmed = value.trim();
    if (!trimmed || trimmed === "-") return;
    const ok = await copyText(trimmed);
    const preview = trimmed.length > 48 ? `${trimmed.slice(0, 48)}…` : trimmed;
    makeToast({
      kind: ok ? "success" : "error",
      message: ok
        ? t($lang, "monitor.copiedCell", { value: preview })
        : t($lang, "file.toastCopyFail"),
    });
  }

  function connDirBadge(dir: ConnectionEntry["direction"]): {
    label: string;
    cls: string;
  } {
    if (dir === "inbound") {
      return {
        label: t($lang, "monitor.connInbound"),
        cls: "bg-emerald-950/70 text-emerald-300 border-emerald-800/60",
      };
    }
    if (dir === "outbound") {
      return {
        label: t($lang, "monitor.connOutbound"),
        cls: "bg-sky-950/70 text-sky-300 border-sky-800/60",
      };
    }
    return {
      label: t($lang, "monitor.connListen"),
      cls: "bg-zinc-800 text-zinc-300 border-zinc-700",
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
    } else if (activeTab === "services") {
      void loadServices();
    } else if (activeTab === "connections") {
      void loadConnections();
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
      servicesData = null;
      servicesError = "";
      servicesLoaded = false;
      closeServiceLogs();
      connectionsList = [];
      connectionsError = "";
      connectionsLoaded = false;
      connectionMap.clear();
      portPicker = null;
      closeDiskDetail();
      void loadDetail();
      if (activeTab === "containers") void loadContainers();
      else if (activeTab === "services") void loadServices();
      else if (activeTab === "connections") void loadConnections();
    } else if (!open && prevOpen) {
      autoRefresh = false;
      containersLoaded = false;
      servicesLoaded = false;
      connectionsLoaded = false;
      portPicker = null;
      closeServiceLogs();
      closeDiskDetail();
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
      } else if (activeTab === "connections") {
        if (!connectionsLoading) void loadConnections(true);
      } else if (!detailLoading) {
        void loadDetail(true);
      }
    }, 3000);
    return () => stopAuto();
  });

  onDestroy(stopAuto);

  const PROC_PAGE_SIZE = 60;
  let procVisibleCount = $state(PROC_PAGE_SIZE);

  let filteredProcesses = $derived.by(() => {
    const list = detail?.processes ?? [];
    const q = procFilter.trim().toLowerCase();
    const filtered = q
      ? list.filter(
          (p) =>
            String(p.pid).includes(q) ||
            p.user.toLowerCase().includes(q) ||
            p.command.toLowerCase().includes(q) ||
            (p.ports ?? []).some((pt) => String(pt).includes(q)),
        )
      : [...list];
    filtered.sort((a, b) =>
      procSort === "cpu" ? b.cpu - a.cpu : b.mem - a.mem,
    );
    return filtered;
  });

  let visibleProcesses = $derived(filteredProcesses.slice(0, procVisibleCount));

  $effect(() => {
    void procFilter;
    void procSort;
    procVisibleCount = PROC_PAGE_SIZE;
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
        c.ports.toLowerCase().includes(q) ||
        (c.proxyHost ?? "").toLowerCase().includes(q) ||
        (c.listenPorts ?? []).some((p) => String(p).includes(q))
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
    activeTab === "containers"
      ? containersLoading
      : activeTab === "services"
        ? servicesLoading
        : detailLoading,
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
        {#each [{ id: "overview", label: t($lang, "monitor.tabOverview") }, { id: "services", label: t($lang, "monitor.tabServices") }, { id: "processes", label: t($lang, "monitor.tabProcesses") }, { id: "containers", label: t($lang, "monitor.tabContainers") }, { id: "connections", label: t($lang, "monitor.tabConnections") }] as tab}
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
      onscroll={handleBodyScroll}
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

              <!-- CPU / GPU / Memory / Live Network cards -->
              <div
                class="mb-4 grid grid-cols-1 gap-3 sm:grid-cols-2 md:grid-cols-4 text-xs"
              >
                <!-- CPU -->
                <div
                  class="rounded-md border border-zinc-800 bg-zinc-950/70 p-3"
                >
                  <div class="flex items-center justify-between gap-2">
                    <div class="flex min-w-0 items-center gap-1.5">
                      <span class="font-medium text-zinc-300">CPU</span>
                      {#if detail?.cpuTemp !== undefined && detail?.cpuTemp !== null}
                        <span
                          class="font-mono text-[11px] {tempTextColor(
                            detail.cpuTemp,
                          )}"
                        >
                          {Math.round(detail.cpuTemp)}°C
                        </span>
                      {/if}
                    </div>
                    <span class="shrink-0 font-mono text-zinc-100">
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
                  <div class="mt-2 space-y-0.5 text-[11px] text-zinc-500">
                    <p class="truncate">
                      {t($lang, "monitor.physCores", {
                        v:
                          detail?.cpuTopology ||
                          String(detail?.cpuPhysCores || detail?.cpuCores || 1),
                      })}
                    </p>
                    <p class="truncate">
                      {t($lang, "monitor.logicalCores", {
                        n: detail?.cpuCores ?? 1,
                      })}
                    </p>
                  </div>
                </div>

                <!-- GPU -->
                <div
                  class="rounded-md border border-zinc-800 bg-zinc-950/70 p-3"
                >
                  <div class="flex items-center justify-between gap-2">
                    <span class="font-medium text-zinc-300">GPU</span>
                    <div
                      class="flex items-center gap-1.5 font-mono tabular-nums"
                    >
                      {#if gpuInfo?.tempC !== undefined}
                        <span class="text-[11px] text-amber-400/90"
                          >{gpuInfo.tempC.toFixed(1)}°C</span
                        >
                      {/if}
                      <span class="text-zinc-100">
                        {gpuPct !== null ? `${gpuPct.toFixed(1)}%` : "-"}
                      </span>
                    </div>
                  </div>
                  <div
                    class="mt-2 h-2 w-full overflow-hidden rounded-full bg-zinc-800"
                  >
                    <div
                      class="h-full transition-all duration-300 {barColor(
                        gpuPct ?? 0,
                      )}"
                      style:width={`${Math.min(100, Math.max(0, gpuPct ?? 0))}%`}
                    ></div>
                  </div>
                  {#if gpuInfo}
                    <p
                      class="mt-2 truncate text-[11px] font-medium text-zinc-300"
                      title={gpuInfo.name}
                    >
                      {gpuInfo.name}
                    </p>
                    <p
                      class="mt-0.5 truncate font-mono text-[10px] tabular-nums text-zinc-500"
                      title={[
                        gpuInfo.memTotalMb
                          ? `显存 ${gpuInfo.memUsedMb ?? 0} / ${gpuInfo.memTotalMb} MB`
                          : "",
                        gpuInfo.freqMhz
                          ? `频率 ${gpuInfo.freqMhz}${gpuInfo.maxFreqMhz ? ` / ${gpuInfo.maxFreqMhz}` : ""} MHz`
                          : "",
                        gpuInfo.driver ? `驱动 ${gpuInfo.driver}` : "",
                      ]
                        .filter(Boolean)
                        .join(" · ")}
                    >
                      {#if gpuInfo.memTotalMb}
                        显存 {gpuInfo.memUsedMb !== undefined
                          ? `${formatSize(gpuInfo.memUsedMb * 1048576)} / `
                          : ""}{formatSize(gpuInfo.memTotalMb * 1048576)}
                      {/if}
                      {#if gpuInfo.freqMhz}
                        {gpuInfo.memTotalMb
                          ? " · "
                          : ""}{gpuInfo.freqMhz}{gpuInfo.maxFreqMhz
                          ? `/${gpuInfo.maxFreqMhz}`
                          : ""} MHz
                      {/if}
                      {#if gpuInfo.driver}
                        {gpuInfo.memTotalMb || gpuInfo.freqMhz
                          ? " · "
                          : ""}{gpuInfo.driver}
                      {/if}
                    </p>
                  {:else}
                    <p class="mt-2 truncate text-[11px] text-zinc-500">
                      {gpuPct !== null ? "dGPU / DRM" : "未检测到 GPU"}
                    </p>
                  {/if}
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
                  <div
                    class="mt-2 space-y-0.5 font-mono text-[11px] text-zinc-500"
                  >
                    {#if detail && detail.memory.totalKb > 0}
                      <p class="truncate">
                        {fmtKb(detail.memory.usedKb)} / {fmtKb(
                          detail.memory.totalKb,
                        )}
                      </p>
                      {#if detail.memory.swapTotalKb > 0}
                        <p class="truncate">
                          Swap {fmtKb(detail.memory.swapUsedKb)} / {fmtKb(
                            detail.memory.swapTotalKb,
                          )}
                        </p>
                      {/if}
                    {:else}
                      <p>-</p>
                    {/if}
                  </div>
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
                  class="flex items-center justify-between gap-2 border-b border-zinc-800 px-3 py-2 text-xs font-medium text-zinc-300"
                >
                  <div class="flex items-center gap-1.5">
                    <HardDriveIcon size="13" class="text-amber-400" />
                    <span>{t($lang, "monitor.disks")}</span>
                  </div>
                  {#if detail && (detail.diskIoReadBps !== undefined || detail.diskIoWriteBps !== undefined)}
                    <div
                      class="flex items-center gap-3 font-mono text-[11px] font-normal"
                    >
                      <span class="text-sky-300">
                        R {formatRateValue(detail.diskIoReadBps ?? 0)}
                        {formatRateUnit(detail.diskIoReadBps ?? 0)}
                      </span>
                      <span class="text-emerald-300">
                        W {formatRateValue(detail.diskIoWriteBps ?? 0)}
                        {formatRateUnit(detail.diskIoWriteBps ?? 0)}
                      </span>
                    </div>
                  {/if}
                </div>
                {#if !detail || detail.disks.length === 0}
                  <p class="px-3 py-3 text-xs text-zinc-500">-</p>
                {:else}
                  <div class="divide-y divide-zinc-800/60">
                    {#each detail.disks as d (d.mount)}
                      <div
                        class="grid grid-cols-[minmax(72px,0.7fr)_minmax(100px,1.2fr)_minmax(140px,auto)_100px_auto] items-center gap-3 px-3 py-2 text-xs"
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
                          class="whitespace-nowrap text-right font-mono text-[11px] text-zinc-400"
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
                        <button
                          type="button"
                          class="btn-secondary-sm shrink-0 whitespace-nowrap !px-2 !py-0.5 text-[10px]"
                          onclick={() => void openDiskDetail(d)}
                        >
                          {t($lang, "monitor.diskDetailBtn")}
                        </button>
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
                        class="grid grid-cols-[minmax(72px,0.6fr)_minmax(140px,1.6fr)_auto] items-center gap-3 px-3 py-1.5 font-mono"
                      >
                        <span class="truncate text-zinc-200">{net.iface}</span>
                        <div
                          class="min-w-0 space-y-0.5 text-[11px] text-zinc-500"
                          title={[
                            net.ip ? `IP: ${net.ip}` : "",
                            net.ipv6 ? `IPv6: ${net.ipv6}` : "",
                            net.gateway ? `GW: ${net.gateway}` : "",
                          ]
                            .filter(Boolean)
                            .join(" · ") || undefined}
                        >
                          {#if net.ip || net.gateway}
                            <p class="truncate">
                              {net.ip || "-"}{net.gateway
                                ? ` · GW ${net.gateway}`
                                : ""}
                            </p>
                          {/if}
                          {#if net.ipv6}
                            <p class="truncate text-zinc-500/90">
                              IPv6 {net.ipv6}
                            </p>
                          {/if}
                        </div>
                        <div
                          class="flex items-center justify-end gap-4 whitespace-nowrap text-[11px]"
                        >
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
                      <th class="px-2.5 py-2 text-center font-medium">PID</th>
                      <th class="px-2.5 py-2 text-center font-medium">USER</th>
                      <th class="px-2.5 py-2 text-center font-medium">CPU%</th>
                      <th class="px-2.5 py-2 text-center font-medium">MEM%</th>
                      <th class="px-2.5 py-2 text-center font-medium">RSS</th>
                      <th class="px-2.5 py-2 text-center font-medium">
                        {t($lang, "monitor.colPorts")}
                      </th>
                      <th class="px-2.5 py-2 text-center font-medium">
                        COMMAND
                      </th>
                      <th class="px-2.5 py-2 text-center font-medium">
                        {t($lang, "monitor.colActions")}
                      </th>
                    </tr>
                  </thead>
                  <tbody class="divide-y divide-zinc-800/60">
                    {#each visibleProcesses as p (p.pid)}
                      {@const pPorts = p.ports ?? []}
                      <tr class="hover:bg-zinc-800/40">
                        <td
                          class="cursor-pointer px-2.5 py-1.5 text-center text-zinc-400 hover:text-indigo-300"
                          onclick={() => void copyCell(String(p.pid))}
                        >
                          {p.pid}
                        </td>
                        <td
                          class="cursor-pointer px-2.5 py-1.5 text-center text-zinc-300 hover:text-indigo-300"
                          onclick={() => void copyCell(p.user)}
                        >
                          {p.user}
                        </td>
                        <td
                          class="px-2.5 py-1.5 text-center tabular-nums {pctTextColor(
                            p.cpu,
                          )}"
                        >
                          {p.cpu.toFixed(1)}
                        </td>
                        <td
                          class="px-2.5 py-1.5 text-center tabular-nums {pctTextColor(
                            p.mem,
                          )}"
                        >
                          {p.mem.toFixed(1)}
                        </td>
                        <td
                          class="px-2.5 py-1.5 text-center tabular-nums text-zinc-400"
                        >
                          {fmtKb(p.rssKb)}
                        </td>
                        <td
                          class="max-w-[120px] truncate px-2.5 py-1.5 text-center text-[11px] text-sky-300"
                          title={pPorts.length > 0
                            ? pPorts.join(", ")
                            : undefined}
                        >
                          {#if pPorts.length > 0}
                            {pPorts.map((pt) => `:${pt}`).join(", ")}
                          {:else}
                            <span class="text-zinc-600">-</span>
                          {/if}
                        </td>
                        <td
                          class="max-w-[320px] cursor-pointer select-text truncate px-2.5 py-1.5 text-zinc-200 hover:text-indigo-300"
                          title={p.command}
                          onclick={() => void copyCell(p.command)}
                        >
                          {p.command}
                        </td>
                        <td class="whitespace-nowrap px-2.5 py-1.5 text-center">
                          <button
                            type="button"
                            disabled={pPorts.length === 0}
                            class="icon-btn !h-6 !w-6 text-indigo-400 hover:!bg-indigo-950/60 hover:text-indigo-300 disabled:opacity-25"
                            title={pPorts.length === 0
                              ? t($lang, "monitor.ctrNoPorts")
                              : t($lang, "monitor.ctrVisit")}
                            onclick={() =>
                              handleVisitPorts(
                                p.command.split(/\s+/)[0] || `PID ${p.pid}`,
                                pPorts,
                              )}
                          >
                            <ExternalLinkIcon size="12" />
                          </button>
                        </td>
                      </tr>
                    {/each}
                  </tbody>
                </table>
              </div>
              {#if visibleProcesses.length < filteredProcesses.length}
                <div
                  class="mt-2.5 flex items-center justify-between text-[11px] text-zinc-500"
                >
                  <span>
                    {t($lang, "monitor.procShowing", {
                      shown: visibleProcesses.length,
                      total: filteredProcesses.length,
                    })}
                  </span>
                  <button
                    type="button"
                    class="btn-secondary-sm"
                    onclick={() =>
                      (procVisibleCount = Math.min(
                        filteredProcesses.length,
                        procVisibleCount + PROC_PAGE_SIZE,
                      ))}
                  >
                    {t($lang, "monitor.connLoadMore")}
                  </button>
                </div>
              {/if}
            {/if}
          {:else if activeTab === "containers"}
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
                    class="flex h-8 min-w-[180px] flex-1 items-center gap-1.5 rounded-md border border-zinc-700 bg-zinc-950 px-2.5 focus-within:border-indigo-500/70"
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

                {#if selectedContainerIds.size > 0}
                  <div
                    class="mb-2.5 flex flex-wrap items-center gap-2 rounded-md border border-indigo-800/60 bg-indigo-950/35 px-3 py-1.5 text-xs"
                  >
                    <span class="font-medium text-indigo-200 tabular-nums">
                      {t($lang, "monitor.ctrSelectedCount", {
                        n: selectedContainerIds.size,
                      })}
                    </span>
                    <div class="flex-1"></div>
                    <button
                      type="button"
                      class="btn-secondary-sm inline-flex items-center gap-1 text-emerald-300"
                      disabled={batchContainerBusy}
                      onclick={() => void runBatchContainerAction("start")}
                    >
                      <PlayIcon size="11" />
                      <span>{t($lang, "monitor.ctrBatchStart")}</span>
                    </button>
                    <button
                      type="button"
                      class="btn-secondary-sm inline-flex items-center gap-1 text-amber-300"
                      disabled={batchContainerBusy}
                      onclick={() => (confirmBatchContainerAction = "restart")}
                    >
                      <RotateCcwIcon
                        size="11"
                        class={batchContainerBusy ? "animate-spin" : ""}
                      />
                      <span>{t($lang, "monitor.ctrBatchRestart")}</span>
                    </button>
                    <button
                      type="button"
                      class="btn-secondary-sm inline-flex items-center gap-1 text-red-300"
                      disabled={batchContainerBusy}
                      onclick={() => (confirmBatchContainerAction = "stop")}
                    >
                      <SquareIcon size="11" />
                      <span>{t($lang, "monitor.ctrBatchStop")}</span>
                    </button>
                    <button
                      type="button"
                      class="text-[11px] text-zinc-400 hover:text-zinc-200"
                      disabled={batchContainerBusy}
                      onclick={() => (selectedContainerIds = new Set())}
                    >
                      {t($lang, "monitor.ctrBatchClear")}
                    </button>
                  </div>
                {/if}

                {#if filteredContainers.length === 0}
                  <div class="py-10 text-center text-xs text-zinc-500">
                    {t($lang, "monitor.ctrEmpty")}
                  </div>
                {:else}
                  <div
                    class="overflow-x-auto rounded-md border border-zinc-800 bg-zinc-950/60"
                  >
                    <table
                      class="w-full min-w-[1020px] table-fixed border-collapse text-left text-xs"
                    >
                      <colgroup>
                        <col class="w-[36px]" />
                        <col class="w-[19%]" />
                        <col class="w-[10%]" />
                        <col class="w-[7%]" />
                        <col class="w-[12%]" />
                        <col class="w-[13%]" />
                        <col class="w-[15%]" />
                        <col class="w-[21%]" />
                      </colgroup>
                      <thead
                        class="border-b border-zinc-800 bg-zinc-950 text-[11px] text-zinc-400"
                      >
                        <tr>
                          <th class="px-2 py-2 text-center">
                            <input
                              type="checkbox"
                              checked={isAllFilteredContainersSelected()}
                              onchange={toggleSelectAllContainers}
                              class="h-3.5 w-3.5 cursor-pointer rounded border-zinc-600 bg-zinc-900 accent-indigo-500"
                            />
                          </th>
                          <th
                            class="whitespace-nowrap px-2.5 py-2 text-center font-medium"
                          >
                            {t($lang, "monitor.ctrColContainer")}
                          </th>
                          <th
                            class="whitespace-nowrap px-2.5 py-2 text-center font-medium"
                          >
                            {t($lang, "monitor.ctrColState")}
                          </th>
                          <th
                            class="whitespace-nowrap px-2.5 py-2 text-center font-medium"
                          >
                            CPU%
                          </th>
                          <th
                            class="whitespace-nowrap px-2.5 py-2 text-center font-medium"
                          >
                            {t($lang, "monitor.ctrColMem")}
                          </th>
                          <th
                            class="whitespace-nowrap px-2.5 py-2 text-center font-medium"
                          >
                            {t($lang, "monitor.ctrColIo")}
                          </th>
                          <th
                            class="whitespace-nowrap px-2.5 py-2 text-center font-medium"
                          >
                            {t($lang, "monitor.ctrColPorts")}
                          </th>
                          <th
                            class="whitespace-nowrap px-2.5 py-2 text-center font-medium"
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
                          {@const portsText = containerPortsDisplay(c)}
                          <tr
                            class="hover:bg-zinc-800/40"
                            ondblclick={() => {
                              if (!isRunning || busy) return;
                              const target = toContainerTarget(c);
                              if (target) onOpenContainerTerminal?.(target);
                            }}
                          >
                            <td
                              class="px-2 py-2 text-center"
                              ondblclick={(e) => e.stopPropagation()}
                            >
                              <input
                                type="checkbox"
                                checked={selectedContainerIds.has(c.id)}
                                onchange={() => toggleContainerSelect(c.id)}
                                class="h-3.5 w-3.5 cursor-pointer rounded border-zinc-600 bg-zinc-900 accent-indigo-500"
                              />
                            </td>
                            <td class="px-2.5 py-2">
                              <div class="flex items-center gap-1.5">
                                <button
                                  type="button"
                                  class="cursor-pointer select-text truncate text-left font-medium text-zinc-100 hover:text-indigo-300"
                                  title={c.name}
                                  onclick={() => void copyCell(c.name)}
                                >
                                  {c.name}
                                </button>
                                <button
                                  type="button"
                                  class="shrink-0 cursor-pointer rounded bg-zinc-800 px-1 py-0.5 font-mono text-[10px] text-zinc-400 hover:text-indigo-300"
                                  onclick={() => void copyCell(c.id)}
                                >
                                  {c.id}
                                </button>
                              </div>
                              <button
                                type="button"
                                class="mt-0.5 block max-w-full cursor-pointer select-text truncate text-left font-mono text-[11px] text-zinc-500 hover:text-indigo-300"
                                title={c.image}
                                onclick={() => void copyCell(c.image)}
                              >
                                {c.image}
                              </button>
                            </td>
                            <td class="px-2.5 py-2 text-center">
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
                              class="whitespace-nowrap px-2.5 py-2 text-center font-mono tabular-nums {isRunning
                                ? pctTextColor(c.cpuPercent)
                                : 'text-zinc-500'}"
                            >
                              {isRunning ? `${c.cpuPercent.toFixed(1)}%` : "-"}
                            </td>
                            <td class="px-2.5 py-2 text-center font-mono">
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
                            <td
                              class="px-2.5 py-2 text-center font-mono text-[10px]"
                            >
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
                              class="px-2.5 py-2 text-center font-mono text-[11px] text-zinc-400"
                            >
                              <button
                                type="button"
                                class="block w-full cursor-pointer select-text truncate text-center hover:text-indigo-300"
                                title={portsText || undefined}
                                onclick={() => void copyCell(portsText)}
                              >
                                {portsText || "-"}
                              </button>
                            </td>
                            <td class="whitespace-nowrap px-2.5 py-2">
                              <div
                                class="flex items-center justify-center gap-1"
                              >
                                {#if isRunning}
                                  <button
                                    type="button"
                                    disabled={busy}
                                    class="icon-btn !h-6 !w-6 text-red-400 hover:!bg-red-950/60 hover:text-red-300 disabled:opacity-40"
                                    title={t($lang, "monitor.ctrStop")}
                                    onclick={() =>
                                      (confirmContainerAction = {
                                        container: c,
                                        action: "stop",
                                      })}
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
                                    (confirmContainerAction = {
                                      container: c,
                                      action: "restart",
                                    })}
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
                                <button
                                  type="button"
                                  disabled={busy}
                                  class="icon-btn !h-6 !w-6 text-cyan-400 hover:!bg-cyan-950/60 hover:text-cyan-300 disabled:opacity-30"
                                  title={t($lang, "monitor.ctrLogs")}
                                  onclick={() => {
                                    const rt = containersData?.runtime;
                                    if (rt) {
                                      logsContainerTarget = {
                                        runtime: rt,
                                        id: c.id,
                                        name: c.name || c.id,
                                      };
                                    }
                                  }}
                                >
                                  <ScrollTextIcon size="12" />
                                </button>
                                <button
                                  type="button"
                                  disabled={busy}
                                  class="icon-btn !h-6 !w-6 text-violet-400 hover:!bg-violet-950/60 hover:text-violet-300 disabled:opacity-30"
                                  title={t($lang, "monitor.ctrEdit")}
                                  onclick={() => {
                                    const rt = containersData?.runtime;
                                    if (rt) {
                                      editContainerTarget = {
                                        runtime: rt,
                                        id: c.id,
                                        name: c.name || c.id,
                                      };
                                    }
                                  }}
                                >
                                  <EditIcon size="12" />
                                </button>
                                <button
                                  type="button"
                                  disabled={!isRunning || busy}
                                  class="icon-btn !h-6 !w-6 text-indigo-400 hover:!bg-indigo-950/60 hover:text-indigo-300 disabled:opacity-30"
                                  title={!isRunning
                                    ? t($lang, "monitor.ctrNeedRunning")
                                    : t($lang, "monitor.ctrVisit")}
                                  onclick={() => handleVisitContainer(c)}
                                >
                                  <ExternalLinkIcon size="12" />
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
          {:else if activeTab === "services"}
            <div class="mb-3 flex flex-wrap items-center gap-2 text-xs">
              <div
                class="flex min-w-[180px] flex-1 items-center gap-1.5 rounded border border-zinc-700 bg-zinc-950 px-2.5 py-1.5"
              >
                <SearchIcon size="13" class="shrink-0 text-zinc-500" />
                <input
                  type="text"
                  bind:value={svcFilter}
                  placeholder={t($lang, "monitor.svcFilterPh")}
                  class="min-w-0 flex-1 bg-transparent text-xs text-zinc-100 outline-none placeholder:text-zinc-600"
                />
              </div>
              <div class="tab-strip">
                {#each [{ id: "all", label: t($lang, "monitor.svcAll") }, { id: "active", label: t($lang, "monitor.svcActive") }, { id: "failed", label: t($lang, "monitor.svcFailed") }, { id: "inactive", label: t($lang, "monitor.svcInactive") }] as f}
                  <button
                    type="button"
                    class="tab-btn {svcStateFilter === f.id
                      ? 'tab-btn-active'
                      : ''}"
                    onclick={() =>
                      (svcStateFilter = f.id as typeof svcStateFilter)}
                  >
                    {f.label}
                  </button>
                {/each}
              </div>
            </div>

            {#if servicesLoading && !servicesData}
              <div
                class="flex items-center justify-center gap-2 py-12 text-xs text-zinc-400"
              >
                <RefreshCwIcon size="14" class="animate-spin" />
                <span>{t($lang, "common.loading")}</span>
              </div>
            {:else if servicesError}
              <p
                class="rounded border border-red-900/60 bg-red-950/40 px-3 py-2 text-xs text-red-300"
              >
                {servicesError}
              </p>
            {:else if servicesData && !servicesData.available}
              <div class="py-10 text-center text-xs text-zinc-500">
                {servicesData.note || t($lang, "monitor.svcEmpty")}
              </div>
            {:else if filteredServices.length === 0}
              <div class="py-10 text-center text-xs text-zinc-500">
                {t($lang, "monitor.svcEmpty")}
              </div>
            {:else}
              <div
                class="overflow-x-auto rounded-md border border-zinc-800 bg-zinc-950/60"
              >
                <table class="w-full border-collapse text-left text-xs">
                  <thead
                    class="border-b border-zinc-800 bg-zinc-950 text-[11px] text-zinc-400"
                  >
                    <tr>
                      <th class="px-2.5 py-2 font-medium"
                        >{t($lang, "monitor.svcColUnit")}</th
                      >
                      <th class="px-2.5 py-2 text-center font-medium"
                        >{t($lang, "monitor.svcColState")}</th
                      >
                      <th class="px-2.5 py-2 text-center font-medium"
                        >{t($lang, "monitor.colPorts")}</th
                      >
                      <th class="px-2.5 py-2 font-medium"
                        >{t($lang, "monitor.svcColDesc")}</th
                      >
                      <th class="px-2.5 py-2 text-right font-medium"
                        >{t($lang, "monitor.svcColActions")}</th
                      >
                    </tr>
                  </thead>
                  <tbody class="divide-y divide-zinc-800/60">
                    {#each filteredServices as svc (svc.unit)}
                      {@const busy = !!busyServiceUnits[svc.unit]}
                      {@const svcPorts = svc.ports ?? []}
                      <tr class="hover:bg-zinc-800/40">
                        <td
                          class="max-w-[220px] truncate px-2.5 py-1.5 font-mono text-zinc-200"
                          title={svc.unit}
                        >
                          {svc.unit}
                        </td>
                        <td class="px-2.5 py-1.5 text-center">
                          <span
                            class="inline-flex rounded border px-1.5 py-0.5 font-mono text-[10px] {serviceStateBadge(
                              svc.active,
                            )}"
                          >
                            {svc.active} ({svc.sub})
                          </span>
                        </td>
                        <td
                          class="max-w-[120px] truncate px-2.5 py-1.5 text-center font-mono text-[11px] text-sky-300"
                          title={svcPorts.length > 0
                            ? svcPorts.join(", ")
                            : undefined}
                        >
                          {#if svcPorts.length > 0}
                            {svcPorts.map((pt) => `:${pt}`).join(", ")}
                          {:else}
                            <span class="text-zinc-600">-</span>
                          {/if}
                        </td>
                        <td
                          class="max-w-[280px] truncate px-2.5 py-1.5 text-[11px] text-zinc-400"
                          title={svc.description}
                        >
                          {svc.description || "-"}
                        </td>
                        <td class="px-2.5 py-1.5">
                          <div class="flex items-center justify-end gap-1">
                            {#if svcPorts.length > 0}
                              <button
                                type="button"
                                class="icon-btn-sm text-indigo-400 hover:text-indigo-300"
                                title={t($lang, "monitor.ctrVisit")}
                                onclick={() =>
                                  handleVisitPorts(svc.unit, svcPorts)}
                              >
                                <ExternalLinkIcon size="12" />
                              </button>
                            {/if}
                            {#if svc.active !== "active"}
                              <button
                                type="button"
                                class="icon-btn-sm hover:text-emerald-300"
                                disabled={busy}
                                title={t($lang, "monitor.svcStart")}
                                onclick={() =>
                                  void handleServiceAction(svc, "start")}
                              >
                                <PlayIcon size="12" />
                              </button>
                            {:else}
                              <button
                                type="button"
                                class="icon-btn-sm hover:text-red-300"
                                disabled={busy}
                                title={t($lang, "monitor.svcStop")}
                                onclick={() =>
                                  void handleServiceAction(svc, "stop")}
                              >
                                <SquareIcon size="12" />
                              </button>
                            {/if}
                            <button
                              type="button"
                              class="icon-btn-sm hover:text-amber-300"
                              disabled={busy}
                              title={t($lang, "monitor.svcRestart")}
                              onclick={() =>
                                void handleServiceAction(svc, "restart")}
                            >
                              <RotateCcwIcon size="12" />
                            </button>
                            <button
                              type="button"
                              class="btn-secondary-sm !px-2 !py-0.5 text-[10px]"
                              onclick={() => void openServiceLogs(svc.unit)}
                            >
                              {t($lang, "monitor.svcLogs")}
                            </button>
                          </div>
                        </td>
                      </tr>
                    {/each}
                  </tbody>
                </table>
              </div>
            {/if}
          {:else if activeTab === "connections"}
            <MonitorConnectionsTab
              bind:ipFilter={connIpFilter}
              bind:portFilter={connPortFilter}
              bind:dirFilter={connDirFilter}
              loading={connectionsLoading}
              error={connectionsError}
              totalCount={connectionsList.length}
              filteredCount={filteredConnections.length}
              {visibleConnections}
              {connDirBadge}
              {formatEpochTime}
              {copyCell}
              onLoadMore={() =>
                (connVisibleCount = Math.min(
                  filteredConnections.length,
                  connVisibleCount + CONN_PAGE_SIZE,
                ))}
            />
          {/if}
        </div>
      {/key}
    </div>
  </div>
</Dialog>

<Dialog
  open={diskDetailTarget !== null}
  onClose={closeDiskDetail}
  z={80}
  panelClass="w-full max-w-2xl px-4"
>
  {#if diskDetailTarget}
    <div
      class="rounded-lg border border-zinc-700 bg-zinc-900 p-4 text-xs shadow-2xl"
    >
      <div class="mb-3 flex items-center justify-between gap-2">
        <div class="flex min-w-0 items-center gap-2">
          <HardDriveIcon size="15" class="shrink-0 text-amber-400" />
          <div class="min-w-0">
            <h4 class="font-medium text-zinc-100">
              {t($lang, "monitor.diskDetailTitle")}
            </h4>
            <p class="truncate font-mono text-[11px] text-zinc-400">
              {diskDetailData?.device || diskDetailTarget.fs} · {diskDetailTarget.mount}
            </p>
          </div>
        </div>
        <button
          type="button"
          class="icon-btn !h-6 !w-6 shrink-0"
          onclick={closeDiskDetail}
          title={t($lang, "common.close")}
        >
          <XIcon size="14" />
        </button>
      </div>

      {#if diskDetailLoading}
        <div
          class="flex items-center justify-center gap-2 py-8 text-xs text-zinc-400"
        >
          <RefreshCwIcon size="14" class="animate-spin" />
          <span>{t($lang, "common.loading")}</span>
        </div>
      {:else if diskDetailError}
        <p
          class="rounded border border-red-900/60 bg-red-950/40 px-3 py-2 text-xs text-red-300"
        >
          {diskDetailError}
        </p>
      {:else if diskDetailData && activeDiskView}
        {#if (diskDetailData.disks?.length ?? 0) > 1}
          <div class="mb-2.5 flex flex-wrap gap-1.5">
            {#each diskDetailData.disks ?? [] as item, idx (`${item.device}-${idx}`)}
              <button
                type="button"
                class="flex items-center gap-1.5 rounded border px-2 py-1 font-mono text-[11px] transition-colors {selectedDiskIdx ===
                idx
                  ? 'border-indigo-500/70 bg-indigo-950/60 text-indigo-200'
                  : 'border-zinc-800 bg-zinc-950/70 text-zinc-400 hover:border-zinc-700 hover:text-zinc-200'}"
                onclick={() => (selectedDiskIdx = idx)}
              >
                <span>{item.device.replace(/^\/dev\//, "")}</span>
                {#if item.temperature !== null}
                  <span class={tempTextColor(item.temperature)}>
                    {item.temperature}°C
                  </span>
                {/if}
              </button>
            {/each}
          </div>
        {/if}
        <div class="grid grid-cols-2 gap-2.5 sm:grid-cols-4">
          <div class="rounded border border-zinc-800 bg-zinc-950/70 p-2.5">
            <p class="text-[11px] text-zinc-500">
              {t($lang, "monitor.diskHealth")}
            </p>
            <p class="mt-1">
              {#if activeDiskView.health}
                <span
                  class="inline-flex rounded border px-1.5 py-0.5 font-mono text-[11px] {healthBadgeCls(
                    activeDiskView.health,
                  )}"
                >
                  {activeDiskView.health}
                </span>
              {:else}
                <span class="font-mono text-zinc-500">-</span>
              {/if}
            </p>
          </div>
          <div class="rounded border border-zinc-800 bg-zinc-950/70 p-2.5">
            <p class="text-[11px] text-zinc-500">
              {t($lang, "monitor.diskTemp")}
            </p>
            <p
              class="mt-1 font-mono {tempTextColor(activeDiskView.temperature)}"
            >
              {activeDiskView.temperature !== null
                ? `${activeDiskView.temperature}°C`
                : "-"}
            </p>
          </div>
          <div class="rounded border border-zinc-800 bg-zinc-950/70 p-2.5">
            <p class="text-[11px] text-zinc-500">
              {t($lang, "monitor.diskBusy")}
            </p>
            <p
              class="mt-1 font-mono tabular-nums {pctTextColor(
                activeDiskView.busyPercent ?? null,
              )}"
            >
              {activeDiskView.busyPercent !== undefined &&
              activeDiskView.busyPercent !== null
                ? `${activeDiskView.busyPercent}%`
                : "-"}
            </p>
          </div>
          <div class="rounded border border-zinc-800 bg-zinc-950/70 p-2.5">
            <p class="text-[11px] text-zinc-500">
              {t($lang, "monitor.diskPowerOnHours")}
            </p>
            <p
              class="mt-1 truncate font-mono text-zinc-200"
              title={activeDiskView.powerOnHours !== null
                ? t($lang, "monitor.diskHoursUnit", {
                    h: activeDiskView.powerOnHours,
                  })
                : undefined}
            >
              {activeDiskView.powerOnHours !== null
                ? t($lang, "monitor.diskHoursUnit", {
                    h: activeDiskView.powerOnHours,
                  })
                : "-"}
            </p>
          </div>
          <div class="rounded border border-zinc-800 bg-zinc-950/70 p-2.5">
            <p class="text-[11px] text-zinc-500">
              {t($lang, "monitor.diskPowerCycles")}
            </p>
            <p class="mt-1 font-mono text-zinc-200">
              {activeDiskView.powerCycles !== null
                ? t($lang, "monitor.diskCyclesUnit", {
                    n: activeDiskView.powerCycles,
                  })
                : "-"}
            </p>
          </div>
          <div class="rounded border border-zinc-800 bg-zinc-950/70 p-2.5">
            <p class="text-[11px] text-zinc-500">
              {t($lang, "monitor.diskPercentUsed")}
            </p>
            <p class="mt-1 font-mono text-zinc-200">
              {activeDiskView.percentageUsed !== undefined &&
              activeDiskView.percentageUsed !== null
                ? `${activeDiskView.percentageUsed}%`
                : "-"}
            </p>
          </div>
          <div class="rounded border border-zinc-800 bg-zinc-950/70 p-2.5">
            <p class="text-[11px] text-zinc-500">
              {t($lang, "monitor.diskAvailSpare")}
            </p>
            <p class="mt-1 font-mono text-zinc-200">
              {activeDiskView.availableSpare !== undefined &&
              activeDiskView.availableSpare !== null
                ? `${activeDiskView.availableSpare}%`
                : "-"}
            </p>
          </div>
          <div class="rounded border border-zinc-800 bg-zinc-950/70 p-2.5">
            <p class="text-[11px] text-zinc-500">
              {t($lang, "monitor.diskMediaErrors")}
            </p>
            <p
              class="mt-1 font-mono {activeDiskView.mediaErrors !== undefined &&
              activeDiskView.mediaErrors !== null
                ? activeDiskView.mediaErrors > 0
                  ? 'text-red-400'
                  : 'text-emerald-300'
                : 'text-zinc-500'}"
            >
              {activeDiskView.mediaErrors !== undefined &&
              activeDiskView.mediaErrors !== null
                ? activeDiskView.mediaErrors
                : "-"}
            </p>
          </div>
        </div>

        <div
          class="mt-2.5 divide-y divide-zinc-800/60 rounded border border-zinc-800 bg-zinc-950/70"
        >
          <div class="flex items-center justify-between gap-3 px-3 py-2">
            <span class="shrink-0 text-zinc-500"
              >{t($lang, "monitor.diskModel")}</span
            >
            <button
              type="button"
              class="cursor-pointer truncate text-right font-mono text-zinc-200 hover:text-indigo-300"
              title={activeDiskView.model || undefined}
              onclick={() => void copyCell(activeDiskView?.model ?? "")}
            >
              {activeDiskView.model || "-"}
            </button>
          </div>
          <div class="flex items-center justify-between gap-3 px-3 py-2">
            <span class="shrink-0 text-zinc-500"
              >{t($lang, "monitor.diskSerial")}</span
            >
            <button
              type="button"
              class="cursor-pointer truncate text-right font-mono text-zinc-200 hover:text-indigo-300"
              title={activeDiskView.serial || undefined}
              onclick={() => void copyCell(activeDiskView?.serial ?? "")}
            >
              {activeDiskView.serial || "-"}
            </button>
          </div>
          <div class="flex items-center justify-between gap-3 px-3 py-2">
            <span class="shrink-0 text-zinc-500"
              >{t($lang, "monitor.diskDevice")}</span
            >
            <span
              class="truncate font-mono text-zinc-300"
              title={activeDiskView.device || undefined}
            >
              {activeDiskView.device || "-"}
            </span>
          </div>
          <div class="flex items-center justify-between gap-3 px-3 py-2">
            <span class="shrink-0 text-zinc-500"
              >{t($lang, "monitor.diskMount")}</span
            >
            <span
              class="truncate font-mono text-zinc-300"
              title={diskDetailData.mount}
            >
              {diskDetailData.mount || "-"}
            </span>
          </div>
          <div class="flex items-center justify-between gap-3 px-3 py-2">
            <span class="shrink-0 text-zinc-500"
              >{t($lang, "monitor.diskSize")}</span
            >
            <span class="truncate font-mono text-zinc-300">
              {activeDiskView.size || fmtKb(diskDetailTarget.sizeKb)}
            </span>
          </div>
        </div>

        {#if activeDiskView.note || (selectedDiskIdx === 0 && diskDetailData.note)}
          <p
            class="mt-2.5 rounded border border-amber-900/50 bg-amber-950/30 px-3 py-2 text-[11px] text-amber-200/90"
          >
            {activeDiskView.note || diskDetailData.note}
          </p>
        {/if}
      {/if}
    </div>
  {/if}
</Dialog>

<Dialog
  open={svcLogUnit !== null}
  onClose={closeServiceLogs}
  z={80}
  panelClass="w-full max-w-3xl px-4"
>
  {#if svcLogUnit}
    <div
      class="flex h-[70vh] flex-col overflow-hidden rounded-lg border border-zinc-700 bg-zinc-900 shadow-2xl"
    >
      <div
        class="flex items-center justify-between gap-2 border-b border-zinc-800 px-4 py-2.5"
      >
        <div class="min-w-0">
          <h4 class="text-sm font-medium text-zinc-100">
            {t($lang, "monitor.svcLogsTitle")}
          </h4>
          <p class="truncate font-mono text-[11px] text-zinc-400">
            {svcLogUnit}
          </p>
        </div>
        <div class="flex items-center gap-1.5">
          <button
            type="button"
            class="btn-secondary-sm"
            disabled={svcLogLoading}
            onclick={() => svcLogUnit && void openServiceLogs(svcLogUnit)}
          >
            <RefreshCwIcon
              size="12"
              class={svcLogLoading ? "animate-spin" : ""}
            />
            <span>{t($lang, "file.tailRefresh")}</span>
          </button>
          <button
            type="button"
            class="icon-btn !h-6 !w-6"
            onclick={closeServiceLogs}
            title={t($lang, "common.close")}
          >
            <XIcon size="14" />
          </button>
        </div>
      </div>
      <div class="min-h-0 flex-1 overflow-auto bg-zinc-950 p-3">
        {#if svcLogLoading && !svcLogText}
          <div
            class="flex items-center justify-center gap-2 py-12 text-xs text-zinc-400"
          >
            <RefreshCwIcon size="14" class="animate-spin" />
            <span>{t($lang, "common.loading")}</span>
          </div>
        {:else if svcLogError}
          <p class="text-xs text-red-300">{svcLogError}</p>
        {:else}
          <pre
            class="select-text whitespace-pre-wrap break-all font-mono text-[11px] leading-relaxed text-zinc-300">{svcLogText ||
              t($lang, "monitor.svcLogsEmpty")}</pre>
        {/if}
      </div>
    </div>
  {/if}
</Dialog>

<Dialog
  open={portPicker !== null}
  onClose={() => (portPicker = null)}
  z={80}
  panelClass="w-full max-w-xs px-4"
>
  {#if portPicker}
    <div
      class="rounded-lg border border-zinc-700 bg-zinc-900 p-4 text-xs shadow-2xl"
    >
      <div class="mb-2 flex items-center justify-between">
        <h4 class="font-medium text-zinc-100">
          {t($lang, "monitor.ctrPickPort")}
        </h4>
        <button
          type="button"
          class="icon-btn !h-6 !w-6"
          onclick={() => (portPicker = null)}
        >
          <XIcon size="14" />
        </button>
      </div>
      <p class="mb-3 truncate font-mono text-[11px] text-zinc-400">
        {portPicker.name}{portPicker.host
          ? ` (${portPicker.host})`
          : " (127.0.0.1)"}
      </p>
      {#if portPicker.ports.length > 0}
        <div class="mb-3 flex flex-wrap gap-2">
          {#each portPicker.ports as port}
            <button
              type="button"
              class="btn-secondary-sm font-mono"
              onclick={() => {
                const name = portPicker?.name ?? "";
                const host = portPicker?.host ?? null;
                portPicker = null;
                void openProxyPort(name, port, host);
              }}
            >
              :{port}
            </button>
          {/each}
        </div>
      {/if}
      <form
        class="flex items-center gap-2"
        onsubmit={(e) => {
          e.preventDefault();
          const p = Number.parseInt(customPortInput.trim(), 10);
          if (!Number.isInteger(p) || p < 1 || p > 65535) {
            makeToast({
              kind: "error",
              message: t($lang, "monitor.ctrInvalidPort"),
            });
            return;
          }
          const name = portPicker?.name ?? "";
          const host = portPicker?.host ?? null;
          portPicker = null;
          customPortInput = "";
          void openProxyPort(name, p, host);
        }}
      >
        <input
          type="number"
          min="1"
          max="65535"
          placeholder={t($lang, "monitor.ctrCustomPortPlaceholder")}
          class="input-base !h-7 flex-1 font-mono text-xs"
          bind:value={customPortInput}
        />
        <button type="submit" class="btn-primary-sm !h-7 shrink-0">
          {t($lang, "monitor.ctrVisit")}
        </button>
      </form>
    </div>
  {/if}
</Dialog>

<ConfirmDialog
  open={confirmContainerAction !== null}
  title={confirmContainerAction
    ? t($lang, "monitor.ctrConfirmTitle", {
        action: t(
          $lang,
          confirmContainerAction.action === "stop"
            ? "monitor.ctrActStop"
            : "monitor.ctrActRestart",
        ),
      })
    : ""}
  message={confirmContainerAction
    ? t($lang, "monitor.ctrConfirmMsg", {
        action: t(
          $lang,
          confirmContainerAction.action === "stop"
            ? "monitor.ctrActStop"
            : "monitor.ctrActRestart",
        ),
        name:
          confirmContainerAction.container.name ||
          confirmContainerAction.container.id,
      })
    : ""}
  danger={confirmContainerAction?.action === "stop"}
  confirmText={confirmContainerAction
    ? t(
        $lang,
        confirmContainerAction.action === "stop"
          ? "monitor.ctrStop"
          : "monitor.ctrRestart",
      )
    : undefined}
  on:confirm={() => {
    const pending = confirmContainerAction;
    confirmContainerAction = null;
    if (pending) {
      void handleContainerAction(pending.container, pending.action);
    }
  }}
  on:cancel={() => (confirmContainerAction = null)}
/>

<ConfirmDialog
  open={confirmBatchContainerAction !== null}
  title={confirmBatchContainerAction
    ? t($lang, "monitor.ctrConfirmTitle", {
        action: t(
          $lang,
          confirmBatchContainerAction === "stop"
            ? "monitor.ctrActStop"
            : "monitor.ctrActRestart",
        ),
      })
    : ""}
  message={confirmBatchContainerAction
    ? t($lang, "monitor.ctrConfirmMsg", {
        action: t(
          $lang,
          confirmBatchContainerAction === "stop"
            ? "monitor.ctrActStop"
            : "monitor.ctrActRestart",
        ),
        name: t($lang, "monitor.ctrSelectedCount", {
          n: selectedContainerIds.size,
        }),
      })
    : ""}
  danger={confirmBatchContainerAction === "stop"}
  confirmText={confirmBatchContainerAction
    ? t(
        $lang,
        confirmBatchContainerAction === "stop"
          ? "monitor.ctrBatchStop"
          : "monitor.ctrBatchRestart",
      )
    : undefined}
  on:confirm={() => {
    const act = confirmBatchContainerAction;
    confirmBatchContainerAction = null;
    if (act) void runBatchContainerAction(act);
  }}
  on:cancel={() => (confirmBatchContainerAction = null)}
/>

{#if logsContainerTarget}
  {#await import("./monitor/ContainerLogsDialog.svelte") then { default: ContainerLogsDialog }}
    <ContainerLogsDialog
      open={true}
      {sessionName}
      {activeId}
      runtime={logsContainerTarget.runtime}
      containerId={logsContainerTarget.id}
      containerName={logsContainerTarget.name}
      onClose={() => (logsContainerTarget = null)}
    />
  {/await}
{/if}

{#if editContainerTarget}
  {#await import("./monitor/ContainerEditDialog.svelte") then { default: ContainerEditDialog }}
    <ContainerEditDialog
      open={true}
      {sessionName}
      {activeId}
      runtime={editContainerTarget.runtime}
      containerId={editContainerTarget.id}
      containerName={editContainerTarget.name}
      onClose={() => (editContainerTarget = null)}
      onRecreated={() => void loadContainers(true)}
    />
  {/await}
{/if}
