# 双仓客观代码基线与切面地图

> 维护属性：**活态事实文档**（仅记录已核实的生产代码现状，任务完成后同步更新） · 最近核对：2026-12-28
>
> 代码基线：`E:\VCPChat` 已合并 `origin/main` 至 `0a1e492c`（含 PR `#576` `Rust VCP Chat Core`，本地已重编部署 `vcp_chat_data_service.exe`）；`VCPMobileSync` 已瘦身至 `fc6ccca8`；三仓全量功能差异见 [vchat-gap-inventory.md](./vchat-gap-inventory.md)。
> 本文只陈述**当前真实存在的代码边界、可复用积木与已发现的源码坑点**，不含分期规划（见 [roadmap.md](./roadmap.md)）。

---

## 1. VCP-CDS 与 `Rust VCP Chat Core`（`E:\VCPChat\rust_chat_data_service\`）

独立 Rust 守护进程（`vcp_chat_data_service`，32,648 行），现已成为 VChat **强制必需的聊天核心**（同进程承载 `core/` 聊天核心 + CDS 镜像/搜索 + 老 `sync.rs`）。

### 1.1 现行运行与公开契约基线

| 维度 | 源码锚点与已核实事实 |
| --- | --- |
| **进程与安全边界** | `src/config.rs`、`src/main.rs:175-187`：仅允许绑定回环地址（`127.0.0.1` / `::1` / `localhost`）；握手输出 `auth_token`（服务令牌）、`view_token`（窗口只读令牌）与只增不改的 `CAPABILITIES`（`src/core/mod.rs:46-64`） |
| **协议与数据库版本** | `modules/services/chatDataService/lifecycle.js:11-12, 390-396, 405` 现行代码仍对 `schemaVersion === 3` 做全等校验（属早期 CDS/同步遗留耦合，JS 本身不直连 SQLite）；Step 1 直接拆掉该 `schemaVersion` 硬校验、统一依赖 `protocolVersion` + `REQUIRED_CAPABILITIES`（并在 `CAPABILITIES` 追加 `"hub.feed.v1"`），Rust 侧正式将 `SCHEMA_VERSION` 升至 `4` 执行标准 `v3 → v4` 升级；`AppData/databases/chat_data.sqlite3` 开启 WAL 模式（`storage.rs:361`）；`history.json` 仍是磁盘真源，SQLite 与 Tantivy 是镜像 |
| **已落地的 `ChatCore` 路由** | `src/core/mod.rs:117-143`、`src/protocol.rs:321-330`：<br>• 事务写命令：`POST /v1/chat/{submit,stop,discard,hold,release,import,history,waiting,withdraw,resume,confirm-returned,prepared,runtime,materials}`<br>• 实时视图 SSE：`POST /v1/chat/view`（最多 64 话题、`intervalMs` 控频、变更留 30 秒；Step 1 以 `{ topics: [], intervalMs: 250 }` + `viewToken` 获取全局 `activity`，避开 `host` 的 `sent_given` 副作用与大包）、`POST /v1/chat/host`（全量只读流，含 `sent`/`prepare`/`materials`）<br>• 附件 CAS：`POST /v1/chat/attachments`（64 MiB + 魔数校验）、`GET /v1/chat/attachments/{id}[?thumb=64\|128\|256\|512\|1024]`（`Range`/`ETag`/256 MiB 缓存） |
| **其他既有 HTTP 端点** | `src/protocol.rs:281-319`：`/v1/{health,status,ingest/history-path,reconcile,search/messages,search/memories,flush,shutdown}` 与老 Wire 1.6 `/v3/sync/*` |
| **已发现的现存缺陷与置信度分级** | **⚠️ `src/sync.rs`（4,653 行）与 `src/sync_wire.rs`（476 行）标为 `0%` 置信度**（与旧 JS 同步插件同源，Step 1–4 过渡期不依赖、不修补、不为其修测试，**Step 5 由我们彻底清扫删除**）：<br>① `sync.rs:2649/2739` 与 `sync_wire.rs:400` 指向已删 `fixtures/`（过渡期不修，Step 5 整块清除）；<br>② `sync.rs:1697-1755` 会在手机编辑回推时永久擦除桌面 `isLiveReference: true` 附件；<br>③ `sync.rs:1933` 直接 `write_history_atomic` 绕过 `ChatCore` 话题所有者；<br>④ `storage.rs`（5 个哈希辅助函数）与 `ingest.rs`（`mobile_owner_config_hash_from_value`、`mobile_topic_config_hash`、`canonicalize_message`、`message_fingerprint`）仍从 `sync_wire.rs` 导入辅助函数，**Step 5 删除 `sync_wire.rs` 前须先将其解耦为最小本地 ingest 辅助函数**。 |

### 1.2 中枢对接约束（D10 单一索引 + 根目录无状态网关原则）

- **复用唯一 `chat_data.sqlite3`（不建第二套 SQLite/日志表/监听器/搜索库）**：源码实证 `storage.rs:28-115` 已具备 `owners`/`avatars`/`topics`/`messages`（含 `idx_messages_topic_ordinal` 与原始 `metadata_json`），`core/history.rs:201-220` 写入后立即触发 `ingest_path` 刷新镜像，`search.rs` 已建 Tantivy；同时实证 `storage.rs:308` 仅有单个 `Arc<Mutex<Connection>>` 限制了 WAL 并发，且 `storage.rs:756` `upsert_avatar` 尚未包裹写事务。因此解除 `lifecycle.js` 对 `schemaVersion` 的旧校验，在 `rust_chat_data_service` 将 `SCHEMA_VERSION` 升至 `4`，为既有 4 表增单调 `change_seq` 水位列、`topics` 增 `message_count`/`last_message_at`/`history_reset_seq`/`is_sidechat`/`is_archived`、`owners` 增 `owner_mode`/`metadata_json`、补 `upsert_avatar` 为 `TransactionBehavior::Immediate`、加 WAL 独立只读连接池，并新增 `src/hub_feed.rs` 暴露回环只读 `/v1/hub/*`（目录级增量 + 话题按需分页）；`E:\VCPChat\rust_mobile_hub\` 保持无状态纯对外网关与黑箱投影，并于 Step 5 解耦 `storage.rs`/`ingest.rs` 依赖后彻底清扫 `sync.rs`/`sync_wire.rs`/`/v3/sync/*`。
- 写命令（`submit`/`stop`/`resume` 等）必须经主进程托管层 `modules/services/mobileHub/` 走 `chatCoreHost.command(...)`，避免绕过 `runtime.watchTopic(topicId)` 丢失 V工程 `projectHome` 与主进程 `materials`/JEV 协作。

---

## 2. `VCPMobileSync` 插件（`E:\VCPChat\VCPDistributedServer\Plugin\VCPMobileSync\`）

已在 Phase 1A 完成方案 A 大减法与 W1–W5 重构（完整明细、验收数据与 10 条外部兼容红线见 [Phase 1A 重构方案](../tasks/phase-1a-sync-plugin-refactor/同步插件史山盘点与大减法重构方案.md)）。

### 2.1 现行物理状态

- **规模与依赖**：已完成非 CDS 大减法与 `fixtures/` + `transport/` 深度瘦身（**零 `better-sqlite3`、零 `chokidar`、零测试夹具目录**，`BACKEND_MODES = {"cds"}`）；`transport/` 仅剩 3 个文件（`routes.js`、`websocket.js`、`ndjson.js`）。
- **宿主与端口**：`VCPDistributedServer` 运行在 Electron 主进程内，经 `registerRoutes(app, pluginConfig, projectBasePath, services)` 注入服务：
  - HTTP `5974`（`DIST_SERVER_PORT`）：挂载 Express `/api/mobile-sync/*`；
  - WebSocket `5975`（`MobileSyncPort`）：现行路径 `/` 与 `/ws-sync` 走 Wire `1.6`（要求首帧 `VERSION_CHECK`，串行 `messageChain` 处理）。
- **失败即停与凭证安全**：CDS 启动失败时仅开放带 Token 的诊断控制面 WS，HTTP 数据面关闭；鉴权与日志只记 `req.path` / `pathname`，结构性杜绝明文 Token 落盘或广播。

### 2.2 中枢阶段可直接复用的干净积木

| 模块 | 现行职责 | 对后续 `hub/` 的复用方式 |
| --- | --- | --- |
| `sync/cds/rpc.js` | 旧 Wire 1.6 的 CDS HTTP 调用、错误上下文封装与版本核验 | 仅维持旧同步过渡期运行，Step 5 随旧同步体系一并清扫退场 |
| `sync/archiveFence.js` | 同步/归档互斥栅栏（`main.js:1377` 直接 `require`） | 写操作与历史变更天然共享同一归档互斥边界；Step 5 移除旧 `VCPMobileSync` 前须先将该文件迁入 `modules/services/archiveFence.js` 并同步清理 `package.json:235` 打包项 |
| `utils/fsAtomic.js` | 安全 ID 校验、原子 JSON 写入（异常自动清理 `.tmp_*`） | 安全落盘直接复用，禁止再手写临时文件逻辑 |
| `error-contract.js` | Wire 1.6 统一 7 字段结构化错误模型 | 中枢错误码体系延续统一可诊断规范 |

### 2.3 为何新中枢脱离 `VCPDistributedServer/Plugin/` 而在 VChat 根目录独立建服务

- 经源码核实 `E:\VCPChat\main.js:474-500` 与 `VCPDistributedServer.js:169-181`：`VCPDistributedServer` 仅注入 `chatDataService`、`pluginAgentOperationService`、`appDataRoot` 等，**并未接收 `chatCoreHost`**，且受制于 Renderer ready 与分布式服务启动链路；同时 `E:\VCPChat\package.json:235` 将 `VCPDistributedServer/Plugin/VCPMobileSync/**/*` 全量纳入打包列表。
- VChat 现有全部 7 个 Rust 工程（`rust_chat_data_service`、`rust_audio_engine`、`rust_projectforge_indexer` 等）均位于 **VChat 根目录**，其中 `rust_chat_data_service` 通过 `build-runtime.js` 编译至 `modules/services/chatDataService/bin/<platform>-<arch>/` 并由 `main.js` 直接作为一等服务拉起。
- 因此新中枢遵循同一规范：源码位于 **`E:\VCPChat\rust_mobile_hub\`**，托管层位于 **`E:\VCPChat\modules\services\mobileHub\`**，仅在 `main.js` 增 ~15 行挂载（原地获取 `chatDataService`、`chatCoreHost`、`pluginAgentOperationService`、`appDataRoot`），与旧 `VCPMobileSync/` 彻底物理脱钩、过渡期互不干扰。
- **Step 4 宿主 CRUD 实核与移动端归档缺失边界**：`modules/services/pluginAgentOperationService.js` 仅覆盖 `CreateTopic` 与提示词块操作，**不包含** Agent/Group 建改删及 Topic 改名/删除/归档（这些实现位于 `modules/ipc/{agentHandlers,groupChatHandlers,topicLibraryHandlers}.js` 与 `modules/services/topicArchiveHost.js`）；Step 4 由 `modules/services/mobileHub/` 复调上述主进程 handler 与 `topicArchiveHost.js` 封装薄桥。同时已核实 **VCPMobile 当前尚无话题归档/取消归档表列、IPC 与 UI**：Step 1 由 CDS `topics.is_archived` 过滤与 `hub_apply` 隐藏/恢复清理闭环（`0109` 保持干净，不提前建死列），Step 4 统一补齐移动端归档能力（`0110+`、`GET /hub/archived-topics`、归档列表 UI 与 Unified Outbox 语义指令）。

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
| [`persistence/db_manager.rs`](../../../src-tauri/src/vcp_modules/persistence/db_manager.rs) · [`db_write_queue.rs`](../../../src-tauri/src/vcp_modules/persistence/db_write_queue.rs) | WAL SQLite（已应用至 `0108_attachment_hidden_in_context.sql`，支持 `message_attachments.hidden_in_context`；尚无归档列）、损坏归档保护、串行写队列与毫秒级 FTS5（含 5 元组游标） | 保留为边缘缓存与离线检索引擎，Step 1 增量迁移 `0109` 增 `hub_sync_state`、`message_live_references` 与 `topics`/`messages` 增量列（不提前建死归档列；Step 3 增 `offline_outbox`、Step 4 `0110+` 补话题归档列） |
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
