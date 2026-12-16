<!-- @component Live tail viewer modal for large log files (`sftpTail`).
     Reads only the trailing N KiB without loading the entire file, with
     optional 2-second auto-refresh and client-side regex filtering. -->
<script lang="ts">
  import { onDestroy } from "svelte";
  import {
    CopyIcon,
    PauseIcon,
    PlayIcon,
    RefreshCwIcon,
    ScrollTextIcon,
    XIcon,
  } from "$lib/icons";

  import { copyText } from "$lib/clipboard";
  import { formatSize } from "$lib/format";
  import { lang, t } from "$lib/i18n";
  import { makeToast } from "$lib/toast";
  import Dialog from "./Dialog.svelte";

  interface Props {
    open: boolean;
    filePath: string;
    loading: boolean;
    content: string;
    fileSize: number;
    truncated: boolean;
    onRequest: (maxBytes: number) => void;
    onClose: () => void;
  }

  let {
    open,
    filePath,
    loading,
    content,
    fileSize,
    truncated,
    onRequest,
    onClose,
  }: Props = $props();

  const BYTE_OPTIONS = [
    { label: "32 KiB", bytes: 32 * 1024 },
    { label: "64 KiB", bytes: 64 * 1024 },
    { label: "256 KiB", bytes: 256 * 1024 },
    { label: "512 KiB", bytes: 512 * 1024 },
  ];

  let maxBytes = $state(64 * 1024);
  let autoFollow = $state(false);
  let filterQuery = $state("");
  let regexMode = $state(false);
  let preEl = $state<HTMLPreElement>();
  let timer: ReturnType<typeof setInterval> | null = null;

  let compiledFilter = $derived.by(() => {
    const q = filterQuery.trim();
    if (!q) return { regex: null as RegExp | null, invalid: false };
    if (!regexMode) return { regex: null as RegExp | null, invalid: false };
    try {
      return { regex: new RegExp(q, "i"), invalid: false };
    } catch {
      return { regex: null as RegExp | null, invalid: true };
    }
  });

  let filteredLines = $derived.by(() => {
    const all = content ? content.split(/\r?\n/) : [];
    const q = filterQuery.trim();
    if (!q) return all;
    if (regexMode) {
      if (!compiledFilter.regex) return all;
      const re = compiledFilter.regex;
      return all.filter((line) => re.test(line));
    }
    const needle = q.toLowerCase();
    return all.filter((line) => line.toLowerCase().includes(needle));
  });

  function stopTimer() {
    if (timer) {
      clearInterval(timer);
      timer = null;
    }
  }

  $effect(() => {
    if (!open) {
      autoFollow = false;
      stopTimer();
      return;
    }
    if (autoFollow) {
      stopTimer();
      timer = setInterval(() => {
        if (!loading) onRequest(maxBytes);
      }, 2000);
    } else {
      stopTimer();
    }
    return () => stopTimer();
  });

  $effect(() => {
    void content;
    if (preEl) {
      requestAnimationFrame(() => {
        if (preEl) preEl.scrollTop = preEl.scrollHeight;
      });
    }
  });

  onDestroy(stopTimer);

  async function copyContent() {
    const text = filteredLines.join("\n");
    const ok = await copyText(text);
    makeToast({
      kind: ok ? "success" : "error",
      message: ok ? t($lang, "common.copied") : t($lang, "file.toastCopyFail"),
    });
  }
</script>

<Dialog {open} {onClose} z={75} panelClass="w-full max-w-4xl px-4">
  <div
    class="flex h-[78vh] w-full flex-col overflow-hidden rounded-lg border border-zinc-700 bg-zinc-900 shadow-2xl"
  >
    <div
      class="flex items-center justify-between gap-2 border-b border-zinc-800 px-4 py-2.5"
    >
      <div class="flex min-w-0 items-center gap-2">
        <ScrollTextIcon size="16" class="shrink-0 text-emerald-400" />
        <h3 class="truncate text-sm font-medium text-zinc-100">
          {t($lang, "file.tailTitle")}
        </h3>
        <span class="truncate font-mono text-xs text-zinc-400" title={filePath}>
          {filePath}
        </span>
      </div>
      <button
        type="button"
        class="rounded p-1 text-zinc-400 hover:bg-zinc-700 hover:text-zinc-100"
        onclick={onClose}
        title={t($lang, "common.close")}
      >
        <XIcon size="15" />
      </button>
    </div>

    <div
      class="flex flex-wrap items-center gap-2 border-b border-zinc-800 bg-zinc-950/60 px-4 py-2 text-xs"
    >
      <select
        class="rounded border border-zinc-700 bg-zinc-900 px-2 py-1 text-xs text-zinc-200 outline-none"
        bind:value={maxBytes}
        onchange={() => onRequest(maxBytes)}
      >
        {#each BYTE_OPTIONS as opt}
          <option value={opt.bytes}>{opt.label}</option>
        {/each}
      </select>

      <button
        type="button"
        class="inline-flex items-center gap-1 rounded border border-zinc-700 bg-zinc-800 px-2.5 py-1 text-zinc-200 hover:bg-zinc-700"
        onclick={() => onRequest(maxBytes)}
        disabled={loading}
      >
        <RefreshCwIcon size="12" class={loading ? "animate-spin" : ""} />
        <span>{t($lang, "file.tailRefresh")}</span>
      </button>

      <button
        type="button"
        class="inline-flex items-center gap-1 rounded border px-2.5 py-1 transition-colors {autoFollow
          ? 'border-emerald-600/60 bg-emerald-950/50 text-emerald-300'
          : 'border-zinc-700 bg-zinc-800 text-zinc-300 hover:bg-zinc-700'}"
        onclick={() => (autoFollow = !autoFollow)}
      >
        {#if autoFollow}
          <PauseIcon size="12" />
        {:else}
          <PlayIcon size="12" />
        {/if}
        <span>{t($lang, "file.tailAuto")}</span>
      </button>

      <div
        class="flex min-w-[160px] flex-1 items-center gap-1 rounded border bg-zinc-900 px-2 py-0.5 {compiledFilter.invalid
          ? 'border-red-500/70'
          : 'border-zinc-700'}"
      >
        <input
          type="text"
          bind:value={filterQuery}
          placeholder={t($lang, "file.tailFilterPh")}
          class="min-w-0 flex-1 bg-transparent text-xs text-zinc-200 outline-none placeholder:text-zinc-600"
        />
        <button
          type="button"
          class="rounded px-1 font-mono text-[11px] {regexMode
            ? 'bg-indigo-600 text-white'
            : 'text-zinc-500 hover:text-zinc-200'}"
          onclick={() => (regexMode = !regexMode)}
          title={t($lang, "file.searchRegex")}
        >
          .*
        </button>
      </div>

      <button
        type="button"
        class="inline-flex items-center gap-1 rounded border border-zinc-700 bg-zinc-800 px-2 py-1 text-zinc-300 hover:bg-zinc-700"
        onclick={copyContent}
        title={t($lang, "common.copy")}
      >
        <CopyIcon size="12" />
      </button>
    </div>

    <pre
      bind:this={preEl}
      class="slim-scroll min-h-0 flex-1 select-text overflow-auto bg-zinc-950 p-3 font-mono text-xs leading-5 text-zinc-200">{filteredLines.join(
        "\n",
      )}</pre>

    <div
      class="flex items-center justify-between border-t border-zinc-800 px-4 py-1.5 text-[11px] text-zinc-500"
    >
      <span>
        {t($lang, "file.tailMeta", {
          size: formatSize(fileSize),
          lines: filteredLines.length,
        })}
        {#if truncated}
          · {t($lang, "file.tailTruncated")}
        {/if}
      </span>
      {#if loading}
        <span class="text-indigo-400">{t($lang, "common.loading")}</span>
      {/if}
    </div>
  </div>
</Dialog>
