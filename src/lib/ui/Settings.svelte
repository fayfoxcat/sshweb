<script lang="ts">
  import { createEventDispatcher } from "svelte";
  import { flip } from "svelte/animate";
  import { cubicOut } from "svelte/easing";
  import { slide } from "svelte/transition";

  import { changeAccessPassword } from "$lib/auth";
  import { FONT_SIZE_MAX, FONT_SIZE_MIN } from "$lib/constants";
  import { lang, setLang, t, type Lang } from "$lib/i18n";
  import { settings, updateSettings } from "$lib/settings";
  import { makeToast, toastError } from "$lib/toast";
  import { enterEscape } from "./shortcuts";
  import OverlayMenu from "./OverlayMenu.svelte";
  import ThemeSelect from "./ThemeSelect.svelte";
  import type { ThemeName } from "./themes";
  import {
    CheckIcon,
    EditIcon,
    KeyIcon,
    PlusIcon,
    TrashIcon,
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

  function close() {
    dispatch("close");
  }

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
  <div class="flex flex-col gap-4">
    <div class="item">
      <div>
        <p class="item-title">{t($lang, "settings.language")}</p>
        <p class="item-subtitle">{t($lang, "settings.languageHint")}</p>
      </div>
      <div class="relative">
        <select
          class="input-base w-52"
          bind:value={inputLang}
          onchange={() => setLang(inputLang)}
        >
          <option value="zh-CN">简体中文</option>
          <option value="en">English</option>
        </select>
      </div>
    </div>
    <div class="item">
      <div>
        <p class="item-title">{t($lang, "settings.theme")}</p>
        <p class="item-subtitle">{t($lang, "settings.themeHint")}</p>
      </div>
      <ThemeSelect
        value={inputTheme}
        parentOpen={open}
        onChange={(name) => {
          inputTheme = name;
          updateSettings({ theme: name });
        }}
      />
    </div>
    <div class="item">
      <div>
        <p class="item-title">{t($lang, "settings.scrollback")}</p>
        <p class="item-subtitle">{t($lang, "settings.scrollbackHint")}</p>
      </div>
      <div>
        <input
          type="number"
          class="input-base w-52"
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
    <div class="item">
      <div>
        <p class="item-title">{t($lang, "settings.fontSize")}</p>
        <p class="item-subtitle">{t($lang, "settings.fontSizeHint")}</p>
      </div>
      <div>
        <!-- Only in-range values are written through: a half-typed number
             ("2" on the way to "20") must not resize the terminal twice, and
             `settings.ts` clamps whatever ends up stored anyway. -->
        <input
          type="number"
          class="input-base w-52"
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
    <div class="item">
      <div>
        <p class="item-title">{t($lang, "settings.commandTime")}</p>
        <p class="item-subtitle">{t($lang, "settings.commandTimeHint")}</p>
      </div>
      <div class="flex w-full shrink-0 items-center sm:w-52 sm:justify-end">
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
    <div class="item">
      <div>
        <p class="item-title">{t($lang, "settings.chgPwd")}</p>
        <p class="item-subtitle">{t($lang, "settings.chgPwdHint")}</p>
      </div>
      <form
        class="flex w-full shrink-0 flex-col gap-2 sm:w-52"
        onsubmit={(event) => {
          event.preventDefault();
          void submitPasswordChange();
        }}
      >
        <input
          type="password"
          class="input-base"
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
          class="input-base"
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
          class="input-base"
          placeholder={t($lang, "settings.newPwdConfirm")}
          autocomplete="new-password"
          bind:value={confirmNewPassword}
          use:enterEscape={{
            onEnter: submitPasswordChange,
            preventDefault: true,
          }}
        />
        {#if changeError}
          <p
            class="text-xs text-red-400"
            transition:slide={{ duration: 140, easing: cubicOut }}
          >
            {changeError}
          </p>
        {/if}
        <button
          class="btn-primary w-full py-2"
          type="submit"
          disabled={changeBusy}
          title={t($lang, "settings.chgPwd")}
        >
          {changeBusy
            ? t($lang, "settings.changing")
            : t($lang, "settings.changeBtn")}
        </button>
      </form>
    </div>
    <div class="item-stack">
      <div class="flex items-start justify-between gap-4">
        <div class="min-w-0 flex-1">
          <div class="mb-1 flex items-center gap-2">
            <p class="font-medium text-zinc-200">{t($lang, "settings.keys")}</p>
            {#if $keys.length > 0}
              <span
                class="rounded-full border border-zinc-700/80 bg-zinc-900/70 px-1.5 py-0.5 font-mono text-[11px] leading-none text-zinc-400"
              >
                {$keys.length}
              </span>
            {/if}
          </div>
          <p class="item-subtitle">{t($lang, "settings.keysHint")}</p>
        </div>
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
      {:else}
        <p
          class="rounded-md border border-dashed border-zinc-800 px-3 py-2.5 text-xs text-zinc-500"
        >
          {t($lang, "settings.noKeys")}
        </p>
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
  </div>

  <p class="mt-6 text-sm text-right text-zinc-400">
    <a
      target="_blank"
      rel="noreferrer"
      href="https://github.com/fayfoxcat/sshweb">sshweb v{__APP_VERSION__}</a
    >
  </p>
</OverlayMenu>

<style lang="postcss">
  .item {
    @apply bg-zinc-800/25 rounded-lg p-4 flex gap-4 flex-col sm:flex-row items-start;
  }

  .item-stack {
    @apply bg-zinc-800/25 rounded-lg p-4 flex flex-col gap-3;
  }

  .item > div:first-child {
    @apply flex-1;
  }

  .item-title {
    @apply font-medium text-zinc-200 mb-1;
  }

  .item-subtitle {
    @apply text-sm text-zinc-400;
  }

  :global(select option) {
    background: #1c1c1c;
    color: #e4e4e7;
  }
</style>
