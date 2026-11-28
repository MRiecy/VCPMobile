/**
 * turnJumpRailController — 右侧悬浮轮次跳转轨的教学与状态控制器
 *
 * 供教学引导引擎（turn-jump-rail）与 TurnJumpRail / TurnDirectorySheet 共享：
 * - 强制保持悬浮轨道常亮（屏蔽空闲自动淡出）；
 * - 驱动演示擦滑轨迹（自适应循环擦滑 / 滑至顶部松手跳转）；
 * - 同步对话目录抽屉开关状态与当前可用轮次数。
 */
import { ref } from 'vue';

export type TurnJumpRailDemoMode = 'none' | 'scrub-loop' | 'scrub-to-top';

export const turnJumpRailForceAwake = ref(false);
export const turnJumpRailDirectoryOpen = ref(false);
export const turnJumpRailDemoMode = ref<TurnJumpRailDemoMode>('none');
export const turnJumpRailDemoProgress = ref<number | null>(null);
export const turnJumpRailDemoLifted = ref(false);
export const turnJumpRailTurnCount = ref(0);
export const turnJumpRailDisabled = ref(true);

export function setTurnJumpRailForceAwake(awake: boolean): void {
  turnJumpRailForceAwake.value = awake;
}

export function setTurnJumpRailDirectoryOpen(open: boolean): void {
  turnJumpRailDirectoryOpen.value = open;
}

export function setTurnJumpRailDemoMode(mode: TurnJumpRailDemoMode): void {
  turnJumpRailDemoMode.value = mode;
}

export function resetTurnJumpRailGuideState(): void {
  turnJumpRailDemoMode.value = 'none';
  turnJumpRailDemoProgress.value = null;
  turnJumpRailDemoLifted.value = false;
  turnJumpRailForceAwake.value = false;
  turnJumpRailDirectoryOpen.value = false;
}
