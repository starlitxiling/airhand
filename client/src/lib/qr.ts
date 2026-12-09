// 零外部依赖 ISO/IEC 18004 标准二维码矩阵编码器（Byte 模式，ECC Level L，支持 Version 1~12，最高 367 字节 UTF-8）。
// 用于离线实时生成 iPad / 平板 Safari 无线扩展副屏扫码连接二维码 SVG。

interface VersionSpec {
  version: number;
  totalData: number;
  eccPerBlock: number;
  blocks1: number;
  dataPerBlock1: number;
  blocks2: number;
  dataPerBlock2: number;
  align: number[];
}

const VERSIONS_L: VersionSpec[] = [
  { version: 1, totalData: 19, eccPerBlock: 7, blocks1: 1, dataPerBlock1: 19, blocks2: 0, dataPerBlock2: 0, align: [] },
  { version: 2, totalData: 34, eccPerBlock: 10, blocks1: 1, dataPerBlock1: 34, blocks2: 0, dataPerBlock2: 0, align: [6, 18] },
  { version: 3, totalData: 55, eccPerBlock: 15, blocks1: 1, dataPerBlock1: 55, blocks2: 0, dataPerBlock2: 0, align: [6, 22] },
  { version: 4, totalData: 80, eccPerBlock: 20, blocks1: 1, dataPerBlock1: 80, blocks2: 0, dataPerBlock2: 0, align: [6, 26] },
  { version: 5, totalData: 108, eccPerBlock: 26, blocks1: 1, dataPerBlock1: 108, blocks2: 0, dataPerBlock2: 0, align: [6, 30] },
  { version: 6, totalData: 136, eccPerBlock: 18, blocks1: 2, dataPerBlock1: 68, blocks2: 0, dataPerBlock2: 0, align: [6, 34] },
  { version: 7, totalData: 156, eccPerBlock: 20, blocks1: 2, dataPerBlock1: 78, blocks2: 0, dataPerBlock2: 0, align: [6, 22, 38] },
  { version: 8, totalData: 194, eccPerBlock: 24, blocks1: 2, dataPerBlock1: 97, blocks2: 0, dataPerBlock2: 0, align: [6, 24, 42] },
  { version: 9, totalData: 232, eccPerBlock: 30, blocks1: 2, dataPerBlock1: 116, blocks2: 0, dataPerBlock2: 0, align: [6, 26, 46] },
  { version: 10, totalData: 274, eccPerBlock: 18, blocks1: 2, dataPerBlock1: 68, blocks2: 2, dataPerBlock2: 69, align: [6, 28, 50] },
  { version: 11, totalData: 324, eccPerBlock: 20, blocks1: 4, dataPerBlock1: 81, blocks2: 0, dataPerBlock2: 0, align: [6, 30, 54] },
  { version: 12, totalData: 370, eccPerBlock: 24, blocks1: 2, dataPerBlock1: 92, blocks2: 2, dataPerBlock2: 93, align: [6, 32, 58] },
];

const GF_EXP = new Uint8Array(512);
const GF_LOG = new Uint8Array(256);
(() => {
  let x = 1;
  for (let i = 0; i < 255; i++) {
    GF_EXP[i] = x;
    GF_LOG[x] = i;
    x <<= 1;
    if (x & 0x100) x ^= 0x11d;
  }
  for (let i = 255; i < 512; i++) GF_EXP[i] = GF_EXP[i - 255];
})();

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

function rsRemainder(data: Uint8Array, degree: number): Uint8Array {
  const gen = rsGeneratorPoly(degree);
  const rem = new Uint8Array(degree);
  for (let i = 0; i < data.length; i++) {
    const factor = data[i] ^ rem[0];
    rem.copyWithin(0, 1);
    rem[degree - 1] = 0;
    if (factor !== 0) {
      for (let j = 0; j < degree; j++) {
        rem[j] ^= gfMul(gen[j + 1], factor);
      }
    }
  }
  return rem;
}

function pickVersion(byteLen: number): VersionSpec {
  for (const spec of VERSIONS_L) {
    const countBits = spec.version <= 9 ? 8 : 16;
    const cap = Math.floor((spec.totalData * 8 - 4 - countBits) / 8);
    if (byteLen <= cap) return spec;
  }
  throw new Error(`QR payload too long (${byteLen} bytes)`);
}

function buildCodewords(payload: Uint8Array, spec: VersionSpec): Uint8Array {
  const bits: number[] = [];
  const pushBits = (val: number, len: number) => {
    for (let i = len - 1; i >= 0; i--) bits.push((val >>> i) & 1);
  };
  // Byte mode indicator = 0100
  pushBits(0b0100, 4);
  pushBits(payload.length, spec.version <= 9 ? 8 : 16);
  for (const b of payload) pushBits(b, 8);

  const maxBits = spec.totalData * 8;
  const term = Math.min(4, maxBits - bits.length);
  pushBits(0, term);
  while (bits.length % 8 !== 0) bits.push(0);

  const data = new Uint8Array(spec.totalData);
  for (let i = 0; i < bits.length / 8; i++) {
    let v = 0;
    for (let b = 0; b < 8; b++) v = (v << 1) | bits[i * 8 + b];
    data[i] = v;
  }
  const pads = [0xec, 0x11];
  for (let i = bits.length / 8, p = 0; i < spec.totalData; i++, p ^= 1) {
    data[i] = pads[p];
  }

  const dataBlocks: Uint8Array[] = [];
  const eccBlocks: Uint8Array[] = [];
  let offset = 0;
  for (let i = 0; i < spec.blocks1; i++) {
    const blk = data.slice(offset, offset + spec.dataPerBlock1);
    offset += spec.dataPerBlock1;
    dataBlocks.push(blk);
    eccBlocks.push(rsRemainder(blk, spec.eccPerBlock));
  }
  for (let i = 0; i < spec.blocks2; i++) {
    const blk = data.slice(offset, offset + spec.dataPerBlock2);
    offset += spec.dataPerBlock2;
    dataBlocks.push(blk);
    eccBlocks.push(rsRemainder(blk, spec.eccPerBlock));
  }

  const totalLen = spec.totalData + (spec.blocks1 + spec.blocks2) * spec.eccPerBlock;
  const out = new Uint8Array(totalLen);
  let pos = 0;
  const maxDataLen = Math.max(spec.dataPerBlock1, spec.dataPerBlock2);
  for (let col = 0; col < maxDataLen; col++) {
    for (const blk of dataBlocks) {
      if (col < blk.length) out[pos++] = blk[col];
    }
  }
  for (let col = 0; col < spec.eccPerBlock; col++) {
    for (const blk of eccBlocks) out[pos++] = blk[col];
  }
  return out;
}

function formatBitsL(mask: number): number {
  // ECC Level L = 01
  const data = (0b01 << 3) | mask;
  let rem = data << 10;
  for (let i = 14; i >= 10; i--) {
    if ((rem >>> i) & 1) rem ^= 0x537 << (i - 10);
  }
  return ((data << 10) | rem) ^ 0x5412;
}

function versionBits(ver: number): number {
  let rem = ver << 12;
  for (let i = 17; i >= 12; i--) {
    if ((rem >>> i) & 1) rem ^= 0x1f25 << (i - 12);
  }
  return (ver << 12) | rem;
}

function maskBit(mask: number, r: number, c: number): boolean {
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
}

function penaltyScore(grid: Uint8Array, size: number): number {
  let score = 0;
  const at = (r: number, c: number) => grid[r * size + c];

  // Rule 1 & 3 (rows & cols)
  const pat1 = [1, 0, 1, 1, 1, 0, 1, 0, 0, 0, 0];
  const pat2 = [0, 0, 0, 0, 1, 0, 1, 1, 1, 0, 1];
  for (let i = 0; i < size; i++) {
    let runR = 1;
    let runC = 1;
    for (let j = 1; j < size; j++) {
      if (at(i, j) === at(i, j - 1)) {
        runR++;
        if (runR === 5) score += 3;
        else if (runR > 5) score += 1;
      } else {
        runR = 1;
      }
      if (at(j, i) === at(j - 1, i)) {
        runC++;
        if (runC === 5) score += 3;
        else if (runC > 5) score += 1;
      } else {
        runC = 1;
      }
    }
    for (let j = 0; j <= size - 11; j++) {
      let mR1 = true, mR2 = true, mC1 = true, mC2 = true;
      for (let k = 0; k < 11; k++) {
        const vr = at(i, j + k);
        const vc = at(j + k, i);
        if (vr !== pat1[k]) mR1 = false;
        if (vr !== pat2[k]) mR2 = false;
        if (vc !== pat1[k]) mC1 = false;
        if (vc !== pat2[k]) mC2 = false;
      }
      if (mR1 || mR2) score += 40;
      if (mC1 || mC2) score += 40;
    }
  }
  // Rule 2 (2x2 blocks)
  for (let r = 0; r < size - 1; r++) {
    for (let c = 0; c < size - 1; c++) {
      const v = at(r, c);
      if (v === at(r, c + 1) && v === at(r + 1, c) && v === at(r + 1, c + 1)) score += 3;
    }
  }
  // Rule 4 (dark ratio)
  let dark = 0;
  for (let i = 0; i < grid.length; i++) if (grid[i]) dark++;
  const pct = (dark * 100) / grid.length;
  const k = Math.floor(Math.abs(pct - 50) / 5);
  score += k * 10;
  return score;
}

export interface QrMatrix {
  size: number;
  modules: Uint8Array;
}

export function encodeQrMatrix(text: string): QrMatrix {
  const payload = new TextEncoder().encode(text);
  const spec = pickVersion(payload.length);
  const size = spec.version * 4 + 17;
  const base = new Uint8Array(size * size);
  const isFunc = new Uint8Array(size * size);

  const setFunc = (r: number, c: number, dark: boolean) => {
    if (r < 0 || r >= size || c < 0 || c >= size) return;
    base[r * size + c] = dark ? 1 : 0;
    isFunc[r * size + c] = 1;
  };

  const drawFinder = (top: number, left: number) => {
    for (let dr = -1; dr <= 7; dr++) {
      for (let dc = -1; dc <= 7; dc++) {
        const inOuter = dr >= 0 && dr <= 6 && dc >= 0 && dc <= 6;
        const onBorder = dr === 0 || dr === 6 || dc === 0 || dc === 6;
        const inCore = dr >= 2 && dr <= 4 && dc >= 2 && dc <= 4;
        setFunc(top + dr, left + dc, inOuter && (onBorder || inCore));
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
  const pts = spec.align;
  for (let i = 0; i < pts.length; i++) {
    for (let j = 0; j < pts.length; j++) {
      if ((i === 0 && j === 0) || (i === 0 && j === pts.length - 1) || (i === pts.length - 1 && j === 0)) {
        continue;
      }
      const cr = pts[i];
      const cc = pts[j];
      for (let dr = -2; dr <= 2; dr++) {
        for (let dc = -2; dc <= 2; dc++) {
          const dark = Math.max(Math.abs(dr), Math.abs(dc)) !== 1;
          setFunc(cr + dr, cc + dc, dark);
        }
      }
    }
  }

  // Dark module & reserve format info
  setFunc(4 * spec.version + 9, 8, true);
  for (let i = 0; i < 9; i++) {
    if (!isFunc[8 * size + i]) setFunc(8, i, false);
    if (!isFunc[i * size + 8]) setFunc(i, 8, false);
  }
  for (let i = 0; i < 8; i++) {
    setFunc(8, size - 1 - i, false);
    setFunc(size - 1 - i, 8, false);
  }

  // Version info (v >= 7)
  if (spec.version >= 7) {
    const vb = versionBits(spec.version);
    for (let i = 0; i < 18; i++) {
      const bit = ((vb >>> i) & 1) === 1;
      const a = size - 11 + (i % 3);
      const b = Math.floor(i / 3);
      setFunc(b, a, bit);
      setFunc(a, b, bit);
    }
  }

  const codewords = buildCodewords(payload, spec);
  let bitIdx = 0;
  const totalBits = codewords.length * 8;
  let upward = true;
  for (let right = size - 1; right >= 1; right -= 2) {
    if (right === 6) right = 5;
    for (let step = 0; step < size; step++) {
      const r = upward ? size - 1 - step : step;
      for (let d = 0; d < 2; d++) {
        const c = right - d;
        const idx = r * size + c;
        if (!isFunc[idx]) {
          let dark = false;
          if (bitIdx < totalBits) {
            dark = ((codewords[bitIdx >>> 3] >>> (7 - (bitIdx & 7))) & 1) === 1;
            bitIdx++;
          }
          base[idx] = dark ? 1 : 0;
        }
      }
    }
    upward = !upward;
  }

  const writeFormat = (grid: Uint8Array, mask: number) => {
    const fb = formatBitsL(mask);
    for (let i = 0; i <= 5; i++) grid[8 * size + i] = (fb >>> i) & 1;
    grid[8 * size + 7] = (fb >>> 6) & 1;
    grid[8 * size + 8] = (fb >>> 7) & 1;
    grid[7 * size + 8] = (fb >>> 8) & 1;
    for (let i = 9; i < 15; i++) grid[(14 - i) * size + 8] = (fb >>> i) & 1;

    for (let i = 0; i < 8; i++) grid[8 * size + (size - 1 - i)] = (fb >>> i) & 1;
    for (let i = 8; i < 15; i++) grid[(size - 15 + i) * size + 8] = (fb >>> i) & 1;
    grid[(4 * spec.version + 9) * size + 8] = 1;
  };

  let bestGrid = base;
  let bestScore = Infinity;
  for (let mask = 0; mask < 8; mask++) {
    const candidate = new Uint8Array(base);
    for (let r = 0; r < size; r++) {
      for (let c = 0; c < size; c++) {
        const idx = r * size + c;
        if (!isFunc[idx] && maskBit(mask, r, c)) candidate[idx] ^= 1;
      }
    }
    writeFormat(candidate, mask);
    const sc = penaltyScore(candidate, size);
    if (sc < bestScore) {
      bestScore = sc;
      bestGrid = candidate;
    }
  }

  return { size, modules: bestGrid };
}

/** 生成紧凑的 SVG `<path d="...">` 路径（包含 4 格标准白色静区坐标） */
export function qrSvgPath(matrix: QrMatrix, quiet = 4): { viewBox: string; d: string } {
  const total = matrix.size + quiet * 2;
  const parts: string[] = [];
  for (let r = 0; r < matrix.size; r++) {
    let c = 0;
    while (c < matrix.size) {
      if (matrix.modules[r * matrix.size + c]) {
        let run = 1;
        while (c + run < matrix.size && matrix.modules[r * matrix.size + c + run]) run++;
        parts.push(`M${c + quiet} ${r + quiet}h${run}v1h-${run}z`);
        c += run;
      } else {
        c++;
      }
    }
  }
  return { viewBox: `0 0 ${total} ${total}`, d: parts.join("") };
}
