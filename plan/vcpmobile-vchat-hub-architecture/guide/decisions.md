# 架构决策账本（ADR）与 Magi 裁决原则

> 维护属性：**活态决策账本**（记录当前对齐的设计共识与取舍依据，随施工发现持续演进） · 最近核对：2026-12-29
>
> **演进约定**：除 `D1` 中的工作区/Git 硬边界外，本表所有架构与实现方案均为**当前工作基线（Working Baseline），而非不可变更的教条**。实际施工中若对照生产代码发现更优雅、更简洁或更高性能的做法，**应主动采用更优实现并回写本表**（涉及用户感知或跨阶段边界变化时先与用户同步），切忌为了死守旧结论去写绕弯的兼容代码。

---

## 1. 当前工作基线（Working Baseline）

| 编号 | 决策议题 | 当前共识与取舍 | 工程落点 |
| --- | --- | --- | --- |
| **D1** | **跨仓读写与提交权限（硬边界）** | 允许读写 `E:\VCPMobile` 与 `E:\VCPChat` **全仓**；允许按阶段/里程碑对双仓执行本地 `git commit`（精确暂存已核对的任务路径、保留无关改动、不用 `git add .`、未经指令不 `push`）；`E:\VCPToolBox` 严格只读 | 可直接演进 CDS 与 `Rust VCP Chat Core` 语义接口，并按验收里程碑独立固化双仓可恢复点 |
| **D2** | **VChat 运行形态与重构协同** | **形态 A（桌面端常驻运行）**，并与 VChat `Rust VCP Chat Core` 重构合流；不再改造旧 Electron JS 聊天执行链 | 省去一次性 JS 过渡胶水；桌面与手机实时同屏联动；核心脱离 Electron，协议天然兼容未来无头化 |
| **D3** | **双通道回退模型** | VChat WS 与 VCPToolBox 两条连接**天然独立**——连得上 VChat WS 走中枢，连不上自然回退本地直连 ToolBox，重连后经实时同步与 Outbox 自动收敛；全局搜索同理采用零开关自动分流（在线中枢全库 + 本机未同步增量归并，离线/超时自动秒回本机 FTS5） | 架构极简无冲突，不维护多余的“在线/离线档位”或“搜本机/搜桌面”切换开关 |
| **D0-Sync** | **旧同步插件处置方案** | 历经 Phase 1A 瘦身后，在 Step 1.5（Route A）已**直接卸载并彻底移除 `VCPMobileSync`**（将唯一活跃依赖 `archiveFence.js` 迁入 `modules/services/archiveFence.js`） | ✅ 已彻底清理（`25e159ab`）；VChat 侧不再存在任何 Wire 1.6 同步插件或过渡维护负担 |
| **D8** | **VChat 生态隔离与群模式白名单** | **P2 留在桌面端**：V工程、V桌面、`VCPHumanToolBox V2`、书签/`#seq`、Tavern 双库 UI、共笔文坊/Loom/V学术/副屏/游戏模式等不向移动端移植；CDS 目录与搜索出口对群模式采用**严格白名单**（仅放行 `''`/`sequential`/`naturerandom`/`invite_only`/`jev`） | 跳出上游不稳定外来 PR 的兼容循环，未来上游再新增奇异群模式默认不漏进移动端；在线态经 `chatCoreHost` 由桌面透明执行 |
| **D9** | **Widget / V组件协议方向** | 移动端 `<<<[WIDGET_PUSH]>>>` 与桌面 `<<<[DESKTOP_PUSH]>>>` 规划收敛统一子集协议 | 独立支线推进，不阻塞中枢主线 Step 0–5；Step 0 已完成解析层 `DESKTOP_PUSH` 轻量折叠 |
| **D10** | **中枢承载形态、单一数据索引与 Hub-Native Schema v5** | **CDS 单一索引（Hub-Native Schema v5 + 双水位列 + WAL 读写分离）+ VChat 根目录无状态 Rust 网关 + 一等托管服务**：`chatDataService/lifecycle.js` 已彻底移除 `schemaVersion` 硬校验（仅守 `protocolVersion: 3` + `capabilities`）；CDS 已升为 **Schema v5**（版本不匹配时自然重建一次性镜像库 + 清空旧 Tantivy 索引 + 刷新 `hub_epoch`），彻底删除 `sync.rs`/`sync_wire.rs`/`/v3/sync/*`、v1→v4 迁移 SQL、旧墓碑锁与 `topic_ordinal`/`config_hash`/`content_hash`/`message_hash`/`last_revision`/`indexed_at` 等旧同步字段，并将 `topics.change_seq`（目录元数据水位）与 `topics.msg_change_seq`（消息正文水位，导出 `messageChangeSeq`）拆离；在 `E:\VCPChat\rust_mobile_hub\` 建无状态网关（由 `modules/services/mobileHub/` 托管，`main.js` 仅少量挂载并原地接入 `chatCoreHost`） | 零重复库/日志表/监听器/全文索引，读写零阻塞、话题改名与顶部新建零误脏正文拉取；VChat 侧旧 Wire 1.6 已在 `25e159ab` + `ec8fa6dd` 彻底清净；本地产物加入 `.gitignore` |
| **D12** | **桌面黑箱原则：移动端不存压缩与托管 FC** | 桌面端在中枢模式下充当黑箱；移动端不存储 `contextCompaction` 与 `assistantSegments`（托管原生 FC），`projector.rs` 过滤桌面压缩检查点；离线模式维持现有原生组装逻辑 | 顺应“手机偏向陪伴、桌面偏向开发”的正交使用场景，大幅削减移动端数据模型与解析复杂度 |
| **D6** | **附件单向上传 + 按需下载 + 小眼睛 + 实时引用独立小表** | ① **手机 → 电脑（零孤儿原则）**：暂存选图时不提前上传（点 `×` 取消对桌面 0 写入）；仅真正发送后上传（在线乐观上屏后台上传再 `submit`，离线重连补传）；<br>② **电脑 → 手机**：不做自动回传，延续占位逻辑，点开后按需下载；<br>③ **实时引用（Q4-B）**：`isLiveReference: true` 经 `liveReferences` 独立落只读小表 `message_live_references`，附件区渲染只读路径芯片，不污染消息正文与 CAS；<br>④ **附件隐藏**：保留左上角 `hiddenInContext` 小眼睛开关 | 避免暂存取消留桌面孤儿与桌面大文件撑爆手机；实时引用与正文彻底解耦，后续编辑无需剥离前后缀 |
| **D14** | **Unified Outbox 写模型（Local-First）** | 仅活体对话流（`submit`/`stop`）在线直走桌面 `chatCoreHost`（发起前先 `flush_scope(topic)` 屏障）；所有常规非流式写操作（消息编辑/删除、附件小眼睛、话题建改删/归档/取消归档/**分支 `topic.branch`**/锁定与已读状态、Agent & Group 增删改等）不分在线离线统一先落本地 SQLite + 入 `outbox` 语义队列（在线 `<10ms` 自动冲刷，离线自然排队）。*(VCPMobile 归档 UI/列在 Step 4 补齐，Step 1 仅在出口过滤已归档话题。)* | 写路径减半、天然折叠连点乱序与在线/离线抢跑；Step 3 落地底座后 Step 4/5 直接复用；桌面按语义补丁 + 乐观锁执行，保护原生字段 |
| **D7** | **远程接入边界、桌面配置与缓存策略** | **D7-A + 复用 `AppData/settings.json`**：网络可达性由用户自备（LAN / Tailscale / WireGuard / 反代 HTTPS+WSS）；单端口 `:5976`（支持反代子路径前缀）+ HTTP Header `Authorization: Bearer <token>` + 常规 JSON `zstd`/`gzip` 压缩 + 单连接线速全量流 `POST /hub/bulk/messages`；桌面端复用 `AppData/settings.json` 4 字段（`mobileHubEnabled: false`、`mobileHubPort: 5976`、`mobileHubBindHost: "0.0.0.0"`、`mobileHubToken: ""`）；移动端 `ConfigDomain::Hub` 提供 `autoCacheHistory` 开关（按需懒拉 vs 后台自动全量纯文本镜像，附件仍按 D6 占位不回传）与“立即缓存全部历史”手动按钮 | 零内置中继、零多余配置文件；同时兼顾轻量化按需分页与线速全量离线镜像两种体验（共享同一套表与水位协议） |
| **D13** | **VCPMobile 数据库演进方式（VCPMobile 2.0 从零建库）** | **视作全新应用从零重写为单一 `0001_initial_schema.sql`**，彻底删除旧 `0001..0109` 迁移链、`bootstrap_fresh_install`、旧 `page_size` 迁移、旧库拦截检测与 `messages.sync_origin = 'legacy'`（`CHECK (sync_origin IN ('local', 'hub'))`，默认 `'local'`）；`db_manager.rs` 直接跑标准 `sqlx::migrate!("./migrations")`，后续 Step 3/4 增量迁移从 `0002_*` 起线性递增 | 零历史包袱、单文件权威 Schema、纯标准 `sqlx::migrate!` |
| **D15** | **共享历史层 × 侧端视角层解耦（`SurfaceSpec`）** | 桌面与手机是用途截然不同的两个侧端，中枢化只统一**历史消息层、多模态附件与防断流执行通道**，不强迫手机照搬桌面提示词或桌面 Tavern 规则。手机在线发起 `submit` 时**无状态上送轻量 `SurfaceSpec`**（含手机端算好的完整 `systemPrompt`——内含手机原生 `mobile_system_prompt`、`[[OneRing::AgentName::VCPMobile]]`、手机 `<system_metadata>`、`system_suffix`、语音策略与本地静态占位符——以及 `userPrefix`/`userSuffix`/`depthInjections`/`timeAnchoringV2`/`modelParams`）；桌面 `ChatCore`（`core/context/mod.rs`）取权威历史后切至 `SurfaceSpec` 视角组装并跳过桌宠/音乐/桌面 Tavern/工作区等桌面专属注入，不落盘桌面 `config.json`，不加临时契约补丁 | 在线与离线保持一致的手机特化人设与注入语义，OneRing 由后端原生解析生效；桌面零手机配置污染，天然支持多移动侧端并存 |
| **D16** | **彻底去兼容：先审概念本身，破除“不知庐山真面目”惯性** | **VCPMobile 2.0 永远视作全新应用，不存在“旧版本平滑升级”前提**。Agent 面对版本号迭代、迁移表、旧字段 fallback、遗留目录清理、过渡胶水时，**禁止只条件反射地删掉某个旧版本号分支却把整套迁移/版本兼容概念原样留着**——必须先退一步审问：**“这套机制本身是不是只为历史兼容而生？”** 若答案是肯定的，直接连根拔除（整表/整模块/整套概念一起删，如 1.x 配置搬运、v1 备份兼容、未上线过的前端热更新残留、CLI 账本 v1–v3 升级、旧 `VCPMobileSync`/CDS `/v3/sync/*`）。仅对**客观外部协议/数据边界**保留必要兼容（如外部旧版 VCPToolBox 服务端、桌面历史消息正文里的旧文本标记、上游 Electron ↔ CDS 现役 `protocolVersion: 3` 握手），双仓内部自有契约一律直奔终态、零兼容包袱 | 防止后续 Step 3–5 习惯性给新协议加 `v1/v2` 兼容壳或围绕已死概念堆代码，持续压低系统认知熵 |
| **D17** | **施工与验证铁律：先完整实施，再集中精简验证（同步 `AGENTS.md §5.1`）** | ① **禁止“写一行测一次”**：先完成当前逻辑切片的全部生产代码实施，过程纠错以源码审阅与轻量静态检查（`cargo check --locked` / `pnpm check`）为主，全部落位后在收口阶段**集中做一次**定向系统验证；<br>② **默认不新增测试，严控测试膨胀**：仅涉及**核心状态机、跨端协议契约、持久化/并发一致性、安全边界或真实 Bug 回归**时才允许补写极速毫秒级单测；普通业务、UI、胶水逻辑不得顺手加测试，严禁重型 mock、`sleep`、子进程自启与复读实现的镜像断言；<br>③ **随改随清 + 测试服从产品**：重构、替换或下线模块时同步删除对应旧测试、helper 与 fixture；生产代码与当前目标定义事实，绝不为迁就旧断言改写业务接口或保留兼容层 | 彻底根治“测半天拖垮节奏、满仓堆积垃圾单测”的问题，双仓核心测试保持秒级完成 |
| **D5** | **在线态端侧专有能力（语音通话 / QuickJS 插件 / CLI）** | **已拍板（A）**：语音音频采集/VAD/ASR/TTS 留手机端侧，LLM 随连接态自动走中枢或回退本地（共享历史 + 手机语音引导）；QuickJS 插件与 `VCPMobileCLI` 保持独立分布式 WebSocket 直连 VCPToolBox，与中枢天然正交 | ✅ Step 4 已落地 |
| **D4** | **离线并发冲突与失败回复回灌策略** | **已拍板（A + 失败消息全保留）**：活跃话题双端并发变动采用尾追合流（单调校准待追加消息时间戳防倒挂，不触发 `history_reset_seq`，Tantivy 增量追加），仅当桌面话题已归档或已删除时自动新建续聊话题迁移离线消息；离线失败/空回/中止的助手回复一律原样回灌桌面保留现场 | Step 5A 落位 |
| **D18** | **手机默认 Hub 架构 + 互斥「单机模式」开关（桌面保留服务端开关）** | **已拍板**：手机端撤掉过渡开关 `hub.enabled`，改为默认 Hub 架构 + 显式反向开关 `hub.standaloneMode`（默认 `false`）：非单机态一律正常记 `offline_outbox`（不做额外的首次认领扫库复杂度）；开启单机模式则彻底禁用 Hub 连接与 Outbox 记账（有他没我、有我没他）。VChat 桌面端保留 `mobileHubEnabled` 开关（空载仅 ~5–10 MB / 0% CPU，避免纯桌面用户弹 `0.0.0.0:5976` 防火墙警告且桌面开关不影响数据一致性） | Step 5 落位 |

---

## 2. 按步延迟拍板决策（Pending — 仅在到达对应 Step 前确认，不提前内耗）

| 编号 | 决策议题 | 备选方案与推荐 | 门禁步骤 |
| --- | --- | --- | --- |
| **D11** | **纯无头（无 Electron 主窗口）态单聊上下文压缩** | 已实核托盘隐藏（`mainWindow.hide()`）时 `webContents` 仍存活、自动压缩 100% 正常；`chatCoreHost.js:103-107` 仅在主窗真被销毁或崩溃瞬间触发。<br>**A（默认）**：托盘常驻即完全可用，0 侵入 VChat；<br>B（仅当未来做纯无窗口无头守护进程时）：下沉 `contextCompactionService` 到主进程或交 ToolBox `LOOP_CONTEXT_COMPACTION` 接管 | **仅未来无头化时再议（Step 0–5 无阻塞）** |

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
  - **严格按步切片、按步延迟决策（Step 0 → Step 5）**：先止血底线（Step 0）→ 只读中枢与去兼容重塑（Step 1 + 1.5）→ 附件打通（Step 2）→ 在线单聊（Step 3）→ 群聊与实体管理（Step 4）→ 离线回灌与拆除 Mobile 残余旧同步（Step 5）；每步独立闭环，随时可停，绝不 Big Bang；
  - **去兼容 + 先写后测**：绝不为不存在的历史版本、已下线的旧同步或假想迁移场景留任何兼容壳；先完整落位代码，再在收口阶段做一次精悍定向验证，随改随清旧测试，不为凑覆盖率制造噪音。
