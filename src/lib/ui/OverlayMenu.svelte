<script lang="ts">
  import { createEventDispatcher } from "svelte";
  import type { Snippet } from "svelte";

  import { XIcon } from "$lib/icons";
  import { lang, t } from "$lib/i18n";
  import Dialog from "./Dialog.svelte";

  const dispatch = createEventDispatcher<{ close: void }>();

  interface Props {
    title: string;
    description?: string;
    showCloseButton?: boolean;
    maxWidth?: number;
    /** Keep a fixed modal height (`78vh`, max `740px`) so switching tabs never
     *  resizes the dialog box; inner content scrolls with the terminal-style
     *  scrollbar. */
    fixedHeight?: boolean;
    open: boolean;
    children?: Snippet;
  }

  let {
    title,
    description = "",
    showCloseButton = false,
    maxWidth = 768,
    fixedHeight = false,
    open,
    children,
  }: Props = $props();

  function close() {
    dispatch("close");
  }
</script>

<Dialog
  {open}
  onClose={close}
  panelClass="w-full sm:w-[calc(100%-32px)]"
  panelStyle="max-width:{maxWidth}px"
>
  <div
    class="relative bg-[#111] sm:border border-zinc-800 px-6 py-8 sm:py-6 sm:rounded-lg {fixedHeight
      ? 'flex h-screen sm:h-[78vh] sm:max-h-[740px] flex-col overflow-hidden'
      : 'h-screen sm:h-auto max-h-screen overflow-y-auto'}"
  >
    {#if showCloseButton}
      <button
        type="button"
        class="icon-btn absolute top-4 right-4"
        aria-label={t($lang, "common.close")}
        onclick={close}
      >
        <XIcon size="18" />
      </button>
    {/if}

    <div class="{fixedHeight ? 'mb-4 shrink-0' : 'mb-6'} text-center">
      <h2 class="text-xl font-medium mb-1">{title}</h2>
      {#if description}
        <p class="text-sm text-zinc-400">{description}</p>
      {/if}
    </div>

    {#if fixedHeight}
      <div class="flex min-h-0 flex-1 flex-col overflow-hidden">
        {@render children?.()}
      </div>
    {:else}
      {@render children?.()}
    {/if}
  </div>
</Dialog>
