<!-- @component Modal displaying SFTP properties for a single file, a single
     folder (or current directory), or a multi-item selection. -->
<script module lang="ts">
  import type { WsSftpEntry, WsSftpProps } from "$lib/protocol";

  export type FilePropsState = {
    /** Monotonic request id when waiting on a server `sftpProps` reply, or null
     *  when all values are already known client-side. */
    reqId: number | null;
    sid: number;
    /** Current browsed directory (parent of `entries`, or the target directory
     *  itself when `entries` is empty). */
    location: string;
    /** Selected entries; empty means inspecting `location` itself. */
    entries: WsSftpEntry[];
    loading: boolean;
    stats: WsSftpProps | null;
  };
</script>

<script lang="ts">
  import { FolderIcon, InfoIcon, RefreshCwIcon, XIcon } from "$lib/icons";
  import { formatDateTime, formatMode, formatSize } from "$lib/format";
  import { fileType } from "$lib/fileicons";
  import { lang, t } from "$lib/i18n";
  import { basename, parentOf } from "$lib/path";

  import Dialog from "./Dialog.svelte";

  interface Props {
    state: FilePropsState | null;
    onClose: () => void;
    onChmod?: (path: string, mode: number, recursive: boolean) => void;
  }

  let { state: propsState, onClose, onChmod }: Props = $props();

  let entries = $derived(propsState?.entries ?? []);
  let isMulti = $derived(entries.length > 1);
  let single = $derived(entries.length === 1 ? entries[0] : null);
  let isCurrentDir = $derived(propsState !== null && entries.length === 0);
  let isDirSingle = $derived(isCurrentDir || Boolean(single?.isDir));

  let displayName = $derived.by(() => {
    if (!propsState) return "";
    if (single) return single.name;
    if (isCurrentDir) return basename(propsState.location) || "/";
    return "";
  });

  let displayLocation = $derived.by(() => {
    if (!propsState) return "";
    if (isCurrentDir) {
      return propsState.location === "/" ? "/" : parentOf(propsState.location);
    }
    return propsState.location;
  });

  let typeLabel = $derived.by(() => {
    if (isCurrentDir) return t($lang, "file.propsTypeDir");
    if (!single) return "";
    if (single.isDir) {
      return t(
        $lang,
        single.isLink ? "file.propsTypeLinkDir" : "file.propsTypeDir",
      );
    }
    return t(
      $lang,
      single.isLink ? "file.propsTypeLinkFile" : "file.propsTypeFile",
    );
  });

  let selectionSummary = $derived.by(() => {
    if (!isMulti) return "";
    const dirs = entries.filter((e) => e.isDir).length;
    const files = entries.length - dirs;
    if (dirs === 0) return t($lang, "file.propsSelectedFiles", { n: files });
    if (files === 0) return t($lang, "file.propsSelectedDirs", { n: dirs });
    return t($lang, "file.propsSelectedMix", {
      total: entries.length,
      files,
      dirs,
    });
  });

  function formatCount(
    files: number,
    dirs: number,
    truncated: boolean,
  ): string {
    const prefix = truncated ? "≥ " : "";
    if (dirs === 0) {
      return prefix + t($lang, "file.propsFilesOnly", { files });
    }
    if (files === 0) {
      return prefix + t($lang, "file.propsDirsOnly", { dirs });
    }
    return prefix + t($lang, "file.propsFilesAndDirs", { files, dirs });
  }

  function formatBytesDetail(bytes: number, truncated = false): string {
    const prefix = truncated ? "≥ " : "";
    const human = formatSize(bytes);
    if (bytes < 1024) return `${prefix}${human}`;
    return `${prefix}${human} (${bytes.toLocaleString()} B)`;
  }

  function formatOctal(mode: number): string {
    if (!mode) return "";
    return `0${(mode & 0o7777).toString(8).padStart(3, "0")}`;
  }

  function formatTimeRange(values: (number | null | undefined)[]): string {
    const valid = values.filter(
      (v): v is number => typeof v === "number" && v > 0,
    );
    if (valid.length === 0) return t($lang, "common.unknown");
    let min = valid[0];
    let max = valid[0];
    for (const v of valid) {
      if (v < min) min = v;
      if (v > max) max = v;
    }
    if (min === max) return formatDateTime(min);
    return `${formatDateTime(min)} ~ ${formatDateTime(max)}`;
  }

  let effectiveMode = $derived(single?.mode ?? propsState?.stats?.mode ?? 0);
  let effectiveModified = $derived.by(() => {
    if (isMulti) return formatTimeRange(entries.map((e) => e.modified));
    return formatDateTime(single?.modified ?? propsState?.stats?.modified);
  });
  let effectiveCreated = $derived.by(() => {
    if (isMulti) return formatTimeRange(entries.map((e) => e.created));
    return formatDateTime(single?.created ?? propsState?.stats?.created);
  });

  // ---- Interactive Unix permission editor (chmod) ------------------------
  let editBits = $state(0o644);
  let octalInput = $state("644");
  let chmodRecursive = $state(false);
  let chmodInitKey = "";

  $effect(() => {
    if (!propsState) {
      chmodInitKey = "";
      return;
    }
    const key = `${propsState.sid}:${propsState.location}:${displayName}:${effectiveMode}`;
    if (key === chmodInitKey) return;
    chmodInitKey = key;
    const bits = effectiveMode
      ? effectiveMode & 0o7777
      : isDirSingle
        ? 0o755
        : 0o644;
    editBits = bits;
    octalInput = bits.toString(8).padStart(3, "0");
    chmodRecursive = false;
  });

  let targetPath = $derived.by(() => {
    if (!propsState || isMulti) return "";
    if (isCurrentDir) return propsState.location;
    if (!single) return "";
    const base = propsState.location.endsWith("/")
      ? propsState.location
      : `${propsState.location}/`;
    return `${base}${single.name}`;
  });

  let octalValid = $derived(/^[0-7]{3,4}$/.test(octalInput.trim()));

  function togglePermBit(mask: number) {
    editBits ^= mask;
    octalInput = (editBits & 0o7777).toString(8).padStart(3, "0");
  }

  function onOctalInput(val: string) {
    octalInput = val;
    const trimmed = val.trim();
    if (/^[0-7]{3,4}$/.test(trimmed)) {
      editBits = parseInt(trimmed, 8) & 0o7777;
    }
  }

  function applyChmod() {
    if (!onChmod || !targetPath || !octalValid) return;
    const mode = parseInt(octalInput.trim(), 8) & 0o7777;
    onChmod(targetPath, mode, isDirSingle && chmodRecursive);
    onClose();
  }
</script>

<Dialog
  open={propsState !== null}
  {onClose}
  z={70}
  panelClass="w-full max-w-md px-4"
>
  {#if propsState}
    <div
      class="relative w-full rounded-lg border border-zinc-700 bg-zinc-900 p-5 shadow-2xl"
    >
      <div class="flex items-center justify-between gap-3">
        <div class="flex min-w-0 items-center gap-2">
          {#if isDirSingle}
            <FolderIcon size="18" class="shrink-0 text-amber-400" />
          {:else if single}
            {@const type = fileType(single.name)}
            {@const Icon = type.icon}
            <Icon size="18" class={`shrink-0 ${type.color}`} />
          {:else}
            <InfoIcon size="18" class="shrink-0 text-indigo-400" />
          {/if}
          <h3 class="truncate text-base font-medium text-zinc-100">
            {t($lang, "file.propsTitle")}
          </h3>
        </div>
        <button
          type="button"
          class="rounded p-1 text-zinc-400 transition-colors hover:bg-zinc-700 hover:text-zinc-200"
          onclick={onClose}
          title={t($lang, "common.close")}
        >
          <XIcon size="16" />
        </button>
      </div>

      <dl class="mt-4 grid grid-cols-[auto_1fr] gap-x-4 gap-y-2.5 text-sm">
        {#if isMulti}
          <dt class="text-zinc-400">{t($lang, "file.propsSelection")}</dt>
          <dd class="min-w-0 break-words text-zinc-200">{selectionSummary}</dd>
        {:else}
          <dt class="text-zinc-400">{t($lang, "file.propsName")}</dt>
          <dd class="min-w-0 break-all font-mono text-zinc-100">
            {displayName}
          </dd>

          <dt class="text-zinc-400">{t($lang, "file.propsType")}</dt>
          <dd class="min-w-0 text-zinc-200">{typeLabel}</dd>
        {/if}

        <dt class="text-zinc-400">{t($lang, "file.propsLocation")}</dt>
        <dd class="min-w-0 break-all font-mono text-xs leading-5 text-zinc-300">
          {displayLocation}
        </dd>

        {#if isDirSingle || isMulti}
          <dt class="text-zinc-400">{t($lang, "file.propsContains")}</dt>
          <dd class="min-w-0 text-zinc-200">
            {#if propsState.loading}
              <span class="inline-flex items-center gap-1.5 text-zinc-400">
                <RefreshCwIcon size="13" class="animate-spin" />
                {t($lang, "file.propsCalculating")}
              </span>
            {:else if propsState.stats}
              {formatCount(
                propsState.stats.fileCount,
                propsState.stats.dirCount,
                propsState.stats.truncated,
              )}
            {:else}
              {t($lang, "common.unknown")}
            {/if}
          </dd>
        {/if}

        <dt class="text-zinc-400">
          {t(
            $lang,
            isDirSingle || isMulti ? "file.propsTotalSize" : "file.propsSize",
          )}
        </dt>
        <dd class="min-w-0 font-mono text-xs leading-5 text-zinc-200">
          {#if propsState.loading}
            <span
              class="inline-flex items-center gap-1.5 font-sans text-sm text-zinc-400"
            >
              <RefreshCwIcon size="13" class="animate-spin" />
              {t($lang, "file.propsCalculating")}
            </span>
          {:else if single && !single.isDir}
            {formatBytesDetail(single.size)}
          {:else if propsState.stats}
            {formatBytesDetail(
              propsState.stats.totalSize,
              propsState.stats.truncated,
            )}
          {:else}
            {t($lang, "common.unknown")}
          {/if}
        </dd>

        {#if !isMulti && effectiveMode}
          <dt class="text-zinc-400">{t($lang, "file.propsMode")}</dt>
          <dd class="min-w-0 font-mono text-xs leading-5 text-zinc-200">
            {formatMode(effectiveMode)}
            {#if formatOctal(effectiveMode)}
              <span class="ml-1 text-zinc-500"
                >({formatOctal(effectiveMode)})</span
              >
            {/if}
          </dd>
        {/if}

        <dt class="text-zinc-400">{t($lang, "file.propsModified")}</dt>
        <dd class="min-w-0 font-mono text-xs leading-5 text-zinc-300">
          {effectiveModified}
        </dd>

        <dt class="text-zinc-400">{t($lang, "file.propsCreated")}</dt>
        <dd class="min-w-0 font-mono text-xs leading-5 text-zinc-300">
          {effectiveCreated}
        </dd>
      </dl>

      {#if propsState.stats?.truncated}
        <p
          class="mt-3 rounded border border-amber-900/50 bg-amber-950/40 px-2.5 py-1.5 text-xs text-amber-300"
        >
          {t($lang, "file.propsTruncated")}
        </p>
      {/if}

      {#if !isMulti && onChmod && targetPath}
        <div class="mt-4 rounded-md border border-zinc-800 bg-zinc-950/60 p-3">
          <div class="flex items-center justify-between gap-2">
            <span class="text-xs font-medium text-zinc-300">
              {t($lang, "file.chmodTitle")}
            </span>
            <div class="flex items-center gap-1.5">
              <span class="text-xs text-zinc-500">
                {t($lang, "file.chmodOctal")}
              </span>
              <input
                type="text"
                maxlength="4"
                value={octalInput}
                oninput={(e) => onOctalInput(e.currentTarget.value)}
                class="w-16 rounded border bg-zinc-900 px-2 py-0.5 text-center font-mono text-xs text-zinc-100 outline-none {octalValid
                  ? 'border-zinc-700 focus:border-indigo-500'
                  : 'border-red-500/70'}"
              />
            </div>
          </div>

          <div class="mt-2.5 grid grid-cols-4 gap-1.5 text-xs text-zinc-400">
            <div></div>
            <div class="text-center text-[11px] text-zinc-500">
              {t($lang, "file.chmodRead")}
            </div>
            <div class="text-center text-[11px] text-zinc-500">
              {t($lang, "file.chmodWrite")}
            </div>
            <div class="text-center text-[11px] text-zinc-500">
              {t($lang, "file.chmodExec")}
            </div>

            {#each [{ label: t($lang, "file.chmodOwner"), shift: 6 }, { label: t($lang, "file.chmodGroup"), shift: 3 }, { label: t($lang, "file.chmodOther"), shift: 0 }] as row}
              <div class="text-zinc-300">{row.label}</div>
              {#each [4, 2, 1] as bit}
                {@const mask = bit << row.shift}
                <label class="flex cursor-pointer items-center justify-center">
                  <input
                    type="checkbox"
                    class="h-3.5 w-3.5 accent-indigo-500"
                    checked={(editBits & mask) !== 0}
                    onchange={() => togglePermBit(mask)}
                  />
                </label>
              {/each}
            {/each}
          </div>

          {#if isDirSingle}
            <label
              class="mt-2.5 flex cursor-pointer items-center gap-2 text-xs text-zinc-400"
            >
              <input
                type="checkbox"
                class="h-3.5 w-3.5 accent-indigo-500"
                bind:checked={chmodRecursive}
              />
              <span>{t($lang, "file.chmodRecursive")}</span>
            </label>
          {/if}

          <div class="mt-3 flex justify-end">
            <button
              type="button"
              disabled={!octalValid}
              class="rounded bg-indigo-600 px-3 py-1 text-xs font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-40"
              onclick={applyChmod}
            >
              {t($lang, "file.chmodApply")}
            </button>
          </div>
        </div>
      {/if}

      <div class="mt-5 flex justify-end">
        <button
          type="button"
          class="rounded-md bg-zinc-800 px-3.5 py-1.5 text-sm text-zinc-200 transition-colors hover:bg-zinc-700"
          onclick={onClose}
        >
          {t($lang, "common.close")}
        </button>
      </div>
    </div>
  {/if}
</Dialog>
