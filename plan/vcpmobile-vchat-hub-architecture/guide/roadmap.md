# 全局分期路线图与双轨并行策略

> 维护属性：**活态总控路线图**（阶段完成时同步刷新状态与下一入口） · 最近核对：2026-12-25
>
> 具体每个阶段的详细设计、改造清单与验收记录沉淀在 [../tasks/](../tasks/README.md)，本文只维护全局里程碑、上下游依赖与验收门禁。

---

## 1. 范式跃迁对照

| 维度 | 旧范式（Wire 1.6 双主快照同步） | 目标范式（VChat 中枢 + 离线 ToolBox 回退） |
| --- | --- | --- |
| **权威真相源** | 桌面与手机双主，靠 `updatedAt` + Hash 字典序 LWW 仲裁 | **在线态 VChat / CDS 为唯一权威源**；手机 SQLite 为边缘投影缓存 + `offline_outbox` |
| **同步触发** | 手机手动点击同步，跑三阶段 Merkle Diff | **常驻单调 `change_seq` 游标推送**，前台/重连秒级追平 |
| **对话执行** | 手机自组装上下文直连 ToolBox，生成精简消息回推桌面 | **在线态发意图给 VChat 原生执行并实时回流**（完整原生 JSON）；**离线自动回退 ToolBox** |
| **配置维护** | 手机平行维护模型、URL/Key、群聊 JEV 等配置 | **在线态由 VChat 托管执行与只读配置视图**；本地直连配置仅作离线备援 |
| **流式渲染** | 本地 SSE → Mobile Rust `AuroraBuffer` → Vue 视窗 | **完整复用**：中枢增量帧在 Mobile Rust 层转译汇入同一 `AuroraBuffer` |

---

## 2. 分期总表（Phase 0–4）

| 阶段 | 核心交付 | 上游依赖 | 状态 | 退出门禁（Exit Criteria） | 任务目录 |
| --- | --- | --- | --- | --- | --- |
| **Phase 0** | 双仓源码只读摸底 + D1–D3 决策锁定 | 无 | ✅ 已完成 | 核心基线写入 `guide/codebase-facts.md` 与 `guide/decisions.md` | *(已沉淀入 `guide/`)* |
| **Phase 1A** | `VCPMobileSync` 方案 A 大减法（砍 Legacy / `better-sqlite3` / `chokidar`）+ 纯 CDS 模块 W1–W5 重构 + Token 脱敏 | Phase 0 | ✅ 已完成 | `test:mobile-sync` 81/81、耦合测试 26/26、CDS Rust `sync` 36/36 全绿，10 条外部契约零破坏 | [phase-1a-sync-plugin-refactor](../tasks/phase-1a-sync-plugin-refactor/同步插件史山盘点与大减法重构方案.md) |
| **Phase 1B** | **中枢数据面**：定稿中枢协议；CDS 落 `sync_change_log` + `/v4/changes`；插件挂 `/ws-hub`；Mobile 落 `HubConnectionManager` + 游标消费 + `ChatExecutionBackend` 边界 + `offline_outbox` 模型 | Phase 1A（**不等待** Rust Core） | ⏭️ **下一步** | 桌面发消息/改配置，手机无需点击秒级自动同步；切网重连按 `change_seq` 追平不跑全库 Diff | *(启动时建 `tasks/phase-1b-hub-data-plane/`)* |
| **Phase 2** | **单聊执行代理 MVP**：对接 `Rust VCP Chat Core` 单聊/流接缝 + 附件 CAS 上传/按需拉取通路 | Phase 1B + Rust Core `Agent / Topic / Stream` | ⏳ 待接入 | 在线单聊由 VChat 原生执行，消息保留完整原生 JSON，手机复用 `AuroraBuffer` 渲染；附件可秒传与缓存 | *(启动时建 `tasks/phase-2-single-chat-proxy/`)* |
| **Phase 3** | **全能力接管**：对接 `Rust VCP Chat Core` `Group Runtime`（群聊 / JEV）、在线模型与配置只读视图、断流续传（`resume_stream`） | Phase 2 + Rust Core `Group Runtime` | ⏳ 待接入 | 在线群聊/JEV 原生编排，切后台断网重连可无缝接续未完流或拉取终态 | *(启动时建 `tasks/phase-3-group-and-config/`)* |
| **Phase 4** | **双模闭环与收口**：离线 `ToolBoxFallback` → `offline_outbox` 语义回流合并、语音/插件边界对齐（D5）、评估旧 Wire 1.6 退场 | Phase 2–3 | ⏳ 规划中 | 关闭 VChat 自动回退本地 ToolBox；重开 VChat 后离线消息按语义自动回流并补全原生结构 | *(启动时建 `tasks/phase-4-offline-outbox-closure/`)* |

---

## 3. 双轨并行策略（零等待、零返工）

为与 VChat 的 `Rust VCP Chat Core` 同步演进而互不阻塞，工作分为两条清晰轨道：

### 轨道 A — 立即可做（零依赖等待，100% 长期资产）
1. **A1 · 中枢协议规范**：拍板 D7（并预留 D4/D6 字段），固化 `/ws-hub` 握手心跳、CDS `sync_change_log` 与 `/v4/changes`、4 组标准接缝的线缆信封——同时作为 `Rust VCP Chat Core` 与 `VCPMobile` 的共享蓝本。
2. **A2 · 服务端数据面（CDS + `VCPMobileSync/hub/`）**：在 `rust_chat_data_service`（本身就是 Rust Core 的 CDS 地基）落地 `sync_change_log` 与 `/v4/changes`；在 `VCPMobileSync` 复用 Phase 1A 的 `transport/auth.js` 与 `sync/cds/rpc.js` 挂出 `/ws-hub`（与 `/ws-sync` 共存）。
3. **A3 · Mobile 双模底座**：落地 `HubConnectionManager`（三态机 + 前台保活）、Changefeed 消费者、`ChatExecutionBackend` Rust trait（现有本地逻辑封装为 `LocalDirectBackend`）与 SQLite `hub_cursor` / `offline_outbox` 表，规避 [codebase-facts.md §3.2](./codebase-facts.md#32-已核实的-3-个源码级必避坑点) 全部 3 个坑点。

### 轨道 B — 随 `Rust VCP Chat Core` 就绪快速插接
- `Agent Runtime` + `Topic Runtime` + `Stream Core` 就绪 → 启动 **Phase 2**；
- `Group Runtime` 就绪 → 启动 **Phase 3**；
- 双端在线全能力稳定 → 启动 **Phase 4** 收口离线回流与旧线清理。

---

## 4. 下一阶段启动清单（Phase 1B）

进入 Phase 1B 时，在 `tasks/phase-1b-hub-data-plane/` 下依次创建工作文档并推进：

1. **中枢协议与游标同步规范**：确认 D7（及 D4/D6 推荐默认值），定义 `sync_change_log` schema、裁剪与截断兜底策略、`/v4/changes` 契约、`/ws-hub` 帧格式与错误码。
2. **Mobile 双模底座与 Outbox 设计**：定义 `HubConnectionManager` 状态机与保活参数、`hub_cursor` / `offline_outbox` SQLite 迁移、`ChatExecutionBackend` 抽象与回合级模式冻结切点。
