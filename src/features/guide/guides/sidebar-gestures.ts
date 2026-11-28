/**
 * sidebar-gestures — 左边栏手势教学（右滑设置 + 按住拖动排序）
 *
 * 触发（全部满足才自动播）：左边栏可见（手机抽屉打开或平板 ≥1024px 常驻）
 * + agents ≥2 + 排位第一个 Agent 的行已挂载。
 * 高亮目标锁定「排位第一个 Agent」（研究第 6 轮裁决）。
 */
import { getCurrentScope, onScopeDispose } from 'vue';
import { useMediaQuery } from '@vueuse/core';
import { defineGuide, hasTarget } from '../registry';
import { useAgentOrderStore } from '../../agent/agentOrderStore';
import { swipeClose, swipeOpen } from '../../agent/swipeController';
import { sidebarTab } from '../../agent/sidebarTab';
import { useAssistantStore } from '../../../core/stores/assistant';
import { useLayoutStore } from '../../../core/stores/layout';
import { useOverlayStore } from '../../../core/stores/overlay';

/** 平板断点常驻栏（与 useSidebarSwipe / AgentSidebar 的 1024px 断点一致），懒初始化并在作用域释放时注销。 */
let tabletMin1024: ReturnType<typeof useMediaQuery> | null = null;

const isTabletLayout = (): boolean => {
  if (!tabletMin1024) {
    tabletMin1024 = useMediaQuery('(min-width: 1024px)');
    if (getCurrentScope()) {
      onScopeDispose(() => {
        tabletMin1024 = null;
      });
    }
  }
  return tabletMin1024.value;
};

/** 与 AgentList 共用实际显示顺序，包括尚未保存的拖拽结果。 */
export const firstAgentId = (): string | null => {
  return useAgentOrderStore().orderedAgents[0]?.id ?? null;
};

const firstAgentRowTarget = (): string => {
  const id = firstAgentId();
  return id ? `agent-row-${id}` : '';
};

const firstAgentSettingsTarget = (): string => {
  const id = firstAgentId();
  return id ? `agent-row-settings-${id}` : '';
};

defineGuide({
  id: 'sidebar-gestures',
  title: '左边栏手势',
  description: '右滑查看设置入口，按住拖动调整排序',
  prepare: () => {
    // 回放时清空页面栈、确保左边栏可见且处于「助理」页（话题页下 Agent 行不挂载）。
    useOverlayStore().popToRoot();
    sidebarTab.value = 'agents';
    useLayoutStore().setLeftDrawer(true);
  },
  trigger: {
    predicates: [
      {
        name: 'workspace-not-occluded',
        // 设置/日记中心等 SlidePage 页面栈会盖住左边栏与聊天主界面；
        // 目标被遮挡时不触发（触发规格见研究 02/03，本谓词为可达性兜底）。
        check: () => useOverlayStore().pageStack.length === 0,
      },
      {
        name: 'left-sidebar-visible',
        check: () => {
          const layoutStore = useLayoutStore();
          return layoutStore.leftDrawerOpen || isTabletLayout();
        },
      },
      {
        name: 'agents-count-ge-2',
        check: () => useAssistantStore().agents.length >= 2,
      },
      {
        name: 'first-agent-row-mounted',
        check: () => {
          const id = firstAgentId();
          return id !== null && hasTarget(`agent-row-${id}`);
        },
      },
    ],
  },
  steps: [
    {
      target: firstAgentRowTarget,
      title: '右滑查看设置',
      content: '在第一个 Agent 上向右滑动，露出背后的设置入口。',
      placement: 'right',
      demo: 'swipe-right',
      // 用户点「下一步」时执行：真实行滑开（swipeController 即手势同源状态）。
      perform: () => {
        const id = firstAgentId();
        if (id) swipeOpen(`agent:${id}`);
      },
      undo: swipeClose,
    },
    {
      target: firstAgentSettingsTarget,
      title: '设置入口',
      content: '滑动后露出的齿轮按钮，点击即可进入该 Agent 的设置页。',
      placement: 'right',
      // 用户点「下一步」时执行：收行，让下一步的拖动演示回到合拢的行上。
      perform: swipeClose,
    },
    {
      target: firstAgentRowTarget,
      title: '按住拖动排序',
      content: '按住 Agent 约 0.2 秒后上下拖动，可调整排列顺序，松手落位。',
      placement: 'right',
      demo: 'drag-vertical',
    },
  ],
});
