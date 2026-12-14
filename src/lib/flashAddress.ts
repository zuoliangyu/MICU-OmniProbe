/** 只接受完整十六进制文本，避免按非法字符前的地址执行操作。 */
export function parseFlashHex(input: string): number | undefined {
  const text = input.trim();
  if (!/^(?:0x)?[0-9a-f]+$/i.test(text)) return undefined;
  const value = Number.parseInt(text, 16);
  return Number.isSafeInteger(value) ? value : undefined;
}
