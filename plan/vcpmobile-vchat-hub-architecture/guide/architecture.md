# 目标架构、核心不变量与 Rust Core 接缝

> 维护属性：**活态指导文档**（随架构演进持续更新，不编流水号） · 最近核对：2026-12-25
>
> 本文回答三个核心问题：**要建成什么系统、哪些不变量绝对不能破坏、以及与 VChat `Rust VCP Chat Core` 如何对接。**
> 现行代码实证见 [codebase-facts.md](./codebase-facts.md)，决策账本见 [decisions.md](./decisions.md)，分期路线见 [roadmap.md](./roadmap.md)。

---

## 1. 为什么必须换赛道（结构性天花板）

现有同步体系（Wire 1.6，`VCPMobileSync` + `CDS` + Mobile `sync_service.rs`）属于“离线双主对等 + 手动三阶段快照 Diff”，存在三个无法靠打补丁根治的根本矛盾：

1. **三端投影与哈希契约永久漂移**：VChat 每次新增字段（如群组 `modeSettings`、自然随机标签、历史窗口、邀请词前缀、消息/附件扩展 JSON），都需要四处对齐（JS 插件 / CDS Rust / Mobile `sync_dto.rs` `deny_unknown_fields` / SQLite schema）。实证见 [17_DTO兼容与默认值审计.md](../../../docs/sync/17_DTO兼容与默认值审计.md)、[18_DTO字段业务归属调查.md](../../../docs/sync/18_DTO字段业务归属调查.md) 与 [03-同步DTO与演进风险.md](../../vcpmobile-group-jev-upgrade/03-同步DTO与演进风险.md)。
2. **手机端被迫平行维护滞后的第二套后端**：Mobile 为了发消息必须平行维护模型配置、上下文组装与群聊 JEV 决策，生成的消息仅含精简字段，回推桌面天然丢失桌面原生 JSON。
3. **无事件流的快照协议注定依赖手动触发**：三阶段 Merkle Diff 适合偶发大对齐，无法提供秒级多端联动，且附件二进制长期隔离在本机 CAS。

**架构转型目标**：升级为 **VChat 权威中枢在线直连 + 离线本地直连 VCPToolBox 自动回退（Hub-First + Offline Fallback）**，并与 VChat 的 `Rust VCP Chat Core` 重构合流。

---

## 2. 统一目标架构拓扑

VCPChat 正将全部聊天业务下沉至 `Rust VCP Chat Core`，Electron / JS 退居纯渲染层 `VCP Super Renderer`。在此架构下，**VCPMobile 在线态与桌面渲染器平级，共同作为 `Rust VCP Chat Core` 的一等公民客户端**；VChat 未启动或断连时，手机自然回退本地直连 `VCPToolBox`：

```text
                             VCPToolBox
                            ↕          ↕
                  HTTP/SSE/WS          HTTP/SSE/WS (仅离线/未连 VChat 时直连)
                            ↕          └──────────────────────────────────┐
┌──────────────────────────────────────────────────────────┐              │
│               VChat · Rust VCP Chat Core                 │              │
│                                                          │              │
│  ┌────────────────┐  ┌────────────────┐                  │              │
│  │ Agent Runtime  │  │ Group Runtime  │                  │              │
│  │ Agent 配置     │  │ 群聊调度       │                  │              │
│  │ 上下文构建     │  │ 发言顺序 / JEV │                  │              │
│  │ 请求参数       │  │ 多 Agent 协作  │                  │              │
│  └────────────────┘  └────────────────┘                  │              │
│                                                          │              │
│  ┌────────────────┐  ┌────────────────┐                  │              │
│  │ Stream Core    │  │ Topic Runtime  │                  │              │
│  │ POST / SSE     │  │ 话题生命周期   │                  │              │
│  │ 工具协议       │  │ 消息队列       │                  │              │
│  │ 中断与接力     │  │ 回复事务/压缩  │                  │              │
│  └────────────────┘  └────────────────┘                  │              │
│                                                          │              │
│  ┌────────────────────────────────────────────────────┐  │              │
│  │                   CDS (权威存储)                   │  │              │
│  │   历史 · 索引 · 搜索 · 持久化 · 恢复 · change_seq  │  │              │
│  └────────────────────────────────────────────────────┘  │              │
│                                                          │              │
│  ┌─────────────────────────┐  ┌───────────────────────┐  │              │
│  │ View Projection /       │  │ Mobile Hub Adapter    │  │              │
│  │ Render Queue            │  │ (/ws-hub + HTTP CAS)  │  │              │
│  └────────────┬────────────┘  └───────────┬───────────┘  │              │
└───────────────┼───────────────────────────┼──────────────┘              │
       ↑        ↓                  ↑        ↓                             │
    用户意图  渲染指令      WSS 实时流/游标  HTTPS 附件/追平                │
       ↑        ↓                  ↑        ↓                             │
┌────────────────────┐    ┌──────────────────────────────────────────┐    │
│   Electron / JS    │    │          VCPMobile Rust 核心层           │    │
│ VCP Super Renderer │    │                                          │    │
│ (Markdown / KaTeX /│    │   ┌──────────────────────────────────┐   │    │
│  HTML岛 / 动画 /   │    │   │   HubConnection & Mode FSM       │   │    │
│  窗口与交互)       │    │   │ HubOnline ⇄ Reconciling ⇄ ToolBox│   │    │
└────────────────────┘    │   └───────────────┬───────────────┬──┘   │    │
                          │         在线代理  │               │ 离线回退 │ │
                          │                   ▼               ▼      │    │
                          │        ┌─────────────────┐ ┌────────────┐│    │
                          │        │ VChatHubBackend │ │LocalDirect ├┼────┘
                          │        │  (意图/流转译)  │ │(vcp_client)││
                          │        └────────┬────────┘ └─────┬──────┘│
                          │                 └───────┬────────┘       │
                          │                         ▼                │
                          │     统一 StreamEvent → AuroraBuffer      │
                          │            → chat_window 视窗修补        │
                          │                         │                │
                          │                         ▼                │
                          │   SQLite (边缘镜像缓存 + offline_outbox) │
                          └─────────────────────────┬────────────────┘
                                                    │ Tauri IPC / Channel
                                                    ▼
                                       Vue 3 渲染层（复用现有组件树）
```

> **过渡期形态**：在 `Rust VCP Chat Core` 尚未接管网络入口前，`Mobile Hub Adapter` 先以 `VCPMobileSync/hub/` 挂载在现有分布式服务（HTTP `5974` / WS `5975` `/ws-hub`）上直连 CDS 落地数据面；协议一次成型，后续无缝切换宿主。

---

## 3. 双模状态机与 6 条不可违背不变量

### 3.1 运行状态机（Mode FSM）

手机同时独立持有 **VChat 中枢连接** 与 **VCPToolBox 直连通道**（D3），系统仅维护三个显式状态，严禁隐式混写：

| 状态 | 触发条件 | 对话执行后端 | 写操作去向 | UI 指示（2px 语义点） |
| --- | --- | --- | --- | --- |
| **`HubOnline`** | `/ws-hub` 在线且游标已追平 | **`VChatHubBackend`**：发意图给 VChat 原生执行并实时收流 | 语义指令发往中枢，中枢落盘后经 Changefeed 回推投影缓存 | 绿点（中枢在线） |
| **`HubReconciling`** | WS 刚建连或断网重连，正在回流与追平 | 沿用回合级冻结规则；追平完成即转 `HubOnline` | 先顺序冲刷 `offline_outbox` 至中枢，再按 `last_applied_seq` 拉取增量 | 黄点（同步中） |
| **`ToolBoxFallback`** | VChat WS 未连接或未启动 | **`LocalDirectBackend`**：自然回退本地直连 `VCPToolBox`（未配本地端点时常规提示，缓存照常可读） | 写入本地 SQLite 并记入 `offline_outbox`，重连后自动同步收敛 | 灰点（ToolBox 独立） |

### 3.2 六条架构不变量

1. **Turn-Level Freeze（回合级模式冻结）**：任意单聊 Turn 或群聊 Session 在发起瞬间冻结执行后端。离线发到一半 VChat 恢复，当回合继续在本地跑完并写入 Outbox，绝不在半句流中间切换后端；在线发到一半断网，不自动改走本地重生成，保留 `requestId`/`streamId` 待重连续流或拉取终态（或由用户显式取消/本地重试）。
2. **Intent-over-DTO（以语义意图替代整对象覆写）**：在线态下手机从不把裁剪后的 DTO 反向覆盖桌面数据；所有修改发送语义指令（`send` / `edit(content)` / `delete` / `regenerate`），离线编辑在 `offline_outbox` 中同样记录语义补丁，从根源终结桌面原生 JSON 丢失。
3. **Monotonic `change_seq` Cursor（单调游标兜底移动弱网）**：移动切网、Doze 与后台挂起必断 WS，绝不依赖“仅实时广播”。CDS 在同一 SQLite 事务内递增写入单调 `change_seq`；WS 推送携带 `seq`，断线重连统一拉取 `(last_applied_seq, latest_seq]`，仅当日志窗口截断（`truncated = true`）或冷启动空库时回退快照校准。
4. **Idempotent Client Identity（客户端 ID 幂等透传）**：手机发送意图必须携带 `client_msg_id`（用户消息 ID）与 `client_req_id`。中枢原样保留用户消息 ID，Changefeed 回推按 `(topicKey, msgId)` 幂等合并防止重复气泡；助手权威 `messageId` 由中枢回执绑定。
5. **Rust-Layer Stream Translation（流式转译严格留在 Mobile Rust 层）**：中枢增量帧必须在 Mobile Rust 层转译并喂入现有 `AuroraBuffer`（33ms 增量 AST 预渲染）与 `chat_window` 修补，严禁绕过 Rust 预渲染直接推裸文本给 Vue。
6. **Dual-Channel Independence（双通道天然解耦）**：VChat 中枢与 VCPToolBox 通道完全独立；遵循 UI 美学宪法，切网/离线不弹侵入式模态框，也不强绑本地 ToolBox 配置才能使用在线中枢。

---

## 4. 为 `Rust VCP Chat Core` 预留的 4 组标准接缝

以下 4 组接缝必须保持**传输中立**（不绑定 Electron IPC 或 Node Express 内部对象），既是 `Rust VCP Chat Core` 的设计约束，也是中枢协议（Phase 1B）的建模基准：

| 接缝 | 核心能力与最小契约 | 解决的问题 |
| --- | --- | --- |
| **1. CDS 变更游标（Changefeed）** | 每次 Owner / Topic / Message / Avatar 提交同事务分配单调 `change_seq`；提供 `pull_changes(since_seq, limit) -> { latest_seq, truncated, events[] }` 与实时变更流 | 消灭三阶段全量 Merkle Diff 与手动点击同步；支持弱网无损追平 |
| **2. 统一对话意图（Chat Intents）** | 单聊/通用：`send_message(scope, client_msg_id, client_req_id, content, attachments)`、`stop_generation(scope, stream_id?)`、`edit_message`、`delete_message`、`regenerate`；群聊：`invite_speaker`、`jev_control(start\|continue\|enqueue\|stop)`（排除桌面专属 `game` 模式） | 桌面原生执行、完整保留原生 JSON；透传 `client_msg_id` 防重；后台入场不抢占桌面 UI 焦点 |
| **3. 统一流式订阅与续传（Stream Tap & Resume）** | `subscribe_active_streams(scope?)`、`resume_stream(stream_id, from_seq)`；标准化帧类型：`stream_started` / `thinking` / `text_delta` / `reasoning_delta` / `tool_event` / `terminal_message` / `error` / `cancelled` | 桌面投喂 `View Projection`，手机经中枢投喂 `AuroraBuffer`；支持切后台断流续接 |
| **4. 附件 CAS 与只读元数据视图** | 附件按 SHA-256 提供 `exists / upload / fetch(thumb \| original)`；暴露模型目录、收藏/热门与白名单只读配置快照（不含桌面本地敏感路径） | 闭环跨端多模态附件，消除手机端在线重复配置 |

---

## 5. `VCPMobileSync` Node 插件的长期演进定位

| 时期 | 插件角色定位 | 代码与职责形态 |
| --- | --- | --- |
| **Phase 1A（现行）** | 纯 CDS Wire 1.6 同步网关 | 32 个 JS 文件 / 7,120 行，零原生数据库依赖，负责 Wire 1.6 控制面与物理配置/头像落盘 |
| **Phase 1B–3（过渡期）** | 双通道薄网关（`/ws-sync` + `/ws-hub`） | 新增独立 `hub/` 目录承载 `/ws-hub` 实时中枢，复用 `transport/auth.js` 与 `sync/cds/rpc.js`；旧 `/ws-sync` 退居冷启动/截断兜底 |
| **终态（Rust Core 成熟后）** | 极薄网络鉴权入口或由 Rust Core 直接托管 | 全部同步、执行与流式逻辑收归 `Rust VCP Chat Core`，Node 侧不再持有复杂同步逻辑 |
