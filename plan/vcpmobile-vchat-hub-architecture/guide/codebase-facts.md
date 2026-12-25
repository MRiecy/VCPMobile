# 双仓客观代码基线与切面地图

> 维护属性：**活态事实文档**（仅记录已核实的生产代码现状，任务完成后同步更新） · 最近核对：2026-12-25
>
> 代码基线：VCPMobile `26e65410`；VCPChat `VCPMobileSync` 已完成 Phase 1A 纯 CDS 重构。
> 本文只陈述**当前真实存在的代码边界、可复用积木与已发现的源码坑点**，不含分期规划（见 [roadmap.md](./roadmap.md)）。

---

## 1. VCP-CDS（`E:\VCPChat\rust_chat_data_service\`）

独立 Rust 二进制守护进程（`vcp_chat_data_service`），当前负责纯 CDS 同步的权威索引，同时是未来 `Rust VCP Chat Core` 的持久化底座。

### 1.1 现行运行与存储基线

| 维度 | 源码锚点与已核实事实 |
| --- | --- |
| **进程与安全边界** | `src/config.rs`、`src/main.rs`：仅允许绑定回环地址（`127.0.0.1` / `::1` / `localhost`）；通过 `AppData/databases/chat_data_service.lock` 保证单实例独占；启动握手输出一次性 Bearer `auth_token` |
| **协议与数据库版本** | `PROTOCOL_VERSION = 3`、`SCHEMA_VERSION = 3`；SQLite 位于 `AppData/databases/chat_data.sqlite3`（Node 插件侧严禁直接打开该数据库文件） |
| **现有 Schema v3 表** | `src/storage.rs`（L28–124）：`owners`、`avatars`、`topics`（含 `content_revision` / `indexed_revision`）、`messages`（含完整 `content_raw` 与 `metadata_json`）、`history_sources`、`service_meta` |
| **现行 HTTP 端点** | `src/protocol.rs`（L276–323）：<br>• `/v1/*`：`health`、`status`、`ingest/history-path`、`reconcile`、`search/messages`、`search/memories`、`flush`、`shutdown`<br>• `/v3/sync/*`：`version`、`manifest`、`topic-diff`、`message-diff`、`entities/pull`、`entities/delete`、`owners/reconcile`、`avatars/state`、`avatars/commit`、`messages/pull`、`messages/push`、`messages/push-batch` |
| **当前变更感知短板** | 仅靠 `src/watcher.rs`（OS `notify` 文件监听）异步触发或外部显式调用 `/v1/ingest/history-path` / `/v3/sync/*`；**尚无跨实体单调递增变更事件表（Changefeed）** |

### 1.2 Changefeed 扩展切面（供 Phase 1B 参考）

- 在 `src/storage.rs` 新增只追加、带保留窗口裁剪的 `sync_change_log` 表（单调 `seq INTEGER PRIMARY KEY AUTOINCREMENT`），在现有 Owner / Topic / Message / Avatar 提交事务内同事务写入。
- 在 `src/protocol.rs` 新增 `GET /v4/changes?sinceSeq=<n>&limit=<k>`，返回 `{ latestSeq, truncated, events }`，并补齐实体即时 ingest 与低延迟变更通知机制。

---

## 2. `VCPMobileSync` 插件（`E:\VCPChat\VCPDistributedServer\Plugin\VCPMobileSync\`）

已在 Phase 1A 完成方案 A 大减法与 W1–W5 重构（完整明细、验收数据与 10 条外部兼容红线见 [Phase 1A 重构方案](../tasks/phase-1a-sync-plugin-refactor/同步插件史山盘点与大减法重构方案.md)）。

### 2.1 现行物理状态

- **规模与依赖**：32 个 JS 文件 / 7,120 行 / 215.5 KB，最大单文件 644 行（`sync/entityStore.js`），入口 `index.js` ~146 行；**零 `better-sqlite3`、零 `chokidar`**，`BACKEND_MODES = {"cds"}`。
- **宿主与端口**：`VCPDistributedServer` 运行在 Electron 主进程内，经 `registerRoutes(app, pluginConfig, projectBasePath, services)` 注入服务：
  - HTTP `5974`（`DIST_SERVER_PORT`）：挂载 Express `/api/mobile-sync/*`；
  - WebSocket `5975`（`MobileSyncPort`）：现行路径 `/` 与 `/ws-sync` 走 Wire `1.6`（要求首帧 `VERSION_CHECK`，串行 `messageChain` 处理）。
- **失败即停与脱敏**：CDS 启动失败时仅开放带 Token 的诊断控制面 WS，HTTP 数据面关闭；所有 HTTP/WS 日志均经 `transport/auth.js` 脱敏，零明文 Token 输出。

### 2.2 中枢阶段可直接复用的 5 个干净积木

| 模块 | 现行职责 | 对后续 `hub/` 的复用方式 |
| --- | --- | --- |
| `transport/auth.js` | Token 校验、Bearer/Query 提取、日志脱敏 | `/ws-hub` 与中枢 HTTP 路由直接复用，守住零明文 Token 日志红线 |
| `sync/cds/rpc.js` | CDS HTTP 调用、错误上下文封装、版本核验与退避重试 | 扩展调用 CDS `/v4/changes` 与新中枢端点 |
| `sync/archiveFence.js` | 同步/归档互斥栅栏（`main.js` 直接 `require`） | 写操作与历史变更天然共享同一归档互斥边界 |
| `utils/fsAtomic.js` | 安全 ID 校验、原子 JSON 写入（异常自动清理 `.tmp_*`） | 安全落盘直接复用，禁止再手写临时文件逻辑 |
| `error-contract.js` | Wire 1.6 统一 7 字段结构化错误模型 | 中枢错误码体系延续统一可诊断规范 |

### 2.3 `/ws-hub` 共存切面

在 `5975` 端口保留 `/ws-sync`（Wire 1.6 纯 CDS，作冷启动与游标截断兜底），同端口新增 `/ws-hub`：复用 `transport/auth.js` 鉴权，独立握手 `HUB_HELLO`/`HUB_WELCOME`，支持 `reqId` 双向异步多路复用、在线客户端广播 `HUB_CHANGE_NOTIFY`/`HUB_STREAM_EVENT` 与应用层 `PING`/`PONG` 保活。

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
| [`persistence/db_manager.rs`](../../../src-tauri/src/vcp_modules/persistence/db_manager.rs) · [`db_write_queue.rs`](../../../src-tauri/src/vcp_modules/persistence/db_write_queue.rs) | WAL SQLite、损坏归档保护、串行写队列与 FTS | 保留为边缘缓存引擎，增量扩展 `hub_cursor` 与 `offline_outbox` 表 |
| [`sync/sync_version.rs`](../../../src-tauri/src/vcp_modules/sync/sync_version.rs) · [`sync/sync_service.rs`](../../../src-tauri/src/vcp_modules/sync/sync_service.rs) | Wire 1.6 同步客户端（已支持 `DesktopBackendMode::Cds`） | 过渡期保留作冷启动与 `truncated = true` 快照校准兜底 |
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
| **附件 CAS 同构** | `E:\VCPChat\modules\fileManager.js`（L77–112：`storeFile(sourcePathOrBuffer, originalName, agentId, topicId, fileTypeHint)`） | 原生按 **SHA-256** 去重落盘 `AppData/UserData/attachments/{hash}{ext}`，与 VCPMobile 端 CAS 完全同构，适合直接对接秒传/按需下载端点 |

---

## 5. 【只读归档参考】旧版 Electron JS 聊天执行链领域行为

> [!WARNING]
> **严禁基于本节修改旧 Electron JS 聊天代码或编写过渡桥接补丁！**
> 随着 VChat 全面推进 `Rust VCP Chat Core` 重构，本节仅留存 Phase 0 摸底中确认的**核心产品领域语义**，供后续对接 Rust Core 时核对行为一致性。

| 领域行为 | 旧 JS 参考锚点（只读） | Rust Core 对接需保持的语义 |
| --- | --- | --- |
| **无焦点干扰的后台入场与租约** | `modules/services/topicMessageAdmissionHost.js`、`topicAdmissionSingleChat.js`、`topicAdmissionGroup.js` | 向任意话题提交消息并触发回复时原子落盘、抢占话题租约，**不切换桌面当前选中的会话或破坏桌面 UI 状态** |
| **单聊完整原生终态结构** | `modules/ipc/chatHandlers.js`、`modules/services/chatStreamLane.js` | 原生 `terminalMessage` 携带工具回合切分、`assistantSegments`、`contextUsage`、`finishReason`、`vcpchatExtensions`、`agentMood`、`modelTrajectory` 等完整字段 |
| **群聊多模式与 JEV 编排** | `modules/ipc/groupChatHandlers.js`、`Groupmodules/groupchat.js`、`jevGroupSessionOrchestrator.js` | 支持 `sequential` / `naturerandom` / `invite_only` / `jev`（邀请发言、JEV 启动/继续/插队/停止、重做）；显式排除桌面专属 `game` 模式 |
