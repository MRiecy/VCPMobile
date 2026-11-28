import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createPinia, disposePinia, setActivePinia, type Pinia } from 'pinia';
import { nextTick } from 'vue';
import { flushPromises, mount, type VueWrapper } from '@vue/test-utils';
import TopicExportSheet from '../../../features/topic/TopicExportSheet.vue';
import TopicList from '../../../features/topic/TopicList.vue';
import { invokeMock, mockInvoke } from '../../mocks/tauri';
import { useNotificationStore } from '../../../core/stores/notification';
import { useOverlayStore } from '../../../core/stores/overlay';
import { useTopicStore, type Topic } from '../../../core/stores/topicListManager';

const navigation = vi.hoisted(() => ({
  currentRoute: { value: { path: '/chat' } },
  push: vi.fn(),
}));

vi.mock('vue-router', () => ({ useRouter: () => navigation }));
vi.mock('../../../core/composables/useModalHistory', () => ({
  useModalHistory: () => ({ registerModal: vi.fn(), unregisterModal: vi.fn() }),
}));

let pinia: Pinia;
let wrapper: VueWrapper | undefined;

const sampleTopic: Topic = {
  id: 'topic_export_1',
  name: '量子纠缠测试话题',
  createdAt: 1,
  updatedAt: 2,
  locked: true,
  unread: false,
  unreadCount: 0,
  msgCount: 12,
  ownerId: 'agent_alpha',
  ownerType: 'agent',
};

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

beforeEach(() => {
  localStorage.clear();
  pinia = createPinia();
  setActivePinia(pinia);
  vi.spyOn(window, 'matchMedia').mockImplementation((query) => ({
    matches: false,
    media: query,
    onchange: null,
    addListener: vi.fn(),
    removeListener: vi.fn(),
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    dispatchEvent: vi.fn(() => true),
  }));
});

afterEach(() => {
  wrapper?.unmount();
  wrapper = undefined;
  document.body.innerHTML = '';
  disposePinia(pinia);
});

describe('TopicExportSheet', () => {
  it('switches format, disables content toggles in raw_markdown mode, and invokes save/share', async () => {
    mockInvoke('export_topic', (args) => {
      const req = (args as { request: { target: string; format: string } }).request;
      return {
        target: req.target,
        outcome: req.target === 'save' ? 'saved' : 'opened',
        fileName: req.format === 'html' ? 'topic.html' : 'topic.md',
        messageCount: 12,
      };
    });

    const onUpdate = vi.fn();
    wrapper = mount(TopicExportSheet, {
      attachTo: document.body,
      props: {
        modelValue: true,
        topic: sampleTopic,
        'onUpdate:modelValue': onUpdate,
      },
    });
    await nextTick();

    const switches = () => Array.from(document.body.querySelectorAll<HTMLButtonElement>('button[role="switch"]'));
    expect(switches()).toHaveLength(3);
    expect(switches().every((btn) => !btn.disabled)).toBe(true);

    // 切到 Markdown 原文：保留区域占位，禁用三个开关
    const rawRadio = document.body.querySelector<HTMLButtonElement>('[data-format-id="raw_markdown"]');
    expect(rawRadio).toBeTruthy();
    rawRadio!.click();
    await nextTick();
    expect(document.body.textContent).toContain('原文模式全保留');
    expect(switches().every((btn) => btn.disabled)).toBe(true);

    // 切回清洗后 Markdown 并关闭思考链开关，然后点击「保存到下载」
    document.body.querySelector<HTMLButtonElement>('[data-format-id="clean_markdown"]')!.click();
    await nextTick();
    switches()[0].click();
    await nextTick();

    document.body.querySelector<HTMLButtonElement>('[data-export-target="save"]')!.click();
    await flushPromises();

    expect(invokeMock).toHaveBeenCalledWith('export_topic', {
      request: {
        ownerId: 'agent_alpha',
        ownerType: 'agent',
        topicId: 'topic_export_1',
        format: 'clean_markdown',
        target: 'save',
        options: {
          includeThoughts: false,
          includeTools: true,
          includeDiaryAndMeta: true,
        },
      },
    });
    expect(onUpdate).toHaveBeenCalledWith(false);

    const notifications = useNotificationStore();
    expect(notifications.activeToasts.some((item) => item.title === '导出成功')).toBe(true);
    expect(notifications.historyList.some((item) => item.title === '导出成功' && item.toastOnly === false)).toBe(true);

    // 切到独立网页并点击「分享文件」
    document.body.querySelector<HTMLButtonElement>('[data-format-id="html"]')!.click();
    await nextTick();
    document.body.querySelector<HTMLButtonElement>('[data-export-target="share"]')!.click();
    await flushPromises();

    expect(invokeMock).toHaveBeenLastCalledWith('export_topic', {
      request: {
        ownerId: 'agent_alpha',
        ownerType: 'agent',
        topicId: 'topic_export_1',
        format: 'html',
        target: 'share',
        options: {
          includeThoughts: false,
          includeTools: true,
          includeDiaryAndMeta: true,
        },
      },
    });
    expect(notifications.activeToasts.some((item) => item.title === '已打开分享')).toBe(true);
    expect(notifications.historyList.some((item) => item.title === '已打开分享')).toBe(false);
  });

  it('locks both action buttons while exporting and surfaces non-cancel errors', async () => {
    const pending = deferred<{ target: string; outcome: string; fileName: string; messageCount: number }>();
    mockInvoke('export_topic', () => pending.promise);

    wrapper = mount(TopicExportSheet, {
      attachTo: document.body,
      props: {
        modelValue: true,
        topic: sampleTopic,
      },
    });
    await nextTick();

    const saveBtn = document.body.querySelector<HTMLButtonElement>('[data-export-target="save"]')!;
    const shareBtn = document.body.querySelector<HTMLButtonElement>('[data-export-target="share"]')!;
    saveBtn.click();
    await nextTick();

    expect(saveBtn.disabled).toBe(true);
    expect(shareBtn.disabled).toBe(true);
    expect(saveBtn.textContent).toContain('导出中');

    // 重复点击无效
    shareBtn.click();
    expect(invokeMock).toHaveBeenCalledTimes(1);

    pending.reject(new Error('写入存储失败'));
    await flushPromises();

    expect(saveBtn.disabled).toBe(false);
    expect(shareBtn.disabled).toBe(false);
    const notifications = useNotificationStore();
    expect(notifications.activeToasts.some((item) => item.title === '导出失败' && item.message === '写入存储失败')).toBe(true);
  });

  it('registers "导出话题" directly below "复制 ID" in TopicList context menu and opens TopicExportSheet', async () => {
    const topics = useTopicStore();
    topics.topics = [sampleTopic];
    vi.spyOn(topics, 'loadTopicList').mockResolvedValue();

    let capturedLongpress: (() => void) | undefined;
    wrapper = mount(TopicList, {
      attachTo: document.body,
      global: {
        directives: {
          longpress: {
            mounted(_el, binding) {
              capturedLongpress = binding.value;
            },
          },
        },
      },
    });
    await nextTick();

    expect(capturedLongpress).toBeTypeOf('function');
    capturedLongpress!();
    await nextTick();

    const overlay = useOverlayStore();
    const labels = overlay.contextMenuConfig?.actions.map((item) => item.label) ?? [];
    const copyIndex = labels.indexOf('复制 ID');
    const exportIndex = labels.indexOf('导出话题');
    expect(copyIndex).toBeGreaterThanOrEqual(0);
    expect(exportIndex).toBe(copyIndex + 1);

    // 模拟点击「导出话题」后 ContextMenuSheet 关闭并打开 TopicExportSheet
    overlay.contextMenuConfig!.actions[exportIndex].handler();
    overlay.closeContextMenu();
    await nextTick();
    await nextTick();

    expect(overlay.contextMenuConfig).toBeNull();
    expect(document.body.textContent).toContain('清洗后 Markdown');
    expect(document.body.textContent).toContain('分享文件');
  });
});
