/**
 * 指引谓词辅助工具
 *
 * 供各指引定义在 predicate 中进行低开销状态检查。
 */

/**
 * 统计非 system 消息是否达到指定数量（到达阈值即早停，避免全数组 .filter() 分配）。
 */
export function hasAtLeastNonSystemMessages(
  messages: ReadonlyArray<{ role?: string }>,
  minCount: number,
): boolean {
  if (minCount <= 0) return true;
  let count = 0;
  for (let i = 0; i < messages.length; i += 1) {
    if (messages[i].role !== 'system') {
      count += 1;
      if (count >= minCount) return true;
    }
  }
  return false;
}
