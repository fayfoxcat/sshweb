<!-- @component Modal prompting for `{{var}}` / `{{var:default}}` template
     variables before typing a command snippet into the active terminal. -->
<script lang="ts">
  import { TextCursorInputIcon, XIcon } from "$lib/icons";

  import { lang, t } from "$lib/i18n";
  import { renderSnippetTemplate, type SnippetVar } from "$lib/snippets";
  import Dialog from "./Dialog.svelte";

  interface Props {
    open: boolean;
    command: string;
    vars: SnippetVar[];
    onConfirm: (rendered: string) => void;
    onClose: () => void;
  }

  let { open, command, vars, onConfirm, onClose }: Props = $props();

  let values = $state<Record<string, string>>({});

  $effect(() => {
    if (open) {
      const init: Record<string, string> = {};
      for (const v of vars) init[v.name] = v.defaultValue;
      values = init;
    }
  });

  let preview = $derived(renderSnippetTemplate(command, values));

  function submit(event: SubmitEvent) {
    event.preventDefault();
    onConfirm(preview);
  }
</script>

<Dialog {open} {onClose} z={75} panelClass="w-full max-w-lg px-4">
  <form
    class="w-full rounded-lg border border-zinc-700 bg-zinc-900 p-5 shadow-2xl"
    onsubmit={submit}
  >
    <div class="flex items-center justify-between gap-2">
      <div class="flex items-center gap-2">
        <TextCursorInputIcon size="16" class="text-sky-400" />
        <h3 class="text-sm font-medium text-zinc-100">
          {t($lang, "snippet.varTitle")}
        </h3>
      </div>
      <button
        type="button"
        class="rounded p-1 text-zinc-400 hover:bg-zinc-700 hover:text-zinc-100"
        onclick={onClose}
        title={t($lang, "common.close")}
      >
        <XIcon size="15" />
      </button>
    </div>

    <div class="mt-4 space-y-3">
      {#each vars as v (v.name)}
        <label class="flex flex-col gap-1 text-xs">
          <span class="font-mono text-zinc-300">{v.name}</span>
          <input
            type="text"
            class="rounded border border-zinc-700 bg-zinc-950 px-2.5 py-1.5 font-mono text-xs text-zinc-100 outline-none focus:border-indigo-500"
            value={values[v.name] ?? ""}
            placeholder={v.defaultValue || v.name}
            oninput={(e) => {
              values = { ...values, [v.name]: e.currentTarget.value };
            }}
          />
        </label>
      {/each}

      <div class="rounded border border-zinc-800 bg-zinc-950 p-2.5">
        <div class="mb-1 text-[11px] text-zinc-500">
          {t($lang, "snippet.varPreview")}
        </div>
        <pre
          class="max-h-28 overflow-auto whitespace-pre-wrap break-all font-mono text-xs text-emerald-300">{preview}</pre>
      </div>
    </div>

    <div class="mt-4 flex justify-end gap-2">
      <button
        type="button"
        class="rounded-md bg-zinc-800 px-3 py-1.5 text-xs text-zinc-300 hover:bg-zinc-700"
        onclick={onClose}
      >
        {t($lang, "common.cancel")}
      </button>
      <button
        type="submit"
        class="rounded-md bg-indigo-600 px-3.5 py-1.5 text-xs font-medium text-white hover:bg-indigo-500"
      >
        {t($lang, "snippet.typeIn")}
      </button>
    </div>
  </form>
</Dialog>
