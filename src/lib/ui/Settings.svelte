<script lang="ts">
  import { createEventDispatcher, onDestroy } from "svelte";
  import { flip } from "svelte/animate";
  import { cubicOut } from "svelte/easing";
  import { slide } from "svelte/transition";

  import { changeAccessPassword } from "$lib/auth";
  import { FONT_SIZE_MAX, FONT_SIZE_MIN } from "$lib/constants";
  import { formatSize } from "$lib/format";
  import { lang, t, setLang, type Lang } from "$lib/i18n";
  import { settings, updateSettings } from "$lib/settings";
  import { makeToast, toastError } from "$lib/toast";
  import {
    fetchBuildId,
    fetchUpgradeInfo,
    uploadUpgradeBinary,
    waitForServerRestart,
    type UpgradeInfo,
  } from "$lib/upgrade";
  import { enterEscape } from "./shortcuts";
  import ConfirmDialog from "./ConfirmDialog.svelte";
  import OverlayMenu from "./OverlayMenu.svelte";
  import ThemeSelect from "./ThemeSelect.svelte";
  import type { ThemeName } from "./themes";
  import {
    CheckIcon,
    EditIcon,
    KeyIcon,
    PlusIcon,
    RefreshCwIcon,
    TrashIcon,
    UploadIcon,
  } from "$lib/icons";
  import {
    createKey,
    deleteKey,
    keys,
    loadKeys,
    renameKey,
    type SshKey,
  } from "$lib/keys";

  const dispatch = createEventDispatcher<{ close: void }>();

  interface Props {
    open: boolean;
  }

  let { open }: Props = $props();

  let inputTheme = $state<ThemeName>($settings.theme);
  let inputScrollback = $state($settings.scrollback);
  let inputFontSize = $state($settings.fontSize);
  let inputCommandTime = $state($settings.commandTime);
  let inputLang = $state<Lang>($lang);

  // Reset the draft inputs from the live settings each time the dialog opens
  // (keys reload too, so keys generated elsewhere appear here).
  let initDone = false;
  $effect(() => {
    if (open && !initDone) {
      initDone = true;
      inputTheme = $settings.theme;
      inputScrollback = $settings.scrollback;
      inputFontSize = $settings.fontSize;
      inputCommandTime = $settings.commandTime;
      inputLang = $lang;
      void loadKeys();
      void loadUpgradeInfo();
    } else if (!open) {
      initDone = false;
    }
  });

  // ---- Change access password -------------------------------------------
  let curPassword = $state("");
  let newPassword = $state("");
  let confirmNewPassword = $state("");
  let changeBusy = $state(false);
  let changeError = $state("");

  async function submitPasswordChange() {
    if (!curPassword) {
      changeError = t($lang, "settings.pwdEmpty");
      return;
    }
    if (newPassword.length < 6) {
      changeError = t($lang, "settings.pwdShort");
      return;
    }
    if (newPassword !== confirmNewPassword) {
      changeError = t($lang, "settings.pwdMismatch");
      return;
    }
    changeBusy = true;
    changeError = "";
    try {
      await changeAccessPassword(curPassword, newPassword, confirmNewPassword);
      curPassword = "";
      newPassword = "";
      confirmNewPassword = "";
      makeToast({ kind: "success", message: t($lang, "settings.pwdOk") });
    } catch (cause) {
      changeError = cause instanceof Error ? cause.message : "error";
    } finally {
      changeBusy = false;
    }
  }

  // ---- SSH key management -------------------------------------------------
  /** Draft name for a new key (optional; blank generates an `ssh-…` name). */
  let newKeyName = $state("");
  /** Key id currently being renamed inline (its name shown in an input). */
  let renameKeyId = $state<string | null>(null);
  let renameDraft = $state("");
  /** Key id armed for inline delete confirmation (second click deletes). */
  let deleteArmedId = $state<string | null>(null);
  let keysBusy = $state(false);

  // ---- Online binary upgrade ----------------------------------------------
  type UpgradeStage =
    "idle" | "uploading" | "verifying" | "restarting" | "done" | "timeout";

  let upgradeInfo = $state<UpgradeInfo | null>(null);
  let upgradeFile = $state<File | null>(null);
  let upgradeFileInput = $state<HTMLInputElement | null>(null);
  let upgradeConfirmOpen = $state(false);
  let upgradeStage = $state<UpgradeStage>("idle");
  let upgradePercent = $state(0);
  let upgradeError = $state("");
  let upgradeVersions = $state<{
    oldVersion: string;
    newVersion: string;
  } | null>(null);
  let pollAbort: AbortController | null = null;
  let reloadTimer: ReturnType<typeof setTimeout> | null = null;

  let upgradeBusy = $derived(
    upgradeStage === "uploading" ||
      upgradeStage === "verifying" ||
      upgradeStage === "restarting" ||
      upgradeStage === "done",
  );

  async function loadUpgradeInfo() {
    try {
      upgradeInfo = await fetchUpgradeInfo();
    } catch {
      // Non-fatal: an older server or transient error simply leaves the
      // capability badge hidden until the user retries.
    }
  }

  function pickUpgradeFile() {
    if (upgradeBusy) return;
    upgradeFileInput?.click();
  }

  function handleUpgradeFileChange(event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0] ?? null;
    // Reset value so picking the same filename again after rebuilding triggers
    // `onchange` reliably.
    input.value = "";
    upgradeError = "";
    if (upgradeStage === "timeout") upgradeStage = "idle";
    if (!file) return;
    const maxBytes = upgradeInfo?.maxBytes ?? 32 * 1024 * 1024;
    if (file.size > maxBytes) {
      upgradeFile = null;
      upgradeError = t($lang, "settings.upgradeTooLarge", {
        max: formatSize(maxBytes),
      });
      return;
    }
    upgradeFile = file;
  }

  function requestUpgradeConfirm() {
    if (!upgradeFile || upgradeBusy) return;
    upgradeError = "";
    upgradeConfirmOpen = true;
  }

  async function runUpgrade() {
    const file = upgradeFile;
    if (!file || upgradeBusy) return;

    upgradeError = "";
    upgradeVersions = null;
    upgradePercent = 0;
    upgradeStage = "uploading";

    const oldBuildId = await fetchBuildId();

    try {
      const result = await uploadUpgradeBinary(file, (percent) => {
        upgradePercent = percent;
        if (percent >= 100 && upgradeStage === "uploading") {
          upgradeStage = "verifying";
        }
      });
      upgradeVersions = {
        oldVersion: result.oldVersion,
        newVersion: result.newVersion,
      };
      upgradeStage = "restarting";

      pollAbort?.abort();
      const controller = new AbortController();
      pollAbort = controller;
      const ready = await waitForServerRestart(oldBuildId, controller.signal);
      if (controller.signal.aborted) return;

      if (ready) {
        upgradeStage = "done";
        reloadTimer = setTimeout(() => {
          window.location.reload();
        }, 800);
      } else {
        upgradeStage = "timeout";
      }
    } catch (cause) {
      upgradeStage = "idle";
      upgradeError =
        cause instanceof Error
          ? cause.message
          : t($lang, "api.invalidResponse");
    }
  }

  function close() {
    if (upgradeBusy) return;
    dispatch("close");
  }

  onDestroy(() => {
    pollAbort?.abort();
    if (reloadTimer !== null) clearTimeout(reloadTimer);
  });

  function startRename(key: SshKey) {
    deleteArmedId = null;
    renameKeyId = key.id;
    renameDraft = key.name;
  }

  function cancelRename() {
    renameKeyId = null;
  }

  async function submitRename(key: SshKey) {
    const name = renameDraft.trim();
    if (!name || name === key.name) {
      cancelRename();
      return;
    }
    renameKeyId = null;
    try {
      await renameKey(key.id, name);
      makeToast({
        kind: "success",
        message: t($lang, "settings.keyRenamed", { name }),
      });
    } catch (cause) {
      toastError(cause);
    }
  }

  /** First click arms the row's delete button; a second click deletes. */
  function armDelete(key: SshKey) {
    deleteArmedId = deleteArmedId === key.id ? null : key.id;
  }

  async function confirmDelete(key: SshKey) {
    if (deleteArmedId !== key.id) {
      armDelete(key);
      return;
    }
    deleteArmedId = null;
    try {
      await deleteKey(key.id);
      makeToast({
        kind: "success",
        message: t($lang, "settings.keyDeleted", { name: key.name }),
      });
    } catch (cause) {
      toastError(cause);
    }
  }

  async function generateKey() {
    keysBusy = true;
    try {
      const key = await createKey(newKeyName.trim());
      newKeyName = "";
      makeToast({
        kind: "success",
        message: t($lang, "settings.keyCreated", { name: key.name }),
      });
    } catch (cause) {
      toastError(cause);
    } finally {
      keysBusy = false;
    }
  }
</script>

<OverlayMenu
  title={t($lang, "settings.title")}
  description={t($lang, "settings.description")}
  showCloseButton
  {open}
  on:close={close}
>
  <div class="flex flex-col gap-3.5">
    <!-- General & terminal preferences grouped into one compact list card -->
    <div class="group-card divide-y divide-zinc-800/70">
      <div class="pref-row">
        <p class="item-title">{t($lang, "settings.language")}</p>
        <div class="w-full sm:w-48">
          <select
            class="input-base"
            bind:value={inputLang}
            onchange={() => setLang(inputLang)}
          >
            <option value="zh-CN">简体中文</option>
            <option value="en">English</option>
          </select>
        </div>
      </div>

      <div class="pref-row">
        <p class="item-title">{t($lang, "settings.fontSize")}</p>
        <div class="w-full sm:w-48">
          <!-- Only in-range values are written through: a half-typed number
               ("2" on the way to "20") must not resize the terminal twice, and
               `settings.ts` clamps whatever ends up stored anyway. -->
          <input
            type="number"
            class="input-base"
            bind:value={inputFontSize}
            oninput={() => {
              if (
                inputFontSize >= FONT_SIZE_MIN &&
                inputFontSize <= FONT_SIZE_MAX
              ) {
                updateSettings({ fontSize: inputFontSize });
              }
            }}
            min={FONT_SIZE_MIN}
            max={FONT_SIZE_MAX}
            step="1"
          />
        </div>
      </div>

      <div class="pref-row">
        <p class="item-title">{t($lang, "settings.theme")}</p>
        <ThemeSelect
          value={inputTheme}
          parentOpen={open}
          onChange={(name) => {
            inputTheme = name;
            updateSettings({ theme: name });
          }}
        />
      </div>

      <div class="pref-row">
        <p class="item-title">{t($lang, "settings.scrollback")}</p>
        <div class="w-full sm:w-48">
          <input
            type="number"
            class="input-base"
            bind:value={inputScrollback}
            oninput={() => {
              if (inputScrollback >= 0) {
                updateSettings({ scrollback: inputScrollback });
              }
            }}
            step="100"
          />
        </div>
      </div>

      <div class="pref-row">
        <p class="item-title">{t($lang, "settings.commandTime")}</p>
        <label class="relative inline-flex cursor-pointer items-center">
          <input
            type="checkbox"
            class="peer sr-only"
            bind:checked={inputCommandTime}
            onchange={() => updateSettings({ commandTime: inputCommandTime })}
          />
          <span
            class="h-5 w-9 rounded-full border border-zinc-700 bg-zinc-800 transition-colors duration-150 peer-checked:border-indigo-500/80 peer-checked:bg-indigo-600 peer-focus-visible:ring-2 peer-focus-visible:ring-indigo-500/50"
          ></span>
          <span
            class="pointer-events-none absolute left-0.5 top-0.5 h-4 w-4 rounded-full bg-zinc-300 shadow transition-transform duration-150 peer-checked:translate-x-4 peer-checked:bg-white"
          ></span>
        </label>
      </div>
    </div>

    <!-- SSH keys -->
    <div class="item-stack">
      <div class="flex items-center gap-2">
        <p class="item-title">{t($lang, "settings.keys")}</p>
        {#if $keys.length > 0}
          <span
            class="rounded-full border border-zinc-700/80 bg-zinc-900/70 px-1.5 py-0.5 font-mono text-[11px] leading-none text-zinc-400"
          >
            {$keys.length}
          </span>
        {/if}
      </div>
      {#if $keys.length > 0}
        <div
          class="divide-y divide-zinc-800/80 overflow-hidden rounded-md border border-zinc-800/90 bg-zinc-900/45"
        >
          {#each $keys as key (key.id)}
            <div
              class="flex items-center gap-2.5 px-3 py-2 transition-colors hover:bg-zinc-800/40"
              animate:flip={{ duration: 180, easing: cubicOut }}
              transition:slide={{ duration: 150, easing: cubicOut }}
            >
              <KeyIcon size="14" class="shrink-0 text-zinc-500" />
              {#if renameKeyId === key.id}
                <input
                  class="input-base min-w-0 flex-1 py-1 font-mono text-xs"
                  bind:value={renameDraft}
                  use:enterEscape={{
                    onEnter: () => submitRename(key),
                    onEscape: cancelRename,
                    preventDefault: true,
                  }}
                  onblur={() => {
                    if (renameKeyId === key.id) submitRename(key);
                  }}
                />
                <button
                  class="icon-btn shrink-0"
                  title={t($lang, "common.ok")}
                  onmousedown={(e) => e.stopPropagation()}
                  onclick={() => submitRename(key)}
                >
                  <CheckIcon size="14" />
                </button>
              {:else}
                <div class="min-w-0 flex-1">
                  <p class="truncate text-sm text-zinc-200" title={key.name}>
                    {key.name}
                  </p>
                  <p
                    class="truncate font-mono text-[11px] text-zinc-500"
                    title={key.fingerprint}
                  >
                    {key.fingerprint}
                  </p>
                </div>
              {/if}
              {#if deleteArmedId === key.id}
                <button
                  class="shrink-0 rounded-md border border-red-800/60 bg-red-950/60 px-2 py-1 text-xs font-medium text-red-300 transition-colors hover:bg-red-900/60"
                  onclick={() => confirmDelete(key)}
                >
                  {t($lang, "settings.confirmDeleteKey")}
                </button>
                <button
                  class="shrink-0 rounded-md px-2 py-1 text-xs text-zinc-400 transition-colors hover:bg-zinc-700 hover:text-zinc-200"
                  onclick={() => (deleteArmedId = null)}
                >
                  {t($lang, "common.cancel")}
                </button>
              {:else if renameKeyId !== key.id}
                <button
                  class="icon-btn shrink-0"
                  title={t($lang, "settings.renameKey")}
                  onclick={() => startRename(key)}
                >
                  <EditIcon size="14" />
                </button>
                <button
                  class="icon-btn shrink-0 hover:!text-red-400"
                  title={t($lang, "settings.deleteKey")}
                  onclick={() => armDelete(key)}
                >
                  <TrashIcon size="14" />
                </button>
              {/if}
            </div>
          {/each}
        </div>
      {/if}
      <div class="flex items-center gap-2">
        <input
          class="input-base min-w-0 flex-1 font-mono text-xs"
          placeholder={t($lang, "settings.newKeyPlaceholder")}
          bind:value={newKeyName}
          use:enterEscape={{
            onEnter: generateKey,
            preventDefault: true,
          }}
        />
        <button
          class="btn-primary shrink-0 px-3 py-2 text-xs"
          onclick={generateKey}
          disabled={keysBusy}
        >
          <PlusIcon size="13" />
          <span>{t($lang, "settings.genKey")}</span>
        </button>
      </div>
    </div>

    <!-- Reset access password: full-width single-row layout -->
    <div class="item-stack">
      <p class="item-title">{t($lang, "settings.chgPwd")}</p>
      <form
        class="flex flex-col gap-2"
        onsubmit={(event) => {
          event.preventDefault();
          void submitPasswordChange();
        }}
      >
        <div class="flex flex-col gap-2 sm:flex-row sm:items-center">
          <input
            type="password"
            class="input-base min-w-0 flex-1 text-xs"
            placeholder={t($lang, "settings.curPwd")}
            autocomplete="current-password"
            bind:value={curPassword}
            use:enterEscape={{
              onEnter: submitPasswordChange,
              preventDefault: true,
            }}
          />
          <input
            type="password"
            class="input-base min-w-0 flex-1 text-xs"
            placeholder={t($lang, "settings.newPwd")}
            autocomplete="new-password"
            bind:value={newPassword}
            use:enterEscape={{
              onEnter: submitPasswordChange,
              preventDefault: true,
            }}
          />
          <input
            type="password"
            class="input-base min-w-0 flex-1 text-xs"
            placeholder={t($lang, "settings.newPwdConfirm")}
            autocomplete="new-password"
            bind:value={confirmNewPassword}
            use:enterEscape={{
              onEnter: submitPasswordChange,
              preventDefault: true,
            }}
          />
          <button
            class="btn-primary shrink-0 px-3.5 py-2 text-xs"
            type="submit"
            disabled={changeBusy}
            title={t($lang, "settings.chgPwd")}
          >
            {changeBusy
              ? t($lang, "settings.changing")
              : t($lang, "settings.changeBtn")}
          </button>
        </div>
        {#if changeError}
          <p
            class="text-xs text-red-400"
            transition:slide={{ duration: 140, easing: cubicOut }}
          >
            {changeError}
          </p>
        {/if}
      </form>
    </div>
    <!-- Online binary upgrade -->
    <div class="item-stack">
      <div class="flex flex-wrap items-center gap-2">
        <p class="item-title">{t($lang, "settings.upgrade")}</p>
        <span
          class="rounded-full border border-zinc-700/80 bg-zinc-900/70 px-1.5 py-0.5 font-mono text-[11px] leading-none text-zinc-400"
        >
          v{upgradeInfo?.version ?? __APP_VERSION__}{upgradeInfo?.arch
            ? ` · ${upgradeInfo.arch}`
            : ""}
        </span>
      </div>

      <input
        bind:this={upgradeFileInput}
        type="file"
        class="hidden"
        onchange={handleUpgradeFileChange}
      />

      {#if upgradeInfo && !upgradeInfo.canUpgrade}
        <p
          class="rounded-md border border-amber-800/50 bg-amber-950/30 px-3 py-2 text-xs text-amber-300"
        >
          {upgradeInfo.reason}
        </p>
      {:else}
        <div
          class="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between"
        >
          <div
            class="min-w-0 flex-1 truncate rounded-md border border-zinc-800/90 bg-zinc-900/45 px-3 py-2 font-mono text-xs text-zinc-300"
            title={upgradeFile ? upgradeFile.name : undefined}
          >
            {#if upgradeFile}
              <span>{upgradeFile.name}</span>
              <span class="ml-2 text-zinc-500">
                ({formatSize(upgradeFile.size)})
              </span>
            {:else}
              <span class="text-zinc-500">
                {t($lang, "settings.upgradeEmpty")}
              </span>
            {/if}
          </div>
          <div class="flex shrink-0 items-center gap-2">
            <button
              type="button"
              class="rounded-md border border-zinc-700/80 bg-zinc-800/70 px-3 py-2 text-xs font-medium text-zinc-200 transition-colors hover:bg-zinc-700/80 disabled:cursor-not-allowed disabled:opacity-50"
              onclick={pickUpgradeFile}
              disabled={upgradeBusy}
            >
              {upgradeFile
                ? t($lang, "settings.upgradeChange")
                : t($lang, "settings.upgradePick")}
            </button>
            <button
              type="button"
              class="btn-primary shrink-0 px-3 py-2 text-xs"
              onclick={requestUpgradeConfirm}
              disabled={!upgradeFile || upgradeBusy}
            >
              <UploadIcon size="13" />
              <span>{t($lang, "settings.upgradeStart")}</span>
            </button>
          </div>
        </div>
      {/if}

      {#if upgradeStage === "uploading" || upgradeStage === "verifying" || upgradeStage === "restarting" || upgradeStage === "done"}
        <div
          class="flex flex-col gap-1.5 rounded-md border border-zinc-800/90 bg-zinc-900/60 px-3 py-2.5 text-xs"
          transition:slide={{ duration: 140, easing: cubicOut }}
        >
          <div class="flex items-center gap-2 text-zinc-200">
            <RefreshCwIcon
              size="13"
              class="shrink-0 text-indigo-400 {upgradeStage === 'done'
                ? ''
                : 'animate-spin'}"
            />
            <span>
              {#if upgradeStage === "uploading"}
                {t($lang, "settings.upgradeUploading", {
                  percent: upgradePercent,
                })}
              {:else if upgradeStage === "verifying"}
                {t($lang, "settings.upgradeVerifying")}
              {:else if upgradeStage === "restarting"}
                {t($lang, "settings.upgradeRestarting", {
                  old: upgradeVersions?.oldVersion ?? __APP_VERSION__,
                  new: upgradeVersions?.newVersion ?? "",
                })}
              {:else}
                {t($lang, "settings.upgradeDone", {
                  old: upgradeVersions?.oldVersion ?? __APP_VERSION__,
                  new: upgradeVersions?.newVersion ?? "",
                })}
              {/if}
            </span>
          </div>
          {#if upgradeStage === "uploading"}
            <div class="h-1.5 w-full overflow-hidden rounded-full bg-zinc-800">
              <div
                class="h-full bg-indigo-500 transition-[width] duration-150"
                style="width: {upgradePercent}%"
              ></div>
            </div>
          {/if}
        </div>
      {:else if upgradeStage === "timeout"}
        <div
          class="flex items-center justify-between gap-3 rounded-md border border-amber-800/50 bg-amber-950/30 px-3 py-2 text-xs text-amber-300"
          transition:slide={{ duration: 140, easing: cubicOut }}
        >
          <span>{t($lang, "settings.upgradeTimeout")}</span>
          <button
            type="button"
            class="shrink-0 rounded-md border border-amber-700/60 bg-amber-900/40 px-2.5 py-1 text-xs font-medium text-amber-200 transition-colors hover:bg-amber-800/60"
            onclick={() => window.location.reload()}
          >
            {t($lang, "settings.upgradeReload")}
          </button>
        </div>
      {/if}

      {#if upgradeError}
        <p
          class="text-xs text-red-400"
          transition:slide={{ duration: 140, easing: cubicOut }}
        >
          {upgradeError}
        </p>
      {/if}
    </div>
  </div>

  <p class="mt-4 text-right text-xs text-zinc-500">
    <a
      target="_blank"
      rel="noreferrer"
      class="transition-colors hover:text-zinc-300"
      href="https://github.com/fayfoxcat/sshweb">sshweb v{__APP_VERSION__}</a
    >
  </p>
</OverlayMenu>

<ConfirmDialog
  open={upgradeConfirmOpen}
  title={t($lang, "settings.upgradeConfirmTitle")}
  message={t($lang, "settings.upgradeConfirmMessage", {
    name: upgradeFile?.name ?? "",
    size: upgradeFile ? formatSize(upgradeFile.size) : "",
  })}
  confirmText={t($lang, "settings.upgradeConfirmBtn")}
  danger
  on:confirm={() => {
    upgradeConfirmOpen = false;
    void runUpgrade();
  }}
  on:cancel={() => (upgradeConfirmOpen = false)}
/>

<style lang="postcss">
  .group-card {
    @apply rounded-lg border border-zinc-800/80 bg-zinc-900/40;
  }

  .pref-row {
    @apply flex flex-col gap-2 px-4 py-3 sm:flex-row sm:items-center sm:justify-between;
  }

  .item-stack {
    @apply flex flex-col gap-2.5 rounded-lg border border-zinc-800/80 bg-zinc-900/40 p-4;
  }

  .item-title {
    @apply text-sm font-medium text-zinc-200;
  }

  :global(select option) {
    background: #1c1c1c;
    color: #e4e4e7;
  }
</style>
