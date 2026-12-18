<script lang="ts">
  import type { Snippet } from "svelte";

  import { XIcon } from "$lib/icons";
  import { lang, t } from "$lib/i18n";

  interface Props {
    title?: string;
    message?: string;
    confirmText?: string;
    danger?: boolean;
    /** Optional secondary action between cancel and confirm (e.g. "跳过"). */
    middleText?: string;
    /** Max-width class of the card. The default is the compact confirm shape;
     *  a dialog with a real form in it (the snippet editor) passes a wider
     *  one. Kept a class (not a pixel style) so it stays on the app's scale. */
    widthClass?: string;
    onConfirm?: () => void;
    onMiddle?: () => void;
    onCancel?: () => void;
    children?: Snippet;
  }

  let {
    title = "",
    message = "",
    confirmText = "",
    danger = false,
    middleText = "",
    widthClass = "max-w-sm",
    onConfirm = () => {},
    onMiddle = () => {},
    onCancel = () => {},
    children,
  }: Props = $props();
</script>

<div
  class="relative w-full {widthClass} rounded-lg border border-zinc-700 bg-zinc-900 p-5 shadow-2xl"
>
  <div class="flex items-start justify-between">
    <h3 class="text-base font-medium text-zinc-100">{title}</h3>
    <button
      type="button"
      class="icon-btn"
      onclick={onCancel}
      title={t($lang, "common.close")}
    >
      <XIcon size="16" />
    </button>
  </div>
  {#if message}
    <p class="mt-2 whitespace-pre-line text-sm text-zinc-400">{message}</p>
  {/if}
  {@render children?.()}
  <div class="mt-5 flex justify-end gap-2">
    <button type="button" class="btn-secondary" onclick={onCancel}>
      {t($lang, "common.cancel")}
    </button>
    {#if middleText}
      <button type="button" class="btn-secondary" onclick={onMiddle}>
        {middleText}
      </button>
    {/if}
    <button
      type="button"
      class={danger ? "btn-danger" : "btn-primary"}
      onclick={onConfirm}
    >
      {confirmText}
    </button>
  </div>
</div>
