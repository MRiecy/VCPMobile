/**
 * 教学引导（Coachmark）引擎类型定义
 *
 * 设计约束（见 plan/vcpmobile-guide-tour-research/）：
 * - 步骤推进仅靠卡片按钮（「下一步」/「我知道了」），不检测用户手势；
 * - predicates 必须为纯函数：只读响应式状态、无副作用；
 * - 指引 1–4 步；真实业务（perform）仅在用户点击「下一步」时执行，
 *   末步不配置 perform（「我知道了」是唯一退出出口，无触发时机）。
 */

/** 卡片相对目标的优先方位，Overlay 在空间不足时自动翻转。 */
export type GuidePlacement = 'top' | 'bottom' | 'left' | 'right';

/** 演示动画原语：长按 / 单击 / 右滑 / 纵向拖拽 / 轨道擦滑 / 轨道上滑至顶松手。 */
export type GuideDemo =
  | 'press-hold'
  | 'tap'
  | 'swipe-right'
  | 'drag-vertical'
  | 'rail-scrub'
  | 'rail-scrub-top';

export interface GuideTextHighlight {
  text: string;
  tone?: 'danger' | 'accent';
}

export interface GuideStep {
  /** 目标元素注册表 id；函数可动态求值；null 为无需靶点的居中说明。 */
  target: string | (() => string) | null;
  title: string;
  content: string;
  /** 可选正文片段高亮（如危险/关键操作标红）。 */
  highlights?: GuideTextHighlight[];
  /** 卡片首选方位，默认 'bottom'。 */
  placement?: GuidePlacement;
  /** 演示动画；缺省 = 纯说明步骤。 */
  demo?: GuideDemo;
  /** 进入本步骤时立即执行的钩子（如唤醒目标控件）；可返回清理函数。 */
  onEnter?: () => (() => void) | void;
  /**
   * 步骤的真实业务动作（纯数据驱动：打开菜单/面板等安全操作，无数据副作用）。
   * 教学节奏由用户掌控：仅在用户点击「下一步」离开本步时执行——
   * 步骤本身只播放手势演示，点击后才发生真实效果，聚光滑移到结果。
   * 异常被吞掉不阻塞推进；目标超时静默越过时不执行。
   */
  perform?: () => void;
  /**
   * 与 perform 同步骤配对的收尾清理（幂等）：perform 执行时入栈，
   * 整场结束时逆序清理。未执行 perform 的步骤无残留清理需求。
   */
  undo?: () => void;
  /** 可选步骤级门控；false 时该步保持等待直至超时。 */
  waitFor?: () => boolean;
  /** 目标等待超时（ms），超时静默越过该步。默认 3000。 */
  waitTimeoutMs?: number;
}

export interface GuideTrigger {
  /** 依赖的已完成指引 id 集合。 */
  requires?: string[];
  /**
   * 状态条件，全部满足才可触发。
   * 性能约定：粗粒度/低频开关（如页面/抽屉显隐）放首位以利用 .every() 短路；
   * 避免对长列表做全量 .filter() 分配，优先用早停计数；禁止在模块顶层注册常驻监听器。
   */
  predicates?: { name: string; check: () => boolean }[];
  /** 条件齐备后的稳定期（ms），防抖动。默认 600。 */
  settleMs?: number;
}

export interface GuideDefinition {
  id: string;
  /** 设置页回放列表展示用。 */
  title: string;
  description: string;
  /** 版本门控：introducedIn > lastSeenAppVersion 时入队提示（v1 指引均不填写）。 */
  introducedIn?: string;
  /** 触发规格；无 trigger = 仅回放/版本门控。 */
  trigger?: GuideTrigger;
  /** 回放前的准备钩子（如打开左边栏），纯数据驱动；返回 false 可中止回放。 */
  prepare?: () => boolean | void;
  /** 整场指引退出（完成或销毁）时的收尾回调。 */
  onExit?: () => void;
  steps: GuideStep[];
}
