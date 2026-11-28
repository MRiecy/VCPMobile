import { flushPromises, mount } from '@vue/test-utils';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import AttachmentViewer from '@/features/chat/attachment/AttachmentViewer.vue';
import ImageAttachment from '@/features/chat/attachment/types/ImageAttachment.vue';
import type { Attachment } from '@/core/types/chat';
import { invokeMock, mockInvoke } from '../../mocks/tauri';

const { showConfirm, saveImageFromPath } = vi.hoisted(() => ({
  showConfirm: vi.fn(),
  saveImageFromPath: vi.fn(),
}));

vi.mock('@/core/stores/notification', () => ({ useNotificationStore: () => ({ addNotification: vi.fn() }) }));
vi.mock('@/core/stores/overlay', () => ({ useOverlayStore: () => ({ showConfirm }) }));
vi.mock('@/core/utils/platform', () => ({ nativePlatform: 'android', isAndroid: true, isIOS: false }));
vi.mock('tauri-plugin-vcp-mobile', () => ({ saveImageFromPath }));
vi.mock('@/core/composables/useModalHistory', () => ({
  useModalHistory: () => ({ registerModal: vi.fn(), unregisterModal: vi.fn() }),
}));

beforeEach(() => {
  showConfirm.mockReset().mockResolvedValue(true);
  saveImageFromPath.mockReset().mockResolvedValue({ uri: '', displayName: '', mimeType: 'image/avif', size: 100 });
});

const file: Attachment = {
  name: 'photo.avif', type: 'image/avif', size: 100, hash: 'hash',
  src: '/cas/photo.avif', internalPath: '/cas/photo.avif', status: 'done',
};
const mountImage = (kind: 'viewer' | 'thumbnail') => kind === 'viewer'
  ? mount(AttachmentViewer, { props: { file, isOpen: true }, global: { stubs: { Transition: true } } })
  : mount(ImageAttachment, {
    props: { file, index: 0 },
    global: { stubs: { AttachmentPreviewBase: { template: '<div><slot /></div>' } } },
  });

describe.each(['viewer', 'thumbnail'] as const)('%s image ownership', kind => {
  it.each([false, true])('releases only owned images on close (owned=%s)', async owned => {
    const path = owned ? '/image-work/derived.png' : file.src;
    mockInvoke('get_attachment_image', () => ({ path, owned }));
    const wrapper = mountImage(kind);
    await flushPromises();
    expect(wrapper.get('img').attributes('src')).toBe(`asset://${path}`);
    wrapper.unmount();
    await flushPromises();
    const releases = invokeMock.mock.calls.filter(([command]) => command === 'release_attachment_image');
    expect(releases).toEqual(owned ? [['release_attachment_image', { path }]] : []);
  });

  it.each([false, true])('handles late results without releasing a CAS original (owned=%s)', async owned => {
    let finish!: (result: { path: string; owned: boolean }) => void;
    mockInvoke('get_attachment_image', () => new Promise(resolve => { finish = resolve; }));
    const wrapper = mountImage(kind);
    await flushPromises();
    wrapper.unmount();
    const path = owned ? '/image-work/late.png' : file.src;
    finish({ path, owned });
    await flushPromises();
    const releases = invokeMock.mock.calls.filter(([command]) => command === 'release_attachment_image');
    expect(releases).toEqual(owned ? [['release_attachment_image', { path }]] : []);
  });
});

describe('attachment image resolution and zoom controls', () => {
  it('requests full-resolution display for AttachmentViewer and bounded 512px for ImageAttachment', async () => {
    mockInvoke('get_attachment_image', () => ({ path: file.src, owned: false }));
    const viewer = mountImage('viewer');
    await flushPromises();
    expect(invokeMock).toHaveBeenCalledWith('get_attachment_image', { hash: 'hash', purpose: 'display' });
    viewer.unmount();

    invokeMock.mockClear();
    const thumb = mountImage('thumbnail');
    await flushPromises();
    expect(invokeMock).toHaveBeenCalledWith('get_attachment_image', { hash: 'hash', purpose: 'display', maxDimension: 512 });
    thumb.unmount();
  });

  it('supports double-tap/double-click zoom without a floating zoom bar in AttachmentViewer', async () => {
    mockInvoke('get_attachment_image', () => ({ path: file.src, owned: false }));
    const viewer = mountImage('viewer');
    await flushPromises();

    expect(viewer.find('button[aria-label="放大"]').exists()).toBe(false);
    expect(viewer.find('button[aria-label="缩小"]').exists()).toBe(false);
    expect(viewer.find('button[aria-label="重置视图"]').exists()).toBe(false);
    expect(viewer.find('button[aria-label="系统预览"]').exists()).toBe(false);

    const img = () => viewer.get('img');
    const stage = img().element.parentElement!;
    expect(img().attributes('style')).toContain('scale(1)');

    await viewer.get('.attachment-viewer__image').element.parentElement!.dispatchEvent(new MouseEvent('dblclick', { bubbles: true }));
    await flushPromises();
    expect(img().attributes('style')).toContain('scale(2.5)');

    await stage.dispatchEvent(new MouseEvent('dblclick', { bubbles: true }));
    await flushPromises();
    expect(img().attributes('style')).toContain('scale(1)');
    viewer.unmount();
  });

  it('requires confirmation before exporting or saving to album in AttachmentViewer', async () => {
    mockInvoke('get_attachment_image', () => ({ path: file.src, owned: false }));
    const viewer = mountImage('viewer');
    await flushPromises();

    showConfirm.mockResolvedValueOnce(false);
    await viewer.get('button[aria-label="导出到文件"]').trigger('click');
    await flushPromises();
    expect(showConfirm).toHaveBeenCalledWith(expect.objectContaining({ title: '导出到文件' }));
    expect(viewer.emitted('export-file')).toBeUndefined();

    showConfirm.mockResolvedValueOnce(true);
    await viewer.get('button[aria-label="导出到文件"]').trigger('click');
    await flushPromises();
    expect(viewer.emitted('export-file')).toHaveLength(1);

    showConfirm.mockResolvedValueOnce(false);
    await viewer.get('button[aria-label="保存到相册"]').trigger('click');
    await flushPromises();
    expect(showConfirm).toHaveBeenCalledWith(expect.objectContaining({ title: '保存到相册' }));
    expect(saveImageFromPath).not.toHaveBeenCalled();

    showConfirm.mockResolvedValueOnce(true);
    await viewer.get('button[aria-label="保存到相册"]').trigger('click');
    await flushPromises();
    expect(saveImageFromPath).toHaveBeenCalledWith(file.internalPath, file.name);
    viewer.unmount();
  });
});
