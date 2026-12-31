<script lang="ts">
  import { RefreshCwIcon, SearchIcon, XIcon } from "$lib/icons";
  import { lang, t } from "$lib/i18n";

  export interface ConnRow {
    key: string;
    proto: string;
    direction: "inbound" | "outbound" | "listen";
    remoteAddr: string;
    remotePort: number;
    localPort: number;
    program: string;
    pid: number;
    exePath: string;
    seenAt: number;
  }

  interface Props {
    ipFilter: string;
    portFilter: string;
    dirFilter: "all" | "inbound" | "outbound" | "listen";
    loading: boolean;
    error: string;
    totalCount: number;
    filteredCount: number;
    visibleConnections: ConnRow[];
    connDirBadge: (dir: "inbound" | "outbound" | "listen") => {
      label: string;
      cls: string;
    };
    formatEpochTime: (sec: number) => string;
    copyCell: (text: string) => Promise<void>;
    onLoadMore: () => void;
  }

  let {
    ipFilter = $bindable(""),
    portFilter = $bindable(""),
    dirFilter = $bindable("all"),
    loading,
    error,
    totalCount,
    filteredCount,
    visibleConnections,
    connDirBadge,
    formatEpochTime,
    copyCell,
    onLoadMore,
  }: Props = $props();
</script>

<div class="mb-3 flex flex-wrap items-center gap-2 text-xs">
  <div
    class="flex h-8 min-w-[160px] flex-1 items-center gap-1.5 rounded-md border border-zinc-700 bg-zinc-950 px-2.5 focus-within:border-indigo-500/70"
  >
    <SearchIcon size="13" class="shrink-0 text-zinc-500" />
    <input
      type="text"
      bind:value={ipFilter}
      placeholder={t($lang, "monitor.connIpPh")}
      class="min-w-0 flex-1 bg-transparent text-xs text-zinc-100 outline-none placeholder:text-zinc-600"
    />
    {#if ipFilter}
      <button
        type="button"
        class="text-zinc-500 hover:text-zinc-200"
        onclick={() => (ipFilter = "")}
      >
        <XIcon size="12" />
      </button>
    {/if}
  </div>
  <div
    class="flex h-8 w-36 items-center gap-1.5 rounded-md border border-zinc-700 bg-zinc-950 px-2.5 focus-within:border-indigo-500/70"
  >
    <input
      type="text"
      bind:value={portFilter}
      placeholder={t($lang, "monitor.connPortPh")}
      class="min-w-0 flex-1 bg-transparent font-mono text-xs text-zinc-100 outline-none placeholder:text-zinc-600"
    />
    {#if portFilter}
      <button
        type="button"
        class="text-zinc-500 hover:text-zinc-200"
        onclick={() => (portFilter = "")}
      >
        <XIcon size="12" />
      </button>
    {/if}
  </div>
  <div class="tab-strip">
    {#each [{ id: "all", label: t($lang, "monitor.connAll") }, { id: "inbound", label: t($lang, "monitor.connInbound") }, { id: "outbound", label: t($lang, "monitor.connOutbound") }, { id: "listen", label: t($lang, "monitor.connListen") }] as opt}
      <button
        type="button"
        class="tab-btn {dirFilter === opt.id ? 'tab-btn-active' : ''}"
        onclick={() =>
          (dirFilter = opt.id as "all" | "inbound" | "outbound" | "listen")}
      >
        {opt.label}
      </button>
    {/each}
  </div>
</div>

{#if error}
  <p
    class="mb-3 rounded border border-red-900/60 bg-red-950/40 px-3 py-2 text-xs text-red-300"
  >
    {error}
  </p>
{/if}

{#if loading && totalCount === 0}
  <div
    class="flex items-center justify-center gap-2 py-12 text-xs text-zinc-400"
  >
    <RefreshCwIcon size="14" class="animate-spin" />
    <span>{t($lang, "common.loading")}</span>
  </div>
{:else if filteredCount === 0}
  <div class="py-10 text-center text-xs text-zinc-500">
    {t($lang, "monitor.connEmpty")}
  </div>
{:else}
  <div class="overflow-x-auto rounded-md border border-zinc-800 bg-zinc-950/60">
    <table
      class="w-full min-w-[820px] table-fixed border-collapse text-left text-xs"
    >
      <colgroup>
        <col class="w-[7%]" />
        <col class="w-[6%]" />
        <col class="w-[11%]" />
        <col class="w-[8%]" />
        <col class="w-[22%]" />
        <col class="w-[37%]" />
        <col class="w-[9%]" />
      </colgroup>
      <thead
        class="border-b border-zinc-800 bg-zinc-950 text-[11px] text-zinc-400"
      >
        <tr>
          <th class="px-2.5 py-2 text-center font-medium">
            {t($lang, "monitor.connColDir")}
          </th>
          <th class="px-2.5 py-2 text-center font-medium">
            {t($lang, "monitor.connColProto")}
          </th>
          <th class="px-2.5 py-2 text-center font-medium">
            {t($lang, "monitor.connColRemote")}
          </th>
          <th class="px-2.5 py-2 text-center font-medium">
            {t($lang, "monitor.connColLocal")}
          </th>
          <th class="px-2.5 py-2 text-center font-medium">
            {t($lang, "monitor.connColProgram")}
          </th>
          <th class="px-2.5 py-2 text-center font-medium">
            {t($lang, "monitor.connColExe")}
          </th>
          <th class="px-2.5 py-2 text-center font-medium">
            {t($lang, "monitor.connColTime")}
          </th>
        </tr>
      </thead>
      <tbody
        class="divide-y divide-zinc-800/60 font-mono text-[11px] tabular-nums"
      >
        {#each visibleConnections as conn (conn.key)}
          {@const b = connDirBadge(conn.direction)}
          <tr class="hover:bg-zinc-800/40">
            <td class="px-2.5 py-1.5 text-center">
              <span
                class="inline-flex rounded border px-1.5 py-0.5 text-[10px] {b.cls}"
              >
                {b.label}
              </span>
            </td>
            <td class="px-2.5 py-1.5 text-center uppercase text-zinc-400">
              {conn.proto}
            </td>
            <td
              class="cursor-pointer select-text truncate px-2.5 py-1.5 text-center text-zinc-200 hover:text-indigo-300"
              title={`${conn.remoteAddr}:${conn.remotePort}`}
              onclick={() =>
                void copyCell(`${conn.remoteAddr}:${conn.remotePort}`)}
            >
              {conn.remoteAddr}:{conn.remotePort}
            </td>
            <td
              class="cursor-pointer px-2.5 py-1.5 text-center text-zinc-300 hover:text-indigo-300"
              onclick={() => void copyCell(String(conn.localPort))}
            >
              {conn.localPort}
            </td>
            <td
              class="cursor-pointer select-text truncate px-2.5 py-1.5 text-zinc-200 hover:text-indigo-300"
              title={conn.program
                ? `${conn.program}${conn.pid ? ` (${conn.pid})` : ""}`
                : undefined}
              onclick={() => void copyCell(conn.program)}
            >
              {conn.program || "-"}{conn.pid ? ` (${conn.pid})` : ""}
            </td>
            <td
              class="cursor-pointer select-text truncate px-2.5 py-1.5 text-zinc-400 hover:text-indigo-300"
              title={conn.exePath || undefined}
              onclick={() => void copyCell(conn.exePath)}
            >
              {conn.exePath || "-"}
            </td>
            <td class="px-2.5 py-1.5 text-center text-zinc-400">
              {formatEpochTime(conn.seenAt)}
            </td>
          </tr>
        {/each}
      </tbody>
    </table>
  </div>
  <div class="mt-2 flex items-center justify-between text-[11px] text-zinc-500">
    <span>
      {t($lang, "monitor.connShowing", {
        shown: visibleConnections.length,
        total: filteredCount,
      })}
    </span>
    {#if visibleConnections.length < filteredCount}
      <button
        type="button"
        class="text-indigo-400 hover:text-indigo-300"
        onclick={onLoadMore}
      >
        {t($lang, "monitor.connLoadMore")}
      </button>
    {/if}
  </div>
{/if}
