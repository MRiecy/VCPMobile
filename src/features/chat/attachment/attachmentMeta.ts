import type { Attachment } from '../../../core/types/chat';

export type AttachmentKind = 'image' | 'video' | 'audio' | 'document' | 'code' | 'text' | 'other';

const IMAGE_EXTENSIONS = new Set([
  'png', 'jpg', 'jpeg', 'webp', 'gif', 'bmp', 'heic', 'heif', 'avif', 'svg',
]);

const VIDEO_EXTENSIONS = new Set([
  'mp4', 'webm', '3gp', '3g2', 'mov', 'mkv', 'avi', 'flv', 'wmv', 'ts',
]);

const AUDIO_EXTENSIONS = new Set([
  'mp3', 'wav', 'ogg', 'flac', 'aac', 'm4a', 'opus', 'amr', 'wma', 'aiff',
]);

const DOCUMENT_EXTENSIONS = new Set([
  'pdf', 'doc', 'docx', 'xls', 'xlsx', 'ppt', 'pptx',
]);

const TEXT_EXTENSIONS = new Set([
  'txt', 'md', 'csv', 'log',
]);

const CODE_EXTENSIONS = new Set([
  'js', 'mjs', 'bat', 'sh', 'ts', 'tsx', 'jsx', 'vue', 'rs', 'py', 'java',
  'c', 'cpp', 'h', 'hpp', 'cs', 'go', 'rb', 'php', 'swift', 'kt', 'kts',
  'css', 'html', 'xml', 'yaml', 'yml', 'toml', 'ini', 'sql', 'json', 'jsonc',
  'dart', 'lua', 'r', 'pl', 'ex', 'exs', 'zig', 'hs', 'scala', 'groovy',
  'd', 'nim', 'cr',
]);

const ALL_INLINE_TEXT_EXTENSIONS = new Set([
  ...TEXT_EXTENSIONS,
  ...CODE_EXTENSIONS,
]);

export function getFileExtension(name: string): string {
  const leaf = name.split(/[/\\]/).pop() ?? '';
  const dot = leaf.lastIndexOf('.');
  if (dot <= 0 || dot === leaf.length - 1) return '';
  return leaf.slice(dot + 1).toLowerCase();
}

export function classifyAttachment(mimeType: string, fileName: string): AttachmentKind {
  const mime = (mimeType || '').toLowerCase();
  const ext = getFileExtension(fileName);

  // `.ts` exists in both code and MPEG-TS video; disambiguate via MIME first.
  if (ext === 'ts') {
    return mime.startsWith('video/') ? 'video' : 'code';
  }
  if (IMAGE_EXTENSIONS.has(ext)) return 'image';
  if (VIDEO_EXTENSIONS.has(ext)) return 'video';
  if (AUDIO_EXTENSIONS.has(ext)) return 'audio';
  if (DOCUMENT_EXTENSIONS.has(ext)) return 'document';
  if (CODE_EXTENSIONS.has(ext)) return 'code';
  if (TEXT_EXTENSIONS.has(ext)) return 'text';

  if (mime.startsWith('image/')) return 'image';
  if (mime.startsWith('video/')) return 'video';
  if (mime.startsWith('audio/')) return 'audio';
  if (mime.startsWith('text/')) return 'text';
  if (
    mime.includes('pdf') ||
    mime.includes('word') ||
    mime.includes('excel') ||
    mime.includes('powerpoint') ||
    mime.includes('msword') ||
    mime.includes('sheet') ||
    mime.includes('presentation')
  ) {
    return 'document';
  }
  if (
    mime.includes('javascript') ||
    mime.includes('ecmascript') ||
    mime.includes('json') ||
    mime.includes('xml')
  ) {
    return 'code';
  }
  if (mime.includes('application/') && !mime.includes('octet-stream')) {
    return 'document';
  }
  return 'other';
}

export function isInlineImage(att: Attachment): boolean {
  const ext = getFileExtension(att.name);
  const mime = (att.type || '').toLowerCase();
  return IMAGE_EXTENSIONS.has(ext) || mime.startsWith('image/');
}

export function isInlineText(att: Attachment): boolean {
  const ext = getFileExtension(att.name);
  const mime = (att.type || '').toLowerCase();
  if (ext === 'ts') return !mime.startsWith('video/');
  if (ext && !ALL_INLINE_TEXT_EXTENSIONS.has(ext)) return false;
  if (ALL_INLINE_TEXT_EXTENSIONS.has(ext)) return true;
  return (
    mime.startsWith('text/') ||
    mime === 'application/json' ||
    mime === 'application/javascript' ||
    mime === 'application/x-javascript'
  );
}

export function formatFileSize(bytes?: number): string {
  if (!bytes || bytes <= 0) return '0 B';
  const k = 1024;
  const sizes = ['B', 'KB', 'MB', 'GB'];
  const i = Math.min(sizes.length - 1, Math.floor(Math.log(bytes) / Math.log(k)));
  return `${parseFloat((bytes / Math.pow(k, i)).toFixed(1))} ${sizes[i]}`;
}

export function truncateFileName(name: string, maxLength: number = 22): string {
  if (!name || name.length <= maxLength) return name;
  const lastDot = name.lastIndexOf('.');
  if (lastDot <= 0) return `${name.slice(0, maxLength - 1)}…`;
  const baseName = name.slice(0, lastDot);
  const ext = name.slice(lastDot);
  const maxBaseLength = maxLength - ext.length - 1;
  if (maxBaseLength <= 3) return `${name.slice(0, maxLength - 1)}…`;
  return `${baseName.slice(0, maxBaseLength)}…${ext}`;
}

export function getAttachmentBadge(kind: AttachmentKind, fileName: string): string {
  const ext = getFileExtension(fileName);
  if (ext) return ext.toUpperCase();
  switch (kind) {
    case 'image': return 'IMG';
    case 'video': return 'VIDEO';
    case 'audio': return 'AUDIO';
    case 'document': return 'DOC';
    case 'code': return 'CODE';
    case 'text': return 'TXT';
    default: return 'FILE';
  }
}
