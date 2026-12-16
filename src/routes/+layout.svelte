<script lang="ts">
  import type { Snippet } from "svelte";

  // The Inter `@font-face` blocks live in `app.css` (latin + latin-ext only);
  // importing `@fontsource-variable/inter` here would ship all seven subsets.
  import "sshx-xterm/css/xterm.css";
  import "../app.css";

  import ToastContainer from "$lib/ui/ToastContainer.svelte";
  import HostKeyDialog from "$lib/ui/HostKeyDialog.svelte";
  import AuthGate from "$lib/ui/AuthGate.svelte";

  let { children }: { children?: Snippet } = $props();

  /** Prevent browser-wide `Ctrl+A` / `Cmd+A` from selecting UI chrome
   *  (sidebars, tooltips, unfocused inputs, server list, dialog labels).
   *  Allowed only when focus is in an active editable field, CodeMirror,
   *  xterm, or the SFTP file list (which handles its own select-all). */
  function onGlobalKeydown(event: KeyboardEvent) {
    if (!(event.ctrlKey || event.metaKey) || event.altKey) return;
    if (event.key !== "a" && event.key !== "A") return;
    const active = document.activeElement;
    if (
      active instanceof HTMLInputElement ||
      active instanceof HTMLTextAreaElement
    ) {
      return;
    }
    if (
      active instanceof HTMLElement &&
      (active.isContentEditable ||
        active.closest(".cm-editor, .xterm, .fm-list"))
    ) {
      return;
    }
    event.preventDefault();
  }
</script>

<svelte:window onkeydown={onGlobalKeydown} />

<ToastContainer />

<!-- One instance for the whole app: any failure path opens it by setting
     `hostKeyPrompt` (已知坑 80). -->
<HostKeyDialog />

<AuthGate>
  {@render children?.()}
</AuthGate>
