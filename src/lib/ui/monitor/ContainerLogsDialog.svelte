<script lang="ts">
  import {
    CopyIcon,
    Maximize2Icon,
    Minimize2Icon,
    RefreshCwIcon,
    ScrollTextIcon,
    SearchIcon,
    XIcon,
  } from "$lib/icons";
  import { copyText } from "$lib/clipboard";
  import { lang, t } from "$lib/i18n";
  import { fetchContainerLogs } from "$lib/ops";
  import { navProgress } from "$lib/progress";
  import { makeToast } from "$lib/toast";
  import CodeEditor from "../CodeEditor.svelte";

  interface Props {
    open: boolean;
    sessionName?: string;
    activeId?: number;
    runtime: string;
    containerId: string;
    containerName: string;
    onClose: () => void;
  }

  let {
    open,
    sessionName = "",
    activeId = -1,
    runtime,
    containerId,
    containerName,
    onClose,
  }: Props = $props();

  let editor = $state<CodeEditor>();
  let lines = $state(300);
  let loading = $state(false);
  let error = $state("");
  let rawLogs = $state("");
  let maximized = $state(false);
  let searchOpen = $state(false);

  async function loadLogs() {
    if (!open || !runtime || !containerId) return;
    loading = true;
    error = "";
    const done = navProgress.start();
    try {
      const res = await fetchContainerLogs({
        session: sessionName || undefined,
        sid: activeId >= 0 ? activeId : undefined,
        runtime,
        containerId,
        lines,
      });
      rawLogs = res.logs || "";
      editor?.setTailDoc(rawLogs, true, true);
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      loading = false;
      done();
    }
  }

  $effect(() => {
    if (open && containerId) {
      void loadLogs();
    }
  });

  async function copyLogs() {
    if (!rawLogs) return;
    try {
      await copyText(rawLogs);
      makeToast({ kind: "info", message: t($lang, "common.copied") });
    } catch {
      // ignore clipboard errors
    }
  }
</script>

{#if open}
  <div
    class="fixed inset-0 z-[92] flex items-center justify-center bg-black/55 backdrop-blur-[1px]"
    style:padding={maximized ? "0px" : "24px"}
  >
    <div
      class="relative flex flex-col overflow-hidden border bg-[#111] text-zinc-200 shadow-2xl {maximized
        ? 'h-full w-full rounded-none border-zinc-800'
        : 'h-[80vh] w-[82vw] max-w-6xl rounded-lg border-zinc-700'}"
    >
      <!-- Editor-style title bar -->
      <div
        class="flex items-center gap-2 border-b border-zinc-800 bg-zinc-900 px-3 py-1.5"
        ondblclick={() => (maximized = !maximized)}
        role="presentation"
      >
        <button
          type="button"
          class="icon-btn"
          onclick={onClose}
          title={t($lang, "common.close")}
        >
          <XIcon size="16" />
        </button>
        <ScrollTextIcon size="15" class="shrink-0 text-sky-400" />
        <span class="truncate text-sm font-medium text-zinc-100">
          {t($lang, "monitor.ctrLogsTitle")} · {containerName}
        </span>
        <span
          class="shrink-0 rounded bg-zinc-800 px-1.5 py-0.5 font-mono text-[10px] text-zinc-400"
        >
          {containerId}
        </span>
        <div class="flex-1"></div>

        <select
          class="rounded border border-zinc-700 bg-zinc-950 px-2 py-1 text-xs text-zinc-200 outline-none"
          bind:value={lines}
          onchange={() => void loadLogs()}
        >
          <option value={100}>100 行</option>
          <option value={300}>300 行</option>
          <option value={500}>500 行</option>
          <option value={1000}>1000 行</option>
        </select>

        <button
          type="button"
          class="icon-btn"
          onclick={() => void loadLogs()}
          disabled={loading}
          title={t($lang, "file.tailRefresh")}
        >
          <RefreshCwIcon size="15" class={loading ? "animate-spin" : ""} />
        </button>
        <button
          type="button"
          class="icon-btn"
          class:bg-zinc-700={searchOpen}
          class:text-zinc-100={searchOpen}
          onclick={() => editor?.toggleSearch()}
          title={t($lang, "editor.search")}
        >
          <SearchIcon size="15" />
        </button>
        <button
          type="button"
          class="icon-btn"
          onclick={() => void copyLogs()}
          disabled={!rawLogs}
          title={t($lang, "common.copy")}
        >
          <CopyIcon size="15" />
        </button>
      </div>

      {#if error}
        <div
          class="border-b border-red-900/60 bg-red-950/50 px-3 py-1.5 font-mono text-xs text-red-300"
        >
          {error}
        </div>
      {/if}

      <!-- Reused CodeEditor with syntax highlighting disabled (`light={true}`) & read-only -->
      <div class="min-h-0 flex-1 overflow-hidden">
        <CodeEditor
          bind:this={editor}
          filePath={`${containerName}.log`}
          light={true}
          readOnly={true}
          onSearchOpenChange={(v) => (searchOpen = v)}
        />
      </div>

      <!-- Status bar with bottom-right maximize button -->
      <div
        class="flex items-center gap-3 border-t border-zinc-800 bg-zinc-900 py-1 pl-3 pr-2 text-xs text-zinc-400"
      >
        <span class="font-mono text-[11px] uppercase text-sky-400"
          >{runtime}</span
        >
        {#if loading}
          <span class="inline-flex items-center gap-1 text-indigo-300">
            <RefreshCwIcon size="11" class="animate-spin" />
            {t($lang, "common.loading")}
          </span>
        {:else}
          <span class="tabular-nums"
            >{rawLogs ? rawLogs.split(/\r?\n/).length : 0} 行 · 只读无高亮</span
          >
        {/if}
        <div class="flex-1"></div>
        <button
          type="button"
          class="inline-flex h-5 w-5 shrink-0 items-center justify-center rounded text-zinc-400 transition-colors hover:bg-zinc-800 hover:text-zinc-100"
          class:text-indigo-300={maximized}
          onclick={() => (maximized = !maximized)}
          title={maximized
            ? t($lang, "editor.restore")
            : t($lang, "editor.maximize")}
        >
          {#if maximized}
            <Minimize2Icon size="13" />
          {:else}
            <Maximize2Icon size="13" />
          {/if}
        </button>
      </div>
    </div>
  </div>
{/if}
