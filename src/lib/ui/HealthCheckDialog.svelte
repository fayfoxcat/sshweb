<!-- @component One-click batch server health check modal (`POST /api/ops/health-check`).
     Concurrently probes local + all configured SSH hosts for reachability,
     latency, memory, root disk usage, load average, and uptime. -->
<script lang="ts">
  import { ActivityIcon, RefreshCwIcon, XIcon } from "$lib/icons";

  import { lang, t } from "$lib/i18n";
  import { runHealthCheck, type HealthCheckItem } from "$lib/ops";
  import { toastError } from "$lib/toast";
  import Dialog from "./Dialog.svelte";

  interface Props {
    open: boolean;
    onClose: () => void;
  }

  let { open, onClose }: Props = $props();

  let loading = $state(false);
  let items = $state<HealthCheckItem[]>([]);
  let ranOnce = false;

  async function probe() {
    loading = true;
    try {
      items = await runHealthCheck([]);
    } catch (err) {
      toastError(err);
    } finally {
      loading = false;
    }
  }

  $effect(() => {
    if (open && !ranOnce) {
      ranOnce = true;
      void probe();
    } else if (!open) {
      ranOnce = false;
    }
  });

  function pctColor(val: number | null): string {
    if (val === null) return "text-zinc-500";
    if (val >= 90) return "text-red-400 font-semibold";
    if (val >= 75) return "text-amber-300";
    return "text-zinc-200";
  }

  function fmtPct(val: number | null): string {
    return val === null ? "-" : `${val.toFixed(0)}%`;
  }
</script>

<Dialog {open} {onClose} z={75} panelClass="w-full max-w-4xl px-4">
  <div
    class="flex max-h-[80vh] w-full flex-col overflow-hidden rounded-lg border border-zinc-700 bg-zinc-900 shadow-2xl"
  >
    <div
      class="flex items-center justify-between gap-2 border-b border-zinc-800 px-4 py-2.5"
    >
      <div class="flex items-center gap-2">
        <ActivityIcon size="16" class="text-emerald-400" />
        <h3 class="text-sm font-medium text-zinc-100">
          {t($lang, "ops.healthTitle")}
        </h3>
        {#if items.length > 0 && !loading}
          <span
            class="rounded bg-zinc-800 px-2 py-0.5 text-[11px] text-zinc-300"
          >
            {t($lang, "ops.healthSummary", {
              ok: items.filter((i) => i.ok).length,
              total: items.length,
            })}
          </span>
        {/if}
      </div>
      <div class="flex items-center gap-1.5">
        <button
          type="button"
          disabled={loading}
          class="btn-secondary-sm"
          onclick={probe}
        >
          <RefreshCwIcon size="12" class={loading ? "animate-spin" : ""} />
          <span>{t($lang, "ops.healthRefresh")}</span>
        </button>
        <button
          type="button"
          class="icon-btn"
          onclick={onClose}
          title={t($lang, "common.close")}
        >
          <XIcon size="16" />
        </button>
      </div>
    </div>

    <div class="slim-scroll min-h-0 flex-1 overflow-auto">
      {#if loading && items.length === 0}
        <div
          class="flex items-center justify-center gap-2 py-12 text-xs text-zinc-400"
        >
          <RefreshCwIcon size="14" class="animate-spin" />
          <span>{t($lang, "ops.healthProbing")}</span>
        </div>
      {:else}
        <table
          class="w-full min-w-[740px] table-fixed border-collapse text-left text-xs"
        >
          <colgroup>
            <col class="w-[23%]" />
            <col class="w-[10%]" />
            <col class="w-[10%]" />
            <col class="w-[8%]" />
            <col class="w-[8%]" />
            <col class="w-[15%]" />
            <col class="w-[26%]" />
          </colgroup>
          <thead
            class="sticky top-0 z-10 border-b border-zinc-800 bg-zinc-950 text-[11px] text-zinc-400"
          >
            <tr>
              <th class="whitespace-nowrap px-3 py-2 font-medium">
                {t($lang, "ops.colHost")}
              </th>
              <th class="whitespace-nowrap px-3 py-2 font-medium">
                {t($lang, "ops.colStatus")}
              </th>
              <th class="whitespace-nowrap px-3 py-2 text-right font-medium">
                {t($lang, "ops.colLatency")}
              </th>
              <th class="whitespace-nowrap px-3 py-2 text-right font-medium">
                {t($lang, "ops.colMem")}
              </th>
              <th class="whitespace-nowrap px-3 py-2 text-right font-medium">
                {t($lang, "ops.colDisk")}
              </th>
              <th class="whitespace-nowrap px-3 py-2 font-medium">
                {t($lang, "ops.colLoad")}
              </th>
              <th class="whitespace-nowrap px-3 py-2 font-medium">
                {t($lang, "ops.colUptime")}
              </th>
            </tr>
          </thead>
          <tbody class="divide-y divide-zinc-800/70">
            {#each items as item (item.id)}
              <tr class="hover:bg-zinc-800/40">
                <td class="px-3 py-2">
                  <div
                    class="truncate font-medium text-zinc-200"
                    title={item.name}
                  >
                    {item.name}
                  </div>
                  <div
                    class="truncate font-mono text-[11px] text-zinc-500"
                    title={item.target}
                  >
                    {item.target}
                  </div>
                </td>
                <td class="whitespace-nowrap px-3 py-2">
                  {#if item.ok}
                    <span
                      class="inline-flex items-center gap-1 rounded bg-emerald-950/60 px-1.5 py-0.5 text-[11px] text-emerald-300"
                    >
                      <span class="h-1.5 w-1.5 rounded-full bg-emerald-400"
                      ></span>
                      {t($lang, "ops.statusOk")}
                    </span>
                  {:else}
                    <span
                      class="inline-flex items-center gap-1 rounded bg-red-950/60 px-1.5 py-0.5 text-[11px] text-red-300"
                      title={item.error}
                    >
                      <span class="h-1.5 w-1.5 rounded-full bg-red-400"></span>
                      {t($lang, "ops.statusFail")}
                    </span>
                  {/if}
                </td>
                <td
                  class="whitespace-nowrap px-3 py-2 text-right font-mono tabular-nums text-zinc-300"
                >
                  {item.latencyMs}ms
                </td>
                <td
                  class="whitespace-nowrap px-3 py-2 text-right font-mono tabular-nums {pctColor(
                    item.memory,
                  )}"
                >
                  {fmtPct(item.memory)}
                </td>
                <td
                  class="whitespace-nowrap px-3 py-2 text-right font-mono tabular-nums {pctColor(
                    item.disk,
                  )}"
                >
                  {fmtPct(item.disk)}
                </td>
                <td
                  class="truncate whitespace-nowrap px-3 py-2 font-mono text-[11px] text-zinc-300"
                  title={item.load || undefined}
                >
                  {item.load || "-"}
                </td>
                <td class="px-3 py-2 font-mono text-[11px] text-zinc-400">
                  {#if item.ok}
                    <div class="truncate" title={item.uptime || undefined}>
                      {item.uptime || "-"}
                    </div>
                  {:else}
                    <div
                      class="truncate text-red-400"
                      title={item.error || undefined}
                    >
                      {item.error || "-"}
                    </div>
                  {/if}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      {/if}
    </div>
  </div>
</Dialog>
