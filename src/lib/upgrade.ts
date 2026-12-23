import { ApiError, parseError, request } from "./api";
import { withBase } from "./base";
import { tr } from "./i18n";

export type UpgradeChannel = "stable" | "beta";

export type UpgradeInfo = {
  version: string;
  arch: string;
  canUpgrade: boolean;
  reason?: string;
  maxBytes: number;
};

export type UpgradeCheckResult = {
  channel: UpgradeChannel;
  currentVersion: string;
  tag: string;
  name: string;
  publishedAt: string;
  notes: string;
  htmlUrl: string;
  assetName: string;
  assetSize: number;
  hasUpdate: boolean;
};

export type UpgradeResult = {
  oldVersion: string;
  newVersion: string;
  restarting: boolean;
};

/** Upload timeout (2 minutes) — larger than normal control-plane API calls
 *  because a raw binary can be several MiB over a slow WAN link. */
const UPGRADE_UPLOAD_TIMEOUT_MS = 120_000;

/** Total time to wait for the server to come back after an in-place execv. */
const RESTART_POLL_TIMEOUT_MS = 45_000;
const RESTART_INITIAL_DELAY_MS = 800;
const RESTART_POLL_INTERVAL_MS = 600;
const PROBE_TIMEOUT_MS = 3_000;

/** Query current binary version, architecture, and whether the executable
 *  directory is writable for an in-place upgrade. */
export async function fetchUpgradeInfo(): Promise<UpgradeInfo> {
  return request<UpgradeInfo>("/api/system/upgrade");
}

/** Query GitHub Releases via the server for the selected channel (`stable` or
 *  `beta`). Uses a 25s timeout so slow GitHub responses do not hang forever. */
export async function checkOnlineUpgrade(
  channel: UpgradeChannel,
): Promise<UpgradeCheckResult> {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 25_000);
  try {
    const resp = await fetch(
      withBase(
        `/api/system/upgrade/check?channel=${encodeURIComponent(channel)}`,
      ),
      {
        credentials: "same-origin",
        signal: ctrl.signal,
      },
    );
    if (!resp.ok) {
      throw new ApiError(await parseError(resp));
    }
    return (await resp.json()) as UpgradeCheckResult;
  } catch (err) {
    if (err instanceof ApiError) throw err;
    if (err instanceof DOMException && err.name === "AbortError") {
      throw new ApiError("检查更新超时，请检查服务端网络后重试");
    }
    throw new ApiError("检查更新失败，请检查网络连接");
  } finally {
    clearTimeout(timer);
  }
}

/** Download, verify, and install the latest binary for `channel` directly on
 *  the server, then trigger an in-place restart. */
export async function runOnlineUpgrade(
  channel: UpgradeChannel,
): Promise<UpgradeResult> {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 200_000);
  try {
    const resp = await fetch(withBase("/api/system/upgrade/online"), {
      method: "POST",
      credentials: "same-origin",
      signal: ctrl.signal,
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ channel }),
    });
    if (!resp.ok) {
      throw new ApiError(await parseError(resp));
    }
    return (await resp.json()) as UpgradeResult;
  } catch (err) {
    if (err instanceof ApiError) throw err;
    if (err instanceof DOMException && err.name === "AbortError") {
      throw new ApiError("在线下载更新超时，请检查网络后重试");
    }
    throw new ApiError("在线更新请求失败，请检查连接后重试");
  } finally {
    clearTimeout(timer);
  }
}

/** Read the current frontend build id from `/_app/version.json` (坑 92 & 125).
 *  Returns `null` if unavailable (e.g. dev mode or offline). */
export async function fetchBuildId(
  signal?: AbortSignal,
): Promise<string | null> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), PROBE_TIMEOUT_MS);
  const onAbort = () => controller.abort();
  signal?.addEventListener("abort", onAbort);
  if (signal?.aborted) controller.abort();
  try {
    const resp = await fetch(withBase(`/_app/version.json?_=${Date.now()}`), {
      cache: "no-store",
      credentials: "same-origin",
      signal: controller.signal,
    });
    if (!resp.ok) return null;
    const data = (await resp.json()) as { version?: unknown };
    return typeof data.version === "string" ? data.version : null;
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener("abort", onAbort);
  }
}

/** Upload a raw `sshweb` binary to `POST /api/system/upgrade` with upload
 *  progress reporting via XHR (all URLs routed through `withBase`, 坑 125).
 *
 *  Buffers the file into an `ArrayBuffer` before sending so the browser closes
 *  its OS read handle immediately rather than keeping the source file locked
 *  until the HTTP response returns (matters when testing in-place upgrades
 *  against the same binary path on WSL `/mnt/*`, where an open Windows handle
 *  causes `rename` to fail with `EACCES`). */
export async function uploadUpgradeBinary(
  file: File,
  onProgress?: (percent: number) => void,
): Promise<UpgradeResult> {
  const payload = await file.arrayBuffer();
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open("POST", withBase("/api/system/upgrade"), true);
    xhr.withCredentials = true;
    xhr.timeout = UPGRADE_UPLOAD_TIMEOUT_MS;
    xhr.setRequestHeader("Content-Type", "application/octet-stream");

    xhr.upload.onprogress = (ev) => {
      if (ev.lengthComputable && ev.total > 0) {
        onProgress?.(Math.min(100, Math.round((ev.loaded / ev.total) * 100)));
      }
    };

    xhr.onload = () => {
      const ct = xhr.getResponseHeader("content-type") ?? "";
      const isJson = ct.includes("application/json");
      let parsed: Record<string, unknown> = {};
      if (isJson && xhr.responseText) {
        try {
          parsed = JSON.parse(xhr.responseText) as Record<string, unknown>;
        } catch {
          // handled below
        }
      }

      if (xhr.status >= 200 && xhr.status < 300) {
        if (
          typeof parsed.oldVersion === "string" &&
          typeof parsed.newVersion === "string"
        ) {
          resolve({
            oldVersion: parsed.oldVersion,
            newVersion: parsed.newVersion,
            restarting: Boolean(parsed.restarting),
          });
          return;
        }
        reject(new Error(tr("api.invalidResponse")));
        return;
      }

      if (!isJson) {
        reject(new ApiError(tr("api.invalidResponse")));
        return;
      }
      const message =
        typeof parsed.error === "string" && parsed.error
          ? parsed.error
          : tr("api.requestFailed", { status: xhr.status });
      reject(new ApiError(message, parsed));
    };

    xhr.onerror = () => {
      reject(new ApiError("网络请求失败，请检查连接后重试"));
    };
    xhr.ontimeout = () => {
      reject(new ApiError("上传升级包超时，请检查网络后重试"));
    };
    xhr.onabort = () => {
      reject(new ApiError("请求已取消"));
    };

    xhr.send(payload);
  });
}

function sleep(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    if (signal?.aborted) {
      resolve();
      return;
    }
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    const onAbort = () => {
      clearTimeout(timer);
      resolve();
    };
    signal?.addEventListener("abort", onAbort);
  });
}

/** Check whether `/api/auth/status` reports an unauthenticated session
 *  (restarting the server clears in-memory login sessions, which also confirms
 *  a same-build upgrade completed even if we missed the brief offline window). */
async function probeServerRestartedAuth(
  signal?: AbortSignal,
): Promise<boolean | null> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), PROBE_TIMEOUT_MS);
  const onAbort = () => controller.abort();
  signal?.addEventListener("abort", onAbort);
  if (signal?.aborted) controller.abort();
  try {
    const resp = await fetch(withBase(`/api/auth/status?_=${Date.now()}`), {
      cache: "no-store",
      credentials: "same-origin",
      signal: controller.signal,
    });
    if (!resp.ok) return null;
    const data = (await resp.json()) as { authenticated?: unknown };
    return data.authenticated === false;
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener("abort", onAbort);
  }
}

/** Poll until the upgraded server has restarted and is serving requests again.
 *  Returns `true` when the new instance is confirmed up, `false` on timeout or
 *  abort. */
export async function waitForServerRestart(
  oldBuildId: string | null,
  signal?: AbortSignal,
): Promise<boolean> {
  const deadline = Date.now() + RESTART_POLL_TIMEOUT_MS;
  let sawDisconnect = false;

  await sleep(RESTART_INITIAL_DELAY_MS, signal);

  while (!signal?.aborted && Date.now() < deadline) {
    const buildId = await fetchBuildId(signal);
    if (signal?.aborted) return false;

    if (buildId === null) {
      // Server is currently down or reverse proxy returns 502/503 — expected
      // while execv restarts the listener.
      sawDisconnect = true;
    } else if (oldBuildId !== null && buildId !== oldBuildId) {
      // New frontend build id observed: definitely the upgraded binary.
      return true;
    } else if (sawDisconnect) {
      // Same build id re-installed, and we observed the offline -> online edge.
      return true;
    } else {
      // The restart was faster than our polling interval: check if the
      // in-memory auth session was cleared by the new process.
      const authCleared = await probeServerRestartedAuth(signal);
      if (authCleared === null) {
        sawDisconnect = true;
      } else if (authCleared) {
        return true;
      }
    }

    await sleep(RESTART_POLL_INTERVAL_MS, signal);
  }

  return false;
}
