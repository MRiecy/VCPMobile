# VChat Hub 移动端约定

移动端中枢子系统由 `src-tauri/src/vcp_modules/hub/` 持有，负责与桌面端 `vcp_mobile_hub` 维持实时目录同步、按需滑窗分页、线速流式全量缓存、双通道检索、附件双向按需传输、在线代理代发与实时流收敛，以及离线统一外发箱（`offline_outbox`）的因果回灌；当桌面端处于单机模式或不可达时，应用无需切换开关即可自然回退到本机既有直连 VCPToolBox 路径。

相关文档：落库不变量、水位引擎数学模型、连续区间分页、防空洞视窗裁剪、流式全量消费、双通道检索与离线回灌详规见 `docs/VChat-Hub-Sync-and-Window.md`；桌面端 CDS Schema v5 与网关契约见 `VCPChat/docs/VChat-Mobile-Hub.md`。

```text
  Desktop VChat (vcp_chat_data_service Schema v5 + vcp_mobile_hub)
        ▲                         ▲                          ▲
        │ /ws-hub (水位信令)       │ /hub/live/stream (SSE)   │ /hub/* (HTTP RPC)
        ▼                         ▼                          ▼
  ┌─────────────────────────────────────────────────────────────────────┐
  │ VCPMobile Rust Core (`src-tauri/src/vcp_modules/hub/`)              │
  │  HubConnectionManager (FSM, vcp_ws_activity, 头像5路并发)            │
  │    ├── apply.rs          目录/分页/turn_end 原子落库 (hub.apply)     │
  │    ├── bulk.rs           zstd 连续流消费 (hub.bulk, 2500行/100小话题)│
  │    ├── paginator.rs      6 模单飞按需分页                            │
  │    ├── attachments.rs    单飞按需下载 CAS 升级 + 发后上传原语         │
  │    ├── outbox.rs         17 种 OutboxOpType 因果队列 + turns/append  │
  │    ├── live_receiver.rs  独立视口无关 SSE 接收器 + AuroraBuffer 33ms │
  │    └── surface.rs        单聊/群聊 SurfaceSpec 视角构建              │
  │        ▼                      ▼                                     │
  │  SQLite (`0001_initial_schema.sql`) ◄───► chat_window / navigation  │
  │    ▲    ▲   (WriteCoordinator / DbWriteTransaction / WriteLease)    │
  │    │    │               ▲         └── db_manager (D3搜索)           │
  │    │    └───────────────┴── LocalDirect (离线/单机直连 ToolBox)     │
  └────┼────────────────────────────────────────────────────────────────┘
       │ Tauri IPC (11 hub_* commands + search_messages_fts / 12 vcp-hub-* events)
       ▼
  Vue 3 (appLifecycle / notification / attachmentStore / chatWindow /
         AttachmentCard / CoreStatusIndicator / HubSettingsSection / HubSyncCenterView)
```

## 所有权与双通道边界

- **双源共存、严格隔离。** 远端目录与从桌面拉取的消息标为 `sync_origin = 'hub'` 且 `remote_ordinal >= 0`；移动端离线新建的消息标为 `sync_origin = 'local'` 且 `remote_ordinal IS NULL`（VCPMobile 2.0 初始 Schema 直接通过 `CHECK (sync_origin IN ('local', 'hub'))` 彻底移除旧 `'legacy'` 来源）。任何远端 `bootstrap`、话题重置、分页覆盖、全量重灌或软删除，都**绝不**删除或覆写 `sync_origin = 'local' AND remote_ordinal IS NULL` 的行，也绝不碰正在 `active_generations` 中的在途生成行。
- **双通道自然回退与追踪分离。** `ConfigDomain::Hub` 使用 `hub.standaloneMode`（默认 `false`，取代早期 `hub.enabled`）：只要 `!hub.standaloneMode`，`HubConnectionManager::is_tracking_enabled()` 即为真，本机全部非流式变更与离线回合均在本地提交的同一事务内记入 `offline_outbox`。而对外在线态 `HubConnectionManager::is_online()` 须同时满足 `!standalone_mode && configured && state == HubOnline && cds_ready`。不满足时，所有分页入口立即返回 `EnsureOutcome::LocalOnly`，全局搜索直接查本地 FTS5，聊天与发送继续走既有直连 VCPToolBox 链路，零网络等待。
- **写事务边界。** 全部 SQLite 写库经 `WriteCoordinator` 统一串行协调（旧 `db_write_queue` 与 `vcp_modules/{sync, sync_executor}/` 已在 Step 5 彻底移除）：常规中枢写操作经 `DbState::write_transaction("hub.apply" | "hub.outbox.*")` 持有 `DbWriteTransaction`；全量流式消费通过 `PersistentBulkRusqliteWorker` 获取 `WriteCoordinator::acquire_lease("hub.bulk")`（`WriteLease`）并在独立持久 `rusqlite::Connection` 上执行批量事务。绝不在持有 SQLite 写锁期间等待网络或文件系统 IO（本地 CAS 附件路径探测统一在进入写事务前通过 `spawn_blocking` 完成）。
- **无状态 HTTP 客户端与反代安全（`hub/client.rs`）。** 根地址经 `validate_http_url` 校验，禁止 URL 查询串（防止误把 token 拼进地址），禁止自动重定向（`redirect::Policy::none()`），所有端点路径一律通过 `vcp_http_endpoint::append_url_segments` 拼接，完整保留 `https://host/vcp` 类反向代理子路径。全部受保护请求仅使用 `Authorization: Bearer <token>`。

## 连接状态机与监管循环（`hub/manager.rs`）

`HubConnectionManager` 在 `lifecycle_manager::bootstrap` 阶段启动单一后台监管任务，并在设置提交时由 `reconcile_settings` 热协调。

### 状态集合

| 状态（Rust / 前端枚举） | 含义 |
|---|---|
| `Disabled` (`disabled`) | `hub.standaloneMode == true`（单机模式）；不建立连接，不启动全量、脏话题或 Outbox 同步任务 |
| `HubReconciling` (`reconciling`) | 正在建立 `/ws-hub` 连接或执行目录 `bootstrap` / `changes` 对账 |
| `HubOnline` (`online`) | `/ws-hub` 存活且已完成对账；配合 `cdsReady == true` 构成对外在线态 |
| `ToolBoxFallback` (`fallback`) | 非单机模式下配置未就绪、应用切后台空闲、网络断连、鉴权失败或 CDS 不可用；退避重连，同时保持本地直连通道与 `offline_outbox` 记账可用 |

### 监管规则

- **复用 `vcp_ws_activity`**：前后台切入/切出、退避重试（`Retry`）与 WebSocket 心跳（`Heartbeat`）与现有 `vcp_ws_activity` 共享同一门控机制；应用进入后台非活跃态时主动断开 `/ws-hub` 进入 `ToolBoxFallback`，回到前台立即恢复。
- **连接超时**：WebSocket 建连限时 8 秒，出站控制帧写入限时 5 秒；HTTP 默认连接超时 10 秒、普通读请求 20 秒、写操作请求（`WRITE_REQUEST_TIMEOUT`）45 秒、探活 6 秒、信息查询 10 秒、`bootstrap` 30 秒。
- **热配置协调**：仅切换 `hub.autoCacheHistory` 时**不断开**当前 `/ws-hub` 连接；若从 `false` 切为 `true` 且当前在线，直接触发一次全量缓存补齐。切换 `hub.standaloneMode` 或变更 URL/Token 时递增 `settings_generation`、立即退出 `HubOnline`、清空待执行对账槽位、取消运行中的全量与脏话题防抖任务、发出空 `vcp-hub-activity`（`[]`）并重置已上传附件的 epoch 去重缓存；`run_bootstrap`、`reconcile_from_signal` 与头像拉取在每次 HTTP `await` 之后均复核 `!standalone_mode && generation == current`，杜绝旧配置迟到回写 SQLite 或误置 `HubOnline`。
- **串行对账（`reconcile_lock` / `PendingReconcile`）**：收到 `/ws-hub` 的 `hello`、`seq_advance` 或 `cds_state(true)` 后，由后台串行对账 worker 合并信号（同 `settings_generation` 且同 epoch 取 `max(latest_seq)`）并在 `reconcile_lock` 内与持久化水位比对：
  - 若 `url_fingerprint` 变化、`hub_epoch` 变化、本地尚无 `hub_epoch`、或 `/hub/changes` 返回 `truncated: true`，执行全量目录 `GET /hub/bootstrap?tailLimit=0`。
  - 若 `hub_epoch` 一致且目标水位大于 `last_applied_seq`，执行增量 `GET /hub/changes?after_seq=<last_applied_seq>`。
  - 若当前处于 `HubOnline` 且活跃话题在本次变更中受影响（脏、历史重置、恢复或解绑），在后台异步调用 `refresh_active_topic` 刷新并广播 `vcp-hub-topic-updated`。

## 水位引擎（Watermark Engine）

VChat Hub 使用确定性单调水位驱动跨端增量收敛，从第一性原理上把“目录拓扑变化”、“消息载荷变化”与“历史坐标重排”拆分为三个正交平面，避免改标题或归档触发全量消息重拉，也确保未提交脏状态绝不外泄。

### 跨端水位坐标映射

| 桌面 CDS (`storage.rs`) | 网关线协议 (`/hub/info`, `/changes`, `/messages`) | 移动端 (`0001_initial_schema.sql`) | 语义与代码实态说明 |
|---|---|---|---|
| `service_meta['hub_epoch']` | `hubEpoch` (UUIDv4) | `hub_sync_state['hub_epoch']` | 标识当前 CDS SQLite 镜像纪元；仅在重建库或迁移恢复时轮换，跨 epoch 禁止比较 `seq`，强制触发全量 `bootstrap` |
| `service_meta['hub_seq']` | `latestSeq` (`u64`) | `hub_sync_state['last_applied_seq']` | 全局单调非减事务序号。CDS 在 `Immediate` 写事务内通过 `TxSeqAllocator` 懒分配（无变更 no-op 事务不递增），在 `commit()` 成功后由 `publish_seq` 广播 |
| `service_meta['hub_retention_floor_seq']` | `retentionFloorSeq` (`u64`) | *(静态 `'0'`，移动端未消费已裁剪)* | 静态墓碑基线（`hub_retention_floor_seq` 固定保持 `'0'`，不执行周期性墓碑 GC）；移动端 `HubInfoResponse` 已裁剪未使用的该字段 |
| `owners.change_seq` / `avatars.change_seq` / `topics.change_seq` | `/hub/changes?after_seq=...` | `hub_sync_state['last_applied_seq']` | **目录/控制平面**：任意实体/头像/话题元数据或消息变更均推进，供 `/hub/changes` 增量索引 |
| `topics.msg_change_seq` | `messageChangeSeq` / `topicSeq` | `topics.remote_change_seq` & `topics.last_synced_seq` | **消息/数据平面**：仅在消息新增/编辑/删除时推进；纯元数据改动（如改标题、锁定、未读）只推 `topics.change_seq` 不推 `msg_change_seq`，从而零消息重拉 |
| `topics.history_reset_seq` | `historyResetSeq` / `historyRevision` | `topics.remote_revision` (`<hub_epoch>:<history_reset_seq>`) | **坐标连续平面**：仅当已有消息 `ordinal` 发生漂移（中段插删/重排）时置为 `tx_seq`；触发移动端清空旧远端缓存与 `loaded_ranges_json` 并归零 `last_synced_seq` |
| — | `rangeStart` / `rangeEnd`（过滤前） | `topics.loaded_ranges_json` | 按升序排列的不重叠闭区间 `[[lo, hi], ...]`（不存在独立 `topic_message_windows` 表）；仅在连续相邻时合并，严禁跨洞桥接 |

### 提交先后序与多级防抖收敛

1. **提交先于发布（Commit-Before-Publish）**：CDS 在 `Immediate` 事务提交返回 `Ok` 后才调用 `Database::publish_seq` 向 SSE 推送 `seq_advance`，并发只读连接池（`ReadPool`）与无池化 bulk 连接绝不会看到未提交水位。
2. **网关边缘防抖**：`vcp_mobile_hub` 的 `cds_client.rs` 对 CDS SSE `seq_advance` 执行 **80ms 尾沿防抖 / 400ms 最大合并窗口（`80ms/400ms`）**（同 epoch 取最大 `latestSeq`），并在重连时主动回查 `/v1/hub/info`；`/ws-hub` 客户端队列在流式帧与控制帧之后合并同类 `seq_advance`。
3. **移动端收敛**：`PendingReconcile` 合并并发唤醒并在 `reconcile_lock` 内执行 `/hub/changes`；对非当前打开的脏话题，经 `1500ms`（`DIRTY_TOPIC_DEBOUNCE`）防抖后由 `autoCacheHistory` 批量追平；实时流式更新由独立长驻的 `HubLiveReceiver` 消费 `GET /hub/live/stream` 收敛，并与 `chatWindow.ts` 尾部活跃流合流不变量协同，确保目录增量刷新绝不抹杀正在生成的气泡。
4. **流式终态真实序号（Plan B · `GW-G4`）**：桌面 CDS `/v1/chat/view` `changes[].upsert` 在落盘时直接携带权威 0-based `ordinal`，网关（`cds_client.rs`）仅在存在非负 `ordinal` 时才附带 `turn_end.message`；移动端 `apply_single_hub_message_from_turn_end` 与 `upsert_hub_messages_in_tx` / `bulk.rs` 严格守卫 `remote_ordinal >= 0`（若意外收到负数则拒绝污染 `messages.remote_ordinal` 并回退 `since_seq` / `Latest` 刷新），确保 `messages.remote_ordinal >= 0` 与 `loaded_ranges_json` 全链路单调一致。

## 配置、迁移与本地字段保护

### 配置领域（`ConfigDomain::Hub`）

定义在 `src-tauri/src/vcp_modules/infra/settings_manager/`（变更位 `1 << 2`），经 `vcp-config-export` 导出到 `src/core/config/generated/` 并纳入配置备份与脱敏边界：

| 键 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `hub.standaloneMode` | `bool` | `false` | 是否启用单机模式（默认关闭；仅当为 `true` 时彻底停用 Hub 连接与 `offline_outbox` 变更追踪） |
| `hub.url` | `string` | `""` | 中枢 HTTP/HTTPS 根地址（支持反代子路径，禁含查询串） |
| `hub.token` | `string` | `""` | 共享 Bearer 令牌（脱敏存储，不出现在 URL） |
| `hub.autoCacheHistory` | `bool` | `false` | 载荷层自动全量缓存开关 |

### 数据库 Schema（VCPMobile 2.0 `0001_initial_schema.sql`）

VCPMobile 2.0 视作全新应用从零建库，全部结构收口为单一 `0001_initial_schema.sql`，启动时直接执行标准 `sqlx::migrate!("./migrations")`，不保留任何旧库兼容或版本拦截代码。其中 Hub 相关表与列直接内建在初始 Schema 中：

- **`hub_sync_state(key PRIMARY KEY, value)`**：持久化 `hub_epoch`、`last_applied_seq`、`last_bootstrap_at`、`hub_url_fingerprint`、`protocol_version`。
- **`topics` 中枢与归档列**：`remote_msg_count`（`NULL` 表示非中枢绑定或已解绑本地话题）、`remote_last_message_at`、`remote_revision`（`<hub_epoch>:<history_reset_seq>`）、`loaded_ranges_json`（默认 `'[]'`）、`remote_change_seq`、`last_synced_seq`、`is_archived`、`archived_at`。
- **`offline_outbox`**：统一本地优先外发队列表（`seq` 自增、`op_id` 幂等键、`scope_key`、`op_type`、`status IN ('pending','inflight','retry_wait','rejected','dead_letter')`、`retry_count`、`next_retry_at`）。
- **`messages` 中枢列与索引**：`sync_origin`（默认 `'local'`，约束 `IN ('local', 'hub')`；中枢写入 `'hub'`，本地写入 `'local'`）、`remote_ordinal`（远端序号，本地新消息为 `NULL`）；部分索引 `idx_messages_topic_remote_ordinal`（`WHERE deleted_at IS NULL`）。
- **`message_live_references`**：独立只读表，主键 `(owner_type, owner_id, topic_id, msg_id, ref_order)`，外键 `ON DELETE CASCADE` 关联 `messages`，保存 `display_name`、`source_path`、`live_source`、`hidden_in_context`。话题分支（`topic_service.rs`）会连带复制该表行。

### 本地专有字段保护

全部中枢落库均使用 `INSERT ... ON CONFLICT(...) DO UPDATE`（严禁 `INSERT OR REPLACE`），避免触发外键级联删除或破坏移动端独有列：

- `agents`：严格保留 `mobile_system_prompt`、`use_temperature`、`voice_config`。
- `groups`：群组模式与上下文窗口字段已统一并入共享 `groups` 表（无 `group_local_settings` 附表），由 `ON CONFLICT DO UPDATE` 与桌面双向对齐，无外键级联误删风险。
- `attachments`：已存在的本地 `internal_path`、缩略图、`extracted_text`、`image_frames` 与 `extraction_version` 不被覆盖。
- `render_cache`：不因外键级联被意外清空；仅在既有消息正文或渲染指纹真正变化时显式删除。

## 双层同步策略与后台调度

中枢将同步拆分为始终实时的**目录层**与按需/可配的**载荷层**，彻底解耦连接速度与历史体积：

- **目录层（永远实时）**：连接建立即通过 `bootstrap?tailLimit=0` 或 `/hub/changes` 同步全部 Agent、白名单群、未归档非侧聊话题元数据与头像哈希，耗时与总消息量无关。每个话题的 `(remote_change_seq, last_synced_seq, loaded_ranges_json)` 天然构成一张脏表。
- **头像后台拉取**：目录对账识别出缺失或哈希变化的头像后，交由后台任务以 **5 路有界并发（`Semaphore(5)`）** + `avatar_inflight` 去重集合拉取，携带本地 `avatar_hash` 作为 `If-None-Match`（命中 `304` 零下载）；软删头像若远端同哈希复活，在目录事务内直接清 `deleted_at` 恢复，无需重下。完成后统一发出 `vcp-hub-avatars-updated`。
- **载荷层双策略**：
  - `hub.autoCacheHistory = false`（默认）：仅在用户打开话题或滚动翻页时按需滑窗拉取；用户可随时在设置页手动点击“一键全量缓存”执行单连接 `zstd` 线速镜像（支持随时取消与话题级断点续传）。
  - `hub.autoCacheHistory = true`：上线对账后自动触发一次未满载/脏话题全量缓存；在线期间非活跃脏话题进入去重队列，经 **1.5 秒防抖（`DIRTY_TOPIC_DEBOUNCE`）** 后批量追平；当前打开话题始终走单飞按需刷新，不与全量队列互相踩踏。
- **附件单向边界与按需传输（D6 · Step 2 + Step 3 Outbox 补传）**：
  - **电脑 → 手机（点开按需下载）**：桌面消息中的附件绝不随同步自动下载。写入 `message_attachments` 时先核对本机 CAS：若同哈希文件已在本机就绪则标 `status = 'ready'`，否则标 `status = 'desktop_only'` 占位展示。用户点开 `desktop_only` 卡片时，通过 `hub_download_attachment`（前后端双层 Single-Flight 去重）先检查本机 CAS 快路径（已存在时零网络直提 `ready`），否则流式拉取 `GET /hub/attachments/{hash}` 并边写边校验 SHA-256 与 64 MiB 上限，完成后经 `file_manager::ingest_verified_attachment_file` 原子入库、提升全部存活 `desktop_only` 关系为 `ready`、派生缩略图/提取文本，并仅对关联存活消息 `updated_at + 1`（保留温 `render_cache` 且不扰动话题排序）。
  - **手机 → 电脑（发送后上传、零孤儿）**：暂存区选图绝不预上传（点 `×` 取消对桌面零写入）。仅当本地消息提交或在线代理提交时才调用上传原语（`POST /hub/attachments`，2 路有界并发 + 魔数嗅探防扩展名错配 `415` + epoch 级去重缓存）；离线提交的附件同步入队 `offline_outbox`（`attachment.upload`），并在 `turns/append` 遭遇 `422 attachment_missing` 时自动触发 CAS 补传自愈。

## Tauri IPC 命令与事件

### 命令（注册于 `src-tauri/src/commands.rs`，共 11 个 `hub_*` 命令 + `search_messages_fts`）

| 命令 | 行为 |
|---|---|
| `hub_test_connection(url, token)` | 依次探测 `GET /hub/health` 与 `GET /hub/info`（Bearer 鉴权），返回连通性、协议版本、`cdsReady`、`hubEpoch`、`latestSeq`、`capabilities` 与毫秒耗时 |
| `hub_get_status()` | 返回当前 `HubStatusSnapshot`（含 `standaloneMode`、状态、水位、`cdsReady`、最近错误与实时 `bulk` 进度） |
| `hub_sync_now()` | 在线时先拉取 `/hub/info` 触发目录对账并唤醒 `offline_outbox`，再启动一轮全量缓存补齐 |
| `hub_get_cache_summary()` | 查询活跃话题总数、已完整缓存话题数、待缓存话题数与本地存活消息总数 |
| `hub_start_bulk_cache()` | 启动单实例流式全量缓存（已在运行时幂等返回当前进度；未在线返回错误） |
| `hub_cancel_bulk_cache()` | 触发取消令牌中断当前全量流；已完成的话题已各自提交水位，后续可断点续传 |
| `hub_get_bulk_progress()` | 查询当前全量缓存进度快照 |
| `hub_download_attachment(hash, originalName, mimeType?)` | 单飞按需下载桌面 `desktop_only` 附件（含本地 CAS 快路径、流式 SHA-256 校验、原子升级 `ready` 与缩略图/文本派生） |
| `hub_get_outbox_status()` | 查询 `offline_outbox` 各状态计数（`pending` / `inflight` / `retry_wait` / `rejected` / `dead_letter`）及待处理/被拒条目摘要 |
| `hub_retry_rejected_outbox(opId?)` | 将被拒或死信外发项重置回 `pending` 并立即唤醒排空器重试（传 `opId` 重试单条，省略则批量重试全部） |
| `hub_clear_rejected_outbox(opId?)` | 清理不再重试的 `rejected` / `dead_letter` 外发项（传 `opId` 清理单条，省略则批量清理全部） |
| `search_messages_fts(filter)` | 零开关双通道全局检索，返回 `{ items, source: "hub" \| "local" \| "local_fallback" }` |

### 后端事件与前端消费（共 12 个 `vcp-hub-*` 事件）

| 事件名 | 载荷摘要 | 前端订阅位置 |
|---|---|---|
| `vcp-hub-status-changed` | `HubStatusSnapshot` | `appLifecycle.ts` → `notificationStore.updateHubStatus` |
| `vcp-hub-bulk-progress` | `HubBulkProgress` | `appLifecycle.ts` → `notificationStore.updateHubBulkProgress` |
| `vcp-hub-directory-updated` | `{ kind, hubEpoch?, latestSeq, ownersChanged?, dirtyTopics?, ... }` | `appLifecycle.ts` 刷新助手列表与当前实体话题列表 |
| `vcp-hub-avatars-updated` | `{}` | `appLifecycle.ts` 调用 `avatarStore.preloadMetadata()` |
| `vcp-hub-topic-updated` | `{ ownerType, ownerId, topicId, historyReset, writtenMessages }` | `chatWindow.ts` 匹配当前话题时触发窗口重协调（`historyReset` 先清空缓存块再重读） |
| `vcp-hub-attachment-download-progress` | `{ hash, phase, downloadedBytes, totalBytes, progress }` | `attachmentStore.ts` 更新按哈希共享的卡片下载进度 |
| `vcp-hub-attachment-ready` | `{ hash, internalPath, src, mimeType, size, thumbnailPath, status }` | `attachmentStore.ts` 清理进度；`chatWindow.ts` 原地将当前窗口同哈希卡片提升为 `ready` |
| `vcp-hub-outbox-changed` | `HubOutboxStatusDto` | `appLifecycle.ts` → `notificationStore.updateHubOutboxStatus` |
| `vcp-hub-outbox-rejected` | `HubOutboxRejectedEvent` | `appLifecycle.ts` 更新 Outbox 状态并弹出被拒轻提示 |
| `vcp-hub-turn-forked` | `HubTurnForkedEvent` | `appLifecycle.ts` 刷新话题列表并在原话题打开时提示切换至离线续聊分支 |
| `vcp-hub-activity` | `HubActivityItem[]` | `chatStreamStore.ts`（并入 `isOwnerGenerating` / `isTopicGenerating` / `isConversationBusy`，点亮 `AgentList.vue` 与 `TopicList.vue` 生成态并守护删档；WS 断开、CDS 下线或切入单机模式时后端发出 `[]` 清零） |
| `vcp-hub-attachment-upload-status` | `{ hash, status, existing?, error? }` | `attachmentStore.ts` → `AttachmentPreview.vue` / `AttachmentCard.vue`（展示 `上传中` / `上传失败` 2px 侧边条与等宽状态） |

## 前端呈现边界

- **双通道状态指示（`src/components/ui/CoreStatusIndicator.vue`）**：非单机模式下解除 VCPLog 红灯覆盖，顶栏静态 6px 圆点按优先级显示 `Core Error`（红）>`HUB ONLINE`（绿）>`HUB SYNCING`（黄）>`LOCAL · READY / OFFLINE`（灰），同时叠加 Outbox 待发/被拒微标。点击原位展开实底双通道状态卡（零 `backdrop-blur`，使用 `z-local`），并列展示 VChat 中枢、本地直连、Outbox 操作与中枢同步中心入口。
- **同步与连接入口（`HubSyncCenterView.vue` / `ConnectionSettingsPage.vue` / `HubSettingsSection.vue`）**：`HubSettingsSection.vue` 提供 `hub.standaloneMode` 开关、根地址（实时推导预览 HTTP/WS 端点并校验反代子路径与禁查参）、脱敏令牌、连通测试、`autoCacheHistory` 开关与一键全量缓存/取消按钮；`HubSyncCenterView.vue` 提供统一的中枢状态、全量进度、本地缓存统计与 `offline_outbox` 被拒项重试/清理面板。旧手动同步页 `SyncSettingsSection.vue` 与 `vcp_modules/{sync, sync_executor}/` 已在 Step 5 彻底移除。
- **话题归档入口（`topicListManager.ts` / 话题列表）**：接入 `get_archived_topics`、`get_archived_topic_messages`、`archive_topic` 与 `unarchive_topic`，支持移动端查看归档话题历史并触发归档/解档（伴随 `topic.archive` / `topic.unarchive` Outbox 同步）。
- **桌面附件按需下载卡片（`AttachmentCard.vue` / `AttachmentPreview.vue`）**：`desktop_only` 卡片按中枢态区分展示（在线可点 `点击下载 · <格式> · <大小>`、启用但离线 `需连接中枢` + 轻提示、单机模式维持 `桌面专用 · 未同步`），下载期间显示等宽进度并支持跨气泡共享进度，升级 `ready` 后若仍在原会话自动打开预览。
- **只读实时引用芯片（`MessageRenderer.vue` / `AttachmentPreview.vue`）**：桌面 `liveReferences` 作为独立只读路径芯片展示，不改写消息正文。
- **离线空洞提示（`ChatView.vue`）**：当 `ChatWindowProjection.offlineGapBefore == true` 时，在消息流顶部展示等宽紧凑提示，明示更早历史未缓存于本机，连上 VChat 中枢即可继续上滑加载。

## 已落地的 Step 3–5 生产架构与实测代码边界

- **统一外发箱与离线回合回灌（`hub/outbox.rs`）**：支持 17 种强类型 `OutboxOpType`（覆盖附件、消息改删/截断/隐藏、实体与头像、话题 CRUD/分支/归档与 `turn.append`），按 `scope_key` 严格 FIFO、最多 3 作用域并发，强制执行 Owner 先于 Topic 的因果序，并向 `apply.rs` / `bulk.rs` 提供细粒度保护谓词（`has_pending_owner_outbox`、`has_pending_topic_meta_outbox`、`has_pending_topic_destructive_outbox`、`pending_outbox_message_ids`），已全面取代早期 `has_pending_outbox` 占位桩。`turn.append` 遇 `422 attachment_missing` 自动触发 CAS 补传，遇 `409 topic_archived` / `404 topic_not_found` 自动执行续聊分支分叉（`execute_continuation_fork`）。
- **在线代发、三通道解耦与独立实时流接收器（`hub/surface.rs` / `hub/live_receiver.rs`）**：在线单聊/群聊/重生成提交前先对作用域执行 `flush_scope` 屏障，再通过 `SurfaceSpec` 传递移动端专属提示词、注入规则与模型参数交由桌面 `ChatCore` 代发，交互式文字聊天**入队即返回（Fire-and-Ack）**（仅 D5 语音通话通过轻量只读 `wait_for_voice_turn` 感知轮次结束并转发打断）。实时流由独立后台任务 `HubLiveReceiver` 通过持久 HTTP SSE（`GET /hub/live/stream`，35 秒读空闲超时 + `vcp_ws_activity` 前台/切网即时重连）视口无关地消费，直接接入手机原生 `AuroraBuffer`（33ms 节拍）→ `RequestOutput` → `chatStreamStore.activeStreamMessages` 全局池；`snapshot` 原子收敛断线孤儿，`turn_end`（含 `phase == "failed"`）一律发确定性终态 `StreamEvent::end` 保证停止信号毫秒级收敛；Vue `chatWindow.ts` 在最新尾部执行 `SQLite ∪ activeStreamMessages` 合流保护并辅以单聊纯内存瞬态“思考中”占位（绝不写 SQLite）。
- **跨端一致性与审计加固**：
  1. 桌面 CDS 墓碑保持静态基线（`hub_retention_floor_seq = '0'`），移动端 `HubInfoResponse` 已裁剪未消费的 `retention_floor_seq` 字段。
  2. `/ws-hub` `turn_end.message` 全链路采用权威真实 `remote_ordinal >= 0`（Plan B），移动端所有入库路径严格拒绝负序号。
  3. 群聊话题未读状态（`unread` / `unread_count`）与单聊话题完全对齐（`apply.rs` 透传群话题 `unread`，`topic_service.rs` 放开 `"group"` 的已读/未读修改并通过 `topic.patch` 同步桌面）。
  4. `offline_outbox` 破坏性操作（`message.delete` / `messages.truncate_after` / `topic.delete` / `owner.delete`）维护单调 `destructive_outbox_epoch` 防复活栅栏；全量 `rusqlite` 写路径受 `db_health::protect_rusqlite` + `MainRusqliteScope` + `ensure_writable` 保护且已移除冗余 `*_sqlx` 写路径。
