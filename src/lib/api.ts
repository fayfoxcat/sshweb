import { withBase } from "./base";
import { tr } from "./i18n";

/** Whether a response carries a JSON body (API responses do; the SPA fallback
 *  — the embedded `index.html` shell served for unknown routes — does not). */
function isJson(response: Response): boolean {
  return (response.headers.get("content-type") ?? "").includes(
    "application/json",
  );
}

/** An API error carrying the parsed JSON body alongside the message.
 *
 *  The message is all most callers need, but some failures come with structured
 *  detail the text alone cannot convey — a host-key change carries both
 *  fingerprints (已知坑 80). Extends `Error`, so `instanceof Error`,
 *  `.message` and `toastError` keep working unchanged. */
export class ApiError extends Error {
  readonly body: Record<string, unknown>;

  constructor(message: string, body: Record<string, unknown> = {}) {
    super(message);
    this.name = "ApiError";
    this.body = body;
  }
}

/** Every API call gives up after this long.
 *
 *  Without a timeout a request that never answers (server hung, TCP black hole
 *  after a laptop wakes up, a proxy that accepted the connection and then
 *  stalled) leaves the UI in a permanent "waiting" state with no error and no
 *  way to retry — the dialog simply never closes and the toast never appears.
 *  15 s is longer than any legitimate control-plane call (config read/write,
 *  keys, proxies) and much shorter than a user's patience. */
const REQUEST_TIMEOUT_MS = 15000;

/** User-facing text for the failure modes that have **no** server body.
 *
 *  Hard-coded Chinese like the server's own error strings (the backend only
 *  speaks Chinese). Working through `ApiError` matters: the raw `DOMException`
 *  a timeout/abort produces is named `AbortError`, and `toastError` prints
 *  `err.message` verbatim — so a user would read "The operation was aborted.",
 *  which names neither what failed nor what to do. */
const TIMEOUT_MESSAGE = `请求超时（${REQUEST_TIMEOUT_MS / 1000} 秒），请检查网络后重试`;
const ABORTED_MESSAGE = "请求已取消";
const NETWORK_MESSAGE = "网络请求失败，请检查连接后重试";

/** True for the `DOMException`s `fetch` rejects with on abort/timeout. */
function isAbortError(err: unknown): boolean {
  return err instanceof DOMException
    ? err.name === "AbortError" || err.name === "TimeoutError"
    : err instanceof Error && err.name === "AbortError";
}

/** The message and raw body of a failed response. */
async function readError(
  response: Response,
): Promise<{ message: string; body: Record<string, unknown> }> {
  if (!isJson(response)) {
    // A non-JSON error response usually means an unknown `/api/*` route fell
    // through to the SPA fallback — typically the frontend and the server are
    // out of sync (stale server binary). Surface that instead of a confusing
    // "Unexpected token '<'" JSON parse error.
    return { message: tr("api.invalidResponse"), body: {} };
  }
  const fallback = tr("api.requestFailed", { status: response.status });
  try {
    const body = (await response.json()) as Record<string, unknown>;
    const error = body.error;
    return {
      message: typeof error === "string" && error ? error : fallback,
      body,
    };
  } catch {
    return { message: fallback, body: {} };
  }
}

/** Parse an API error body into a readable message. */
export async function parseError(response: Response): Promise<string> {
  return (await readError(response)).message;
}

/** JSON request helper with same-origin credentials. 204 yields undefined.
 *
 *  Every call is bounded by {@link REQUEST_TIMEOUT_MS}; a `signal` supplied by
 *  a caller is honoured too (its abort is bridged into the same controller),
 *  so a future cancel path needs no second mechanism. The timer is always
 *  cleared, so a resolved request leaves nothing scheduled behind. */
export async function request<T>(path: string, init?: RequestInit): Promise<T> {
  const controller = new AbortController();
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, REQUEST_TIMEOUT_MS);
  const callerSignal = init?.signal;
  const onCallerAbort = () => controller.abort();
  callerSignal?.addEventListener("abort", onCallerAbort);
  if (callerSignal?.aborted) controller.abort();
  try {
    // `path` is a root-absolute app path (`/api/…`); the mount prefix is added
    // here so every API caller stays prefix-free (已知坑 125).
    const response = await fetch(withBase(path), {
      credentials: "same-origin",
      ...init,
      // The caller's own signal (if any) is bridged to this controller, so the
      // timeout and a caller-side cancel share one abort path.
      signal: controller.signal,
      headers: {
        "Content-Type": "application/json",
        ...(init?.headers ?? {}),
      },
    });
    if (!response.ok) {
      const { message, body } = await readError(response);
      throw new ApiError(message, body);
    }
    if (response.status === 204) return undefined as T;
    if (!isJson(response)) {
      // Successful but non-JSON (SPA fallback for a missing API route). A plain
      // `Error` (as before): the catch below only rewrites abort/network
      // failures, so every non-timeout path keeps its original behaviour.
      throw new Error(tr("api.invalidResponse"));
    }
    return (await response.json()) as T;
  } catch (err) {
    // Errors raised above (a server-side message with its body — 已知坑 80
    // reads `body.hostKeyChanged`) pass through untouched, as does anything
    // that is not a transport failure: the non-timeout paths must behave
    // exactly as they did before the timeout was added.
    if (err instanceof ApiError) throw err;
    if (isAbortError(err)) {
      throw new ApiError(timedOut ? TIMEOUT_MESSAGE : ABORTED_MESSAGE);
    }
    if (err instanceof TypeError) {
      // `fetch` rejects with a `TypeError` when the request never reached a
      // response (DNS, connection refused, offline) — the message is the
      // browser's English "Failed to fetch", which is useless in a toast.
      throw new ApiError(NETWORK_MESSAGE);
    }
    // Anything else is already our own or a real bug: rethrow untouched, so
    // the non-timeout paths behave exactly as before.
    throw err;
  } finally {
    clearTimeout(timer);
    callerSignal?.removeEventListener("abort", onCallerAbort);
  }
}
