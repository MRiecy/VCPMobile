//! Exhaustive SQLite table sovereignty declaration.
//!
//! Every physical table created by `0001_initial_schema.sql` MUST belong to
//! exactly one of three mutually exclusive owners:
//! - `HubShared`: Desktop Hub bidirectional source of truth (never mix mobile-only cols)
//! - `MobileCloud(section_key)`: Auto-synced via registered `ProfileSection`
//! - `DeviceEphemeral`: Rebuilt locally on demand (never backed up)

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableSovereignty {
    HubShared,
    MobileCloud(&'static str),
    DeviceEphemeral,
}

#[allow(dead_code)]
pub const TABLE_SOVEREIGNTY: &[(&str, TableSovereignty)] = &[
    // 1. HubShared (desktop authoritative, synced via Hub + offline_outbox)
    ("avatars", TableSovereignty::HubShared),
    ("agents", TableSovereignty::HubShared),
    ("groups", TableSovereignty::HubShared),
    ("group_members", TableSovereignty::HubShared),
    ("topics", TableSovereignty::HubShared),
    ("messages", TableSovereignty::HubShared),
    ("message_attachments", TableSovereignty::HubShared),
    ("attachments", TableSovereignty::HubShared),
    ("message_live_references", TableSovereignty::HubShared),
    // 2. MobileCloud (mobile-only rules, preferences & stats -> auto-synced via ProfileSection)
    ("config_domains", TableSovereignty::MobileCloud("domains")),
    (
        "agent_local_preferences",
        TableSovereignty::MobileCloud("agent_local"),
    ),
    ("tarven_rules", TableSovereignty::MobileCloud("tarven")),
    (
        "tarven_official_overrides",
        TableSovereignty::MobileCloud("tarven"),
    ),
    (
        "tarven_owner_rule_states",
        TableSovereignty::MobileCloud("tarven"),
    ),
    ("model_favorites", TableSovereignty::MobileCloud("models")),
    ("model_usage_stats", TableSovereignty::MobileCloud("models")),
    // 3. DeviceEphemeral (derived caches, queues, server-fetched catalogs)
    ("hub_sync_state", TableSovereignty::DeviceEphemeral),
    ("offline_outbox", TableSovereignty::DeviceEphemeral),
    ("render_cache", TableSovereignty::DeviceEphemeral),
    ("active_generations", TableSovereignty::DeviceEphemeral),
    ("settings", TableSovereignty::DeviceEphemeral),
    ("emoticon_library", TableSovereignty::DeviceEphemeral),
    ("messages_fts", TableSovereignty::DeviceEphemeral),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::hub::cloud_profile::sections::default_sections;
    use std::collections::{BTreeMap, HashSet};

    #[test]
    fn every_schema_table_has_an_explicit_sovereignty_and_registered_section() {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch(crate::vcp_modules::db_manager::V2_INITIAL_SCHEMA_SQL)
            .expect("apply 0001_initial_schema.sql");

        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table'
                   AND name NOT LIKE 'sqlite_%'
                   AND name NOT LIKE 'messages_fts_%'
                 ORDER BY name",
            )
            .expect("query sqlite_master");
        let actual_tables: HashSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .expect("scan tables")
            .map(|r| r.expect("table name"))
            .collect();

        let declared: BTreeMap<&str, TableSovereignty> =
            TABLE_SOVEREIGNTY.iter().copied().collect();
        assert_eq!(
            declared.len(),
            TABLE_SOVEREIGNTY.len(),
            "duplicate entries in TABLE_SOVEREIGNTY"
        );

        let missing: Vec<&String> = actual_tables
            .iter()
            .filter(|name| !declared.contains_key(name.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "Unclassified SQLite table(s) in 0001_initial_schema.sql: {missing:?}. Declare each as HubShared, MobileCloud(section_key), or DeviceEphemeral in sovereignty.rs."
        );

        let stale: Vec<&&str> = declared
            .keys()
            .filter(|name| !actual_tables.contains(**name))
            .collect();
        assert!(
            stale.is_empty(),
            "Stale table(s) in TABLE_SOVEREIGNTY not present in schema: {stale:?}"
        );

        let section_keys: HashSet<&str> = default_sections().iter().map(|s| s.key()).collect();
        for (table, owner) in TABLE_SOVEREIGNTY {
            if let TableSovereignty::MobileCloud(section_key) = owner {
                assert!(
                    section_keys.contains(section_key),
                    "Table `{table}` declares MobileCloud(\"{section_key}\"), which is not registered in default_sections()"
                );
            }
        }
    }

    #[test]
    fn cloud_profile_round_trip_restores_decoupled_agent_and_tarven_before_agents_exist() {
        let src = rusqlite::Connection::open_in_memory().unwrap();
        src.execute_batch(crate::vcp_modules::db_manager::V2_INITIAL_SCHEMA_SQL)
            .unwrap();
        src.execute(
            "INSERT INTO agent_local_preferences
                (agent_id, mobile_system_prompt, use_temperature, voice_config, updated_at)
             VALUES ('agent_nova', '手机端专属提示词', 1, '{\"enabled\":true,\"mode\":\"builtin\",\"voice\":\"茉莉\",\"cloneSampleId\":\"\",\"stream\":true}', 1000)",
            [],
        )
        .unwrap();
        src.execute(
            "INSERT INTO tarven_rules
                (id, name, rule_type, content, scope, wrap, sort_order, created_at, updated_at)
             VALUES ('custom_r1', '规则1', 'system_suffix', 'hello', 'global', 0, 1, 1000, 1000)",
            [],
        )
        .unwrap();
        src.execute(
            "INSERT INTO tarven_official_overrides
                (preset_id, name, rule_type, content, scope, wrap, position, updated_at)
             VALUES ('system_meta_injection', '系统元信息', 'system_suffix', 'custom meta', 'global', 0, 'append', 1000)",
            [],
        )
        .unwrap();
        src.execute(
            "INSERT INTO tarven_owner_rule_states (owner_type, owner_id, rule_id, updated_at)
             VALUES ('agent', 'agent_nova', 'custom_r1', 1000),
                    ('agent', 'agent_nova', 'system_meta_injection', 1000)",
            [],
        )
        .unwrap();
        src.execute(
            "INSERT INTO model_favorites (model_id, created_at) VALUES ('gemini-2.5-pro', 1000)",
            [],
        )
        .unwrap();
        src.execute(
            "INSERT INTO model_usage_stats (model_id, usage_count, updated_at) VALUES ('gemini-2.5-pro', 9, 1000)",
            [],
        )
        .unwrap();

        let sections = default_sections();
        let mut captured = BTreeMap::new();
        for section in &sections {
            let cap = section.capture(&src, None).unwrap();
            captured.insert(section.key().to_string(), cap.payload);
        }

        // Restore into a completely fresh empty DB BEFORE any agents exist.
        let mut dst = rusqlite::Connection::open_in_memory().unwrap();
        dst.execute_batch(crate::vcp_modules::db_manager::V2_INITIAL_SCHEMA_SQL)
            .unwrap();
        {
            let tx = dst.transaction().unwrap();
            for section in &sections {
                if let Some(payload) = captured.get(section.key()) {
                    section.restore(&tx, None, payload).unwrap();
                }
            }
            tx.commit().unwrap();
        }

        // Now simulate Hub bootstrap inserting the agent row AFTER profile restore.
        dst.execute(
            "INSERT INTO agents (owner_type, agent_id, name, system_prompt, model, updated_at)
             VALUES ('agent', 'agent_nova', 'Nova', 'desktop prompt', 'gemini-2.5-pro', 2000)",
            [],
        )
        .unwrap();

        let (prompt, use_temp): (String, i64) = dst
            .query_row(
                "SELECT alp.mobile_system_prompt, alp.use_temperature
                 FROM agents a
                 LEFT JOIN agent_local_preferences alp ON alp.agent_id = a.agent_id
                 WHERE a.agent_id = 'agent_nova'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(prompt, "手机端专属提示词");
        assert_eq!(use_temp, 1);

        let enabled_count: i64 = dst
            .query_row(
                "SELECT COUNT(*) FROM tarven_owner_rule_states WHERE owner_type='agent' AND owner_id='agent_nova'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(enabled_count, 2);

        let override_content: String = dst
            .query_row(
                "SELECT content FROM tarven_official_overrides WHERE preset_id='system_meta_injection'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(override_content, "custom meta");
    }
}
