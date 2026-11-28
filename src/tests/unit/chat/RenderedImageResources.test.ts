import { flushPromises, mount, type VueWrapper } from '@vue/test-utils';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import RenderedImageViewer from '@/components/ui/RenderedImageViewer.vue';
import { closeRenderedImageViewer, openRenderedImageViewer } from '@/core/composables/useRenderedImageViewer';

const { invoke, save, notify, showConfirm } = vi.hoisted(() => ({
  invoke: vi.fn(),
  save: vi.fn(),
  notify: vi.fn(),
  showConfirm: vi.fn(),
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke, convertFileSrc: (path: string) => `asset://localhost/${path}` }));
vi.mock('tauri-plugin-vcp-mobile', () => ({ saveImageToGallery: save }));
vi.mock('@/core/stores/notification', () => ({ useNotificationStore: () => ({ addNotification: notify }) }));
vi.mock('@/core/stores/overlay', () => ({ useOverlayStore: () => ({ showConfirm }) }));
vi.mock('@/core/composables/useModalHistory', () => ({ useModalHistory: () => ({ registerModal: vi.fn(), unregisterModal: vi.fn() }) }));

const prepared = { path: '/original.png', displayPath: '/display.png', mime: 'image/png', size: 100, width: 100, height: 100 };
let wrapper: VueWrapper;

beforeEach(() => {
  closeRenderedImageViewer();
  save.mockReset();
  notify.mockReset();
  showConfirm.mockReset().mockResolvedValue(true);
  invoke.mockImplementation(async (command: string) => command === 'prepare_rendered_image' ? prepared : undefined);
  wrapper = mount(RenderedImageViewer, { global: { stubs: { Teleport: true, Transition: true } } });
});
afterEach(async () => { wrapper.unmount(); closeRenderedImageViewer(); await flushPromises(); });

describe('rendered-image file lifetimes', () => {
  it('keeps the original and display lease until an in-flight native save completes', async () => {
    let complete!: () => void;
    save.mockImplementationOnce(() => new Promise<void>(resolve => { complete = resolve; }));
    openRenderedImageViewer({ src: 'https://example.com/original.png', fileName: 'original.png' });
    await flushPromises();
    expect(wrapper.get('img').attributes('src')).toBe('asset://localhost//display.png');
    const buttons = wrapper.findAll('button');
    await buttons[3].trigger('click');
    await flushPromises();
    expect(save).toHaveBeenCalledWith('/original.png', 'original.png');
    closeRenderedImageViewer();
    await flushPromises();
    expect(invoke.mock.calls.some(args => args[0] === 'release_rendered_image')).toBe(false);
    complete();
    await flushPromises();
    expect(invoke).toHaveBeenCalledWith('release_rendered_image', { path: '/original.png', displayPath: '/display.png' });
    expect(notify).toHaveBeenCalledWith(expect.objectContaining({ type: 'success' }));
  });

  it('releases a late preparation result after its viewer session closes', async () => {
    let complete!: (image: typeof prepared) => void;
    invoke.mockImplementation((command: string) => command === 'prepare_rendered_image' ? new Promise(resolve => { complete = resolve; }) : Promise.resolve());
    openRenderedImageViewer({ src: 'https://example.com/late.png' });
    await flushPromises();
    closeRenderedImageViewer();
    await flushPromises();
    complete(prepared);
    await flushPromises();
    expect(wrapper.find('img').exists()).toBe(false);
    expect(invoke).toHaveBeenCalledWith('release_rendered_image', { path: '/original.png', displayPath: '/display.png' });
  });

  it('rejects messages from a mismatched opaque-frame nonce and iframe-owned Blob URLs', async () => {
    const frame = document.createElement('iframe');
    frame.srcdoc = '';
    frame.dataset.vcpImageNonce = 'current';
    document.body.append(frame);
    window.dispatchEvent(new MessageEvent('message', { origin: 'null', source: frame.contentWindow, data: { source: 'vcp-mobile', type: 'rendered-image-click', nonce: 'old', image: { src: 'https://example.com/stale.png' } } }));
    window.dispatchEvent(new MessageEvent('message', { origin: 'null', source: frame.contentWindow, data: { source: 'vcp-mobile', type: 'rendered-image-click', nonce: 'current', image: { src: 'blob:null/owned-by-frame' } } }));
    await flushPromises();
    expect(invoke).not.toHaveBeenCalled();
    expect(wrapper.find('img').exists()).toBe(false);
  });

  it('grants only one opaque-document pixel operation until its owner completes', async () => {
    const makeFrame = (nonce: string) => {
      const frame = document.createElement('iframe');
      frame.srcdoc = '';
      frame.dataset.vcpImageNonce = nonce;
      document.body.append(frame);
      return { frame, send: vi.spyOn(frame.contentWindow!, 'postMessage') };
    };
    const first = makeFrame('first');
    const second = makeFrame('second');
    const dispatch = (frame: HTMLIFrameElement, type: string, requestId: string) => window.dispatchEvent(new MessageEvent('message', {
      origin: 'null', source: frame.contentWindow,
      data: { source: 'vcp-mobile', type, nonce: frame.dataset.vcpImageNonce, requestId, image: { src: 'https://example.com/image.png' } },
    }));
    dispatch(first.frame, 'rendered-image-request', 'one');
    dispatch(second.frame, 'rendered-image-request', 'two');
    await flushPromises();
    expect(first.send).toHaveBeenCalledWith(expect.objectContaining({ type: 'rendered-image-grant' }), '*');
    expect(second.send).not.toHaveBeenCalled();
    dispatch(first.frame, 'rendered-image-click', 'one');
    await flushPromises();
    expect(second.send).toHaveBeenCalledWith(expect.objectContaining({ type: 'rendered-image-grant' }), '*');
    // Removing the preview releases its document-owned work without waiting for a missing reply.
    second.frame.remove();
    await flushPromises();
  });

  it('does not request deletion of a direct-borrowed display image when displayOwned is false', async () => {
    const direct = { ...prepared, displayPath: '/original.png', displayOwned: false };
    invoke.mockImplementation(async (command: string) => command === 'prepare_rendered_image' ? direct : undefined);
    openRenderedImageViewer({ src: 'https://example.com/direct.png', fileName: 'direct.png' });
    await flushPromises();
    expect(wrapper.get('img').attributes('src')).toBe('asset://localhost//original.png');
    closeRenderedImageViewer();
    await flushPromises();
    expect(invoke).toHaveBeenCalledWith('release_rendered_image', { path: '/original.png', displayPath: '' });
  });

  it('skips saving to gallery when confirmation is cancelled', async () => {
    showConfirm.mockResolvedValueOnce(false);
    openRenderedImageViewer({ src: 'https://example.com/cancel.png', fileName: 'cancel.png' });
    await flushPromises();
    await wrapper.findAll('button')[3].trigger('click');
    await flushPromises();
    expect(showConfirm).toHaveBeenCalledWith(expect.objectContaining({ title: '保存到相册' }));
    expect(save).not.toHaveBeenCalled();
  });

  it('displays SVG markup directly as a vector blob URL and revokes it on close without raster export', async () => {
    const svgPrepared = {
      path: '/vector.svg',
      displayPath: '',
      displayOwned: false,
      mime: 'image/svg+xml',
      size: 120,
      width: 0,
      height: 0,
      svgMarkup: '<svg width="150" height="150" viewBox="0 0 150 150" xmlns="http://www.w3.org/2000/svg"><circle cx="75" cy="75" r="50"/></svg>',
    };
    const createSpy = vi.spyOn(URL, 'createObjectURL').mockReturnValue('blob:vector-preview');
    const revokeSpy = vi.spyOn(URL, 'revokeObjectURL').mockImplementation(() => {});
    invoke.mockImplementation(async (command: string) => command === 'prepare_rendered_image' ? svgPrepared : undefined);

    openRenderedImageViewer({ src: 'https://example.com/chart.svg', fileName: 'chart.svg' });
    await flushPromises();

    expect(wrapper.get('img').attributes('src')).toBe('blob:vector-preview');
    expect(invoke).toHaveBeenCalledWith('release_rendered_image', { path: '/vector.svg', displayPath: '' });
    expect(invoke).not.toHaveBeenCalledWith('store_temporary_export', expect.anything());

    invoke.mockClear();
    closeRenderedImageViewer();
    await flushPromises();

    expect(revokeSpy).toHaveBeenCalledWith('blob:vector-preview');
    expect(invoke).not.toHaveBeenCalledWith('release_rendered_image', expect.anything());
    createSpy.mockRestore();
    revokeSpy.mockRestore();
  });
});
