/**
 * @file Typed HTTP client helpers for Ops & Governance endpoints:
 * batch exec, health check, SSH `-L`/`-R` port forwards, audit log, active
 * session management, TOTP 2FA, and encrypted config backup export/import.
 *
 * Every URL flows through `request()` or `withBase()` so reverse-proxy subpath
 * deployments (`--base-path`, 已知坑 125) work out of the box.
 */

import { ApiError, parseError, request } from "./api";
import { withBase } from "./base";

// ---- Batch command execution -----------------------------------------------

export type BatchExecItem = {
  id: string;
  name: string;
  ok: boolean;
  exitCode: number | null;
  stdout: string;
  stderr: string;
  truncated: boolean;
  durationMs: number;
  error?: string;
};

export async function runBatchExec(
  targets: string[],
  command: string,
  timeoutSecs = 20,
): Promise<BatchExecItem[]> {
  // Batch execution can take up to `timeoutSecs` plus SSH handshake time, so
  // bypass the default 15s API timeout with a dedicated AbortController.
  const ctrl = new AbortController();
  const timer = setTimeout(
    () => ctrl.abort(),
    Math.max(30, timeoutSecs + 20) * 1000,
  );
  try {
    const response = await fetch(withBase("/api/ops/batch-exec"), {
      method: "POST",
      credentials: "same-origin",
      signal: ctrl.signal,
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ targets, command, timeoutSecs }),
    });
    if (!response.ok) {
      throw new ApiError(await parseError(response));
    }
    return (await response.json()) as BatchExecItem[];
  } finally {
    clearTimeout(timer);
  }
}

// ---- Batch health check ----------------------------------------------------

export type HealthCheckItem = {
  id: string;
  name: string;
  target: string;
  ok: boolean;
  latencyMs: number;
  cpu: number | null;
  memory: number | null;
  disk: number | null;
  load: string;
  uptime: string;
  error?: string;
};

export async function runHealthCheck(
  targets: string[] = [],
): Promise<HealthCheckItem[]> {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 45000);
  try {
    const response = await fetch(withBase("/api/ops/health-check"), {
      method: "POST",
      credentials: "same-origin",
      signal: ctrl.signal,
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ targets }),
    });
    if (!response.ok) {
      throw new ApiError(await parseError(response));
    }
    return (await response.json()) as HealthCheckItem[];
  } finally {
    clearTimeout(timer);
  }
}

// ---- SSH port forwarding (-L / -R) -----------------------------------------

export type ForwardKind = "local" | "remote";

export type ForwardStatus = {
  id: string;
  serverId: string;
  serverName: string;
  serverKey: string;
  kind: ForwardKind;
  localHost: string;
  localPort: number;
  remoteHost: string;
  remotePort: number;
};

export type CreateForwardInput = {
  serverId: string;
  kind: ForwardKind;
  localHost: string;
  localPort: number;
  remoteHost: string;
  remotePort: number;
};

export async function listForwards(): Promise<ForwardStatus[]> {
  return request<ForwardStatus[]>("/api/forwards");
}

export async function createForward(
  input: CreateForwardInput,
): Promise<ForwardStatus> {
  return request<ForwardStatus>("/api/forwards", {
    method: "POST",
    body: JSON.stringify(input),
  });
}

export async function deleteForward(id: string): Promise<void> {
  await request<void>(`/api/forwards/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });
}

// ---- Audit log -------------------------------------------------------------

export type AuditEntry = {
  id: number;
  time: number;
  ip: string;
  action: string;
  target: string;
  detail: string;
  ok: boolean;
};

export async function fetchAuditLog(limit = 200): Promise<AuditEntry[]> {
  return request<AuditEntry[]>(`/api/audit?limit=${limit}`);
}

export function auditDownloadUrl(): string {
  return withBase("/api/audit?download=1");
}

// ---- Active login & terminal sessions --------------------------------------

export type AuthSessionInfo = {
  id: string;
  createdAt: number;
  ip: string;
  userAgent: string;
  current: boolean;
};

export type TerminalShellInfo = {
  sid: number;
  target: string;
};

export type TerminalSessionInfo = {
  name: string;
  clients: number;
  shells: TerminalShellInfo[];
};

export type SessionsOverview = {
  authSessions: AuthSessionInfo[];
  terminalSessions: TerminalSessionInfo[];
};

export async function fetchSessions(): Promise<SessionsOverview> {
  return request<SessionsOverview>("/api/sessions");
}

export async function revokeAuthSession(id: string): Promise<void> {
  await request<void>(`/api/sessions/auth/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });
}

export async function killTermSession(name: string): Promise<void> {
  await request<void>(`/api/sessions/term/${encodeURIComponent(name)}`, {
    method: "DELETE",
  });
}

// ---- TOTP 2FA --------------------------------------------------------------

export type TotpSetupInfo = {
  enabled: boolean;
  secret: string;
  otpauthUri: string;
};

export async function fetchTotpSetup(): Promise<TotpSetupInfo> {
  return request<TotpSetupInfo>("/api/totp/setup");
}

export async function enableTotp(secret: string, code: string): Promise<void> {
  await request<void>("/api/totp/enable", {
    method: "POST",
    body: JSON.stringify({ secret, code }),
  });
}

export async function disableTotp(password: string): Promise<void> {
  await request<void>("/api/totp/disable", {
    method: "POST",
    body: JSON.stringify({ password }),
  });
}

// ---- Web encrypted config backup export / import ---------------------------

export async function exportEncryptedConfig(password: string): Promise<Blob> {
  const response = await fetch(withBase("/api/config/export-file"), {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ password }),
  });
  if (!response.ok) {
    throw new ApiError(await parseError(response));
  }
  return response.blob();
}

export async function importEncryptedConfig(
  password: string,
  content: string,
): Promise<void> {
  await request<unknown>("/api/config/import-file", {
    method: "POST",
    body: JSON.stringify({ password, content }),
  });
}

// ---- Detailed host diagnostics (Status light modal) ------------------------

export type MemoryDetail = {
  totalKb: number;
  usedKb: number;
  availKb: number;
  percent: number;
  swapTotalKb: number;
  swapUsedKb: number;
};

export type DiskDetail = {
  fs: string;
  mount: string;
  sizeKb: number;
  usedKb: number;
  availKb: number;
  percent: number;
};

export type NetIfaceDetail = {
  iface: string;
  rxBytes: number;
  txBytes: number;
  ip?: string;
  ipv6?: string;
  gateway?: string;
};

export type ProcessDetail = {
  pid: number;
  user: string;
  cpu: number;
  mem: number;
  rssKb: number;
  command: string;
  ports?: number[];
};

export type GpuDetail = {
  name: string;
  driver?: string;
  utilization?: number;
  tempC?: number;
  memUsedMb?: number;
  memTotalMb?: number;
  freqMhz?: number;
  maxFreqMhz?: number;
};

export type HostDetail = {
  target: string;
  name: string;
  hostname: string;
  kernel: string;
  uptime: string;
  cpuCores: number;
  cpuPhysCores?: number;
  cpuTopology?: string;
  cpuTemp?: number | null;
  gpu?: GpuDetail | null;
  load: string;
  diskIoReadBps?: number;
  diskIoWriteBps?: number;
  memory: MemoryDetail;
  disks: DiskDetail[];
  networks: NetIfaceDetail[];
  processes: ProcessDetail[];
};

export async function fetchHostDetail(
  sessionName?: string,
  sid?: number | null,
): Promise<HostDetail> {
  const qs =
    sessionName && sid !== null && sid !== undefined && sid >= 0
      ? `?session=${encodeURIComponent(sessionName)}&sid=${sid}`
      : "";
  return request<HostDetail>(`/api/ops/host-detail${qs}`);
}

export type DiskSmartItem = {
  device: string;
  model: string;
  serial: string;
  health: string;
  temperature: number | null;
  busyPercent?: number | null;
  powerOnHours: number | null;
  powerCycles: number | null;
  percentageUsed?: number | null;
  availableSpare?: number | null;
  mediaErrors?: number | null;
  size: string;
  note: string;
};

export type DiskSmartDetail = DiskSmartItem & {
  fs: string;
  mount: string;
  disks?: DiskSmartItem[];
};

export async function fetchDiskDetail(
  sessionName: string | undefined,
  sid: number | null | undefined,
  fs: string,
  mount: string,
): Promise<DiskSmartDetail> {
  const params = new URLSearchParams();
  if (sessionName && sid !== null && sid !== undefined && sid >= 0) {
    params.set("session", sessionName);
    params.set("sid", String(sid));
  }
  params.set("fs", fs);
  params.set("mount", mount);
  return request<DiskSmartDetail>(`/api/ops/disk-detail?${params.toString()}`);
}

export type ServiceItem = {
  unit: string;
  load: string;
  active: string;
  sub: string;
  description: string;
  ports?: number[];
};

export type HostServices = {
  target: string;
  name: string;
  available: boolean;
  note: string;
  services: ServiceItem[];
};

export type ServiceLogs = {
  unit: string;
  logs: string;
};

export async function fetchHostServices(
  sessionName?: string,
  sid?: number | null,
): Promise<HostServices> {
  const qs =
    sessionName && sid !== null && sid !== undefined && sid >= 0
      ? `?session=${encodeURIComponent(sessionName)}&sid=${sid}`
      : "";
  return request<HostServices>(`/api/ops/host-services${qs}`);
}

export async function runServiceAction(payload: {
  session?: string;
  sid?: number | null;
  unit: string;
  action: "start" | "stop" | "restart" | "enable" | "disable";
}): Promise<void> {
  await request<void>("/api/ops/host-services/action", {
    method: "POST",
    body: JSON.stringify({
      session: payload.session,
      sid:
        payload.sid !== null && payload.sid !== undefined && payload.sid >= 0
          ? payload.sid
          : undefined,
      unit: payload.unit,
      action: payload.action,
    }),
  });
}

export async function fetchServiceLogs(
  sessionName: string | undefined,
  sid: number | null | undefined,
  unit: string,
  lines = 120,
): Promise<ServiceLogs> {
  const params = new URLSearchParams();
  if (sessionName && sid !== null && sid !== undefined && sid >= 0) {
    params.set("session", sessionName);
    params.set("sid", String(sid));
  }
  params.set("unit", unit);
  params.set("lines", String(lines));
  return request<ServiceLogs>(
    `/api/ops/host-services/logs?${params.toString()}`,
  );
}

export type ContainerDetail = {
  id: string;
  name: string;
  image: string;
  state: string;
  status: string;
  ports: string;
  listenPorts?: number[];
  proxyHost?: string | null;
  cpuPercent: number;
  memPercent: number;
  memUsage: string;
  netIo: string;
  blockIo: string;
  pids: number;
};

export type HostContainers = {
  target: string;
  name: string;
  runtime: string;
  error?: string;
  containers: ContainerDetail[];
};

export async function fetchHostContainers(
  sessionName?: string,
  sid?: number | null,
): Promise<HostContainers> {
  const qs =
    sessionName && sid !== null && sid !== undefined && sid >= 0
      ? `?session=${encodeURIComponent(sessionName)}&sid=${sid}`
      : "";
  return request<HostContainers>(`/api/ops/host-containers${qs}`);
}

export async function runContainerAction(payload: {
  session?: string;
  sid?: number | null;
  runtime: string;
  containerId: string;
  action: "start" | "stop" | "restart";
}): Promise<void> {
  await request<void>("/api/ops/host-containers/action", {
    method: "POST",
    body: JSON.stringify({
      session: payload.session,
      sid:
        payload.sid !== null && payload.sid !== undefined && payload.sid >= 0
          ? payload.sid
          : undefined,
      runtime: payload.runtime,
      containerId: payload.containerId,
      action: payload.action,
    }),
  });
}

// ---- Host network access records (connections + owning program/exe) --------

export type ConnectionEntry = {
  proto: string;
  state: string;
  direction: "inbound" | "outbound" | "listen";
  localAddr: string;
  localPort: number;
  remoteAddr: string;
  remotePort: number;
  pid: number;
  program: string;
  exePath: string;
};

export type HostConnections = {
  target: string;
  name: string;
  timestamp: number;
  entries: ConnectionEntry[];
  note: string;
};

export async function fetchHostConnections(
  session?: string,
  sid?: number | null,
): Promise<HostConnections> {
  const params = new URLSearchParams();
  if (session) params.set("session", session);
  if (sid !== null && sid !== undefined && sid >= 0) {
    params.set("sid", String(sid));
  }
  const qs = params.toString();
  return request<HostConnections>(
    qs ? `/api/ops/host-connections?${qs}` : "/api/ops/host-connections",
  );
}

export type ContainerProxyResponse = {
  token: string;
  url: string;
};

export type ContainerLogsResponse = {
  containerId: string;
  logs: string;
};

export type ContainerInspectDetail = {
  id: string;
  name: string;
  image: string;
  state: string;
  created: string;
  restartPolicy: string;
  networkMode: string;
  networks: string[];
  ports: string[];
  mounts: string[];
  env: string[];
  cmd: string[];
  entrypoint: string[];
  workingDir: string;
  hostname: string;
  privileged: boolean;
  labels: string[];
};

export type ContainerRecreatePayload = {
  session?: string;
  sid?: number;
  runtime: string;
  containerId: string;
  name: string;
  image: string;
  restartPolicy: string;
  networkMode: string;
  ports: string[];
  mounts: string[];
  env: string[];
  cmd: string[];
  workingDir: string;
  privileged: boolean;
};

export async function fetchContainerLogs(params: {
  session?: string;
  sid?: number | null;
  runtime: string;
  containerId: string;
  lines?: number;
}): Promise<ContainerLogsResponse> {
  const qs = new URLSearchParams();
  if (params.session) qs.set("session", params.session);
  if (params.sid !== null && params.sid !== undefined && params.sid >= 0) {
    qs.set("sid", String(params.sid));
  }
  qs.set("runtime", params.runtime);
  qs.set("containerId", params.containerId);
  if (params.lines !== undefined) qs.set("lines", String(params.lines));
  return request<ContainerLogsResponse>(
    `/api/ops/host-containers/logs?${qs.toString()}`,
  );
}

export async function fetchContainerInspect(params: {
  session?: string;
  sid?: number | null;
  runtime: string;
  containerId: string;
}): Promise<ContainerInspectDetail> {
  const qs = new URLSearchParams();
  if (params.session) qs.set("session", params.session);
  if (params.sid !== null && params.sid !== undefined && params.sid >= 0) {
    qs.set("sid", String(params.sid));
  }
  qs.set("runtime", params.runtime);
  qs.set("containerId", params.containerId);
  return request<ContainerInspectDetail>(
    `/api/ops/host-containers/inspect?${qs.toString()}`,
  );
}

export async function recreateContainer(
  payload: ContainerRecreatePayload,
): Promise<void> {
  await request<void>("/api/ops/host-containers/recreate", {
    method: "POST",
    body: JSON.stringify(payload),
  });
}

export async function extractSftpArchive(params: {
  session?: string;
  sid?: number | null;
  path: string;
}): Promise<{ ok: boolean; message: string }> {
  return request<{ ok: boolean; message: string }>("/api/ops/sftp-extract", {
    method: "POST",
    body: JSON.stringify({
      session: params.session,
      sid:
        params.sid !== null && params.sid !== undefined && params.sid >= 0
          ? params.sid
          : undefined,
      path: params.path,
    }),
  });
}

export async function createContainerProxy(payload: {
  session?: string;
  sid?: number | null;
  host?: string | null;
  port: number;
  label?: string;
}): Promise<ContainerProxyResponse> {
  return request<ContainerProxyResponse>("/api/ops/container-proxy", {
    method: "POST",
    body: JSON.stringify({
      session: payload.session,
      sid:
        payload.sid !== null && payload.sid !== undefined && payload.sid >= 0
          ? payload.sid
          : undefined,
      host: payload.host || undefined,
      port: payload.port,
      label: payload.label,
    }),
  });
}
