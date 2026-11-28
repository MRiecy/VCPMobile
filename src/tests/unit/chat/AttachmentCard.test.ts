import { describe, expect, it, vi, beforeEach } from 'vitest';
import { flushPromises, mount } from '@vue/test-utils';
import AttachmentCard from '@/features/chat/attachment/AttachmentCard.vue';
import AttachmentPreview from '@/features/chat/attachment/AttachmentPreview.vue';
import {
  classifyAttachment,
  formatFileSize,
  getFileExtension,
  isInlineImage,
  isInlineText,
} from '@/features/chat/attachment/attachmentMeta';
import type { Attachment } from '@/core/types/chat';
import { invokeMock, mockInvoke } from '../../mocks/tauri';

const { showConfirm } = vi.hoisted(() => ({
  showConfirm: vi.fn(),
}));

vi.mock('@/core/stores/notification', () => ({ useNotificationStore: () => ({ addNotification: vi.fn() }) }));
vi.mock('@/core/stores/overlay', () => ({ useOverlayStore: () => ({ showConfirm }) }));
vi.mock('@/core/utils/platform', () => ({ isAndroid: true, isIOS: false }));
vi.mock('@/core/composables/useModalHistory', () => ({
  useModalHistory: () => ({ registerModal: vi.fn(), unregisterModal: vi.fn() }),
}));

beforeEach(() => {
  showConfirm.mockReset().mockResolvedValue(true);
});

describe('attachmentMeta', () => {
  it('classifies code, media, documents and extensionless placeholders accurately', () => {
    expect(getFileExtension('正在选择文件')).toBe('');
    expect(getFileExtension('.gitignore')).toBe('');
    expect(getFileExtension('main.rs')).toBe('rs');

    expect(classifyAttachment('text/plain', 'main.rs')).toBe('code');
    expect(classifyAttachment('application/octet-stream', 'clip.mov')).toBe('video');
    expect(classifyAttachment('application/octet-stream', 'photo.heic')).toBe('image');
    expect(classifyAttachment('video/mp2t', 'stream.ts')).toBe('video');
    expect(classifyAttachment('text/plain', 'app.ts')).toBe('code');
    expect(classifyAttachment('application/octet-stream', '正在选择文件')).toBe('other');

    expect(isInlineImage({ name: 'pic.avif', type: 'application/octet-stream', size: 1, src: '' })).toBe(true);
    expect(isInlineText({ name: 'script.sh', type: 'text/plain', size: 1, src: '' })).toBe(true);
    expect(isInlineText({ name: 'stream.ts', type: 'video/mp2t', size: 1, src: '' })).toBe(false);
    expect(formatFileSize(1536)).toBe('1.5 KB');
  });
});

describe('AttachmentCard', () => {
  it('isolates stacking context without hardcoded z-20 and renders inset remove button on media cards', () => {
    const file: Attachment = {
      id: 'att_1',
      name: 'photo.jpg',
      type: 'image/jpeg',
      size: 2048,
      src: '/cas/photo.jpg',
      thumbnailPath: '/thumbs/photo.jpg',
      status: 'done',
    };
    const wrapper = mount(AttachmentCard, {
      props: { file, variant: 'staged', showRemove: true },
    });

    expect(wrapper.classes()).toContain('isolate');
    expect(wrapper.classes()).toContain('vcp-attachment-card--media');
    expect(wrapper.find('.z-20').exists()).toBe(false);
    expect(wrapper.get('img').attributes('src')).toBe('asset:///thumbs/photo.jpg');

    const removeBtn = wrapper.get('button[aria-label="移除附件"]');
    expect(removeBtn.classes()).toContain('z-[2]');
    removeBtn.trigger('click');
    expect(wrapper.emitted('remove')).toHaveLength(1);
    expect(wrapper.emitted('select')).toBeUndefined();
    wrapper.unmount();
  });

  it('renders video thumbnail media card when thumbnailPath exists and linear card when absent', () => {
    const withThumb: Attachment = {
      id: 'vid_1',
      name: 'movie.mp4',
      type: 'video/mp4',
      size: 1024 * 1024,
      src: '/cas/movie.mp4',
      thumbnailPath: '/thumbs/movie_thumb.jpg',
      status: 'done',
    };
    const thumbWrapper = mount(AttachmentCard, {
      props: { file: withThumb, variant: 'staged', showRemove: true },
    });
    expect(thumbWrapper.classes()).toContain('vcp-attachment-card--media');
    expect(thumbWrapper.get('img').attributes('src')).toBe('asset:///thumbs/movie_thumb.jpg');
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'get_attachment_image')).toBe(false);
    thumbWrapper.unmount();

    const noThumb: Attachment = { ...withThumb, thumbnailPath: undefined };
    const linearWrapper = mount(AttachmentCard, {
      props: { file: noThumb, variant: 'staged', showRemove: true },
    });
    expect(linearWrapper.classes()).toContain('vcp-attachment-card--file');
    expect(linearWrapper.text()).toContain('MP4 · 1 MB');
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'get_attachment_image')).toBe(false);
    linearWrapper.unmount();
  });

  it('renders inline progress and desktop_only state cleanly inside linear file cards', () => {
    const loadingDoc: Attachment = {
      id: 'doc_1',
      name: 'report.pdf',
      type: 'application/pdf',
      size: 1024,
      src: '',
      progress: 42,
      status: 'loading',
    };
    const loadingWrapper = mount(AttachmentCard, {
      props: { file: loadingDoc, variant: 'staged', showRemove: true },
    });
    expect(loadingWrapper.text()).toContain('42%');
    loadingWrapper.trigger('click');
    expect(loadingWrapper.emitted('select')).toBeUndefined();
    loadingWrapper.unmount();

    const desktopOnly: Attachment = {
      name: 'secret.docx',
      type: 'application/vnd.openxmlformats-officedocument.wordprocessingml.document',
      size: 500,
      src: '',
      status: 'desktop_only',
    };
    const desktopWrapper = mount(AttachmentCard, {
      props: { file: desktopOnly, variant: 'message', showRemove: false },
    });
    expect(desktopWrapper.text()).toContain('桌面专用 · 未同步');
    desktopWrapper.trigger('click');
    expect(desktopWrapper.emitted('select')).toBeUndefined();
    desktopWrapper.unmount();
  });
});

describe('AttachmentPreview staged and message modes', () => {
  it('allows previewing ready staged attachments and emits remove without confirmation', async () => {
    mockInvoke('read_attachment_text_preview', () => ({
      text: 'hello rust',
      truncated: false,
      totalBytes: 10,
    }));
    const staged: Attachment[] = [
      {
        id: 'code_1',
        name: 'main.rs',
        type: 'text/plain',
        size: 10,
        hash: 'hash_rs',
        src: '/cas/hash_rs.rs',
        internalPath: '/cas/hash_rs.rs',
        status: 'done',
      },
    ];
    const wrapper = mount(AttachmentPreview, {
      props: { attachments: staged, variant: 'staged' },
      global: { stubs: { Teleport: true, Transition: true } },
    });

    await wrapper.get('.vcp-attachment-card').trigger('click');
    await flushPromises();
    expect(invokeMock).toHaveBeenCalledWith('read_attachment_text_preview', { hash: 'hash_rs' });
    expect(wrapper.text()).toContain('hello rust');

    await wrapper.get('button[aria-label="移除附件"]').trigger('click');
    expect(showConfirm).not.toHaveBeenCalled();
    expect(wrapper.emitted('remove')).toEqual([[0]]);
    wrapper.unmount();
  });
});
