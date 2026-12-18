import { persisted } from "svelte-persisted-store";
import {
  DEFAULT_FONT_SIZE,
  DEFAULT_SCROLLBACK,
  FONT_SIZE_MAX,
  FONT_SIZE_MIN,
  SCROLLBACK_MAX,
  STORAGE_KEY_SETTINGS,
} from "./constants";
import themes, { defaultTheme, type ThemeName } from "./ui/themes";
import { normalizeShortcuts, type TerminalShortcuts } from "./shortcuts";
import { derived, type Readable } from "svelte/store";

export type Settings = {
  theme: ThemeName;
  scrollback: number;
  fontSize: number;
  /** Stamp the submit time after each command run in the terminal (见坑 99). */
  commandTime: boolean;
  /** Terminal-scoped customizable keyboard shortcuts. */
  shortcuts: TerminalShortcuts;
};

const storedSettings = persisted<Partial<Settings>>(STORAGE_KEY_SETTINGS, {});

/** A persisted store for settings of the current user. */
export const settings: Readable<Settings> = derived(
  storedSettings,
  ($storedSettings) => {
    // Do some validation on all of the stored settings.
    let theme = $storedSettings.theme;
    if (!theme || !Object.hasOwn(themes, theme)) {
      theme = defaultTheme;
    }

    let scrollback = $storedSettings.scrollback;
    if (
      typeof scrollback !== "number" ||
      !Number.isFinite(scrollback) ||
      scrollback < 0
    ) {
      scrollback = DEFAULT_SCROLLBACK;
    }
    // Clamped, like `fontSize` below: the upper bound is what keeps a
    // hand-edited / pasted value from making xterm allocate an absurd buffer
    // per terminal. The lower bound (>= 0) is kept above.
    scrollback = Math.min(SCROLLBACK_MAX, scrollback);

    // Clamped, not rejected: a value stored by an older/hand-edited build must
    // not be able to make the terminal unusable (a 0 made every row overlap).
    let fontSize = $storedSettings.fontSize;
    if (typeof fontSize !== "number" || !Number.isFinite(fontSize)) {
      fontSize = DEFAULT_FONT_SIZE;
    }
    fontSize = Math.min(
      FONT_SIZE_MAX,
      Math.max(FONT_SIZE_MIN, Math.round(fontSize)),
    );

    // On by default, and only an explicit `false` turns it off: a stored value
    // that is missing or hand-edited to junk must not silently disable it.
    const commandTime =
      typeof $storedSettings.commandTime === "boolean"
        ? $storedSettings.commandTime
        : true;

    const shortcuts = normalizeShortcuts($storedSettings.shortcuts);

    return {
      theme,
      scrollback,
      fontSize,
      commandTime,
      shortcuts,
    };
  },
);

export function updateSettings(values: Partial<Settings>) {
  storedSettings.update((settings) => ({ ...settings, ...values }));
}
