# VChat Hub：水位引擎、同步落库、连续区间分页与离线回灌

总览、连接状态机、配置迁移与 IPC 列表见 `docs/VChat-Hub.md`；桌面端水位与网关协议见 `VCPChat/docs/VChat-Mobile-Hub.md`。本文从第一性原理推导水位引擎的系统论模型，并给出移动端数据一致性、Outbox 保护盾、防空洞连续区间分页、流式全量消费、双通道检索与离线回灌/实时流收敛的实现约定。

## 0. 水位引擎纯系统论模型（从第一性原理推导）

### 公理 0：非对称权威源与四层状态分区

VChat Hub 在物理上划分为四个严格隔离的状态层级：

1. **权威磁盘源（Desktop `AppData/`）**：`history.json`、`archived-topics/<id>/history.json`、`config.json` 与 CAS 附件目录，由桌面端 `ChatCore` 与 Electron `hostActions` 独占写入。
2. **派生查询与水位镜像（CDS Schema `v5`，`vcp_chat_data_service`）**：`chat_data.sqlite3` + Tantivy 索引。**全系统唯一**的全局纪元、单调事务序号与话题三平面水位生产者。
3. **无状态投影与扇出网关（`vcp_mobile_hub`）**：零磁盘持久化（不引入 `rusqlite`），仅在内存中维护 `(hubEpoch, latestSeq, retentionFloorSeq, cdsReady)` 快照、`OpIdCache`（2,048 项 / 10 分钟 TTL / `in_flight` 去重）与 `LiveHub` 持久活跃状态镜像（由单条长驻 `Scope::LiveAll` 视图消费并经独立 HTTP SSE `GET /hub/live/stream` 扇出）。
4. **部分无空洞移动端缓存与本地优先队列（VCPMobile `0001_initial_schema.sql`）**：为每个 Hub 绑定话题（`remote_msg_count IS NOT NULL`）维护连续区间缓存（`loaded_ranges_json`）、严密隔离的未同步本地尾段（`sync_origin = 'local' AND remote_ordinal IS NULL`）、在途生成锁（`active_generations`）与因果 FIFO 外发队列（`offline_outbox`）。

### 状态变量与三平面正交代数

全局坐标（CDS `service_meta` ↔ Mobile `hub_sync_state`）：

- **`hub_epoch`**：UUIDv4，标识一条连续的 CDS SQLite 镜像谱系。仅当桌面数据库被重建或迁移恢复时轮换；跨 `hub_epoch` 的 `seq` 比较在数学上无效，强制移动端执行全量 `bootstrap` 重新锚定。
- **`hub_seq` ↔ `last_applied_seq`**：同一 `hub_epoch` 内严格单调非减的事务水位。
- **`hub_retention_floor_seq`**：静态墓碑基线（CDS 固定为 `'0'`、不执行周期性墓碑 GC）；移动端 `HubInfoResponse` 已裁剪未消费的 `retention_floor_seq` 字段。
- **`hub_url_fingerprint`**：本地根地址哈希，变更时强制全量 `bootstrap`。

为避免话题改名或元数据微调触发高成本的消息窗口重拉，系统将话题水位拆解为三个**正交平面**：

1. **目录/控制平面（`change_seq`）**：`owners.change_seq`、`avatars.change_seq`、`topics.change_seq`、`messages.change_seq`。任何实体、头像、话题元数据或消息变更均推进，供 `/hub/changes?after_seq=...` 索引。
2. **消息/数据平面（`topics.msg_change_seq` ↔ `topics.remote_change_seq` / `topics.last_synced_seq`）**：仅在消息正文增删改时推进（标题、锁定、未读等元数据变动只推 `topics.change_seq`）。移动端落库 `remote_change_seq` 并用 `last_synced_seq` 追踪消息追平进度，从而使元数据变更对消息窗口零扰动。
3. **坐标连续平面（`topics.history_reset_seq` ↔ `topics.remote_revision`）**：仅当 `ingest_topic` 检测到已有消息 `ordinal` 发生漂移（中段插删或重排）时置为 `tx_seq`，并构造 `historyRevision = "<hub_epoch>:<history_reset_seq>"`。纯尾部追加或尾部删除仅推进 `msg_change_seq`，不触发历史重置。

### 提交先后序、读隔离与边缘防抖

- **事务内懒分配（`TxSeqAllocator`）**：CDS 每个写方法开启 SQLite `Immediate` 事务；仅在真正产生行变更时才递增 `service_meta['hub_seq']` 并缓存该事务统一的 `tx_seq`，无变更的 no-op 同步不消耗水位。
- **提交先于发布（Commit-Before-Publish）**：`Database::publish_seq` 严格在 `transaction.commit()?` 返回 `Ok` 后执行，向 SSE 推送 `seq_advance`；CDS 并发只读池（`ReadPool` 4 连接 `query_only=ON`）与无池化 bulk 连接绝不会读到未提交水位或半成品行。
- **多级防抖收敛**：网关 `cds_client.rs` 对 CDS SSE `seq_advance` 实施 **80ms 尾沿防抖 / 400ms 最大合并窗口**（同 epoch 取最大 `latestSeq`），并在 SSE 重连时主动回查 `/v1/hub/info`；移动端 `manager.rs` 通过 `PendingReconcile` 合并信号并在 `reconcile_lock` 内串行执行对账，后台非活跃脏话题再经 `1500ms`（`DIRTY_TOPIC_DEBOUNCE`）防抖后批量补齐。

### 为什么区间状态直接存储在 `topics.loaded_ranges_json`

**Schema 实态说明**：`0001_initial_schema.sql` 中**不存在**独立的 `topic_message_windows` 表；连续已缓存序号区间直接作为 JSON 闭区间数组 `topics.loaded_ranges_json`（默认 `'[]'`）内嵌在 `topics` 行上。该设计将“远端计数 `remote_msg_count`、已加载区间 `loaded_ranges_json`、远端消息水位 `remote_change_seq`、本地追平水位 `last_synced_seq` 与历史版本 `remote_revision`”收束在同一行内，使分页落库、全量 `TopicEnd`、回合升级（`promote_turn_append_in_tx`）与历史重置可以在**单行原子 `UPDATE`** 中维持严格不变量，无需跨表联查与级联同步。

## 1. 目录落库与生命周期规则（`hub/apply.rs`）

### `apply_bootstrap`（崩溃可重入）

- 按顺序分批提交（每批最多 `BOOTSTRAP_BATCH_SIZE = 250` 条），保证大目录同步期间 UI 读与本地写可穿插执行：先写全部存活 `agent`，再写全部存活 `group`（确保 `group_members` 校验能看到最新 Agent 存活态，且自动过滤本地已软删成员），再写活跃话题（`upsert_topic_bootstrap_in_tx`）。
- 最终单一事务原子完成四件事：
  1. 清理此前由中枢绑定但不在本次快照中的孤儿话题：同 `hub_epoch` 活跃快照仅清理 `is_archived = 0` 的活跃孤儿（保留有效归档话题）；当 `hub_epoch` 或 `hub_url_fingerprint` 切换时连同旧纪元残留的 `is_archived = 1 AND remote_msg_count IS NOT NULL` 归档话题一并软删/解绑；此外，在线打开归档列表（`get_archived_topics`）且桌面返回完整归档目录时，通过 `prune_stale_local_archived_topics` 清理桌面已删/已解档的本地归档残余（均尊重待发 Outbox 与未同步本地消息保护）。
  2. 清理不在本次快照且名下已无存活本地话题的孤儿 Agent / Group（连带清理对应头像）。
  3. 对账全部头像元数据，移除快照内已无头像的本地记录，收集需要下载的目标列表。
  4. **仅在最后提交 `hub_sync_state`**（`hub_epoch`、`last_applied_seq`、`last_bootstrap_at`、`hub_url_fingerprint`、`protocol_version`）。中途崩溃或断电后重启时本地水位未推进，下次上线会干净重跑。

### Outbox 保护盾与实态差异（`apply.rs` / `outbox.rs`）

目录与消息应用层不再使用早期占位桩，而是通过 4 个细粒度谓词防止远端拉取覆写本地尚未回灌到桌面的变更：

- **`has_pending_owner_outbox`**：当 `offline_outbox` 存在活跃的 `owner.create` / `owner.patch` / `owner.delete` 时，跳过该 Owner 的目录覆写与孤儿删除。
- **`has_pending_topic_meta_outbox`**：当存在活跃的 `topic.create` / `topic.patch` / `topic.delete` / `topic.branch` / `topic.archive` / `topic.unarchive` 时保护话题元数据。在 `apply_changes` 与 `apply_bootstrap`（`upsert_topic_bootstrap_in_tx`）中语义保持完全一致：只要未命中破坏性盾，命中 `meta_shielded` 时均执行**部分更新**（保留本地待发 `title`/`locked`/`unread`/`is_archived`，同时继续推进 `remote_msg_count`、`remote_revision`、`loaded_ranges_json`、`remote_change_seq`、`last_synced_seq` 并响应 `hub_epoch` 缓存重置）。
- **`has_pending_topic_destructive_outbox` 与 `destructive_outbox_epoch` 防复活栅栏**：当存在活跃的 `messages.truncate_after` / `topic.delete` / `topic.branch` 时跳过远端消息覆盖；同时 `outbox.rs` 维护全局单调 `DESTRUCTIVE_OUTBOX_EPOCH`（在 `message.delete` / `messages.truncate_after` / `topic.delete` / `owner.delete` **入队与完成删行**时均递增）。分页器（`paginator.rs`）与全量流（`bulk.rs`）在发起 HTTP 请求前采集快照，并在 SQLite 写事务内复核——若期间发生破坏性变更则放弃写入旧快照并干净重拉（最多 2 次），彻底消除 HTTP 飞行中 `complete_row` 撤盾导致的已删行复活竞态。
- **`pending_outbox_message_ids`**：收集活跃的 `message.patch` / `message.delete` / `attachment.set_hidden` / `attachment.delete` / `turn.append` 目标消息 ID，在逐行 upsert 与 `deletedIds` 删除时予以跳过保护。

### 软删、解绑与恢复

当 `bootstrap` 孤儿清理或 `changes` 收到 `deletedAt != null` / `isArchived == true` 时：

| 场景 | 行为 |
|---|---|
| 目标话题在本地不存在 | 忽略（绝不为远端墓碑建僵尸行） |
| 话题存在且**无**未同步 `'local'` 消息 | 清理远端缓存消息 → 标 `deleted_at` 并归零中枢列 → 返回 `soft_deleted_topics`，由 `manager.rs` 调用 `observe_target_deletion` 驱动导航安全退场 |
| 话题存在且**有**未同步 `'local'` 消息 | 清理远端缓存消息 → 保留存活话题，但将 `remote_msg_count = NULL`、`loaded_ranges_json = '[]'`、`remote_revision = NULL`、`last_synced_seq = 0`（解绑）→ 重算活动度 → 返回 `unbound_topics`，向当前活跃话题发 `historyReset: true` |
| Owner 被软删或切出白名单 | 先逐一处理名下话题；仅当所有话题均被软删（无解绑保留的本地话题）时才软删 Owner 并删除其头像 |
| 话题恢复（此前 `deleted_at IS NOT NULL` 或 `remote_msg_count IS NULL`） | 清掉旧远端软删残余（保留 `'local'` 与 `active_generations`），重置 `loaded_ranges_json = '[]'`、`last_synced_seq = 0`，将 `deleted_at` 置 `NULL` |
| 历史重置（`last_synced_seq > 0 && history_reset_seq > last_synced_seq`，或已加载区间非空且 `remote_revision` 变化） | 物理删除该话题全部远端缓存行（保留 `'local'` 与 `active_generations`），重置 `loaded_ranges_json = '[]'` 与 `last_synced_seq = 0`，纳入 `history_reset_topics` |

### 话题活动度统一公式

`apply.rs::recompute_topic_activity`、`sync_hash.rs` 与 `topic_service.rs` 共享同一计算规则，确保中枢元数据更新与本地发消息互不覆盖：

- **`topics.msg_count`**：当 `remote_msg_count IS NOT NULL` 时，取 `MAX(0, remote_msg_count + 未同步存活 local 条数 - 已软删 remote 条数)`（使用 `SUM(CASE ...)` 而非 `COUNT(...)`）；当 `remote_msg_count IS NULL` 时，取本地存活消息总数。
- **`topics.last_message_updated_at`**：取 `MAX(本地存活消息 MAX(updated_at), remote_last_message_at)`。

## 2. 消息落库与热 `render_cache` 保活矩阵

`upsert_hub_messages_in_tx`（分页与全量流共用）按行比对现有记录、附件元组与实时引用元组，精确控制写放大与渲染缓存失效：

| 变更类型 | `messages` 行 | `messages.updated_at` | `render_cache` | `messages_fts` | `message_attachments` / `message_live_references` |
|---|---|---|---|---|---|
| 命中 `active_generations` 或 `pending_outbox_message_ids`（或话题命中 `has_pending_topic_destructive_outbox`） | 跳过 | 不动 | 不动 | 不动 | 不动 |
| 新增消息 | `INSERT`（`sync_origin='hub'`） | `MAX(msg.updated_at, timestamp)` | 不预编译（首次展示按需编译） | 写入 | 写入 |
| 正文或 `content_hash` 变化（含删除复活） | `ON CONFLICT DO UPDATE` | 单调递增 `MAX(now, prev+1, msg.updated_at)` | **删除**（强制重编译） | 删除后重写 | 按 diff 更新 |
| 仅 `hiddenInContext`、附件名或 `liveReferences` 变化（`content_hash` 未变） | `ON CONFLICT DO UPDATE` | 单调递增 `MAX(now, prev+1, msg.updated_at)` | **保留热缓存** | **不重写** | 按 diff 更新 |
| 仅 `remote_ordinal` 或 `finish_reason` 变化 | `ON CONFLICT DO UPDATE` | `MAX(prev, msg.updated_at)` | **保留热缓存** | **不重写** | 不动 |
| 完全一致 | 跳过 | 不动 | **保留热缓存** | **不重写** | 不动 |

说明：桌面 `projector.rs` 故意将 `hiddenInContext`、附件显示名与 `liveReferences` 排除在 `contentHash` 之外；移动端通过无条件比对附件/引用元组并单调递增 `messages.updated_at`，既能让 `chat_window.changed_rows` 把新元数据推送给 Vue 更新 UI，又能让整条消息的 AST/HTML `render_cache` 保持命中，零重编译开销。

## 3. 连续区间模型与单飞按需分页（`hub/types.rs` / `hub/paginator.rs`）

### `LoadedRange` 区间数学

- 每个话题在 `topics.loaded_ranges_json` 中保存按升序排列、互不重叠的闭区间列表 `[[lo, hi], ...]`，表示已完整缓存到本地 SQLite 的远端原始 `ordinal` 集合。
- **严禁跨洞桥接**：`merge_loaded_ranges` 仅在 `next.lo <= cur.hi + 1` 时合并相邻或重叠区间；两个不相邻的区间（例如搜索跳转形成的 `[40, 60]` 与最新尾段 `[170, 199]`）必须各自独立保存。
- **空话题下溢保护**：`remote_msg_count <= 0` 时，`clamp_loaded_ranges` 直接归零为 `[]`（绝不计算 `0 - 1`），`is_fully_loaded` 视为 `true`。
- **区间边界口径**：合并区间使用服务端在 `projector.rs` 过滤**之前**返回的原始 `rangeStart` / `rangeEnd`，因此即便某页内部分消息是思考占位或压缩检查点被过滤掉，也不会误判为空洞。

### 单飞去重与 6 种确保模式

`HubPaginator` 用 `HashMap<FlightKey, watch::Receiver<...>>` 对同一话题的同向分页请求做单飞合流（`Latest`、`Older(lo)`、`Newer(hi)`、`Around(msgId)`、`SinceSeq(seq)`），防止快速滑动触发重复 HTTP 请求。

`chat_window.rs::window_projection` 在进入 SQLite 读事务前直接调用 `hub.paginator().ensure_window_ready(...)`（`HubPaginator::ensure_window_ready`），覆盖全部 6 种窗口读模式：

| `WindowEnsureMode` | 触发条件与请求策略 |
|---|---|
| `Open { anchor_id, limit }` | 带 `anchor_id` 且本地缺失时走 `Around(12, 8)`；无锚点走尾段检查（`ensure_tail_ready`） |
| `Latest { limit }` | 走 `ensure_tail_ready`：若尾段已覆盖 `remote_msg_count - 1` 且 `last_synced_seq >= remote_change_seq` 直接命中本地；若已缓存尾段且缺口 `<= 30`（`SINCE_SEQ_MAX_GAP`）走 `since_seq` 轻量增量；否则走 `mode=latest` |
| `Older { before_ordinal, limit }` | 定位当前所在连续区间 `seg`：若 `seg.lo == 0` 已到顶直接满足；否则请求 `before_ordinal = seg.lo`（按 `DEFAULT_PAGE_LIMIT = 30` 摊销前端微滚） |
| `Newer { after_ordinal, limit }` | 定位当前所在连续区间 `seg`：若 `seg.hi + 1 >= remote_msg_count` 已到底直接满足；否则请求 `after_ordinal = seg.hi` |
| `Around { anchor_id, before, after }` | 本地已存在则满足；否则请求 `around_msg_id`（`404` 返回 `AnchorNotFound`） |
| `Reconcile { follow_latest, pinned, anchor_id, limit }` | **中段保护**：若 `(pinned || anchor_id.is_some()) && last_synced_seq == 0`，直接返回 `SkippedMidHistory`，绝不以 `since_seq=0` 冲毁用户阅读位置；`follow_latest` 走尾段检查；其余在 `0 < last_synced_seq < remote_change_seq` 时带 `tail_hi` 走 `since_seq` |

### 关键分页守卫

- **空页有界续翻（`MAX_EMPTY_FILTER_PAGES = 5`）**：若整页原始消息均被 `projector.rs` 过滤（返回空 `messages` 但 `rangeStart`/`rangeEnd` 有效），分页器自动合并已扫过的空区间并沿当前方向续翻，最多 5 页，覆盖 `Older`、`Newer` 与 `Latest`（向前补翻）。
- **`since_seq` / `Latest` 纯水位推进守卫**：仅写入落入现有已加载区间内的修改行及 `tailContiguous == true` 时的新增尾行；若返回 `tooManyChanges: true` 或 `tailContiguous == false`，清空远端缓存并回退 `mode=latest`。同时，`apply_topic_messages_page` 严格维护纯水位不变量：**仅当合并后的 `loaded_ranges` 完整覆盖 `[0..remote_count - 1]`（或 `remote_count == 0`）时才推进 `last_synced_seq`**；热传输局部尾切片（`lo > 0`）或中段 `Around` 孤岛一律保持 `last_synced_seq` 不变，确保统一增量流 `last_synced_seq < remote_change_seq` 无损补齐剩余历史。
- **历史重置自愈**：任一分页响应触发 `historyReset`、`historyResetSeq > last_synced_seq` 或 `historyRevision` 不匹配时，原子清空远端缓存并重置区间与水位，再按当前视图重拉（`Around` 锚点若已消失则回退 `Latest`）。
- **搜索锚点预水合**：`chat_navigation.rs::resolve_target` 在判定目标消息缺失前先调用 `hub.paginator().ensure_anchor_hydrated(...)`（`HubPaginator::ensure_anchor_hydrated`，参数 `before=12, after=8`），避免跨话题跳转到未缓存的桌面搜索命中时误报 `NavigationResult::Missing`。

## 4. 防空洞视窗裁剪与离线上下文

### 排序键与单段裁剪（`chat_window.rs`）

全链路消息顺序统一按复合键 `(COALESCE(remote_ordinal, i64::MAX), timestamp, msg_id)` 升序排列，保证远端消息严格遵循桌面 `history.json` 顺序，且本机未同步 `'local'` 消息（`remote_ordinal IS NULL`）始终排在远端尾段之后。

为防止中段搜索孤岛与尾段之间跨空洞错接，`select_window` 每次只对单一连续段加 SQL 裁剪（`SegmentClamp`）：

- **`synced_tail_range` 判定**：仅当最后一段区间到达远端末尾（`tail.hi + 1 >= remote_count`）或 `last_synced_seq > 0`（或 `remote_count <= 0`）时，才认作真实尾段并允许并入 `'local'` 消息（`include_local: true`）。仅由 `Around` 跳转落下的中段孤岛（`last_synced_seq == 0` 且未达尾端）不视为尾段，其下不挂载 `'local'` 消息；此时无锚点进入尾视图会退为 `SegmentClamp::LocalOnly`，绝不把离线新发消息粘到中段历史后面。
- **游标现查与过期回退**：`Older` / `Newer` 与 `Reconcile::From` 一律在当前读事务中现查 SQLite 获取真实 `(remote_ordinal, timestamp)`，绝不信任 `previous.members` 缓存的旧序号。若游标行已因 `historyReset` 消失，立即回退 `Selection::Latest`；中枢话题 `Reconcile::From` 跳过纯 `'local'` 行，避免 `>= i64::MAX` 遮蔽新恢复的 `'hub'` 消息。

### `hasMoreOlder` / `hasMoreNewer` / `offlineGapBefore` 判定

| 视窗裁剪态（`remote_count > 0`） | 在线（`hub_online == true`） | 离线（`hub_online == false`） |
|---|---|---|
| `SegmentClamp::Range { range, .. }` | `hasOlder = local \|\| range.lo > 0`；`hasNewer = local \|\| range.hi + 1 < remote_count`；`offlineGapBefore = false` | `hasOlder = local`；`hasNewer = local`；`offlineGapBefore = (range.lo > 0)` |
| `SegmentClamp::LocalOnly` 或未缓存（`None`） | `hasOlder = true`；`hasNewer = local`；`offlineGapBefore = false` | `hasOlder = local`；`hasNewer = local`；`offlineGapBefore = true` |

仅当 `Newer` 触底且位于真实远端尾端（`range.hi + 1 >= remote_count`）时，才自动解除 `pinned` 与 `anchor`。

### 离线上下文裁剪与实时引用注入（`message_service.rs` / `context_assembler.rs`）

- 单聊 `load_chat_history_for_context` 与 JEV 群聊 `load_chat_plain_text_history_for_context` 共用 `resolve_context_segment_clamp`，与视窗保持完全一致的三态裁剪（`TailRange` / `LocalOnly` / `None`），确保离线续聊绝不会把跨空洞的中段孤岛误拼进模型上下文。
- 离线直连 VCPToolBox 组装上下文时：
  - `desktop_only` 附件按既有逻辑注入 `[桌面专用附件: <name>，内容未同步至移动端]`（若本地已有提取文本则注入提取文本）。
  - `message_live_references` 中未标 `hidden_in_context` 的条目动态追加 `[桌面实时引用: <display_name> (<source_path>)]`（无路径时省略括号），不修改库中原始 `messages.content`。
  - 若用户消息包含附件或实时引用、全部被隐藏且正文为空，自动补入 `(用户消息中的附件已从上下文隐藏)`。

## 5. 统一热传输 + 线速增量全量静默补全（`hub/bulk.rs` / `hub/manager.rs`）

系统已移除 `autoCacheHistory` 双模式开关，连上 Hub 后默认自动全量静默镜像纯文本历史（重型附件仍按需下载），并保留底层 `paginator.rs` 按需定位能力供首屏热传输与搜索落点：

- **统一热传输 + 活跃话题高优插队**：打开或搜索跳入任意话题时，热传输（`Latest` / `Around`）在 20~30 ms 内秒开首屏/落点；同时 `set_active_topic_view` 为满足 `last_synced_seq < remote_change_seq` 的当前话题启动独立高优静默补全通道（不排队等待后台其余话题），完成后发出 `vcp-hub-topic-updated` 自动刷新窗口与快速跳转滑动条（`turn_index.rs` 按 `last_synced_seq > 0 || remote_msg_count == 0` 判定完整水位）。
- **纯水位增量流（`0 → N` 也是增量）**：

```text
find_pending_bulk_topics (<1ms，唯一谓词 last_synced_seq < remote_change_seq，直接传 sinceSeq = last_synced_seq)
  → POST /hub/bulk/messages { mode: "topics", topics: [{ ..., sinceSeq }] }
  → CDS: sinceSeq == 0 || history_reset_seq > sinceSeq 走全量流 (incremental: false)；sinceSeq > 0 && history_reset_seq <= sinceSeq 走 change_seq > sinceSeq 增量行 + deletedIds (incremental: true)
  → reqwest::bytes_stream()
  → raw_tx(16) 有界原始字节通道 (RAW_CHUNK_CHANNEL_CAPACITY = 16)
  → spawn_blocking StreamingNdjsonDecoder (zstd 魔数 28 B5 2F FD，128 KiB 解压缓冲，32 MiB 单行上限；小话题折叠为 WholeTopic)
  → tokio::sync::mpsc::channel(8) 背压 (BULK_CHANNEL_CAPACITY = 8)
  → PersistentBulkRusqliteWorker (WriteCoordinator::acquire_lease("hub.bulk") + db_health 隔离守卫 + prepare_cached 多行 INSERT ... RETURNING)
```

- **增量 `zstd` 帧解码**：`StreamingNdjsonDecoder` 分配 **128 KiB** 解压输出缓冲（`DECOMPRESS_BUF_SIZE = 128 * 1024`）与 `32 MiB` 单行硬上限，根据前 4 字节自动识别原始 `zstd` 流或明文 NDJSON 并支持多帧拼接；通过维护 `zstd_frame_remaining`（检测到魔数置 `1`，随 `run_on_buffers` 更新）区分正常帧结束（`0`）与半途截断（非 `0` 报错），避免帧完成后继续抽空误判截断。
- **持久 `rusqlite` 原位无闪烁写手与健康/防复活保护**：
  - 生产与单测（均使用 `tempfile` SQLite 文件）统一走 `PersistentBulkRusqliteWorker` 单一写路径。连接打开与每批事务均挂接 `db_health::MainRusqliteScope::enter()`、`db_health::ensure_writable()` 与 `db_health::protect_rusqlite` 提交钩子，并受 `WriteCoordinator::acquire_lease("hub.bulk")` 协调与 `destructive_outbox_epoch` 防复活校验。
  - 解码线程将消息数 `<= 2,500` 且未中途溢出的话题折叠为 `BulkWriteItem::WholeTopic`，写入线程每次最多合并 `MAX_COALESCED_TOPICS = 100` 个小话题或 `2,500` 行（`DEFAULT_BULK_BATCH_SIZE`）进同一 SQLite `Immediate` 事务，零 `render_cache` 预编译；所有多行 `INSERT ... RETURNING` 严格受 `SQLITE_MAX_PARAMS = 999` 分块约束。
  - **原位零闪烁对账**：大话题不再在 `TopicStart` 清空旧缓存；所有批次一律原位 diff-upsert（完全保活热传输已编译的 `render_cache`），在 `TopicEnd` 同一提交事务内按模式清理：`incremental == true` 仅删除 `deletedIds`，`incremental == false` 仅剔除不在本次快照中的多余旧远端行（均保留 `'local'`、`active_generations` 与 Outbox 受保护行）。
  - 收到 `TopicEnd` 时冲刷尾批消息，原子写入最终 `loaded_ranges_json`（覆盖 `[[0, N-1]]`）、`remote_revision`、`remote_msg_count` 与 `last_synced_seq = topic_seq` 并重算活动度；若该话题正是当前打开话题，立即发射 `vcp-hub-topic-updated`。任意时刻取消或断网，已完成的话题永久保留水位进度，下次触发仅续传剩余话题。

## 6. 零开关双通道全局搜索（`persistence/db_manager.rs`）

`search_messages_fts` 不设任何前端切换开关，根据 `HubConnectionManager::is_online()` 自动路由：

| 运行条件 | 执行路径 | 返回 `source` |
|---|---|---|
| `!hub_state.is_online()` | 零网络等待，直接查询全量本机 SQLite FTS5 / 短词子串 | `"local"` |
| `hub_state.is_online()` 且远端成功 | `tokio::join!` 并发执行 `POST /hub/search/messages`（**2.5 秒硬超时**）与本机未同步增量查询（`local_only = true`，即 `sync_origin = 'local' AND remote_ordinal IS NULL`）；按 4 元主键 `(owner_type, owner_id, topic_id, msg_id)` 去重合并 | `"hub"` |
| `hub_state.is_online()` 但超时 / `503` / 断网 | 静默回退全量本机 FTS5 查询（不弹报错中断用户） | `"local_fallback"` |

合并排序约定：
- `sort == "rank"`：以桌面 Tantivy 相关性顺序为先，追加本机未同步增量结果去重并截断至 `limit`。
- `sort == "time"`（默认）：两路结果按 5 元组 `(timestamp DESC, owner_type DESC, owner_id DESC, topic_id DESC, msg_id DESC)` 统一降序重排去重并截断至 `limit`，与本机 SQLite 及桌面 CDS 键集游标完全同序。

## 7. 离线回合回灌与独立实时流收敛（`offline_outbox` / `turns/append` / `HubLiveReceiver`）

### 因果 FIFO 外发引擎（`hub/outbox.rs`）

- **本地提交即入队**：只要 `!hub.standaloneMode`，所有非流式变更与离线生成的回合（单聊、群聊、离线 `invite_only`）均在本地 SQLite 写事务内原子写入 `offline_outbox`（共 17 种强类型 `OutboxOpType`），其中 `turn.append` 动态引用已落库消息 ID 并在回灌前从 SQLite 物化正文与附件，`baseMsgId` 严格限定在 `synced_tail_range` 内选取，附件上传错误按强类型 `HubAttachmentUploadError` 区分永久拒绝与可重试。
- **因果序与并发调度**：后台 `drainer_loop` 最多并发排空 `MAX_CONCURRENT_SCOPES = 3` 个 `scope_key`（单作用域严格按 `seq` FIFO）；`pick_ready_scopes` 强制校验 `owner:<ot>:<oid>` 必须全部排空后才允许挑选其名下 `topic:<ot>:<oid>:*`。可重试错误按 `1s..60s`（`INITIAL_BACKOFF_MS = 1_000`、`MAX_BACKOFF_MS = 60_000`）指数退避，最多在线重试 `MAX_ONLINE_RETRIES = 12` 次；4xx 语义拒绝进入 `rejected` 并触发 `vcp-hub-outbox-rejected` 与方向性补偿对账。
- **提交前屏障（`flush_scope`）**：在线向桌面提交生成前，先对目标 `owner` 与 `topic` 作用域执行 `flush_scope`（忽略退避定时器立即冲刷），确保桌面先看到移动端的最新改名、删改与离线历史。

### 离线回合回灌与续聊分叉（`POST .../turns/append` & `execute_continuation_fork`）

- **服务端空闲锁与自愈**：CDS 对 `turns/append` 施加 `require_idle: true` CAS 门控（若桌面正在生成返回 `409 message_streaming` / `topic_busy`，Mobile 退避重试）；若桌面缺少附件返回 `422 attachment_missing { missingHashes }`，`append_turn_with_attachment_heal` 立即失效对应 CAS epoch 缓存并串行上传缺失文件后原 `op_id` 重试；`msg_id` 在服务端幂等去重，时间戳经 D4-A 单调钳位（`clamped_ts = raw_ts.max(prev + 1)`）。
- **原地升格（`promote_turn_append_in_tx`）**：回灌成功后，移动端在同一 SQLite 事务内将对应消息从 `'local'` 升格为 `sync_origin = 'hub'`、写入 `assignedOrdinals`、合入 `loaded_ranges_json`、推进 `remote_change_seq = MAX(...)`，并仅在 `topicSeq > 0` 且合并区间为单一连续尾段覆盖时推进 `last_synced_seq`。
- **分叉边界与幂等重试**：当移动端的 `baseMsgId` 与桌面当前最后一条消息不一致（双端离线并发发言产生时间线分歧）时，**不会**触发分叉——CDS（`hub_feed.rs`）直接以 D4-A 单调时间戳钳位将该离线回合尾合入同一话题。**仅当**服务端返回 `409 topic_archived` 或 `404 topic_not_found` 时，Outbox 才调用 `execute_continuation_fork` 创建 `<原标题> · 离线续聊` 新话题：分叉 ID 由 `row.created_at` 与 `sha256(row.op_id)` 前 8 位确定性推导并优先采用桌面 `create_topic` 返回的 `topic_id`（跨 `OpIdCache` 重试完全幂等）；原话题在全部未同步消息迁出后若无存活消息，按原因分别收敛为 `is_archived = 1` 或软删清理，并将后续待回灌回合重定向至新分支。

### 独立实时流接收器与窗口尾部合流（`hub/live_receiver.rs` & `chatWindow.ts`）

- **三通道彻底解耦**：控制写入面（`POST /hub/chat/submit` / `stop` / `withdraw`）对交互式文字聊天全部采用 **Fire-and-Ack**（入队即返回，无阻塞 `await_hub_turn`）；`/ws-hub` 仅传递目录水位（`hello` / `seq_advance` / `cds_state`）；实时流由独立后台任务 `HubLiveReceiver` 通过长驻 HTTP SSE（`GET /hub/live/stream`，`Accept-Encoding: identity`，35 秒读空闲超时 + `vcp_ws_activity` 前台/切网 `probe_epoch` 即时重连）持续接收。
- **视口无关原生投影与断线原子收敛**：`HubLiveReceiver` 不追踪当前查看话题，直接将每个活跃回复喂给手机原生 `AuroraBuffer`（`AURORA_TICK = 33ms` 节拍）→ `RequestOutput` → `chatStreamStore.activeStreamMessages` 全局池与 D5 语音管线（`voice_service::feed_chat_event`）。每次 SSE 连上首帧 `snapshot` 原子替换 `remote_activity`、将消失的本地旧 `live_turns` 以 `replayed: true` 终态收敛并触发 `refresh_topic_on_demand`、对齐 `active_group_rounds` 并以 `force_snapshot = true` 同步所有进行中回复；`turn_end` 经 Phase 1 同步摘除后异步编译落库（严格校验权威 `remote_ordinal >= 0`），其中 `phase == "failed"` 且无落盘消息时一律发出带 `error` 的确定性终态 `StreamEvent::end`（绝不误发本地可重试 `StreamEvent::error`），确保双端停止状态 100% 收敛。WebView 重连（`attach_output_channel`）同时将活跃 Hub 回复注入 `receipt.generations` 并重放 `vcp-hub-activity`，防止占位对账误杀未落盘流。
- **Vue 尾部合流与纯内存乐观占位**：`chatWindow.ts` 在窗口位于最新尾部（`!hasMoreNewer && !pinned && !resolvedAnchorId`）执行 `read` / `reconcile` 时，将 `chatStreamStore.getActiveTailMessages(key)` 中尚未落盘的活跃流气泡合流保留至列表尾部，根治 `vcp-hub-topic-updated` 抹杀实时流气泡的缺陷；单聊 Hub 在线发送时在 `chatStreamStore` 中展示纯内存瞬态“思考中”占位（`__hub_pending__:<userMsgId>`，绝不写入 SQLite，15 秒兜底清理），收到真实 `turn_start` 后原地无缝替换，支持占位阶段与远端桌面生成阶段一键触发话题级 `POST /hub/chat/stop`。
- **D5 语音通话边界**：仅在 `reply_policy.is_some()` 时调用轻量只读 `wait_for_voice_turn`，监听 `voice_epoch_tx` 感知轮次结束并把 barge-in 取消转发至桌面 `withdraw`/`stop`，与交互式文字聊天彻底隔离。
