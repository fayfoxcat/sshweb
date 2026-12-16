<script lang="ts">
  import { sidebarDragging, sidebarWidth, sidebarWidthCss } from "./dragResize";
  import type { Snippet } from "svelte";

  interface Props {
    /** Pointer handlers produced by `createSidebarResize` (dragResize.ts). */
    resize: {
      onStart(e: PointerEvent): void;
      onMove(e: PointerEvent): void;
      onEnd(e: PointerEvent): void;
    };
    /** Whether the resize handle is shown (the file panel hides it when closed). */
    showHandle: boolean;
    /** Whether the panel is visible (its width collapses to 0 when closed). */
    open?: boolean;
    children?: Snippet;
  }

  let { resize, showHandle, open = true, children }: Props = $props();

  let widthCss = $derived(sidebarWidthCss($sidebarWidth, open));
  let dragging = $derived($sidebarDragging);
</script>

<aside
  class="relative flex shrink-0 flex-col border-r border-zinc-800 bg-zinc-900/60"
  class:transition-[width]={!dragging}
  class:duration-200={!dragging}
  class:ease-out={!dragging}
  class:border-r-0={!open}
  style:width={widthCss}
  class:cursor-col-resize={dragging}
>
  <div class="flex min-h-0 flex-1 flex-col overflow-hidden">
    {@render children?.()}
  </div>
  {#if showHandle}
    <!-- Positioned just outside the right border (1px overlap on the border
         line, extending 4px into the adjacent pane) so the resize hit-target
         never overlaps the sidebar's internal 6px vertical scrollbar. -->
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div
      class="absolute inset-y-0 left-full z-20 -ml-[1px] w-[5px] cursor-col-resize transition-colors hover:bg-indigo-500/40 active:bg-indigo-500/60"
      class:bg-indigo-500={dragging}
      onpointerdown={resize.onStart}
      onpointermove={resize.onMove}
      onpointerup={resize.onEnd}
      onpointercancel={resize.onEnd}
    ></div>
  {/if}
</aside>
