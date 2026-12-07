import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createPinia, disposePinia, setActivePinia, type Pinia } from 'pinia';
import { reactive } from 'vue';
import { flushPromises } from '@vue/test-utils';
import { useVoiceCallStore } from '../../../features/chat/voice/voiceCallStore';
import type { ConversationKey } from '../../../core/stores/chatSessionStore';
import type { VoiceAudioEnd, VoiceAudioFrame } from '../../../features/chat/voice/microphoneMonitor';
import type { VoiceCallSnapshot } from '../../../features/chat/voice/voiceConversation';
import { invokeMock } from '../../mocks/tauri';

const context = vi.hoisted(() => ({
  session: {} as {
    currentConversationKey: ConversationKey | null;
    isConversationCurrent: (key: ConversationKey | null) => boolean;
  },
  lifecycle: {} as { isBackground: boolean },
  start: vi.fn<() => Promise<{ configured: boolean } | null>>(),
  stop: vi.fn(),
  detach: vi.fn(),
  endCall: vi.fn(),
  disposeConversation: vi.fn(),
  recover: vi.fn(),
  onSnapshot: undefined as ((snapshot: VoiceCallSnapshot | null) => void) | undefined,
  onLevel: undefined as ((level: number, bands: readonly number[]) => void) | undefined,
  onEnded: undefined as ((event: VoiceAudioEnd) => void) | undefined,
  onFrame: undefined as ((frame: VoiceAudioFrame) => void) | undefined,
  autoPublishOnOpen: true,
}));

vi.mock('../../../core/stores/chatSessionStore', () => ({ useChatSessionStore: () => context.session }));
vi.mock('../../../core/stores/appLifecycle', () => ({ useAppLifecycleStore: () => context.lifecycle }));
vi.mock('../../../features/chat/voice/voiceConversation', () => ({
  createVoiceConversation: (options: { onSnapshot: (snapshot: VoiceCallSnapshot | null) => void }) => {
    context.onSnapshot = options.onSnapshot;
    return { openMicrophone: () => {
      if (!context.onSnapshot) throw new Error('missing listener');
      if (context.autoPublishOnOpen) publishCapture('closed');
      return context.start();
    }, stop: context.endCall, closeMicrophone: context.stop,
      recover: context.recover, dispose: context.disposeConversation };
  },
}));
vi.mock('../../../features/chat/voice/microphoneMonitor', () => ({
  createMicrophoneMonitor: (onLevel: (level: number, bands: readonly number[]) => void,
    onEnded: (event: VoiceAudioEnd) => void, onFrame: (frame: VoiceAudioFrame) => void) => {
    context.onLevel = onLevel;
    context.onEnded = onEnded;
    context.onFrame = onFrame;
    return { observe: vi.fn(), detach: context.detach };
  },
}));

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((finish, fail) => { resolve = finish; reject = fail; });
  return { promise, resolve, reject };
}

let pinia: Pinia;
function publishCapture(micState: VoiceCallSnapshot['micState'], micStopReason: string | null = null) {
  context.onSnapshot?.({
    callId: 'call', target: { ownerId: 'agent', ownerType: 'agent', topicId: 'topic' }, revision: 1,
    active: true, micState, micStopReason, inputState: 'idle', replyState: 'idle', ttsState: 'idle',
    partial: '', error: null, notice: null, inputSessionId: 'capture', lastPersistedMessageId: null,
  });
}
beforeEach(() => {
  pinia = createPinia();
  setActivePinia(pinia);
  context.session = reactive({
    currentConversationKey: { ownerId: 'agent', ownerType: 'agent', topicId: 'topic', epoch: 1 },
    isConversationCurrent: (key: ConversationKey | null) => {
      const current = context.session.currentConversationKey;
      return !!key && !!current && key.ownerId === current.ownerId && key.ownerType === current.ownerType
        && key.topicId === current.topicId && key.epoch === current.epoch;
    },
  });
  context.lifecycle = reactive({ isBackground: false });
  context.start.mockReset().mockImplementation(async () => {
    publishCapture('listening');
    return { configured: true };
  });
  context.stop.mockReset().mockImplementation(async () => { publishCapture('closed', 'requested'); });
  context.detach.mockReset();
  context.endCall.mockReset().mockImplementation(async () => context.onSnapshot?.(null));
  context.disposeConversation.mockReset();
  context.recover.mockReset().mockResolvedValue(null);
  context.onLevel = undefined;
  context.onEnded = undefined;
  context.onFrame = undefined;
  context.autoPublishOnOpen = true;
});

afterEach(() => disposePinia(pinia));

describe('voice call lifecycle', () => {
  it('requires a current conversation and does not start twice for one call', async () => {
    context.session.currentConversationKey = null;
    const store = useVoiceCallStore();
    store.start();
    expect(store.active).toBe(false);
    expect(context.start).not.toHaveBeenCalled();

    context.session.currentConversationKey = { ownerId: 'agent', ownerType: 'agent', topicId: 'topic', epoch: 1 };
    store.start();
    store.start();
    await flushPromises();
    expect(store.active).toBe(true);
    expect(store.microphoneState).toBe('on');
    expect(context.start).toHaveBeenCalledOnce();
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it('keeps the call scene with a recoverable error after permission rejection', async () => {
    context.start.mockRejectedValueOnce('voice_audio: startVoiceAudio: microphone_permission_denied');
    const store = useVoiceCallStore();
    store.start();
    await flushPromises();

    expect(store.active).toBe(true);
    expect(store.microphoneState).toBe('error');
    expect(store.errorMessage).toContain('麦克风权限未开启');
    expect(invokeMock).not.toHaveBeenCalled();

    store.toggleMicrophone();
    await flushPromises();
    expect(store.microphoneState).toBe('on');
    expect(store.errorMessage).toBe('');
  });

  it('ignores a microphone request that resolves after mute or hangup', async () => {
    const store = useVoiceCallStore();
    for (const action of ['mute', 'hangup'] as const) {
      context.stop.mockClear();
      context.endCall.mockClear();
      const request = deferred<{ configured: boolean }>();
      context.start.mockReturnValueOnce(request.promise);
      store.start();
      expect(store.microphoneState).toBe('requesting');
      if (action === 'mute') store.toggleMicrophone();
      else store.end();
      request.resolve({ configured: true });
      await flushPromises();
      expect(action === 'mute' ? context.stop : context.endCall).toHaveBeenCalledOnce();
      expect(store.active).toBe(action === 'mute');
      expect(store.microphoneState).toBe('off');
      expect(store.level).toBe(0);
      if (store.active) store.end();
    }
  });

  it('does not let an older call settlement overwrite a new call', async () => {
    const oldRequest = deferred<{ configured: boolean }>();
    const newRequest = deferred<{ configured: boolean }>();
    context.start.mockReturnValueOnce(oldRequest.promise).mockReturnValueOnce(newRequest.promise);
    const store = useVoiceCallStore();
    store.start();
    store.end();
    store.start();

    oldRequest.reject(new DOMException('Old denial', 'NotAllowedError'));
    await flushPromises();
    expect(store.active).toBe(true);
    expect(store.microphoneState).toBe('requesting');
    expect(store.errorMessage).toBe('');

    publishCapture('listening');
    newRequest.resolve({ configured: true });
    await flushPromises();
    expect(store.microphoneState).toBe('on');
  });

  it('projects native background closure and requires an explicit tap to resume', async () => {
    const store = useVoiceCallStore();
    store.start();
    await flushPromises();
    context.onLevel!(0.8, [0.2, 0.8, 0.4]);
    expect(store.level).toBe(0.8);
    expect(store.bands).toEqual([0.2, 0.8, 0.4]);

    context.lifecycle.isBackground = true;
    publishCapture('closed', 'background');
    await flushPromises();
    expect(context.stop).not.toHaveBeenCalled();
    expect(store.active).toBe(true);
    expect(store.microphoneState).toBe('off');
    expect(store.level).toBe(0);
    expect(store.bands).toEqual([]);
    store.toggleMicrophone();
    expect(context.start).toHaveBeenCalledOnce();

    context.lifecycle.isBackground = false;
    await flushPromises();
    expect(context.start).toHaveBeenCalledOnce();
    store.toggleMicrophone();
    await flushPromises();
    expect(context.start).toHaveBeenCalledTimes(2);
    expect(store.microphoneState).toBe('on');
  });

  it('restores closed input and ongoing playback as independent state without reacquiring the microphone', async () => {
    const store = useVoiceCallStore();
    const snapshot: VoiceCallSnapshot = {
      callId: 'restored', target: { ownerId: 'agent', ownerType: 'agent', topicId: 'topic' },
      revision: 8, active: true, micState: 'closed', micStopReason: null, inputState: 'transcribing',
      replyState: 'finished', ttsState: 'speaking', partial: '已录内容', error: null, notice: null,
      inputSessionId: null, lastPersistedMessageId: null,
    };
    context.recover.mockImplementation(async () => { context.onSnapshot!(snapshot); return snapshot; });
    await store.recover();
    expect(store.active).toBe(true);
    expect(store.microphoneState).toBe('off');
    expect(store.ttsState).toBe('speaking');
    expect(store.playbackActive).toBe(true);
    expect(context.start).not.toHaveBeenCalled();
    context.lifecycle.isBackground = true;
    expect(store.playbackActive).toBe(true);
    expect(context.endCall).not.toHaveBeenCalled();
  });

  it('exposes optimistic entering state before first snapshot, resets on failure, and streams meter updates', async () => {
    context.autoPublishOnOpen = false;
    const store = useVoiceCallStore();
    const failedStart = deferred<{ configured: boolean }>();
    const samples: Array<{ level: number; length: number }> = [];
    const unsubscribe = store.subscribeAudioMeter(sample => {
      samples.push({ level: sample.level, length: sample.bands.length });
    });

    context.start.mockReturnValueOnce(failedStart.promise);
    store.start();
    expect(store.entering).toBe(true);
    expect(store.active).toBe(false);

    failedStart.reject(new Error('stale_navigation'));
    await flushPromises();
    expect(store.entering).toBe(false);
    expect(store.active).toBe(false);

    const pending = deferred<{ configured: boolean }>();
    context.start.mockReturnValueOnce(pending.promise);
    store.start();
    expect(store.entering).toBe(true);
    expect(store.active).toBe(false);

    publishCapture('listening');
    expect(store.entering).toBe(false);
    expect(store.active).toBe(true);

    context.onLevel!(0.65, [0.1, 0.5, 0.9]);
    expect(samples[samples.length - 1]).toEqual({ level: 0.65, length: 3 });

    unsubscribe();
    context.onLevel!(0.2, [0.2]);
    expect(samples[samples.length - 1]).toEqual({ level: 0.65, length: 3 });

    pending.resolve({ configured: true });
    await flushPromises();
    store.end();
    await flushPromises();
    expect(store.entering).toBe(false);
    expect(store.active).toBe(false);
  });

  it('maps native errors without leaking diagnostics and keeps normal closure silent', () => {
    const warning = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const store = useVoiceCallStore();
    const snapshot: VoiceCallSnapshot = {
      callId: 'restored', target: { ownerId: 'agent', ownerType: 'agent', topicId: 'topic' },
      revision: 1, active: true, micState: 'closed', micStopReason: 'audio_focus_lost', inputState: 'idle',
      replyState: 'idle', ttsState: 'idle', partial: '', error: null, notice: null,
      inputSessionId: null, lastPersistedMessageId: null,
    };
    context.onSnapshot!(snapshot);
    expect(store.microphoneState).toBe('error');
    expect(store.errorMessage).toContain('音频已被其他应用接管');
    expect(warning).not.toHaveBeenCalled();

    context.onSnapshot!({ ...snapshot, micStopReason: 'voice_model_unavailable: ORT_INTERNAL_DETAILS' });
    expect(store.errorMessage).toContain('本地人声检测模型暂不可用');
    expect(store.errorMessage).not.toContain('ORT_INTERNAL_DETAILS');

    for (const micStopReason of ['requested', 'background', 'voice_cancelled', null]) {
      context.onSnapshot!({ ...snapshot, micStopReason });
      expect(store.microphoneState).toBe('off');
      expect(store.errorMessage).toBe('');
    }
    warning.mockRestore();
  });
});
