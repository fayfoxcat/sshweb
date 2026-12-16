import { get, writable } from "svelte/store";

import { request } from "./api";
import { loadServers, resetServers } from "./connections";
import {
  EDITORS_STATE_KEY,
  SESSION_STORAGE_KEY,
  SFTP_VIEW_STORAGE_KEY,
} from "./constants";
import { hostKeyPrompt } from "./hostkey";
import { loadKeys, resetKeys } from "./keys";
import { resetProxies } from "./proxies";
import { sessionCommands } from "./snippets";
import { clearEditorDraftCache } from "./ui/Editor.svelte";
import { resetUploadState } from "./upload";

/** Scrub all client-side credentials, drafts, and session metadata whenever the
 *  user logs out or the server reports the session is no longer authenticated. */
function clearClientSecrets(): void {
  resetServers();
  resetKeys();
  resetProxies();
  sessionCommands.set({});
  hostKeyPrompt.set(null);
  clearEditorDraftCache();
  resetUploadState();
  try {
    sessionStorage.removeItem(EDITORS_STATE_KEY);
    sessionStorage.removeItem(SFTP_VIEW_STORAGE_KEY);
    sessionStorage.removeItem(SESSION_STORAGE_KEY);
  } catch {
    // ignore storage errors
  }
}

type AuthStatus = {
  setup: boolean;
  authenticated: boolean;
  /** Session logged in with the one-time setup key; a password must be set
   *  before anything else (首次启动强制改密). */
  pendingChange: boolean;
  /** True when the server knows TOTP 2FA is active for login. */
  totpRequired: boolean;
  loading: boolean;
  error: string | null;
};

export const authStatus = writable<AuthStatus>({
  setup: false,
  authenticated: false,
  pendingChange: false,
  totpRequired: false,
  loading: true,
  error: null,
});

async function postPassword(
  path: string,
  password: string,
  confirmation?: string,
  extra: Record<string, string> = {},
): Promise<void> {
  await request<void>(path, {
    method: "POST",
    body: JSON.stringify({ password, confirmation, ...extra }),
  });
}

/** Refresh setup/authentication state from the server.
 *
 *  **The one place that loads the protected configuration** (`loadServers` +
 *  `loadKeys`): on first paint, after login, after a password change and after
 *  a reconnect probe. Callers must not repeat the load: just
 *  `await fetchAuthStatus()`, which already sets the store. */
export async function fetchAuthStatus(): Promise<AuthStatus> {
  const wasAuthenticated = get(authStatus).authenticated;
  const result = await request<{
    setup: boolean;
    authenticated: boolean;
    pendingChange?: boolean;
    totpRequired?: boolean;
  }>("/api/auth/status");
  const next: AuthStatus = {
    setup: result.setup,
    authenticated: result.authenticated,
    pendingChange: result.pendingChange ?? false,
    totpRequired: result.totpRequired ?? false,
    loading: false,
    error: null,
  };
  authStatus.set(next);
  if (next.authenticated && !next.pendingChange) {
    await loadServers();
    await loadKeys();
  } else if (wasAuthenticated && !next.authenticated) {
    clearClientSecrets();
  }
  return next;
}

/** Log in with the page access password — or, on a fresh install, with the
 *  one-time setup key (the server then forces a password change). Accepts an
 *  optional 6-digit TOTP code when 2FA is enabled. */
export async function login(
  password: string,
  totpCode?: string,
): Promise<void> {
  const extra: Record<string, string> = {};
  if (totpCode?.trim()) extra.totpCode = totpCode.trim();
  await postPassword("/api/auth/login", password, undefined, extra);
  // Sets the store **and** loads servers/keys when the new session needs no
  // forced password change (see `fetchAuthStatus`).
  await fetchAuthStatus();
}

/** Change the page access password. For a setup-key session this sets the
 *  first password and converts the session to a normal one; for a normal
 *  session the current session stays valid and other sessions are revoked. */
export async function changeAccessPassword(
  oldPassword: string,
  newPassword: string,
  confirmation: string,
): Promise<void> {
  await postPassword("/api/auth/password", newPassword, confirmation, {
    oldPassword,
  });
  await fetchAuthStatus();
}

/** Revoke the current session cookie and scrub all client-side secrets. */
export async function logout(): Promise<void> {
  try {
    await request<void>("/api/auth/logout", { method: "POST" });
  } finally {
    clearClientSecrets();
    authStatus.update((status) => ({
      ...status,
      authenticated: false,
      pendingChange: false,
      loading: false,
    }));
  }
}
