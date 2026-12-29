# VCPMobile × VChat 中枢化架构重构

> 立项日期：2026-12-25 · 最近更新：2026-12-29 · 当前状态：**Step 0 ✅ · Step 1 ✅ · Step 1.5（VChat 卸载旧 `VCPMobileSync` + CDS Hub-Native Schema v5 + Mobile 2.0 从零建库 & 双仓测试大精简）✅ · Step 2（附件发后单向上传原语 + 点开按需下载 MVP-2）✅ → 下一入口：Step 3（在线单聊 + SurfaceSpec + Unified Outbox）**
>
> **文档演进原则**：本目录下文档提供**当前代码事实与推荐架构基线**，除工作区读写红线与客观代码行为外，**没有一成不变的硬性教条**。集群或单 Agent 施工时若对照生产代码发现更简洁、高效、低耦合的方案，应优先采用更优实现并同步更新文档，切忌为了迁就旧文档措辞去堆砌兼容胶水。
>
> 代码基线：`E:\VCPChat` 已合并 `origin/main` 至 `0a1e492c`（含 `Rust VCP Chat Core`），并已完成旧 `VCPMobileSync` 卸载（`25e159ab`）、CDS Hub-Native Schema v5 重塑（`ec8fa6dd`，彻底删除 `sync.rs`/`sync_wire.rs`/`/v3/sync/*` 与旧哈希/排序字段、拆分 `msg_change_seq` 正文水位）及核心测试精简（`b3c9dcc9`）；`E:\VCPMobile` 已将 SQLite 收口为 VCPMobile 2.0 单一起始基线 `0001_initial_schema.sql` 并完成测试精简（`121db4ad`）。

---

## 0. 施工铁律（每步开工必读：彻底去兼容 + 拒绝墨迹测试）

后续 Step 3–5 及所有衍生任务在动手设计与编码前，必须先内化两条硬约束（详见 [guide/decisions.md](./guide/decisions.md) `D13` / `D16` / `D17` 与 `E:\VCPMobile\AGENTS.md §5.1`）：

1. **彻底去兼容——先审视“概念本身”，打破“不知庐山真面目”惯性**：
   - **VCPMobile 2.0 永远视作全新安装**，不存在 1.x 旧库、旧配置、旧备份、旧账本、旧同步协议或未上线功能（如前端热更新）的升级迁移需求；VChat 侧旧 `VCPMobileSync` 与 CDS `/v3/sync/*` 也已彻底退场。
   - **不要只想到“删掉旧版本号分支”，先追问这个版本迭代/迁移/兼容概念本身是不是就该连根拔除**。凡是双仓内部由本工程自主掌控的 Schema、DTO、事件、状态字段与协议，直接对齐终态设计，严禁保留过渡桥、迁移表、双写兜底、旧字段 fallback 或“防止旧端不兼容”的假想包袱。
   - 唯一允许保留的兼容，仅限**客观外部边界**（如外部旧版 VCPToolBox 服务端协议、桌面历史对话正文中的旧文本标记、上游 Electron ↔ CDS 现役 `protocolVersion: 3` 握手）。
2. **先完整实施，再集中验证；测试宁缺毋滥，严禁磨磨唧唧**：
   - **禁止“写一行测一次”**：开发期先完成当前逻辑切片的全部生产代码实施，过程纠错以源码审阅 + 轻量静态检查（`cargo check --locked` / `pnpm check`）为主；全部落位后在收口阶段**集中做一次**定向验证。
   - **默认不新增测试，严控测试膨胀**：仅在涉及**核心状态机、跨端协议契约、持久化/并发一致性、安全边界或真实 Bug 回归**时才允许补写精悍毫秒级用例；普通业务、UI、胶水逻辑不得顺手补单测，严禁重型 mock 脚手架、`sleep` 等待、子进程自启与复读实现的镜像断言。
   - **随改随清 + 测试服从产品**：重构、替换或下线模块时同步删除对应旧测试与 fixture；绝不为迁就旧断言保留失效路径或兼容层。

---

## 1. 一句话定位（Agent 冷启动速览）

将 VCPMobile 与 VCPChat 从**“双主对等 + 手动三阶段快照同步（Wire 1.6）”**升级为**“VChat 权威中枢在线直连 + 离线无缝回退本地直连 VCPToolBox（Hub-First + Offline Fallback）”**；顺应 VChat 全面转向 `Rust VCP Chat Core` + `VCP Super Renderer`，让 **VCPMobile 在线态与桌面渲染器平级，成为 `Rust VCP Chat Core` 的第二个一等公民客户端**。

---

## 2. 文档分层与维护规范

本工程跨双仓、跨多阶段且与 VChat Rust 重构并行，目录按职责分为两类，避免全局知识与阶段草稿混放：

```text
plan/vcpmobile-vchat-hub-architecture/
├── README.md                          # 总入口：活态仪表盘、工作边界、双区导航
├── guide/                             # 【类别一：客观信息与长期指导（活态维护，不编流水号）】
│   ├── architecture.md                # 目标架构拓扑（VChat 根目录独立 rust_mobile_hub + 一等托管服务）、三态机、设计原则
│   ├── codebase-facts.md              # 双仓客观代码基线（含 Rust VCP Chat Core 实证接口与必避坑点）
│   ├── vchat-gap-inventory.md         # VCPChat (0a1e492c) × ToolBox × Mobile 全量差异与 P0/P1/P2 隔离摸底
│   ├── decisions.md                   # 决策账本（当前共识基线 + 按步延迟决策，随施工持续演进）
│   └── roadmap.md                     # 逐步演进路线图（Step 0 → Step 5，每步独立闭环）
└── tasks/                             # 【类别二：具体任务规划与执行暂存（按阶段建目录，完结留档）】
    ├── README.md                      # 任务台账与维护协议
    ├── phase-1a-sync-plugin-refactor/ # ✅ 已完结阶段留档（原 02 文档）
    │   └── 同步插件史山盘点与大减法重构方案.md
    └── step-1-readonly-rust-hub/      # ✅ Step 1 实施蓝图与关键设计备忘
        ├── 01-架构蓝图与源码级详规.md
        └── 02-待讨论与拍板清单.md
    └── step-2-attachments-cas/        # ✅ Step 2 附件发后上传 + 点开按需下载实施回执
        └── 01-实施回执.md
```

**三步工作闭环**：
1. **开工前先读 `guide/`**：从本页进入对应 `guide/*.md` 掌握当前客观真相与设计共识，不靠翻旧任务猜现状。
2. **干活全放 `tasks/`**：每个新阶段按需新建 `tasks/phase-<id>-<slug>/` 存放协议草案、设计文档、执行清单与验收记录。
3. **完结后回流 `guide/`**：任务验收后在 `tasks/` 留档，同时把新代码事实、新决策与调整回写 `guide/` 与本页，防止规划腐烂。

---

## 3. 工作边界与当前架构共识

| 维度 | 边界 / 当前共识 | 依据 |
| --- | --- | --- |
| **工作区与 Git 边界（硬边界）** | `E:\VCPMobile` ✅ 读写并允许按阶段本地 `git commit`；`E:\VCPChat` ✅ 全仓读写并允许按阶段本地 `git commit`（精确暂存任务路径、保留无关改动、不用 `git add .`、未经指令不 `push`）；`E:\VCPToolBox` ❌ 严格只读 | [decisions.md](./guide/decisions.md) `D1` |
| **VChat 根目录独立中枢** | 在 VChat 根目录建独立 Rust Crate（`E:\VCPChat\rust_mobile_hub\`）+ 一等托管服务（`modules/services/mobileHub/`），对标 `rust_chat_data_service`；CDS 已重塑为 Hub-Native Schema v5 并彻底删除 `sync.rs`/`sync_wire.rs`/`/v3/sync/*` 与旧 `VCPMobileSync`（`archiveFence.js` 已迁入 `modules/services/archiveFence.js`）；本地 Rust 二进制加入 `.gitignore` | [decisions.md](./guide/decisions.md) `D10` |
| **VCPMobile 2.0 零兼容与精简验证** | VCPMobile 2.0 永远视作全新应用，单一起始库 `0001_initial_schema.sql`（后续从 `0002_*` 递增），零 1.x 升级迁移包袱；开发先完整实施再集中定向验证，默认不新增冗余测试 | [decisions.md](./guide/decisions.md) `D13` / `D16` / `D17` |
| **P2 生态边界** | V工程、V桌面、`VCPHumanToolBox V2`、书签/`#seq`、Tavern 双库 UI、共笔文坊/Loom/V学术/副屏、游戏模式等留在桌面端，CDS 出口对群模式采用白名单过滤，移动端不追不稳定外来 PR | [decisions.md](./guide/decisions.md) `D8` · [vchat-gap-inventory.md](./guide/vchat-gap-inventory.md) |
| **双通道与视角解耦** | 形态 A（桌面常驻）；VChat WS 可达走中枢，不可达自然回退本地 ToolBox；在线发消息仅共享历史层与防断流通道，手机无状态上送 `SurfaceSpec` 保持独立侧端视角 | [decisions.md](./guide/decisions.md) `D2` / `D3` / `D15` |
| **复用 Mobile 核心资产** | 复用 Rust `AuroraBuffer`、`chat_window`、`chat_navigation`、SQLite/FTS5 与现有本地直连链路（下沉为 `LocalDirectBackend`），Vue 层零推倒重写 | [codebase-facts.md](./guide/codebase-facts.md) §3 |

---

## 4. 活态进度仪表盘（Step 0 → Step 5）

| 阶段 | 状态 | 摘要 | 入口 |
| --- | --- | --- | --- |
| **前期基线**（摸底 / 1A / 合入 `Rust Chat Core`） | ✅ 已完成 | 同步插件大减法、合入 `origin/main`（`0a1e492c`）、三仓全量摸底与 P2 隔离边界定调 | [vchat-gap-inventory.md](./guide/vchat-gap-inventory.md) |
| **Step 0**（移动端轻量前置增强） | ✅ 已完成 | 迁移 `0108` + 附件左上角小眼睛隐藏（`hiddenInContext`）+ 出站剥离 `[HIDDEN]` + P1 桌面协议轻量折叠（`RENDERER_SCHEMA_VERSION = 4`，0 触碰旧 `sync.rs`） | [roadmap.md §2](./guide/roadmap.md#2-step-0-验收回执已完成) |
| **Step 1 + 1.5**（只读 Rust 中枢 MVP-1 + Hub-Native Schema v5 彻底去兼容） | ✅ **已落地** | `lifecycle.js` 移除旧 `schemaVersion` 校验 + VChat 彻底卸载 `VCPMobileSync`（`archiveFence.js` 迁入 `modules/services/`）+ CDS 重塑为 Hub-Native Schema v5（彻底删除 `sync.rs`/`sync_wire.rs`/`/v3/sync/*` 与旧同步哈希/排序列，拆分 `topics.change_seq` 目录水位与 `topics.msg_change_seq` 正文水位 + WAL 读写分离 + `hub_feed.rs` 白名单/归档/侧聊过滤 + Tantivy 搜索 + 全量流）；VChat 根目录无状态网关 `rust_mobile_hub` + `modules/services/mobileHub/`；Mobile 收口为 2.0 `0001_initial_schema.sql`、`autoCacheHistory` 双策略 + 一键全量缓存、零开关双通道搜索与连续区间防空洞分页；双仓测试大精简至极速核心不变量 | [01-架构蓝图](./tasks/step-1-readonly-rust-hub/01-架构蓝图与源码级详规.md) · [02-关键设计备忘](./tasks/step-1-readonly-rust-hub/02-待讨论与拍板清单.md) |
| **Step 2**（附件发送后上传 + 按需下载 MVP-2） | ✅ **已落地·待编译体验** | `rust_mobile_hub` 流式代理 `POST /hub/attachments`（64 MiB、脱敏回执）与 `GET /hub/attachments/{id}[?thumb=...]`（`Range`/`ETag`/`304`/`416`、跳过二次压缩、`hub.attachments.v1`）；Mobile `hub/attachments.rs` 双层 Single-Flight 按需下载 + 本地 CAS 快路径 + `file_manager` 原子升级 `ready` + 卡片状态机与自动打开预览；`message_service.rs` 仅在真实发送提交后触发非阻塞后台上传原语（零暂存预上传、魔数嗅探防 `415`，离线持久化重试队列留待 Step 3 Unified Outbox） | [01-实施回执](./tasks/step-2-attachments-cas/01-实施回执.md) |
| **Step 3**（在线单聊实时流 MVP-3） | ⏳ 待启动 | 经 `chatCoreHost` 提交单聊 + `/v1/chat/view` 流式推入 `AuroraBuffer` + 回合级冻结；落地 Unified Outbox 底座（`0002_*`） | [roadmap.md §1](./guide/roadmap.md#1-六步演进总览step-0--step-5) |
| **Step 4**（群聊/JEV 与实体/归档管理 MVP-4） | ⏳ 待启动 | 接管在线群聊/JEV + 经 `{agentHandlers, groupChatHandlers, topicLibraryHandlers}` 与 `topicArchiveHost.js` 打通实体/话题 CRUD 与 `topic.branch` + 补齐 Mobile 缺失归档能力（`0003_*`、`GET /hub/archived-topics`、Unified Outbox）+ 离线 `#568` 点名过滤 | [roadmap.md §1](./guide/roadmap.md#1-六步演进总览step-0--step-5) |
| **Step 5**（离线回灌与 Mobile 旧同步拆除） | ⏳ 规划中 | `offline_outbox` 经 `ChatCore /v1/chat/history` 无损合流；彻底移除 Mobile 残余旧 `vcp_modules/{sync,sync_executor}/`、`syncSession.ts` 与表上旧哈希列（`DeleteExecutor` 迁入 `maintenance_manager.rs`；VChat 侧旧插件与 CDS `sync.rs` 已提前在 Step 1.5 清净） | [roadmap.md §1](./guide/roadmap.md#1-六步演进总览step-0--step-5) |

---

## 5. 按需阅读指引

- **要查 VCPChat（`0a1e492c`）× ToolBox × Mobile 全量差异与 P0/P1/P2 边界** → 读 [guide/vchat-gap-inventory.md](./guide/vchat-gap-inventory.md)
- **要看立刻能动手的 Step 0 → Step 5 逐步演进路线** → 读 [guide/roadmap.md](./guide/roadmap.md)
- **要了解自立独立 Rust 中枢架构、三态机与不变量** → 读 [guide/architecture.md](./guide/architecture.md)
- **要查 `ChatCore` / CDS / `VCPMobileSync` / `VCPMobile` 真实代码路径与坑点** → 读 [guide/codebase-facts.md](./guide/codebase-facts.md)
- **要核对当前设计共识（D1–D17）与按步延迟决策（D4–D5/D11）** → 读 [guide/decisions.md](./guide/decisions.md)
- **要查历史任务留档或新建当前步骤任务文档** → 进 [tasks/README.md](./tasks/README.md)

### 相关既有仓库文档
- 同步现状与 DTO 漂移实证：[docs/sync/00_总览与导航.md](../../docs/sync/00_总览与导航.md) · [docs/sync/17_DTO兼容与默认值审计.md](../../docs/sync/17_DTO兼容与默认值审计.md) · [docs/sync/18_DTO字段业务归属调查.md](../../docs/sync/18_DTO字段业务归属调查.md)
- 群聊/JEV 同步演进风险：[plan/vcpmobile-group-jev-upgrade/03-同步DTO与演进风险.md](../vcpmobile-group-jev-upgrade/03-同步DTO与演进风险.md)
- Mobile 会话与视窗投影基线：[plan/vcpmobile-conversation-projection-refactor.md](../vcpmobile-conversation-projection-refactor.md)
