/** Mount point of the whole app (`config.kit.paths.base`, set in
 *  `svelte.config.js` from `SSHWEB_BASE`).
 *
 *  The binary can be served at the site root or behind a reverse proxy at a
 *  sub-path (`/terminal/`). SvelteKit already prefixes every asset it emits and
 *  the client router strips the prefix before matching routes — but the URLs
 *  **this app builds itself** (`/api/…`, the WebSocket path, SFTP download
 *  links, `/distro/…` icons) are root-absolute, so they must go through
 *  {@link withBase}. A bare `"/api/…"` silently hits the proxy's root and lands
 *  on whatever else is mounted there (已知坑 125).
 */
import { base } from "$app/paths";

/** The configured prefix without a trailing slash (`""` when mounted at the
 *  site root). Read at runtime: SvelteKit derives it from `location` for the
 *  static `paths.relative` build, so one binary works at both mount points. */
export const BASE: string = base;

/** Prefix a root-absolute app path with {@link BASE}.
 *
 *  `path` must start with `/`; the result is safe to hand to `fetch`, to an
 *  `<a href>`, or to `Srocket` (which turns a leading `/` into `ws(s)://host…`).
 */
export function withBase(path: string): string {
  return `${BASE}${path}`;
}
