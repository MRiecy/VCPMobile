export interface MessageShell {
  avatarColor: string;
  displayName: string;
  isUser: boolean;
}

type AstHash = number;

export type MarkdownNode =
  | { type: "paragraph"; children: InlineNode[]; hash?: AstHash }
  | { type: "heading"; level: number; children: InlineNode[]; hash?: AstHash }
  | {
      type: "code_block";
      lang: string | null;
      code: string;
      highlighted_html: string | null;
      theme: string | null;
      hash?: AstHash;
    }
  | { type: "blockquote"; children: MarkdownNode[]; hash?: AstHash }
  | { type: "list"; ordered: boolean; items: MarkdownNode[][]; hash?: AstHash }
  | {
      type: "table";
      header: InlineNode[][];
      rows: InlineNode[][][];
      wrapper_class: string | null;
      hash?: AstHash;
    }
  | { type: "thematic_break" }
  | { type: "raw_html"; content: string; hash?: AstHash };

export type InlineNode =
  | { type: "text"; value: string }
  | { type: "strong"; children: InlineNode[]; hash?: AstHash }
  | { type: "emphasis"; children: InlineNode[]; hash?: AstHash }
  | { type: "strikethrough"; children: InlineNode[]; hash?: AstHash }
  | { type: "code"; value: string }
  | {
      type: "link";
      href: string;
      title: string | null;
      children: InlineNode[];
      needs_asset_conversion: boolean;
      hash?: AstHash;
    }
  | {
      type: "image";
      src: string;
      alt: string;
      title: string | null;
      needs_asset_conversion: boolean;
      hash?: AstHash;
    }
  | { type: "break" }
  | { type: "inline_math"; content: string; display_mode: boolean; hash?: AstHash }
  | {
      type: "vcp_custom";
      kind: string;
      value?: string;
      children?: InlineNode[];
      hash?: AstHash;
    }
  | { type: "raw_html_inline"; content: string; hash?: AstHash };

export interface ToolCallSummaryItem {
  tool_name: string;
  status: string;
}

export interface ToolResultDetail {
  key: string;
  value: string;
}

interface RenderBlockFields {
  content?: string;
  nodes?: MarkdownNode[];
  tool_name?: string;
  is_complete?: boolean;
  status?: string;
  details?: ToolResultDetail[];
  footer?: string;
  maid?: string;
  valet?: string;
  date?: string;
  file_name?: string;
  folder?: string;
  target?: string;
  replace?: string;
  target_nodes?: MarkdownNode[];
  replace_nodes?: MarkdownNode[];
  theme?: string;
  role?: string;
  is_end?: boolean;
  highlighted_content?: string;
  items?: ToolCallSummaryItem[];
  raw_content?: string;
  kind?: string;
  title?: string;
  summary?: string;
  hash?: string | number;
}

/** 持久化块与流式稳定块的统一渲染形态。每个变体保留其真实必填字段。 */
export type ContentBlock =
  | (RenderBlockFields & { type: "markdown" })
  | (RenderBlockFields & {
      type: "tool-use" | "jev-tool-use";
      tool_name: string;
      content: string;
      // 两种请求的 StreamBlock 均没有此字段，持久化终态会补齐。
      is_complete?: boolean;
    })
  | (RenderBlockFields & {
      type: "tool-result";
      tool_name: string;
      status: string;
      details: ToolResultDetail[];
      footer: string;
    })
  | (RenderBlockFields & {
      type: "diary";
      maid: string;
      date: string;
      content: string;
    })
  | (RenderBlockFields & {
      type: "diary-update";
      maid: string;
      target: string;
      replace: string;
    })
  | (RenderBlockFields & {
      type: "thought";
      theme: string;
      content: string;
      is_complete: boolean;
    })
  | (RenderBlockFields & {
      type: "voice-guidance";
      content: string;
      is_complete: boolean;
    })
  | (RenderBlockFields & { type: "button-click"; content: string })
  | (RenderBlockFields & { type: "html-preview"; content: string })
  | (RenderBlockFields & {
      type: "role-divider";
      role: string;
      is_end: boolean;
    })
  | (RenderBlockFields & { type: "style"; content: string })
  | (RenderBlockFields & {
      type: "tool-call-summary";
      items: ToolCallSummaryItem[];
      raw_content: string;
    })
  | (RenderBlockFields & {
      type: "desktop-fold";
      kind: string;
      title: string;
      summary?: string;
      content: string;
      is_complete: boolean;
    });

/**
 * Attachment 接口定义，严格对齐 Rust 端的 AttachmentSyncDTO / Attachment (仅保留核心字段)
 */
export interface Attachment {
  id?: string; // 纯前端 UI 稳定性标识 (Stable Key)
  type: string;
  name: string;
  size: number;
  progress?: number; // 0-100 的真实上传进度
  transferredBytes?: number; // 未知总量复制时已取得的字节，仅暂存卡片使用
  src: string; // 物理存储路径：真理之源。用于后续超栈文件追踪，或跨端同步时的原始路径参考
  hash?: string;
  status?: "loading" | "processing" | "done" | "ready" | "desktop_only";
  attachmentOrder?: number; // 消息内附件关系的稳定顺序键，不进入同步 DTO
  internalPath?: string; // 手机本地物理路径，仅供前端通过 convertFileSrc 转换为安全 URL
  extractedText?: string;
  imageFrames?: string[];
  thumbnailPath?: string;
  createdAt?: number;
  hiddenInContext?: boolean;
}

/** register_local_file / store_file 返回的完整本地 CAS 注册结果。 */
export interface AttachmentData {
  id: string;
  name: string;
  internalFileName: string;
  internalPath: string;
  type: string;
  size: number;
  hash: string;
  createdAt: number;
  extractedText: string | null;
  thumbnailPath: string | null;
}

export interface AttachmentRegisterProgressDto {
  progress: number;
  stableId: string;
}

export type HubAttachmentDownloadMode = "online" | "offline" | "disabled";

export interface HubAttachmentDownloadProgress {
  hash: string;
  phase: "downloading" | "processing" | string;
  downloadedBytes: number;
  totalBytes: number | null;
  progress: number | null;
}

export interface HubAttachmentDownloadResult {
  hash: string;
  internalPath: string;
  src: string;
  mimeType: string;
  size: number;
  thumbnailPath: string | null;
  status: "ready" | string;
}

export interface HubAttachmentUploadStatusEvent {
  hash: string;
  status: "uploading" | "uploaded" | "error";
  existing?: boolean | null;
  error?: string | null;
}

export interface HubActivityItem {
  ownerType: "agent" | "group";
  ownerId: string;
  topicId: string;
  speaker?: string | null;
  phase: string;
}

export interface LiveReferenceMeta {
  refOrder?: number;
  displayName: string;
  sourcePath: string;
  liveSource: "workspace" | "external" | "note" | string;
  hiddenInContext?: boolean;
}

/**
 * ChatMessage 接口定义，严格对齐 Rust 端的 MessageSyncDTO / ChatMessage
 */
export interface ChatMessage {
  id: string;
  role: string;
  name?: string | null;
  content?: string; // 原文，现在变为按需懒加载的可选字段
  blocks?: ContentBlock[]; // 预编译的 AST 数据块，前端直接渲染
  shell?: MessageShell; // 预计算的外壳属性
  timestamp: number;
  updatedAt?: number;

  isThinking?: boolean;
  agentId?: string;
  groupId?: string;
  isGroupMessage?: boolean;
  finishReason?: string;
  attachments?: Attachment[];
  syncOrigin?: "local" | "hub";
  remoteOrdinal?: number | null;
  liveReferences?: LiveReferenceMeta[];
  topicId?: string;
  content_hash?: string;

  // 以下为纯前端运行时 UI 状态 (Ephemeral)，绝不进行持久化
  tailContent?: string;      // Aurora: 尾随区 Markdown (高频变动)
  tailBlock?: StreamBlock;
  tailOp?: TailTextOp;
  tailFrame?: TailFrame;
  tailSnapshot?: MarkdownNode[];
  isReconnecting?: boolean;  // 🆕 流接续重连中状态
  streamRecoveryState?: "reconnecting" | "waiting_retry";
  isStopping?: boolean;
}

export type AstMutation =
  | { op: "add"; id: string; parent: string; node: MarkdownNode }
  | { op: "add_inline"; id: string; parent: string; node: InlineNode }
  | { op: "add_list_item"; id: string; parent: string; children: MarkdownNode[] }
  | { op: "text"; id: string; value: string }
  | { op: "append"; id: string; chunk: string }
  | { op: "prop"; id: string; key: string; value: string }
  | { op: "replace"; id: string; node: MarkdownNode }
  | { op: "patch_code"; id: string; completed_html: string; active_html: string }
  | { op: "patch_raw_html"; id: string; frozen_html: string; live_html: string; frozen_total: number; seed: boolean }
  | { op: "replace_inline"; id: string; node: InlineNode }
  | { op: "remove"; id: string };

export interface TailFrame {
  streamId: number;
  epoch: number;
  revision: number;
  frameSeq: number;
  reset?: boolean;
  snapshot?: MarkdownNode[];
  mutations?: AstMutation[];
}

/**
 * 流式增量块定义，由 Rust 流式块解析器推送
 * 与 ContentBlock 类似但精简，用于流式期间的增量渲染
 */
interface StreamBlockFields {
  content?: string;
  nodes?: MarkdownNode[];
  /** Aurora tail 的前端运行时渲染模式；稳定块与持久化数据不携带。 */
  render_mode?: TailRenderMode;
  theme?: string;
  is_complete?: boolean;
  tool_name?: string;
  status?: string;
  details?: ToolResultDetail[];
  footer?: string;
  maid?: string;
  valet?: string;
  date?: string;
  file_name?: string;
  folder?: string;
  target?: string;
  replace?: string;
  target_nodes?: MarkdownNode[];
  replace_nodes?: MarkdownNode[];
  role?: string;
  is_end?: boolean;
  highlighted_content?: string;
  items?: ToolCallSummaryItem[];
  raw_content?: string;
  kind?: string;
  title?: string;
  summary?: string;
  hash: string;
}

export type StreamBlock =
  | (StreamBlockFields & { type: "markdown"; content: string })
  | (StreamBlockFields & {
      type: "thought";
      theme: string;
      content: string;
      is_complete: boolean;
    })
  | (StreamBlockFields & {
      type: "voice-guidance";
      content: string;
      is_complete: boolean;
    })
  | (StreamBlockFields & {
      type: "tool-use" | "jev-tool-use";
      tool_name: string;
      content: string;
    })
  | (StreamBlockFields & {
      type: "tool-result";
      tool_name: string;
      status: string;
      details: ToolResultDetail[];
      footer: string;
    })
  | (StreamBlockFields & {
      type: "diary";
      maid: string;
      date: string;
      content: string;
    })
  | (StreamBlockFields & {
      type: "diary-update";
      maid: string;
      target: string;
      replace: string;
    })
  | (StreamBlockFields & { type: "html-preview"; content: string })
  | (StreamBlockFields & {
      type: "role-divider";
      role: string;
      is_end: boolean;
    })
  | (StreamBlockFields & { type: "style"; content: string })
  | (StreamBlockFields & { type: "button-click"; content: string })
  | (StreamBlockFields & {
      type: "tool-call-summary";
      items: ToolCallSummaryItem[];
      raw_content: string;
    })
  | (StreamBlockFields & {
      type: "desktop-fold";
      kind: string;
      title: string;
      summary?: string;
      content: string;
      is_complete: boolean;
    });

export type TailRenderMode = "ast" | "plain";
export type TailBlockType = "markdown" | "html-preview" | "thought" | "voice-guidance";

export interface StableAppend {
  baseCount: number;
  blocks: StreamBlock[];
}

export type TailTextOp =
  | {
      op: "append";
      previousHash?: string;
      content: string;
      hash: string;
      mode: TailRenderMode;
      blockType: TailBlockType;
      thoughtTheme?: string;
    }
  | {
      op: "replace";
      content: string;
      hash: string;
      mode: TailRenderMode;
      blockType: TailBlockType;
      thoughtTheme?: string;
    }
  | { op: "clear" };

/**
 * Aurora 语义沉淀更新，由 Rust 流式管道推送
 */
export interface AuroraUpdate {
  kind: "delta" | "snapshot";
  streamId?: number;
  stableBlocks?: StreamBlock[];
  stableAppend?: StableAppend;
  tailBlock?: StreamBlock;
  tailMode?: TailRenderMode;
  tailOp?: TailTextOp;
  tailFrame?: TailFrame;
  content?: string;
  chunk?: string;
}

export interface AuroraRecoverySnapshot {
  stableBlocks: StreamBlock[];
  tailBlock?: StreamBlock;
  tailMode?: TailRenderMode;
  tailSnapshot: MarkdownNode[];
}

export interface StreamContextDto {
  /** User message that owns this live request/relay, independent of output Channel. */
  originUserMessageId?: string;
  topicId?: string;
  isGroupMessage?: boolean;
  groupId?: string;
  agentId?: string;
  ownerId?: string;
  ownerType?: "agent" | "group";
  agentName?: string;
  turnId?: string;
  requestId?: string;
  /** A persisted or offline-recovered terminal result, not a new live completion. */
  replayed?: boolean;
  [key: string]: unknown;
}

/** Rust `StreamEvent` 的完整 Channel 载荷；Option 字段会被序列化为 null。 */
export interface StreamEventDto {
  type: "thinking" | "reconnecting" | "connected" | "stopping" | "group_turn" | "request_activity" | "aurora" | "end" | "error";
  chunk: unknown | null;
  messageId: string;
  context: StreamContextDto | null;
  finishReason: string | null;
  error: string | null;
  content?: string | null;
  aurora: AuroraUpdate | null;
  blocks: ContentBlock[] | null;
  timestamp: number | null;
  topicUpdatedAt: number | null;
  consumerRevision: number;
}

export interface MessageWriteResultDto {
  blocks: ContentBlock[];
  topicUpdatedAt: number;
}

export interface TopicActivityDto {
  msgCount: number;
  updatedAt: number;
}

export interface ActiveGenerationDto {
  msgId: string;
  topicId: string;
  ownerId: string;
  ownerType: string;
  createdAt: number;
  agentId: string | null;
  agentName: string | null;
  stopRequested: boolean;
}

/** Rust 群轮 owner 的展示快照；前端不据此自行推进队列。 */
export interface GroupTurnSnapshotDto {
  mode?: string;
  phase?: "deciding" | "speaking" | "waiting" | "stopping" | "idle";
  queuedAgentIds?: string[];
  currentAgentId?: string | null;
  autonomousRounds?: number;
  revision?: number;
  stopReason?: string | null;
  error?: string | null;
}

export interface ActiveGroupTurnDto extends GroupTurnSnapshotDto {
  ownerId: string;
  ownerType: "group";
  topicId: string;
  turnId: string;
}

export interface ActiveRequestDto {
  ownerId: string;
  ownerType: "agent" | "group";
  topicId: string;
  requestId: string;
}

/** 连接建立收据仅用于对齐活动范围；正文与生成状态始终由 Channel 交付。 */
export interface ReconnectChatStreamsDto {
  generations: ActiveGenerationDto[];
  groupTurns: ActiveGroupTurnDto[];
  activeRequests: ActiveRequestDto[];
}

export interface InterruptRequestDto {
  success: boolean;
  status: "completed" | "cancelling";
  finishReason?: string;
}

export type GroupChatResultDto =
  | { status: "accepted" | "completed" | "cancelled" | "stopping" | "discarded" | "recovery_pending" }
  | { status: "no_ai_response"; reason: "invite_only" | "no_speakers" };

export interface RegenerateTopicResultDto {
  generation: unknown;
  msgCount: number;
}
