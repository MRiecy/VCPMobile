# VChat Hub 移动端约定

移动端中枢子系统由 `src-tauri/src/vcp_modules/hub/` 持有，负责与桌面端 `vcp_mobile_hub` 维持实时目录同步、按需滑窗分页、线速流式全量缓存、双通道检索以及附件发送后单向上传与点开按需下载；当桌面端未启用或不可达时，应用无需切换开关即可自然回退到本机既有直连 VCPToolBox 路径。

相关文档：落库不变量、连续区间分页、防空洞视窗裁剪、流式全量消费与双通道检索详规见 `docs/VChat-Hub-Sync-and-Window.md`；桌面端 CDS Schema v4 与网关契约见 `VCPChat/docs/VChat-Mobile-Hub.md`。

```text
  Desktop VChat (vcp_chat_data_service + vcp_mobile_hub)
        ▲                                      ▲
        │ /ws-hub (Bearer)                     │ /hub/* (Bearer, zstd/gzip)
        ▼                                      ▼
  ┌──────────────────────────────────────────────────────────┐
  │ VCPMobile Rust Core                                      │
  │  HubConnectionManager (FSM, vcp_ws_activity, 头像5路并发) │
  │    ├── apply.rs        目录/分页原子落库 (hub.apply)      │
  │    ├── bulk.rs         zstd 连续流消费 (hub.bulk, 2500行/tx)│
  │    ├── paginator.rs    6 模单飞按需分页                   │
  │    └── attachments.rs  单飞按需下载 CAS 升级 + 发后上传原语│
  │        ▼                      ▼                          │
  │  SQLite (0109) ◄────► chat_window / chat_navigation      │
  │    ▲    ▲               ▲         ▲                      │
  │    │    │               │         └── db_manager (D3搜索) │
  │    │    └───────────────┴── LocalDirect (离线直连 ToolBox)│
  └────┼─────────────────────────────────────────────────────┘
       │ Tauri IPC (6 commands + 8 events)
       ▼
  Vue 3 (appLifecycle / notification / attachmentStore / chatWindow / AttachmentCard / CoreStatusIndicator / HubSettingsSection)
```

## 所有权与双通道边界

- **双源共存、严格隔离。** 远端目录与从桌面拉取的消息标为 `sync_origin = 'hub'` 且 `remote_ordinal >= 0`；移动端离线新建的消息标为 `sync_origin = 'local'` 且 `remote_ordinal IS NULL`（VCPMobile 2.0 初始 Schema 直接通过 `CHECK (sync_origin IN ('local', 'hub'))` 彻底移除旧 `'legacy'` 来源）。任何远端 `bootstrap`、话题重置、分页覆盖、全量重灌或软删除，都**绝不**删除或覆写 `sync_origin = 'local' AND remote_ordinal IS NULL` 的行，也绝不碰正在 `active_generations` 中的在途生成行。
- **双通道自然回退。** 仅当同时满足 `hub.enabled == true`、`state == HubOnline` 且 `cdsReady == true` 时，`HubConnectionManager::is_online()` 为真。不满足时，所有分页入口立即返回 `EnsureOutcome::LocalOnly`，全局搜索直接查本地 FTS5，聊天与发送继续走既有直连 VCPToolBox 链路，零网络等待。
- **写事务边界。** 全部中枢写库统一经 `DbState::write_transaction("hub.apply")` 或 `DbState::write_transaction("hub.bulk")` 串行化；绝不在持有 SQLite 写事务期间等待网络或文件系统 IO（本地 CAS 附件路径探测统一在进入写事务前通过 `spawn_blocking` 完成）。
- **无状态 HTTP 客户端与反代安全（`hub/client.rs`）。** 根地址经 `validate_http_url` 校验，禁止 URL 查询串（防止误把 token 拼进地址），禁止自动重定向（`redirect::Policy::none()`），所有端点路径一律通过 `vcp_http_endpoint::append_url_segments` 拼接，完整保留 `https://host/vcp` 类反向代理子路径。全部受保护请求仅使用 `Authorization: Bearer <token>`。

## 连接状态机与监管循环（`hub/manager.rs`）

`HubConnectionManager` 在 `lifecycle_manager::bootstrap` 阶段启动单一后台监管任务，并在设置提交时由 `reconcile_settings` 热协调。

### 状态集合

| 状态（Rust / 前端枚举） | 含义 |
|---|---|
| `Disabled` (`disabled`) | `hub.enabled == false`；不建立连接，不启动全量或脏话题任务 |
| `HubReconciling` (`reconciling`) | 正在建立 `/ws-hub` 连接或执行目录 `bootstrap` / `changes` 对账 |
| `HubOnline` (`online`) | `/ws-hub` 存活且已完成对账；配合 `cdsReady == true` 构成对外在线态 |
| `ToolBoxFallback` (`fallback`) | 中枢已启用但配置不完整、应用切后台空闲、网络断连、鉴权失败或 CDS 不可用；退避重连，同时保持本地通道可用 |

### 监管规则

- **复用 `vcp_ws_activity`**：前后台切入/切出、退避重试（`Retry`）与 WebSocket 心跳（`Heartbeat`）与现有 `vcp_ws_activity` 共享同一门控机制；应用进入后台非活跃态时主动断开 `/ws-hub` 进入 `ToolBoxFallback`，回到前台立即恢复。
- **连接超时**：WebSocket 建连限时 8 秒，出站控制帧写入限时 5 秒；HTTP 默认连接超时 10 秒、普通请求 20 秒、探活 6 秒、信息查询 10 秒、`bootstrap` 30 秒。
- **热配置协调**：仅切换 `hub.autoCacheHistory` 时**不断开**当前 `/ws-hub` 连接；若从 `false` 切为 `true` 且当前在线，直接触发一次全量缓存补齐。关闭 `hub.enabled` 时立即取消运行中的全量任务并清空脏话题防抖队列。
- **串行对账（`reconcile_lock`）**：收到 `/ws-hub` 的 `hello`、`seq_advance` 或 `cds_state(true)` 后，在同一把互斥锁内与持久化水位比对：
  - 若 `url_fingerprint` 变化、`hub_epoch` 变化、本地尚无 `hub_epoch`、或 `/hub/changes` 返回 `truncated: true`，执行全量目录 `GET /hub/bootstrap?tailLimit=0`。
  - 若 `hub_epoch` 一致且目标水位大于 `last_applied_seq`，执行增量 `GET /hub/changes?after_seq=<last_applied_seq>`。
  - 若当前处于 `HubOnline` 且活跃话题在本次变更中受影响（脏、历史重置、恢复或解绑），在后台异步调用 `refresh_active_topic` 刷新并广播 `vcp-hub-topic-updated`。

## 配置、迁移与本地字段保护

### 配置领域（`ConfigDomain::Hub`）

定义在 `src-tauri/src/vcp_modules/infra/settings_manager/`（变更位 `1 << 2`），经 `vcp-config-export` 导出到 `src/core/config/generated/` 并纳入配置备份与脱敏边界：

| 键 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `hub.enabled` | `bool` | `false` | 是否启用 VChat 中枢通道 |
| `hub.url` | `string` | `""` | 中枢 HTTP/HTTPS 根地址（支持反代子路径，禁含查询串） |
| `hub.token` | `string` | `""` | 共享 Bearer 令牌（脱敏存储，不出现在 URL） |
| `hub.autoCacheHistory` | `bool` | `false` | 载荷层自动全量缓存开关 |

### 数据库 Schema（VCPMobile 2.0 `0001_initial_schema.sql`）

VCPMobile 2.0 为破坏性更新，旧版 `0001..0109` 迁移链已归零重写为单一 `0001_initial_schema.sql`（不迁移 1.x 旧库，启动时按 `version = 1` SHA-384 checksum 拒绝旧库并提示清数据或重装）。其中 Hub 相关表与列直接内建在初始 Schema 中：

- **`hub_sync_state(key PRIMARY KEY, value)`**：持久化 `hub_epoch`、`last_applied_seq`、`last_bootstrap_at`、`hub_url_fingerprint`、`protocol_version`。
- **`topics` 中枢列**：`remote_msg_count`（`NULL` 表示非中枢绑定或已解绑本地话题）、`remote_last_message_at`、`remote_revision`（`<hub_epoch>:<history_reset_seq>`）、`loaded_ranges_json`（默认 `'[]'`）、`remote_change_seq`、`last_synced_seq`。
- **`messages` 中枢列与索引**：`sync_origin`（默认 `'local'`，约束 `IN ('local', 'hub')`；中枢写入 `'hub'`，本地写入 `'local'`）、`remote_ordinal`（远端序号，本地新消息为 `NULL`）；部分索引 `idx_messages_topic_remote_ordinal`（`WHERE deleted_at IS NULL`）。
- **`message_live_references`**：独立只读表，主键 `(owner_type, owner_id, topic_id, msg_id, ref_order)`，外键 `ON DELETE CASCADE` 关联 `messages`，保存 `display_name`、`source_path`、`live_source`、`hidden_in_context`。话题分支（`topic_service.rs`）会连带复制该表行。

### 本地专有字段保护

全部中枢落库均使用 `INSERT ... ON CONFLICT(...) DO UPDATE`（严禁 `INSERT OR REPLACE`），避免触发外键级联删除或破坏移动端独有列：

- `agents`：严格保留 `mobile_system_prompt`、`use_temperature`、`voice_config`。
- `groups`：避免触发 `group_local_settings` 删除触发器误清本机群组设置。
- `attachments`：已存在的本地 `internal_path`、缩略图、`extracted_text`、`image_frames` 与 `extraction_version` 不被覆盖。
- `render_cache`：不因外键级联被意外清空；仅在既有消息正文或渲染指纹真正变化时显式删除。

## 双层同步策略与后台调度

中枢将同步拆分为始终实时的**目录层**与按需/可配的**载荷层**，彻底解耦连接速度与历史体积：

- **目录层（永远实时）**：连接建立即通过 `bootstrap?tailLimit=0` 或 `/hub/changes` 同步全部 Agent、白名单群、未归档非侧聊话题元数据与头像哈希，耗时与总消息量无关。每个话题的 `(remote_change_seq, last_synced_seq, loaded_ranges_json)` 天然构成一张脏表。
- **头像后台拉取**：目录对账识别出缺失或哈希变化的头像后，交由后台任务以 **5 路有界并发（`Semaphore(5)`）** + `avatar_inflight` 去重集合拉取，携带本地 `avatar_hash` 作为 `If-None-Match`（命中 `304` 零下载）；软删头像若远端同哈希复活，在目录事务内直接清 `deleted_at` 恢复，无需重下。完成后统一发出 `vcp-hub-avatars-updated`。
- **载荷层双策略**：
  - `hub.autoCacheHistory = false`（默认）：仅在用户打开话题或滚动翻页时按需滑窗拉取；用户可随时在设置页手动点击“一键全量缓存”执行单连接 `zstd` 线速镜像（支持随时取消与话题级断点续传）。
  - `hub.autoCacheHistory = true`：上线对账后自动触发一次未满载/脏话题全量缓存；在线期间非活跃脏话题进入去重队列，经 **1.5 秒防抖（`DIRTY_TOPIC_DEBOUNCE`）** 后批量追平；当前打开话题始终走单飞按需刷新，不与全量队列互相踩踏。
- **附件单向边界与按需传输（D6 · Step 2）**：
  - **电脑 → 手机（点开按需下载）**：桌面消息中的附件绝不随同步自动下载。写入 `message_attachments` 时先核对本机 CAS：若同哈希文件已在本机就绪则标 `status = 'ready'`，否则标 `status = 'desktop_only'` 占位展示。用户点开 `desktop_only` 卡片时，通过 `hub_download_attachment`（前后端双层 Single-Flight 去重）先检查本机 CAS 快路径（已存在时零网络直提 `ready`），否则流式拉取 `GET /hub/attachments/{hash}` 并边写边校验 SHA-256 与 64 MiB 上限，完成后经 `file_manager::ingest_verified_attachment_file` 原子入库、提升全部存活 `desktop_only` 关系为 `ready`、派生缩略图/提取文本，并仅对关联存活消息 `updated_at + 1`（保留温 `render_cache` 且不扰动话题排序）。
  - **手机 → 电脑（发送后上传、零孤儿）**：暂存区选图绝不预上传（点 `×` 取消对桌面零写入）。仅当 `append_single_message` / `edit_resend_message` 成功提交用户消息且中枢在线时，通过 `HubConnectionManager::spawn_post_send_upload` 后台调用流式上传原语（`POST /hub/attachments`，2 路有界并发 + 魔数嗅探防扩展名错配 `415` + epoch 级去重缓存）；离线补传的持久化重试队列留待 Step 3 统一接入 `offline_outbox`。

## Tauri IPC 命令与事件

### 命令（注册于 `src-tauri/src/commands.rs`）

| 命令 | 行为 |
|---|---|
| `hub_test_connection(url, token)` | 依次探测 `GET /hub/health` 与 `GET /hub/info`（Bearer 鉴权），返回连通性、协议版本、`cdsReady`、`hubEpoch`、`latestSeq`、`capabilities` 与毫秒耗时 |
| `hub_get_status()` | 返回当前 `HubStatusSnapshot`（含状态、水位、`cdsReady`、最近错误与实时 `bulk` 进度） |
| `hub_start_bulk_cache()` | 启动单实例流式全量缓存（已在运行时幂等返回当前进度；未在线返回错误） |
| `hub_cancel_bulk_cache()` | 触发取消令牌中断当前全量流；已完成的话题已各自提交水位，后续可断点续传 |
| `hub_get_bulk_progress()` | 查询当前全量缓存进度快照 |
| `hub_download_attachment(hash, originalName, mimeType?)` | 单飞按需下载桌面 `desktop_only` 附件（含本地 CAS 快路径、流式 SHA-256 校验、原子升级 `ready` 与缩略图/文本派生） |
| `search_messages_fts(filter)` | 零开关双通道全局检索，返回 `{ items, source: "hub" \| "local" \| "local_fallback" }` |

### 后端事件与前端消费

| 事件名 | 载荷摘要 | 前端订阅位置 |
|---|---|---|
| `vcp-hub-status-changed` | `HubStatusSnapshot` | `appLifecycle.ts` → `notificationStore.updateHubStatus` |
| `vcp-hub-bulk-progress` | `HubBulkProgress` | `appLifecycle.ts` → `notificationStore.updateHubBulkProgress` |
| `vcp-hub-directory-updated` | `{ kind, hubEpoch?, latestSeq, ownersChanged?, dirtyTopics?, ... }` | `appLifecycle.ts` 刷新助手列表与当前实体话题列表 |
| `vcp-hub-avatars-updated` | `{}` | `appLifecycle.ts` 调用 `avatarStore.preloadMetadata()` |
| `vcp-hub-topic-updated` | `{ ownerType, ownerId, topicId, historyReset, writtenMessages }` | `chatWindow.ts` 匹配当前话题时触发窗口重协调（`historyReset` 先清空缓存块再重读） |
| `vcp-hub-attachment-download-progress` | `{ hash, phase, downloadedBytes, totalBytes, progress }` | `attachmentStore.ts` 更新按哈希共享的卡片下载进度 |
| `vcp-hub-attachment-ready` | `{ hash, internalPath, src, mimeType, size, thumbnailPath, status }` | `attachmentStore.ts` 清理进度；`chatWindow.ts` 原地将当前窗口同哈希卡片提升为 `ready` |
| `vcp-hub-attachment-upload-status` | `{ hash, status, existing?, error? }` | 发后上传状态诊断事件（供后续 Step 3/Outbox 观察） |

## 前端呈现边界

- **双通道状态指示（`src/components/ui/CoreStatusIndicator.vue`）**：启用 Hub 后解除 VCPLog 红灯覆盖，顶栏静态 6px 圆点按优先级显示 `Core Error`（红）>`HUB ONLINE`（绿）>`HUB SYNCING`（黄）>`LOCAL · READY / OFFLINE`（灰）。点击原位展开实底双通道状态卡（零 `backdrop-blur`，使用 `z-local`），并列展示 VChat 中枢与本地直连两路状态及全量缓存进度。
- **连接设置（`ConnectionSettingsPage.vue` / `HubSettingsSection.vue`）**：提供中枢开关、根地址（实时推导预览 HTTP/WS 端点并校验反代子路径与禁查参）、脱敏令牌、连通测试、`autoCacheHistory` 开关与一键全量缓存/取消按钮。旧手动同步页 `SyncSettingsSection.vue` 折叠收纳进 `<SettingsDisclosure>`。
- **桌面附件按需下载卡片（`AttachmentCard.vue` / `AttachmentPreview.vue`）**：`desktop_only` 卡片按中枢态区分展示（在线可点 `点击下载 · <格式> · <大小>`、启用但离线 `需连接中枢` + 轻提示、未启用维持 `桌面专用 · 未同步`），下载期间显示等宽进度并支持跨气泡共享进度，升级 `ready` 后若仍在原会话自动打开预览。
- **只读实时引用芯片（`MessageRenderer.vue` / `AttachmentPreview.vue`）**：桌面 `liveReferences` 作为独立只读路径芯片展示，不改写消息正文。
- **离线空洞提示（`ChatView.vue`）**：当 `ChatWindowProjection.offlineGapBefore == true` 时，在消息流顶部展示等宽紧凑提示，明示更早历史未缓存于本机，连上 VChat 中枢即可继续上滑加载。

## 不在当前范围内的部分

- **在线代发、流式视图与 `SurfaceSpec`（Step 3）**：在线态下消息发送仍走本机直连路径（已落地发后单向上传原语）；经桌面 `ChatCore` 代发与实时流推入 `AuroraBuffer` 属于 Step 3。
- **离线外发箱与远端写操作（Step 3–5）**：`apply.rs` 已预留 `has_pending_outbox` 保护钩子（当前恒返回 `false`）；`offline_outbox`（含离线附件补传持久化重试）、消息改删/小眼睛同步、实体/话题 CRUD、移动端归档抽屉与离线回合合流在 Step 3–5 依次补齐。
- **旧 Wire 1.6 同步模块清理（Step 5）**：`vcp_modules/{sync, sync_executor}/` 现阶段作为可折叠旧通道保留，待全链路替换后统一移除。
