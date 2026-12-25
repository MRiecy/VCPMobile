# VCPMobile × VChat 中枢化架构重构

> 立项日期：2026-12-25 · 当前状态：**Phase 0 ✅ · Phase 1A ✅ → 下一入口：Phase 1B（中枢数据面与游标同步）**
>
> 代码基线：VCPMobile `26e65410`；VCPChat `c999f0e7`（`VCPMobileSync` 已完成纯 CDS 大减法与 W1–W5 重构，`test:mobile-sync` 81/81、耦合 26/26、CDS Rust `sync` 36/36 全绿）。

---

## 1. 一句话定位（Agent 冷启动速览）

将 VCPMobile 与 VCPChat 从**“双主对等 + 手动三阶段快照同步（Wire 1.6）”**升级为**“VChat 权威中枢在线直连 + 离线无缝回退本地直连 VCPToolBox（Hub-First + Offline Fallback）”**；顺应 VChat 全面转向 `Rust VCP Chat Core` + `VCP Super Renderer`，让 **VCPMobile 在线态与桌面渲染器平级，成为 `Rust VCP Chat Core` 的第二个一等公民客户端**。

---

## 2. 文档分层与维护规范（Agent 必读）

本工程跨双仓、跨多阶段且与 VChat Rust 重构并行，**禁止再用扁平的 `00/01/02/03` 流水号混放全局知识与临时任务**。目录严格分为两类：

```text
plan/vcpmobile-vchat-hub-architecture/
├── README.md                          # 总入口：活态仪表盘、硬约束红线、双区导航
├── guide/                             # 【类别一：客观信息与长期指导（活态维护，不编流水号）】
│   ├── architecture.md                # 目标架构拓扑、三态机、6 条不变量、Rust Core 4 组接缝
│   ├── codebase-facts.md              # 双仓客观代码基线、可复用积木、3 个必避坑点、旧 JS 只读参考
│   ├── decisions.md                   # 决策账本（D1–D7 锁定/待定）与 Magi 裁决原则
│   └── roadmap.md                     # 全局分期路线图（Phase 0–4、轨道 A/B 并行策略、退出门禁）
└── tasks/                             # 【类别二：具体任务规划与执行暂存（按阶段建目录，完结留档）】
    ├── README.md                      # 任务台账与维护协议
    └── phase-1a-sync-plugin-refactor/ # ✅ 已完结阶段留档（原 02 文档）
        └── 同步插件史山盘点与大减法重构方案.md
```

**三步工作闭环**：
1. **开工前先读 `guide/`**：从本页进入对应 `guide/*.md` 掌握当前客观真相与红线，不靠翻旧任务猜现状。
2. **干活全放 `tasks/`**：每个新阶段按需新建 `tasks/phase-<id>-<slug>/` 存放协议草案、设计文档、执行清单与验收记录。
3. **完结后回流 `guide/`**：任务验收后在 `tasks/` 冻结留档，同时把新代码事实、新决策、新进度回写 `guide/` 与本页，防止规划腐烂。

---

## 3. 硬约束红线（Hard Guardrails）

| 红线 | 规则 | 依据 |
| --- | --- | --- |
| **工作区读写与提交权限** | `E:\VCPMobile` ✅ 读写并允许按阶段本地 `git commit`；`E:\VCPChat` ✅ 全仓读写并允许按阶段本地 `git commit`（均须精确暂存任务路径、保留无关改动、严禁 `git add .`、未经明确指令不得 `push`）；`E:\VCPToolBox` ❌ 严格只读 | [decisions.md](./guide/decisions.md) `D1` |
| **禁改旧 JS 聊天链** | 严禁向旧版 Electron JS 聊天执行代码（`chatHandlers.js` / `groupChatHandlers.js` / `groupchat.js` / `topicAdmissionSingleChat.js`）写一次性桥接补丁 | [decisions.md](./guide/decisions.md) `D2` |
| **双通道天然独立** | 形态 A（桌面常驻）；VChat WS 可达走中枢，不可达自然回退本地 ToolBox，重连自动同步收敛 | [decisions.md](./guide/decisions.md) `D2` / `D3` |
| **插件 10 条兼容红线** | 保护 `sync/archiveFence.js`、`dto/topic.dto.js`、`config/defaults.js`、`fixtures/*.json` 与 Wire 1.6 纯 CDS 契约；严禁触碰用户本机 `config.env` | [Phase 1A 方案](./tasks/phase-1a-sync-plugin-refactor/同步插件史山盘点与大减法重构方案.md) §4 |
| **保护 Mobile 核心资产** | 复用 Rust `AuroraBuffer`、`chat_window`、`chat_navigation`、SQLite/FTS 与现有本地直连链路（下沉为 `LocalDirectBackend`），Vue 层零推倒重写 | [codebase-facts.md](./guide/codebase-facts.md) §3 |

---

## 4. 活态进度仪表盘

| 阶段 | 状态 | 摘要 | 入口 |
| --- | --- | --- | --- |
| **Phase 0**（摸底与立宪） | ✅ 已完成 | 双仓源码只读审计 + D1–D3 锁定，事实已沉淀入 `guide/` | [codebase-facts.md](./guide/codebase-facts.md) |
| **Phase 1A**（同步插件大减法） | ✅ 已完成 | 砍 Legacy / `better-sqlite3` / `chokidar`，纯 CDS 重构全绿留档 | [tasks/phase-1a](./tasks/phase-1a-sync-plugin-refactor/同步插件史山盘点与大减法重构方案.md) |
| **Phase 1B**（中枢数据面） | ⏭️ **下一步** | 拍板 D7，落中枢协议规范 + CDS `sync_change_log` + `/ws-hub` + Mobile 双模底座（不等待 Rust Core） | [roadmap.md §4](./guide/roadmap.md#4-下一阶段启动清单phase-1b) |
| **Phase 2**（单聊执行代理） | ⏳ 待 Rust Core | 随 `Agent/Topic/Stream Core` 就绪接入单聊代理与附件 CAS | [roadmap.md §2](./guide/roadmap.md#2-分期总表phase-04) |
| **Phase 3**（群聊与配置接管） | ⏳ 待 Rust Core | 随 `Group Runtime` 就绪接入群聊/JEV、在线配置与断流续传 | [roadmap.md §2](./guide/roadmap.md#2-分期总表phase-04) |
| **Phase 4**（离线闭环与收口） | ⏳ 规划中 | 离线 Outbox 自动回流合并、D5 边界对齐、旧 Wire 1.6 评估退场 | [roadmap.md §2](./guide/roadmap.md#2-分期总表phase-04) |

---

## 5. 按需阅读指引

- **要了解目标架构、状态机、6 条不变量或给 `Rust VCP Chat Core` 预留的 4 组接缝** → 读 [guide/architecture.md](./guide/architecture.md)
- **要查 CDS / `VCPMobileSync` / `VCPMobile` 真实代码路径、可复用积木或 3 个源码坑点** → 读 [guide/codebase-facts.md](./guide/codebase-facts.md)
- **要核对已锁定决策（D1–D3）与待拍板项（D4–D7）** → 读 [guide/decisions.md](./guide/decisions.md)
- **要看全局 Phase 0–4 分期、轨道 A/B 并行节奏与下一阶段启动清单** → 读 [guide/roadmap.md](./guide/roadmap.md)
- **要查具体任务方案/历史验收记录，或新建新阶段任务文档** → 进 [tasks/README.md](./tasks/README.md)

### 相关既有仓库文档
- 同步现状与 DTO 漂移实证：[docs/sync/00_总览与导航.md](../../docs/sync/00_总览与导航.md) · [docs/sync/17_DTO兼容与默认值审计.md](../../docs/sync/17_DTO兼容与默认值审计.md) · [docs/sync/18_DTO字段业务归属调查.md](../../docs/sync/18_DTO字段业务归属调查.md)
- 群聊/JEV 同步演进风险：[plan/vcpmobile-group-jev-upgrade/03-同步DTO与演进风险.md](../vcpmobile-group-jev-upgrade/03-同步DTO与演进风险.md)
- Mobile 会话与视窗投影基线：[plan/vcpmobile-conversation-projection-refactor.md](../vcpmobile-conversation-projection-refactor.md)
