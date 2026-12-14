/**
 * @file Distro icons + architecture labels for the server list.
 *
 * Both come from a server-side probe (`crates/sshweb-server/src/sysinfo.rs`):
 * the server normalises `uname -m` into a short arch label and `/etc/os-release`
 * into an icon id, so the browser only has to pick a file and print a string —
 * no machine-string table and no os-release parsing on this side.
 *
 * The icon set lives in `static/distro/<id>.svg` (extracted from the reference
 * page by `.doc/tmp-extract-icons.py`); the id list is generated next to it so
 * a stored id from an older build falls back instead of rendering a broken
 * image.
 */

import { DISTRO_ICON_IDS } from "./distro-icons.generated";
import { withBase } from "./base";
import type { WsSystemInfo } from "./protocol";

/** Icon id list that actually has a file. Generated — see the module header. */
const KNOWN_ICONS = new Set<string>(DISTRO_ICON_IDS);

/** Icon used for an unknown distribution (and for a target we never probed). */
export const FALLBACK_DISTRO_ICON = "tux";

/** The size the server list renders the distro logo at, in CSS pixels.
 *
 *  One constant because the row's vertical rhythm is tuned to it (`py-2` card
 *  with two text lines ≈ 28 px icon), and because the artwork is mixed vector /
 *  rasterised-at-64px: rendering it larger than that would start to blur the
 *  raster ones. */
export const DISTRO_ICON_PX = 28;

/** Resolve a probed value to an icon id that exists in this build. */
export function distroIconId(system: WsSystemInfo | null | undefined): string {
  const id = (system?.distro ?? "").trim().toLowerCase();
  return KNOWN_ICONS.has(id) ? id : FALLBACK_DISTRO_ICON;
}

/** URL of a target's distro logo (`static/distro/<id>.svg` → `/distro/…`),
 *  with the app's mount prefix (已知坑 125). */
export function distroIconUrl(system: WsSystemInfo | null | undefined): string {
  return withBase(`/distro/${distroIconId(system)}.svg`);
}

/** Short architecture label (`x86_64`, `x86`, `ARM64`, …) or `""`. */
export function archLabel(system: WsSystemInfo | null | undefined): string {
  return (system?.arch ?? "").trim();
}

/** Tooltip for the distro logo: the distribution's own name, if it has one. */
export function distroTitle(system: WsSystemInfo | null | undefined): string {
  const name = (system?.distroName ?? "").trim();
  return name;
}

/** Tooltip for the architecture chip: the normalised label plus the raw
 *  `uname -m`, which is what the operator would see in a terminal — showing
 *  both is what makes `ARM` vs `armv7l` explainable. */
export function archTitle(system: WsSystemInfo | null | undefined): string {
  const arch = archLabel(system);
  const machine = (system?.machine ?? "").trim();
  if (!arch) return machine;
  if (
    !machine ||
    machine === arch ||
    machine.toLowerCase() === arch.toLowerCase()
  ) {
    return arch;
  }
  return `${arch} (${machine})`;
}
