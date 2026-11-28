import { ref, watch } from 'vue';
import { convertFileSrc, invoke } from '@tauri-apps/api/core';
import type { Attachment } from '../../../core/types/chat';
import type { AttachmentKind } from './attachmentMeta';

/**
 * Resolves bounded preview thumbnails for image and video attachments.
 * Images without a precomputed thumbnail fall back once to a 512px display derivative
 * and release any app-owned temporary file on cleanup.
 */
export function useAttachmentThumb(
  file: () => Attachment,
  kind: () => AttachmentKind,
) {
  const thumbSrc = ref('');
  const handleThumbError = ref<(event: Event) => void>(() => {});

  watch(
    () => {
      const current = file();
      return [current.hash, current.thumbnailPath, current.status, kind()] as const;
    },
    ([hash, thumbnail, status, currentKind], _old, onCleanup) => {
      let active = true;
      let requestedFallback = false;
      let ownedPath: string | undefined;

      const releaseOwnedImage = () => {
        const path = ownedPath;
        ownedPath = undefined;
        if (path) void invoke('release_attachment_image', { path }).catch(console.warn);
      };

      onCleanup(() => {
        active = false;
        releaseOwnedImage();
      });

      thumbSrc.value = '';
      if (status === 'desktop_only' || (currentKind !== 'image' && currentKind !== 'video')) {
        return;
      }

      const loadImageFallback = async () => {
        if (!active || requestedFallback || !hash || currentKind !== 'image') return;
        requestedFallback = true;
        try {
          const image = await invoke<{ path: string; owned: boolean }>('get_attachment_image', {
            hash,
            purpose: 'display',
            maxDimension: 512,
          });
          if (!active) {
            if (image.owned) await invoke('release_attachment_image', { path: image.path }).catch(console.warn);
            return;
          }
          ownedPath = image.owned ? image.path : undefined;
          thumbSrc.value = convertFileSrc(image.path);
        } catch (error) {
          if (active) {
            releaseOwnedImage();
            thumbSrc.value = '';
            console.warn('[useAttachmentThumb] Preview unavailable:', error);
          }
        }
      };

      handleThumbError.value = (event) => {
        const img = event.target as HTMLImageElement | null;
        if (!active || img?.getAttribute('src') !== thumbSrc.value) return;
        thumbSrc.value = '';
        releaseOwnedImage();
        void loadImageFallback();
      };

      if (thumbnail) {
        try {
          thumbSrc.value = convertFileSrc(thumbnail.replace(/^file:\/\//, ''));
          return;
        } catch {
          // Fall through to bounded image fallback if applicable.
        }
      }

      if (currentKind === 'image') {
        void loadImageFallback();
      }
    },
    { immediate: true },
  );

  return {
    thumbSrc,
    handleThumbError,
  };
}
