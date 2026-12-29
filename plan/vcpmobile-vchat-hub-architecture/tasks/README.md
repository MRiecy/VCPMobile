# 具体任务规划与执行暂存区（`tasks/`）

> 本目录存放**面向具体阶段/具体任务的规划文档、审计记录、实施方案与验收回执**。
> 全局架构、代码基线、决策账本与总路线图不放这里，统一维护在 [../guide/](../README.md#2-文档分层与维护规范agent-必读)。

---

## 1. 使用与治理规范

1. **按阶段按需建目录**：每启动一个阶段或独立大任务，新建 `tasks/phase-<id>-<slug>/`（不提前创建空占位目录）。目录内可按需放方案、协议草案与验收记录。
2. **完结即留档，文档服从真实代码**：任务验收后转为历史回执；执行中若对照源码发现更优设计，直接演进代码并同步回写文档。
3. **强制去兼容审查（D13 / D16）**：编写任何新阶段方案或执行代码前，默认 **VCPMobile 2.0 为全新应用、无任何历史版本升级包袱**。遇到版本号升级、兼容字段、迁移表或过渡桥时，**先审视该概念本身是否就该整体删除**，严禁“只删旧版本号、保留整套兼容架子”。
4. **先完整实施，再集中精简验证（D17，同步 `AGENTS.md §5.1`）**：阶段任务方案严禁列出一长串“每改一项跑一次全量测试”或大水漫灌的常规单测清单。先完成当前逻辑切片全部生产代码并用 `cargo check --locked` / `pnpm check` 静态纠错，收口时**集中做一次**定向验证；默认不新增单测（仅核心状态机、跨端协议契约、持久化/并发一致性、安全边界或真实 Bug 回归才写毫秒级精悍用例），并随改随清旧测试。
5. **知识回流（防腐烂闭环）**：任务完结后，把长期有效结果同步回写到上层活态文档：
   - 新增/重构的关键模块、端口、表结构 → 回写 [../guide/codebase-facts.md](../guide/codebase-facts.md)
   - 架构决策调整 → 回写 [../guide/decisions.md](../guide/decisions.md)
   - 阶段状态变更与下一入口 → 回写 [../guide/roadmap.md](../guide/roadmap.md)、本台账与根 [../README.md](../README.md)

---

## 2. 任务台账

| 阶段 / 任务目录 | 范围 | 状态 | 核心交付与验收 |
| --- | --- | --- | --- |
| [phase-1a-sync-plugin-refactor/](./phase-1a-sync-plugin-refactor/同步插件史山盘点与大减法重构方案.md) | `VCPMobileSync` 方案 A 大减法 + 纯 CDS 模块 W1–W5 重构 | ✅ 已完成并留档 | 拔除 `better-sqlite3` / `chokidar` / Legacy 模式并清理 `fixtures/` / `transport/` 冗余（`c999f0e7` + `fc6ccca8`） |
| Step 0（轻量前置增强，直落生产代码） | `E:\VCPMobile` 附件小眼睛隐藏（`0108` + `hiddenInContext`）+ 出站剥离 `[HIDDEN]` + P1 桌面协议轻量折叠（`RENDERER_SCHEMA_VERSION = 4`） | ✅ 已完成 | `pnpm check` + `pnpm test:run`（41/41, 287/287）+ `cargo test --locked --lib`（610/610）全绿；知识已回流至 `guide/` |
| [step-1-readonly-rust-hub/](./step-1-readonly-rust-hub/01-架构蓝图与源码级详规.md) | `lifecycle.js` 解耦 `schemaVersion` + CDS Schema v4（实体 `change_seq` 水位 + WAL 读写分离 + `hub_feed.rs` 群模式白名单/`is_archived`/`sidechat` 过滤 + Tantivy 搜索 + 全量流）+ VChat 根目录无状态 `rust_mobile_hub`（JSON 压缩 + 单连接 `zstd` `POST /hub/bulk/messages`）+ `modules/services/mobileHub/`（复用 `settings.json`）+ Mobile `0109`（含 `message_live_references`）/ `ConfigDomain::Hub`（`autoCacheHistory` 双策略开关 + 手动全量缓存）/ 零开关双通道搜索与连续区间防空洞分页闭环 | ✅ 已落地·待真机体验 | 双进程 E2E 18/18、`rust_mobile_hub` 18/18、`pnpm check`、Vue 287/287、Rust 629/629 全绿；`E:\VCPChat` 零新增测试文件 |
| [step-2-attachments-cas/](./step-2-attachments-cas/01-实施回执.md) | `rust_mobile_hub` `/hub/attachments` 流式代理（`hub.attachments.v1`）+ Mobile 按需下载与 CAS `ready` 升级 + 卡片状态机 + 发送后上传原语（离线重试队列延后至 Step 3 Unified Outbox） | ✅ 已落地·待编译体验 | `rust_mobile_hub` 21/21 + clippy 0 警告；Mobile 前端 ESLint/`vue-tsc`/`tsc` + Vitest 42/42（292/292）+ Rust `hub`/`file_manager`/`message_service` 单元测试全绿；暂未重新编译桌面二进制与 Android APK（配合 Step 1 真机验收） |
| `step-3-online-single-chat/` *(待启动)* | 经 `chatCoreHost` 提交单聊 + `/v1/chat/view` 流式推入 `AuroraBuffer` + 回合级冻结；落地 Unified Outbox 底座（`0002_*`） | ⏳ 待启动 | 启动 Step 3 时创建 |
| `step-4-group-and-entities/` *(待启动)* | 群聊 / JEV 接管（`chatCoreHost.command`）+ Unified Outbox 接管实体/话题 CRUD、`topic.branch` 与移动端缺失的归档/取消归档能力（`0003_*`、`GET /hub/archived-topics`、归档 UI），经 `{agentHandlers, groupChatHandlers, topicLibraryHandlers}` + `topicArchiveHost.js` + `pluginAgentOperationService` 薄桥落地 + 离线 `#568` 点名过滤 | ⏳ 待启动 | 启动 Step 4 时创建 |
| `step-5-offline-outbox-cleanup/` *(规划中)* | `offline_outbox`（`turn.append`）经 `ChatCore /v1/chat/history` 无损合流 + 彻底移除 Mobile 旧 `vcp_modules/{sync,sync_executor}/`、`syncSession.ts` 与旧同步哈希列（`DeleteExecutor` 迁入 `maintenance_manager.rs`，迁出/内联 `invalidate_sync_entity_caches`；VChat 侧旧 `VCPMobileSync` 与 CDS `sync.rs`/`sync_wire.rs`/`/v3/sync/*` 已在 Step 1.5 清净） | ⏳ 规划中 | 启动 Step 5 时创建 |

> 注：此前基于 PR `#576` 合入前旧版 VCPChat 编写的 `deep-audit-refactor-report/` 已作废清除；基于真实 `0a1e492c` 代码基线的全量摸底已沉淀至 [../guide/vchat-gap-inventory.md](../guide/vchat-gap-inventory.md)。
