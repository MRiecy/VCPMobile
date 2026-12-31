-- Migration 0001: VCPMobile 2.0 初始数据库 Schema（从零重建，不兼容 1.x 旧库）
--
-- 设计原则：
--   1. 单一终态起始基线：完整涵盖本体业务、配置域、语音、群组本机设置、
--      附件提取、上下文隐藏、VChat Hub 只读同步与实时引用；
--   2. 彻底移除 1.x 历史包袱（无 current_share、无 'legacy' sync_origin、
--      无 unicode61 FTS 中间态、无 0001..0109 碎片化迁移链）；
--   3. 全部语句采用幂等定义，后续演进从 0002 起线性递增。

-- ============================================================================
-- 1. 身份、智能体、群组与本机偏好
-- ============================================================================

-- 全局多态头像表（user / agent / group）
CREATE TABLE IF NOT EXISTS avatars (
    owner_type TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    avatar_hash TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    image_data BLOB NOT NULL,
    dominant_color TEXT,
    updated_at BIGINT NOT NULL,
    deleted_at BIGINT,
    PRIMARY KEY (owner_type, owner_id)
);

-- 智能体配置表（纯 Hub 共享本体；本机专属偏好已拆至 agent_local_preferences）
CREATE TABLE IF NOT EXISTS agents (
    owner_type TEXT NOT NULL CHECK (owner_type = 'agent'),
    agent_id TEXT NOT NULL,
    name TEXT NOT NULL,
    system_prompt TEXT NOT NULL DEFAULT '',
    model TEXT NOT NULL,
    temperature REAL NOT NULL DEFAULT 1,
    context_token_limit INTEGER NOT NULL DEFAULT 0,
    max_output_tokens INTEGER NOT NULL DEFAULT 0,
    stream_output INTEGER NOT NULL DEFAULT 1,
    updated_at BIGINT NOT NULL,
    deleted_at BIGINT,
    PRIMARY KEY (owner_type, agent_id)
);

-- 智能体本机专属偏好表（纯 MobileCloud 主权：按 agent_id 解耦，空机恢复无需等待 agents 同步）
CREATE TABLE IF NOT EXISTS agent_local_preferences (
    agent_id TEXT PRIMARY KEY,
    mobile_system_prompt TEXT NOT NULL DEFAULT '',
    use_temperature INTEGER NOT NULL DEFAULT 0,
    voice_config TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(voice_config)),
    updated_at BIGINT NOT NULL
) WITHOUT ROWID;

-- 群组配置表（统一共享群配置：mode / modeSettings / 上下文窗口与桌面完全双向对齐）
CREATE TABLE IF NOT EXISTS groups (
    owner_type TEXT NOT NULL CHECK (owner_type = 'group'),
    group_id TEXT NOT NULL,
    name TEXT NOT NULL,
    mode TEXT NOT NULL DEFAULT 'sequential',
    mode_settings_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(mode_settings_json)),
    enable_context_message_window INTEGER NOT NULL DEFAULT 0,
    context_message_window_size INTEGER NOT NULL DEFAULT 100,
    group_prompt TEXT,
    invite_prompt TEXT,
    use_unified_model INTEGER NOT NULL DEFAULT 0,
    unified_model TEXT,
    tag_match_mode TEXT,
    member_tags TEXT NOT NULL DEFAULT '{}',
    created_at BIGINT NOT NULL DEFAULT 0,
    updated_at BIGINT NOT NULL,
    deleted_at BIGINT,
    PRIMARY KEY (owner_type, group_id)
);

-- 群组成员关系表
CREATE TABLE IF NOT EXISTS group_members (
    group_id TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    sort_order INTEGER NOT NULL DEFAULT 0,
    updated_at BIGINT NOT NULL,
    PRIMARY KEY (group_id, agent_id)
);

-- ============================================================================
-- 2. 话题、消息、渲染缓存、附件与 VChat Hub 连续区间状态
-- ============================================================================

-- VChat Hub 同步水位 KV 状态表
CREATE TABLE IF NOT EXISTS hub_sync_state (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- 话题表（含 Hub 远端计数、规范化水位版本与 2 态缓存区间）
CREATE TABLE IF NOT EXISTS topics (
    owner_type TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    topic_id TEXT NOT NULL,
    title TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    last_message_updated_at BIGINT NOT NULL DEFAULT 0,
    unread INTEGER NOT NULL DEFAULT 0,
    unread_count INTEGER NOT NULL DEFAULT 0,
    msg_count INTEGER NOT NULL DEFAULT 0,
    deleted_at BIGINT,
    remote_msg_count INTEGER,
    remote_last_message_at BIGINT NOT NULL DEFAULT 0,
    remote_epoch TEXT NOT NULL DEFAULT '',
    remote_reset_seq INTEGER NOT NULL DEFAULT 0,
    remote_change_seq INTEGER NOT NULL DEFAULT 0,
    last_synced_seq INTEGER NOT NULL DEFAULT 0,
    tail_lo INTEGER,
    tail_seq INTEGER NOT NULL DEFAULT 0,
    around_lo INTEGER,
    around_hi INTEGER,
    is_archived INTEGER NOT NULL DEFAULT 0,
    archived_at BIGINT,
    PRIMARY KEY (owner_type, owner_id, topic_id)
);

-- VChat Hub 统一离线/在线优先写队列（Step 3/4/5 共用，op_type 由 Rust 强类型校验）
CREATE TABLE IF NOT EXISTS offline_outbox (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    op_id TEXT NOT NULL UNIQUE,
    scope_key TEXT NOT NULL,
    op_type TEXT NOT NULL,
    owner_type TEXT NOT NULL DEFAULT '',
    owner_id TEXT NOT NULL DEFAULT '',
    topic_id TEXT NOT NULL DEFAULT '',
    target_id TEXT NOT NULL DEFAULT '',
    payload_json TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN (
        'pending', 'inflight', 'retry_wait', 'rejected', 'dead_letter'
    )),
    retry_count INTEGER NOT NULL DEFAULT 0,
    next_retry_at BIGINT NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

-- 消息历史表（VCPMobile 2.0 仅存在 'local' 与 'hub' 两种来源）
CREATE TABLE IF NOT EXISTS messages (
    owner_type TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    topic_id TEXT NOT NULL,
    msg_id TEXT NOT NULL,
    role TEXT NOT NULL,
    name TEXT,
    agent_id TEXT,
    content TEXT NOT NULL,
    timestamp BIGINT NOT NULL,
    is_group_message INTEGER NOT NULL DEFAULT 0,
    group_id TEXT,
    finish_reason TEXT,
    content_hash TEXT NOT NULL DEFAULT '',
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    deleted_at BIGINT,
    sync_origin TEXT NOT NULL DEFAULT 'local' CHECK (sync_origin IN ('local', 'hub')),
    remote_ordinal INTEGER,
    PRIMARY KEY (owner_type, owner_id, topic_id, msg_id),
    CHECK (
        (sync_origin = 'local' AND remote_ordinal IS NULL)
        OR (sync_origin = 'hub' AND remote_ordinal IS NOT NULL AND remote_ordinal >= 0)
    )
);

-- 消息富文本渲染缓存（随消息级联删除）
CREATE TABLE IF NOT EXISTS render_cache (
    owner_type TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    topic_id TEXT NOT NULL,
    msg_id TEXT NOT NULL,
    render_content BLOB,
    updated_at BIGINT NOT NULL,
    content_hash TEXT NOT NULL DEFAULT '',
    renderer_schema_version INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (owner_type, owner_id, topic_id, msg_id),
    FOREIGN KEY (owner_type, owner_id, topic_id, msg_id)
        REFERENCES messages(owner_type, owner_id, topic_id, msg_id) ON DELETE CASCADE
);

-- 消息-附件关联表（含上下文隐藏开关，随消息级联删除）
CREATE TABLE IF NOT EXISTS message_attachments (
    owner_type TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    topic_id TEXT NOT NULL,
    msg_id TEXT NOT NULL,
    hash TEXT NOT NULL,
    attachment_order INTEGER NOT NULL,
    display_name TEXT NOT NULL,
    src TEXT,
    status TEXT,
    created_at BIGINT NOT NULL,
    hidden_in_context INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (owner_type, owner_id, topic_id, msg_id, attachment_order),
    FOREIGN KEY (owner_type, owner_id, topic_id, msg_id)
        REFERENCES messages(owner_type, owner_id, topic_id, msg_id) ON DELETE CASCADE
);

-- 附件 CAS 物理文件索引表（含本机文档提取器版本号）
CREATE TABLE IF NOT EXISTS attachments (
    hash TEXT PRIMARY KEY,
    mime_type TEXT NOT NULL,
    size BIGINT NOT NULL,
    internal_path TEXT NOT NULL,
    extracted_text TEXT,
    image_frames TEXT,
    thumbnail_path TEXT,
    extraction_version INTEGER NOT NULL DEFAULT 0,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

-- 桌面笔记/文件实时引用元数据表（随消息级联删除）
CREATE TABLE IF NOT EXISTS message_live_references (
    owner_type TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    topic_id TEXT NOT NULL,
    msg_id TEXT NOT NULL,
    ref_order INTEGER NOT NULL,
    display_name TEXT NOT NULL,
    source_path TEXT NOT NULL DEFAULT '',
    live_source TEXT NOT NULL DEFAULT 'note',
    hidden_in_context INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (owner_type, owner_id, topic_id, msg_id, ref_order),
    FOREIGN KEY (owner_type, owner_id, topic_id, msg_id)
        REFERENCES messages(owner_type, owner_id, topic_id, msg_id) ON DELETE CASCADE
);

-- 活跃流式生成注册表（含跨重连停止意图与部分定稿内容）
CREATE TABLE IF NOT EXISTS active_generations (
    owner_type TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    topic_id TEXT NOT NULL,
    msg_id TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    stop_requested INTEGER NOT NULL DEFAULT 0,
    stop_partial_content TEXT,
    PRIMARY KEY (owner_type, owner_id, topic_id, msg_id)
);

-- ============================================================================
-- 3. 配置域、本机状态缓存与辅助领域表
-- ============================================================================

-- 按域拆分的强类型配置表
CREATE TABLE IF NOT EXISTS config_domains (
    domain TEXT PRIMARY KEY NOT NULL,
    schema_version INTEGER NOT NULL CHECK (schema_version >= 1),
    revision INTEGER NOT NULL CHECK (revision >= 1),
    value TEXT NOT NULL,
    updated_at BIGINT NOT NULL
);

-- 通用本机状态/缓存 KV 表（模型列表缓存、表情包同步时间、自动维护时间等）
CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at BIGINT NOT NULL
);

-- 模型收藏与使用统计
CREATE TABLE IF NOT EXISTS model_favorites (
    model_id TEXT PRIMARY KEY,
    created_at BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS model_usage_stats (
    model_id TEXT PRIMARY KEY,
    usage_count INTEGER NOT NULL DEFAULT 0,
    updated_at BIGINT NOT NULL
);

-- 表情包修复库
CREATE TABLE IF NOT EXISTS emoticon_library (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    category TEXT NOT NULL,
    filename TEXT NOT NULL,
    url TEXT NOT NULL UNIQUE,
    search_key TEXT NOT NULL
);

-- VCPChatTarven 用户自定义注入规则库（官方预设随包只读内嵌，不落此表）
CREATE TABLE IF NOT EXISTS tarven_rules (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    rule_type TEXT NOT NULL,
    content TEXT NOT NULL,
    scope TEXT NOT NULL,
    wrap INTEGER NOT NULL DEFAULT 0,
    role TEXT,
    depth INTEGER,
    position TEXT,
    sort_order INTEGER NOT NULL DEFAULT 0,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

-- 官方预设用户覆写表（仅存被用户修改过的官方预设；恢复默认即删除该行）
CREATE TABLE IF NOT EXISTS tarven_official_overrides (
    preset_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    rule_type TEXT NOT NULL,
    content TEXT NOT NULL,
    scope TEXT NOT NULL,
    wrap INTEGER NOT NULL DEFAULT 0,
    role TEXT,
    depth INTEGER,
    position TEXT,
    updated_at BIGINT NOT NULL
);

-- 按对话对象（agent / group）独立生效的开启集合（默认全关，无记录即关闭）
CREATE TABLE IF NOT EXISTS tarven_owner_rule_states (
    owner_type TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    rule_id TEXT NOT NULL,
    updated_at BIGINT NOT NULL,
    PRIMARY KEY (owner_type, owner_id, rule_id)
) WITHOUT ROWID;

-- ============================================================================
-- 4. 全文搜索索引（FTS5 trigram）与自动清理触发器
-- ============================================================================

CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    msg_id UNINDEXED,
    topic_id UNINDEXED,
    content,
    owner_type UNINDEXED,
    owner_id UNINDEXED,
    tokenize = 'trigram'
);

CREATE TRIGGER IF NOT EXISTS after_messages_physical_delete
AFTER DELETE ON messages
BEGIN
    DELETE FROM messages_fts WHERE rowid = old.rowid;
END;

CREATE TRIGGER IF NOT EXISTS after_messages_logical_delete
AFTER UPDATE OF deleted_at ON messages
WHEN new.deleted_at IS NOT NULL
BEGIN
    DELETE FROM messages_fts WHERE rowid = new.rowid;
END;

CREATE TRIGGER IF NOT EXISTS after_messages_logical_restore
AFTER UPDATE OF deleted_at ON messages
WHEN old.deleted_at IS NOT NULL AND new.deleted_at IS NULL
BEGIN
    DELETE FROM messages_fts WHERE rowid = new.rowid;
    INSERT INTO messages_fts (rowid, msg_id, topic_id, content, owner_type, owner_id)
    VALUES (new.rowid, new.msg_id, new.topic_id, new.content, new.owner_type, new.owner_id);
END;

-- Tarven 级联清理：用户规则删除、Agent/Group 逻辑墓碑或物理删除时原子回收开关状态
CREATE TRIGGER IF NOT EXISTS after_tarven_rules_delete
AFTER DELETE ON tarven_rules
BEGIN
    DELETE FROM tarven_owner_rule_states WHERE rule_id = old.id;
END;

CREATE TRIGGER IF NOT EXISTS after_agents_logical_delete_tarven
AFTER UPDATE OF deleted_at ON agents
WHEN old.deleted_at IS NULL AND new.deleted_at IS NOT NULL
BEGIN
    DELETE FROM tarven_owner_rule_states
    WHERE owner_type = 'agent' AND owner_id = new.agent_id;
END;

CREATE TRIGGER IF NOT EXISTS after_agents_physical_delete_tarven
AFTER DELETE ON agents
BEGIN
    DELETE FROM tarven_owner_rule_states
    WHERE owner_type = 'agent' AND owner_id = old.agent_id;
END;

CREATE TRIGGER IF NOT EXISTS after_agents_logical_delete_local_prefs
AFTER UPDATE OF deleted_at ON agents
WHEN old.deleted_at IS NULL AND new.deleted_at IS NOT NULL
BEGIN
    DELETE FROM agent_local_preferences
    WHERE agent_id = new.agent_id;
END;

CREATE TRIGGER IF NOT EXISTS after_agents_physical_delete_local_prefs
AFTER DELETE ON agents
BEGIN
    DELETE FROM agent_local_preferences
    WHERE agent_id = old.agent_id;
END;

CREATE TRIGGER IF NOT EXISTS after_groups_logical_delete_tarven
AFTER UPDATE OF deleted_at ON groups
WHEN old.deleted_at IS NULL AND new.deleted_at IS NOT NULL
BEGIN
    DELETE FROM tarven_owner_rule_states
    WHERE owner_type = 'group' AND owner_id = new.group_id;
END;

CREATE TRIGGER IF NOT EXISTS after_groups_physical_delete_tarven
AFTER DELETE ON groups
BEGIN
    DELETE FROM tarven_owner_rule_states
    WHERE owner_type = 'group' AND owner_id = old.group_id;
END;

-- ============================================================================
-- 5. 查询索引
-- ============================================================================

CREATE INDEX IF NOT EXISTS idx_topics_owner
    ON topics(owner_type, owner_id, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_emoticon_category
    ON emoticon_library(category);

CREATE INDEX IF NOT EXISTS idx_messages_topic_time
    ON messages(owner_type, owner_id, topic_id, timestamp DESC, msg_id DESC);

CREATE INDEX IF NOT EXISTS idx_messages_window_order
    ON messages(
        owner_type,
        owner_id,
        topic_id,
        COALESCE(remote_ordinal, 9223372036854775807),
        timestamp,
        msg_id,
        updated_at,
        content_hash,
        finish_reason
    )
    WHERE deleted_at IS NULL;

CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_topic_remote_ordinal_unique
    ON messages(owner_type, owner_id, topic_id, remote_ordinal)
    WHERE deleted_at IS NULL AND remote_ordinal IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_group_members_agent
    ON group_members(agent_id);

CREATE INDEX IF NOT EXISTS idx_message_attachments_hash
    ON message_attachments(hash);

CREATE INDEX IF NOT EXISTS idx_tarven_rules_order
    ON tarven_rules(sort_order ASC, created_at ASC);

CREATE INDEX IF NOT EXISTS idx_tarven_owner_rule_states_rule
    ON tarven_owner_rule_states(rule_id);

CREATE INDEX IF NOT EXISTS idx_messages_agent_id
    ON messages(agent_id);

CREATE INDEX IF NOT EXISTS idx_messages_role
    ON messages(role);

CREATE INDEX IF NOT EXISTS idx_outbox_scope_status_seq
    ON offline_outbox(scope_key, status, seq);

CREATE INDEX IF NOT EXISTS idx_outbox_pending_schedule
    ON offline_outbox(status, next_retry_at, seq);

CREATE INDEX IF NOT EXISTS idx_outbox_target_lookup
    ON offline_outbox(owner_type, owner_id, status, topic_id, target_id);
