<!-- @component Recursive server-side SFTP Find/Grep modal (`sftpSearch`).
     Searches filenames or file contents under the current directory and lets
     the user click a hit to open it in the editor (jumping directly to line). -->
<script lang="ts">
  import { FileSearchIcon, RefreshCwIcon, SearchIcon, XIcon } from "$lib/icons";

  import { lang, t } from "$lib/i18n";
  import type { WsSftpSearchHit } from "$lib/protocol";
  import Dialog from "./Dialog.svelte";

  interface Props {
    open: boolean;
    rootPath: string;
    loading: boolean;
    hits: WsSftpSearchHit[];
    truncated: boolean;
    onSearch: (
      root: string,
      query: string,
      contentMode: boolean,
      regexMode: boolean,
    ) => void;
    onOpenHit: (path: string, line: number) => void;
    onClose: () => void;
  }

  let {
    open,
    rootPath,
    loading,
    hits,
    truncated,
    onSearch,
    onOpenHit,
    onClose,
  }: Props = $props();

  let query = $state("");
  let contentMode = $state(true);
  let regexMode = $state(false);
  let searchedOnce = $state(false);

  $effect(() => {
    if (!open) {
      searchedOnce = false;
    }
  });

  function submit(event?: SubmitEvent) {
    event?.preventDefault();
    const q = query.trim();
    if (!q) return;
    searchedOnce = true;
    onSearch(rootPath, q, contentMode, regexMode);
  }
</script>

<Dialog {open} {onClose} z={75} panelClass="w-full max-w-3xl px-4">
  <div
    class="flex h-[74vh] w-full flex-col overflow-hidden rounded-lg border border-zinc-700 bg-zinc-900 shadow-2xl"
  >
    <div
      class="flex items-center justify-between gap-2 border-b border-zinc-800 px-4 py-2.5"
    >
      <div class="flex min-w-0 items-center gap-2">
        <FileSearchIcon size="16" class="shrink-0 text-indigo-400" />
        <h3 class="text-sm font-medium text-zinc-100">
          {t($lang, "file.grepTitle")}
        </h3>
        <span class="truncate font-mono text-xs text-zinc-400" title={rootPath}>
          {rootPath}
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

    <form
      class="flex flex-wrap items-center gap-2 border-b border-zinc-800 bg-zinc-950/60 px-4 py-2.5 text-xs"
      onsubmit={submit}
    >
      <div
        class="flex min-w-[200px] flex-1 items-center gap-1.5 rounded border border-zinc-700 bg-zinc-900 px-2.5 py-1.5"
      >
        <SearchIcon size="13" class="shrink-0 text-zinc-500" />
        <input
          type="text"
          bind:value={query}
          placeholder={contentMode
            ? t($lang, "file.grepContentPh")
            : t($lang, "file.grepNamePh")}
          class="min-w-0 flex-1 bg-transparent text-xs text-zinc-100 outline-none placeholder:text-zinc-600"
        />
      </div>

      <div
        class="inline-flex overflow-hidden rounded border border-zinc-700 bg-zinc-900 text-xs"
      >
        <button
          type="button"
          class="px-2.5 py-1.5 transition-colors {contentMode
            ? 'bg-indigo-600 text-white'
            : 'text-zinc-400 hover:text-zinc-200'}"
          onclick={() => (contentMode = true)}
        >
          {t($lang, "file.grepModeContent")}
        </button>
        <button
          type="button"
          class="px-2.5 py-1.5 transition-colors {!contentMode
            ? 'bg-indigo-600 text-white'
            : 'text-zinc-400 hover:text-zinc-200'}"
          onclick={() => (contentMode = false)}
        >
          {t($lang, "file.grepModeName")}
        </button>
      </div>

      <button
        type="button"
        class="rounded border px-2 py-1.5 font-mono text-xs transition-colors {regexMode
          ? 'border-indigo-500 bg-indigo-600 text-white'
          : 'border-zinc-700 bg-zinc-900 text-zinc-400 hover:text-zinc-200'}"
        onclick={() => (regexMode = !regexMode)}
        title={t($lang, "file.searchRegex")}
      >
        .*
      </button>

      <button
        type="submit"
        disabled={loading || !query.trim()}
        class="inline-flex items-center gap-1.5 rounded bg-indigo-600 px-3 py-1.5 text-xs font-medium text-white hover:bg-indigo-500 disabled:opacity-40"
      >
        {#if loading}
          <RefreshCwIcon size="12" class="animate-spin" />
        {/if}
        <span>{t($lang, "file.grepRun")}</span>
      </button>
    </form>

    <div
      class="slim-scroll min-h-0 flex-1 overflow-y-auto divide-y divide-zinc-800/70"
    >
      {#if loading}
        <div
          class="flex items-center justify-center gap-2 py-10 text-xs text-zinc-400"
        >
          <RefreshCwIcon size="14" class="animate-spin" />
          <span>{t($lang, "file.grepSearching")}</span>
        </div>
      {:else if hits.length === 0}
        <div class="py-10 text-center text-xs text-zinc-500">
          {searchedOnce
            ? t($lang, "file.grepEmpty")
            : t($lang, "file.grepHint")}
        </div>
      {:else}
        {#each hits as hit}
          <button
            type="button"
            class="flex w-full flex-col gap-0.5 px-4 py-2 text-left transition-colors hover:bg-zinc-800/80"
            onclick={() => {
              onOpenHit(hit.path, hit.line);
              onClose();
            }}
          >
            <div class="flex items-center gap-2 font-mono text-xs">
              <span class="truncate text-indigo-300">{hit.path}</span>
              {#if hit.line > 0}
                <span
                  class="shrink-0 rounded bg-zinc-800 px-1.5 py-0.5 text-[10px] text-amber-300"
                >
                  :{hit.line}
                </span>
              {/if}
            </div>
            {#if hit.text}
              <div class="truncate font-mono text-[11px] text-zinc-400">
                {hit.text}
              </div>
            {/if}
          </button>
        {/each}
      {/if}
    </div>

    <div
      class="flex items-center justify-between border-t border-zinc-800 px-4 py-1.5 text-[11px] text-zinc-500"
    >
      <span>{t($lang, "file.grepCount", { n: hits.length })}</span>
      {#if truncated}
        <span class="text-amber-400">{t($lang, "file.grepTruncated")}</span>
      {/if}
    </div>
  </div>
</Dialog>
