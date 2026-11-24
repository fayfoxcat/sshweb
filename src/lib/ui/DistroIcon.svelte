<!-- @component 28 px distribution logo for a server row.

  The artwork comes from `static/distro/<id>.svg` (extracted by
  `.doc/tmp-extract-icons.py` from the reference page). `distroIconUrl` also
  resolves an unknown/stale id to the Tux fallback, so this never renders a
  broken image and callers need no `{#if}` around it.

  An `<img>` rather than inlined SVG on purpose: the SVGs carry their own
  fill colours and some embed a rasterised PNG, so inlining them would also
  pull their ids/gradients into the document and let two rows of the same
  distro collide. -->
<script lang="ts">
  import { DISTRO_ICON_PX, distroIconUrl, distroTitle } from "$lib/distro";
  import type { WsSystemInfo } from "$lib/protocol";

  interface Props {
    /** Probe result; `null` / absent renders the fallback (Tux) icon. */
    system?: WsSystemInfo | null;
    /** Extra classes for the wrapper (spacing/opacity from the caller). */
    class?: string;
  }

  let { system = null, class: extra = "" }: Props = $props();

  let src = $derived(distroIconUrl(system));
  let title = $derived(distroTitle(system));
</script>

<img
  {src}
  alt={title || "Linux"}
  title={title || undefined}
  width={DISTRO_ICON_PX}
  height={DISTRO_ICON_PX}
  class="shrink-0 select-none object-contain {extra}"
  style:width="{DISTRO_ICON_PX}px"
  style:height="{DISTRO_ICON_PX}px"
  draggable="false"
/>
