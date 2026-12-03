<script module lang="ts">
  /** Open dialogs in **open order**: the last id is the topmost one.
   *
   *  Every instance listens for Escape (via `svelte:window`), but only the
   *  topmost one may react. Without this, one keypress closed *every* open
   *  dialog at once — a nested PromptDialog over the server form also closed
   *  the form behind it and lost the half-typed configuration. */
  const openDialogs: number[] = [];
  let nextDialogId = 0;

  function newDialogId(): number {
    return ++nextDialogId;
  }

  function registerDialog(id: number) {
    unregisterDialog(id);
    openDialogs.push(id);
  }

  function unregisterDialog(id: number) {
    const index = openDialogs.indexOf(id);
    if (index >= 0) openDialogs.splice(index, 1);
  }

  function isTopDialog(id: number): boolean {
    return openDialogs.length > 0 && openDialogs[openDialogs.length - 1] === id;
  }
</script>

<script lang="ts">
  import { tick } from "svelte";
  import { fade, scale } from "svelte/transition";
  import type { Snippet } from "svelte";

  import { lang, t } from "$lib/i18n";

  import Portal from "./Portal.svelte";

  interface Props {
    /** Whether the dialog is shown. When false nothing is rendered. */
    open?: boolean;
    /** Called on close (Esc, backdrop click). */
    onClose?: () => void;
    /** Stacking order (replaces the old headlessui dialog-stack context). */
    z?: number;
    /** Width/layout classes for the panel wrapper. */
    panelClass?: string;
    /** Inline style for the panel wrapper (e.g. pixel max-width). */
    panelStyle?: string;
    children?: Snippet;
  }

  let {
    open = false,
    onClose = () => {},
    z = 50,
    panelClass = "w-full",
    panelStyle = "",
    children,
  }: Props = $props();

  const dialogId = newDialogId();
  let panelEl = $state<HTMLDivElement>();
  /** Id of the element that labels this dialog (`aria-labelledby`), when the
   *  panel content contains a heading. */
  let labelledBy = $state("");
  /** Element focused before the dialog opened; refocused when it closes. */
  let returnFocusTo: HTMLElement | null = null;

  function keydown(event: KeyboardEvent) {
    if (!open || event.key !== "Escape") return;
    // Only the topmost dialog reacts: a nested dialog must not also close the
    // one it was opened from (its form content would be lost).
    if (!isTopDialog(dialogId)) return;
    event.preventDefault();
    onClose();
  }

  /** Focusable descendants of the panel that are actually rendered. */
  function focusableInPanel(): HTMLElement[] {
    if (!panelEl) return [];
    const selector =
      'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';
    return Array.from(panelEl.querySelectorAll<HTMLElement>(selector)).filter(
      (el) => el.getClientRects().length > 0,
    );
  }

  /** Keep Tab / Shift+Tab inside the panel (the dialog is modal). */
  function onPanelKeydown(event: KeyboardEvent) {
    if (event.key !== "Tab" || !panelEl) return;
    const items = focusableInPanel();
    if (items.length === 0) {
      event.preventDefault();
      panelEl.focus();
      return;
    }
    const first = items[0];
    const last = items[items.length - 1];
    const active = document.activeElement;
    // Focus sitting on the panel itself counts as "not on a control": either
    // direction must jump to an edge of the panel's focusable list.
    const inside =
      active instanceof HTMLElement &&
      active !== panelEl &&
      panelEl.contains(active);
    if (event.shiftKey) {
      if (!inside || active === first) {
        event.preventDefault();
        last.focus();
      }
    } else if (!inside || active === last) {
      event.preventDefault();
      first.focus();
    }
  }

  // Register/unregister on `open`, and move/restore focus around the dialog.
  $effect(() => {
    if (!open) return;
    registerDialog(dialogId);
    returnFocusTo =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;

    let cancelled = false;
    void tick().then(() => {
      const panel = panelEl;
      if (cancelled || !panel) return;
      // Label the dialog by its heading (DialogShell renders the title as an
      // <h3>). Done here so the a11y attributes stay owned by this component;
      // a heading without text (a dialog with no title) is not a label.
      const heading = panel.querySelector<HTMLElement>(
        "h1, h2, h3, h4, h5, h6",
      );
      if (heading?.textContent?.trim()) {
        if (!heading.id) heading.id = `dialog-title-${dialogId}`;
        labelledBy = heading.id;
      }
      // A field may already have claimed focus while the dialog was opening
      // (PromptDialog focuses its input); don't steal it back.
      if (panel.contains(document.activeElement)) return;
      const [firstFocusable] = focusableInPanel();
      (firstFocusable ?? panel).focus();
    });

    return () => {
      cancelled = true;
      const wasTop = isTopDialog(dialogId);
      unregisterDialog(dialogId);
      // Closing a dialog that is not on top must not pull focus out of the
      // dialog above it.
      if (!wasTop) return;
      const target = returnFocusTo;
      returnFocusTo = null;
      if (target && target.isConnected) target.focus();
    };
  });
</script>

<svelte:window onkeydown={keydown} />

{#if open}
  <Portal>
    <div
      class="fixed inset-0 flex items-center justify-center"
      style="z-index:{z}"
    >
      <!-- Backdrop (a real <button> so the click is keyboard-reachable and no
           a11y handler is required). Clicking it closes the dialog; the panel
           sits above it so panel clicks never reach it. -->
      <button
        type="button"
        class="absolute inset-0 cursor-default bg-black/40"
        style="border:0;padding:0"
        aria-label={t($lang, "common.close")}
        tabindex="-1"
        onclick={onClose}
        transition:fade={{ duration: 150 }}>&#8203;</button
      >
      <div
        bind:this={panelEl}
        class="{panelClass} relative"
        style={panelStyle}
        role="dialog"
        aria-modal="true"
        aria-labelledby={labelledBy || undefined}
        tabindex="-1"
        onkeydown={onPanelKeydown}
        transition:scale={{ start: 0.95, duration: 150 }}
      >
        {@render children?.()}
      </div>
    </div>
  </Portal>
{/if}
