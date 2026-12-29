# 逐步演进路线图（Step 0 → Step 5）

> 维护属性：**活态总控路线图**（每完成一步刷新状态与下一入口） · 最近核对：2026-12-29
>
> **设计原则（解决“范围太大无法入手、反复兼容与测试内耗”的问题）**：
> 1. **每步只啃一件事、每步独立可验收**：哪怕做到 Step 1 或 Step 2 暂停一个月，VCPMobile 也已经比现在更安全、更好用，**不存在半成品中间态**；
> 2. **决策按步延迟**：不需要在开工前把所有远期问题一次拍板，每项待决问题只在到达对应 Step 时才触发；
> 3. **VChat 根目录独立一等服务 + Hub-Native Schema v5（D10）**：依托已落地的 `Rust VCP Chat Core`，新中枢位于 VChat 根目录 `E:\VCPChat\rust_mobile_hub\` + `modules/services/mobileHub/`（对标 `rust_chat_data_service`），`main.js` 仅 ~15 行挂载；VChat 侧旧 `VCPMobileSync` 与 CDS `sync.rs`/`sync_wire.rs`/`/v3/sync/*` 已在 Step 1.5 彻底清净，CDS 已重塑为 Hub-Native Schema v5（拆分 `topics.change_seq` 与 `topics.msg_change_seq`）；
> 4. **彻底去兼容，先审概念本身（D13 / D16）**：**VCPMobile 2.0 永远视作全新安装**，不存在任何 1.x 旧库/旧配置/旧备份/旧账本/旧同步迁移前提。看到版本号迭代、兼容表、旧字段 fallback 时，**先追问这个兼容概念本身是不是就该整套删除**，不要只删掉旧版本号却把迁移架子原样留着；双仓自有模型一律直奔终态；
> 5. **先完整实施，再集中精简验证（D17，同步 `AGENTS.md §5.1`）**：开发期严禁“写一行测一次”，先完成当前逻辑切片全部生产代码并用源码审阅 + 轻量静态检查（`cargo check --locked` / `pnpm check`）纠错，收口时集中做一次定向验证；默认不新增测试（仅核心状态机、跨端协议契约、持久化/并发一致性、安全边界或真实 Bug 回归才写毫秒级精悍用例），重构/下线模块必须随改随清旧测试。

---

## 1. 六步演进总览（Step 0 → Step 5）

| 步骤 | 一句话目标 | 核心改动边界 | 独立验收成果（做完即受益） | 本步门禁决策 | 状态 |
| --- | --- | --- | --- | --- | --- |
| **前期基线** | 摸底 + 旧插件纯 CDS 瘦身 + 合入 VChat `Rust Chat Core`（`0a1e492c`）+ D6/D8/D9/D10/D12 对齐 | `VCPMobileSync` 大减法、`vchat-gap-inventory.md` 摸底、确认桌面黑箱与附件策略 | 复杂度大幅收敛：不碰 0% 置信度旧 `sync.rs`，移动端不背压缩与托管 FC 包袱 | 已对齐 | ✅ 完成 |
| **Step 0** | **移动端轻量前置增强**（独立可用，不依赖中枢） | ① 附件卡片左上角**小眼睛隐藏开关**（`0108` 迁移落库 + `set_message_attachment_hidden` + `context_assembler.rs` 过滤）；<br>② 出站剥离 `[HIDDEN]` 工具块；<br>③ 解析层 P1 轻量折叠（`DESKTOP_PUSH` / `Flowlock` / `vcp-chart` / `VCP_TOPIC_RIVER_V2` / `<!--emo/persona-->`，`RENDERER_SCHEMA_VERSION = 4`） | 附件隐藏立刻可用；气泡不再裸露桌面挂件/Flowlock 源码；**0 涉足旧同步协议** | 已验收 | ✅ 完成 |
| **Step 1 + 1.5** | **CDS Hub-Native Schema v5 + 无状态 Rust 网关 + 只读实时同步与去兼容重塑（MVP-1）** | `lifecycle.js` 移除旧 `schemaVersion` 硬校验；VChat 彻底卸载 `VCPMobileSync`（`archiveFence.js` 迁入 `modules/services/`）并将 CDS 重塑为 Hub-Native Schema v5（彻底删除 `sync.rs`/`sync_wire.rs`/`/v3/sync/*` 与旧同步哈希/排序列，拆分 `topics.change_seq` 目录水位与 `topics.msg_change_seq` 正文水位 + WAL 读写分离 + `hub_feed.rs` 白名单/归档/侧聊过滤 + Tantivy 搜索 + 全量流）；VChat 根目录无状态 `rust_mobile_hub` + `modules/services/mobileHub/`（复用 `settings.json`）；Mobile 收口为 2.0 单一 `0001_initial_schema.sql` + `ConfigDomain::Hub`（`autoCacheHistory` + 一键全量缓存）+ `HubConnectionManager` + `hub_apply`/`hub_bulk` + 零开关双通道搜索 + 连续区间防空洞分页；双仓测试大精简至极速核心不变量 | 电脑发消息/建话题秒级刷目录、改名与顶部新建零正文误脏；支持按需懒拉与线速全量镜像双模式；在线搜全库、离线秒回本机 FTS5；VChat 侧彻底告别旧 Wire 1.6 历史包袱 | **Q1–Q7 & D13/D16/D17 已落地** | ✅ **已完成** |
| **Step 2** | **附件发送后单向上传 + 点开按需下载（MVP-2）** | 中枢流式代理 `ChatCore /v1/chat/attachments`（`POST /hub/attachments` 64 MiB + 脱敏回执、`GET /hub/attachments/{id}[?thumb=...]` `Range`/`ETag`/`304`/`416`）；Mobile 绝不在暂存区预上传，仅真实发送提交后后台流式上传（魔数嗅探防 `415`、epoch 级去重，离线持久化重试留待 Step 3 Unified Outbox）；桌面附件拒自动回传，点开占位卡时单飞按需下载（含本地 CAS 快路径）、SHA-256 校验并经 `file_manager` 升级 `ready` | 手机发图无缝上云且暂存取消零桌面孤儿文件；桌面附件零自动流量占用，想看哪张点开即下 | **已对齐 D6** | ✅ **已落地·待编译体验** |
| **Step 3** | **在线单聊执行代理 + `SurfaceSpec` 视角解耦 + Unified Outbox 底座（MVP-3）** | 手机上下文注入去硬编码重构（对齐桌面官方预设）+ 桌面 Tavern 补齐 `position: prepend`；网关直连回环 CDS 提交单聊（`submit` 前带 `flush_scope` 屏障与整份 `SurfaceSpec.injectionRules`）+ 订 `/v1/chat/view`（含 `#595` `mayBecomeReceipt` 防抖与 `#588` 孤儿对账）喂入 `AuroraBuffer`；统一 `offline_outbox` 底座直接合入 `0001_initial_schema.sql` | 手机在线单聊共享桌面历史与防断流通道同时 100% 保留手机侧端特化视角，双端同屏跳字；消息改删与小眼睛在线/离线一致同步 | **已对齐 D14 / D15 / D16 / D17** | ✅ **已落地·待编译体验** |
| **Step 4** | **在线群聊 / JEV 接管 + 实体/话题管理与归档/分支（MVP-4）** | 群聊/JEV 回环直连 CDS（邀人/单人重做/JEV/分层停止）；复用既有 `stdin`/`stdout` 管道（`host_call`/`host_result`）直调主进程句柄完成实体/话题 CRUD、`topic.branch`、头像与归档并实时刷新桌面；修复 CDS 冷启动归档盲区 + 统一 `groups` 删 `group_local_settings` + 手机归档 UI（合入 `0001_initial_schema.sql`）+ 离线 `#568` + D5 语音收口 | 手机在线群聊与桌面完全一致（白名单放行常规聊天群）；实体/话题建改删、归档、分支与语音通话在线/离线统一闭环 | **已对齐 D5** | ✅ **已落地·待编译体验** |
| **Step 5** | **离线对话回合回灌 + 旧同步彻底拆除（终局）** | 5A：复用 `offline_outbox` 补齐 `turn.append` 动态物化回灌（`ChatCore` 空闲锁 + 附件 422 自愈 + 幂等去重 + D4-A 尾追合流 + 失败消息原样全量回灌）并修 3 处离线漏网点；撤掉 `hub.enabled` 改为默认 Hub 架构 + 互斥「单机模式 (`hub.standaloneMode`)」开关；5B：先抽 5 个 Rust 公共函数与 2 处 Vue 隐藏依赖，将 `db_write_queue.rs` 的 `rusqlite` 多行 Chunked `INSERT` Turbo 引擎浓缩移植进 `hub/bulk.rs`，复用右侧边栏入口换装轻量 `HubSyncCenterView.vue`，再彻底删除 Mobile `vcp_modules/sync/**`、`db_write_queue.rs`、`syncSession.ts`、`SyncConfig` 与 6 个旧同步哈希列（软删清理迁入 `maintenance_manager.rs`）；5C：清扫 VChat 6 处残余死代码与失效 `mobile_sync.yml` | 离线独立聊完、上线自动补传附件并无损合入桌面且实时刷出桌面窗口；大库全量缓存保持原生 C 级批量入库；双仓旧 Wire 1.6 同步代码彻底归零 | **D4 / D18 / Q1–Q6 已落地** | ✅ **已落地·待编译体验** |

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

- **Step 1 + 1.5（只读中枢骨架 + Hub-Native Schema v5 去兼容重塑，已完成）**：`rust_chat_data_service` 已彻底卸载旧 `sync.rs`/`sync_wire.rs`/`/v3/sync/*` 与 `VCPMobileSync` 并重塑为 **Schema v5**（拆分 `topics.change_seq` 目录水位与 `topics.msg_change_seq` 正文水位，WAL 独立只读连接池 + `src/hub_feed.rs`）；`E:\VCPChat\rust_mobile_hub\` 保持无状态纯对外网关与黑箱投影，由 `modules/services/mobileHub/` 托管；Mobile 收口为 2.0 `0001_initial_schema.sql`、`hub_apply`、零开关双通道搜索与连续区间防空洞分页。
- **Step 2（单向附件上传 + 按需下载，已完成）**：`rust_mobile_hub` 鉴权流式代理 `POST /hub/attachments` 与 `GET /hub/attachments/{id}` 直通 `ChatCore /v1/chat/attachments`；Mobile 绝不在暂存区预上传，仅在真正发送后触发后台上传原语；桌面附件点开占位卡时单飞按需下载并升级 `ready`。
- **Step 3（在线单聊 + `SurfaceSpec` 视角解耦 + Unified Outbox 底座）**：在 `modules/services/mobileHub/` 暴露本机回环内部 RPC 转发至 `chatCoreHost.command(...)`（经 `d488a04d` 重构核验，原地直接拿到 `main.js` 的 `chatCoreHost` 契约完全稳定），并在 `rust_chat_data_service/src/core/context/mod.rs` 现有 `Options` 上扩展无状态 `SurfaceSpec` 视角层分支（D15：取桌面权威历史 + 用手机传入的完整 `systemPrompt`/`userPrefix`/`userSuffix`/`depthInjections`/`timeAnchoringV2` 替代桌面专属注入，零污染桌面 `config.json`）；`rust_mobile_hub` 按手机订阅话题直连 `ChatCore /v1/chat/view`（含 `#595` `mayBecomeReceipt` 托管 FC 流式回执防抖）推给 Mobile `AuroraBuffer`（并在 `/ws-hub` 断线重连后按 `#588` 思路对失踪活跃回合触发历史增量对账）；同时落地 Local-First 统一 `outbox` 引擎（`0002_*`）承载单条消息编辑/删除/小眼睛（`submit` 前加 `flush_scope` 屏障）。
- **Step 4（群聊、实体/话题全量操作与归档/分支）**：复用 `chatCoreHost.command` 透传群聊命令（自动复用主进程 `chatCoreGroup.js` JEV 裁决）；在 `modules/services/mobileHub/` 复调 `pluginAgentOperationService`、主进程 `{agentHandlers, groupChatHandlers, topicLibraryHandlers}` 与 `topicArchiveHost.js`，将 Agent/Group/Topic 建改删、**归档/取消归档**、**分支（`topic.branch`）**及锁定/已读状态统一接入 `outbox`；**同时在 VCPMobile 补齐缺失的“话题归档 / 查看归档 / 取消归档”功能**（`0003_*`、`GET /hub/archived-topics`、归档 UI 与 Outbox 语义指令）。
- **Step 5（离线对话回合回灌与拆除 Mobile 旧同步）**：复用既有统一 `outbox` 补齐离线对话回合包 `turn.append`（先由后台上传队列补传手机附件，再由 `rust_mobile_hub` 调 `ChatCore /v1/chat/history` 串行合入/分叉改绑）；彻底移除 Mobile 旧 `vcp_modules/{sync,sync_executor}/`、`syncSession.ts` 与相关旧同步哈希列（`DeleteExecutor::cleanup_old_deleted_records` 迁入 `maintenance_manager.rs`，迁出/内联 `invalidate_sync_entity_caches`），不留遗留垃圾（VChat 侧已于 Step 1.5 清净）。

---

## 4. 独立支线（与 Step 0–5 主线解耦，随时可单开、不互相阻塞）

以下事项均已摸底清晰，**绝不塞进中枢主线拖慢进度**，需要时单独开小任务即可：
1. **D9 · Widget 统一子集设计**：对齐移动端 `WIDGET_PUSH`（[02-Widget体系v0.3规划.md](../../vcpmobile-widget-system-research/02-Widget体系v0.3规划.md)）与桌面 `DESKTOP_PUSH` 的共享围栏与安全宿主桥子集。
2. **Mobile Markdown 5 处 `marked` 一致性收口**：统一 `safeMarkdown.ts`、`diaryMarkdown.ts`、`ToolResultDetails.vue`、`RagPayloadDetail.vue`、`UpdatePrompt.vue` 的单 `~` 与中文裸链策略，并评估 `pulldown-cmark` 空白/标点包夹单 `~`。
3. **体验锦上添花**：工具卡 `[HIDDEN]` UI 开关与 PowerShell 审批摘要、`#592` DailyNote 正文末尾 `Tag:` 拼接去重（`content_parser.rs:1733-1736`）、可选 `peleRepair`、移动端既有渲染细节优化（GFM checkbox / `<ol start>` / 表格 `align`）。
