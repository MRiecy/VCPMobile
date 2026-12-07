import { computed, onScopeDispose, ref, watch } from 'vue';
import { defineStore } from 'pinia';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { useChatSessionStore } from './chatSessionStore';
import { useAssistantStore } from './assistant';
import { useAttachmentStore } from './attachmentStore';
import { useNotificationStore } from './notification';
import { isAndroid } from '../utils/platform';
import type { Attachment } from '../types/chat';

export interface ShareIdentity { generation: number; deliveryId: string }
export interface CurrentShare extends ShareIdentity {
  state: 'receiving' | 'ready' | 'prepared' | 'failed';
  error?: string;
  text: string;
  items: Array<{ itemId: string; fileName: string; sha256?: string; error?: string; attachment?: Attachment }>;
  attachments: Attachment[];
}
export interface ShareHandoff extends ShareIdentity {
  agentId: string;
  topicId: string;
  text: string;
  attachments: Attachment[];
}
export type ShareReadResult =
  | { status: 'unavailable' }
  | { status: 'available'; current: CurrentShare | null; needsPreparation: boolean };

export const useShareStore = defineStore('share', () => {
  const current = ref<CurrentShare | null>(null);
  const pendingInjection = ref<ShareHandoff | null>(null);
  const selectorOpen = ref(false);
  const busy = ref(false);
  const session = useChatSessionStore();
  const assistant = useAssistantStore();
  let readInFlight: Promise<void> | null = null;
  let readAgain = false;
  let preparingId: string | null = null;
  let lastSettled: ShareIdentity | null = null;
  let disposed = false;
  let listening: Promise<void> | null = null;
  let unlisten: (() => void) | null = null;
  const failures = computed(() => current.value?.items.filter(item => item.error) ?? []);
  const identity = (value: ShareIdentity): ShareIdentity => ({ generation: value.generation, deliveryId: value.deliveryId });
  const isCurrent = (value: ShareIdentity) => current.value?.generation === value.generation && current.value?.deliveryId === value.deliveryId;
  const isSettled = (value: ShareIdentity) => Boolean(
    lastSettled && (
      value.generation < lastSettled.generation
      || (value.generation === lastSettled.generation && value.deliveryId === lastSettled.deliveryId)
    ),
  );
  const markSettled = (value: ShareIdentity) => {
    if (!lastSettled || value.generation >= lastSettled.generation) {
      lastSettled = identity(value);
    }
  };
  const releaseHandoffAttachments = (handoff: ShareHandoff) => {
    const attachments = useAttachmentStore();
    const hashes = new Set(
      handoff.attachments.map(item => item.hash).filter((hash): hash is string => Boolean(hash)),
    );
    for (const hash of hashes) attachments.discardUnreferencedHash(hash);
  };
  const closeSelector = () => {
    void discard();
  };
  const showSelector = () => {
    if (!current.value || !['ready', 'prepared', 'failed'].includes(current.value.state)) return;
    selectorOpen.value = true;
  };
  const notify = (error: unknown) => useNotificationStore().addNotification({
    type: 'error', title: '分享处理失败', message: error instanceof Error ? error.message : String(error), toastOnly: false,
  });
  const apply = (value: CurrentShare | null): boolean => {
    if (value && isSettled(value)) return false;
    if (value && current.value && value.generation < current.value.generation) return false;
    const changed = value?.deliveryId !== current.value?.deliveryId;
    if (changed) selectorOpen.value = false;
    current.value = value;
    if (value && ['ready', 'prepared', 'failed'].includes(value.state) && changed) showSelector();
    return true;
  };
  const prepare = async () => {
    const share = current.value;
    if (!share || !['ready', 'prepared'].includes(share.state) || preparingId === share.deliveryId) return;
    preparingId = share.deliveryId;
    busy.value = true;
    try {
      const result = await invoke<CurrentShare>('prepare_current_share', { ...identity(share) });
      if (isCurrent(share) && apply(result)) showSelector();
    } catch (error) { if (isCurrent(share)) throw error; }
    finally { if (preparingId === share.deliveryId) { preparingId = null; busy.value = false; } }
  };
  const readCurrent = (): Promise<void> => {
    if (disposed) return Promise.resolve();
    if (readInFlight) { readAgain = true; return readInFlight; }
    readInFlight = (async () => {
      const observed = current.value;
      const result = await invoke<ShareReadResult>('read_current_share');
      if (disposed || result.status === 'unavailable') return;
      const value = result.current;
      // An empty read has no generation; it cannot erase a share accepted or
      // settled while this snapshot was in flight.
      if (value === null && current.value !== observed) return;
      if (!apply(value)) return;
      if (value && result.needsPreparation) void prepare().catch(notify);
      else if (value && ['prepared', 'failed'].includes(value.state)) showSelector();
    })().finally(() => {
      readInFlight = null;
      if (readAgain && !disposed) { readAgain = false; void readCurrent().catch(notify); }
    });
    return readInFlight;
  };
  const refresh = (): Promise<void> => {
    return isAndroid ? pollAndroid() : readCurrent();
  };
  const ensureListening = (): Promise<void> => {
    if (disposed || unlisten) return Promise.resolve();
    if (listening) return listening;
    listening = listen('vcp-share-inbox-changed', () => {
      if (!disposed) void readCurrent().catch(notify);
    }).then(stop => {
      if (disposed) stop();
      else unlisten = stop;
    }).finally(() => { listening = null; });
    return listening;
  };
  const pollAndroid = async () => {
    await ensureListening();
    if (disposed) return;
    // Rust reads and accepts the native current slot itself; no payload or cached
    // admission result crosses this call.
    await invoke<void>('receive_android_share');
    await readCurrent();
  };
  const confirmShare = async (agentId: string, allowPartial = false) => {
    const share = current.value;
    if (!share || busy.value) return;
    const intent = session.beginNavigation();
    busy.value = true;
    try {
      const handoff = await invoke<ShareHandoff>('bind_current_share', {
        ...identity(share), agentId, allowPartial,
      });
      markSettled(handoff);
      if (isCurrent(handoff)) {
        current.value = null;
        selectorOpen.value = false;
      }
      if (!session.isNavigationCurrent(intent)) {
        releaseHandoffAttachments(handoff);
        return;
      }
      try {
        if (!assistant.agents.length) await assistant.fetchAgentsAndGroups();
        if (!session.isNavigationCurrent(intent)) {
          releaseHandoffAttachments(handoff);
          return;
        }
        const status = await session.selectTopicById(handoff.agentId, 'agent', handoff.topicId, intent);
        if (!session.isNavigationCurrent(intent)) {
          releaseHandoffAttachments(handoff);
          return;
        }
        if (status === 'accepted') {
          if (pendingInjection.value) releaseHandoffAttachments(pendingInjection.value);
          pendingInjection.value = handoff;
        } else {
          releaseHandoffAttachments(handoff);
          session.notifyNavigationResult(status);
        }
      } catch (error) {
        releaseHandoffAttachments(handoff);
        if (session.isNavigationCurrent(intent)) {
          useNotificationStore().addNotification({ type: 'error', title: '分享话题已创建，打开失败', message: String(error), toastOnly: true });
        }
      }
    } catch (error) { notify(error); }
    finally { busy.value = false; }
  };
  const takePendingInjection = (agentId: string, topicId: string): ShareHandoff | null => {
    const pending = pendingInjection.value;
    if (!pending || pending.agentId !== agentId || pending.topicId !== topicId) return null;
    pendingInjection.value = null;
    return pending;
  };
  watch(
    () => [session.currentSelectedItem?.type, session.currentSelectedItem?.id, session.currentTopicId] as const,
    ([ownerType, ownerId, topicId]) => {
      const pending = pendingInjection.value;
      if (pending && (ownerType !== 'agent' || ownerId !== pending.agentId || topicId !== pending.topicId)) {
        pendingInjection.value = null;
        releaseHandoffAttachments(pending);
      }
    },
  );
  const discard = async () => {
    if (!current.value) return;
    const share = identity(current.value);
    try {
      await invoke('discard_current_share', { ...share });
      markSettled(share);
      if (isCurrent(share)) {
        current.value = null;
        selectorOpen.value = false;
      }
    } catch (error) { notify(error); }
  };
  onScopeDispose(() => {
    disposed = true;
    readAgain = false;
    pendingInjection.value = null;
    unlisten?.();
    unlisten = null;
  });
  return { current, pendingInjection, failures, selectorOpen, busy, refresh, readCurrent, prepare, pollAndroid, confirmShare, takePendingInjection, discard, closeSelector, notify };
});
