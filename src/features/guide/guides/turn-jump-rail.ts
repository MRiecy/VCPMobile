/**
 * turn-jump-rail — 右侧悬浮轮次跳转轨道教学
 *
 * 触发（全部满足才自动播）：
 * - 工作区无遮挡（pageStack 空 + 左右抽屉均关闭）；
 * - 当前话题已加载且消息数 >= 6；
 * - 悬浮轨道处于可用状态（非语音通话 / 非键盘弹出，turns >= 2 且已挂载）。
 *
 * 4 步标准演示流程：
 * 1. 轨道高亮 + 强制唤起 + 自适应速度上下擦滑演示；
 * 2. 手势滑到最上方并松开，真实跳转到第 1 轮；
 * 3. 高亮上方小目录按钮 + 单击动画演示（点「下一步」后才真正打开）；
 * 4. 聚光对话目录面板（无手势），告知可自由点击跳转；结束时停留在第 1 轮。
 */
import { defineGuide, hasTarget } from '../registry';
import { hasAtLeastNonSystemMessages } from '../predicateHelpers';
import {
  resetTurnJumpRailGuideState,
  setTurnJumpRailDemoMode,
  setTurnJumpRailDirectoryOpen,
  setTurnJumpRailForceAwake,
  turnJumpRailDirectoryOpen,
  turnJumpRailDisabled,
  turnJumpRailTurnCount,
} from '../../chat/turnJumpRailController';
import { useChatSessionStore } from '../../../core/stores/chatSessionStore';
import { useChatHistoryStore } from '../../../core/stores/chatHistoryStore';
import { useLayoutStore } from '../../../core/stores/layout';
import { useOverlayStore } from '../../../core/stores/overlay';
import { useNotificationStore } from '../../../core/stores/notification';

const MIN_MESSAGES_FOR_RAIL_GUIDE = 6;

defineGuide({
  id: 'turn-jump-rail',
  title: '悬浮跳转轨道',
  description: '右侧轨道快速擦滑定位，点击小目录按轮次跳转',
  prepare: () => {
    if (turnJumpRailDisabled.value || turnJumpRailTurnCount.value < 2) {
      useNotificationStore().addNotification({
        id: 'guide-turn-jump-rail-unavailable',
        toastOnly: true,
        title: '暂无法演示',
        message: '请先进入包含多轮对话的话题再观看该指引',
        type: 'info',
        duration: 3000,
      });
      return false;
    }
    useOverlayStore().popToRoot();
    const layoutStore = useLayoutStore();
    layoutStore.setLeftDrawer(false);
    layoutStore.setRightDrawer(false);
    setTurnJumpRailForceAwake(true);
    return true;
  },
  onExit: resetTurnJumpRailGuideState,
  trigger: {
    predicates: [
      {
        name: 'workspace-not-occluded',
        check: () => useOverlayStore().pageStack.length === 0,
      },
      {
        name: 'drawers-closed',
        check: () => {
          const layoutStore = useLayoutStore();
          return !layoutStore.leftDrawerOpen && !layoutStore.rightDrawerOpen;
        },
      },
      {
        name: 'topic-loaded-and-ready',
        check: () => {
          const sessionStore = useChatSessionStore();
          const historyStore = useChatHistoryStore();
          return (
            !!sessionStore.currentTopicId &&
            !!sessionStore.currentSelectedItem &&
            historyStore.ready
          );
        },
      },
      {
        name: 'messages-ge-6',
        check: () => {
          const sessionStore = useChatSessionStore();
          if ((sessionStore.currentTopic?.msgCount ?? 0) >= MIN_MESSAGES_FOR_RAIL_GUIDE) {
            return true;
          }
          return hasAtLeastNonSystemMessages(
            useChatHistoryStore().currentChatHistory,
            MIN_MESSAGES_FOR_RAIL_GUIDE,
          );
        },
      },
      {
        name: 'turn-rail-ready',
        check: () =>
          !turnJumpRailDisabled.value &&
          turnJumpRailTurnCount.value >= 2 &&
          hasTarget('turn-jump-rail-track'),
      },
    ],
  },
  steps: [
    {
      target: 'turn-jump-rail-track',
      title: '悬浮跳转轨道',
      content:
        '滑动聊天页面时，右侧会自动浮现跳转轨道。按住轨道上下拖动可快速预览各轮对话，向左滑出即可取消。',
      highlights: [{ text: '向左滑出', tone: 'danger' }],
      placement: 'bottom',
      demo: 'rail-scrub',
      onEnter: () => {
        setTurnJumpRailForceAwake(true);
        setTurnJumpRailDemoMode('scrub-loop');
      },
    },
    {
      target: 'turn-jump-rail-track',
      title: '松手快速跳转',
      content: '拖动到目标位置后松开手指，聊天列表会立即跳转到对应轮次。',
      placement: 'bottom',
      demo: 'rail-scrub-top',
      onEnter: () => {
        setTurnJumpRailForceAwake(true);
        setTurnJumpRailDemoMode('scrub-to-top');
      },
    },
    {
      target: 'turn-jump-rail-dir-button',
      title: '对话目录入口',
      content: '轨道顶部还隐藏着一个小目录按钮，轻点即可展开本话题的完整轮次目录。',
      placement: 'left',
      demo: 'tap',
      onEnter: () => {
        setTurnJumpRailForceAwake(true);
        setTurnJumpRailDemoMode('none');
      },
      perform: () => setTurnJumpRailDirectoryOpen(true),
      undo: () => setTurnJumpRailDirectoryOpen(false),
    },
    {
      target: 'turn-directory-sheet',
      title: '对话目录',
      content: '这里按轮次列出了全部对话，可自由滚动并点击任意一条直接跳转。',
      placement: 'top',
      waitFor: () => turnJumpRailDirectoryOpen.value,
      waitTimeoutMs: 4000,
    },
  ],
});
