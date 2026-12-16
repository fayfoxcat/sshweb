/**
 * @file Zero-dependency QR Code SVG encoder (ISO/IEC 18004, Byte mode,
 * Error Correction Level L, Versions 1–10) used to render TOTP `otpauth://`
 * enrollment QR codes without adding any npm dependency.
 */

// Error Correction Level L table for Versions 1..10:
// [totalCodewords, ecCodewordsPerBlock, group1Blocks, group1Data, group2Blocks, group2Data]
const VERSION_INFO_L: ReadonlyArray<
  readonly [number, number, number, number, number, number]
> = [
  [0, 0, 0, 0, 0, 0], // unused index 0
  [26, 7, 1, 19, 0, 0], // V1  (21x21)  cap 17 bytes
  [44, 10, 1, 34, 0, 0], // V2  (25x25)  cap 32 bytes
  [70, 15, 1, 55, 0, 0], // V3  (29x29)  cap 53 bytes
  [100, 20, 1, 80, 0, 0], // V4  (33x33)  cap 78 bytes
  [134, 26, 1, 108, 0, 0], // V5  (37x37)  cap 106 bytes
  [172, 18, 2, 68, 0, 0], // V6  (41x41)  cap 134 bytes
  [196, 20, 2, 78, 0, 0], // V7  (45x45)  cap 154 bytes
  [242, 24, 2, 97, 0, 0], // V8  (49x49)  cap 192 bytes
  [292, 30, 2, 116, 0, 0], // V9  (53x53)  cap 230 bytes
  [346, 18, 2, 68, 2, 69], // V10 (57x57)  cap 271 bytes
];

const ALIGNMENT_CENTERS: ReadonlyArray<readonly number[]> = [
  [],
  [],
  [6, 18],
  [6, 22],
  [6, 26],
  [6, 30],
  [6, 34],
  [6, 22, 38],
  [6, 24, 42],
  [6, 26, 46],
  [6, 28, 50],
];

// GF(256) with primitive polynomial 0x11d
const GF_EXP = new Uint8Array(512);
const GF_LOG = new Uint8Array(256);
{
  let x = 1;
  for (let i = 0; i < 255; i++) {
    GF_EXP[i] = x;
    GF_LOG[x] = i;
    x <<= 1;
    if (x & 0x100) x ^= 0x11d;
  }
  for (let i = 255; i < 512; i++) GF_EXP[i] = GF_EXP[i - 255];
}

function gfMul(a: number, b: number): number {
  if (a === 0 || b === 0) return 0;
  return GF_EXP[GF_LOG[a] + GF_LOG[b]];
}

function rsGeneratorPoly(degree: number): Uint8Array {
  let poly = new Uint8Array([1]);
  for (let i = 0; i < degree; i++) {
    const next = new Uint8Array(poly.length + 1);
    const root = GF_EXP[i];
    for (let j = 0; j < poly.length; j++) {
      next[j] ^= poly[j];
      next[j + 1] ^= gfMul(poly[j], root);
    }
    poly = next;
  }
  return poly;
}

function rsRemainder(data: Uint8Array, ecLen: number): Uint8Array {
  const gen = rsGeneratorPoly(ecLen);
  const rem = new Uint8Array(ecLen);
  for (const byte of data) {
    const factor = byte ^ rem[0];
    rem.copyWithin(0, 1);
    rem[ecLen - 1] = 0;
    if (factor !== 0) {
      for (let i = 0; i < ecLen; i++) {
        rem[i] ^= gfMul(gen[i + 1], factor);
      }
    }
  }
  return rem;
}

function chooseVersion(byteLen: number): number {
  for (let v = 1; v <= 10; v++) {
    const [, , b1, d1, b2, d2] = VERSION_INFO_L[v];
    const totalDataBytes = b1 * d1 + b2 * d2;
    const countBits = v < 10 ? 8 : 16;
    const neededBits = 4 + countBits + byteLen * 8;
    if (neededBits <= totalDataBytes * 8) return v;
  }
  throw new Error("QR payload too long");
}

function encodeDataCodewords(bytes: Uint8Array, version: number): Uint8Array {
  const [, , b1, d1, b2, d2] = VERSION_INFO_L[version];
  const totalData = b1 * d1 + b2 * d2;
  const bits: number[] = [];
  const pushBits = (val: number, len: number) => {
    for (let i = len - 1; i >= 0; i--) bits.push((val >>> i) & 1);
  };
  // Byte mode indicator = 0100
  pushBits(0b0100, 4);
  pushBits(bytes.length, version < 10 ? 8 : 16);
  for (const b of bytes) pushBits(b, 8);
  // Terminator (up to 4 zero bits)
  const capBits = totalData * 8;
  const term = Math.min(4, capBits - bits.length);
  for (let i = 0; i < term; i++) bits.push(0);
  // Pad to byte boundary
  while (bits.length % 8 !== 0) bits.push(0);
  const out = new Uint8Array(totalData);
  const byteCount = bits.length / 8;
  for (let i = 0; i < byteCount; i++) {
    let v = 0;
    for (let b = 0; b < 8; b++) v = (v << 1) | bits[i * 8 + b];
    out[i] = v;
  }
  // Alternating pad bytes 0xEC, 0x11
  for (let i = byteCount, toggle = 0; i < totalData; i++, toggle ^= 1) {
    out[i] = toggle === 0 ? 0xec : 0x11;
  }
  return out;
}

function interleaveCodewords(data: Uint8Array, version: number): Uint8Array {
  const [totalCw, ecPerBlock, b1, d1, b2, d2] = VERSION_INFO_L[version];
  const dataBlocks: Uint8Array[] = [];
  const ecBlocks: Uint8Array[] = [];
  let offset = 0;
  for (let i = 0; i < b1; i++) {
    const blk = data.subarray(offset, offset + d1);
    offset += d1;
    dataBlocks.push(blk);
    ecBlocks.push(rsRemainder(blk, ecPerBlock));
  }
  for (let i = 0; i < b2; i++) {
    const blk = data.subarray(offset, offset + d2);
    offset += d2;
    dataBlocks.push(blk);
    ecBlocks.push(rsRemainder(blk, ecPerBlock));
  }
  const out = new Uint8Array(totalCw);
  let idx = 0;
  const maxDataLen = Math.max(d1, d2);
  for (let i = 0; i < maxDataLen; i++) {
    for (const blk of dataBlocks) {
      if (i < blk.length) out[idx++] = blk[i];
    }
  }
  for (let i = 0; i < ecPerBlock; i++) {
    for (const blk of ecBlocks) {
      out[idx++] = blk[i];
    }
  }
  return out;
}

function bchFormatInfo(mask: number): number {
  // EC level L = 01
  const data = (0b01 << 3) | mask;
  let rem = data << 10;
  const poly = 0b10100110111;
  for (let i = 4; i >= 0; i--) {
    if (rem & (1 << (i + 10))) rem ^= poly << i;
  }
  return ((data << 10) | rem) ^ 0b101010000010010;
}

function bchVersionInfo(version: number): number {
  let rem = version << 12;
  const poly = 0b1111100100101;
  for (let i = 5; i >= 0; i--) {
    if (rem & (1 << (i + 12))) rem ^= poly << i;
  }
  return (version << 12) | rem;
}

function buildMatrix(text: string): { size: number; modules: Uint8Array } {
  const bytes = new TextEncoder().encode(text);
  const version = chooseVersion(bytes.length);
  const size = version * 4 + 17;
  const codewords = interleaveCodewords(
    encodeDataCodewords(bytes, version),
    version,
  );

  // 0 = empty, 1 = light function, 2 = dark function
  const func = new Uint8Array(size * size);
  const setFunc = (r: number, c: number, dark: boolean) => {
    if (r >= 0 && r < size && c >= 0 && c < size) {
      func[r * size + c] = dark ? 2 : 1;
    }
  };

  // Finder patterns + separators
  const drawFinder = (tr: number, tc: number) => {
    for (let dr = -1; dr <= 7; dr++) {
      for (let dc = -1; dc <= 7; dc++) {
        const r = tr + dr;
        const c = tc + dc;
        if (r < 0 || r >= size || c < 0 || c >= size) continue;
        const dist = Math.max(Math.abs(dr - 3), Math.abs(dc - 3));
        const dark = dist !== 2 && dist !== 4;
        setFunc(r, c, dark);
      }
    }
  };
  drawFinder(0, 0);
  drawFinder(0, size - 7);
  drawFinder(size - 7, 0);

  // Timing patterns
  for (let i = 8; i < size - 8; i++) {
    setFunc(6, i, i % 2 === 0);
    setFunc(i, 6, i % 2 === 0);
  }

  // Alignment patterns
  const centers = ALIGNMENT_CENTERS[version];
  for (const cr of centers) {
    for (const cc of centers) {
      if (func[cr * size + cc] !== 0) continue;
      for (let dr = -2; dr <= 2; dr++) {
        for (let dc = -2; dc <= 2; dc++) {
          const dist = Math.max(Math.abs(dr), Math.abs(dc));
          setFunc(cr + dr, cc + dc, dist !== 1);
        }
      }
    }
  }

  // Reserve format info + dark module
  for (let i = 0; i <= 8; i++) {
    if (func[8 * size + i] === 0) setFunc(8, i, false);
    if (func[i * size + 8] === 0) setFunc(i, 8, false);
  }
  for (let i = 0; i < 8; i++) {
    setFunc(8, size - 1 - i, false);
    setFunc(size - 1 - i, 8, false);
  }
  setFunc(size - 8, 8, true);

  // Version info (version >= 7)
  if (version >= 7) {
    const vbits = bchVersionInfo(version);
    for (let i = 0; i < 18; i++) {
      const dark = ((vbits >>> i) & 1) === 1;
      const r = Math.floor(i / 3);
      const c = size - 11 + (i % 3);
      setFunc(r, c, dark);
      setFunc(c, r, dark);
    }
  }

  // Place data bits in zigzag columns
  const base = new Uint8Array(size * size);
  for (let i = 0; i < func.length; i++) {
    base[i] = func[i] === 2 ? 1 : 0;
  }
  let bitIdx = 0;
  const totalBits = codewords.length * 8;
  for (let right = size - 1; right >= 1; right -= 2) {
    if (right === 6) right = 5;
    const upward = ((right + 1) & 2) === 0;
    for (let step = 0; step < size; step++) {
      const r = upward ? size - 1 - step : step;
      for (let dx = 0; dx < 2; dx++) {
        const c = right - dx;
        if (func[r * size + c] !== 0) continue;
        let bit = 0;
        if (bitIdx < totalBits) {
          bit = (codewords[bitIdx >>> 3] >>> (7 - (bitIdx & 7))) & 1;
          bitIdx++;
        }
        base[r * size + c] = bit;
      }
    }
  }

  const maskFn = (mask: number, r: number, c: number): boolean => {
    switch (mask) {
      case 0:
        return (r + c) % 2 === 0;
      case 1:
        return r % 2 === 0;
      case 2:
        return c % 3 === 0;
      case 3:
        return (r + c) % 3 === 0;
      case 4:
        return (Math.floor(r / 2) + Math.floor(c / 3)) % 2 === 0;
      case 5:
        return ((r * c) % 2) + ((r * c) % 3) === 0;
      case 6:
        return (((r * c) % 2) + ((r * c) % 3)) % 2 === 0;
      default:
        return (((r + c) % 2) + ((r * c) % 3)) % 2 === 0;
    }
  };

  const writeFormat = (grid: Uint8Array, mask: number) => {
    const bits = bchFormatInfo(mask);
    for (let i = 0; i <= 5; i++) grid[i * size + 8] = (bits >>> i) & 1;
    grid[7 * size + 8] = (bits >>> 6) & 1;
    grid[8 * size + 8] = (bits >>> 7) & 1;
    grid[8 * size + 7] = (bits >>> 8) & 1;
    for (let i = 9; i < 15; i++) grid[8 * size + (14 - i)] = (bits >>> i) & 1;
    for (let i = 0; i < 8; i++)
      grid[8 * size + (size - 1 - i)] = (bits >>> i) & 1;
    for (let i = 8; i < 15; i++)
      grid[(size - 15 + i) * size + 8] = (bits >>> i) & 1;
  };

  const score = (grid: Uint8Array): number => {
    let pen = 0;
    let darkCount = 0;
    for (let r = 0; r < size; r++) {
      let runLen = 1;
      let prev = grid[r * size];
      darkCount += prev;
      for (let c = 1; c < size; c++) {
        const cur = grid[r * size + c];
        darkCount += cur;
        if (cur === prev) {
          runLen++;
          if (runLen === 5) pen += 3;
          else if (runLen > 5) pen += 1;
        } else {
          prev = cur;
          runLen = 1;
        }
      }
    }
    for (let c = 0; c < size; c++) {
      let runLen = 1;
      let prev = grid[c];
      for (let r = 1; r < size; r++) {
        const cur = grid[r * size + c];
        if (cur === prev) {
          runLen++;
          if (runLen === 5) pen += 3;
          else if (runLen > 5) pen += 1;
        } else {
          prev = cur;
          runLen = 1;
        }
      }
    }
    const ratio = Math.abs((darkCount * 100) / (size * size) - 50);
    pen += Math.floor(ratio / 5) * 10;
    return pen;
  };

  let bestGrid = base;
  let bestScore = Infinity;
  for (let mask = 0; mask < 8; mask++) {
    const cand = new Uint8Array(base);
    for (let r = 0; r < size; r++) {
      for (let c = 0; c < size; c++) {
        if (func[r * size + c] === 0 && maskFn(mask, r, c)) {
          cand[r * size + c] ^= 1;
        }
      }
    }
    writeFormat(cand, mask);
    const s = score(cand);
    if (s < bestScore) {
      bestScore = s;
      bestGrid = cand;
    }
  }
  return { size, modules: bestGrid };
}

/** Render `text` as a self-contained crisp SVG QR code (with 4-module quiet
 *  zone) ready for `{@html qrToSvg(uri)}` or `<img>` data URI. */
export function qrToSvg(text: string): string {
  const { size, modules } = buildMatrix(text);
  const quiet = 4;
  const full = size + quiet * 2;
  const parts: string[] = [];
  for (let r = 0; r < size; r++) {
    for (let c = 0; c < size; c++) {
      if (modules[r * size + c]) {
        parts.push(`M${c + quiet},${r + quiet}h1v1h-1z`);
      }
    }
  }
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${full} ${full}" shape-rendering="crispEdges" class="w-full h-full"><rect width="100%" height="100%" fill="#ffffff"/><path d="${parts.join("")}" fill="#09090b"/></svg>`;
}
