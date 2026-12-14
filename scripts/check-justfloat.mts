import assert from "node:assert/strict";
import { parseJustFloatChunk } from "../src/lib/parseJustFloat.ts";

const tail = [0x00, 0x00, 0x80, 0x7f];

function frame(...values: number[]): number[] {
  const bytes = new Uint8Array(values.length * 4);
  const view = new DataView(bytes.buffer);
  values.forEach((value, index) => view.setFloat32(index * 4, value, true));
  return [...bytes, ...tail];
}

const splitPacket = frame(1.25, -2.5);
const splitAt = splitPacket.length - 2;
const first = parseJustFloatChunk(splitPacket.slice(0, splitAt));
assert.equal(first.frames.length, 0);
const second = parseJustFloatChunk(splitPacket.slice(splitAt), first.pending);
assert.deepEqual(second.frames, [[1.25, -2.5]]);

const joined = parseJustFloatChunk([...frame(3), ...frame(4, 5)]);
assert.deepEqual(joined.frames, [[3], [4, 5]]);
assert.equal(joined.pending.length, 0);

const tenChannels = Array.from({ length: 10 }, (_, index) => index + 0.5);
assert.deepEqual(parseJustFloatChunk(frame(...tenChannels)).frames, [tenChannels]);

const crossBoundary = frame(0, 0.998046875);
for (let split = 0; split < crossBoundary.length; split++) {
  const partial = parseJustFloatChunk(crossBoundary.slice(0, split));
  assert.equal(partial.invalidFrames, 0);
  const complete = parseJustFloatChunk(crossBoundary.slice(split), partial.pending);
  assert.deepEqual(complete.frames, [[0, 0.998046875]], "跨两个 float 的字节序列不应被当成帧尾");
  assert.equal(complete.invalidFrames, 0);
  assert.deepEqual(complete.pending, []);
}

const malformed = parseJustFloatChunk([0x01, 0x02, ...tail]);
assert.equal(malformed.frames.length, 0);
assert.equal(malformed.invalidFrames, 0, "单个未对齐的帧尾也可能是合法数据片段");
const recovered = parseJustFloatChunk([...frame(3), ...frame(4)], malformed.pending);
assert.equal(recovered.invalidFrames, 1);
assert.deepEqual(recovered.frames, [[3], [4]]);
assert.equal(parseJustFloatChunk(tail).invalidFrames, 1);

const repeated = [0, 0.998046875, 0, 0.998046875];
const many = [...repeated, ...repeated];
assert.deepEqual(parseJustFloatChunk(frame(...many)).frames, [many], "完整帧的对齐帧尾优先于重复的未对齐候选");
const repeatedPacket = frame(...repeated);
for (let split = 1; split < repeatedPacket.length; split++) {
  const partial = parseJustFloatChunk(repeatedPacket.slice(0, split));
  const complete = parseJustFloatChunk(repeatedPacket.slice(split), partial.pending);
  assert.deepEqual([...partial.frames, ...complete.frames], [repeated]);
  assert.equal(partial.invalidFrames + complete.invalidFrames, 0);
}

console.log("JustFloat 流式解析检查通过");
