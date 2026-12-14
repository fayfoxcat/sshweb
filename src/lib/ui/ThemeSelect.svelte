<!-- @component Grouped scrollbar-free terminal theme picker with live preview strip. -->
<script lang="ts">
  import { cubicOut } from "svelte/easing";
  import { fly } from "svelte/transition";

  import { CheckIcon, ChevronDownIcon } from "$lib/icons";
  import { lang, t } from "$lib/i18n";
  import themes, {
    themeGroups,
    type ThemeGroupKey,
    type ThemeName,
  } from "./themes";

  interface Props {
    value: ThemeName;
    /** Close the dropdown whenever the parent modal closes. */
    parentOpen?: boolean;
    onChange: (name: ThemeName) => void;
  }

  let { value, parentOpen = true, onChange }: Props = $props();

  const ALL_THEME_NAMES: ThemeName[] = themeGroups.flatMap((g) => [...g.names]);
  const GROUP_LABELS: Record<
    ThemeGroupKey,
    | "settings.themeGroupClassic"
    | "settings.themeGroupModern"
    | "settings.themeGroupLight"
  > = {
    classicDark: "settings.themeGroupClassic",
    modernDark: "settings.themeGroupModern",
    light: "settings.themeGroupLight",
  };

  let menuOpen = $state(false);
  let highlight = $state<ThemeName>(ALL_THEME_NAMES[0]);
  let wrapperEl = $state<HTMLDivElement>();
  let listEl = $state<HTMLDivElement>();

  let previewTheme = $derived(themes[menuOpen ? highlight : value]);

  $effect(() => {
    if (!parentOpen) {
      menuOpen = false;
      highlight = value;
    }
  });

  function scrollIntoView(name: ThemeName) {
    requestAnimationFrame(() => {
      if (!listEl) return;
      const row = listEl.querySelector<HTMLElement>(
        `[data-theme-opt="${CSS.escape(name)}"]`,
      );
      if (!row) return;
      const lr = listEl.getBoundingClientRect();
      const rr = row.getBoundingClientRect();
      const top = rr.top - lr.top + listEl.scrollTop;
      const bottom = top + rr.height;
      if (top < listEl.scrollTop) {
        listEl.scrollTop = top;
      } else if (bottom > listEl.scrollTop + listEl.clientHeight) {
        listEl.scrollTop = bottom - listEl.clientHeight;
      }
    });
  }

  function toggleMenu() {
    menuOpen = !menuOpen;
    if (menuOpen) {
      highlight = value;
      scrollIntoView(value);
    }
  }

  function selectTheme(name: ThemeName) {
    highlight = name;
    menuOpen = false;
    onChange(name);
  }

  function onTriggerKeydown(event: KeyboardEvent) {
    if (event.key === "Escape" && menuOpen) {
      event.preventDefault();
      event.stopPropagation();
      menuOpen = false;
      return;
    }
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      if (!menuOpen) {
        menuOpen = true;
        highlight = value;
        scrollIntoView(value);
        return;
      }
      const idx = ALL_THEME_NAMES.indexOf(highlight);
      const delta = event.key === "ArrowDown" ? 1 : -1;
      const next =
        ALL_THEME_NAMES[
          (idx + delta + ALL_THEME_NAMES.length) % ALL_THEME_NAMES.length
        ];
      highlight = next;
      scrollIntoView(next);
      return;
    }
    if (event.key === "Enter" && menuOpen) {
      event.preventDefault();
      event.stopPropagation();
      selectTheme(highlight);
    }
  }

  function onWindowClick(event: MouseEvent) {
    if (!menuOpen) return;
    if (event.target instanceof Node && wrapperEl?.contains(event.target)) {
      return;
    }
    menuOpen = false;
  }

  function onWindowKeydown(event: KeyboardEvent) {
    if (!menuOpen) return;
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      menuOpen = false;
    }
  }
</script>

<div class="flex w-full shrink-0 flex-col gap-1.5 sm:w-52">
  <div class="relative" bind:this={wrapperEl}>
    <button
      type="button"
      class="input-base flex w-full items-center justify-between gap-2 text-left"
      role="combobox"
      aria-expanded={menuOpen}
      aria-controls="settings-theme-listbox"
      onclick={toggleMenu}
      onkeydown={onTriggerKeydown}
    >
      <span class="flex min-w-0 items-center gap-2">
        <span
          class="h-3.5 w-3.5 shrink-0 rounded-sm border border-zinc-600/80"
          style:background-color={themes[value].background}
        ></span>
        <span class="truncate">{value}</span>
      </span>
      <ChevronDownIcon
        size="14"
        class="shrink-0 text-zinc-500 transition-transform duration-150 {menuOpen
          ? 'rotate-180'
          : ''}"
      />
    </button>
    {#if menuOpen}
      <div
        id="settings-theme-listbox"
        bind:this={listEl}
        role="listbox"
        class="no-scrollbar absolute left-0 right-0 top-full z-40 mt-1 max-h-72 overflow-y-auto rounded-md border border-zinc-700 bg-zinc-900/95 py-1 shadow-xl backdrop-blur-sm"
        transition:fly={{ y: -4, duration: 120, easing: cubicOut }}
      >
        {#each themeGroups as group, gi (group.key)}
          <div
            class="px-2.5 pb-1 text-[10px] font-medium tracking-wide text-zinc-500 {gi >
            0
              ? 'mt-1 border-t border-zinc-800 pt-2'
              : 'pt-1'}"
          >
            {t($lang, GROUP_LABELS[group.key])}
          </div>
          {#each group.names as themeName (themeName)}
            {@const palette = themes[themeName]}
            {@const isSelected = themeName === value}
            {@const isHighlighted = themeName === highlight}
            <button
              type="button"
              role="option"
              aria-selected={isSelected}
              data-theme-opt={themeName}
              class="flex w-full items-center gap-2 px-2.5 py-1.5 text-left text-xs transition-colors {isHighlighted
                ? 'bg-zinc-800 text-zinc-100'
                : 'text-zinc-300 hover:bg-zinc-800/70 hover:text-zinc-100'}"
              onmouseenter={() => (highlight = themeName)}
              onclick={() => selectTheme(themeName)}
            >
              <span
                class="flex h-4 w-7 shrink-0 items-center justify-center gap-0.5 rounded border border-zinc-600/70 px-0.5"
                style:background-color={palette.background}
                aria-hidden="true"
              >
                <span
                  class="h-1.5 w-1.5 rounded-full"
                  style:background-color={palette.red}
                ></span>
                <span
                  class="h-1.5 w-1.5 rounded-full"
                  style:background-color={palette.green}
                ></span>
                <span
                  class="h-1.5 w-1.5 rounded-full"
                  style:background-color={palette.blue}
                ></span>
              </span>
              <span class="min-w-0 flex-1 truncate">{themeName}</span>
              {#if isSelected}
                <CheckIcon size="12" class="shrink-0 text-indigo-400" />
              {/if}
            </button>
          {/each}
        {/each}
      </div>
    {/if}
  </div>
  <div
    class="flex select-none items-center justify-between gap-2 rounded border border-zinc-700/80 px-2 py-1 font-mono text-[11px] transition-colors duration-150"
    style:background-color={previewTheme.background}
    style:color={previewTheme.foreground}
    aria-hidden="true"
  >
    <span class="truncate">
      <span style:color={previewTheme.green}>~</span>
      <span style:color={previewTheme.blue}> $</span> ls
    </span>
    <span class="flex shrink-0 items-center gap-1">
      {#each [previewTheme.red, previewTheme.green, previewTheme.yellow, previewTheme.blue, previewTheme.magenta, previewTheme.cyan] as swatch, i (i)}
        <span class="h-2.5 w-2.5 rounded-full" style:background-color={swatch}
        ></span>
      {/each}
    </span>
  </div>
</div>

<svelte:window onclick={onWindowClick} onkeydown={onWindowKeydown} />
