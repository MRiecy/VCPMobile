# 逐步演进路线图（Step 0 → Step 5）

> 维护属性：**活态总控路线图**（每完成一步刷新状态与下一入口） · 最近核对：2026-12-29
>
> **设计原则（解决“范围太大无法入手”的问题）**：
> 1. **每步只啃一件事、每步独立可验收**：哪怕做到 Step 1 或 Step 2 暂停一个月，VCPMobile 也已经比现在更安全、更好用，**不存在半成品中间态**；
> 2. **决策按步延迟**：不需要在开工前把所有远期问题一次拍板，每项待决问题只在到达对应 Step 时才触发；
> 3. **VChat 根目录独立一等服务（D10）**：依托已落地的 `Rust VCP Chat Core`（PR `#576`），新中枢位于 VChat 根目录 `E:\VCPChat\rust_mobile_hub\` + `modules/services/mobileHub/`（对标 `rust_chat_data_service`），`main.js` 仅 ~15 行挂载；`rust_chat_data_service` 优先复用公开契约、必要时按需改动，旧 `sync.rs`/`sync_wire.rs`/`/v3/sync/*` 与 `VCPMobileSync` 过渡期冻结、于 **Step 5 彻底清扫**。

---

## 1. 六步演进总览（Step 0 → Step 5）

| 步骤 | 一句话目标 | 核心改动边界 | 独立验收成果（做完即受益） | 本步门禁决策 | 状态 |
| --- | --- | --- | --- | --- | --- |
| **前期基线** | 摸底 + 旧插件纯 CDS 瘦身 + 合入 VChat `Rust Chat Core`（`0a1e492c`）+ D6/D8/D9/D10/D12 对齐 | `VCPMobileSync` 大减法、`vchat-gap-inventory.md` 摸底、确认桌面黑箱与附件策略 | 复杂度大幅收敛：不碰 0% 置信度旧 `sync.rs`，移动端不背压缩与托管 FC 包袱 | 已对齐 | ✅ 完成 |
| **Step 0** | **移动端轻量前置增强**（独立可用，不依赖中枢） | ① 附件卡片左上角**小眼睛隐藏开关**（`0108` 迁移落库 + `set_message_attachment_hidden` + `context_assembler.rs` 过滤）；<br>② 出站剥离 `[HIDDEN]` 工具块；<br>③ 解析层 P1 轻量折叠（`DESKTOP_PUSH` / `Flowlock` / `vcp-chart` / `VCP_TOPIC_RIVER_V2` / `<!--emo/persona-->`，`RENDERER_SCHEMA_VERSION = 4`） | 附件隐藏立刻可用；气泡不再裸露桌面挂件/Flowlock 源码；**0 涉足旧同步协议** | 已验收 | ✅ 完成 |
| **Step 1** | **CDS 水位索引 + 无状态 Rust 网关 + 只读实时同步与线速全量流（MVP-1）** | 解除 `lifecycle.js` `schemaVersion` 硬校验，CDS 升至 `SCHEMA_VERSION = 4`（实体 `change_seq` 水位列、`topics` 预聚合与 `is_sidechat`/`is_archived`、`owners.owner_mode` 白名单/`metadata_json`、WAL 独立只读池与 `src/hub_feed.rs` 含按需分页/Tantivy 搜索/全量流）；VChat 根目录无状态 `rust_mobile_hub`（JSON 压缩 + 单连接 `zstd` `POST /hub/bulk/messages`）+ `modules/services/mobileHub/`（复用 `settings.json`）；Mobile `0109`（含 `message_live_references` 只读表）+ `ConfigDomain::Hub`（含 `autoCacheHistory` 开关与手动一键全量缓存）+ `HubConnectionManager` + `hub_apply`/`hub_bulk` + 零开关双通道搜索分流 + 连续区间防空洞分页 | 电脑发消息/建话题秒级刷目录；用户可自选“按需懒拉”或“后台自动全量纯文本镜像”，并随时一键线速全量缓存（话题断点续传）；在线搜全库、离线秒回本机 FTS5（双进程 E2E 18/18、`pnpm check`、Vue 287/287、Rust 629/629 全绿） | **Q1–Q7 已验收** | ✅ **已完成** |
| **Step 2** | **附件发送后单向上传 + 点开按需下载（MVP-2）** | 中枢流式代理 `ChatCore /v1/chat/attachments`（`POST /hub/attachments` 64 MiB + 脱敏回执、`GET /hub/attachments/{id}[?thumb=...]` `Range`/`ETag`/`304`/`416`）；Mobile 绝不在暂存区预上传，仅真实发送提交后后台流式上传（魔数嗅探防 `415`、epoch 级去重，离线持久化重试留待 Step 3 Unified Outbox）；桌面附件拒自动回传，点开占位卡时单飞按需下载（含本地 CAS 快路径）、SHA-256 校验并经 `file_manager` 升级 `ready` | 手机发图无缝上云且暂存取消零桌面孤儿文件；桌面附件零自动流量占用，想看哪张点开即下 | **已对齐 D6** | ✅ **已落地·待编译体验** |
| **Step 3** | **在线单聊执行代理 + `SurfaceSpec` 视角解耦 + Unified Outbox 底座（MVP-3）** | 中枢写指令经 `modules/services/mobileHub/` 走 `chatCoreHost.command`（`submit` 前带 `flush_scope` 屏障，并随请求无状态上送手机端 `SurfaceSpec` 由 `ChatCore` 切视角组装，保留手机专属提示词/Tavern/OneRing/语音策略，跳过桌面专属注入）+ 订 `/v1/chat/view`；Mobile 抽 `ChatExecutionBackend` 喂入 `AuroraBuffer`；同步落地统一 `outbox` 引擎承载单条消息编辑/删除/附件小眼睛（在线 `<10ms` 冲刷、离线自动排队） | 手机在线单聊共享桌面历史与防断流通道同时 100% 保留手机侧端特化视角，双端同屏跳字；消息改删与小眼睛在线/离线一致同步 | **已对齐 D14 / D15** | ⏳ 待启动 |
| **Step 4** | **在线群聊 / JEV 接管 + 实体/话题管理与归档/分支（MVP-4）** | 复用 Step 3 通道接入白名单群聊命令（邀请/重做/JEV/分层停止）；实体/话题建改删、归档/取消归档、**分支（`topic.branch`）**、状态切换等全量接入统一 `outbox` 走主进程 `{agentHandlers, groupChatHandlers, topicLibraryHandlers}` 与 `topicArchiveHost.js`；**补齐 VCPMobile 缺失的话题归档/取消归档能力**（`0110+`、`GET /hub/archived-topics`、归档 UI）；离线补 `#568` 点名过滤 | 手机在线群聊与桌面完全一致（白名单放行常规聊天群）；实体/话题建改删、归档、分支等操作在线/离线统一闭环 | 确认 **D5**（语音/手机插件在线联动边界） | ⏳ 待启动 |
| **Step 5** | **离线对话回合回灌 + 旧 Wire 1.6 彻底清扫（终局）** | 复用既有统一 `outbox` 补齐离线对话回合包 `turn.append`（先补传手机附件再经 `ChatCore /v1/chat/history` 无损合流/分叉改绑）；解耦 `storage.rs`/`ingest.rs` 中对 `sync_wire.rs` 的依赖并**彻底清扫** `sync.rs`/`sync_wire.rs`/`/v3/sync/*`、迁移 `archiveFence.js` 至 `modules/services/` 后移除旧 `VCPMobileSync`（含 `package.json:235`）与 Mobile 旧 `vcp_modules/{sync,sync_executor}/`（`DeleteExecutor` 迁入 `maintenance_manager.rs`） | 离线独立聊完、上线自动补传附件并无损合入桌面且实时刷出桌面窗口；双仓彻底打扫干净，净删 ~2.5 万行旧同步史山 | 拍板 **D4**（活跃话题尾追合流 vs 分叉） | ⏳ 规划中 |

---

## 2. Step 0 验收回执（已完成）

> **边界记录**：`E:\VCPChat\rust_chat_data_service\src\sync.rs` 与 `sync_wire.rs`（0% 置信度）零改动；按 **D12** 桌面黑箱原则，移动端未增加 `contextCompaction` / `assistantSegments` 存储。

Step 0 已全部在 `E:\VCPMobile` 内部落地并通过全量验证：
1. **附件上下文隐藏（小眼睛，D6）**：
   - 新增 SQLite 增量迁移 [`0108_attachment_hidden_in_context.sql`](../../../src-tauri/migrations/0108_attachment_hidden_in_context.sql)（`message_attachments.hidden_in_context INTEGER NOT NULL DEFAULT 0`），贯通持久化、话题分支克隆与 IPC 命令 `set_message_attachment_hidden`；
   - Vue 暂存区与已发送消息附件卡片（[`AttachmentCard.vue`](../../../src/features/chat/attachment/AttachmentCard.vue) / [`AttachmentPreview.vue`](../../../src/features/chat/attachment/AttachmentPreview.vue) / [`InputEnhancer.vue`](../../../src/features/chat/InputEnhancer.vue)）左上角新增小眼睛切换按钮（乐观更新 + 失败回滚）；
   - [`context_assembler.rs`](../../../src-tauri/src/vcp_modules/chat/context_assembler.rs) 出站跳过 `hidden_in_context == true` 附件，且当用户消息无正文且全部附件隐藏时注入 `(用户消息中的附件已从上下文隐藏)` 占位。
2. **出站剥离 `[HIDDEN]` 工具结果块**：
   - [`context_assembler.rs`](../../../src-tauri/src/vcp_modules/chat/context_assembler.rs) 新增嵌套与批次感知的 `strip_hidden_tool_results`，出站前剥离闭合的 `[HIDDEN]` / `<!--HIDDEN-->` / `(HIDDEN)` / `注入上下文: 隐藏` 工具块，保留可见结果与 `VCP_TOOL_BATCH_START/END` 边界。
3. **解析层 P1 轻量折叠（只读展示）**：
   - [`content_parser.rs`](../../../src-tauri/src/vcp_modules/chat/content_parser.rs) 与 [`stream_block_parser.rs`](../../../src-tauri/src/vcp_modules/chat/stream_block_parser.rs) 新增 `DesktopFold` 块，折叠 `<<<[DESKTOP_PUSH]>>>`、`[[Flowlock::...]]`、```` ```vcp-chart ````、`[VCP_TOPIC_RIVER_V2]`，并在代码/工具域外剥离 `<!--emo:...-->` 与花括号平衡的 `<!--persona_delta:{...}-->` / `<!--persona_expression:{...}-->`；
   - 配套 [`DesktopFoldBlock.vue`](../../../src/features/chat/blocks/DesktopFoldBlock.vue)、[`aurora_pipeline.rs`](../../../src-tauri/src/vcp_modules/chat/aurora_pipeline.rs)、[`chat_feed.rs`](../../../src-tauri/src/vcp_modules/chat/voice_service/chat_feed.rs) 与导出器适配，`RENDERER_SCHEMA_VERSION` 递增至 `4`。
4. **验收结果**：`pnpm check`（`config:check` + `eslint --max-warnings 0` + `vue-tsc` + `tsc:node` + `cargo check --locked`）全绿，`pnpm test:run`（41/41 文件、287/287 用例）全绿，`cargo test --locked --lib`（610/610 用例）全绿。

---

## 3. 各后续 Step 的核心切入点速览

- **Step 1（只读中枢骨架）**：在 `rust_chat_data_service` 现有 `chat_data.sqlite3` 既有 4 表内置单调 `change_seq` 水位列、`topics` 增预聚合及 `is_sidechat`/`is_archived` 列、`owners` 增 `owner_mode`（白名单过滤）/`metadata_json`、补 WAL 独立只读连接池，并新增模块 `src/hub_feed.rs`（回环只读 `/v1/hub/{info,bootstrap,changes,topics/*/messages,events}`，目录级增量 + 按需拉取 + Tantivy 多维搜索），不建第二份 SQLite 或变更日志表；在 VChat 根目录 `E:\VCPChat\rust_mobile_hub\` 初始化无状态对外网关 crate（`axum` + `reqwest`），经 `POST /v1/chat/view` `{ topics: [], intervalMs: 250 }` + `viewToken` 获取全局 `activity`，产物编至 `modules/services/mobileHub/bin/<platform>-<arch>/`，由 `modules/services/mobileHub/` 托管并热注入连接信息；下发历史时过滤桌面压缩检查点、对托管 FC 做轻量投影、将 `isLiveReference` 结构化输出至 `liveReferences`；Mobile 通过 `0109`（含 `message_live_references` 只读小表）、`hub_apply`、零开关双通道搜索分流（在线中枢全库 + 本地增量归并，离线/超时自动秒回本机 FTS5）与连续区间防空洞分页完成只读闭环。
- **Step 2（单向附件上传 + 按需下载）**：在 `rust_mobile_hub` 增加鉴权流式代理 `POST /hub/attachments` 与 `GET /hub/attachments/:hash` 直通 `ChatCore /v1/chat/attachments`；Mobile **绝不在暂存区预上传**（防点 `×` 取消在桌面留孤儿文件），仅在真正发送后触发（在线 UI 乐观上屏后后台上传再提交 `submit`；离线发出后重连后台自动补传）；桌面附件绝不自动拉取，用户点开占位卡时按需拉取并经 `file_manager.rs:1076` 升级 `ready`。
- **Step 3（在线单聊 + `SurfaceSpec` 视角解耦 + Unified Outbox 底座）**：在 `modules/services/mobileHub/` 暴露本机回环内部 RPC 转发至 `chatCoreHost.command(...)`（原地直接拿到 `main.js` 的 `chatCoreHost`），并在 `rust_chat_data_service/src/core/context/mod.rs` 为 `submit` 增加无状态 `SurfaceSpec` 视角层分支（D15：取桌面权威历史 + 用手机传入的完整 `systemPrompt`/`userPrefix`/`userSuffix`/`depthInjections`/`timeAnchoringV2` 替代桌面专属注入，零污染桌面 `config.json`）；`rust_mobile_hub` 按手机订阅话题直连 `ChatCore /v1/chat/view` 推给 Mobile `AuroraBuffer`；同时落地 Local-First 统一 `outbox` 引擎承载单条消息编辑/删除/小眼睛（`submit` 前加 `flush_scope` 屏障）。
- **Step 4（群聊、实体/话题全量操作与归档/分支）**：复用 `chatCoreHost.command` 透传群聊命令（自动复用主进程 `chatCoreGroup.js` JEV 裁决）；在 `modules/services/mobileHub/` 复调 `pluginAgentOperationService`、主进程 `{agentHandlers, groupChatHandlers, topicLibraryHandlers}` 与 `topicArchiveHost.js`，将 Agent/Group/Topic 建改删、**归档/取消归档**、**分支（`topic.branch`）**及锁定/已读状态统一接入 `outbox`；**同时在 VCPMobile 补齐缺失的“话题归档 / 查看归档 / 取消归档”功能**（`0110+`、`GET /hub/archived-topics`、归档 UI 与 Outbox 语义指令）。
- **Step 5（离线对话回合回灌与彻底清扫旧同步）**：复用既有统一 `outbox` 补齐离线对话回合包 `turn.append`（先由后台上传队列补传手机附件，再由 `rust_mobile_hub` 调 `ChatCore /v1/chat/history` 串行合入/分叉改绑）；验收稳定后解耦 `storage.rs`/`ingest.rs` 对 `sync_wire.rs` 的依赖并**彻底清扫** `rust_chat_data_service` 中的 `sync.rs`/`sync_wire.rs`/`/v3/sync/*`、将 `archiveFence.js` 迁出 `modules/services/` 后移除旧 `VCPMobileSync`（含 `package.json:235`）与 Mobile 旧 `vcp_modules/{sync,sync_executor}/`（`DeleteExecutor::cleanup_old_deleted_records` 迁入 `maintenance_manager.rs`，按需收口 Baseline v3），不留遗留垃圾。

---

## 4. 独立支线（与 Step 0–5 主线解耦，随时可单开、不互相阻塞）

以下事项均已摸底清晰，**绝不塞进中枢主线拖慢进度**，需要时单独开小任务即可：
1. **D9 · Widget 统一子集设计**：对齐移动端 `WIDGET_PUSH`（[02-Widget体系v0.3规划.md](../../vcpmobile-widget-system-research/02-Widget体系v0.3规划.md)）与桌面 `DESKTOP_PUSH` 的共享围栏与安全宿主桥子集。
2. **Mobile Markdown 5 处 `marked` 一致性收口**：统一 `safeMarkdown.ts`、`diaryMarkdown.ts`、`ToolResultDetails.vue`、`RagPayloadDetail.vue`、`UpdatePrompt.vue` 的单 `~` 与中文裸链策略，并评估 `pulldown-cmark` 空白/标点包夹单 `~`。
3. **体验锦上添花**：工具卡 `[HIDDEN]` UI 开关与 PowerShell 审批摘要、可选 `peleRepair`、移动端既有渲染细节优化（GFM checkbox / `<ol start>` / 表格 `align`）。
