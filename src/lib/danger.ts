/**
 * @file High-risk terminal command guard matcher.
 *
 * Evaluates a submitted command line against the user's configured
 * `DangerGuardConfig` regular expressions before Enter is forwarded to the
 * remote shell.
 */

import type { DangerGuardConfig } from "./protocol";

/** Compile one pattern safely, converting Rust-style leading `(?i)` into the
 *  JavaScript `i` flag so the server's default patterns work identically in the
 *  browser without throwing on invalid user regexes. */
function compilePattern(raw: string): RegExp | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  let flags = "i";
  let source = trimmed;
  if (source.startsWith("(?i)")) {
    source = source.slice(4);
    flags = "i";
  }
  try {
    return new RegExp(source, flags);
  } catch {
    return null;
  }
}

/** Return the first matched danger pattern string if `command` should require
 *  explicit operator confirmation, or `null` when allowed directly. */
export function matchDangerCommand(
  command: string,
  config: DangerGuardConfig | null | undefined,
  isProd: boolean,
): string | null {
  if (!config || !config.enabled) return null;
  if (config.prodOnly && !isProd) return null;
  const text = command.trim();
  if (!text) return null;
  for (const raw of config.patterns) {
    const re = compilePattern(raw);
    if (re && re.test(text)) {
      return raw;
    }
  }
  return null;
}
