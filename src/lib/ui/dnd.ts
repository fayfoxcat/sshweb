/** @file HTML5 drag-and-drop actions shared by the file manager
 *  (move-into-folder), the server list, and the terminal/editor tab strips.
 *
 *  `createReorderDnd` provides live FLIP-ready reordering: while an item is
 *  dragged across siblings, `preview` holds the live candidate order so
 *  Svelte's `animate:flip` smoothly glides neighboring items into their new
 *  positions in real time. Dropping commits the preview order; cancelling
 *  clears `preview` and smoothly animates everything back. */

import { get, writable } from "svelte/store";

export type ReorderAxis = "x" | "y";

/** Reorder `items` according to an optional live `preview` id sequence. Items
 *  added after the drag started are appended; removed items are ignored. */
export function applyPreviewOrder<Item, Id extends string | number>(
  items: readonly Item[],
  getId: (item: Item) => Id,
  preview: readonly Id[] | null,
): Item[] {
  if (!preview || preview.length === 0) return items as Item[];
  const byId = new Map<Id, Item>();
  for (const item of items) byId.set(getId(item), item);
  const out: Item[] = [];
  for (const id of preview) {
    const item = byId.get(id);
    if (item !== undefined) {
      out.push(item);
      byId.delete(id);
    }
  }
  for (const rest of byId.values()) out.push(rest);
  return out;
}

/** Drag-to-reorder state machine with live FLIP preview shared by the server
 *  list and the terminal/editor tab strips. */
export function createReorderDnd<T extends string | number>(
  axis: ReorderAxis = "x",
) {
  const source = writable<T | null>(null);
  const over = writable<T | null>(null);
  const preview = writable<T[] | null>(null);

  // Cooldown prevents swap oscillation when two adjacent items have unequal
  // widths/heights (after a swap the pointer can still touch the tail of the
  // wider sibling while the FLIP transition is mid-flight).
  let lastSwapTarget: T | null = null;
  let lastSwapAt = 0;
  const SWAP_COOLDOWN_MS = 190;

  function clear() {
    source.set(null);
    over.set(null);
    preview.set(null);
    lastSwapTarget = null;
    lastSwapAt = 0;
  }

  return {
    source,
    over,
    preview,
    /** Begin dragging `id`, snapshotting the current item order for live FLIP preview. */
    start(id: T, currentOrder: readonly T[]) {
      source.set(id);
      over.set(null);
      preview.set([...currentOrder]);
      lastSwapTarget = null;
      lastSwapAt = 0;
    },
    /** Drag ended without drop (or after drop): clear drag state so a cancelled
     *  drag smoothly animates back to the committed order. */
    end() {
      clear();
    },
    /** Handle `dragover` on target `id`. Returns `true` whenever a reorder drag
     *  is active (including over the dragged item's own live slot so the cursor
     *  stays "move" rather than flashing "no-drop"). */
    overTarget(id: T, event?: DragEvent): boolean {
      const from = get(source);
      if (from === null) {
        over.set(null);
        return false;
      }
      if (from === id) {
        over.set(null);
        return true;
      }
      over.set(id);

      const current = get(preview);
      if (!current) return true;
      const fromIdx = current.indexOf(from);
      const toIdx = current.indexOf(id);
      if (fromIdx === -1 || toIdx === -1) return true;

      const now = performance.now();
      if (id === lastSwapTarget && now - lastSwapAt < SWAP_COOLDOWN_MS) {
        return true;
      }

      // Directional threshold: require the pointer to cross partway into the
      // target along the drag axis before swapping, making motion feel natural.
      const el = event?.currentTarget as HTMLElement | null | undefined;
      if (event && el) {
        const rect = el.getBoundingClientRect();
        const movingForward = fromIdx < toIdx;
        if (axis === "x") {
          const ratio =
            rect.width > 0 ? (event.clientX - rect.left) / rect.width : 0.5;
          if (movingForward && ratio < 0.3) return true;
          if (!movingForward && ratio > 0.7) return true;
        } else {
          const ratio =
            rect.height > 0 ? (event.clientY - rect.top) / rect.height : 0.5;
          if (movingForward && ratio < 0.3) return true;
          if (!movingForward && ratio > 0.7) return true;
        }
      }

      const next = [...current];
      next.splice(fromIdx, 1);
      next.splice(toIdx, 0, from);
      preview.set(next);
      lastSwapTarget = id;
      lastSwapAt = now;
      return true;
    },
    /** Move the dragged item to the end of the live preview (when hovering empty
     *  trailing space in the container). */
    moveToEnd(): boolean {
      const from = get(source);
      if (from === null) return false;
      const current = get(preview);
      if (!current) return true;
      const fromIdx = current.indexOf(from);
      if (fromIdx !== -1 && fromIdx !== current.length - 1) {
        const next = [...current];
        next.splice(fromIdx, 1);
        next.push(from);
        preview.set(next);
        lastSwapTarget = null;
        lastSwapAt = performance.now();
      }
      return true;
    },
    /** Pointer left a drop target: clear its highlight. */
    leave() {
      over.set(null);
    },
    /** Consume the drag and return `{ from, order }` (the final live order),
     *  or `null` when no drag is active. */
    drop(): { from: T; order: T[] } | null {
      const from = get(source);
      const order = get(preview);
      clear();
      if (from === null || !order) return null;
      return { from, order };
    },
  };
}

/** Make an element a drag source. `onStart` records the source state before
 *  the browser begins the drag (returning `false` aborts the drag, e.g. when
 *  it began on a button inside the element); `onEnd` runs on `dragend` (after
 *  a successful drop or a cancel) to clear drag state. */
export function draggable(
  node: HTMLElement,
  opts: {
    key: string;
    onStart(key: string, event: DragEvent): boolean | void;
    onEnd(): void;
  },
) {
  const onDragStart = (event: DragEvent) => {
    const allow = opts.onStart(opts.key, event);
    if (allow === false) {
      event.preventDefault();
      return;
    }
    if (event.dataTransfer) {
      event.dataTransfer.effectAllowed = "move";
      event.dataTransfer.setData("text/plain", opts.key);
    }
  };
  // Stable wrapper (like `droppable`): `update()` is called on every Svelte
  // re-render with a fresh inline object, so listeners must not be bound to a
  // specific `opts` identity or the old one would keep firing / never be
  // removed.
  const onDragEnd = () => opts.onEnd();
  node.addEventListener("dragstart", onDragStart);
  node.addEventListener("dragend", onDragEnd);
  return {
    update(next: typeof opts) {
      opts = next;
    },
    destroy() {
      node.removeEventListener("dragstart", onDragStart);
      node.removeEventListener("dragend", onDragEnd);
    },
  };
}

/** Make an element a drop target. `onDragOver` decides whether the drop is
 *  allowed (returning `true` also shows the "move" cursor) and sets its own
 *  hover highlight; `onDrop` performs the action; `onDragLeave` clears the
 *  highlight. */
export function droppable(
  node: HTMLElement,
  opts: {
    onDragOver(event: DragEvent): boolean;
    onDrop(event: DragEvent): void;
    onDragLeave(): void;
  },
) {
  // `dragenter` must be prevented too: the browser only paints the drop
  // cursor for a target whose `dragenter` was handled — otherwise a fast drag
  // over a small target (like the file manager's ".." up row) shows the
  // no-drop cursor even though the subsequent `drop` still works.
  const accept = (event: DragEvent) => {
    if (!opts.onDragOver(event)) return false;
    event.preventDefault();
    if (event.dataTransfer) event.dataTransfer.dropEffect = "move";
    return true;
  };
  const onDragEnter = (event: DragEvent) => {
    accept(event);
  };
  const onDragOver = (event: DragEvent) => {
    accept(event);
  };
  const onDrop = (event: DragEvent) => {
    event.preventDefault();
    event.stopPropagation();
    opts.onDrop(event);
  };
  // Wrap `dragleave` in a stable closure so `update()` doesn't strand the
  // initial listener on unmount or invoke a stale callback.
  const onDragLeave = () => opts.onDragLeave();
  node.addEventListener("dragenter", onDragEnter);
  node.addEventListener("dragover", onDragOver);
  node.addEventListener("drop", onDrop);
  node.addEventListener("dragleave", onDragLeave);
  return {
    update(next: typeof opts) {
      opts = next;
    },
    destroy() {
      node.removeEventListener("dragenter", onDragEnter);
      node.removeEventListener("dragover", onDragOver);
      node.removeEventListener("drop", onDrop);
      node.removeEventListener("dragleave", onDragLeave);
    },
  };
}
