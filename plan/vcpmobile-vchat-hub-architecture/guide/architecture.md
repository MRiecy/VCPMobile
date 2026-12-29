# 目标架构、核心设计原则与独立 Rust 中枢边界

> 维护属性：**活态指导文档**（随架构演进持续更新，不编流水号） · 最近核对：2026-12-29
>
> 本文回答三个核心问题：**基于已落地的 `Rust VCP Chat Core`（PR `#576`）要建成什么系统、核心设计原则是什么、以及 VChat 根目录独立 Rust 中枢（`rust_mobile_hub`）如何以最小耦合与 VChat 协作。**
> 现行代码实证见 [codebase-facts.md](./codebase-facts.md)，三仓全量差异与隔离摸底见 [vchat-gap-inventory.md](./vchat-gap-inventory.md)，决策账本见 [decisions.md](./decisions.md)，逐步演进路线见 [roadmap.md](./roadmap.md)。

---

## 1. 为什么必须换赛道（结构性天花板）

现有同步体系（Wire 1.6，`VCPMobileSync` + `CDS` + Mobile `sync_service.rs`）属于“离线双主对等 + 手动三阶段快照 Diff”，存在三个无法靠打补丁根治的根本矛盾：

1. **三端投影与哈希契约永久漂移**：VChat 每次新增字段（如群组 `modeSettings`、自然随机标签、历史窗口、邀请词前缀、消息/附件扩展 JSON），都需要四处对齐（JS 插件 / CDS Rust / Mobile `sync_dto.rs` `deny_unknown_fields` / SQLite schema）。实证见 [17_DTO兼容与默认值审计.md](../../../docs/sync/17_DTO兼容与默认值审计.md)、[18_DTO字段业务归属调查.md](../../../docs/sync/18_DTO字段业务归属调查.md) 与 [03-同步DTO与演进风险.md](../../vcpmobile-group-jev-upgrade/03-同步DTO与演进风险.md)。
2. **手机端被迫平行维护滞后的第二套后端**：Mobile 为了发消息必须平行维护模型配置、上下文组装与群聊 JEV 决策，生成的消息仅含精简字段，回推桌面天然丢失桌面原生 JSON。
3. **无事件流的快照协议注定依赖手动触发**：三阶段 Merkle Diff 适合偶发大对齐，无法提供秒级多端联动，且附件二进制长期隔离在本机 CAS。

**架构转型目标**：升级为 **VChat 权威中枢在线直连 + 离线本地直连 VCPToolBox 自动回退（Hub-First + Offline Fallback）**，并与 VChat 的 `Rust VCP Chat Core` 重构合流。

---

## 2. 统一目标架构拓扑（基于已落地的 `Rust VCP Chat Core` + D10 独立 Rust 中枢）

`E:\VCPChat`（已合并至 `9df86f6e` / 本地 `6cdbda79`）已完成 PR `#576` `Rust VCP Chat Core` 及 `main.js`/`renderer.js`/`messageRenderer.js` 管线拆解，在 `rust_chat_data_service/src/core/` 落地完整 `Rust VCP Chat Core`（单聊/群聊事务、请求体组装、`/v1/chat/view`、`/v1/chat/attachments`、`/v1/chat/history`），且 `chat_data.sqlite3` 已完整索引 `owners`/`avatars`/`topics`/`messages`（含原始 `metadata_json` 与 `idx_messages_topic_ordinal`）并自带 `notify` 监听与 Tantivy 搜索。因此桌面端采用 **单一事实源（复用唯一 `chat_data.sqlite3`：实体表内置单调 `change_seq` 水位列 + WAL 读写连接分离 + `topics` 预聚合 + 独立 `src/hub_feed.rs` 目录级增量）+ VChat 根目录无状态网关（`E:\VCPChat\rust_mobile_hub\`）+ 一等托管服务（`modules/services/mobileHub/`，`main.js` 仅 ~15 行挂载并接入 `runCleanupSteps`）**，零重复数据库、零变更日志表、零重复文件监听：

```text
                             VCPToolBox
                            ↕          ↕
                  HTTP/SSE/WS          HTTP/SSE/WS (仅离线/未连 VChat 时直连)
                            ↕          └──────────────────────────────────┐
┌──────────────────────────────────────────────────────────┐              │
│     VCPChat · vcp_chat_data_service (ChatCore + CDS)     │              │
│   127.0.0.1:<动态端口> · 唯一 chat_data.sqlite3 + Tantivy│              │
│  · /v1/chat/{submit,stop,history,view,host,attachments}  │              │
│  · /v1/hub/{info,bootstrap,changes,messages,events}      │              │
│  · /v1/search/{messages,memories}                        │              │
└─────────────┬────────────────────────────┬───────────────┘              │
              │ (Electron IPC/SSE)         │ (回环只读 hub_feed/view + CAS)
              ▼                            ▼                              │
┌──────────────────────────┐  ┌──────────────────────────────────────┐    │
│   Electron 主进程 + UI   │  │ VChat 根目录无状态 Rust 网关         │    │
│  · chatCoreHost (watch   │◄─┤ (E:\VCPChat\rust_mobile_hub\)        │    │
│    Topic/materials/JEV)  │  │  · 0 SQLite / 0 notify / 0 重复索引  │    │
│  · pluginAgentOpService  │  │  · 单端口对外 HTTP + /ws-hub + 鉴权  │    │
│  · modules/services/     │  │  · 桌面黑箱投影 (D12/D6) + CAS 代理  │    │
│    mobileHub/ 托管层     │  └──────────────────┬───────────────────┘    │
│    (进程托管+写命令转发) │                     │ WSS 实时流/游标        │
└──────────────────────────┘                     │ HTTPS 分页/CAS/搜索    │
                                                 ▼                        │
                          ┌──────────────────────────────────────────┐    │
                          │          VCPMobile Rust 核心层           │    │
                          │   ┌──────────────────────────────────┐   │    │
                          │   │   HubConnection & Mode FSM       │   │    │
                          │   │ HubOnline ⇄ Reconciling ⇄ ToolBox│   │    │
                          │   └───────────────┬───────────────┬──┘   │    │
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
                          │   SQLite (边缘投影缓存 + offline_outbox) │
                          └─────────────────────────┬────────────────┘
                                                    │ Tauri IPC / Channel
                                                    ▼
                                       Vue 3 渲染层（复用现有组件树）
```

> **为什么执行命令必须经主进程 `modules/services/mobileHub/` 走 `chatCoreHost.command(...)`，而不是裸连 `ChatCore` 端口或挂进分布式插件？**
> 1. 经源码实核（[chatCoreHost.js](file:///E:/VCPChat/modules/services/chatCoreHost.js#L160-L162)），`submit`/`resume` 经 `chatCoreHost.command` 时会自动调用 `runtime.watchTopic(topicId)` 推送 V工程 `projectHome`、6 类 `materials`（图片帧/文档提取/实时引用/工作区/Canvas/净化）及 JEV 群聊裁决，从而把全部 P2 桌面生态能力无损留在桌面执行，移动端 0 跟随；
> 2. 经源码实核（[main.js:404-431](file:///E:/VCPChat/main.js#L404-L431)、[VCPDistributedServer.js:169-181](file:///E:/VCPChat/VCPDistributedServer/VCPDistributedServer.js#L169-L181)），`VCPDistributedServer` 并未接收 `chatCoreHost` 且强依赖 VCPLog 启动链路；将 `mobileHub` 作为 `modules/services/` 一等服务在 `main.js` 同级挂载并纳入 `runCleanupSteps` 退出链，既不依赖分布式服务器，也能在 Step 3+ 原地直连 `chatCoreHost`。

---

## 3. 双模状态机与核心设计原则

### 3.1 运行状态机（Mode FSM）

手机同时独立持有 **VChat 中枢连接** 与 **VCPToolBox 直连通道**（D3），系统通过三个显式状态清晰区分执行路径：

| 状态 | 触发条件 | 对话执行后端（桶 A） | 常规增删改去向（桶 B：Unified Outbox） | UI 指示（6px 语义圆点） |
| --- | --- | --- | --- | --- |
| **`HubOnline`** | `/ws-hub` 在线且游标已追平 | **`VChatHubBackend`**：发 `submit`/`stop` 前先 `flush_scope(topic)` 屏障，由桌面原生执行并实时收流 | 统一本地落库 + 入 `outbox`（在线 `<10ms` 自动冲刷至桌面语义端点） | 绿点（中枢在线） |
| **`HubReconciling`** | WS 刚建连或断网重连，正在回流与追平 | 沿用回合级冻结规则；同话题待该 `scope_key` Outbox 冲刷完即放行在线提交 | 继续入 `outbox`，按 `seq` 严格 FIFO 冲刷后追平 `change_seq` 转 `HubOnline` | 黄点（同步中） |
| **`ToolBoxFallback`** | VChat WS 未连接或未启动 | **`LocalDirectBackend`**：自然回退本地直连 `VCPToolBox`，聊完一轮将 `turn.append` 入 `outbox` | 统一本地落库 + 入 `outbox`，重连后自动冲刷收敛 | 灰点（ToolBox 独立） |

### 3.2 六条核心设计原则

1. **Turn-Level Freeze（回合级模式冻结）**：任意单聊 Turn 或群聊 Session 在发起瞬间冻结执行后端。离线发到一半 VChat 恢复，当回合继续在本地跑完并写入 Outbox，绝不在半句流中间切换后端；在线发到一半断网，不自动改走本地重生成，保留 `requestId`/`streamId` 待重连续流或拉取终态（或由用户显式取消/本地重试）。
2. **Intent-over-DTO（以语义意图替代整对象覆写）**：在线态下手机从不把裁剪后的 DTO 反向覆盖桌面数据；所有修改发送语义指令（`send` / `edit(content)` / `delete` / `regenerate`），离线编辑在 `offline_outbox` 中同样记录语义补丁，从根源终结桌面原生 JSON 丢失。
3. **Monotonic `change_seq` Watermark（实体表内置单调水位列 + 目录级增量）**：移动切网、Doze 与后台挂起必断 WS，绝不依赖“仅实时广播”。CDS 在唯一 `chat_data.sqlite3` 写入事务内顺手给变动实体写单调 `change_seq`（零独立日志表、零剪枝碎片、无 5 万条截断断崖），经回环 SSE 唤醒 `rust_mobile_hub`；WS 推送仅携带轻量 `seq_advance` 信号，断线重连经 `GET /hub/changes` 拉取目录级增量（未打开话题 0 字节正文流量），仅当前打开话题按 `since_seq`/`after_ordinal` 按需拉消息增量。
4. **Idempotent Client Identity（客户端 ID 幂等透传）**：手机发送意图必须携带 `client_msg_id`（用户消息 ID）与 `client_req_id`。中枢原样保留用户消息 ID，Changefeed 回推按 `(topicKey, msgId)` 幂等合并防止重复气泡；助手权威 `messageId` 由中枢回执绑定。
5. **Rust-Layer Stream Translation（流式转译严格留在 Mobile Rust 层）**：中枢增量帧必须在 Mobile Rust 层转译并喂入现有 `AuroraBuffer`（33ms 增量 AST 预渲染）与 `chat_window` 修补，严禁绕过 Rust 预渲染直接推裸文本给 Vue。
6. **Dual-Channel Independence（双通道天然解耦）**：VChat 中枢与 VCPToolBox 通道完全独立；遵循 UI 美学宪法，切网/离线不弹侵入式模态框，也不强绑本地 ToolBox 配置才能使用在线中枢。

---

## 4. 中枢对 `ChatCore` 与宿主消费的 4 组真实契约

| 契约面 | 实际消费的 VChat 现有接口（无需上游新增） | 解决的问题 |
| --- | --- | --- |
| **1. 单一索引双水位、目录级增量与线速全量流** | 复用 CDS 唯一 `chat_data.sqlite3`（Hub-Native Schema v5：实体表内置 `change_seq` 目录水位列 + `topics.msg_change_seq` 正文独立水位列 + `topics` 预聚合与 `is_sidechat`/`is_archived` 标记 + `owners.owner_mode` 白名单过滤 + WAL 独立只读连接池 + `src/hub_feed.rs`，零旧同步哈希/排序列），提供回环 `/v1/hub/{info,bootstrap,changes,topics/.../messages,bulk/messages,events}`；`rust_mobile_hub` 保持无状态，负责对外鉴权、JSON `zstd`/`gzip` 压缩、单连接 `zstd` 连续全量流、`/ws-hub` 推送与出口黑箱投影 | 零重复库/日志表/监听器，读写 0 阻塞；话题改名与顶部新建零正文误脏；目录全量实时同步，正文支持按需分页、自动后台全量纯文本镜像（`hub.autoCacheHistory`）与手动一键线速缓存三合一，彻底替代老 Wire 1.6 |
| **2. 统一对话意图与历史写入** | 经 `modules/services/mobileHub/` 托管层调用 `chatCoreHost.command(...)` → `ChatCore` `POST /v1/chat/{submit,stop,withdraw,resume,history}`（带 `receipt` 幂等回执与 `expect` SHA-256 乐观锁）；实体/话题 CRUD、分支与归档由 `modules/services/mobileHub/` 复调 `pluginAgentOperationService`、主进程 `{agentHandlers, groupChatHandlers, topicLibraryHandlers}` 及 `topicArchiveHost.js` | 桌面原生执行单聊与白名单群聊（`sequential`/`naturerandom`/`invite_only`/`jev`）；完整保留原生 JSON；离线回灌经 `history` 串行合入且不擦除 `isLiveReference` |
| **3. 实时流式订阅** | `rust_mobile_hub` 经 `viewToken` 直连 `ChatCore` `POST /v1/chat/view`（Step 1 以 `{ topics: [], intervalMs: 250 }` 订阅全局 `activity`，避开 `/v1/chat/host` 的 `sent_given` 副作用与冗余大包；Step 3 按手机活跃话题订阅流式增量，自带游标合并与 `intervalMs` 控频；托管原生 FC 流投影同步引入 `#595` `mayBecomeReceipt` 收口防抖，避免未闭合工具回执先按正文闪烁展开）并经 `/ws-hub` 转发 | 桌面与手机共享同一实时流源，手机 Rust 层喂入现有 `AuroraBuffer`（并在 WS 重连时对失踪活跃回合走 `#588` 同类孤儿回合历史对账） |
| **4. 附件 CAS 与双通道全文检索** | 直接流式反代 `ChatCore` `POST /v1/chat/attachments`、`GET /v1/chat/attachments/{id}?thumb=...`（含 `Range`/`ETag`），并扩展 CDS 现有 Tantivy 搜索支持跨 owner 多维筛选；移动端按 D3 自动分流（在线中枢全库 + 本机未同步增量归并，离线/超时自动秒回本机 FTS5，零开关） | 闭环跨端多模态附件，兼顾在线全库检索与离线毫秒级本机检索，不建第二套桌面索引 |

---

## 5. 旧同步体系清扫状态（零兼容退场）

| 侧端 | 当前状态 | 剩余清扫项 |
| --- | --- | --- |
| **VChat 桌面侧（已完成 ✅）** | `VCPMobileSync` 插件已于 Step 1.5（`25e159ab`）彻底卸载删除（`archiveFence.js` 已迁入 `modules/services/archiveFence.js`）；CDS 中 `sync.rs`、`sync_wire.rs`、`/v3/sync/*` 与旧同步字段（`topic_ordinal`/`config_hash`/`content_hash`/`message_hash`/`last_revision`/`indexed_at`）已于 `ec8fa6dd` 彻底清除，重塑为 Hub-Native Schema v5 | **零剩余**：VChat 侧不再存在任何 Wire 1.6 旧同步代码或过渡兼容负担 |
| **VCPMobile 移动侧（Step 5 收口）** | 已切至 VCPMobile 2.0 单一起始库 `0001_initial_schema.sql`；旧 `vcp_modules/{sync,sync_executor}/`、`syncSession.ts` 与表上 `config_hash`/`content_hash` 列当前仅因 15+ 业务模块引用暂留 | Step 5 统一拆除 `vcp_modules/{sync,sync_executor}/`、`syncSession.ts` 与旧哈希列（将 `DeleteExecutor` 迁入 `maintenance_manager.rs`），过渡期**严禁为其新增或保留任何兼容代码** |

---

## 6. Unified Outbox（Local-First 统一写模型）与核心防竞态机制

### 6.1 两类操作边界（写路径减半，彻底不分在线/离线双实现）
- **桶 A · 必须直走中枢（仅活体对话流）**：在线发消息、重生成、群聊发言/JEV 邀请、停止回复（`submit` / `stop`）。因历史真源、多模态附件、原生 FC 与防断流执行通道在桌面，在线直走 `chatCoreHost.command` + `/v1/chat/view` 实时流；仅断网回退本地 ToolBox，回合结束后将 `turn.append` 入 `outbox`。
  - **侧端视角解耦（D15 · `SurfaceSpec`）**：桌面与手机是用途截然不同的两个侧端，仅共享历史层与执行通道，绝不强迫手机照搬桌面提示词/桌面 Tavern 规则。手机发起在线 `submit` 时随请求无状态上送轻量 `surface` 对象（含手机本地算好的完整 `systemPrompt`——内含 `mobile_system_prompt`、手机原生 OneRing 标记、`<system_metadata>`、语音策略与本地静态占位符——以及 `userPrefix`/`userSuffix`/`depthInjections`/`timeAnchoringV2`/`modelParams`）；桌面 `ChatCore`（`core/context/mod.rs`）取权威历史后切至 `surface` 视角组装并跳过桌宠/音乐/桌面工作区/桌面 Tavern 等桌面专属注入，绝不污染桌面 `config.json`。
- **桶 B · 统一本地先执行 + 进 `outbox` 异步提交（所有常规增删改）**：消息编辑、消息删除、附件小眼睛（`hiddenInContext`）、话题新建/改名/删除/归档/取消归档/**分支（`topic.branch`）**/已读与锁定状态切换、Agent & Group 增删改等所有非流式写操作。**永远只有 1 条代码路径**：`本地 SQLite 事务（写本地表 + 记 1 条语义补丁到 outbox）` → UI 0ms 即时反馈 → 后台 `OutboxDrainer` 在线时 `<10ms` 自动冲刷至桌面权威端点，离线时自然排队等重连。
  - *注（分支特例）*：`topic.branch` 传语义意图 `{ sourceTopicId, upToMsgId, newTopicId, title }` 给桌面执行，确保即便手机未拉全源话题早年页，桌面也能从权威完整历史无损分叉。
- **手机专属配置**（`voice_config`、`mobile_system_prompt`、`group_local_settings`）：始终纯本地，不入 `outbox`，`hub_apply` 永久保护不覆盖。

### 6.2 统一 `outbox` 核心结构（Step 3 落地底座，Step 4/5 渐进复用，免写两套）
- 核心列：`seq`（单调入队序）、`op_id`（全局 UUID 幂等键）、`scope_key`（同话题/实体串行域）、`op_type`（`attachment.upload` / `owner.*` / `topic.create|patch|delete|archive|unarchive|branch` / `turn.append` / `message.patch` / `message.delete` / `attachment.set_hidden`）、`owner_type`/`owner_id`/`topic_id`/`target_id`、`base_revision`、`payload_json`（只放精简语义补丁与 ID，绝不传整份裁剪 DTO；`turn.append` 派发时按 `msg_id` 现读本地最新正文与附件）、`depends_on_json`（如 `turn.append` 依赖 `topic.create` 与 `attachment.upload`）、`status`（`pending`/`inflight`/`retry_wait`/`done`/`rejected`/`dead_letter`/`cancelled`）、退避重试列；支持入队折叠（同 `msg_id` 多次编辑合并、离线新建后删除直接 `cancelled`）。
- 桌面业务明确拒收（`409 CONFLICT`，如误删桌面正在流式回复的消息）时标记 `rejected`，触发当前话题一次 `reconcile` 回弹至桌面真源并给轻提示。

### 6.3 核心防竞态机制
1. **统一 `outbox` 同 `scope_key` 串行 + 全链路幂等**：同一话题/实体下所有非流式写（在线/离线同队列）按 `seq` 严格 FIFO、入队折叠；重试靠 `submit.receipt`、`history upsert(msg_id)`、`attachments(sha256)`、UUID `topic_id` 及网关短时 `op_id` LRU 幂等兜底，消灭 HTTP 连点乱序与在线/离线抢跑。
2. **桶 A `submit` 前 `flush_scope(topic)` 屏障 + Turn-Level Freeze**：在线发起 `submit` 前先 `await outbox.flush_scope(topic_scope)`（通常 `<20ms`），确保刚建的话题、分支、编辑与小眼睛先于 LLM 请求落地桌面（flush 断网失败则当场转离线 ToolBox）；回合发起后保持执行后端不跨通道切换。
3. **`hub_apply` 单串行器 + 避让在途 `outbox` + `historyRevision` / `ticket` 核对**：目标 `msg_id`/`topic_id` 在本地 `outbox` 有未完成项时 `hub_apply` 跳过覆盖；翻页响应 `historyRevision` 不一致则清旧区间重拉；复用 `chat_window.rs` 既有 `ticket` 与翻页 Single-Flight 去重防切话题串台。
4. **桌面 `ChatCore` 单话题 Actor + `hold` 租约 + `expect` CAS + CDS WAL 只读快照**：桌面所有历史写入在 `ChatCore` 单话题任务内串行；归档持 30s `hold` 租约期间写命令自动排队；单字段补丁走“读 `metadata_json` → 原地改字段 → 带 `expect` SHA-256 调 `/v1/chat/history`（`409` 有限重试）”；CDS `hub_feed` 用 WAL 独立只读连接 + 单只读事务拍齐 `latest_seq` 与实体快照。
