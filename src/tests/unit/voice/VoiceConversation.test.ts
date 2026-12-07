import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { flushPromises } from '@vue/test-utils';
import { createVoiceConversation, type VoiceCallSnapshot, type VoiceServiceView } from '../../../features/chat/voice/voiceConversation';
import type { ConversationKey } from '../../../core/stores/chatSessionStore';
import { emitTauriEvent, invokeMock, listenMock, mockInvoke } from '../../mocks/tauri';

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

const key: ConversationKey = { ownerId: 'agent', ownerType: 'agent', topicId: 'topic', epoch: 1 };
let onView: ReturnType<typeof vi.fn<(view: VoiceServiceView) => void>>;
let onSnapshot: ReturnType<typeof vi.fn<(snapshot: VoiceCallSnapshot | null) => void>>;
let onTargetDeleted: ReturnType<typeof vi.fn<(snapshot: VoiceCallSnapshot) => void>>;
let controller: ReturnType<typeof createVoiceConversation>;
let connectDocument: ReturnType<typeof vi.fn<() => Promise<string>>>;
async function beginCall() {
  const id = controller.begin();
  await flushPromises();
  return id;
}

function snapshot(overrides: Partial<VoiceCallSnapshot> = {}): VoiceCallSnapshot {
  return {
    callId: 'restored-call', target: { ownerId: 'agent', ownerType: 'agent', topicId: 'topic' },
    revision: 1, active: true, micState: 'closed', micStopReason: null, inputState: 'idle',
    replyState: 'idle', ttsState: 'idle', partial: '', error: null, notice: null,
    inputSessionId: null, lastPersistedMessageId: null,
    ...overrides,
  };
}

beforeEach(() => {
  onView = vi.fn();
  onSnapshot = vi.fn();
  onTargetDeleted = vi.fn();
  connectDocument = vi.fn().mockResolvedValue('document-1');
  mockInvoke('get_voice_conversation_snapshot', () => null);
  mockInvoke('begin_voice_conversation', args => snapshot({ callId: args!.callId as string }));
  controller = createVoiceConversation({
    conversation: () => key, window: () => ({ documentId: 1, focusRevision: 4, windowRevision: 5, anchorId: null }),
    connectDocument, onView, onSnapshot, onTargetDeleted,
  });
});
afterEach(() => controller.dispose());

describe('Rust voice conversation projection', () => {
  it('binds an explicit start intent to its target without exporting the Vue epoch', async () => {
    const callId = await beginCall();
    expect(invokeMock).toHaveBeenCalledWith('begin_voice_conversation', {
      callId, target: { ownerId: 'agent', ownerType: 'agent', topicId: 'topic' }, documentId: 1, expectedFocusRevision: 4,
    });
    expect(invokeMock.mock.calls.map(([name]) => name)).toEqual(['begin_voice_conversation']);
    expect(listenMock).toHaveBeenCalledExactlyOnceWith('vcp-voice-call', expect.any(Function));
  });

  it('subscribes before restoring a snapshot and never opens input or starts a new call on restore', async () => {
    mockInvoke('get_voice_conversation_snapshot', () => {
      expect(listenMock).toHaveBeenCalledWith('vcp-voice-call', expect.any(Function));
      return snapshot({ inputState: 'transcribing', partial: '后台录好的话' });
    });
    await controller.recover();
    expect(onSnapshot).toHaveBeenLastCalledWith(expect.objectContaining({ micState: 'closed', inputState: 'transcribing' }));
    expect(onView).toHaveBeenLastCalledWith({ state: 'recognizing', message: '正在识别', partialText: '后台录好的话' });
    expect(invokeMock.mock.calls.map(([name]) => name)).toEqual(['get_voice_conversation_snapshot']);
  });

  it('keeps the newer event when an older recovery snapshot arrives afterwards', async () => {
    const pending = deferred<VoiceCallSnapshot>();
    mockInvoke('get_voice_conversation_snapshot', () => pending.promise);
    const recovering = controller.recover();
    await flushPromises();
    emitTauriEvent('vcp-voice-call', snapshot({ revision: 4, ttsState: 'speaking', replyState: 'finished' }));
    pending.resolve(snapshot({ revision: 3, replyState: 'generating' }));
    await expect(recovering).resolves.toMatchObject({ revision: 4, ttsState: 'speaking' });
    expect(onSnapshot).toHaveBeenCalledOnce();
    expect(onView).toHaveBeenLastCalledWith(expect.objectContaining({ state: 'speaking' }));
  });

  it('sends one hangup intent and ignores late active snapshots for that call', async () => {
    const callId = await beginCall();
    controller.stop();
    emitTauriEvent('vcp-voice-call', snapshot({ callId, revision: 10, ttsState: 'speaking' }));
    await flushPromises();
    expect(invokeMock).toHaveBeenCalledWith('end_voice_conversation', { callId });
    expect(onView).toHaveBeenLastCalledWith({ state: 'off', message: '', partialText: '' });
    expect(invokeMock.mock.calls.some(([name]) => ['stop_tts', 'interrupt_chat_attempt', 'claim_voice_transcript', 'finish_tts_chat'].includes(name))).toBe(false);
  });

  it('announces a live deletion once and silently restores an already ended call', async () => {
    const ended = snapshot({ active: false, endReason: 'target_deleted', revision: 3 });
    mockInvoke('get_voice_conversation_snapshot', () => ended);
    await expect(controller.recover()).resolves.toMatchObject({ endReason: 'target_deleted' });
    emitTauriEvent('vcp-voice-call', { ...ended, revision: 4 });
    expect(onTargetDeleted).not.toHaveBeenCalled();
    const removed = { ...ended, callId: 'new-call', revision: 5 };
    emitTauriEvent('vcp-voice-call', removed);
    emitTauriEvent('vcp-voice-call', { ...removed, revision: 6, error: 'cleanup failed' });
    expect(onTargetDeleted).toHaveBeenCalledExactlyOnceWith(removed);
  });

  it('keeps a live call visible and retryable when the hangup command fails', async () => {
    const callId = await beginCall();
    const ending = deferred<void>();
    mockInvoke('end_voice_conversation', () => ending.promise);
    mockInvoke('get_voice_conversation_snapshot', () => snapshot({ callId, revision: 2 }));
    const stopped = controller.stop();
    expect(onSnapshot).toHaveBeenLastCalledWith(expect.objectContaining({ active: true, callId }));
    ending.reject(new Error('end failed'));
    await expect(stopped).rejects.toThrow('end failed');
    expect(onSnapshot).toHaveBeenLastCalledWith(expect.objectContaining({ active: true, callId, revision: 2 }));
    mockInvoke('end_voice_conversation', () => emitTauriEvent('vcp-voice-call', snapshot({ callId, revision: 3, active: false })));
    await controller.stop();
    expect(onSnapshot).toHaveBeenLastCalledWith(expect.objectContaining({ active: false, callId }));
  });

  it('ignores a recovery response that predates a new explicit start intent', async () => {
    const pending = deferred<VoiceCallSnapshot>();
    mockInvoke('get_voice_conversation_snapshot', () => pending.promise);
    const recovering = controller.recover();
    await flushPromises();
    const newCallId = await beginCall();
    pending.resolve(snapshot({ revision: 50, callId: 'old-call' }));
    await expect(recovering).resolves.toBeNull();
    expect(onSnapshot).toHaveBeenLastCalledWith(expect.objectContaining({ callId: newCallId }));
  });

  it('does not let an empty recovery snapshot cancel a begin intent still being accepted', async () => {
    const beginning = deferred<VoiceCallSnapshot>();
    let callId = '';
    mockInvoke('begin_voice_conversation', args => {
      callId = args!.callId as string;
      return beginning.promise;
    });
    const starting = controller.begin();
    await flushPromises();
    await controller.recover();
    expect(onSnapshot).not.toHaveBeenCalled();
    beginning.resolve(snapshot({ callId }));
    await flushPromises();
    expect(starting).toBe(callId);
    expect(onSnapshot).toHaveBeenLastCalledWith(expect.objectContaining({ active: true, callId }));
  });

  it('starts document connection in parallel with begin_voice_conversation on openMicrophone', async () => {
    const beginning = deferred<VoiceCallSnapshot>();
    const documentConnect = deferred<string>();
    let callId = '';
    mockInvoke('begin_voice_conversation', args => {
      callId = args!.callId as string;
      return beginning.promise;
    });
    mockInvoke('start_voice_microphone', () => ({ configured: true }));
    connectDocument.mockReturnValueOnce(documentConnect.promise);

    const opening = controller.openMicrophone();
    expect(connectDocument).toHaveBeenCalledTimes(1);
    await flushPromises();
    expect(invokeMock.mock.calls.map(([name]) => name)).toEqual(['begin_voice_conversation']);

    documentConnect.resolve('document-parallel');
    beginning.resolve(snapshot({ callId }));
    await expect(opening).resolves.toEqual({ configured: true });
    expect(invokeMock).toHaveBeenLastCalledWith('start_voice_microphone', expect.objectContaining({
      callId,
      documentId: 'document-parallel',
    }));
  });

  it('cancels an unsubmitted microphone intent without a native start or close', async () => {
    const beginning = deferred<VoiceCallSnapshot>();
    let callId = '';
    mockInvoke('begin_voice_conversation', args => {
      callId = args!.callId as string;
      return beginning.promise;
    });
    const opening = controller.openMicrophone();
    await flushPromises();
    await controller.closeMicrophone();
    beginning.resolve(snapshot({ callId }));
    await expect(opening).resolves.toBeNull();
    expect(invokeMock.mock.calls.map(([name]) => name)).toEqual(['begin_voice_conversation']);
  });

  it('leaves admission ordering and late settlement to Rust after early close', async () => {
    const first = deferred<{ configured: boolean }>();
    const closing = deferred<void>();
    mockInvoke('start_voice_microphone', () => first.promise);
    mockInvoke('close_voice_microphone', () => closing.promise);
    const opening = controller.openMicrophone();
    await flushPromises();
    const original = invokeMock.mock.calls.find(([name]) => name === 'start_voice_microphone')![1]!;
    const stopping = controller.closeMicrophone();
    await flushPromises();
    expect(invokeMock).toHaveBeenLastCalledWith('close_voice_microphone', {
      callId: original.callId, sessionId: original.sessionId, documentId: 'document-1',
    });
    mockInvoke('start_voice_microphone', () => ({ configured: true }));
    await expect(controller.openMicrophone()).resolves.toEqual({ configured: true });
    first.resolve({ configured: true });
    await expect(opening).resolves.toBeNull();
    expect(invokeMock.mock.calls.filter(([name]) => name === 'close_voice_microphone')).toHaveLength(1);
    closing.resolve();
    await stopping;
  });
});
