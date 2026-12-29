# VChat Hub：同步落库、连续区间分页与双通道检索

总览、连接状态机、配置迁移与 IPC 列表见 `docs/VChat-Hub.md`；桌面端水位与网关协议见 `VCPChat/docs/VChat-Mobile-Hub.md`。本文给出移动端数据一致性、防空洞连续区间模型、流式全量消费与零开关双通道检索的实现约定。

## 1. 目录落库与生命周期规则（`hub/apply.rs`）

### `apply_bootstrap`（崩溃可重入）

- 按顺序分批提交（每批最多 `BOOTSTRAP_BATCH_SIZE = 250` 条），保证大目录同步期间 UI 读与本地写可穿插执行：先写全部存活 `agent`，再写全部存活 `group`（确保 `group_members` 校验能看到最新 Agent 存活态，且自动过滤本地已软删成员），再写全部存活非归档 `topic`。
- 最终单一事务原子完成四件事：
  1. 清理此前由中枢绑定（`remote_msg_count IS NOT NULL`）但不在本次快照中的孤儿话题（按下方软删/解绑规则处理）。
  2. 清理不在本次快照且名下已无存活本地话题的孤儿 Agent / Group（连带清理对应头像）。
  3. 对账全部头像元数据，移除快照内已无头像的本地记录，收集需要下载的目标列表。
  4. **仅在最后提交 `hub_sync_state`**（`hub_epoch`、`last_applied_seq`、`last_bootstrap_at`、`hub_url_fingerprint`、`protocol_version`）。中途崩溃或断电后重启时本地水位未推进，下次上线会干净重跑。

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
| 命中 `active_generations` 或 `has_pending_outbox == true` | 跳过 | 不动 | 不动 | 不动 | 不动 |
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

`chat_window.rs::window_projection` 在进入 SQLite 读事务前调用 `HubConnectionManager::ensure_window_ready`，覆盖全部 6 种窗口读模式：

| `WindowEnsureMode` | 触发条件与请求策略 |
|---|---|
| `Open { anchor_id, limit }` | 带 `anchor_id` 且本地缺失时走 `Around(12, 8)`；无锚点走尾段检查（`ensure_tail_ready`） |
| `Latest { limit }` | 走 `ensure_tail_ready`：若尾段已覆盖 `remote_msg_count - 1` 且 `last_synced_seq >= remote_change_seq` 直接命中本地；若已缓存尾段且缺口 `<= 30`（`SINCE_SEQ_MAX_GAP`）走 `since_seq` 轻量增量；否则走 `mode=latest`（同事务顺手清理残留 `'legacy'` 行） |
| `Older { before_ordinal, limit }` | 定位当前所在连续区间 `seg`：若 `seg.lo == 0` 已到顶直接满足；否则请求 `before_ordinal = seg.lo`（按 `DEFAULT_PAGE_LIMIT = 30` 摊销前端微滚） |
| `Newer { after_ordinal, limit }` | 定位当前所在连续区间 `seg`：若 `seg.hi + 1 >= remote_msg_count` 已到底直接满足；否则请求 `after_ordinal = seg.hi` |
| `Around { anchor_id, before, after }` | 本地已存在则满足；否则请求 `around_msg_id`（`404` 返回 `AnchorNotFound`） |
| `Reconcile { follow_latest, pinned, anchor_id, limit }` | **中段保护**：若 `(pinned || anchor_id.is_some()) && last_synced_seq == 0`，直接返回 `SkippedMidHistory`，绝不以 `since_seq=0` 冲毁用户阅读位置；`follow_latest` 走尾段检查；其余在 `0 < last_synced_seq < remote_change_seq` 时带 `tail_hi` 走 `since_seq` |

### 关键分页守卫

- **空页有界续翻（`MAX_EMPTY_FILTER_PAGES = 5`）**：若整页原始消息均被 `projector.rs` 过滤（返回空 `messages` 但 `rangeStart`/`rangeEnd` 有效），分页器自动合并已扫过的空区间并沿当前方向续翻，最多 5 页，覆盖 `Older`、`Newer` 与 `Latest`（向前补翻）。
- **`since_seq` 写保护**：仅写入落入现有已加载区间内的修改行，以及当 `tailContiguous == true` 时位于 `cur_tail_hi` 之后的新增尾行；若服务端返回 `tooManyChanges: true` 或 `tailContiguous == false`，清空远端缓存并自动回退 `mode=latest`。
- **历史重置自愈**：任一分页响应触发 `historyReset`、`historyResetSeq > last_synced_seq` 或 `historyRevision` 不匹配时，原子清空远端缓存并重置区间与水位，再按当前视图重拉（`Around` 锚点若已消失则回退 `Latest`）。
- **搜索锚点预水合**：`chat_navigation.rs::resolve_target` 在判定目标消息缺失前先调用 `ensure_anchor_hydrated`（`before=12, after=8`），避免跨话题跳转到未缓存的桌面搜索命中时误报 `NavigationResult::Missing`。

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

## 5. 线速流式全量缓存（`hub/bulk.rs`）

手动一键全量缓存与 `autoCacheHistory` 后台镜像共用 `run_bulk_cache` 单流管线：

```text
find_pending_bulk_topics (<1ms)
  → POST /hub/bulk/messages { mode: "topics", topics: [...] }
  → reqwest::bytes_stream()
  → StreamingNdjsonDecoder (识别 zstd 魔数 28 B5 2F FD，64 KiB 缓冲，32 MiB 单行上限)
  → tokio::sync::mpsc::channel(8) 背压
  → 批量 SQLite 写入（2,500 行/tx，DbState::write_transaction("hub.bulk")，零 render_cache 预编译）
```

- **待补话题筛选**：查询所有 `deleted_at IS NULL AND remote_msg_count IS NOT NULL` 的话题，按 `remote_last_message_at DESC` 排序，挑出未满载（`!is_fully_loaded`）或落后水位（`last_synced_seq < remote_change_seq`）的话题列表。
- **增量 `zstd` 帧解码**：`StreamingNdjsonDecoder` 根据前 4 字节自动识别原始 `zstd` 流或明文 NDJSON，支持多帧拼接；通过维护 `zstd_frame_remaining`（检测到魔数置 `1`，随 `run_on_buffers` 更新）区分正常帧结束（`0`）与半途截断（非 `0` 报错），避免帧完成后继续抽空误判截断。
- **防幽灵与原生断点续传**：
  - 收到 `TopicStart` 时先清理该话题旧远端缓存行（保留 `'local'` 与 `active_generations`）并归零 `loaded_ranges_json` 与 `last_synced_seq`，确保桌面已删除消息不会在重镜像后残留为幽灵行。
  - 消息累积至 `2,500` 条即执行一次 `hub.bulk` 事务写入（不预编译 `render_cache`），内存占用恒定。
  - 收到 `TopicEnd` 时冲刷尾批消息，原子写入最终 `loaded_ranges_json`（覆盖 `[[0, N-1]]`）、`remote_revision`、`remote_msg_count` 与 `last_synced_seq = topic_seq` 并重算活动度。任意时刻取消或断网，已完成的话题永久保留进度，下次触发仅续传剩余话题。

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
