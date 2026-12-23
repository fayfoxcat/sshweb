<script lang="ts">
  import { createEventDispatcher, onDestroy } from "svelte";
  import { flip } from "svelte/animate";
  import { cubicOut } from "svelte/easing";
  import { slide } from "svelte/transition";

  import { changeAccessPassword } from "$lib/auth";
  import { copyText } from "$lib/clipboard";
  import {
    defaultDangerPatterns,
    loadServers,
    servers,
    setTotpEnabledState,
    updateDangerGuard,
  } from "$lib/connections";
  import { FONT_SIZE_MAX, FONT_SIZE_MIN } from "$lib/constants";
  import { formatDateTime, formatSize } from "$lib/format";
  import { lang, t, setLang, type Lang } from "$lib/i18n";
  import {
    auditDownloadUrl,
    disableTotp,
    enableTotp,
    exportEncryptedConfig,
    fetchAuditLog,
    fetchSessions,
    fetchTotpSetup,
    importEncryptedConfig,
    killTermSession,
    revokeAuthSession,
    type AuditEntry,
    type SessionsOverview,
    type TotpSetupInfo,
  } from "$lib/ops";
  import { qrToSvg } from "$lib/qr";
  import { settings, updateSettings } from "$lib/settings";
  import {
    DEFAULT_TERMINAL_SHORTCUTS,
    eventToShortcut,
    TERMINAL_SHORTCUT_ACTIONS,
    type TerminalShortcutAction,
    type TerminalShortcuts,
  } from "$lib/shortcuts";
  import { makeToast, toastError } from "$lib/toast";
  import {
    checkOnlineUpgrade,
    fetchBuildId,
    fetchUpgradeInfo,
    runOnlineUpgrade,
    uploadUpgradeBinary,
    waitForServerRestart,
    type UpgradeChannel,
    type UpgradeCheckResult,
    type UpgradeInfo,
  } from "$lib/upgrade";
  import { enterEscape } from "./shortcuts";
  import ConfirmDialog from "./ConfirmDialog.svelte";
  import CastPlayerDialog from "./CastPlayerDialog.svelte";
  import OverlayMenu from "./OverlayMenu.svelte";
  import ThemeSelect from "./ThemeSelect.svelte";
  import type { ThemeName } from "./themes";
  import {
    CheckIcon,
    CopyIcon,
    DownloadIcon,
    EditIcon,
    KeyIcon,
    PlusIcon,
    RefreshCwIcon,
    ShieldIcon,
    TrashIcon,
    UploadIcon,
    UsersIcon,
    VideoIcon,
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

  type SettingsTab =
    "general" | "security" | "sessions" | "audit" | "maintenance";
  const SETTINGS_TABS: readonly SettingsTab[] = [
    "general",
    "security",
    "sessions",
    "audit",
    "maintenance",
  ];
  let activeTab = $state<SettingsTab>("general");
  let tabDirection = $state<1 | -1>(1);

  function switchSettingsTab(next: SettingsTab) {
    if (next === activeTab) return;
    tabDirection =
      SETTINGS_TABS.indexOf(next) >= SETTINGS_TABS.indexOf(activeTab) ? 1 : -1;
    activeTab = next;
    if (next === "sessions") void refreshSessions();
    else if (next === "audit") void refreshAudit();
  }

  let inputTheme = $state<ThemeName>($settings.theme);
  let inputScrollback = $state($settings.scrollback);
  let inputFontSize = $state($settings.fontSize);
  let inputCommandTime = $state($settings.commandTime);
  let inputLang = $state<Lang>($lang);
  let inputShortcuts = $state<TerminalShortcuts>({ ...$settings.shortcuts });
  let capturingShortcut = $state<TerminalShortcutAction | null>(null);

  const SHORTCUT_LABEL_KEY: Record<
    TerminalShortcutAction,
    | "settings.shortcutSearch"
    | "settings.shortcutRecord"
    | "settings.shortcutExportLog"
    | "settings.shortcutSplit"
    | "settings.shortcutBroadcast"
  > = {
    search: "settings.shortcutSearch",
    record: "settings.shortcutRecord",
    exportLog: "settings.shortcutExportLog",
    split: "settings.shortcutSplit",
    broadcast: "settings.shortcutBroadcast",
  };

  function handleShortcutKeydown(
    action: TerminalShortcutAction,
    event: KeyboardEvent,
  ) {
    if (capturingShortcut !== action) return;
    event.preventDefault();
    event.stopPropagation();
    if (event.key === "Escape") {
      capturingShortcut = null;
      return;
    }
    if (
      (event.key === "Backspace" || event.key === "Delete") &&
      !event.ctrlKey &&
      !event.altKey &&
      !event.metaKey
    ) {
      inputShortcuts = { ...inputShortcuts, [action]: "" };
      updateSettings({ shortcuts: inputShortcuts });
      capturingShortcut = null;
      return;
    }
    const combo = eventToShortcut(event);
    if (!combo) return;
    // Prevent duplicate binding on another action: clear any conflicting slot.
    const next = { ...inputShortcuts };
    for (const k of TERMINAL_SHORTCUT_ACTIONS) {
      if (k !== action && next[k].toLowerCase() === combo.toLowerCase()) {
        next[k] = "";
      }
    }
    next[action] = combo;
    inputShortcuts = next;
    updateSettings({ shortcuts: next });
    capturingShortcut = null;
  }

  function resetShortcuts() {
    capturingShortcut = null;
    inputShortcuts = { ...DEFAULT_TERMINAL_SHORTCUTS };
    updateSettings({ shortcuts: inputShortcuts });
    makeToast({
      kind: "info",
      message: t($lang, "settings.shortcutResetDone"),
    });
  }

  // ---- TOTP 2FA state ----------------------------------------------------
  let totpSetup = $state<TotpSetupInfo | null>(null);
  let totpVerifyCode = $state("");
  let totpDisablePwd = $state("");
  let totpBusy = $state(false);

  async function startTotpSetup() {
    totpBusy = true;
    try {
      totpSetup = await fetchTotpSetup();
      totpVerifyCode = "";
    } catch (err) {
      toastError(err);
    } finally {
      totpBusy = false;
    }
  }

  async function submitEnableTotp(event: SubmitEvent) {
    event.preventDefault();
    if (!totpSetup || !totpVerifyCode.trim()) return;
    totpBusy = true;
    try {
      await enableTotp(totpSetup.secret, totpVerifyCode.trim());
      setTotpEnabledState(true);
      totpSetup = null;
      totpVerifyCode = "";
      makeToast({
        kind: "success",
        message: t($lang, "settings.totpEnabledToast"),
      });
    } catch (err) {
      toastError(err);
    } finally {
      totpBusy = false;
    }
  }

  async function submitDisableTotp(event: SubmitEvent) {
    event.preventDefault();
    if (!totpDisablePwd) return;
    totpBusy = true;
    try {
      await disableTotp(totpDisablePwd);
      setTotpEnabledState(false);
      totpDisablePwd = "";
      makeToast({
        kind: "info",
        message: t($lang, "settings.totpDisabledToast"),
      });
    } catch (err) {
      toastError(err);
    } finally {
      totpBusy = false;
    }
  }

  // ---- High-risk command guard state -------------------------------------
  let guardEnabled = $state(true);
  let guardProdOnly = $state(false);
  let guardPatternsText = $state("");
  let guardBusy = $state(false);

  function syncDangerGuardFromStore() {
    const dg = $servers.dangerGuard;
    guardEnabled = dg.enabled;
    guardProdOnly = dg.prodOnly;
    guardPatternsText = dg.patterns.join("\n");
  }

  async function saveDangerGuard() {
    guardBusy = true;
    try {
      const patterns = guardPatternsText
        .split(/\r?\n/)
        .map((l) => l.trim())
        .filter((l) => l.length > 0);
      await updateDangerGuard({
        enabled: guardEnabled,
        prodOnly: guardProdOnly,
        patterns,
      });
      makeToast({ kind: "success", message: t($lang, "settings.dangerSaved") });
    } catch (err) {
      toastError(err);
    } finally {
      guardBusy = false;
    }
  }

  // ---- Sessions & Audit state --------------------------------------------
  let sessionsData = $state<SessionsOverview | null>(null);
  let sessionsLoading = $state(false);
  let auditEntries = $state<AuditEntry[]>([]);
  let auditLoading = $state(false);
  let auditFilter = $state("");
  let castPlayerOpen = $state(false);

  let filteredAudit = $derived.by(() => {
    const q = auditFilter.trim().toLowerCase();
    if (!q) return auditEntries;
    return auditEntries.filter(
      (e) =>
        e.action.toLowerCase().includes(q) ||
        e.target.toLowerCase().includes(q) ||
        e.detail.toLowerCase().includes(q) ||
        e.ip.toLowerCase().includes(q),
    );
  });

  async function refreshSessions() {
    sessionsLoading = true;
    try {
      sessionsData = await fetchSessions();
    } catch (err) {
      toastError(err);
    } finally {
      sessionsLoading = false;
    }
  }

  async function refreshAudit() {
    auditLoading = true;
    try {
      auditEntries = await fetchAuditLog(200);
    } catch (err) {
      toastError(err);
    } finally {
      auditLoading = false;
    }
  }

  async function handleRevokeAuth(id: string) {
    try {
      await revokeAuthSession(id);
      makeToast({ kind: "info", message: t($lang, "settings.sessionRevoked") });
      void refreshSessions();
    } catch (err) {
      toastError(err);
    }
  }

  async function handleKillTerm(name: string) {
    try {
      await killTermSession(name);
      makeToast({ kind: "info", message: t($lang, "settings.termKilled") });
      void refreshSessions();
    } catch (err) {
      toastError(err);
    }
  }

  // ---- Encrypted config backup export / import ---------------------------
  let exportPwd = $state("");
  let exportBusy = $state(false);
  let importPwd = $state("");
  let importFile = $state<File | null>(null);
  let importFileInput = $state<HTMLInputElement | null>(null);
  let importBusy = $state(false);

  async function submitExportBackup(event: SubmitEvent) {
    event.preventDefault();
    if (!exportPwd) return;
    exportBusy = true;
    try {
      const blob = await exportEncryptedConfig(exportPwd);
      exportPwd = "";
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = `sshweb-config-${new Date().toISOString().slice(0, 10)}.enc`;
      document.body.appendChild(a);
      a.click();
      a.remove();
      URL.revokeObjectURL(url);
      makeToast({
        kind: "success",
        message: t($lang, "settings.backupExportOk"),
      });
    } catch (err) {
      toastError(err);
    } finally {
      exportBusy = false;
    }
  }

  async function submitImportBackup(event: SubmitEvent) {
    event.preventDefault();
    if (!importFile) {
      makeToast({ kind: "error", message: t($lang, "settings.backupNoFile") });
      return;
    }
    if (!importPwd) return;
    importBusy = true;
    try {
      const content = await importFile.text();
      await importEncryptedConfig(importPwd, content);
      importPwd = "";
      importFile = null;
      await loadServers();
      await loadKeys();
      syncDangerGuardFromStore();
      makeToast({
        kind: "success",
        message: t($lang, "settings.backupImportOk"),
      });
    } catch (err) {
      toastError(err);
    } finally {
      importBusy = false;
    }
  }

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
      inputShortcuts = { ...$settings.shortcuts };
      capturingShortcut = null;
      syncDangerGuardFromStore();
      void loadKeys();
      void loadUpgradeInfo();
      if (activeTab === "sessions") void refreshSessions();
      else if (activeTab === "audit") void refreshAudit();
    } else if (!open) {
      initDone = false;
      totpSetup = null;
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
    | "idle"
    | "downloading"
    | "uploading"
    | "verifying"
    | "restarting"
    | "done"
    | "timeout";

  let upgradeInfo = $state<UpgradeInfo | null>(null);
  let upgradeChannel = $state<UpgradeChannel>("stable");
  let upgradeChecking = $state(false);
  let upgradeCheck = $state<UpgradeCheckResult | null>(null);
  let upgradeOnlineConfirmOpen = $state(false);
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
    upgradeStage === "downloading" ||
      upgradeStage === "uploading" ||
      upgradeStage === "verifying" ||
      upgradeStage === "restarting" ||
      upgradeStage === "done",
  );

  function selectUpgradeChannel(ch: UpgradeChannel) {
    if (upgradeBusy || upgradeChecking || ch === upgradeChannel) return;
    upgradeChannel = ch;
    upgradeCheck = null;
    upgradeError = "";
  }

  async function handleCheckUpdate() {
    if (upgradeBusy || upgradeChecking) return;
    upgradeChecking = true;
    upgradeError = "";
    try {
      upgradeCheck = await checkOnlineUpgrade(upgradeChannel);
    } catch (cause) {
      upgradeCheck = null;
      upgradeError =
        cause instanceof Error
          ? cause.message
          : t($lang, "api.invalidResponse");
    } finally {
      upgradeChecking = false;
    }
  }

  function requestOnlineUpgradeConfirm() {
    if (upgradeBusy || upgradeChecking) return;
    if (upgradeInfo && !upgradeInfo.canUpgrade) return;
    upgradeError = "";
    upgradeOnlineConfirmOpen = true;
  }

  async function executeOnlineUpgrade() {
    if (upgradeBusy) return;
    upgradeError = "";
    upgradeVersions = null;
    upgradePercent = 0;
    upgradeStage = "downloading";

    const oldBuildId = await fetchBuildId();

    try {
      const result = await runOnlineUpgrade(upgradeChannel);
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
  maxWidth={680}
  fixedHeight
  {open}
  on:close={close}
>
  <div class="tab-strip mb-3.5 shrink-0 flex-wrap">
    {#each [{ id: "general", label: t($lang, "settings.tabGeneral") }, { id: "security", label: t($lang, "settings.tabSecurity") }, { id: "sessions", label: t($lang, "settings.tabSessions") }, { id: "audit", label: t($lang, "settings.tabAudit") }, { id: "maintenance", label: t($lang, "settings.tabMaintenance") }] as tab}
      <button
        type="button"
        class="tab-btn flex-1 {activeTab === tab.id ? 'tab-btn-active' : ''}"
        onclick={() => switchSettingsTab(tab.id as SettingsTab)}
      >
        {tab.label}
      </button>
    {/each}
  </div>

  <div
    class="min-h-0 flex-1 overflow-y-auto pr-1"
    style="scrollbar-gutter: stable;"
  >
    {#key activeTab}
      <div
        class="flex flex-col gap-3.5 {tabDirection >= 0
          ? 'tab-slide-left'
          : 'tab-slide-right'}"
      >
        {#if activeTab === "general"}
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
                  onchange={() =>
                    updateSettings({ commandTime: inputCommandTime })}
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

          <!-- Terminal-scoped customizable shortcuts -->
          <div class="item-stack">
            <div class="flex items-center justify-between gap-2">
              <div>
                <p class="item-title">{t($lang, "settings.shortcutsTitle")}</p>
                <p class="mt-0.5 text-[11px] text-zinc-500">
                  {t($lang, "settings.shortcutsHint")}
                </p>
              </div>
              <button
                type="button"
                class="btn-secondary-sm shrink-0"
                onclick={resetShortcuts}
              >
                {t($lang, "settings.shortcutReset")}
              </button>
            </div>
            <div
              class="divide-y divide-zinc-800/70 overflow-hidden rounded-md border border-zinc-800/90 bg-zinc-900/45"
            >
              {#each TERMINAL_SHORTCUT_ACTIONS as action}
                {@const activeCapture = capturingShortcut === action}
                {@const binding = inputShortcuts[action]}
                <div
                  class="flex items-center justify-between gap-2 px-3 py-2 text-xs"
                >
                  <span class="text-zinc-300">
                    {t($lang, SHORTCUT_LABEL_KEY[action])}
                  </span>
                  <button
                    type="button"
                    class="min-w-[140px] rounded border px-2.5 py-1 text-center font-mono text-xs transition-colors outline-none {activeCapture
                      ? 'border-indigo-500 bg-indigo-950/60 text-indigo-200 ring-1 ring-indigo-500/50'
                      : binding
                        ? 'border-zinc-700 bg-zinc-950 text-zinc-200 hover:border-zinc-500'
                        : 'border-zinc-800 bg-zinc-950/50 text-zinc-500 hover:border-zinc-600'}"
                    onclick={() => {
                      capturingShortcut = activeCapture ? null : action;
                    }}
                    onkeydown={(e) => handleShortcutKeydown(action, e)}
                    onblur={() => {
                      if (capturingShortcut === action)
                        capturingShortcut = null;
                    }}
                    title={t($lang, "settings.shortcutCaptureTip")}
                  >
                    {#if activeCapture}
                      {t($lang, "settings.shortcutPress")}
                    {:else if binding}
                      {binding}
                    {:else}
                      {t($lang, "settings.shortcutUnbound")}
                    {/if}
                  </button>
                </div>
              {/each}
            </div>
          </div>
        {/if}

        {#if activeTab === "security"}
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
                        <p
                          class="truncate text-sm text-zinc-200"
                          title={key.name}
                        >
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
                        class="btn-danger-sm shrink-0"
                        onclick={() => confirmDelete(key)}
                      >
                        {t($lang, "settings.confirmDeleteKey")}
                      </button>
                      <button
                        class="btn-secondary-sm shrink-0"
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
                class="btn-primary-sm shrink-0"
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
                  class="btn-primary-sm shrink-0"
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

          <!-- TOTP 2FA -->
          <div class="item-stack">
            <div class="flex items-center justify-between gap-2">
              <div class="flex items-center gap-2">
                <ShieldIcon size="15" class="text-emerald-400" />
                <p class="item-title">{t($lang, "settings.totpTitle")}</p>
              </div>
              <span
                class="rounded-full px-2 py-0.5 text-[11px] font-medium {$servers.totpEnabled
                  ? 'bg-emerald-950/70 text-emerald-300 border border-emerald-700/50'
                  : 'bg-zinc-800 text-zinc-400'}"
              >
                {$servers.totpEnabled
                  ? t($lang, "settings.totpEnabled")
                  : t($lang, "settings.totpDisabled")}
              </span>
            </div>

            {#if $servers.totpEnabled}
              <form
                class="flex flex-col gap-2 sm:flex-row sm:items-center"
                onsubmit={submitDisableTotp}
              >
                <input
                  type="password"
                  class="input-base min-w-0 flex-1 text-xs"
                  autocomplete="current-password"
                  placeholder={t($lang, "settings.totpDisablePwdPh")}
                  bind:value={totpDisablePwd}
                />
                <button
                  type="submit"
                  disabled={totpBusy || !totpDisablePwd}
                  class="btn-danger-sm shrink-0"
                >
                  {t($lang, "settings.totpDisableBtn")}
                </button>
              </form>
            {:else if totpSetup}
              <div class="flex flex-col gap-3 sm:flex-row sm:items-start">
                <div
                  class="h-36 w-36 shrink-0 overflow-hidden rounded-md bg-white p-1.5"
                >
                  {@html qrToSvg(totpSetup.otpauthUri)}
                </div>
                <div class="flex min-w-0 flex-1 flex-col gap-2 text-xs">
                  <p class="text-zinc-400">
                    {t($lang, "settings.totpScanHint")}
                  </p>
                  <div
                    class="flex items-center gap-1.5 rounded border border-zinc-800 bg-zinc-950 px-2.5 py-1.5"
                  >
                    <span class="text-zinc-500"
                      >{t($lang, "settings.totpSecretLabel")}:</span
                    >
                    <code
                      class="min-w-0 flex-1 truncate font-mono text-emerald-300 select-all"
                    >
                      {totpSetup.secret}
                    </code>
                    <button
                      type="button"
                      class="text-zinc-400 hover:text-zinc-100"
                      onclick={() => {
                        void copyText(totpSetup?.secret ?? "").then((ok) =>
                          makeToast({
                            kind: ok ? "success" : "error",
                            message: ok
                              ? t($lang, "common.copied")
                              : t($lang, "common.copyFailed"),
                          }),
                        );
                      }}
                    >
                      <CopyIcon size="13" />
                    </button>
                  </div>
                  <form
                    class="flex items-center gap-2"
                    onsubmit={submitEnableTotp}
                  >
                    <input
                      type="text"
                      inputmode="numeric"
                      maxlength="8"
                      autocomplete="one-time-code"
                      class="input-base w-36 font-mono text-xs tracking-widest"
                      placeholder={t($lang, "settings.totpCodePh")}
                      bind:value={totpVerifyCode}
                    />
                    <button
                      type="submit"
                      disabled={totpBusy || totpVerifyCode.trim().length < 6}
                      class="btn-primary-sm"
                    >
                      {t($lang, "settings.totpEnableBtn")}
                    </button>
                    <button
                      type="button"
                      class="btn-secondary-sm"
                      onclick={() => (totpSetup = null)}
                    >
                      {t($lang, "common.cancel")}
                    </button>
                  </form>
                </div>
              </div>
            {:else}
              <div>
                <button
                  type="button"
                  disabled={totpBusy}
                  class="btn-primary-sm"
                  onclick={startTotpSetup}
                >
                  {t($lang, "settings.totpSetupBtn")}
                </button>
              </div>
            {/if}
          </div>

          <!-- High-risk command guard -->
          <div class="item-stack">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <p class="item-title">{t($lang, "settings.dangerTitle")}</p>
              <div class="flex items-center gap-3 text-xs text-zinc-300">
                <label class="inline-flex cursor-pointer items-center gap-1.5">
                  <input
                    type="checkbox"
                    class="h-3.5 w-3.5 accent-indigo-500"
                    bind:checked={guardEnabled}
                  />
                  <span>{t($lang, "settings.dangerEnable")}</span>
                </label>
                <label class="inline-flex cursor-pointer items-center gap-1.5">
                  <input
                    type="checkbox"
                    class="h-3.5 w-3.5 accent-indigo-500"
                    bind:checked={guardProdOnly}
                    disabled={!guardEnabled}
                  />
                  <span>{t($lang, "settings.dangerProdOnly")}</span>
                </label>
              </div>
            </div>
            <label class="flex flex-col gap-1 text-xs text-zinc-400">
              <span>{t($lang, "settings.dangerPatternsLabel")}</span>
              <textarea
                rows="5"
                class="input-base font-mono text-xs leading-5"
                bind:value={guardPatternsText}
              ></textarea>
            </label>
            <div class="flex items-center justify-between">
              <button
                type="button"
                class="btn-secondary-sm"
                onclick={() =>
                  (guardPatternsText = defaultDangerPatterns().join("\n"))}
              >
                {t($lang, "settings.dangerResetDefaults")}
              </button>
              <button
                type="button"
                disabled={guardBusy}
                class="btn-primary-sm"
                onclick={saveDangerGuard}
              >
                {t($lang, "common.save")}
              </button>
            </div>
          </div>
        {/if}

        {#if activeTab === "sessions"}
          <!-- Active login & terminal sessions -->
          <div class="item-stack">
            <div class="flex items-center justify-between gap-2">
              <div class="flex items-center gap-2">
                <UsersIcon size="15" class="text-sky-400" />
                <p class="item-title">{t($lang, "settings.sessionsTitle")}</p>
              </div>
              <button
                type="button"
                disabled={sessionsLoading}
                class="icon-btn"
                onclick={refreshSessions}
                title={t($lang, "ops.healthRefresh")}
              >
                <RefreshCwIcon
                  size="13"
                  class={sessionsLoading ? "animate-spin" : ""}
                />
              </button>
            </div>

            <div class="space-y-2 text-xs">
              <p class="font-medium text-zinc-400">
                {t($lang, "settings.authSessions")}
              </p>
              {#if !sessionsData || sessionsData.authSessions.length === 0}
                <p class="text-zinc-500">{t($lang, "settings.noSessions")}</p>
              {:else}
                <div
                  class="divide-y divide-zinc-800/70 rounded-md border border-zinc-800 bg-zinc-950/50"
                >
                  {#each sessionsData.authSessions as sess (sess.id)}
                    <div
                      class="flex items-center justify-between gap-2 px-3 py-2"
                    >
                      <div class="min-w-0 flex-1">
                        <div class="flex items-center gap-1.5">
                          <span class="font-mono text-zinc-200"
                            >{sess.ip || "-"}</span
                          >
                          {#if sess.current}
                            <span
                              class="rounded bg-emerald-950/70 px-1.5 py-0.5 text-[10px] text-emerald-300"
                            >
                              {t($lang, "settings.currentSessionBadge")}
                            </span>
                          {/if}
                          <span class="text-[11px] text-zinc-500">
                            {formatDateTime(sess.createdAt)}
                          </span>
                        </div>
                        <p
                          class="truncate text-[11px] text-zinc-500"
                          title={sess.userAgent}
                        >
                          {sess.userAgent || "-"}
                        </p>
                      </div>
                      {#if !sess.current}
                        <button
                          type="button"
                          class="btn-danger-sm shrink-0"
                          onclick={() => handleRevokeAuth(sess.id)}
                        >
                          {t($lang, "settings.revokeSession")}
                        </button>
                      {/if}
                    </div>
                  {/each}
                </div>
              {/if}

              <p class="pt-1 font-medium text-zinc-400">
                {t($lang, "settings.termSessions")}
              </p>
              {#if !sessionsData || sessionsData.terminalSessions.length === 0}
                <p class="text-zinc-500">{t($lang, "settings.noSessions")}</p>
              {:else}
                <div
                  class="divide-y divide-zinc-800/70 rounded-md border border-zinc-800 bg-zinc-950/50"
                >
                  {#each sessionsData.terminalSessions as ts (ts.name)}
                    <div
                      class="flex items-center justify-between gap-2 px-3 py-2"
                    >
                      <div class="min-w-0 flex-1">
                        <div class="flex items-center gap-2">
                          <span class="font-mono text-zinc-200">{ts.name}</span>
                          <span
                            class="rounded bg-zinc-800 px-1.5 py-0.5 text-[10px] text-zinc-400"
                          >
                            {ts.clients} WS · {ts.shells.length} shells
                          </span>
                        </div>
                        <p class="truncate text-[11px] text-zinc-500">
                          {ts.shells.map((s) => s.target).join(", ") || "-"}
                        </p>
                      </div>
                      <button
                        type="button"
                        class="btn-danger-sm shrink-0"
                        onclick={() => handleKillTerm(ts.name)}
                      >
                        {t($lang, "settings.killTermSession")}
                      </button>
                    </div>
                  {/each}
                </div>
              {/if}
            </div>
          </div>
        {/if}

        {#if activeTab === "audit"}
          <!-- Operation audit log -->
          <div class="item-stack">
            <div class="flex flex-wrap items-center gap-2">
              <p class="item-title flex-1">{t($lang, "settings.auditTitle")}</p>
              <input
                type="text"
                class="input-base w-44 py-1 text-xs"
                placeholder={t($lang, "settings.auditFilterPh")}
                bind:value={auditFilter}
              />
              <button
                type="button"
                disabled={auditLoading}
                class="icon-btn"
                onclick={refreshAudit}
                title={t($lang, "ops.healthRefresh")}
              >
                <RefreshCwIcon
                  size="13"
                  class={auditLoading ? "animate-spin" : ""}
                />
              </button>
              <button
                type="button"
                class="btn-secondary-sm shrink-0"
                onclick={() => (castPlayerOpen = true)}
              >
                <VideoIcon size="12" />
                <span>{t($lang, "settings.auditReplay")}</span>
              </button>
              <a
                href={auditDownloadUrl()}
                download="sshweb-audit.jsonl"
                class="btn-secondary-sm shrink-0"
              >
                <DownloadIcon size="12" />
                <span>{t($lang, "settings.auditDownload")}</span>
              </a>
            </div>

            <div class="rounded-md border border-zinc-800 bg-zinc-950/60">
              {#if auditLoading && auditEntries.length === 0}
                <p class="py-6 text-center text-xs text-zinc-500">
                  {t($lang, "common.loading")}
                </p>
              {:else if filteredAudit.length === 0}
                <p class="py-6 text-center text-xs text-zinc-500">
                  {t($lang, "settings.auditEmpty")}
                </p>
              {:else}
                <div class="divide-y divide-zinc-800/60 text-[11px]">
                  {#each filteredAudit as entry (entry.id)}
                    <div class="flex items-start gap-2 px-3 py-1.5">
                      <span
                        class="mt-1 h-1.5 w-1.5 shrink-0 rounded-full {entry.ok
                          ? 'bg-emerald-400'
                          : 'bg-red-400'}"
                      ></span>
                      <div class="min-w-0 flex-1">
                        <div
                          class="flex flex-wrap items-center gap-1.5 font-mono"
                        >
                          <span class="text-indigo-300">{entry.action}</span>
                          {#if entry.target}
                            <span class="truncate text-zinc-300"
                              >{entry.target}</span
                            >
                          {/if}
                          <span class="ml-auto text-[10px] text-zinc-500">
                            {entry.ip ? `${entry.ip} · ` : ""}{formatDateTime(
                              entry.time,
                            )}
                          </span>
                        </div>
                        {#if entry.detail}
                          <p
                            class="truncate text-zinc-400"
                            title={entry.detail}
                          >
                            {entry.detail}
                          </p>
                        {/if}
                      </div>
                    </div>
                  {/each}
                </div>
              {/if}
            </div>
          </div>
        {/if}

        {#if activeTab === "maintenance"}
          <!-- Web encrypted config backup export / import -->
          <div class="item-stack">
            <p class="item-title">{t($lang, "settings.backupTitle")}</p>
            <form
              class="flex flex-col gap-2 sm:flex-row sm:items-center"
              onsubmit={submitExportBackup}
            >
              <input
                type="password"
                class="input-base min-w-0 flex-1 text-xs"
                autocomplete="current-password"
                placeholder={t($lang, "settings.backupExportHint")}
                bind:value={exportPwd}
              />
              <button
                type="submit"
                disabled={exportBusy || !exportPwd}
                class="btn-primary-sm shrink-0"
              >
                <DownloadIcon size="13" />
                <span>{t($lang, "settings.backupExportBtn")}</span>
              </button>
            </form>

            <div class="border-t border-zinc-800/80 pt-2.5">
              <p class="mb-2 text-xs text-zinc-400">
                {t($lang, "settings.backupImportHint")}
              </p>
              <input
                bind:this={importFileInput}
                type="file"
                accept=".enc,.json"
                class="hidden"
                onchange={(e) => {
                  const f = e.currentTarget.files?.[0] ?? null;
                  e.currentTarget.value = "";
                  importFile = f;
                }}
              />
              <form
                class="flex flex-col gap-2 sm:flex-row sm:items-center"
                onsubmit={submitImportBackup}
              >
                <button
                  type="button"
                  class="btn-secondary-sm shrink-0"
                  onclick={() => importFileInput?.click()}
                >
                  {importFile
                    ? importFile.name
                    : t($lang, "settings.backupPickFile")}
                </button>
                <input
                  type="password"
                  class="input-base min-w-0 flex-1 text-xs"
                  autocomplete="off"
                  placeholder={t($lang, "settings.backupPwdPh")}
                  bind:value={importPwd}
                />
                <button
                  type="submit"
                  disabled={importBusy || !importFile || !importPwd}
                  class="btn-primary-sm shrink-0"
                >
                  <UploadIcon size="13" />
                  <span>{t($lang, "settings.backupImportBtn")}</span>
                </button>
              </form>
            </div>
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
              <!-- Online channel selector + check/update actions -->
              <div
                class="flex flex-wrap items-center justify-between gap-2 rounded-md border border-zinc-800/80 bg-zinc-900/40 px-3 py-2"
              >
                <div class="tab-strip">
                  <button
                    type="button"
                    class="tab-btn {upgradeChannel === 'stable'
                      ? 'tab-btn-active'
                      : ''}"
                    disabled={upgradeBusy || upgradeChecking}
                    onclick={() => selectUpgradeChannel("stable")}
                  >
                    {t($lang, "settings.upgradeChannelStable")}
                  </button>
                  <button
                    type="button"
                    class="tab-btn {upgradeChannel === 'beta'
                      ? 'tab-btn-active'
                      : ''}"
                    disabled={upgradeBusy || upgradeChecking}
                    onclick={() => selectUpgradeChannel("beta")}
                  >
                    {t($lang, "settings.upgradeChannelBeta")}
                  </button>
                </div>
                <div class="flex shrink-0 items-center gap-2">
                  <button
                    type="button"
                    class="btn-secondary-sm shrink-0"
                    disabled={upgradeBusy || upgradeChecking}
                    onclick={handleCheckUpdate}
                  >
                    <RefreshCwIcon
                      size="13"
                      class={upgradeChecking ? "animate-spin" : ""}
                    />
                    <span>
                      {upgradeChecking
                        ? t($lang, "settings.upgradeChecking")
                        : t($lang, "settings.upgradeCheck")}
                    </span>
                  </button>
                  <button
                    type="button"
                    class="btn-primary-sm shrink-0"
                    disabled={upgradeBusy || upgradeChecking}
                    onclick={requestOnlineUpgradeConfirm}
                  >
                    <DownloadIcon size="13" />
                    <span>{t($lang, "settings.upgradeOnline")}</span>
                  </button>
                </div>
              </div>

              {#if upgradeCheck}
                <div
                  class="flex flex-col gap-1.5 rounded-md border border-zinc-800/90 bg-zinc-900/55 px-3 py-2.5 text-xs"
                  transition:slide={{ duration: 140, easing: cubicOut }}
                >
                  <div
                    class="flex flex-wrap items-center justify-between gap-2"
                  >
                    <div class="flex flex-wrap items-center gap-2">
                      <span
                        class="inline-flex rounded border px-1.5 py-0.5 text-[10px] font-medium {upgradeCheck.channel ===
                        'beta'
                          ? 'border-amber-800/60 bg-amber-950/60 text-amber-300'
                          : upgradeCheck.hasUpdate
                            ? 'border-emerald-800/60 bg-emerald-950/60 text-emerald-300'
                            : 'border-zinc-700 bg-zinc-800 text-zinc-300'}"
                      >
                        {upgradeCheck.channel === "beta"
                          ? t($lang, "settings.upgradeRollingBeta")
                          : upgradeCheck.hasUpdate
                            ? t($lang, "settings.upgradeHasUpdate")
                            : t($lang, "settings.upgradeUpToDate")}
                      </span>
                      <span class="font-mono text-zinc-100">
                        {upgradeCheck.tag}
                      </span>
                      <span class="font-mono text-[11px] text-zinc-400">
                        {upgradeCheck.assetName} ({formatSize(
                          upgradeCheck.assetSize,
                        )})
                      </span>
                    </div>
                    <div
                      class="flex items-center gap-2 text-[11px] text-zinc-500"
                    >
                      {#if upgradeCheck.publishedAt}
                        <span class="font-mono">
                          {formatDateTime(
                            Math.floor(
                              Date.parse(upgradeCheck.publishedAt) / 1000,
                            ),
                          )}
                        </span>
                      {/if}
                      {#if upgradeCheck.htmlUrl}
                        <a
                          href={upgradeCheck.htmlUrl}
                          target="_blank"
                          rel="noopener noreferrer"
                          class="text-indigo-400 hover:text-indigo-300"
                        >
                          {t($lang, "settings.upgradeReleaseLink")}
                        </a>
                      {/if}
                    </div>
                  </div>
                  {#if upgradeCheck.notes}
                    <pre
                      class="max-h-28 overflow-auto whitespace-pre-wrap break-words rounded bg-zinc-950/70 px-2.5 py-1.5 font-mono text-[11px] leading-relaxed text-zinc-400">{upgradeCheck.notes}</pre>
                  {/if}
                </div>
              {/if}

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
                    class="btn-secondary-sm shrink-0"
                    onclick={pickUpgradeFile}
                    disabled={upgradeBusy}
                  >
                    {upgradeFile
                      ? t($lang, "settings.upgradeChange")
                      : t($lang, "settings.upgradePick")}
                  </button>
                  <button
                    type="button"
                    class="btn-primary-sm shrink-0"
                    onclick={requestUpgradeConfirm}
                    disabled={!upgradeFile || upgradeBusy}
                  >
                    <UploadIcon size="13" />
                    <span>{t($lang, "settings.upgradeStart")}</span>
                  </button>
                </div>
              </div>
            {/if}

            {#if upgradeStage === "downloading" || upgradeStage === "uploading" || upgradeStage === "verifying" || upgradeStage === "restarting" || upgradeStage === "done"}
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
                    {#if upgradeStage === "downloading"}
                      {t($lang, "settings.upgradeDownloading")}
                    {:else if upgradeStage === "uploading"}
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
                  <div
                    class="h-1.5 w-full overflow-hidden rounded-full bg-zinc-800"
                  >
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
        {/if}
      </div>
    {/key}
  </div>

  <p
    class="mt-3 shrink-0 border-t border-zinc-800/70 pt-2 text-right text-xs text-zinc-500"
  >
    <a
      target="_blank"
      rel="noreferrer"
      class="transition-colors hover:text-zinc-300"
      href="https://github.com/fayfoxcat/sshweb">sshweb v{__APP_VERSION__}</a
    >
  </p>
</OverlayMenu>

<CastPlayerDialog
  open={castPlayerOpen}
  onClose={() => (castPlayerOpen = false)}
/>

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

<ConfirmDialog
  open={upgradeOnlineConfirmOpen}
  title={t($lang, "settings.upgradeConfirmTitle")}
  message={t($lang, "settings.upgradeOnlineConfirmMessage", {
    channel: t(
      $lang,
      upgradeChannel === "beta"
        ? "settings.upgradeChannelBeta"
        : "settings.upgradeChannelStable",
    ),
    tag: upgradeCheck?.tag ?? (upgradeChannel === "beta" ? "beta" : "latest"),
    detail: upgradeCheck
      ? `${upgradeCheck.assetName}, ${formatSize(upgradeCheck.assetSize)}`
      : (upgradeInfo?.arch ?? "x86_64"),
  })}
  confirmText={t($lang, "settings.upgradeOnline")}
  danger
  on:confirm={() => {
    upgradeOnlineConfirmOpen = false;
    void executeOnlineUpgrade();
  }}
  on:cancel={() => (upgradeOnlineConfirmOpen = false)}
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
