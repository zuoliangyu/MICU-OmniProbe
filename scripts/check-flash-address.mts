import assert from "node:assert/strict";
import { parseFlashHex } from "../src/lib/flashAddress.ts";

assert.equal(parseFlashHex(" 0X0800aBCd "), 0x0800abcd);
assert.equal(parseFlashHex("0000"), 0);
assert.equal(parseFlashHex("ffffFFFF"), 0xffffffff);
for (const invalid of ["", "0x", "-1", "0x0001_0000", "12 34", "11G", "0x1000KB", "20000000000000"]) {
  assert.equal(parseFlashHex(invalid), undefined, invalid);
}
