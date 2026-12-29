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
| [step-1-readonly-rust-hub/](./step-1-readonly-rust-hub/01-架构蓝图与源码级详规.md) | Step 1 + 1.5：`lifecycle.js` 解耦 `schemaVersion` + 卸载旧 `VCPMobileSync` + CDS Hub-Native Schema v5（彻底删除 `sync.rs`/`sync_wire.rs`/`/v3/sync/*` 与旧哈希/排序列，拆分 `topics.change_seq` 目录水位与 `topics.msg_change_seq` 正文水位 + WAL 读写分离 + `hub_feed.rs` 白名单/`is_archived`/`sidechat` 过滤 + Tantivy 搜索 + 全量流）+ VChat 根目录无状态 `rust_mobile_hub` + `modules/services/mobileHub/` + Mobile 2.0 `0001_initial_schema.sql` / `ConfigDomain::Hub` / 零开关双通道搜索与防空洞分页 + 双仓测试大精简与 1.x 全仓去兼容（`b1cd18d0`） | ✅ 已完成 | Step 1.5（`25e159ab` + `ec8fa6dd` + `b3c9dcc9`）与 Mobile 2.0 清扫（`121db4ad` + `b1cd18d0`）已提交；`E:\VCPChat` 已同步合并上游 `origin/main` 至 `9df86f6e`（`6cdbda79`） |
| [step-2-attachments-cas/](./step-2-attachments-cas/01-实施回执.md) | `rust_mobile_hub` `/hub/attachments` 流式代理（`hub.attachments.v1`）+ Mobile 按需下载与 CAS `ready` 升级 + 卡片状态机 + 发送后上传原语（离线重试队列延后至 Step 3 Unified Outbox） | ✅ 已落地·待编译体验 | 核心静态检查与精简核心单测全绿；待与 Step 1.5 一并重编桌面 `vcp_chat_data_service.exe`/`vcp_mobile_hub.exe` 与 Android Debug APK 做真机闭环体验 |
| [step-3-online-single-chat/](./step-3-online-single-chat/README.md) | 手机上下文注入去硬编码重构（对齐桌面官方预设）+ 桌面 Tavern 补齐前置选项 + 经 CDS 回环与 `SurfaceSpec`（整份 `injectionRules`）提交单聊 + `/v1/chat/view` 流式推入 `AuroraBuffer`（含 `#595` 回执防抖与 `#588` 孤儿对账）+ Unified Outbox 底座（合入 `0001_initial_schema.sql`） | ✅ 已落地·待编译体验 | 双仓代码已落位并通过独立只读验证（CDS 16/16、Gateway 13/13、Mobile `pnpm check` + Rust 29/29 + Vitest 全绿） |
| [step-4-group-and-entities/](./step-4-group-and-entities/README.md) | 在线群聊/JEV 回环直连 CDS + 复用既有 `stdin`/`stdout` 管道直调主进程句柄打通实体/话题 CRUD、`topic.branch`、头像与归档（含桌面窗口实时刷新，零额外内部 HTTP 服务）+ 修复 CDS 冷启动归档盲区 + 统一 `groups` 删除 `group_local_settings` + 手机归档 UI（合入 `0001_initial_schema.sql`）+ 离线 `#568` 点名过滤 + D5 语音收口 | ✅ 已落地·待编译体验 | 已与 Step 3 一并落地并通过独立交叉核验；待 Step 5 收口或随时编译体验 |
| [step-5-offline-replay-and-cleanup/](./step-5-offline-replay-and-cleanup/README.md) | Step 5A `offline_outbox` `turn.append` 动态物化离线回灌（`ChatCore` 空闲锁 + 附件 422 自愈 + 幂等去重 + D4-A 尾追合流 + 失败消息原样全量回灌）+ 3 处离线漏网修复 + 撤掉 `hub.enabled` 改为默认 Hub 架构与互斥 `hub.standaloneMode`；Step 5B 先抽离 5 个 Rust 公共函数与 2 处 Vue 隐藏依赖、将 `db_write_queue.rs` 的 `rusqlite` 多行 Chunked `INSERT` Turbo 引擎移植进 `hub/bulk.rs`、复用右侧边栏入口换装轻量 `HubSyncCenterView.vue`，再彻底删除 Mobile `sync/**`、`db_write_queue.rs`、`syncSession.ts`、`SyncConfig` 与 6 个旧哈希列；Step 5C 清扫 VChat 6 处残余死代码与失效 `mobile_sync.yml` | ✅ 已落地·待编译体验 | 双仓全量静态检查与定向核心测试全绿（CDS 14/14、Gateway 14/14、VChat Node 38/38、Mobile Rust 25/25、Vitest 33/33、零 Wire 1.6 残留） |

> 注：此前基于 PR `#576` 合入前旧版 VCPChat 编写的 `deep-audit-refactor-report/` 已作废清除；基于最新 `9df86f6e`（`6cdbda79`）代码基线的全量摸底已沉淀至 [../guide/vchat-gap-inventory.md](../guide/vchat-gap-inventory.md)。
