# 具体任务规划与执行暂存区（`tasks/`）

> 本目录存放**面向具体阶段/具体任务的规划文档、审计记录、实施方案与验收回执**。
> 全局架构、代码基线、决策账本与总路线图不放这里，统一维护在 [../guide/](../README.md#2-文档分层与维护规范agent-必读)。

---

## 1. 使用与治理规范

1. **按阶段按需建目录**：每启动一个阶段或独立大任务，新建 `tasks/phase-<id>-<slug>/`（**禁止提前创建空占位目录**）。目录内可按需放方案、协议草案、测试核对单或验收记录。
2. **完结即冻结留档**：任务验收通过后，对应文档转为**历史执行回执**，不再为了追赶后续阶段而反复打补丁。
3. **强制知识回流（防腐烂闭环）**：任何任务完结后，必须把产生的**长期有效结果**同步回写到上层活态文档：
   - 新增/重构的关键模块、端口、表结构、红线 → 回写 [../guide/codebase-facts.md](../guide/codebase-facts.md)
   - 新拍板的架构决策 → 回写 [../guide/decisions.md](../guide/decisions.md)
   - 阶段状态变更与下一入口 → 回写 [../guide/roadmap.md](../guide/roadmap.md)、本台账与根 [../README.md](../README.md)

---

## 2. 任务台账

| 阶段 / 任务目录 | 范围 | 状态 | 核心交付与验收 |
| --- | --- | --- | --- |
| [phase-1a-sync-plugin-refactor/](./phase-1a-sync-plugin-refactor/同步插件史山盘点与大减法重构方案.md) | `VCPMobileSync` 方案 A 大减法 + 纯 CDS 模块 W1–W5 重构 | ✅ 已完成并留档 | 拔除 `better-sqlite3` / `chokidar` / Legacy 模式；32 JS / 7,120 行；`test:mobile-sync` 81/81、耦合 26/26、CDS Rust `sync` 36/36 全绿 |
| `phase-1b-hub-data-plane/` *(待启动)* | 中枢协议规范、CDS `sync_change_log` + `/v4/changes`、`/ws-hub`、Mobile 双模底座与 Outbox 模型 | ⏭️ 下一步 | 启动 Phase 1B 时创建目录与任务方案 |
| `phase-2-single-chat-proxy/` *(未启动)* | 对接 `Rust VCP Chat Core` 单聊/流代理 + 附件 CAS 通路 | ⏳ 待 Rust Core 就绪 | 随上游 Runtime 落地时创建 |
| `phase-3-group-and-config/` *(未启动)* | 群聊 / JEV 接管 + 在线只读配置视图 + 断流续传 | ⏳ 待 Rust Core 就绪 | 随 `Group Runtime` 落地时创建 |
| `phase-4-offline-outbox-closure/` *(未启动)* | 离线 Outbox 回流合并 + 语音/插件边界对齐 + Wire 1.6 退场评估 | ⏳ 规划中 | 待 Phase 2–3 稳定后创建 |
