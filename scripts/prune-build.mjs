/**
 * Prune redundant precompressed copies from `build/` before `rust-embed` packs
 * the directory into the `sshweb` binary.
 *
 * `@sveltejs/adapter-static` with `precompress: true` emits three copies of
 * every compressible file: plain, `.gz`, and `.br`. Embedding all three bloats
 * the binary by ~3 MB. Because `crates/sshweb-server/src/web/embed.rs` serves
 * `.gz` zero-copy to gzip-capable clients (all browsers) and transparently
 * decompresses `.gz` with `flate2` for plain clients (`curl`, probes), only
 * the `.gz` copy is needed when it exists; `.br` and the plain duplicate are
 * removed. Uncompressed assets (e.g. `.woff2` fonts) are kept untouched.
 */
import { readdirSync, rmSync, statSync } from "node:fs";
import { join } from "node:path";

const BUILD_DIR = "build";

function walk(dir) {
  const entries = readdirSync(dir);
  const files = new Set();
  for (const name of entries) {
    const full = join(dir, name);
    if (statSync(full).isDirectory()) {
      walk(full);
    } else {
      files.add(name);
    }
  }
  for (const name of files) {
    if (name.endsWith(".br")) {
      rmSync(join(dir, name));
    } else if (files.has(`${name}.gz`)) {
      rmSync(join(dir, name));
    }
  }
}

walk(BUILD_DIR);
