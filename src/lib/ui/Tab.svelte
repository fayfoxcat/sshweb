<script lang="ts">
  import type { Snippet } from "svelte";

  import { XIcon } from "$lib/icons";
  import { draggable, droppable } from "./dnd";

  interface Props {
    active?: boolean;
    title?: string;
    closeTitle?: string;
    onActivate: () => void;
    onClose: () => void;
    /** "terminal" tabs are larger with rounded-t styling and a close icon of
     *  14px; "editor" tabs are compact (10px text, 11px icon). Both variants
     *  are keyboard-operable (Enter/Space activate, Delete/Backspace close). */
    variant?: "terminal" | "editor";
    dragKey?: string | null;
    onTabDragStart?: (key: string) => void;
    onTabDragEnd?: () => void;
    onTabDragOver?: (key: string, event: DragEvent) => boolean;
    onTabDrop?: (key: string) => void;
    onTabDragLeave?: () => void;
    dragOver?: boolean;
    dragging?: boolean;
    children?: Snippet;
  }

  let {
    active = false,
    title = "",
    closeTitle = "",
    onActivate,
    onClose,
    variant = "terminal",
    dragKey = null,
    onTabDragStart = () => {},
    onTabDragEnd = () => {},
    onTabDragOver = () => false,
    onTabDrop = () => {},
    onTabDragLeave = () => {},
    dragOver = false,
    dragging = false,
    children,
  }: Props = $props();

  /** Whether a drag started on the close button (which must not drag the tab). */
  function onCloseButton(event: DragEvent): boolean {
    const target = event.target as HTMLElement | null;
    return Boolean(target?.closest("button"));
  }

  /** Keyboard operation shared by both variants: Enter/Space activate the tab,
   *  Delete/Backspace close it (a tab must not be pointer-only). Events coming
   *  from the close button are left alone — it is a real <button>, so Enter and
   *  Space already click it. */
  function onTabKeydown(event: KeyboardEvent) {
    const target = event.target as HTMLElement | null;
    if (target?.closest("button")) return;
    if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      onActivate();
    } else if (event.key === "Delete" || event.key === "Backspace") {
      event.preventDefault();
      onClose();
    }
  }
</script>

<div
  class="group flex shrink-0 cursor-pointer select-none items-center transition-all duration-150 {variant ===
  'terminal'
    ? 'max-w-[220px] gap-2 rounded-t-md border border-b-0 px-3 py-[0.32rem] text-sm'
    : 'gap-1 rounded-md border px-2 py-0.5 text-[10px]'} {dragging
    ? 'scale-[0.97] cursor-grabbing border-dashed border-indigo-400 bg-indigo-500/15 opacity-45'
    : ''}"
  class:border-zinc-700={active && variant === "terminal" && !dragging}
  class:bg-[#111111]={active && variant === "terminal" && !dragging}
  class:border-zinc-600={active && variant === "editor" && !dragging}
  class:bg-zinc-800={active && variant === "editor" && !dragging}
  class:text-zinc-100={active}
  class:border-transparent={!active && !dragging && !dragOver}
  class:text-zinc-400={!active}
  class:hover:bg-zinc-800={!active && !dragging}
  class:hover:text-zinc-200={!active && variant === "terminal"}
  class:cursor-grab={dragKey !== null && !dragging}
  class:border-indigo-400={dragOver && !dragging}
  class:bg-zinc-700={dragOver && !dragging}
  role="tab"
  aria-selected={active}
  draggable={dragKey !== null}
  tabindex={0}
  onclick={onActivate}
  onkeydown={onTabKeydown}
  {title}
  use:draggable={{
    key: dragKey ?? "",
    onStart: (_key, event) => {
      if (dragKey === null) return false;
      // Don't start a tab drag from the close button.
      if (onCloseButton(event)) return false;
      onTabDragStart(dragKey);
      return true;
    },
    onEnd: () => {
      onTabDragEnd();
    },
  }}
  use:droppable={{
    onDragOver: (event) => dragKey !== null && onTabDragOver(dragKey, event),
    onDrop: () => {
      if (dragKey !== null) onTabDrop(dragKey);
    },
    onDragLeave: () => {
      onTabDragLeave();
    },
  }}
>
  {@render children?.()}
  <button
    class="rounded p-0.5 text-zinc-500 hover:bg-zinc-700 hover:text-zinc-200"
    onclick={(event) => {
      event.stopPropagation();
      onClose();
    }}
    title={closeTitle}
  >
    <XIcon size={variant === "terminal" ? "14" : "11"} />
  </button>
</div>
