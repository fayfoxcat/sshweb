<script lang="ts">
  import { onMount } from "svelte";
  import type { Snippet } from "svelte";

  import { ApiError } from "$lib/api";
  import {
    authStatus,
    changeAccessPassword,
    fetchAuthStatus,
    login,
  } from "$lib/auth";
  import { lang, t } from "$lib/i18n";

  interface Props {
    children?: Snippet;
  }

  let { children }: Props = $props();

  let ready = $state(false);
  let busy = $state(false);
  let password = $state("");
  let totpCode = $state("");
  let needTotp = $state(false);
  let confirmation = $state("");
  let error = $state("");

  let showTotp = $derived(
    $authStatus.setup && ($authStatus.totpRequired || needTotp),
  );

  onMount(async () => {
    try {
      await fetchAuthStatus();
      ready = true;
    } catch (cause) {
      error =
        cause instanceof Error ? cause.message : t($lang, "auth.errConnect");
      authStatus.update((status) => ({ ...status, loading: false }));
    }
  });

  /** Normal login — password + optional 6-digit TOTP. */
  async function submitLogin() {
    if (!password) {
      error = t($lang, "auth.empty");
      return;
    }
    if (showTotp && !totpCode.trim()) {
      error = t($lang, "auth.totpRequired");
      return;
    }
    busy = true;
    error = "";
    try {
      await login(password, showTotp ? totpCode : undefined);
      password = "";
      totpCode = "";
      needTotp = false;
      ready = true;
    } catch (cause) {
      if (cause instanceof ApiError && cause.body?.totpRequired) {
        needTotp = true;
        error = t($lang, "auth.totpRequired");
      } else {
        error = cause instanceof Error ? cause.message : "error";
      }
    } finally {
      busy = false;
    }
  }

  /** First-boot initial password setup (no setup key required). */
  async function submitInitialSetup() {
    if (!password) {
      error = t($lang, "auth.empty");
      return;
    }
    if (password.length < 6) {
      error = t($lang, "auth.minLength");
      return;
    }
    if (password !== confirmation) {
      error = t($lang, "auth.mismatch");
      return;
    }
    busy = true;
    error = "";
    try {
      await changeAccessPassword("", password, confirmation);
      password = "";
      confirmation = "";
      ready = true;
    } catch (cause) {
      error = cause instanceof Error ? cause.message : "error";
    } finally {
      busy = false;
    }
  }
</script>

{#if ready && $authStatus.authenticated}
  {@render children?.()}
{:else}
  <main
    class="flex min-h-screen items-center justify-center bg-zinc-950 px-4 text-zinc-100"
  >
    <section
      class="w-full max-w-md rounded-xl border border-zinc-800 bg-zinc-900 p-6 shadow-2xl"
    >
      {#if $authStatus.loading}
        <p class="text-center text-sm text-zinc-400">
          {t($lang, "auth.loading")}
        </p>
      {:else if !$authStatus.setup}
        <!-- First boot: directly set the page access password -->
        <div class="mb-6 text-center">
          <h1 class="text-xl font-medium">{t($lang, "auth.setupTitle")}</h1>
          <p class="mt-2 text-sm text-zinc-400">
            {t($lang, "auth.setupHint")}
          </p>
        </div>
        <form
          class="flex flex-col gap-4"
          onsubmit={(event) => {
            event.preventDefault();
            submitInitialSetup();
          }}
        >
          <input
            class="hidden"
            type="text"
            name="username"
            autocomplete="username"
            tabindex="-1"
            aria-hidden="true"
          />
          <label class="field">
            <span>{t($lang, "auth.password")}</span>
            <input
              class="input-auth"
              type="password"
              autocomplete="new-password"
              bind:value={password}
            />
          </label>
          <label class="field">
            <span>{t($lang, "auth.confirm")}</span>
            <input
              class="input-auth"
              type="password"
              autocomplete="new-password"
              bind:value={confirmation}
            />
          </label>
          <p class="text-xs text-zinc-500">{t($lang, "auth.minLength")}</p>
          {#if error}
            <p
              class="rounded-md border border-red-900/60 bg-red-950/40 px-3 py-2 text-sm text-red-300"
            >
              {error}
            </p>
          {/if}
          <button class="btn-primary" type="submit" disabled={busy}>
            {busy ? t($lang, "auth.processing") : t($lang, "auth.setupBtn")}
          </button>
        </form>
      {:else}
        <!-- Normal login with the configured access password -->
        <div class="mb-6 text-center">
          <h1 class="text-xl font-medium">
            {t($lang, "auth.loginTitle")}
          </h1>
          <p class="mt-2 text-sm text-zinc-400">
            {t($lang, "auth.loginHint")}
          </p>
        </div>
        <form
          class="flex flex-col gap-4"
          onsubmit={(event) => {
            event.preventDefault();
            submitLogin();
          }}
        >
          <!-- Hidden username field: Chromium warns about password-only forms
                 with no username input for accessibility. -->
          <input
            class="hidden"
            type="text"
            name="username"
            autocomplete="username"
            tabindex="-1"
            aria-hidden="true"
          />
          <label class="field">
            <span>{t($lang, "auth.password")}</span>
            <input
              class="input-auth"
              type="password"
              autocomplete="current-password"
              bind:value={password}
            />
          </label>
          {#if showTotp}
            <label class="field">
              <span>{t($lang, "auth.totpCode")}</span>
              <input
                class="input-auth font-mono tracking-[0.25em]"
                type="text"
                inputmode="numeric"
                maxlength="8"
                autocomplete="one-time-code"
                placeholder="000000"
                bind:value={totpCode}
              />
            </label>
          {/if}
          {#if error}
            <p
              class="rounded-md border border-red-900/60 bg-red-950/40 px-3 py-2 text-sm text-red-300"
            >
              {error}
            </p>
          {/if}
          <button class="btn-primary" type="submit" disabled={busy}>
            {busy ? t($lang, "auth.processing") : t($lang, "auth.login")}
          </button>
        </form>
      {/if}
    </section>
  </main>
{/if}

<style lang="postcss">
  /* Login / setup inputs: solid dark background on the centered auth card
     (distinct from the shared `.input-base` used in the app panels). */
  .input-auth {
    @apply w-full rounded-md border border-zinc-700 bg-zinc-950 px-3 py-2 outline-none transition-colors;
    @apply focus:ring-2 focus:ring-indigo-500/50;
  }
</style>
