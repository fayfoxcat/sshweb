/** Join a POSIX base path and a name (as used by the file manager view). */
export function joinPath(base: string, name: string): string {
  if (base === "/") return `/${name}`;
  return `${base}/${name}`;
}

/** Parent directory of a POSIX path. */
export function parentOf(p: string): string {
  const trimmed = p.replace(/\/+$/, "");
  const idx = trimmed.lastIndexOf("/");
  if (idx <= 0) return "/";
  return trimmed.slice(0, idx);
}

/** Last path segment (file / directory name). */
export function basename(p: string): string {
  return p.split("/").pop() || p;
}

/** Split a typed path into the directory to list and the segment being
 *  completed — the shape a path-bar autocomplete needs.
 *
 *  `"/var/lo"` → `{ dir: "/var", prefix: "lo" }`; `"/var/"` → `{ dir: "/var",
 *  prefix: "" }` — a **trailing slash lists that directory itself** and
 *  completes an empty segment, which is what keeps the dropdown usable right
 *  after a completion (a completion always appends a slash, so without this
 *  it would immediately re-offer the same name instead of the new level);
 *  `"lo"` (no slash yet) → `{ dir: "/", prefix: "lo" }`, so a relative-looking
 *  draft still completes against the filesystem root the bar navigates in. A
 *  trailing `~` is **not** expanded here: the SFTP layer takes absolute paths
 *  only, and the draft is turned into one before the request. */
export function splitCompletion(draft: string): {
  dir: string;
  prefix: string;
} {
  const text = draft.trim();
  const trimmed = text.replace(/\/+$/, "");
  if (trimmed === "") return { dir: "/", prefix: "" };
  if (text.length !== trimmed.length) return { dir: trimmed, prefix: "" };
  const idx = trimmed.lastIndexOf("/");
  if (idx === -1) return { dir: "/", prefix: trimmed };
  const dir = idx === 0 ? "/" : trimmed.slice(0, idx);
  return { dir, prefix: trimmed.slice(idx + 1) };
}
