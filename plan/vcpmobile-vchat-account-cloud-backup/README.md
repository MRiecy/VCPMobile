# VCPMobile 2.0：VChat 账号登录制、统一配置统配架构与单话题按需全量规划

> 规划状态：**📝 第三版（深度架构定稿：统一数据主权与零手抄统配接口）** · 2026-12-31
>
> 适用范围：`E:\VCPMobile` · `E:\VCPChat`（`rust_mobile_hub` + `modules/services/mobileHub`）
>
> 基线原则：**VCPMobile 2.0 零历史兼容基线，一切从简做减法**（不兼容旧 `.vcpcfg.json`、直接修改 `0001_initial_schema.sql`、消灭散装手抄备份清单）。

---

## 1. 核心设计定调（极简二元模型 + 单话题按需全量）

### 1.1 「已登录 VChat」与「单机模式」彻底合一
上游 VChat 为个人单用户实例，不存在“多账号切换”，因此**登录态与运行模式严格二元对偶，不设第三种中间态**：

- **未登录 $\equiv$ 单机模式（`standaloneMode = true`）**：不连 VChat 中枢、不写 `offline_outbox`、不跑云同步，设置输入框解锁由本机自由编辑。
- **已登录 $\equiv$ VChat 联动模式（`standaloneMode = false`）**：持有登录签发的底层会话凭证（出门断连局域网属于“已登录·离线缓存态”，回网自动追平消息与配置）。
- **登录状态标记的 3 个实在作用**：
  1. **后端总闸**：登录即开启中枢实时同步 + `offline_outbox` + 配置自动上云；
  2. **防误改输入锁**：锁定 `设置 → 用户身份与账号` 中的连接与账密输入框，并显示简洁登录标志；
  3. **退出登录即开启单机模式**：点击「切换至单机模式」（账号页与侧栏同步中心读写同一状态）即断开绑定、清空会话 Token、解锁输入框并保留本机当前数据继续使用（**零清库勾选弹窗**）。
- **中途登录冲突处理**：全新空机（未改过默认配置）登录时零弹窗静默拉取云端恢复；若用户在单机模式下改过本机配置后再去登录且桌面已有云主档，仅弹一次极简二选一（**「使用 VChat 云端配置覆盖本机」** / **「以本机当前配置更新到云端」**）。

### 1.2 消息同步拨乱反正：回归「单话题自动全量，全局仅手动触发」
修正 `src-tauri/src/vcp_modules/hub/runtime/reconciler.rs` 在 `run_bootstrap`（L697）与重连 `is_hello`（L537、L743）无条件触发全局 `request_full_catchup()` 的问题：
1. **移除连接/重连时的 3 处全局自动 `request_full_catchup()`**：连上 VChat 仅同步目录元数据。
2. **保留单话题自动全量同步**：点开具体话题时首屏热拉秒开，后台 `request_active_topic(topic_key)` 自动将**当前话题**静默补全至 `Full`（支撑话题内滑动条快速跳转与无缝上滑）。
3. **冷话题不偷跑**：后台收到桌面 `dirty_topics` 时，本机从未点开缓存过的话题（`TopicCacheState::Empty`）仅更新列表计数与摘要，不拉取正文；仅已缓存（`Partial` / `Full`）话题做增量追平。
4. **全局全话题缓存仅保留手动入口**：仅在侧栏「同步中心」手动点击时触发。

---

## 2. 深度架构：消灭“手抄清单坐牢”的统一配置统配体系

### 2.1 病因诊断：旧 `.vcpcfg.json` 为什么每次加字段都像坐牢？
以前之所以每加一个功能就要在 5 个文件里手抄字段、动辄漏备，根源在于持久化被撕裂成了 **4 套互不相通的野路子**：
1. **前端 7 个 Store 私藏 `localStorage`**：Rust 看不见 WebView `localStorage`，迫使前端 `useConfigBackup.ts` 手写 `capture / restore / normalize / buildPayload` 四遍字段白名单，Rust `backup.rs` 再抄第 5 遍。
2. **同表混装双主权列**：`agents` 表既装了桌面 Hub 权威列（`name, model...`），又混装了手机私有列（`mobile_system_prompt, use_temperature, voice_config`），导致一边要在 Hub `ON CONFLICT` SQL 里手动绕开，另一边又要单独写手工导出补丁。
3. **业务表各自孤立无统一注册接口**：新增了 `tarven_official_overrides`、`tarven_owner_rule_states`、`model_usage_stats` 时，没有任何接口或编译期守卫要求声明其归属。
4. **桌面协议紧耦合业务结构**：一旦备份协议感知具体业务字段，加个字段就得双端改协议。

### 2.2 根治架构：三权分立 + 四大统配原语

全仓所有持久化数据的主权严格划分为**互斥的三类 `DataSovereignty`（数据主权）**，任何物理表严禁跨类混装列：

```mermaid
flowchart TB
    subgraph S1["① HubShared（桌面双向权威）"]
        H1["纯共享表：agents / groups / group_members / topics / messages / avatars / attachments<br/>• 彻底剥离手机私有列<br/>• 新增字段只改 vcp_hub_contract DTO，绝不触碰云配置系统"]
    end

    subgraph S2["② MobileCloud（手机专属 · 自动随账号上云）"]
        M1["标量与 UI 偏好统配：ConfigDomain (含新收口的 Preferences 域)<br/>• 基于 Settings::default() 自动反射统配 + TS 自动生成<br/>• 新增配置/UI 偏好只需在 types.rs 加 1 行字段，0 行备份代码"]
        M2["多行领域表与附件级资产：统一实现 ProfileSection Trait<br/>• 模块自注册 section_key + capture/restore (整结构体 Serde)<br/>• 桌面端 Opaque JSON + Blob CAS 盲存，新增字段/新模块桌面 0 改动"]
    end

    subgraph S3["③ DeviceEphemeral（本机瞬态缓存 · 随用随生不备份）"]
        E1["render_cache / messages_fts / hub_sync_state / active_generations / emoticon_library / settings(缓存KV)"]
    end
```

#### 原语 1：前端偏好全面收口至 Rust `ConfigDomain::Preferences`（消灭散装 `localStorage`）
- 将原本散落在 7 个前端 Store `localStorage` 里的持久偏好（主题与深浅模式、聊天排版/平滑动效/震动/工具样式、话题排序与置顶列表、日记目录排版、教学引导已读 ID、自动更新检查、开发者开关）全部迁入 `settings_manager/types.rs` 的 **`PreferencesConfig`**（作为 `ConfigDomain::Preferences`）。
- *唯一例外保留*：`theme.ts` 仅保留一个 10 行的 `localStorage` 只写首屏 CSS 变量镜像，用于消除 WebView 冷启动首帧白屏闪烁，权威真值仍归 `ConfigDomain::Preferences`。
- **收益**：`Settings` 本身具备基于 `Settings::default()` 的自动叶子反射与 `pnpm config:generate` TS 代码生成能力。**今后新增任何全局配置或前端 UI 偏好，只需在 `types.rs` 的 `config_struct!` 加 1 行字段，前端类型、SQLite 落库、变更防抖监听、云端备份与恢复全部自动生效，0 行手抄代码。**（仅极个别本机会话字段如 `hub` 内部 `sessionToken` 显式标 `cloud_sync: false` 排除）。

#### 原语 2：物理表“单主权纯净律”
- 将 `agents` 表中的 `mobile_system_prompt`、`use_temperature`、`voice_config` 彻底拆出为独立的纯 `MobileCloud` 表 **`agent_local_preferences(agent_id PRIMARY KEY, ...)`**，业务读取时 `LEFT JOIN` 并按结构体 `Default` 兜底。
- **收益**：
  1. `agents` 与 `groups` 成为 100% 纯血 `HubShared` 表，Hub 同步覆盖落库无需再小心翼翼绕开本地列；
  2. 空机恢复云配置时，无需等待中枢先把 `agents` 拉下来，`agent_local_preferences` 与 `tarven_owner_rule_states` 直接按 ID 原子落库，彻底根除旧版 7 天 `localStorage` 暂存弹窗；
  3. 今后给智能体加任何新的“手机端专属参数”，只需在 `AgentLocalPreferences` 结构体（`#[serde(default)]`）与该表加字段，整行自动随 Serde 进出云快照。

#### 原语 3：模块化 `ProfileSection` 统一接口 + 桌面端盲存信封（Opaque Envelope）
所有 `MobileCloud` 领域统一向 `CloudProfileRegistry` 注册一个轻量 Trait 实现，彻底取代集权式大结构体：

```rust
pub struct BlobRef {
    pub sha256: String,
    pub size: u64,
}

pub struct CapturedSection {
    pub payload: serde_json::Value,
    /// 声明本模块引用的附件级二进制资产（不阻塞 JSON 快照主线）
    pub blobs: Vec<(BlobRef, PathBuf)>,
}

pub trait ProfileSection: Send + Sync {
    /// 云主档 sections 字典中的唯一命名空间（如 "domains" | "agent_local" | "tarven" | "models" | "voice_library" | "user_plugins"）
    fn key(&self) -> &'static str;

    /// 从统一快照事务/本机目录提取当前状态
    fn capture(&self, conn: &rusqlite::Connection, app: &AppHandle) -> Result<CapturedSection, String>;

    /// 将云端 JSON 片段幂等还原至本领域（结构体统一带 #[serde(default)]，天然向前/向后容忍字段增删）
    fn restore(&self, tx: &rusqlite::Transaction<'_>, app: &AppHandle, payload: &serde_json::Value) -> Result<(), String>;
}
```

- **桌面端 100% 盲存免改**：桌面端 `vcp_mobile_hub` 持久化到 `AppData/UserData/mobile_profile/profile.json` 的信封仅感知 `{ revision, updatedAt, sections: BTreeMap<String, Value>, blobs: Vec<BlobRef> }`。**今后手机端无论在现有模块加字段，还是新增全新的 `ProfileSection` 模块，桌面端 `VCPChat` 一行代码都不用改、无需重新编译。**
- **统一变更触发**：各 `MobileCloud` 写入入口提交事务后仅调用一行无锁信号 `cloud_profile::notify_changed(&app)`（其中 `ConfigDomain` 变更已在 `SettingsState::mutate` 内部统一挂载，各设置页与前端 Store 完全零感知）。

#### 原语 4：全表主权编译期/单测穷举守卫（防未来遗忘）
在 `persistence` 层设立一张极简的 `TABLE_SOVEREIGNTY` 声明表，配一个毫秒级内联测试：直接扫描 `0001_initial_schema.sql` 建出的 `sqlite_master` 全部物理表。
- **效果**：未来任何人往 `0001_initial_schema.sql` 新增了一张业务表，若未明确归入 `HubShared`、`MobileCloud(section_key)` 或 `DeviceEphemeral` 三者之一，检查当场报错提醒，从机制上杜绝“加了新表忘了接云同步”。

---

## 3. 双通道非阻塞同步流水线（JSON 主线 vs 附件级二进制通道）

严格把 `voice_library`（复刻参考音频）与 `plugins`（自定义插件文件）视为**附件级二进制内容**，与几 KB 的 JSON 配置主线彻底解耦，绝不阻塞启动、UI 与配置保存：

```mermaid
sequenceDiagram
    participant App as 手机端主线 (Rust)
    participant Worker as 手机后台 Blob Worker (低优异步)
    participant Hub as 桌面网关 (rust_mobile_hub)

    Note over App,Hub: 场景 1：登录恢复（秒进主页，二进制后台静默补齐）
    App->>Hub: 1. POST /hub/auth/login
    Hub-->>App: 2. 返回 sessionToken + profile.json (仅数 KB)
    App->>App: 3. 单事务秒级恢复全部注册的 ProfileSection JSON + 首轮目录 bootstrap
    App->>App: 4. 立即进入 READY 主页（零等待二进制下载！）
    App--)Worker: 5. 异步投递 blobManifest 缺失列表
    Worker->>Hub: 6. 后台流式拉取 GET /hub/profile/blobs/{sha256} → .tmp 原子落盘并通知模块就绪

    Note over App,Hub: 场景 2：日常变更更新（JSON 快照先行，二进制后台增量补传）
    App->>App: 1. 修改任意设置 / 导入新音频 / 安装插件 → notify_changed()
    App->>Hub: 2. 2s 防抖 PUT /hub/profile/snapshot (携带最新 JSON 与引用的 blobs 清单)
    Hub-->>App: 3. 原子保存 profile.json，返回桌面当前缺失的 missingBlobHashes
    App--)Worker: 4. 若 missingBlobHashes 非空，投递后台队列（正常改设置时为空，0 额外请求）
    Worker->>Hub: 5. 后台流式上传 PUT /hub/profile/blobs/{sha256}（与聊天/UI 主线完全隔离）
```

- **首次空仓自动继承**：桌面尚无 `profile.json` 时，`POST /hub/auth/login` 返回桌面 `settings.json` / `forum.config.json` 中的基础服务种子（`vcpServerUrl/ApiKey`、`vcpToolUrl/Key`、`fileKey`、`vcpLogUrl/Key`、`userName`、管理员账密与头像），手机端直接灌入初始 `Settings` 并生成首份云主档；桌面未设管理员密码时直接拒绝登录并提示先在桌面「用户身份」页设置密码。

---

## 4. 双端界面极简改造对照与删除清单

| 位置 | 改造动作（只做减法与聚焦） |
| --- | --- |
| **手机 · 启动权限后**<br/>新增 `VChatLoginView.vue` | • 独立于 `PermissionGate.vue` 的精致登录页（高密度极简与等宽技术感美学）<br/>• 表单：`VChat 地址`、`管理员账号`、`管理员密码`<br/>• 动作：主按钮 **「登录并同步」**，次按钮 **「跳过（单机使用）」** |
| **手机 · 设置 → 用户身份与账号**<br/>`IdentitySettingsPage.vue` | • 标题改为 **「用户身份与账号」**，保留现有头像 + 用户名 + 管理员账密布局，仅补入 `VChat 地址` 行，**不加任何云同步状态废话**<br/>• **未登录（单机态）**：输入框可编辑，底部提供 **「登录 VChat」** 按钮<br/>• **已登录（联动态）**：显示简洁清晰的已登录徽标，连接与账密输入框**锁定只读**；底部动作为 **「切换至单机模式」**（点击前弹 confirm 确认防误触） |
| **手机 · 设置 → 服务器连接**<br/>`ConnectionSettingsPage.vue` | • **整块删除 `VChat 中枢` 分区**（连通性后端自动管理，免填 URL/Token）<br/>• **整块删除 `配置备份` 分区**<br/>• 页面纯粹只管 VCPToolBox（`核心连接` + `表情包与图床`） |
| **手机 · 右侧栏 → 同步中心**<br/>`HubSyncCenterView.vue` | • 承接 **「单机模式」开关**（与账号页登录态同一状态源：开启单机前弹 confirm 确认防误触，确认后断开绑定；未绑定时引导跳「用户身份与账号」登录）<br/>• 保留实时连接状态、待发队列与 **手动「缓存全部话题历史」** 按钮 |
| **桌面 · VCP Mobile 中枢卡片**<br/>`server-connection.js` | • **直接隐藏 Bearer Token 整行**（后台自动生成维护，单机无用、登录免填）<br/>• **零无意义占位提示、零多余按钮**，仅保留启用开关、监听地址、监听端口与运行状态行 |

### 连根删除的旧代码
- **前端**：`ConfigBackupSection.vue`、`useConfigBackup.ts`（652 行）、`HubSettingsSection.vue`、7 个 Store 里散装的 `localPreference.ts` 读写胶水（仅留主题首屏 CSS 缓存）、`STAGED_BACKUP_STORAGE_KEY` 7 天暂存弹窗链；
- **原生**：iOS `NativeConfigBackupDirectory.swift`（219 行）及双端 `purpose == "config"` 文件导入导出分支；
- **Rust**：`settings_manager/backup.rs` 旧 `.vcpcfg.json` 解析导出命令。


