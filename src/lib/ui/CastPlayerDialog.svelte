<!-- @component Built-in asciinema v2 (`.cast`) terminal recording player.
     Reuses the bundled `sshx-xterm` canvas renderer (0 new dependencies) with
     Play/Pause, speed control (0.5x–8x), idle-gap skipping, timeline scrubbing,
     drag-and-drop file loading, and optional side-by-side dual `.cast` playback. -->
<script lang="ts">
  import { onDestroy, tick } from "svelte";
  import type { Terminal } from "sshx-xterm";
  import {
    Columns2Icon,
    PauseIcon,
    PlayIcon,
    RotateCcwIcon,
    TrashIcon,
    UploadIcon,
    VideoIcon,
    XIcon,
  } from "$lib/icons";

  import {
    formatCastTime,
    parseCast,
    retimeCast,
    type CastRecording,
  } from "$lib/cast";
  import { formatDateTime } from "$lib/format";
  import { lang, t } from "$lib/i18n";
  import { settings } from "$lib/settings";
  import { makeToast } from "$lib/toast";
  import Dialog from "./Dialog.svelte";
  import themes from "./themes";

  export type CastFileInput = {
    name: string;
    content: string;
  };

  interface Props {
    open: boolean;
    /** Optional pre-loaded `.cast` payload (e.g. from SFTP right-click). */
    initialCast?: CastFileInput | null;
    onClose: () => void;
  }

  let { open, initialCast = null, onClose }: Props = $props();

  const SPEEDS = [0.5, 1, 2, 4, 8];

  let primaryCast = $state<CastRecording | null>(null);
  let secondaryCast = $state<CastRecording | null>(null);
  let playing = $state(false);
  let currentTime = $state(0);
  let speed = $state(1);
  let skipIdle = $state(true);
  let dragOver = $state(false);

  let primaryEl = $state<HTMLDivElement>();
  let secondaryEl = $state<HTMLDivElement>();
  let fileInputPrimary = $state<HTMLInputElement>();
  let fileInputSecondary = $state<HTMLInputElement>();

  let primaryTerm: Terminal | null = null;
  let secondaryTerm: Terminal | null = null;
  let primaryCursor = 0;
  let secondaryCursor = 0;

  let rafId: number | null = null;
  let lastFrameAt = 0;
  let xtermMod: typeof import("sshx-xterm") | null = null;

  let totalDuration = $derived(
    Math.max(primaryCast?.duration ?? 0, secondaryCast?.duration ?? 0),
  );
  let theme = $derived(themes[$settings.theme]);

  async function ensureXterm() {
    if (!xtermMod) {
      xtermMod = await import("sshx-xterm");
    }
    return xtermMod;
  }

  function disposeTerm(which: "primary" | "secondary") {
    if (which === "primary") {
      primaryTerm?.dispose();
      primaryTerm = null;
      primaryCursor = 0;
    } else {
      secondaryTerm?.dispose();
      secondaryTerm = null;
      secondaryCursor = 0;
    }
  }

  async function mountTerm(which: "primary" | "secondary", rec: CastRecording) {
    disposeTerm(which);
    await tick();
    const container = which === "primary" ? primaryEl : secondaryEl;
    if (!container) return;
    container.innerHTML = "";
    const { Terminal } = await ensureXterm();
    const term = new Terminal({
      cols: rec.width,
      rows: rec.height,
      disableStdin: true,
      cursorBlink: false,
      scrollback: 5000,
      fontFamily:
        '"Fira Code VF", "Sarasa Mono SC", "Noto Sans Mono CJK SC", "Cascadia Mono", ui-monospace, monospace',
      fontSize: Math.min($settings.fontSize, 13),
      lineHeight: 1.08,
      theme,
    });
    term.open(container);
    if (which === "primary") {
      primaryTerm = term;
      primaryCursor = 0;
    } else {
      secondaryTerm = term;
      secondaryCursor = 0;
    }
  }

  function stopLoop() {
    if (rafId !== null) {
      cancelAnimationFrame(rafId);
      rafId = null;
    }
  }

  function flushUpTo(
    rec: CastRecording | null,
    term: Terminal | null,
    cursor: number,
    targetTime: number,
  ): number {
    if (!rec || !term) return cursor;
    let idx = cursor;
    let chunk = "";
    while (idx < rec.events.length && rec.events[idx].time <= targetTime) {
      chunk += rec.events[idx].data;
      idx++;
    }
    if (chunk) term.write(chunk);
    return idx;
  }

  function seekTo(targetSec: number) {
    const clamped = Math.max(0, Math.min(targetSec, totalDuration));
    currentTime = clamped;
    if (primaryCast && primaryTerm) {
      primaryTerm.reset();
      primaryCursor = 0;
      primaryCursor = flushUpTo(primaryCast, primaryTerm, 0, clamped);
    }
    if (secondaryCast && secondaryTerm) {
      secondaryTerm.reset();
      secondaryCursor = 0;
      secondaryCursor = flushUpTo(secondaryCast, secondaryTerm, 0, clamped);
    }
  }

  function tickFrame(now: number) {
    if (!playing) {
      rafId = null;
      return;
    }
    const dt = Math.min(0.25, Math.max(0, (now - lastFrameAt) / 1000));
    lastFrameAt = now;
    const nextTime = Math.min(totalDuration, currentTime + dt * speed);
    currentTime = nextTime;
    primaryCursor = flushUpTo(
      primaryCast,
      primaryTerm,
      primaryCursor,
      nextTime,
    );
    secondaryCursor = flushUpTo(
      secondaryCast,
      secondaryTerm,
      secondaryCursor,
      nextTime,
    );
    if (nextTime >= totalDuration) {
      playing = false;
      rafId = null;
      return;
    }
    rafId = requestAnimationFrame(tickFrame);
  }

  function startPlayback() {
    if (!primaryCast) return;
    if (currentTime >= totalDuration) {
      seekTo(0);
    }
    playing = true;
    lastFrameAt = performance.now();
    stopLoop();
    rafId = requestAnimationFrame(tickFrame);
  }

  function pausePlayback() {
    playing = false;
    stopLoop();
  }

  function togglePlay() {
    if (playing) pausePlayback();
    else startPlayback();
  }

  function restartPlayback() {
    seekTo(0);
    startPlayback();
  }

  async function loadText(
    which: "primary" | "secondary",
    name: string,
    text: string,
    autoPlay = true,
  ) {
    try {
      const rec = parseCast(text, name, skipIdle ? 2 : null);
      pausePlayback();
      if (which === "primary") {
        primaryCast = rec;
        await mountTerm("primary", rec);
      } else {
        secondaryCast = rec;
        await mountTerm("secondary", rec);
      }
      seekTo(0);
      if (autoPlay && rec.events.length > 0) {
        startPlayback();
      }
    } catch (err) {
      makeToast({
        kind: "error",
        message: err instanceof Error ? err.message : String(err),
      });
    }
  }

  async function handleFilePick(which: "primary" | "secondary", event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    input.value = "";
    if (!file) return;
    const text = await file.text();
    await loadText(which, file.name, text, true);
  }

  async function handleDrop(event: DragEvent) {
    event.preventDefault();
    dragOver = false;
    const files = Array.from(event.dataTransfer?.files ?? []);
    if (files.length === 0) return;
    if (files.length >= 2) {
      await loadText("primary", files[0].name, await files[0].text(), false);
      await loadText("secondary", files[1].name, await files[1].text(), true);
    } else if (!primaryCast) {
      await loadText("primary", files[0].name, await files[0].text(), true);
    } else {
      await loadText("primary", files[0].name, await files[0].text(), true);
    }
  }

  function toggleSkipIdle() {
    skipIdle = !skipIdle;
    const limit = skipIdle ? 2 : null;
    const wasPlaying = playing;
    pausePlayback();
    const ratio = totalDuration > 0 ? currentTime / totalDuration : 0;
    if (primaryCast) primaryCast = retimeCast(primaryCast, limit);
    if (secondaryCast) secondaryCast = retimeCast(secondaryCast, limit);
    const nextTotal = Math.max(
      primaryCast?.duration ?? 0,
      secondaryCast?.duration ?? 0,
    );
    seekTo(nextTotal * ratio);
    if (wasPlaying) startPlayback();
  }

  function clearSecondary() {
    disposeTerm("secondary");
    secondaryCast = null;
  }

  function handleKeydown(event: KeyboardEvent) {
    if (!open || !primaryCast) return;
    if (
      event.target instanceof HTMLInputElement ||
      event.target instanceof HTMLTextAreaElement ||
      event.target instanceof HTMLSelectElement
    ) {
      return;
    }
    if (event.code === "Space") {
      event.preventDefault();
      togglePlay();
    } else if (event.key === "ArrowLeft") {
      event.preventDefault();
      seekTo(currentTime - 5);
    } else if (event.key === "ArrowRight") {
      event.preventDefault();
      seekTo(currentTime + 5);
    }
  }

  let lastLoadedRef: CastFileInput | null = null;
  $effect(() => {
    if (open && initialCast && initialCast !== lastLoadedRef) {
      lastLoadedRef = initialCast;
      clearSecondary();
      void loadText("primary", initialCast.name, initialCast.content, true);
    } else if (!open) {
      pausePlayback();
      lastLoadedRef = null;
      disposeTerm("primary");
      disposeTerm("secondary");
      primaryCast = null;
      secondaryCast = null;
      currentTime = 0;
    }
  });

  onDestroy(() => {
    stopLoop();
    disposeTerm("primary");
    disposeTerm("secondary");
  });
</script>

<svelte:window onkeydown={handleKeydown} />

<Dialog {open} {onClose} z={80} panelClass="w-full max-w-5xl px-4">
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div
    class="flex h-[82vh] w-full flex-col overflow-hidden rounded-lg border bg-zinc-900 shadow-2xl transition-colors {dragOver
      ? 'border-indigo-400 ring-2 ring-indigo-500/40'
      : 'border-zinc-700'}"
    ondragover={(e) => {
      e.preventDefault();
      dragOver = true;
    }}
    ondragleave={() => (dragOver = false)}
    ondrop={handleDrop}
  >
    <!-- Header -->
    <div
      class="flex flex-wrap items-center justify-between gap-2 border-b border-zinc-800 px-4 py-2.5"
    >
      <div class="flex min-w-0 items-center gap-2">
        <VideoIcon size="16" class="shrink-0 text-indigo-400" />
        <h3 class="truncate text-sm font-medium text-zinc-100">
          {t($lang, "cast.title")}
        </h3>
        {#if primaryCast}
          <span
            class="truncate rounded bg-zinc-800 px-2 py-0.5 font-mono text-[11px] text-zinc-300"
            title={primaryCast.title}
          >
            {primaryCast.title} · {primaryCast.width}×{primaryCast.height}
          </span>
          {#if primaryCast.timestamp}
            <span class="hidden text-[11px] text-zinc-500 sm:inline">
              {formatDateTime(primaryCast.timestamp)}
            </span>
          {/if}
        {/if}
      </div>

      <div class="flex items-center gap-1.5">
        <input
          bind:this={fileInputPrimary}
          type="file"
          accept=".cast,.json,.txt"
          class="hidden"
          onchange={(e) => void handleFilePick("primary", e)}
        />
        <input
          bind:this={fileInputSecondary}
          type="file"
          accept=".cast,.json,.txt"
          class="hidden"
          onchange={(e) => void handleFilePick("secondary", e)}
        />
        <button
          type="button"
          class="btn-secondary-sm"
          onclick={() => fileInputPrimary?.click()}
        >
          <UploadIcon size="12" />
          <span>{t($lang, "cast.openFile")}</span>
        </button>
        {#if primaryCast && !secondaryCast}
          <button
            type="button"
            class="btn-secondary-sm"
            onclick={() => fileInputSecondary?.click()}
            title={t($lang, "cast.openSecondHint")}
          >
            <Columns2Icon size="12" />
            <span>{t($lang, "cast.openSecond")}</span>
          </button>
        {:else if secondaryCast}
          <button type="button" class="btn-danger-sm" onclick={clearSecondary}>
            <TrashIcon size="12" />
            <span>{t($lang, "cast.closeSecond")}</span>
          </button>
        {/if}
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

    <!-- Terminal viewport(s) -->
    <div
      class="relative flex min-h-0 flex-1 overflow-hidden"
      style:background={theme.background}
    >
      {#if !primaryCast}
        <div
          class="flex flex-1 flex-col items-center justify-center gap-3 p-6 text-center text-zinc-400"
        >
          <VideoIcon size="36" class="text-zinc-600" />
          <p class="text-sm text-zinc-300">{t($lang, "cast.emptyTitle")}</p>
          <p class="max-w-md text-xs text-zinc-500">
            {t($lang, "cast.emptyHint")}
          </p>
          <button
            type="button"
            class="btn-primary-sm mt-1"
            onclick={() => fileInputPrimary?.click()}
          >
            <UploadIcon size="13" />
            <span>{t($lang, "cast.openFile")}</span>
          </button>
        </div>
      {:else}
        <div class="flex min-h-0 flex-1 overflow-hidden">
          <div class="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
            {#if secondaryCast}
              <div
                class="shrink-0 border-b border-zinc-800 bg-zinc-950/80 px-3 py-1 font-mono text-[11px] text-zinc-400"
              >
                {primaryCast.title} ({primaryCast.width}×{primaryCast.height})
              </div>
            {/if}
            <div class="min-h-0 flex-1 overflow-auto p-3">
              <div bind:this={primaryEl} class="inline-block"></div>
            </div>
          </div>

          {#if secondaryCast}
            <div
              class="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden border-l border-zinc-800"
            >
              <div
                class="shrink-0 border-b border-zinc-800 bg-zinc-950/80 px-3 py-1 font-mono text-[11px] text-zinc-400"
              >
                {secondaryCast.title} ({secondaryCast.width}×{secondaryCast.height})
              </div>
              <div class="min-h-0 flex-1 overflow-auto p-3">
                <div bind:this={secondaryEl} class="inline-block"></div>
              </div>
            </div>
          {/if}
        </div>
      {/if}
    </div>

    <!-- Playback controls -->
    <div
      class="flex flex-wrap items-center gap-2.5 border-t border-zinc-800 bg-zinc-950/80 px-4 py-2.5 text-xs"
    >
      <button
        type="button"
        class="btn-primary-sm w-20"
        disabled={!primaryCast}
        onclick={togglePlay}
      >
        {#if playing}
          <PauseIcon size="12" />
          <span>{t($lang, "cast.pause")}</span>
        {:else}
          <PlayIcon size="12" />
          <span>{t($lang, "cast.play")}</span>
        {/if}
      </button>

      <button
        type="button"
        class="icon-btn"
        disabled={!primaryCast}
        onclick={restartPlayback}
        title={t($lang, "cast.restart")}
      >
        <RotateCcwIcon size="14" />
      </button>

      <span
        class="w-24 shrink-0 text-center font-mono text-[11px] text-zinc-300"
      >
        {formatCastTime(currentTime)} / {formatCastTime(totalDuration)}
      </span>

      <input
        type="range"
        min="0"
        max={Math.max(0.01, totalDuration)}
        step="0.05"
        value={currentTime}
        disabled={!primaryCast || totalDuration <= 0}
        oninput={(e) => seekTo(Number(e.currentTarget.value))}
        class="h-1.5 min-w-[120px] flex-1 cursor-pointer accent-indigo-500 disabled:opacity-40"
      />

      <div class="flex items-center gap-1.5">
        <select
          class="rounded-md border border-zinc-700 bg-zinc-900 px-2 py-1 font-mono text-xs text-zinc-200 outline-none"
          bind:value={speed}
          title={t($lang, "cast.speed")}
        >
          {#each SPEEDS as s}
            <option value={s}>{s}x</option>
          {/each}
        </select>

        <button
          type="button"
          class={skipIdle ? "btn-primary-sm" : "btn-secondary-sm"}
          disabled={!primaryCast}
          onclick={toggleSkipIdle}
          title={t($lang, "cast.skipIdleHint")}
        >
          {t($lang, "cast.skipIdle")}
        </button>
      </div>
    </div>
  </div>
</Dialog>
