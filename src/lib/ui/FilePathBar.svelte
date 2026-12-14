<!-- @component File manager path bar with inline edit and directory autocomplete (坑 111 / 坑 53⑥). -->
<script lang="ts">
  import { onDestroy } from "svelte";
  import { cubicOut } from "svelte/easing";
  import { fly } from "svelte/transition";
  import { FolderIcon, RefreshCwIcon } from "$lib/icons";
  import { lang, t } from "$lib/i18n";
  import { splitCompletion } from "$lib/path";

  interface Props {
    path: string;
    loading?: boolean;
    onRefresh: () => void;
    onNavigate: (target: string) => void;
    onRequestSuggest: (dir: string, prefix: string) => void;
  }

  let {
    path,
    loading = false,
    onRefresh,
    onNavigate,
    onRequestSuggest,
  }: Props = $props();

  let editing = $state(false);
  let draft = $state("/");
  let inputEl = $state<HTMLInputElement>();
  let suggestions = $state<string[]>([]);
  let suggestIndex = $state(-1);
  let suggestTimer: ReturnType<typeof setTimeout> | null = null;

  /** Read directly from the DOM input when mounted (坑 111). */
  function draftText(): string {
    return (inputEl?.value ?? draft).trim();
  }

  function clearSuggestions() {
    suggestions = [];
    suggestIndex = -1;
    if (suggestTimer !== null) {
      clearTimeout(suggestTimer);
      suggestTimer = null;
    }
  }

  onDestroy(clearSuggestions);

  function requestSuggestions() {
    if (suggestTimer !== null) {
      clearTimeout(suggestTimer);
      suggestTimer = null;
    }
    if (!editing) {
      suggestions = [];
      suggestIndex = -1;
      return;
    }
    const text = draftText();
    const { dir, prefix } = splitCompletion(
      text.startsWith("/") ? text : `/${text}`,
    );
    suggestTimer = setTimeout(() => {
      suggestTimer = null;
      if (!editing) return;
      onRequestSuggest(dir, prefix);
    }, 150);
  }

  /** Adopt a server `sftpSuggest` reply only if it matches the box's current text. */
  export function applySuggestions(
    dir: string,
    prefix: string,
    names: string[],
  ) {
    if (!editing) return;
    const text = draftText();
    const current = splitCompletion(text.startsWith("/") ? text : `/${text}`);
    if (current.dir !== dir || current.prefix !== prefix) return;
    suggestions = names;
    suggestIndex = -1;
  }

  function applySuggestion(name: string) {
    const text = draftText();
    const { dir } = splitCompletion(text.startsWith("/") ? text : `/${text}`);
    draft = dir === "/" ? `/${name}/` : `${dir}/${name}/`;
    if (inputEl) inputEl.value = draft;
    suggestions = [];
    suggestIndex = -1;
    requestSuggestions();
    requestAnimationFrame(() => inputEl?.focus());
  }

  function suggestKeydown(event: KeyboardEvent): boolean {
    if (suggestions.length === 0) return false;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const delta = event.key === "ArrowDown" ? 1 : -1;
      suggestIndex =
        suggestIndex === -1
          ? delta > 0
            ? 0
            : suggestions.length - 1
          : (suggestIndex + delta + suggestions.length) % suggestions.length;
      requestAnimationFrame(() => {
        const list = document.getElementById("fm-path-suggest");
        const row = list?.querySelector<HTMLElement>(
          `[data-suggest-idx="${suggestIndex}"]`,
        );
        if (!list || !row) return;
        const lr = list.getBoundingClientRect();
        const rr = row.getBoundingClientRect();
        const top = rr.top - lr.top + list.scrollTop;
        const bottom = top + rr.height;
        if (top < list.scrollTop) list.scrollTop = top;
        else if (bottom > list.scrollTop + list.clientHeight) {
          list.scrollTop = bottom - list.clientHeight;
        }
      });
      return true;
    }
    if (event.key === "Tab" && suggestIndex >= 0) {
      event.preventDefault();
      applySuggestion(suggestions[suggestIndex]);
      return true;
    }
    return false;
  }

  function startEdit() {
    draft = path;
    editing = true;
    suggestions = [];
    suggestIndex = -1;
    requestAnimationFrame(() => {
      inputEl?.focus();
      inputEl?.select();
    });
  }

  function commit() {
    if (!editing) return;
    const target = draftText();
    editing = false;
    clearSuggestions();
    if (!target) return;
    const normalized = target.replace(/\/+$/, "") || "/";
    if (normalized === path) return;
    onNavigate(normalized.startsWith("/") ? normalized : `/${normalized}`);
  }
</script>

<div class="relative flex h-9 items-center gap-1 border-b border-zinc-800 px-3">
  <button
    class="shrink-0 text-zinc-400 transition-colors hover:text-zinc-200"
    onclick={onRefresh}
    title={t($lang, "file.titleRefresh")}
  >
    <RefreshCwIcon
      size="16"
      class={loading ? "animate-spin text-indigo-400" : ""}
    />
  </button>
  {#if editing}
    <div class="relative ml-1 min-w-0 flex-1">
      <input
        bind:this={inputEl}
        bind:value={draft}
        class="min-w-0 w-full bg-transparent font-mono text-xs text-zinc-300 outline-none placeholder:text-zinc-600"
        role="combobox"
        aria-autocomplete="list"
        aria-expanded={suggestions.length > 0}
        aria-controls="fm-path-suggest"
        oninput={requestSuggestions}
        onkeydown={(event) => {
          if (event.key === "Escape") {
            event.preventDefault();
            event.stopPropagation();
            if (suggestions.length > 0) clearSuggestions();
            else editing = false;
            return;
          }
          if (suggestKeydown(event)) return;
          if (event.key === "Enter") {
            event.preventDefault();
            event.stopPropagation();
            if (suggestIndex >= 0 && suggestions[suggestIndex]) {
              applySuggestion(suggestions[suggestIndex]);
            } else {
              commit();
            }
          }
        }}
        onblur={commit}
      />
      {#if suggestions.length > 0}
        <div
          id="fm-path-suggest"
          class="no-scrollbar absolute left-0 right-0 top-full z-30 mt-0.5 max-h-56 overflow-y-auto rounded-md border border-zinc-700 bg-zinc-900 py-1 shadow-xl"
          role="listbox"
          tabindex="-1"
          transition:fly={{ y: -4, duration: 120, easing: cubicOut }}
          onmousedown={(event) => event.stopPropagation()}
        >
          {#each suggestions as name, idx (name)}
            <button
              type="button"
              role="option"
              data-suggest-idx={idx}
              aria-selected={idx === suggestIndex}
              class="flex w-full items-center gap-1.5 px-2 py-1 text-left font-mono text-xs transition-colors {idx ===
              suggestIndex
                ? 'bg-indigo-600/50 text-zinc-100'
                : 'text-zinc-300 hover:bg-zinc-800'}"
              onmousedown={(event) => {
                event.preventDefault();
                applySuggestion(name);
              }}
            >
              <FolderIcon size="12" class="shrink-0 text-amber-400" />
              <span class="truncate">{name}</span>
            </button>
          {/each}
        </div>
      {/if}
    </div>
  {:else}
    <button
      class="ml-1 flex-1 truncate text-left font-mono text-xs text-zinc-300 transition-colors hover:text-zinc-100"
      onclick={startEdit}
      title={t($lang, "file.titleEditPath")}
    >
      {path}
    </button>
  {/if}
  {#if loading}
    <div
      class="pointer-events-none absolute inset-x-0 bottom-0 h-[1.5px] overflow-hidden"
    >
      <div class="fm-loading-bar h-full w-1/3 bg-indigo-400/80"></div>
    </div>
  {/if}
</div>

<style>
  @keyframes fm-loading-slide {
    0% {
      transform: translateX(-100%);
    }
    100% {
      transform: translateX(400%);
    }
  }
  .fm-loading-bar {
    animation: fm-loading-slide 0.9s cubic-bezier(0.4, 0, 0.2, 1) infinite;
  }
</style>
