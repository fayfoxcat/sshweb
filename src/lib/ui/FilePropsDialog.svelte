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
  }

  let { state: propsState, onClose }: Props = $props();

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
