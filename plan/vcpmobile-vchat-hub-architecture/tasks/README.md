# 具体任务规划与执行暂存区（`tasks/`）

> 本目录存放**面向具体阶段/具体任务的规划文档、审计记录、实施方案与验收回执**。
> 全局架构、代码基线、决策账本与总路线图不放这里，统一维护在 [../guide/](../README.md#2-文档分层与维护规范agent-必读)。

---

## 1. 使用与治理规范

1. **按阶段按需建目录**：每启动一个阶段或独立大任务，新建 `tasks/phase-<id>-<slug>/`（**禁止提前创建空占位目录**）。目录内可按需放方案、协议草案、测试核对单或验收记录。
2. **完结即冻结留档**：任务验收通过后，对应文档转为**历史执行回执**，不再为了追赶后续阶段而反复打补丁。
3. **强制知识回流（防腐烂闭环）**：任何任务完结后，必须把产生的**长期有效结果**同步回写到上层活态文档：
   - 新增/重构的关键模块、端口、表结构、红线 → 回写 [../guide/codebase-facts.md](../guide/codebase-facts.md)
   - 新拍板的架构决策 → 回写 [../guide/decisions.md](../guide/decisions.md)
   - 阶段状态变更与下一入口 → 回写 [../guide/roadmap.md](../guide/roadmap.md)、本台账与根 [../README.md](../README.md)

---

## 2. 任务台账

| 阶段 / 任务目录 | 范围 | 状态 | 核心交付与验收 |
| --- | --- | --- | --- |
| [phase-1a-sync-plugin-refactor/](./phase-1a-sync-plugin-refactor/同步插件史山盘点与大减法重构方案.md) | `VCPMobileSync` 方案 A 大减法 + 纯 CDS 模块 W1–W5 重构 | ✅ 已完成并留档 | 拔除 `better-sqlite3` / `chokidar` / Legacy 模式并清理 `fixtures/` / `transport/` 冗余（`c999f0e7` + `fc6ccca8`） |
| Step 0（轻量前置增强，直落生产代码） | `E:\VCPMobile` 附件小眼睛隐藏（`0108` + `hiddenInContext`）+ 出站剥离 `[HIDDEN]` + P1 桌面协议轻量折叠（`RENDERER_SCHEMA_VERSION = 4`） | ✅ 已完成 | `pnpm check` + `pnpm test:run`（41/41, 287/287）+ `cargo test --locked --lib`（610/610）全绿；知识已回流至 `guide/` |
| [step-1-readonly-rust-hub/](./step-1-readonly-rust-hub/01-架构蓝图与源码级详规.md) | CDS 唯一 `chat_data.sqlite3`（保持 `PROTOCOL_VERSION/SCHEMA_VERSION = 3`、实体 `change_seq` 水位 + WAL 读写分离 + `hub_feed.rs` 目录级增量与 `is_archived`/`sidechat`/`game` 过滤）+ VChat 根目录无状态 `rust_mobile_hub` + `modules/services/mobileHub/`（复用 `settings.json`）+ Mobile `0109` / `ConfigDomain::Hub` / 只读增量与连续区间防空洞分页闭环 | 🚀 已拍板·可开工 M1.1 | [01-架构蓝图与源码级详规.md](./step-1-readonly-rust-hub/01-架构蓝图与源码级详规.md) · [02-待讨论与拍板清单.md](./step-1-readonly-rust-hub/02-待讨论与拍板清单.md) |
| `step-2-attachments-cas/` *(待启动)* | 代理 `ChatCore /v1/chat/attachments`：仅真实发送后后台上传（绝不暂存区预上传）+ 桌面附件纯占位点开按需下载 | ⏳ 待启动 | 启动 Step 2 时创建 |
| `step-3-online-single-chat/` *(待启动)* | 经 `chatCoreHost` 提交单聊 + `/v1/chat/view` 流式推入 `AuroraBuffer` + 回合级冻结；落地 Unified Outbox 底座 | ⏳ 待启动 | 启动 Step 3 时创建 |
| `step-4-group-and-entities/` *(待启动)* | 群聊 / JEV 接管（`chatCoreHost.command`）+ Unified Outbox 接管实体/话题 CRUD、`topic.branch` 与移动端缺失的归档/取消归档能力（`0110+`、`GET /hub/archived-topics`、归档 UI），经 `{agentHandlers, groupChatHandlers, topicLibraryHandlers}` + `topicArchiveHost.js` + `pluginAgentOperationService` 薄桥落地 + 离线 `#568` 点名过滤 | ⏳ 待启动 | 启动 Step 4 时创建 |
| `step-5-offline-outbox-cleanup/` *(规划中)* | `offline_outbox`（`turn.append`）经 `ChatCore /v1/chat/history` 无损合流 + 解耦 `storage.rs`/`ingest.rs` 后彻底清扫 `rust_chat_data_service` 旧 `sync.rs`/`sync_wire.rs`/`/v3/sync/*`、迁移 `archiveFence.js` 至 `modules/services/` 后移除旧 `VCPMobileSync`（含 `package.json:235`）与 Mobile 旧 `vcp_modules/{sync,sync_executor}/`（`DeleteExecutor` 迁入 `maintenance_manager.rs`，并迁出/内联 `sync_finalize.rs:126` `invalidate_sync_entity_caches`） | ⏳ 规划中 | 启动 Step 5 时创建 |

> 注：此前基于 PR `#576` 合入前旧版 VCPChat 编写的 `deep-audit-refactor-report/` 已作废清除；基于真实 `0a1e492c` 代码基线的全量摸底已沉淀至 [../guide/vchat-gap-inventory.md](../guide/vchat-gap-inventory.md)。
