/** Encodings offered in the file editor. */
export const ENCODINGS = [
  "utf-8",
  "gbk",
  "gb2312",
  "big5",
  "shift_jis",
  "utf-16le",
  "utf-16be",
  "latin1",
] as const;
export type Encoding = (typeof ENCODINGS)[number];

/** Server-supported terminal transcodings: the editor encodings minus the
 *  UTF-16 variants (remote terminals must actually run the encoding, and
 *  UTF-16 is not suitable for terminal I/O). Derived from `ENCODINGS` so the
 *  two lists cannot drift. */
export const TERMINAL_ENCODINGS = ENCODINGS.filter(
  (enc) => enc !== "utf-16le" && enc !== "utf-16be",
);

type LegacyMbcs = "gbk" | "gb2312" | "big5" | "shift_jis";
type ByteRange = readonly [number, number];

const MBCS_SPECS: Record<
  LegacyMbcs,
  {
    decoder: string;
    singles?: readonly ByteRange[];
    leads: readonly ByteRange[];
    trails: readonly ByteRange[];
  }
> = {
  gbk: {
    decoder: "gbk",
    singles: [[0x80, 0x80]],
    leads: [[0x81, 0xfe]],
    trails: [
      [0x40, 0x7e],
      [0x80, 0xfe],
    ],
  },
  gb2312: {
    decoder: "gbk",
    leads: [[0xa1, 0xfe]],
    trails: [[0xa1, 0xfe]],
  },
  big5: {
    decoder: "big5",
    leads: [[0x81, 0xfe]],
    trails: [
      [0x40, 0x7e],
      [0xa1, 0xfe],
    ],
  },
  shift_jis: {
    decoder: "shift_jis",
    singles: [[0xa1, 0xdf]],
    leads: [
      [0x81, 0x9f],
      [0xe0, 0xfc],
    ],
    trails: [
      [0x40, 0x7e],
      [0x80, 0xfc],
    ],
  },
};

/** Lazily-built Unicode → byte(s) reverse tables derived from the browser's
 *  native WHATWG `TextDecoder`. Keeps `iconv-lite` and its ~250 KB of legacy
 *  codepage tables (plus the `buffer` polyfill) completely out of the bundle
 *  and embedded binary, while staying 100% synchronous and guaranteed to
 *  round-trip with `decodeBytes`. */
const encodeTables = new Map<LegacyMbcs, Map<string, number>>();

function buildReverseTable(enc: LegacyMbcs): Map<string, number> {
  const cached = encodeTables.get(enc);
  if (cached) return cached;

  const spec = MBCS_SPECS[enc];
  const decoder = new TextDecoder(spec.decoder);
  const table = new Map<string, number>();

  // Single-byte non-ASCII entries (e.g. Shift_JIS half-width katakana, GBK €).
  if (spec.singles) {
    const buf = new Uint8Array(1);
    for (const [lo, hi] of spec.singles) {
      for (let b = lo; b <= hi; b++) {
        buf[0] = b;
        const ch = decoder.decode(buf);
        if (ch.length > 0 && !ch.includes("\uFFFD") && !table.has(ch)) {
          table.set(ch, b);
        }
      }
    }
  }

  // Batch-decode every valid lead×trail pair separated by NUL so the browser's
  // native decoder does the table walk in a single call (~2–3 ms once).
  let pairs = 0;
  for (const [l0, l1] of spec.leads) {
    for (const [t0, t1] of spec.trails) {
      pairs += (l1 - l0 + 1) * (t1 - t0 + 1);
    }
  }
  const probe = new Uint8Array(pairs * 3);
  const codes = new Uint16Array(pairs);
  let idx = 0;
  for (const [l0, l1] of spec.leads) {
    for (let lead = l0; lead <= l1; lead++) {
      for (const [t0, t1] of spec.trails) {
        for (let trail = t0; trail <= t1; trail++) {
          const p = idx * 3;
          probe[p] = lead;
          probe[p + 1] = trail;
          probe[p + 2] = 0;
          codes[idx] = (lead << 8) | trail;
          idx++;
        }
      }
    }
  }

  const decoded = decoder.decode(probe).split("\0");
  for (let i = 0; i < idx; i++) {
    const ch = decoded[i];
    if (ch && !ch.includes("\uFFFD") && !table.has(ch)) {
      table.set(ch, codes[i]);
    }
  }

  encodeTables.set(enc, table);
  return table;
}

/** Decode bytes into text using the given encoding (native `TextDecoder` /
 *  ISO-8859-1). */
export function decodeBytes(data: Uint8Array, enc: string): string {
  if (enc === "latin1") {
    let out = "";
    for (let i = 0; i < data.length; i += 0x8000) {
      out += String.fromCharCode(...data.subarray(i, i + 0x8000));
    }
    return out;
  }
  try {
    return new TextDecoder(enc).decode(data);
  } catch {
    return new TextDecoder("utf-8").decode(data);
  }
}

/** Create a stateful streaming decoder for progressive file reads so multi-byte
 *  characters split across chunk boundaries (64 KiB first chunk, 256 KiB after)
 *  decode cleanly. */
export function createStreamDecoder(
  enc: string,
): (chunk: Uint8Array, done: boolean) => string {
  if (enc === "latin1") {
    return (chunk) => decodeBytes(chunk, "latin1");
  }
  let decoder: TextDecoder;
  try {
    decoder = new TextDecoder(enc);
  } catch {
    decoder = new TextDecoder("utf-8");
  }
  return (chunk, done) => decoder.decode(chunk, { stream: !done });
}

/** Encode text into bytes using the given encoding. */
export function encodeText(text: string, enc: string): Uint8Array {
  if (enc === "utf-8") return new TextEncoder().encode(text);

  if (enc === "latin1") {
    const out = new Uint8Array(text.length);
    for (let i = 0; i < text.length; i++) {
      const code = text.charCodeAt(i);
      out[i] = code <= 0xff ? code : 0x3f;
    }
    return out;
  }

  if (enc === "utf-16le" || enc === "utf-16be") {
    const out = new Uint8Array(text.length * 2);
    const le = enc === "utf-16le";
    for (let i = 0; i < text.length; i++) {
      const code = text.charCodeAt(i);
      out[i * 2] = le ? code & 0xff : code >> 8;
      out[i * 2 + 1] = le ? code >> 8 : code & 0xff;
    }
    return out;
  }

  if (enc in MBCS_SPECS) {
    const table = buildReverseTable(enc as LegacyMbcs);
    const out: number[] = [];
    for (const ch of text) {
      const code = ch.charCodeAt(0);
      if (ch.length === 1 && code < 0x80) {
        out.push(code);
        continue;
      }
      const mapped = table.get(ch);
      if (mapped === undefined) {
        out.push(0x3f); // '?'
      } else if (mapped <= 0xff) {
        out.push(mapped);
      } else {
        out.push(mapped >> 8, mapped & 0xff);
      }
    }
    return new Uint8Array(out);
  }

  return new TextEncoder().encode(text);
}
