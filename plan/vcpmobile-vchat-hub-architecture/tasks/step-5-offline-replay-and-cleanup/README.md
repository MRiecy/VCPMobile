# Step 5：离线对话回灌 + 旧同步体系彻底拆除（终局）

> 规划状态：**✅ 已落地·待编译体验** · 2026-12-30
>
> 代码基线：`E:\VCPChat`（Step 3 + Step 4 已落地待提交，基线 `6cdbda79`）· `E:\VCPMobile`（Step 3 + Step 4 已落地待提交，VCPMobile 2.0 零兼容基线 `0001_initial_schema.sql`）

---

## 1. 这一步要做成什么程序？

一句话：**让手机离线独立聊完的对话在重连后自动无损回灌到桌面，随后连根拔除全仓所有旧 Wire 1.6 同步代码、配置域、表列与残余引用，彻底收官 VCPMobile 2.0 中枢化架构。**

拆开看，只做 **3 件事**：

1. **5A · 离线对话回合回灌（`turn.append`）**：在 Step 3/4 既有 `offline_outbox` 上补齐最后一种操作 `turn.append`——手机离线直连 ToolBox 聊完的单聊/群聊回合，上线后先自动补传本地附件、再按序无损写入桌面 `history.json` 并实时刷新桌面窗口，同时把本地消息升格为权威 `hub` 序位（消灭旧离线消息沉底错位）。
2. **5B · 彻底拆除 VCPMobile 旧同步模块 + 保留两项高价值体验/性能资产（净删 ~16,500 行）**：先安全抽离藏在旧目录里的 **5 个 Rust 公共函数 + 2 处前端非同步功能**，并将 `db_write_queue.rs` 的 **`rusqlite` 多行 Chunked `INSERT` Turbo 极速入库引擎**浓缩移植进 `hub/bulk.rs`；随后完整删除 `vcp_modules/sync/**`（20 文件 / 12,339 行）、`db_write_queue.rs`（2,536 行）、`SyncSessionView` / `syncSession.ts` / `SyncSettingsSection` / `SyncLogBrowserCore`（~2,034 行）、`ConfigDomain::Sync` 配置域、7 个旧同步 IPC 命令与 `0001_initial_schema.sql` 上仅服务旧同步的 6 个哈希列；复用右侧边栏「同步中心」入口换装为轻量 **`HubSyncCenterView.vue`**（全量/增量历史同步与 Outbox 面板）。
3. **5C · 清扫 VChat 桌面侧残余死代码**：Step 1.5 已删掉 `VCPMobileSync` 插件和 CDS `sync.rs`，本步顺手把桌面端剩余的 6 处无调用方死代码/陈旧引用扫净。

---

## 2. 一眼看懂两条核心链路

### 链路 A：离线对话回灌（`turn.append`）与并发保护

```mermaid
sequenceDiagram
    participant U as 手机离线对话 (ToolBox)
    participant DB as 手机 SQLite + Outbox
    participant G as 桌面网关 (rust_mobile_hub)
    participant C as 桌面核心 (ChatCore / CDS)

    U->>DB: 1. 本地保存用户消息与回复 (sync_origin='local', remote_ordinal=NULL)
    U->>DB: 2. 同事务排入 [attachment.upload] → [turn.append { msgIds, baseMsgId }]
    Note over DB: 期间若用户离线编辑/删消息/藏附件，直接改本地表，不冻死快照
    DB->>G: 3. 重连后按 scope FIFO：先刷 owner/topic/attachment，再动态读取最新行发 turns/append
    G->>C: 4. ChatCore 空闲锁校验 (流式回复中返 409 重试) + 原地补全附件路径 (缺附件返 422 自愈补传)
    C->>C: 5. 按 msg_id 幂等去重 + 校验 baseMsgId 并发状态 → 原子写 history.json
    C-->>G: 6. 返回 assignedOrdinals + remoteMsgCount + revision（并自动推 /v1/chat/view 刷新桌面）
    G-->>DB: 7. 手机原地升格消息为 sync_origin='hub' + remote_ordinal，合并 loaded_ranges
```

### 链路 B：旧同步拆除前的“先拆雷再爆破”依赖拓扑

```mermaid
flowchart LR
    subgraph Extract["① 先抽离活跃非同步能力与极速引擎（零回归）"]
        R1["Rust 5 处工具 + Turbo 入库<br/>• compute_message_fingerprint<br/>• stream_block DefaultHasher<br/>• recompute_topic_activity<br/>• is_valid_avatar_owner / invalidate_caches<br/>• rusqlite 多行 Chunked INSERT → hub/bulk.rs"]
        V1["Vue 2 处隐藏依赖 + 新同步中心<br/>• checkAndPromptPendingConfigRestore<br/>• 表情包图床密钥 + 表情包修复库<br/>• 右侧边栏 → 轻量 HubSyncCenterView"]
        M1["维护迁移<br/>• 软删周期清理 → maintenance_manager"]
    end

    subgraph Blast["② 彻底爆破旧 Wire 1.6 同步"]
        D1["删 Mobile Rust 21 文件<br/>(14,875 行) + 7 IPC + SyncConfig"]
        D2["删 Mobile Vue 4 文件<br/>(~2,034 行) + 10 处耦合点"]
        D3["0001_initial_schema.sql<br/>移除 6 个旧同步哈希列"]
        D4["VChat 清理 6 处残余死代码"]
    end

    Extract --> Blast
```

---

## 3. 本次三路全仓审计提前挖出的 6 个硬坑（早发现零返工）

1. **桌面 `ChatCore` `Owner::edit` 目前不拦流式尾追**：实核 `rust_chat_data_service/src/core/topic.rs:1623-1632`，现行 `edit` 只拦截命中当前 `reply.id` 的改删，不拦截尾追写入；若桌面正在流式回复或群聊排程中直接尾追离线回合，会导致上下文交错。Step 5A 给 `Edit` 加 `require_idle: bool`，繁忙时返 `409 message_streaming` 让手机 Outbox 自动退避重试。
2. **手机 `sync/` 目录里埋了 5 个仍在运行期的公共函数**：特别是 `HashAggregator::bubble_from_topic`，它同时负责重算 `topics.msg_count` 和 `last_message_updated_at`（`hub/apply.rs::recompute_topic_activity` 已有纯 SQL 无哈希版替代），而 `messages.content_hash` / `render_cache.content_hash` 是**渲染缓存与窗口 diff 的活跃键，绝不能误删**。
3. **手机前端 2 个活跃功能被藏在旧同步文件里**：
   - `syncSession.ts:370-427` 的 `checkAndPromptPendingConfigRestore()` 是 `.vcpcfg.json` 备份暂存恢复的**唯一触发入口**；
   - `SyncSettingsSection.vue:141-165` 里塞着**表情包图床密钥 (`server.fileKey`) 与「表情包修复库」按钮**（和旧同步毫无关系）。
   必须先迁出再删旧文件。
4. **离线发消息后不能在 `append_single_message` 盲目入 `turn.append`**：在线聊天时 Vue 也会先调 `append_single_message` 再调 `handle_*_chat_message`；因此 `turn.append` 必须只在 `LocalDirectBackend` 离线回合路径与离线独立写入点入队，避免在线双发。
5. **提前抓出 3 处离线 Outbox 漏网点（在 Step 5A 顺手补全）**：
   - `topic_service.rs:1704` 离线重生成调用了硬编码 `hub_enabled = false` 的 `truncate_history_after_message`，漏入 `messages.truncate_after`；
   - `infra/share_inbox.rs:1475-1482` 分享新建话题未入 `topic.create`；
   - `topic_service.rs:667-669` 离线话题或离线消息点创建分支时未入 `topic.create` + `turn.append`。
6. **VChat 桌面端还留有 6 处 `VCPMobileSync` 零调用死代码**：含已损坏的 `.github/workflows/mobile_sync.yml`、`pluginAgentOperationService.js` 的 `applySyncedAgent*`、`chatDataService/client.js` 的 `requestNdjson`、`archiveFence.js` 的 `runSync()` 及过时错误文案等。

---

## 4. 文档导航

| 文档 | 内容 | 适合什么时候看 |
| --- | --- | --- |
| [01-桌面端改造与清扫.md](./01-桌面端改造与清扫.md) | `ChatCore` 空闲锁、`turns/append` 接口与附件补全、VChat 6 处残余清扫 | 评审桌面侧改动边界 |
| [02-移动端改造与拆除.md](./02-移动端改造与拆除.md) | `turn.append` 动态物化与升格、3 处离线漏网修复、Rust/SQL/Vue 拆除与公共能力抽离 | 评审手机侧结构与清理安全 |
| [03-接口契约与耦合清单.md](./03-接口契约与耦合清单.md) | `turns/append` JSON 契约、双仓逐文件/逐列完整耦合表、4 切片施工与验证计划 | 编码与验收时查阅 |

---

## 5. 已拍板决策清单（Q1–Q6，含 D4）

全部 6 项均已与用户对齐定稿，施工严格按以下结论执行：

### Q1 · D4 拍板：断网期间双端并发改动同一话题 ✅ **已拍板：选 A（活跃尾追合流 + 归档/已删自动续聊）**
- **活跃话题**：桌面尾追追加（单调校准待追加消息时间戳 `>= lastDesktopTs + 1` 防时间倒挂，**不触发 `history_reset_seq` 全量清缓存**，Tantivy 增量追加），不额外刷出多余话题；
- **已归档 / 已删除话题**：绝不丢弃离线对话，自动新建兄弟续聊话题保存并迁移本地离线消息，给出轻提示。

### Q2 · 离线未完成/出错的助手回复是否回灌 ✅ **已拍板：选 B（全量原样回灌）**
- **结论**：**无论成功、中止还是失败报错（含空回、`finish_reason = "error"` 报错占位），所有本地留存消息一律原样回灌到桌面**，保留完整现场以便分辨空回中断与上游报错。

### Q3 · 手机端架构默认态与开关收口 ✅ **已拍板：撤掉 `hub.enabled`，改为默认 Hub 架构 + 显式「单机模式 (`hub.standaloneMode`)」开关**
- **核心原则（有他没我、有我没他，零多余复杂度）**：
  - 删除旧过渡开关 `hub.enabled`；VCPMobile 2.0 默认就是 Hub 架构，新增反向开关 **`hub.standaloneMode`（默认 `false`）**。
  - **默认态（`standaloneMode == false`）**：所有常规写操作与离线对话回合**一律正常写入 `offline_outbox`**（不做“是否连过中枢 / 首次认领终态”之类的额外扫描分支），填上 `hub.url` + `hub.token` 连上桌面即自然按序冲刷。
  - **单机模式（`standaloneMode == true`）**：彻底停用 Hub 连接、隐藏顶栏 Hub 状态噪音、**完全不写 `offline_outbox`**，纯粹本地直连 ToolBox。
  - **桌面端对称边界**：VChat 桌面端继续保留 `mobileHubEnabled` 开关（空载仅 ~5–10 MB / 0% CPU，保留开关可避免纯桌面用户弹出 `0.0.0.0:5976` 防火墙警告与无谓端口暴露，且桌面端开关绝不影响数据一致性）。

### Q4 · 离线待回灌 / 回灌失败的前端极简提示 ✅ **已拍板：选 A（顶栏胶囊 + 展开明细 + 气泡极淡标签）**
- `CoreStatusIndicator` 折叠胶囊：仅当非单机模式且 `pendingCount > 0 || rejectedCount > 0` 时，右侧追加紧凑等宽角标（琥珀/红点 + 计数）；展开卡片渲染精简 `rejectedItems` 列表（操作类型 + 报错原因）并保留一键重试/清除。
- 聊天气泡页脚（`MessageRenderer.vue` 时间戳旁）：仅当 `!standaloneMode && syncOrigin === 'local' && remoteOrdinal == null` 时显示极淡等宽标签 `待同步`（零图标、零模态框、零毛玻璃）。

### Q5 · 拆除旧同步 UI 后的右侧边栏与快照清理 ✅ **已拍板：复用入口换装轻量 Hub 同步中心**
- 保留 `RightSidebar.vue`「同步中心」入口与 `overlay.ts` 页面栈，彻底删掉 1,740 行旧 `SyncSessionView.vue` + `syncSession.ts` + `SyncLogBrowserCore.vue`，替换为极简无旧同步依赖的 **`HubSyncCenterView.vue`**（连接/水位状态、一键「立即同步」[目录增量 + Outbox 冲刷 + 全量/增量脏话题补全]、本机缓存进度统计与断点续传、Outbox 待发/冲突队列明细、「按需 / 自动全量镜像」快捷切换与连接设置跳转）。
- 同步移除过时的 `SystemSnapshot.sync` 字段与孤儿类型 `BatteryStatusDto`。
- **同步传承 Turbo 高速批量入库**：删除 2,536 行旧 `db_write_queue.rs`，同时将其 **`rusqlite` `spawn_blocking` + `WriteCoordinator::acquire_lease` + `prepare_cached` + 多行 Chunked `INSERT`** 精髓浓缩移植进 `hub/bulk.rs`，彻底消除大库全量缓存时的 `sqlx` 逐行 async 跳转开销。

### Q6 · 删除 `E:\VCPChat\.github\workflows\mobile_sync.yml` ✅ **已拍板：选 A（一并删除）**
- 删除已因 Step 1.5 移除测试脚本而损坏的 `.github/workflows/mobile_sync.yml`，并清理 `.github/workflows/side_pane_e2e.yml:48` 过时注释。
