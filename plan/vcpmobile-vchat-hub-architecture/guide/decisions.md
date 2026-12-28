# 架构决策账本（ADR）与 Magi 裁决原则

> 维护属性：**活态决策账本**（每项重大决策拍板后立即更新至此，严禁在任务文档中擅自推翻已锁定结论） · 最近核对：2026-12-29

---

## 1. 已锁定决策（Locked — 严禁擅自推翻）

| 编号 | 决策议题 | 拍板结论（2026-12-25） | 工程约束后果 |
| --- | --- | --- | --- |
| **D1** | **跨仓读写与提交权限** | 允许读写 `E:\VCPMobile` 与 `E:\VCPChat` **全仓**（以新增语义化接口为主、按阶段推进）；**允许按阶段/里程碑对双仓执行本地 `git commit`**（仅精确暂存已核对的任务路径、保留无关改动、严禁 `git add .`、未经明确指令不得 `push`）；`E:\VCPToolBox` 保持严格只读 | 可直接演进 CDS 与未来 `Rust VCP Chat Core` 语义接口，并按验收里程碑独立固化双仓可恢复点 |
| **D2** | **VChat 运行形态与重构协同** | **形态 A（桌面端常驻运行）**，并与 VChat `Rust VCP Chat Core` 重构合流；**不再改造旧 Electron JS 聊天执行链** | 省去全部一次性 JS 过渡胶水；桌面与手机实时同屏联动；因核心逻辑脱离 Electron，协议天然兼容未来无头化 |
| **D3** | **双通道回退模型** | VChat WS 与 VCPToolBox 两条连接**天然独立**——连得上 VChat WS 走中枢，连不上自然回退本地直连 ToolBox，重连后经实时同步与 Outbox 自动收敛 | 架构极简无冲突，不维护多余的“只读模式 / 强制离线档位”开关 |
| **D0-Sync** | **旧同步插件处置方案** | **方案 A（原地大减法重构）**：彻底砍掉非 CDS（Legacy）模式，拔除 `better-sqlite3` / `chokidar`，先把纯 CDS 同步模块重构至高置信度，再构建中枢 | ✅ 已在 Phase 1A 及 `fc6ccca8` 落地（见 [Phase 1A 重构方案](../tasks/phase-1a-sync-plugin-refactor/同步插件史山盘点与大减法重构方案.md)） |
| **D8** | **VChat 生态兼容红线（2026-12-28）** | **P2 永久隔离**：V工程、V桌面、`VCPHumanToolBox V2`、书签/`#seq`、Tavern 双库 UI、共笔文坊/Loom/V学术/副屏/外设 Sidecar 等全部永久隔离在桌面端 | 彻底跳出上游不稳定外来 PR 的兼容循环；在线态经 `chatCoreHost` 由桌面透明执行，移动端只守 P0 数据底线与 P1 轻量折叠（见 [vchat-gap-inventory.md](./vchat-gap-inventory.md)） |
| **D9** | **Widget / V组件协议方向（2026-12-28）** | **计划统一子集**：移动端 `<<<[WIDGET_PUSH]>>>` 与桌面 `<<<[DESKTOP_PUSH]>>>` 规划收敛统一子集协议 | 列为独立支线推进，不阻塞中枢主线 Step 0–5；Step 0 先在移动端解析层做 `DESKTOP_PUSH` 轻量折叠 |
| **D10** | **中枢承载形态、单一数据索引与旧同步清扫（2026-12-28 修订）** | **CDS 单一索引（Watermark 水位列 + WAL 读写分离）+ VChat 根目录无状态 Rust 网关 + 一等托管服务**：复用 `rust_chat_data_service` 唯一的 `chat_data.sqlite3`（保持 `PROTOCOL_VERSION = 3` / `SCHEMA_VERSION = 3` 不变）与 `notify`/Tantivy（既有 4 表内置单调 `change_seq` 水位列 + `topics` 预聚合与 `is_sidechat`/`is_archived` + WAL 独立只读连接 + `src/hub_feed.rs` 目录级增量，**不建第二份 `mobile_hub.sqlite3`，也不建 `hub_change_log` 日志表**）；在 `E:\VCPChat\rust_mobile_hub\` 新建无状态对外网关（产物至 `modules/services/mobileHub/bin/`，由 `modules/services/mobileHub/` 托管，`main.js` 仅增 ~15 行挂载并原地接入 `chatCoreHost`/`pluginAgentOperationService`）；**CDS `sync.rs` / `sync_wire.rs` / `/v3/sync/*` 与旧 `VCPMobileSync` 标为 `0%` 置信度：过渡期不依赖不修补，Step 5 解耦 `storage.rs`/`ingest.rs` 与 `archiveFence.js`/`DeleteExecutor` 后彻底清扫删除** | 零重复库/日志表/监听器/全文索引，读写 0 阻塞、未打开话题 0 正文流量；根目录一等服务彻底脱钩旧插件、原地直连 `chatCoreHost`，且确保 Step 5 把双仓旧 Wire 1.6 垃圾彻底打扫干净；产物 `.gitignore` 本地构建不胀大 Git |
| **D12** | **桌面黑箱原则：移动端不存压缩与托管 FC（2026-12-28）** | 桌面端在中枢模式下充当**完整黑箱**；移动端**不支持/不存储** `contextCompaction` 与 `assistantSegments`（托管原生 FC），离线模式维持现有原生组装逻辑 | 顺应“手机偏向陪伴、桌面偏向开发”的正交使用场景，大幅削减移动端数据模型与解析复杂度；中枢仅在出口做轻量可读投影，手机端保持极简 |
| **D6** | **附件单向上传 + 纯占位按需下载 + 小眼睛隐藏（2026-12-28 已锁定）** | ① **手机 → 电脑（零孤儿原则）**：**暂存选图时不提前上传**（点 `×` 取消对桌面 0 写入）；仅在**真正发送消息后**触发上传——在线态 UI 乐观上屏不阻塞，后台先上传该条消息附件再接 `ChatCore submit`；离线态先本地发 ToolBox，重连中枢后后台静默补传已发出消息的附件；<br>② **电脑 → 手机**：**拒绝任何自动回传**，延续现有轻量占位逻辑，仅在用户**点开后按需下载**；离线接续维持诚实注入桌面附件占位提示；<br>③ **附件隐藏**：新增 `hiddenInContext` 支持，在移动端附件卡片**左上角添加小眼睛开关** | 彻底避免“暂存点 `×` 取消在桌面 `UserData/attachments/` 留下孤儿垃圾”以及“桌面海量文件撑爆手机”；零后台下行流量浪费，又补齐跨端附件显隐体验 |
| **D14** | **Unified Outbox 写模型（Local-First，2026-12-28 已锁定）** | 仅活体对话流（`submit`/`stop`）在线直走桌面 `chatCoreHost`（发起前先 `flush_scope(topic)` 屏障）；所有常规非流式写操作（消息编辑/删除、附件小眼睛、话题建改删/归档/取消归档/**分支 `topic.branch`**/锁定与已读状态、Agent & Group 增删改等）**不分在线离线，统一先落本地 SQLite + 进 `outbox` 语义队列**（在线 `<10ms` 自动冲刷，离线自然排队）。*(注：VCPMobile 当前尚无话题归档表列/IPC/UI——Step 1 由 CDS `topics.is_archived` 过滤与 `hub_apply` 隐藏/恢复清理闭环且不在 `0109` 提前建死列，Step 4 补齐 `0110+`、`GET /hub/archived-topics`、归档 UI 与 Outbox 能力。)* | 写路径代码减半、天然折叠连点乱序与在线/离线抢跑；Step 3 落地底座后 Step 4/5 直接复用，离线编辑/建话题/归档/分支自动闭环；桌面仍按语义补丁 + `ChatCore` 乐观锁执行，绝不覆写原生字段 |
| **D7** | **远程接入边界与桌面配置载体（2026-12-29 已锁定）** | **D7-A + 复用 `AppData/settings.json`**：网络可达性由用户自备（LAN / Tailscale / WireGuard / 反代 HTTPS+WSS）；单端口 `:5976`（支持反代子路径前缀）+ HTTP Header `Authorization: Bearer <token>`；桌面端直接复用 `AppData/settings.json` 4 字段（`mobileHubEnabled: false`、`mobileHubPort: 5976`、`mobileHubBindHost: "0.0.0.0"`、`mobileHubToken: ""`，首次启用自动生成随机令牌，不单建 `mobile_hub.json`）；移动端独立 `ConfigDomain::Hub` | 零内置中继、零多余配置文件；复用 `appSettingsManager` 原子写/热重载与桌面设置页直连；`ConfigDomain::Hub` 与旧 `Sync` 域隔离，Step 5 零迁移 |
| **D13** | **VCPMobile 数据库演进方式（2026-12-29 已锁定）** | **方案 A（增量迁移 `0109_hub_foundation.sql`）**：保留用户全部本地历史、音色、群组本机配置及 `0108` 小眼睛标记，旧 Wire 1.6 过渡期无损共存；待 Step 5 删完旧同步后再按需收口 Baseline v3 | 零清库成本与搬运风险；新装与存量升级自动应用 `0109` |
| **D15** | **共享历史层 × 侧端视角层解耦（`SurfaceSpec`，2026-12-29 已锁定）** | 桌面与手机是用途截然不同的两个侧端，中枢化只统一**历史消息层、多模态附件与防断流执行通道**，绝不强迫手机照搬桌面提示词或桌面 Tavern 规则。手机在线发起 `submit` 时**无状态上送轻量 `SurfaceSpec`**（含手机端算好的完整 `systemPrompt`——内含手机原生 `mobile_system_prompt`、`[[OneRing::AgentName::VCPMobile]]`、手机 `<system_metadata>`、`system_suffix`、语音策略与本地静态占位符——以及 `userPrefix`/`userSuffix`/`depthInjections`/`timeAnchoringV2`/`modelParams`）；桌面 `ChatCore`（`core/context/mod.rs`）取权威历史后切换到 `SurfaceSpec` 视角组装并跳过桌宠/音乐/桌面 Tavern/工作区等桌面专属注入，**绝不落盘桌面 `config.json`，不使用 `[[OneRing临时契约]]` 补丁** | 在线与离线保持 100% 统一的手机特化人设与注入语义，OneRing 由后端原生解析生效；桌面零手机配置污染，天然支持多移动侧端并存；`ChatCore` 仅需几十行纯函数分支，对桌面原有夹具 0 影响 |

---

## 2. 按步延迟拍板决策（Pending — 仅在到达对应 Step 前确认，不提前内耗）

| 编号 | 决策议题 | 备选方案与推荐 | 门禁步骤 |
| --- | --- | --- | --- |
| **D11** | **纯无头（无 Electron 主窗口）态单聊上下文压缩** | 已实核托盘隐藏（`mainWindow.hide()`）时 `webContents` 仍存活、自动压缩 100% 正常；`chatCoreHost.js:103-107` 仅在主窗真被销毁或崩溃瞬间触发。<br>**A（默认）**：托盘常驻即完全可用，0 侵入 VChat；<br>B（仅当未来做纯无窗口无头守护进程时）：下沉 `contextCompactionService` 到主进程或交 ToolBox `LOOP_CONTEXT_COMPACTION` 接管 | **仅未来无头化时再议（Step 0–5 无阻塞）** |
| **D5** | **在线态端侧专有能力（语音通话 / PluginHost / CLI）** | **A（推荐）**：语音音频 IO 留手机、LLM 可选走中枢；手机插件经 Distributed Node 挂回 ToolBox<br>B：语音与手机端工具始终直连 ToolBox，仅文字聊天走中枢 | **Step 4 启动前** |
| **D4** | **离线并发冲突策略**（断网期间手机与电脑改了同一话题） | **A（推荐）**：活跃话题经 `ChatCore /v1/chat/history` 按 ID 尾追合流，仅对已归档/删除话题自动分叉为新分支<br>B：只要离线期间桌面也变动过就一律自动分叉 | **Step 5 启动前** |

---

## 3. Magi 三贤者长期裁决原则

后续每个具体任务规划在制定方案前，均须对照以下三方基线复核：

- **Melchior（逻辑与系统）**：
  - 全部历史写入必须收敛至 `ChatCore`（`submit` / `history` 乐观锁），杜绝绕过话题所有者的直写盘竞态与 `isLiveReference` 反向擦除；
  - 桌面端坚守单一事实源（复用唯一 `chat_data.sqlite3` 实体表内置单调 `change_seq` 水位列 + WAL 读写连接分离 + 目录级增量），`rust_mobile_hub` 保持无状态纯网关与投影，零双库漂移与写放大。
- **Balthasar（直觉与美学）**：
  - 消灭手动同步仪式感；切网/离线遵守 UI 美学宪法——**不弹侵入式模态框**，仅以顶部 6px 语义圆点反馈状态，点击按需展开轻量状态卡；
  - 首次接入支持零本地 ToolBox 配置即刻开聊，离线配置降级为按需备援。
- **Casper（务实与交付）**：
  - **严格按步切片、按步延迟决策（Step 0 → Step 5）**：先止血底线（Step 0）→ 只读中枢免手动同步（Step 1）→ 附件打通（Step 2）→ 在线单聊（Step 3）→ 群聊与实体管理（Step 4）→ 离线回灌与删旧同步（Step 5）；每步独立闭环，随时可停，绝不 Big Bang；
  - 过渡期保留旧 `/ws-sync` 正常运转，直到 Step 5 全链路跑通后再一刀清理旧 Wire 1.6 代码。
