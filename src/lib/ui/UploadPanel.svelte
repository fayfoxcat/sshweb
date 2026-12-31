<script lang="ts">
  import { onDestroy } from "svelte";
  import { flip } from "svelte/animate";
  import { cubicOut } from "svelte/easing";
  import { fly } from "svelte/transition";
  import {
    AlertTriangleIcon,
    CheckIcon,
    InboxIcon,
    UploadCloudIcon,
    XIcon,
  } from "$lib/icons";

  import { lang, t } from "$lib/i18n";
  import { cancelUploadTask, clearUploadTasks, uploadTasks } from "$lib/upload";

  let panelOpen = $state(false);

  let runningCount = $derived(
    $uploadTasks.filter((task) => task.status === "running").length,
  );

  // Batch total progress across all tasks currently in the queue.
  let overallPct = $derived.by(() => {
    let total = 0;
    let done = 0;
    let doneTasks = 0;
    for (const task of $uploadTasks) {
      if (task.status === "error") continue;
      if (task.total > 0) {
        total += task.total;
        done +=
          task.status === "done" ? task.total : Math.min(task.done, task.total);
      } else if (task.status === "done") {
        doneTasks++;
      }
    }
    if (total > 0) return Math.min(100, Math.round((done / total) * 100));
    const valid = $uploadTasks.filter((task) => task.status !== "error").length;
    return valid > 0 ? Math.min(100, Math.round((doneTasks / valid) * 100)) : 0;
  });

  // Circular indicator state:
  // - "uploading": ring + percentage text in center
  // - "done": full emerald ring + checkmark for 2 seconds, then fades back to "idle"
  // - "idle": normal circular inbox icon
  let badgeMode = $state<"idle" | "uploading" | "done">("idle");
  let prevRunning = 0;
  let doneTimer: ReturnType<typeof setTimeout> | null = null;

  function clearDoneTimer() {
    if (doneTimer !== null) {
      clearTimeout(doneTimer);
      doneTimer = null;
    }
  }

  $effect(() => {
    const running = runningCount;
    const hasDone = $uploadTasks.some((task) => task.status === "done");
    if (running > 0) {
      clearDoneTimer();
      badgeMode = "uploading";
    } else if (prevRunning > 0 && hasDone) {
      clearDoneTimer();
      badgeMode = "done";
      doneTimer = setTimeout(() => {
        doneTimer = null;
        if (runningCount === 0) {
          badgeMode = "idle";
        }
      }, 2000);
    } else if ($uploadTasks.length === 0) {
      clearDoneTimer();
      badgeMode = "idle";
    }
    prevRunning = running;
  });

  onDestroy(() => clearDoneTimer());

  const RING_R = 20;
  const RING_CIRC = 2 * Math.PI * RING_R;
  let ringPct = $derived(
    badgeMode === "done" ? 100 : badgeMode === "uploading" ? overallPct : 0,
  );
  let ringOffset = $derived(RING_CIRC * (1 - ringPct / 100));

  /** Upload progress clamped to [0, 100] (no-op for indeterminate tasks). */
  function progressPct(task: { done: number; total: number }): number {
    return task.total > 0
      ? Math.min(100, Math.round((task.done / task.total) * 100))
      : 0;
  }

  function progressText(task: {
    done: number;
    total: number;
    queued?: boolean;
  }): string {
    if (task.queued) return t($lang, "file.loading");
    return task.total > 0 ? `${progressPct(task)}%` : "…";
  }
</script>

{#if $uploadTasks.length > 0}
  <div
    class="fixed bottom-4 right-4 z-[85] flex flex-col items-end gap-2"
    transition:fly={{ y: 8, duration: 150, easing: cubicOut }}
  >
    {#if panelOpen}
      <div
        class="w-96 rounded-lg border border-zinc-700 bg-zinc-900/95 shadow-xl backdrop-blur"
        transition:fly={{ y: 12, duration: 160, easing: cubicOut }}
      >
        <div
          class="flex items-center justify-between border-b border-zinc-800 px-3 py-2"
        >
          <span class="text-sm font-medium text-zinc-200"
            >{t($lang, "file.tasksTitle")}</span
          >
          <div class="flex items-center gap-1">
            {#if $uploadTasks.some((task) => task.status !== "running")}
              <button
                class="rounded px-2 py-1 text-[11px] text-zinc-400 transition-colors hover:bg-zinc-700 hover:text-zinc-200"
                onclick={clearUploadTasks}
                title={t($lang, "file.tasksClear")}
                >{t($lang, "file.tasksClear")}</button
              >
            {/if}
            <button
              class="rounded p-1 text-zinc-400 transition-colors hover:bg-zinc-700 hover:text-zinc-200"
              onclick={() => (panelOpen = false)}
              title={t($lang, "file.tasksCollapse")}
            >
              <XIcon size="14" />
            </button>
          </div>
        </div>
        <div class="max-h-72 overflow-y-auto p-2">
          {#each $uploadTasks as task (task.id)}
            <div
              class="mb-1 rounded-md px-2 py-1.5 transition-colors hover:bg-zinc-800/60"
              animate:flip={{ duration: 180, easing: cubicOut }}
            >
              <div class="flex items-center gap-2">
                <UploadCloudIcon size="14" class="shrink-0 text-sky-400" />
                <span
                  class="min-w-0 flex-1 truncate text-xs text-zinc-200"
                  title={task.name}>{task.name}</span
                >
                {#if task.status === "running"}
                  <span class="shrink-0 text-[10px] tabular-nums text-zinc-400"
                    >{progressText(task)}</span
                  >
                {:else if task.status === "error"}
                  <AlertTriangleIcon size="13" class="shrink-0 text-red-400" />
                {:else}
                  <CheckIcon size="13" class="shrink-0 text-emerald-400" />
                {/if}
                <button
                  class="shrink-0 rounded p-0.5 text-zinc-500 hover:bg-zinc-700 hover:text-zinc-200"
                  onclick={() => cancelUploadTask(task.id)}
                  title={t($lang, "file.tasksRemove")}
                >
                  <XIcon size="11" />
                </button>
              </div>
              {#if task.status === "running"}
                <div
                  class="mt-1 h-1 w-full overflow-hidden rounded-full bg-zinc-800"
                >
                  {#if task.total > 0 && !task.queued}
                    <div
                      class="h-full rounded-full bg-sky-500 transition-[width] duration-200"
                      style:width={`${progressPct(task)}%`}
                    ></div>
                  {:else}
                    <div
                      class="h-full w-1/3 animate-pulse rounded-full bg-zinc-500"
                    ></div>
                  {/if}
                </div>
              {/if}
              {#if task.error}
                <p class="mt-0.5 text-[10px] text-red-400">{task.error}</p>
              {/if}
            </div>
          {/each}
        </div>
      </div>
    {/if}
    <button
      class="relative flex h-11 w-11 items-center justify-center rounded-full border bg-zinc-900/95 shadow-lg transition-colors hover:bg-zinc-800 {badgeMode ===
      'idle'
        ? 'border-zinc-700'
        : 'border-transparent'}"
      onclick={() => (panelOpen = !panelOpen)}
      title={t($lang, "file.tasksTitle")}
    >
      {#if badgeMode !== "idle"}
        <svg
          class="pointer-events-none absolute inset-0 h-full w-full -rotate-90"
          viewBox="0 0 44 44"
          aria-hidden="true"
        >
          <circle
            cx="22"
            cy="22"
            r={RING_R}
            fill="none"
            stroke-width="2.5"
            class="stroke-zinc-700/70"
          />
          <circle
            cx="22"
            cy="22"
            r={RING_R}
            fill="none"
            stroke-width="2.5"
            stroke-linecap="round"
            stroke-dasharray={RING_CIRC}
            stroke-dashoffset={ringOffset}
            class="transition-[stroke-dashoffset,stroke] duration-200 {badgeMode ===
            'done'
              ? 'stroke-emerald-400'
              : 'stroke-sky-400'}"
          />
        </svg>
      {/if}
      {#if badgeMode === "uploading"}
        <span
          class="font-mono text-[10px] font-semibold tabular-nums text-sky-300"
          >{overallPct}%</span
        >
      {:else if badgeMode === "done"}
        <CheckIcon size="18" class="text-emerald-400" />
      {:else}
        <InboxIcon size="18" class="text-zinc-300" />
      {/if}
      {#if runningCount > 0}
        <span
          class="absolute -right-0.5 -top-0.5 flex h-4 min-w-4 items-center justify-center rounded-full bg-indigo-600 px-1 text-[9px] font-bold text-white"
          >{runningCount}</span
        >
      {/if}
    </button>
  </div>
{/if}
