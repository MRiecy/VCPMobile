-- Migration 0109: VChat Hub 只读中枢基础结构（目录同步水位、连续区间分页、实时引用元数据）

CREATE TABLE IF NOT EXISTS hub_sync_state (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

ALTER TABLE topics ADD COLUMN remote_msg_count INTEGER;
ALTER TABLE topics ADD COLUMN remote_last_message_at BIGINT NOT NULL DEFAULT 0;
ALTER TABLE topics ADD COLUMN remote_revision TEXT;
ALTER TABLE topics ADD COLUMN loaded_ranges_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE topics ADD COLUMN remote_change_seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE topics ADD COLUMN last_synced_seq INTEGER NOT NULL DEFAULT 0;

ALTER TABLE messages ADD COLUMN sync_origin TEXT NOT NULL DEFAULT 'legacy';
ALTER TABLE messages ADD COLUMN remote_ordinal INTEGER;

CREATE INDEX IF NOT EXISTS idx_messages_topic_remote_ordinal
    ON messages(owner_type, owner_id, topic_id, remote_ordinal)
    WHERE deleted_at IS NULL;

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
