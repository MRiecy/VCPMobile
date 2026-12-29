# 双仓客观代码基线与切面地图

> 维护属性：**活态事实文档**（仅记录已核实的生产代码现状，任务完成后同步更新） · 最近核对：2026-12-29
>
> 代码基线：`E:\VCPChat` 已合并 `origin/main` 至 `9df86f6e`（本地 `6cdbda79`，含 `Rust VCP Chat Core`、PR `#588–#599`、`fcf7011c` 渲染层拆分与 `d488a04d` Main/Renderer 管线重构），并已完成旧 `VCPMobileSync` 卸载（`25e159ab`）、CDS Hub-Native Schema v5 重塑（`ec8fa6dd`）及测试精简（`b3c9dcc9`）；`E:\VCPMobile` 已落地 VCPMobile 2.0 `0001_initial_schema.sql`、测试精简（`121db4ad`）与 1.x 全仓去兼容（`b1cd18d0`）；三仓全量功能差异见 [vchat-gap-inventory.md](./vchat-gap-inventory.md)。
> 本文只陈述**当前真实存在的代码边界、可复用积木与已发现的源码坑点**，不含分期规划（见 [roadmap.md](./roadmap.md)）。

---

## 1. VCP-CDS 与 `Rust VCP Chat Core`（`E:\VCPChat\rust_chat_data_service\`）

独立 Rust 守护进程（`vcp_chat_data_service`），现已成为 VChat **强制必需的聊天核心**（同进程承载 `core/` 聊天核心 + Hub-Native CDS 镜像/搜索 + `hub_feed.rs`；旧 `sync.rs`/`sync_wire.rs`/`/v3/sync/*` 已彻底删除）。

### 1.1 现行运行与公开契约基线

| 维度 | 源码锚点与已核实事实 |
| --- | --- |
| **进程与安全边界** | `src/config.rs`、`src/main.rs`：仅允许绑定回环地址（`127.0.0.1` / `::1` / `localhost`）；握手输出 `auth_token`（服务令牌）、`view_token`（窗口只读令牌）与只增不改的 `CAPABILITIES`（含上游新增 `"submit.unlessSent"` 与我方 `"hub.feed.v1"`） |
| **协议与数据库版本** | `modules/services/chatDataService/lifecycle.js` 已彻底移除 `schemaVersion` 硬校验，统一守 `protocolVersion: 3` + `REQUIRED_CAPABILITIES`（含 `'submit.unlessSent'`）；CDS 镜像库为 **Hub-Native Schema v5**（`SCHEMA_VERSION = 5`，版本不匹配时自动删除一次性镜像 `chat_data.sqlite3`/`-wal`/`-shm` 与旧 Tantivy 索引自然重建并刷新 `hub_epoch`，零 v1→v4 迁移 SQL）；`history.json` 仍是磁盘真源，SQLite 与 Tantivy 是可重建镜像 |
| **已落地的 `ChatCore` 路由** | `src/core/mod.rs`、`src/protocol.rs`：<br>• 事务写命令：`POST /v1/chat/{submit,stop,discard,hold,release,import,history,waiting,withdraw,resume,confirm-returned,prepared,runtime,materials}`（`submit` 已支持 `unlessSent` 与 `options`：`core/context/mod.rs` 已有 `pub struct Options` 作为 Step 3 `SurfaceSpec` 的自然挂点）<br>• 实时视图 SSE：`POST /v1/chat/view`（最多 64 话题、`intervalMs` 控频、变更留 30 秒；Step 1 以 `{ topics: [], intervalMs: 250 }` + `viewToken` 获取全局 `activity`）、`POST /v1/chat/host`（全量只读流）<br>• 附件 CAS：`POST /v1/chat/attachments`（64 MiB + 魔数校验）、`GET /v1/chat/attachments/{id}[?thumb=64\|128\|256\|512\|1024]`（`Range`/`ETag`/256 MiB 缓存） |
| **其他既有 HTTP 端点** | `src/protocol.rs`、 `src/hub_feed.rs`：`/v1/{health,status,ingest/history-path,reconcile,search/messages,search/memories,flush,shutdown}` 与回环只读 `/v1/hub/{info,bootstrap,changes,topics/.../messages,bulk/messages,search/messages,events}`（老 Wire 1.6 `/v3/sync/*` 已彻底移除） |
| **双水位与去兼容现状** | CDS 已彻底删除 `topic_ordinal`/`config_hash`/`content_hash`/`message_hash`/`last_revision`/`indexed_at`、墓碑锁与写盘修复逻辑；`topics` 表拆分目录元数据水位 `change_seq` 与消息正文水位 `msg_change_seq`（`HubTopicDto.messageChangeSeq`、`hub_topic_messages`/`hub_bulk_messages` 返回 `topic_seq = t.msg_change_seq`），彻底消除话题改名与顶部新建触发的误脏正文拉取 |

### 1.2 中枢对接约束（D10 单一索引 + 根目录无状态网关原则）

- **复用唯一 `chat_data.sqlite3`（不建第二套 SQLite/日志表/监听器/搜索库）**：CDS Schema v5 已在既有实体表内置 `change_seq`（与 `topics.msg_change_seq`）、`topics` 预聚合与 `is_sidechat`/`is_archived`、`owners.owner_mode` 白名单/`metadata_json`、WAL 独立只读连接池与 `src/hub_feed.rs`；`E:\VCPChat\rust_mobile_hub\` 保持无状态纯对外网关与黑箱投影。
- 写命令（`submit`/`stop`/`resume` 等）必须经主进程托管层 `modules/services/mobileHub/` 走 `chatCoreHost.command(...)`，避免绕过 `runtime.watchTopic(topicId)` 丢失 V工程 `projectHome` 与主进程 `materials`/JEV 协作。

---

## 2. VChat 独立中枢托管层（`E:\VCPChat\rust_mobile_hub\` & `modules/services/mobileHub/`）

- **旧 `VCPMobileSync` 已彻底卸载移除（`25e159ab`）**：原插件内唯一跨模块依赖 `archiveFence.js` 已迁入 `E:\VCPChat\modules\services\archiveFence.js`（由 `main.js` 直接引用），`VCPDistributedServer/Plugin/VCPMobileSync/`、`VCPDistributedServer.js` 绕过分支及 `package.json` 打包项均已清净；上游亦已将 `.github/workflows/mobile_sync.yml` 暂停为仅手动触发（`0756ac74`）。
- **新中枢独立托管与 Main 管线重构兼容实核（`d488a04d` → `6cdbda79`）**：对标 `rust_chat_data_service`，源码位于 **`E:\VCPChat\rust_mobile_hub\`**，产物编至 `modules/services/mobileHub/bin/<platform>-<arch>/`，由 **`E:\VCPChat\modules\services\mobileHub\`** 作为一等服务挂载于 `main.js`（配置复用 `AppData/settings.json` 4 字段：`mobileHubEnabled`/`mobileHubPort`/`mobileHubBindHost`/`mobileHubToken`）。VCPChat 上游完成 `main.js`（瘦身 ~1,124 行，拆出 `modules/services/{mainLifecycle,vcpLogConnection,audioEngineSupervisor,applicationMenus}.js` 与 `modules/ipc/*`）和 `renderer.js`/`messageRenderer.js` 全面拆解后，经源码逐项核验：**`performQuitCleanup()` 已平滑接入 `runCleanupSteps`（`['mobile hub', () => mobileHub?.stop()]` 位于 `chat data service` 之前），且 Step 3/4 所需主进程契约（`chatCoreHost.js`、`chatCoreRuntime.js`、`chatCoreMaterials.js`、`chatCoreGroup.js`、`topicArchiveHost.js`、`pluginAgentOperationService.js`、`modules/ipc/{agentHandlers,groupChatHandlers,topicLibraryHandlers}.js`）全部原样稳定、零破坏**。
- **上游 `#590`/`#594` 异步任务回传 & `#598`/`#599` 侧聊活跃聚合边界**：
  - `modules/services/asyncResultDelivery.js` 在收到 VCPLog `plugin_callback_notification` 时按占位符 `{{VCP_ASYNC_RESULT::插件::任务}}` 找回发起话题并经 `topicSubmission.submit(..., unlessSent: true, speakers)` 投递署名 `"后台任务"` 的助理消息；在线态手机发起的异步插件任务将天然复用此桌面回传链路，`rust_mobile_hub/src/projector.rs` 已兼容其消息形态；
  - `modules/services/historyMutationQueue.js`（`#598`/`#599`）对父话题活跃时间聚合存活 `sidechat_*` 仅在内存/IPC 读取侧计算，**不改写磁盘 `history.json`**，不影响 CDS `is_sidechat = 0` 过滤。
- **Step 4 宿主 CRUD 实核与移动端归档缺失边界**：`modules/services/pluginAgentOperationService.js` 仅覆盖 `CreateTopic` 与提示词块操作，**不包含** Agent/Group 建改删及 Topic 改名/删除/归档（这些实现位于 `modules/ipc/{agentHandlers,groupChatHandlers,topicLibraryHandlers}.js` 与 `modules/services/topicArchiveHost.js`）；Step 4 由 `modules/services/mobileHub/` 复调上述主进程 handler 与 `topicArchiveHost.js` 封装薄桥。同时已核实 **VCPMobile 当前尚无话题归档/取消归档表列、IPC 与 UI**：Step 1 由 CDS `topics.is_archived` 过滤与 `hub_apply` 隐藏/恢复清理闭环（不提前建死列），Step 4 统一补齐移动端归档能力（`0003_*`、`GET /hub/archived-topics`、归档列表 UI 与 Unified Outbox 语义指令）。

---

## 3. VCPMobile Rust 核心（`E:\VCPMobile\src-tauri\src\vcp_modules\`）

### 3.1 高价值可复用资产与切入点

| 生产源码锚点 | 现行职责 | 中枢化后的角色 |
| --- | --- | --- |
| [`chat/aurora_pipeline.rs`](../../../src-tauri/src/vcp_modules/chat/aurora_pipeline.rs) · [`pre_renderer/`](../../../src-tauri/src/vcp_modules/chat/pre_renderer/mod.rs) | 33ms 增量 AST 预渲染、代码高亮、协议块/RawHtml 尾帧补丁 | **100% 复用**：中枢增量块在 Rust 层汇入同一 `AuroraBuffer` |
| [`chat/chat_navigation.rs`](../../../src-tauri/src/vcp_modules/chat/chat_navigation.rs) · [`chat/chat_window.rs`](../../../src-tauri/src/vcp_modules/chat/chat_window.rs) | 焦点/通话互斥准入、有界语义消息窗口、断线重读核对 | **100% 复用**：Changefeed 与流终态走窗口修补，不拉偏阅读位置 |
| [`agent/agent_chat_application_service.rs`](../../../src-tauri/src/vcp_modules/agent/agent_chat_application_service.rs) | 单聊命令入口 `handle_agent_chat_message` / `internal_process_agent_chat_message` | 顶部按 `HubConnectionManager` 状态冻结 Turn 路由；现有逻辑下沉为 `LocalDirectBackend` |
| [`group/group_chat_application_service.rs`](../../../src-tauri/src/vcp_modules/group/group_chat_application_service.rs) | 群聊（含 JEV）编排入口 `handle_group_chat_message` / `run_group_speakers` | 保持前端 IPC 签名稳定；离线走本地编排，在线转发意图至中枢 |
| [`infra/vcp_ws_activity.rs`](../../../src-tauri/src/vcp_modules/infra/vcp_ws_activity.rs) | 前台/活跃对话感知的 WS 生命周期、心跳与探活 | 借鉴/复用于 `HubConnectionManager` 长连接保活 |
| [`persistence/db_manager.rs`](../../../src-tauri/src/vcp_modules/persistence/db_manager.rs) · [`db_write_queue.rs`](../../../src-tauri/src/vcp_modules/persistence/db_write_queue.rs) | VCPMobile 2.0 单一起始库 [`0001_initial_schema.sql`](../../../src-tauri/migrations/0001_initial_schema.sql)（已内置 `hub_sync_state`、`message_live_references`、`hidden_in_context` 与 `topics`/`messages` 中枢列；`sync_origin IN ('local', 'hub')` 无 `'legacy'`；尚无归档列）、标准 `sqlx::migrate!`、串行写队列与毫秒级 FTS5 | 保留为边缘缓存与离线检索引擎，零 1.x 旧库迁移代码；后续 Step 3 `0002_*` 增 `offline_outbox`，Step 4 `0003_*` 补话题归档列 |
| [`chat/context_assembler.rs`](../../../src-tauri/src/vcp_modules/chat/context_assembler.rs) · [`chat/content_parser.rs`](../../../src-tauri/src/vcp_modules/chat/content_parser.rs) · [`chat/stream_block_parser.rs`](../../../src-tauri/src/vcp_modules/chat/stream_block_parser.rs) | 已支持跳过 `hidden_in_context` 附件、出站剥离 `[HIDDEN]` 工具结果块、P1 桌面协议（`DESKTOP_PUSH`/`Flowlock`/`vcp-chart`/`VCP_TOPIC_RIVER_V2`）统一折叠为 `DesktopFold` 及剥离 `<!--emo/persona-->`（`RENDERER_SCHEMA_VERSION = 4`） | 同步历史与在线流天然具备桌面协议降噪与附件隐藏能力 |
| [`sync/sync_version.rs`](../../../src-tauri/src/vcp_modules/sync/sync_version.rs) · [`sync/sync_service.rs`](../../../src-tauri/src/vcp_modules/sync/sync_service.rs) · [`infra/lifecycle_manager.rs`](../../../src-tauri/src/vcp_modules/infra/lifecycle_manager.rs) | Wire 1.6 手动同步客户端（已支持 `DesktopBackendMode::Cds`）；`lifecycle_manager.rs:206-256` 引用 `vcp_modules/sync_executor/delete_executor::DeleteExecutor::cleanup_old_deleted_records`，`hub_apply` 可复用 `sync_finalize.rs:126` `invalidate_sync_entity_caches` | 开发期原地不动，不额外增加旧新互斥胶水；Step 5 删除 `vcp_modules/{sync,sync_executor}/` 时同步将 `DeleteExecutor::cleanup_old_deleted_records` 迁入 `maintenance_manager.rs` 并迁出/内联 `invalidate_sync_entity_caches` |
| [`chat/voice_service/mod.rs`](../../../src-tauri/src/vcp_modules/chat/voice_service/mod.rs) · [`plugin_host/mod.rs`](../../../src-tauri/src/vcp_modules/plugin_host/mod.rs) · [`cli/mod.rs`](../../../src-tauri/src/vcp_modules/cli/mod.rs) | 原生语音通话、QuickJS-NG 插件宿主、VCPMobileCLI、分布式节点 | 音频 IO 留端侧；离线走本地 `local_tool_loop`；在线联动按 [decisions.md](./decisions.md) D5 在 Phase 4 收口 |

### 3.2 已核实的 3 个源码级必避坑点

任何设计或实现 Mobile 中枢底座的 Agent 必须显式解决以下三点：

1. **坑点 1 — 用户消息先落库（`append_user_msg = false`）**：`agent_chat_application_service.rs` L95 表明前端在调命令前已将用户消息写入本地 SQLite。在线发往中枢的意图**必须透传该 `user_message.id` 作为 `client_msg_id`**；Changefeed 回推时按 `(topicKey, msgId)` 幂等合并，防止出现重复用户气泡。
2. **坑点 2 — 助手 `messageId` 归属反转**：本地模式在请求前预生成 `msg_<uuid>`；中枢模式下助手消息权威 `messageId` 由 VChat / Rust Core 分配。Mobile `ActiveRequests` 与占位气泡需以 `clientRequestId` 追踪发起态，收到中枢回执后再绑定权威 `MessageKey`。
3. **坑点 3 — 流式转译必须留在 Mobile Rust 层**：远端流式帧是语义增量，而 Vue 层消费的是 Rust `AuroraBuffer` 编译的 `TailFrame` / `StreamEvent`。必须在 Mobile Rust 层将中枢流增量喂入 `AuroraBuffer`，严禁绕过预渲染直接把原始文本扔给 Vue。

---

## 4. VChat 物理存储与附件 CAS 边界

| 资产域 | 物理/源码锚点 | 客观事实 |
| --- | --- | --- |
| **AppData 物理布局** | `AppData/Agents/{id}/config.json`、`AppData/AgentGroups/{id}/config.json`、`AppData/UserData/{ownerId}/topics/{topicId}/history.json` | 桌面兼容真源，由 CDS 统一索引并在中枢模式下作为权威数据来源 |
| **附件 CAS 同构** | `E:\VCPChat\modules\fileManager.js`（L77–112：`storeFile`）、`E:\VCPChat\rust_chat_data_service\src\core\attachments.rs`、`E:\VCPChat\rust_mobile_hub\src\http_api.rs`（`POST /hub/attachments`、`GET /hub/attachments/{id}[?thumb=...]`）与 Mobile [`hub/attachments.rs`](../../../src-tauri/src/vcp_modules/hub/attachments.rs) / [`file_manager.rs`](../../../src-tauri/src/vcp_modules/infra/file_manager.rs) | 桌面与手机均按 **SHA-256** 去重落盘；Step 2 已落地 `hub.attachments.v1` 流式代理、手机点开按需下载与 CAS `ready` 升级，以及用户消息提交后的后台上传原语（零暂存区预上传） |

---

## 5. VChat 官方 `ChatCore` 权威文档与边界速查

旧版 Electron JS 聊天执行链（`chatStreamLane.js`、`jevGroupSessionOrchestrator.js`、旧群聊模式文件等）已在 PR `#576` 中删除。后续开发一律以 `E:\VCPChat\docs\` 下的官方 `VChat Core` 契约与本目录摸底文档为准：

- `E:\VCPChat\docs\VChat-Core.md`（总命令面、视图 SSE、附件 CAS、主进程投递、不在核心内的边界）
- `E:\VCPChat\docs\VChat-Core-Context.md`（单聊请求体组装、运行态与 6 类 `materials`）
- `E:\VCPChat\docs\VChat-Core-Group.md`（群聊四模式排程、`stop.scope`、JEV 裁决）
- `E:\VCPChat\docs\VChat-Core-Others.md`（侧聊、语音、划词、独立聊天、监听钩子）
- [vchat-gap-inventory.md](./vchat-gap-inventory.md)（三仓全量差异、无主窗口压缩源码实证与 P0/P1/P2 边界）
