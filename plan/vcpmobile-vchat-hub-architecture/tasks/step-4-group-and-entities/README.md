# Step 4：在线群聊 / JEV + 实体与话题管理 + 归档与分支

> 规划状态：**待拍板（与 Step 3 合并审阅）** · 2026-12-29
>
> 代码基线：`E:\VCPChat`（`6cdbda79`）· `E:\VCPMobile`（`74b0422c`，开发期表结构统一改 `0001_initial_schema.sql`）

---

## 1. 这一步要做成什么程序？

一句话：**让手机的群聊（含 JEV 裁判）在线直走桌面 `ChatCore`，把角色/群组/话题的建改删、分支、归档、换头像全部接进 Step 3 的统一 Outbox，并补齐手机一直缺失的话题归档功能。**

拆开看，只做 **4 件事**：

1. **在线群聊与 JEV 接管**：白名单群（`sequential` / `naturerandom` / `invite_only` / `jev`）在 `HubOnline` 时直走桌面 `ChatCore` 执行，支持邀人发言、发起/继续 JEV、单人重做、按层停止（停单人 / 停本轮 / 停全部），双端同屏看群聊轮次与跳字；顺手给手机离线模式补齐 `#568` 点名过滤。
2. **实体 / 话题全量 CRUD + 分支接入 Outbox**：角色、群组、话题的新建/修改/删除、头像上传、已读/锁定切换、**话题分支（`topic.branch`）**全部复用 Step 3 的 `offline_outbox`——本地 0ms 生效，后台沿既有 `stdin`/`stdout` 管道直调桌面主进程 `MobileHubFacade` 句柄落盘并实时刷新桌面界面。
3. **补齐手机缺失的话题归档功能**：修复桌面 CDS 冷启动不索引旧归档话题的盲区，手机端在 `0001_initial_schema.sql` 补上 `is_archived` / `archived_at`、话题菜单增加归档/恢复、提供轻量折叠归档区，支持只读预览与一键取消归档。
4. **收口 D5（语音通话 / QuickJS 插件 / Mobile CLI）**：确认三类端侧能力与中枢的最终边界——分布式插件与 CLI 天然直连 VCPToolBox 零冲突；语音通话单聊/群聊仅补 2 个小接缝即可无感走中枢。

> **不在 Step 4 做的事**：离线整轮对话的回灌合流（`turn.append`）与彻底删除手机端旧 `vcp_modules/sync/` 模块（留待 Step 5 终局清扫）。

---

## 2. 一眼看懂两条核心链路

### 链路 A：在线群聊 / JEV（零 Node 中转，直连回环 CDS）

```mermaid
sequenceDiagram
    participant U as 手机界面 (Vue)
    participant M as 手机 Rust 核心
    participant G as 桌面网关 (rust_mobile_hub)
    participant C as 桌面核心 (ChatCore)
    participant E as 桌面主进程 (chatCoreGroup.js)

    U->>M: 1. 发群消息 / 邀成员 / 发起或继续 JEV
    M->>G: 2. 冲刷 Outbox → POST /hub/chat/submit (群参数)
    G->>C: 3. 回环直调 ChatCore /v1/chat/submit
    C-->>E: 4. JEV 需裁决时自动经 /v1/chat/host 推给 chatCoreGroup
    E-->>C: 5. 裁决完毕回传发言计划 (POST /v1/chat/prepared)
    C-->>G: 6. /v1/chat/view 推送 round 状态 + 各成员流式回复
    G-->>M: 7. /ws-hub 推 group_round + turn_delta (带 speaker)
    M-->>U: 8. 喂入 AuroraBuffer → 渲染群状态栏与气泡
```

### 链路 B：实体 / 话题 CRUD、分支与归档（复用既有 `stdin`/`stdout` 管道直调主进程句柄）

```mermaid
flowchart LR
    A["手机新建/改/删角色·群·话题<br/>或创建分支·归档·换头像"] --> B["立刻写本地 SQLite<br/>(0ms 反馈)"]
    B --> C["同事务入 offline_outbox"]
    C --> D["网关沿既有 stdin/stdout 管道<br/>发 host_call 给主进程 MobileHubFacade"]
    D --> E["主进程直接调用现成句柄<br/>(agent/group/topic/archiveHost)"]
    E --> F["通知桌面窗口实时刷新<br/>(sidebar / 话题列表 / 话题库)"]
    E --> G["CDS 监听磁盘自动推进 change_seq<br/>回推其他客户端收敛"]
```

---

## 3. 这次摸底提前挖出的 3 个关键发现（早发现早省事）

1. **群聊 / JEV 直连回环 CDS，管理操作复用既有管道，零额外内部服务器**：实核 `main.js` 与 `chatCoreGroup.js` 后确认，群聊命令直接发回环 CDS 即可自动触发 JEV 裁决与材料提取；实体/话题/归档则复用 Step 1 本来就建好的 `stdin`/`stdout` NDJSON 私有管道（加 `host_call` / `host_result` 帧），由主进程里的 `MobileHubFacade` 原地直调主进程句柄，**不另起内部 HTTP 服务或新端口**。
2. **手机 `group_local_settings.chatMode` 是老同步遗留的分裂包袱**：当年因为 Wire 1.6 同步 DTO 扛不住 `modeSettings`，手机把群模式和 JEV 参数拆到了纯本地的 `group_local_settings`，导致与 `groups.mode` 分裂；现在进入中枢时代，若不统一，在线群聊就会出现“手机显示邀人模式、桌面却在跑 JEV”的精分（见下面 **Q1**）。
3. **桌面 CDS 冷启动时会漏掉历史已归档话题**：目前 CDS 启动建库只扫 `config.topics`，不读 `config.archivedTopics`，导致新建/重建库后看不到以前归档的话题。Step 4 顺手补上扫描 `archivedTopics` 元数据，彻底闭环。

---

## 4. 文档导航

| 文档 | 内容 | 适合什么时候看 |
| --- | --- | --- |
| [01-桌面端改造.md](./01-桌面端改造.md) | 群聊/JEV 复用 CDS、既有管道直调主进程句柄与桌面刷新、CDS 补齐归档索引 | 评审桌面侧改动边界 |
| [02-移动端改造.md](./02-移动端改造.md) | 在线群聊/JEV + `#568`、全量实体/分支接 Outbox、归档 UI、D5 收口 | 评审手机侧体验与交互 |
| [03-接口与数据契约.md](./03-接口与数据契约.md) | 新增 REST/WS 帧、Outbox 新增 `op_type`、`0001` 归档列与施工拆分 | 编码与验收时查阅 |

---

## 5. 需要你拍板的 6 个问题（含 D5）

每项已结合双仓实测给出推荐方案，可与 Step 3 的 Q1–Q6 一起确认。

### Q1 · 手机 `group_local_settings`（群模式 / JEV 参数）还要继续本地隔离，还是直接并入共享群配置？
- **背景**：手机现在把 `chatMode`、`speakerOrder`、`modeSettings.jev`、`contextMessageWindowSize` 藏在 `group_local_settings` 里不同步；但中枢在线群聊时，桌面按 `AgentGroups/<id>/config.json` 里的 `mode` 和 `modeSettings` 执行，两边不同步必然错位。
- **推荐方案 A（彻底统一，删掉 `group_local_settings` 分裂）**：顺应 VCPMobile 2.0 零兼容原则，让群模式、发言顺序、JEV 参数、上下文窗口与桌面**完全双向共享同步**（直接并回 `groups` 表与 Outbox），删掉当年为迁就 Wire 1.6 才拆出的 `group_local_settings` 历史包袱。
- **备选方案 B（继续保留本地分裂）**：离线看 `group_local_settings`，在线临时改读桌面的 `groups.mode`（同一个群在线/离线两套模式，认知负担重）。

### Q2 · 在线群聊的提示词与上下文注入，是复用桌面群设置还是透传手机 `injectionRules`？
- **背景**：桌面 `core/context/group.rs` 已经不注音乐、桌宠和 V工程，只用成员的 `systemPrompt` + `groupPrompt` + `global/group` 范围的 Tavern 规则。
- **推荐方案 A（统一复用 Step 3 的 `SurfaceSpec.injectionRules`）**：在线群聊同样传手机 `scope ∈ {'global','group'}` 的 `injectionRules`（语音群聊顺手附 `depth=0` 语音引导），并跳过桌面 Canvas/Workspace；成员人设默认走桌面权威 `member.systemPrompt`（若某成员在手机填了专属 `mobile_system_prompt` 可选覆盖）。单聊/群聊一套心智。
- **备选方案 B（群聊完全黑箱走桌面）**：群聊提交不传 `SurfaceSpec`，完全按桌面群设置组装。

### Q3 · 话题分支（`topic.branch`）在离线未拉全历史时怎么处理？
- **背景**：实核手机现行 `create_topic_branch_in_db` 会无脑只复制本地已缓存的几页消息——如果这个话题在手机上只缓存了最近 30 条，离线点分支会静默丢掉前面几百条。
- **推荐方案 A**：
  - **在线时**：直接发语义指令 `topic.branch { sourceTopicId, upToMsgId, newTopicId, title }` 给桌面，由桌面从完整权威 `history.json` 无损分叉（哪怕手机只拉了尾页也 100% 完整）；
  - **离线且未拉全历史时**（`loaded_ranges_json` 未覆盖到 `0`）：明确弹窗告知“离线状态下仅能基于已缓存消息分支，或待连接中枢后完整分支”，不静默丢数据。
- **备选方案 B**：离线未拉全历史时直接禁用“创建分支”按钮，等连上中枢再创建。

### Q4 · 归档话题的查看方式与界面入口
- **查看深度**：
  - **推荐 A（目录列表 + 按需只读预览 + 一键取消归档）**：CDS 索引归档话题元数据，手机只拉归档目录（不把归档消息全量灌进手机 SQLite 占空间）；点开某条归档话题时按需拉取只读预览，支持一键“取消归档”恢复到活跃列表。
  - **备选 B（仅列表 + 取消归档，不支持归档态预览）**：想看内容必须先取消归档。
- **UI 入口位置（遵守 UI 美学宪法）**：
  - 长按话题菜单中在“删除话题”上方增加 **`归档话题` / `取消归档`**；
  - 归档列表入口：推荐放在**话题列表底部一条紧凑可折叠分隔行 `已归档 · <数量>`**（与现有 `置顶 / 其他话题` 样式统一，零额外顶栏占位、零弹窗、零毛玻璃）。

### Q5 · 手机端锁定（`locked`）与桌面端删除保护（`deleteProtected`）怎么对齐？
- **背景**：桌面端已经用 `topic.marker.deleteProtected` 替代了旧的 `topic.locked` 字段；手机端界面上还有“锁定话题/解锁话题”开关。
- **推荐方案 A（语义对齐）**：手机的“锁定话题”直接映射到桌面的 `topic.marker.deleteProtected`（双向同步保护，防止手机锁了的话题在电脑被误删，反之亦然）；旧 `locked` 冗余语义不再分裂维护。
- **备选方案 B**：继续只同步旧 `locked` 布尔值，不关联桌面的 `deleteProtected`。

### Q6 · D5 拍板：端侧专有能力（语音通话 / QuickJS 插件 / Mobile CLI）在线边界
- **源码核实结果**：
  - **QuickJS 插件 & `VCPMobileCLI`**：本身已经通过独立分布式 WebSocket 直连 VCPToolBox，**和 VChat 中枢 100% 正交**——连中枢聊天时 VCPToolBox 照常回调手机插件和 CLI，不需要经过中枢。
  - **语音通话（单聊 & 群聊）**：音频采集、VAD、ASR、TTS 全留手机端侧；LLM 生成复用 `agent/group_chat_application_service`，只需把 `freeze_chat_connection` 下沉到 `LocalDirectBackend` 并确保 `RequestOutput` 在 `stream_channel == None` 时也投递给 `voice_service`，**语音通话就天然支持走中枢（在线共享历史 + 手机语音引导）和离线回退本地**！
- **推荐方案 A（即原 D5-A）**：语音音频留端侧、LLM 随连接态自动走中枢或回退本地；QuickJS 插件与 CLI 保持现有独立分布式直连 VCPToolBox，不经过中枢。
- **备选方案 B**：语音通话始终强制直连本地 ToolBox，仅文字聊天走中枢。
