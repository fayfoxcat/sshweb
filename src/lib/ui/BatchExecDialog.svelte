<!-- @component Batch command execution modal (`POST /api/ops/batch-exec`).
     Runs one shell command concurrently across selected servers (and/or local)
     and aggregates per-host stdout/stderr, exit code, and latency. -->
<script lang="ts">
  import {
    CopyIcon,
    DownloadIcon,
    PlayIcon,
    RefreshCwIcon,
    TerminalIcon,
    XIcon,
  } from "$lib/icons";

  import { copyText } from "$lib/clipboard";
  import { servers } from "$lib/connections";
  import { lang, t } from "$lib/i18n";
  import { runBatchExec, type BatchExecItem } from "$lib/ops";
  import { makeToast, toastError } from "$lib/toast";
  import Dialog from "./Dialog.svelte";

  interface Props {
    open: boolean;
    onClose: () => void;
  }

  let { open, onClose }: Props = $props();

  let selectedIds = $state<Set<string>>(new Set());
  let command = $state("");
  let timeoutSecs = $state(20);
  let running = $state(false);
  let results = $state<BatchExecItem[]>([]);

  let groups = $derived(
    [
      ...new Set(
        $servers.servers.map((s) => s.group.trim()).filter((g) => g.length > 0),
      ),
    ].sort(),
  );

  function toggleTarget(id: string) {
    const next = new Set(selectedIds);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    selectedIds = next;
  }

  function selectAll() {
    selectedIds = new Set(["local", ...$servers.servers.map((s) => s.id)]);
  }

  function selectNone() {
    selectedIds = new Set();
  }

  function selectGroup(group: string) {
    selectedIds = new Set(
      $servers.servers.filter((s) => s.group.trim() === group).map((s) => s.id),
    );
  }

  async function execute() {
    const cmd = command.trim();
    if (!cmd) {
      makeToast({ kind: "error", message: t($lang, "ops.batchEmptyCmd") });
      return;
    }
    const targets = [...selectedIds];
    if (targets.length === 0) {
      makeToast({ kind: "error", message: t($lang, "ops.batchNoTarget") });
      return;
    }
    running = true;
    try {
      results = await runBatchExec(targets, cmd, timeoutSecs);
    } catch (err) {
      toastError(err);
    } finally {
      running = false;
    }
  }

  function formatReport(): string {
    return results
      .map((r) => {
        const head = `=== ${r.name} [${r.ok ? "OK" : "FAIL"} | code=${r.exitCode ?? "-"} | ${r.durationMs}ms] ===`;
        const parts = [head];
        if (r.error) parts.push(`ERROR: ${r.error}`);
        if (r.stdout) parts.push(r.stdout.trimEnd());
        if (r.stderr) parts.push(`--- stderr ---\n${r.stderr.trimEnd()}`);
        return parts.join("\n");
      })
      .join("\n\n");
  }

  async function copyReport() {
    if (results.length === 0) return;
    const ok = await copyText(formatReport());
    makeToast({
      kind: ok ? "success" : "error",
      message: ok ? t($lang, "common.copied") : t($lang, "file.toastCopyFail"),
    });
  }

  function downloadReport() {
    if (results.length === 0) return;
    const blob = new Blob([formatReport()], {
      type: "text/plain;charset=utf-8",
    });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `sshweb-batch-${Date.now()}.txt`;
    document.body.appendChild(a);
    a.click();
    a.remove();
    URL.revokeObjectURL(url);
  }
</script>

<Dialog {open} {onClose} z={75} panelClass="w-full max-w-4xl px-4">
  <div
    class="flex h-[82vh] w-full flex-col overflow-hidden rounded-lg border border-zinc-700 bg-zinc-900 shadow-2xl"
  >
    <div
      class="flex items-center justify-between gap-2 border-b border-zinc-800 px-4 py-2.5"
    >
      <div class="flex items-center gap-2">
        <TerminalIcon size="16" class="text-indigo-400" />
        <h3 class="text-sm font-medium text-zinc-100">
          {t($lang, "ops.batchTitle")}
        </h3>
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

    <!-- Target selector -->
    <div class="border-b border-zinc-800 bg-zinc-950/60 px-4 py-2.5 text-xs">
      <div class="mb-2 flex flex-wrap items-center gap-1.5">
        <span class="text-zinc-400">{t($lang, "ops.batchTargets")}</span>
        <button
          type="button"
          class="rounded bg-zinc-800 px-2 py-0.5 text-zinc-300 hover:bg-zinc-700"
          onclick={selectAll}
        >
          {t($lang, "ops.selectAll")}
        </button>
        <button
          type="button"
          class="rounded bg-zinc-800 px-2 py-0.5 text-zinc-300 hover:bg-zinc-700"
          onclick={selectNone}
        >
          {t($lang, "ops.selectNone")}
        </button>
        {#each groups as g}
          <button
            type="button"
            class="rounded bg-indigo-950/70 px-2 py-0.5 text-indigo-300 hover:bg-indigo-900/70"
            onclick={() => selectGroup(g)}
          >
            {g}
          </button>
        {/each}
        <span class="ml-auto text-zinc-500">
          {t($lang, "ops.selectedCount", { n: selectedIds.size })}
        </span>
      </div>

      <div class="slim-scroll flex max-h-24 flex-wrap gap-1.5 overflow-y-auto">
        <label
          class="inline-flex cursor-pointer items-center gap-1.5 rounded border px-2 py-1 transition-colors {selectedIds.has(
            'local',
          )
            ? 'border-emerald-600/70 bg-emerald-950/40 text-emerald-200'
            : 'border-zinc-800 bg-zinc-900 text-zinc-400 hover:border-zinc-700'}"
        >
          <input
            type="checkbox"
            class="h-3 w-3 accent-indigo-500"
            checked={selectedIds.has("local")}
            onchange={() => toggleTarget("local")}
          />
          <span>{$servers.local.name.trim() || t($lang, "servers.local")}</span>
        </label>
        {#each $servers.servers as s (s.id)}
          <label
            class="inline-flex cursor-pointer items-center gap-1.5 rounded border px-2 py-1 transition-colors {selectedIds.has(
              s.id,
            )
              ? 'border-indigo-500/70 bg-indigo-950/50 text-zinc-100'
              : 'border-zinc-800 bg-zinc-900 text-zinc-400 hover:border-zinc-700'}"
          >
            <input
              type="checkbox"
              class="h-3 w-3 accent-indigo-500"
              checked={selectedIds.has(s.id)}
              onchange={() => toggleTarget(s.id)}
            />
            <span class="max-w-[140px] truncate">{s.name}</span>
            {#if s.env === "prod"}
              <span
                class="rounded bg-red-900/60 px-1 text-[9px] font-semibold uppercase text-red-300"
              >
                PROD
              </span>
            {/if}
          </label>
        {/each}
      </div>

      <!-- Command bar -->
      <div class="mt-2.5 flex items-center gap-2">
        <input
          type="text"
          bind:value={command}
          placeholder={t($lang, "ops.batchCmdPh")}
          class="min-w-0 flex-1 rounded border border-zinc-700 bg-zinc-900 px-2.5 py-1.5 font-mono text-xs text-zinc-100 outline-none focus:border-indigo-500"
          onkeydown={(e) => {
            if (e.key === "Enter" && !running) {
              e.preventDefault();
              void execute();
            }
          }}
        />
        <select
          class="rounded border border-zinc-700 bg-zinc-900 px-2 py-1.5 text-xs text-zinc-200 outline-none"
          bind:value={timeoutSecs}
        >
          <option value={10}>10s</option>
          <option value={20}>20s</option>
          <option value={40}>40s</option>
          <option value={60}>60s</option>
        </select>
        <button
          type="button"
          disabled={running || selectedIds.size === 0 || !command.trim()}
          class="inline-flex items-center gap-1.5 rounded bg-indigo-600 px-3 py-1.5 text-xs font-medium text-white hover:bg-indigo-500 disabled:opacity-40"
          onclick={execute}
        >
          {#if running}
            <RefreshCwIcon size="12" class="animate-spin" />
          {:else}
            <PlayIcon size="12" />
          {/if}
          <span>{t($lang, "ops.batchRun")}</span>
        </button>
      </div>
    </div>

    <!-- Results -->
    <div class="slim-scroll min-h-0 flex-1 space-y-2 overflow-y-auto p-4">
      {#if running}
        <div
          class="flex items-center justify-center gap-2 py-12 text-xs text-zinc-400"
        >
          <RefreshCwIcon size="14" class="animate-spin" />
          <span>{t($lang, "ops.batchRunning")}</span>
        </div>
      {:else if results.length === 0}
        <div class="py-12 text-center text-xs text-zinc-500">
          {t($lang, "ops.batchHint")}
        </div>
      {:else}
        {#each results as item (item.id)}
          <div
            class="overflow-hidden rounded-md border border-zinc-800 bg-zinc-950"
          >
            <div
              class="flex items-center justify-between gap-2 border-b border-zinc-800/80 bg-zinc-900/70 px-3 py-1.5 text-xs"
            >
              <div class="flex items-center gap-2">
                <span
                  class="h-2 w-2 rounded-full {item.ok
                    ? 'bg-emerald-400'
                    : 'bg-red-400'}"
                ></span>
                <span class="font-medium text-zinc-200">{item.name}</span>
              </div>
              <div
                class="flex items-center gap-2 font-mono text-[11px] text-zinc-400"
              >
                {#if item.exitCode !== null}
                  <span
                    class={item.exitCode === 0
                      ? "text-emerald-400"
                      : "text-red-400"}
                  >
                    exit {item.exitCode}
                  </span>
                {/if}
                <span>{item.durationMs}ms</span>
                {#if item.truncated}
                  <span class="text-amber-400">{t($lang, "ops.truncated")}</span
                  >
                {/if}
              </div>
            </div>
            {#if item.error}
              <p class="px-3 py-2 font-mono text-xs text-red-400">
                {item.error}
              </p>
            {/if}
            {#if item.stdout}
              <pre
                class="slim-scroll max-h-48 select-text overflow-auto whitespace-pre-wrap break-all px-3 py-2 font-mono text-xs leading-5 text-zinc-200">{item.stdout}</pre>
            {/if}
            {#if item.stderr}
              <pre
                class="slim-scroll max-h-36 select-text overflow-auto whitespace-pre-wrap break-all border-t border-zinc-800/60 bg-red-950/20 px-3 py-2 font-mono text-xs leading-5 text-red-300">{item.stderr}</pre>
            {/if}
            {#if !item.error && !item.stdout && !item.stderr}
              <p class="px-3 py-1.5 text-[11px] text-zinc-600">
                {t($lang, "ops.batchNoOutput")}
              </p>
            {/if}
          </div>
        {/each}
      {/if}
    </div>

    <div
      class="flex items-center justify-between border-t border-zinc-800 px-4 py-2 text-xs text-zinc-400"
    >
      <span>
        {#if results.length > 0}
          {t($lang, "ops.batchSummary", {
            ok: results.filter((r) => r.ok).length,
            total: results.length,
          })}
        {/if}
      </span>
      <div class="flex items-center gap-2">
        <button
          type="button"
          disabled={results.length === 0}
          class="inline-flex items-center gap-1 rounded border border-zinc-700 bg-zinc-800 px-2.5 py-1 text-zinc-200 hover:bg-zinc-700 disabled:opacity-40"
          onclick={copyReport}
        >
          <CopyIcon size="12" />
          <span>{t($lang, "common.copy")}</span>
        </button>
        <button
          type="button"
          disabled={results.length === 0}
          class="inline-flex items-center gap-1 rounded border border-zinc-700 bg-zinc-800 px-2.5 py-1 text-zinc-200 hover:bg-zinc-700 disabled:opacity-40"
          onclick={downloadReport}
        >
          <DownloadIcon size="12" />
          <span>{t($lang, "ops.exportTxt")}</span>
        </button>
      </div>
    </div>
  </div>
</Dialog>
