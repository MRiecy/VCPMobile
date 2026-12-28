# VCPChat（`0a1e492c`）× VCPToolBox × VCPMobile 全量差异与兼容边界摸底

> 维护属性：**活态参考文档**（双仓大版本合并时更新） · 核对基准：2026-12-28
>
> 代码基线：`E:\VCPChat`（合并 `origin/main` `41464eb6` 后本地 `0a1e492c`，含 PR `#576` `Rust VCP Chat Core` 及最近 60 个合并 PR `#514`–`#587`）、`E:\VCPMobile`、`E:\VCPToolBox`（只读）。

---

## 1. 先破误区：VCPMobile 已有底座 vs 真正高危断层

### 1.1 VCPMobile 已经具备的能力（不要重复造轮子）

- **图表渲染**：已升级至 `pele@1.9.0`（[package.json](../../../package.json)、[mermaidRenderer.ts](../../../src/features/chat/utils/mermaidRenderer.ts)），仅缺桌面可选的自动修图 `peleRepair.js`。
- **HumanTool 协议**：[human_tool.rs](../../../src-tauri/src/vcp_modules/infra/human_tool.rs) 已完整实现 `POST /v1/human/tool`（支持 `PORT + 2` 推导、反代同源路径与独立 `human_tool_token`），并已接入论坛发帖（[forum_service.rs](../../../src-tauri/src/vcp_modules/forum/forum_service.rs)）。
- **时间绑定扩展**：[vcp_client.rs](../../../src-tauri/src/vcp_modules/infra/vcp_client.rs) 已发送 `vcpchatExtensions`（`schemaVersion: 1`、`hash_only`、`messageTimestampBindings`）。
- **协议块与本地工具循环**：[content_parser.rs](../../../src-tauri/src/vcp_modules/chat/content_parser.rs) 已支持 `JevToolUse`、`DiaryUpdate`、`ToolCallSummary`、`RoleDivider`、`VoiceGuidance`、`ButtonClick` 及带 `+08:00` 偏移的 `VCP_TOOL_BATCH_START/END`；[local_tool_loop.rs](../../../src-tauri/src/vcp_modules/chat/local_tool_loop.rs) 已有本地 QuickJS 原生 `tool_calls` 支持；[TurnJumpRail.vue](../../../src/features/chat/components/TurnJumpRail.vue) 已有提问跳转导轨。
- **附件状态升级接缝**：[file_manager.rs](../../../src-tauri/src/vcp_modules/infra/file_manager.rs)（L1076）在注册 CAS 文件时已具备将存活 `desktop_only` 原子升级为 `ready` 的机制。

### 1.2 摸底发现的 4 个跨端数据断层（及 D10/D12/Step 0 处置结论）

1. **反向同步永久擦除桌面实时引用**：移动端若编辑带桌面 `isLiveReference: true`（`hash: null`）附件的消息并回推，`E:\VCPChat\rust_chat_data_service\src\sync.rs:1697-1755` 的 `merge_mobile_attachments` + `merged.remove("attachments")` 会永久删除桌面原消息的实时引用附件。*(处置：D10 已将 `sync.rs` 标为 `0%` 置信度，过渡期新中枢不依赖它并在 Step 1 出口独立投影实时引用，Step 5 彻底清扫删除 `sync.rs`/`sync_wire.rs`/`/v3/sync/*`。)*
2. **旧同步写入直接绕过 `ChatCore` 事务锁**：`/v3/sync/messages/push`（`sync.rs:1933`）直接 `write_history_atomic` 写盘，绕过 Rust Chat Core 话题单所有者，不遵守 `hold` 租约与流式锁，也不发视图 `changes` 通知桌面窗口刷新。*(处置：Step 3–5 全部写操作改走 `chatCoreHost` / `ChatCore /v1/chat/history` 乐观锁。)*
3. **上下文压缩检查点断层**：桌面写入 `history.json` 的 `contextCompaction` 检查点在旧同步下会被剥离元数据，若原样灌入手机离线直连会炸穿上下文。*(处置：按 D12 桌面黑箱原则，移动端不存储压缩状态，由 `rust_mobile_hub` 在 Step 1 出口过滤损坏检查点并做精简只读投影。)*
4. **托管原生 FC（`assistantSegments`）与附件/工具隐藏**：开启 `hostedNativeFc: "vcptools-v1"` 后的结构化 `tool_calls` 仅存于 `assistantSegments`（按 D12 由 `rust_mobile_hub` 出口轻量投影，移动端不存储）；桌面隐藏的附件（`hiddenInContext: true`）与 `[HIDDEN]` 工具结果块已在 **Step 0** 补齐持久化、小眼睛开关与出站过滤。

---

## 2. 五大重点领域现状对照

### 2.1 V工程（`VCPProjectForge`）
- **VChat 现状**：`ProjectForgemodules/` + `rust_projectforge_indexer`（Tree-sitter 12 语言 AST，4.2 万行 Rust）+ `ProjectForge` 插件（Query / EditPlan / `EvalSymbol` / Bash / MCP）+ 侧栏代码/Git/终端/计划面板；近期 PR（`#522`/`#524`/`#530`/`#537`）高频演进。
- **与聊天/数据面的真实耦合**：
  1. `vcpchatExtensions.projectHome`（`core/context/body.rs:298-300`）——**硬注意点**：仅在经 `chatCoreHost.command()` 触发 `runtime.watchTopic(topicId)` 后才会推给 Rust Core（`chatCoreHost.js:160-162`）；裸调 `/v1/chat/submit` 会静默丢失；
  2. 工作区实时引用附件（`isLiveReference: true, liveSource: "workspace"`）与 `{{VCPChatWorkSpace}}`。
- **归类**：**P2 永久隔离**。在线由桌面经 `chatCoreHost` 透明执行；移动端只需正常渲染工具卡 + 将实时引用显示为只读路径徽章。

### 2.2 V桌面（`VCPDesktop`）
- **VChat 现状**：`Desktopmodules/` 透明画布 + `DesktopRemote` 7 条远控命令 + 9 类监控挂件 + `styleAutomation` + `rust_visibility/`（`VDesktop-V2-residency.md` 明示运行区未部署、待多窗/高刷验收）。
- **与聊天/数据面的真实耦合**：聊天气泡内联推送 `<<<[DESKTOP_PUSH]>>> ... <<<[DESKTOP_PUSH_END]>>>`。
- **归类**：**P2 永久隔离**。移动端仅在解析层折叠 `<<<[DESKTOP_PUSH]>>>` 块，避免气泡裸露源码。

### 2.3 V组件（拆解为 4 个独立层面）

| 层面 | VCPChat 现状 | VCPMobile 现状 | 决策定调 |
| --- | --- | --- | --- |
| **A. 应用级挂件 / Widget** | `AppData/DesktopWidgets/`，Shadow DOM + `widgetFS`/`vcpAPI`/`musicAPI`/`PIXI v8`（`DESKTOP_PUSH`） | 设计稿 [02-Widget体系v0.3规划.md](../../vcpmobile-widget-system-research/02-Widget体系v0.3规划.md)（`WIDGET_PUSH` + sandbox iframe） | **D9：计划统一子集**（独立支线推进，不阻塞中枢主线；当前解析层先折叠） |
| **B. 气泡内嵌交互块** | 严格 DIV 动画岛（离线 `animejs`/`pixi v8`/`three`）、```` ```vcp-chart ````（依赖 `Element.moveBefore` Chromium 133+，不兼容移动 `chrome117/safari26` 基线）、AI 快捷按钮 | 仅有 `HtmlPreviewBlock.vue` 与 `ButtonClick`；`vcp-chart` 退化为代码块 | `vcp-chart` 仅做轻量占位卡；动画岛独立按需排期 |
| **C. 桌面 `VCPUI` / NextUI** | `modules/ui-system/`（Web Awesome 3.11.0 离线闭包，12 子页仍为 Classic，D7 打包阻塞） | Vue 3 + UnoCSS | **P2 永久隔离** |
| **D. 桌面 `AppFeatures` 与侧栏插件卡** | `deskpet` / `messageImage` / `warpedFieldAtlas` + 侧栏 `TimeGrainSideCard` / `GuanLanTerminal`（默认 `.block` 禁用） | 自有 Vue 模块 + QuickJS 插件 | **P2 永久隔离** |

### 2.4 上下文压缩（三层体系 + 无主窗口耦合源码真相）

| 层级 | 归属 | 机制与关键约束 | 移动端与中枢要求 |
| --- | --- | --- | --- |
| **Layer 1：客户端智能压缩（单聊）** | VCPChat `contextCompactionService.js` + `ChatCore` `select.rs` | 85% 预算或工具返回安全点触发；在 `history.json`（可中段插入）写 `role: "user"` + `contextCompaction` 检查点，assistant 写 `contextUsage`。 | 按 **D12** 桌面黑箱原则：在线态由桌面透明执行压缩；`rust_mobile_hub` 出口过滤损坏检查点并做精简只读投影；移动端不存储压缩状态、离线沿用原有组装逻辑。 |
| **Layer 2：服务端工具循环断点压缩** | VCPToolBox `LOOP_CONTEXT_COMPACTION.md`（`breakpointCompaction.js`） | 不改客户端历史；首条 `system` 行 `{{VCP_LOOP_COMPACTION:...}}` 优先控制；7 天接续存档；SSE 附 `vcp_input_audit` 与 `vcp_checkpoint`。 | 移动端离线必须原样保留 `VCP_TOOL_BATCH_END:<ts>` 与 `tool_call_id` 顺序。 |
| **Layer 3：服务端语义折叠 V1/V2** | VCPToolBox `CONTEXT_FOLDING_V2_DEVPLAN.md` | 动态折叠旧工具清单与低相关远距离回复，不改历史。 | 客户端零侵入，仅作压力估算偏差的已知背景。 |

> **实证补充：托盘隐藏（`mainWindow.hide()`）会不会触发 `chatCoreHost.js:103-107` 无主窗口压缩失败？**
> **不会！** 经直读 `E:\VCPChat\main.js:859-861, 887-924, 1002-1011, 1487-1525` 与 `contextCompactionService.js` 核实：
> 1. 托盘隐藏主窗口（包括托盘点击“显示/隐藏主窗口”、macOS 关窗、Windows 开着 V桌面关主窗）调用的都是 `mainWindow.hide()`，**`mainWindow.webContents` 并未销毁，`chatCoreHost.js:50` 的 `liveContents()` 依然有效**；且 `ipcRenderer` 收发事件与 `fetch` 压缩流不受 Chromium 后台节流阻止。
> 2. 压缩核心 `contextCompactionService.js` 本身几乎零 DOM 耦合（仅 `fetch` + 主进程 `coreHistoryWriter` + 主进程心流锁）。`chatCoreHost.js:103-107` 仅会在极少数 `mainWindow` 真正销毁的瞬间（如主渲染进程崩溃重启中，或 Windows 未开 V桌面时关掉主窗但另留 RAG 子窗撑住进程）触发，用来防 Rust Core 空等 25 分钟超时。
> **工程结论**：**托盘常驻完全支持单聊自动压缩**，无需为此修改 VChat 主仓；仅在未来需要“彻底无 Electron 窗口的纯命令行无头守护进程”时，才需要考虑下沉压缩服务或改交 Layer 2 服务端接管。

### 2.5 图片与附件处理全链路

- **现成 CAS 底座**：`ChatCore` 已内置 `core/attachments.rs`——`POST /v1/chat/attachments`（64 MiB 流式上传 + 图片魔数防伪 + 懒提取文档文本）与 `GET /v1/chat/attachments/{id}[?thumb=64|128|256|512|1024]`（`Range`/`ETag` + 256 MiB JPEG 缩略图缓存 + 50MP 防炸弹）。
- **路径与校验规则**：`core/attachments.rs:488` 返回带桌面 `userDataRoot` 的 `file://` 路径；`submit` 仅校验新消息中非 `isLiveReference`、带 64 位 hex `hash` 且指向 `UserData/attachments` 的附件存在（`core/mod.rs:234-243`）。中枢在桌面侧统一合成/透传规范附件对象即可。
- **既有烂账清理**：停止把扫描 PDF 的巨型 `imageFrames` 塞进同步 NDJSON（手机 `context_assembler.rs:376-393` 对 `desktop_only` 根本不读它）；打通 `/v1/chat/attachments` 代理后，手机端复用 `file_manager.rs:1076` 自动完成 `desktop_only → ready` 升级。
- **多模态口径**：在线走中枢由桌面统一编码（单聊 `sharp` 800px JPEG Q70 + GIF 多帧；群聊原文件直转）；离线保留移动端自有精细预算（2048px/4MP/Q0.82 + 16/24/128 MiB 预算）并补 `hiddenInContext` 过滤。

---

## 3. 近期上游 PR（`#514`–`#587`）与周边生态分级总表

| 档位 | 包含范围 | 处置原则 |
| --- | --- | --- |
| **P0 · 数据与协议底线** | `Rust VCP Chat Core`（`#576`）边界、`contextCompaction` 检查点、`assistantSegments`（托管原生 FC）、`isLiveReference` 防反向擦除与 `hiddenInContext`、`archived-topics` 只读防线、`[HIDDEN]` 工具块剥离、`#539` `vcpchatExtensions` 4 项增量缺口、`sync.rs:2649/2739` & `sync_wire.rs:400` 3 处失效 fixture 测试引用 | 纳入 **Step 0–5** 主线彻底收口 |
| **P1 · 低成本折叠与单点吸收** | 解析层折叠 `DESKTOP_PUSH` / `Flowlock` / `vcp-chart` / `<!--emo/persona-->` / `[VCP_TOPIC_RIVER_V2]`；**VCPMobile 当前尚无话题归档/取消归档表列、IPC 与 UI（Step 1 由 CDS `topics.is_archived` 过滤与 `hub_apply` 隐藏/恢复清理闭环且不在 `0109` 提前建死列，Step 4 补齐 `0110+`、`GET /hub/archived-topics`、归档 UI 与 Unified Outbox，与桌面 `archived-topics/` 对齐）**；`#568` JEV 点名过滤（剥离代码块/工具块 + 词边界）；VCPMobile **5 处 `marked` 入口**（`safeMarkdown.ts`、`diaryMarkdown.ts`、`ToolResultDetails.vue`、`RagPayloadDetail.vue`、`UpdatePrompt.vue`）单 `~` 与中文裸链策略 + `pulldown-cmark 0.13.4` 空白/标点包夹单 `~` 评估；工具卡 `[HIDDEN]` 切换与 PowerShell 审批摘要；可选 `peleRepair` | 折叠项随 **Step 0** 完成；归档功能按 Step 1 过滤契约 + **Step 4** 补齐；其余与主线解耦，按需单点吸收 |
| **P2 · 永久隔离区（不追适配）** | `#577/#580` `VCPHumanToolBox V2`（本机 `VCPToolBox` 尚未合入 V2 后端，Mobile 已有 `human_tool.rs` 对接生产 `/v1/human/tool`）；`#573/#574/#579/#585/#587` 书签与 `#seq` 簇（独立 `bookmarks.json` + 运行时投影，零污染历史）；`#533/#536/#554/#555/#556` Tavern 双库 UI（`conversationOverrides` 经核实不会被同步擦除）；`#569` 跨容器拖拽；`#553/#570/#571` 侧栏插件卡；`#560` 双曲场图；`#552` 长图导出；`#545` 默认头像；V工程、V桌面、共笔文坊、VCP Loom、V学术、工作区副屏、`rust_assistant_engine`/`rust_voice_input_engine`/V画布/桌宠/VMusic、NextUI/`VCPUI`、桌面 `marked`/`hljs` 专属补丁 | **正式锁定 D8 永久隔离**：在线态由桌面透明运行，移动端不移植、不陷入上游兼容循环 |
