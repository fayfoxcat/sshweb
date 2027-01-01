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
import { clearEditorDraftCache } from "./editor/drafts";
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
  /** True when the server knows TOTP 2FA is active for login. */
  totpRequired: boolean;
  loading: boolean;
  error: string | null;
};

export const authStatus = writable<AuthStatus>({
  setup: false,
  authenticated: false,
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
    totpRequired?: boolean;
  }>("/api/auth/status");
  const next: AuthStatus = {
    setup: result.setup,
    authenticated: result.authenticated,
    totpRequired: result.totpRequired ?? false,
    loading: false,
    error: null,
  };
  authStatus.set(next);
  if (next.authenticated) {
    await loadServers();
    await loadKeys();
  } else if (wasAuthenticated && !next.authenticated) {
    clearClientSecrets();
  }
  return next;
}

/** Log in with the page access password. Accepts an optional 6-digit TOTP code
 *  when 2FA is enabled. */
export async function login(
  password: string,
  totpCode?: string,
): Promise<void> {
  const extra: Record<string, string> = {};
  if (totpCode?.trim()) extra.totpCode = totpCode.trim();
  await postPassword("/api/auth/login", password, undefined, extra);
  await fetchAuthStatus();
}

/** Set the initial page access password (on first boot) or change the existing
 *  access password (revoking all other sessions). */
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
      loading: false,
    }));
  }
}
