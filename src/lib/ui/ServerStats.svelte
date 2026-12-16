<script lang="ts">
  import type { StatsData } from "$lib/session/stats";
  import { lang, t } from "$lib/i18n";
  import {
    formatRateUnit,
    formatRateValue,
    formatDate,
    formatClock,
  } from "$lib/format";

  interface Props {
    stats?: StatsData | null;
  }

  let { stats = null }: Props = $props();

  let cpu = $derived(stats?.cpu ?? 0);
  let memory = $derived(stats?.memory ?? 0);
  let disk = $derived(stats?.disk);
  let load = $derived(stats?.load ?? "");
  let load1m = $derived(load ? load.split(/\s+/)[0] : "-");
  let up = $derived(stats?.up ?? 0);
  let down = $derived(stats?.down ?? 0);
  let time = $derived(stats?.time ?? 0);

  /** Format the server time, splitting date and clock into two lines. */
  let dateText = $derived(time > 0 ? formatDate(time) : "----:--:--");
  let clockText = $derived(time > 0 ? formatClock(time) : "--:--:--");
</script>

<div class="flex items-center gap-[4.8px] select-none">
  <!-- CPU / memory usage (two lines, fixed width) -->
  <div
    class="flex w-[4.75rem] flex-col items-start justify-center gap-[3px] leading-tight whitespace-nowrap"
    title={t($lang, "stats.resources")}
  >
    <div class="font-mono text-[10px] text-zinc-300">
      <span class="label">{t($lang, "stats.cpu")}:</span>
      <span class="value">{cpu.toFixed(0)}</span>
      <span class="unit">%</span>
    </div>
    <div class="font-mono text-[10px] text-zinc-300">
      <span class="label">{t($lang, "stats.mem")}:</span>
      <span class="value">{memory.toFixed(0)}</span>
      <span class="unit">%</span>
    </div>
  </div>

  <!-- Disk / Load average (two lines, hidden on very narrow screens) -->
  <div
    class="hidden w-[4.75rem] flex-col items-start justify-center gap-[3px] leading-tight whitespace-nowrap xl:flex"
    title={load
      ? `${t($lang, "stats.load")}: ${load}`
      : t($lang, "stats.diskLoad")}
  >
    <div class="font-mono text-[10px] text-zinc-300">
      <span class="label">{t($lang, "stats.disk")}:</span>
      <span class="value">{disk !== undefined ? disk.toFixed(0) : "-"}</span>
      <span class="unit">{disk !== undefined ? "%" : ""}</span>
    </div>
    <div class="font-mono text-[10px] text-zinc-300">
      <span class="label">{t($lang, "stats.load")}:</span>
      <span class="inline-block w-9 text-right text-zinc-300">{load1m}</span>
    </div>
  </div>

  <!-- Network rate (two lines, fixed width) -->
  <div
    class="flex w-28 flex-col items-start justify-center gap-[3px] leading-tight whitespace-nowrap"
    title={t($lang, "stats.net")}
  >
    <div class="font-mono text-[10px] text-zinc-300">
      <span class="label">{t($lang, "stats.up")}:</span>
      <span class="value-wide">{formatRateValue(up)}</span>
      <span class="unit">{formatRateUnit(up)}</span>
    </div>
    <div class="font-mono text-[10px] text-zinc-300">
      <span class="label">{t($lang, "stats.down")}:</span>
      <span class="value-wide">{formatRateValue(down)}</span>
      <span class="unit">{formatRateUnit(down)}</span>
    </div>
  </div>

  <!-- Server time (two lines, fixed width) -->
  <div
    class="flex w-[64px] flex-col items-start justify-center gap-[3px] leading-tight whitespace-nowrap font-mono text-[10px] text-zinc-300"
    title={t($lang, "stats.time")}
  >
    <div>{dateText}</div>
    <div>{clockText}</div>
  </div>
</div>

<style lang="postcss">
  .label {
    @apply inline-block w-8 text-zinc-300;
  }

  .value {
    @apply inline-block text-right text-zinc-300;
    width: 1rem;
  }

  .value-wide {
    @apply inline-block text-right text-zinc-300;
    width: 1.75rem;
  }

  .unit {
    @apply inline-block text-left text-zinc-300;
    width: 1.25rem;
  }
</style>
