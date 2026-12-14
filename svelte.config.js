import adapter from "@sveltejs/adapter-static";
import preprocess from "svelte-preprocess";

/** Mount point of the app (`config.kit.paths.base`).
 *
 *  **Defaults to `""`** (the binary serves at the site root, which is how it has
 *  always been deployed). A sub-path deployment still needs no rebuild: with
 *  SvelteKit's default `paths.relative`, the static shell derives its base from
 *  `location`, so the same binary works both at `http://host:40009/` and behind
 *  `location /terminal/` (see `src/lib/base.ts` and 已知坑 125).
 *
 *  Set `SSHWEB_BASE=/terminal` to pin the prefix **at build time** instead —
 *  useful when the shell is served at a path whose depth the prerendered HTML
 *  cannot infer (or if `paths.relative` is ever turned off). The value must be
 *  `""` or a `/`-prefixed path without a trailing slash (SvelteKit validates
 *  this itself too).
 */
const base = process.env.SSHWEB_BASE ?? "";

if (base !== "" && (!base.startsWith("/") || base.endsWith("/"))) {
  throw new Error(
    `SSHWEB_BASE must be "" or start with "/" and not end with "/" (got "${base}")`,
  );
}

/** @type {import('@sveltejs/kit').Config} */
const config = {
  // Consult https://github.com/sveltejs/svelte-preprocess
  // for more information about preprocessors
  preprocess: [
    preprocess({
      postcss: true,
    }),
  ],

  kit: {
    paths: { base },

    adapter: adapter({
      // `/` is prerendered to `index.html`; unknown-route SPA fallback is
      // served by the Rust embed layer (web/embed.rs::SPA_SHELL = index.html),
      // so the adapter needs no own `fallback` copy (avoids emitting a dead
      // `spa.html` that embed.rs never serves). `paths.base` does not change
      // the layout of `build/`: the shell still lands at `build/index.html`
      // and the assets at `build/_app/…`, which is what the binary expects.
      precompress: true,
    }),
  },
};

export default config;
