const JUSTFLOAT_TAIL = [0x00, 0x00, 0x80, 0x7f] as const;
const MAX_PENDING_BYTES = 64 * 1024;

export interface JustFloatChunkResult {
  frames: number[][];
  pending: number[];
  invalidFrames: number;
}

export function parseJustFloatChunk(data: number[], pending: number[] = []): JustFloatChunkResult {
  const bytes = pending.concat(data);
  const frames: number[][] = [];
  let invalidFrames = 0;
  let frameStart = 0;
  let cursor = 0;
  let candidate = -1;
  let lastCandidate = -1;
  let candidateCount = 0;

  while (cursor + JUSTFLOAT_TAIL.length <= bytes.length) {
    if (!matchesTail(bytes, cursor)) {
      cursor += 1;
      continue;
    }

    const payloadLength = cursor - frameStart;
    if (payloadLength % 4 !== 0) {
      // 跨两个 float 也可能出现帧尾字节。先找完原有边界，只记录疑似错位的帧尾。
      if (candidate < 0 || (cursor - lastCandidate) % 4 !== 0) {
        candidate = cursor;
        candidateCount = 0;
      }
      lastCandidate = cursor;
      candidateCount++;
      cursor += JUSTFLOAT_TAIL.length;
      continue;
    }
    candidate = -1;
    candidateCount = 0;
    if (cursor > frameStart) {
      frames.push(decodeFloat32Le(bytes, frameStart, cursor));
    } else {
      invalidFrames += 1;
    }

    cursor += JUSTFLOAT_TAIL.length;
    frameStart = cursor;
  }

  // 无对齐帧尾且至少三个候选位置相差 4 的倍数，首个视作坏帧结尾，按新边界重放后续帧。
  if (candidateCount >= 3) {
    invalidFrames += 1;
    frameStart = candidate + JUSTFLOAT_TAIL.length;
    for (cursor = frameStart; cursor <= lastCandidate; cursor += 4) {
      if (!matchesTail(bytes, cursor)) continue;
      if (cursor > frameStart) frames.push(decodeFloat32Le(bytes, frameStart, cursor));
      else invalidFrames += 1;
      frameStart = cursor + JUSTFLOAT_TAIL.length;
    }
  }

  let nextPending = bytes.slice(frameStart);
  if (nextPending.length > MAX_PENDING_BYTES) {
    nextPending = nextPending.slice(-(JUSTFLOAT_TAIL.length - 1));
    invalidFrames += 1;
  }

  return { frames, pending: nextPending, invalidFrames };
}

function matchesTail(bytes: number[], offset: number): boolean {
  return JUSTFLOAT_TAIL.every((value, index) => bytes[offset + index] === value);
}

function decodeFloat32Le(bytes: number[], start: number, end: number): number[] {
  const payload = Uint8Array.from(bytes.slice(start, end));
  const view = new DataView(payload.buffer);
  const values: number[] = [];

  for (let offset = 0; offset < payload.byteLength; offset += 4) {
    values.push(view.getFloat32(offset, true));
  }

  return values;
}
