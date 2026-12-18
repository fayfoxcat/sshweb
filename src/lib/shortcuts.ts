/**
 * @file Customizable terminal-scoped keyboard shortcuts (search, record,
 * export log, split pane, broadcast input).
 *
 * Bindings are stored in canonical `+`-separated form such as `"Ctrl+Shift+F"`
 * (empty string `""` = unbound). All matching runs strictly inside xterm's
 * `attachCustomKeyEventHandler`, so shortcuts never hijack browser/dialog/form
 * inputs outside the terminal.
 */

export type TerminalShortcutAction =
  "search" | "record" | "exportLog" | "split" | "broadcast";

export type TerminalShortcuts = Record<TerminalShortcutAction, string>;

export const TERMINAL_SHORTCUT_ACTIONS: readonly TerminalShortcutAction[] = [
  "search",
  "record",
  "exportLog",
  "split",
  "broadcast",
];

export const DEFAULT_TERMINAL_SHORTCUTS: TerminalShortcuts = {
  search: "Ctrl+Shift+F",
  record: "Ctrl+Shift+R",
  exportLog: "Ctrl+Shift+E",
  split: "Ctrl+Shift+D",
  broadcast: "Ctrl+Shift+B",
};

const MODIFIER_KEYS = new Set([
  "Control",
  "Shift",
  "Alt",
  "Meta",
  "OS",
  "CapsLock",
  "NumLock",
  "ScrollLock",
]);

/** Extract a stable key token from a KeyboardEvent, preferring physical
 *  `KeyA`/`Digit0` codes so Shift/Alt doesn't mutate the character. */
function keyTokenFromEvent(event: KeyboardEvent): string | null {
  if (MODIFIER_KEYS.has(event.key)) return null;
  if (event.code?.startsWith("Key") && event.code.length === 4) {
    return event.code.slice(3).toUpperCase();
  }
  if (event.code?.startsWith("Digit") && event.code.length === 6) {
    return event.code.slice(5);
  }
  if (/^F([1-9]|1[0-2])$/.test(event.key)) {
    return event.key.toUpperCase();
  }
  if (event.key === " ") return "Space";
  if (event.key.length === 1) return event.key.toUpperCase();
  return event.key;
}

/** Convert a keydown event into a canonical shortcut string (e.g.
 *  `"Ctrl+Shift+F"`), or `null` if it is a lone modifier or has no Ctrl/Alt/Meta
 *  modifier (plain keys and Shift+letter must stay usable for shell typing). */
export function eventToShortcut(event: KeyboardEvent): string | null {
  const key = keyTokenFromEvent(event);
  if (!key) return null;
  const isFnKey = /^F([1-9]|1[0-2])$/.test(key);
  if (!event.ctrlKey && !event.altKey && !event.metaKey && !isFnKey) {
    return null;
  }
  const parts: string[] = [];
  if (event.ctrlKey) parts.push("Ctrl");
  if (event.altKey) parts.push("Alt");
  if (event.shiftKey) parts.push("Shift");
  if (event.metaKey) parts.push("Meta");
  parts.push(key);
  return parts.join("+");
}

type ParsedBinding = {
  ctrl: boolean;
  alt: boolean;
  shift: boolean;
  meta: boolean;
  key: string;
};

function parseBinding(binding: string): ParsedBinding | null {
  const trimmed = binding.trim();
  if (!trimmed) return null;
  const parts = trimmed
    .split("+")
    .map((p) => p.trim())
    .filter(Boolean);
  if (parts.length === 0) return null;
  const parsed: ParsedBinding = {
    ctrl: false,
    alt: false,
    shift: false,
    meta: false,
    key: "",
  };
  for (let i = 0; i < parts.length; i++) {
    const p = parts[i];
    const lower = p.toLowerCase();
    if (i < parts.length - 1) {
      if (lower === "ctrl" || lower === "control") parsed.ctrl = true;
      else if (lower === "alt" || lower === "option") parsed.alt = true;
      else if (lower === "shift") parsed.shift = true;
      else if (lower === "meta" || lower === "cmd" || lower === "command")
        parsed.meta = true;
    } else {
      parsed.key = p.length === 1 ? p.toUpperCase() : p;
    }
  }
  return parsed.key ? parsed : null;
}

/** Check whether `event` matches the canonical `binding` string. */
export function matchesShortcut(
  event: KeyboardEvent,
  binding: string,
): boolean {
  const parsed = parseBinding(binding);
  if (!parsed) return false;
  const key = keyTokenFromEvent(event);
  if (!key) return false;
  return (
    event.ctrlKey === parsed.ctrl &&
    event.altKey === parsed.alt &&
    event.shiftKey === parsed.shift &&
    event.metaKey === parsed.meta &&
    key.toUpperCase() === parsed.key.toUpperCase()
  );
}

/** Find which terminal action (if any) matches `event` under `shortcuts`. */
export function matchTerminalShortcut(
  event: KeyboardEvent,
  shortcuts: TerminalShortcuts,
): TerminalShortcutAction | null {
  for (const action of TERMINAL_SHORTCUT_ACTIONS) {
    const binding = shortcuts[action];
    if (binding && matchesShortcut(event, binding)) {
      return action;
    }
  }
  return null;
}

/** Normalize a partial/persisted shortcuts record, keeping explicit `""`
 *  (unbound) intact while filling missing keys from defaults. */
export function normalizeShortcuts(
  raw?: Partial<TerminalShortcuts> | null,
): TerminalShortcuts {
  const out = { ...DEFAULT_TERMINAL_SHORTCUTS };
  if (!raw || typeof raw !== "object") return out;
  for (const action of TERMINAL_SHORTCUT_ACTIONS) {
    const val = raw[action];
    if (typeof val === "string") {
      out[action] = val.trim();
    }
  }
  return out;
}
