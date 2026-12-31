use super::db_manager::DbState;
use crate::vcp_modules::chat::context_injection::{
    find_official_preset, is_official_preset_id, is_scope_applicable, official_presets, TarvenRule,
};
use crate::vcp_modules::topic_types::TopicKey;
use chrono::{Local, TimeZone};
use log::warn;
use sqlx::{sqlite::SqliteRow, Pool, Row, Sqlite, SqliteConnection};
use std::collections::{HashMap, HashSet};

const USER_RULE_QUERY: &str = "SELECT id,name,rule_type,content,scope,wrap,role,depth,position,sort_order \
    FROM tarven_rules ORDER BY sort_order ASC, created_at ASC";

const OFFICIAL_OVERRIDE_QUERY: &str = "SELECT preset_id,name,rule_type,content,scope,wrap,role,depth,position \
    FROM tarven_official_overrides";

fn validate_owner_type(owner_type: &str) -> Result<(), String> {
    if matches!(owner_type, "agent" | "group") {
        Ok(())
    } else {
        Err(format!("无效的会话对象类型: {owner_type}"))
    }
}

fn stored_field<T>(row: &SqliteRow, key: &str, default: T) -> Result<T, String>
where
    T: for<'r> sqlx::Decode<'r, Sqlite> + sqlx::Type<Sqlite>,
{
    match row.try_get::<Option<T>, _>(key) {
        Ok(Some(value)) => Ok(value),
        Ok(None) | Err(sqlx::Error::ColumnDecode { .. }) => Ok(default),
        Err(error) => Err(error.to_string()),
    }
}

fn decode_bool_column(row: &SqliteRow, key: &str, default: bool) -> Result<bool, String> {
    let raw: i64 = stored_field(row, key, i64::from(default))?;
    Ok(match raw {
        0 => false,
        1 => true,
        _ => default,
    })
}

fn decode_user_rule_row(row: &SqliteRow) -> Result<TarvenRule, String> {
    let id: String = row.try_get("id").map_err(|e| e.to_string())?;
    if id.trim().is_empty() {
        return Err("注入规则缺少标识".into());
    }
    let defaults = TarvenRule::default();
    let mut rule = TarvenRule {
        id,
        name: stored_field(row, "name", defaults.name)?,
        rule_type: stored_field(row, "rule_type", defaults.rule_type)?,
        is_enabled: false,
        content: stored_field(row, "content", defaults.content)?,
        scope: stored_field(row, "scope", defaults.scope)?,
        wrap: decode_bool_column(row, "wrap", false)?,
        role: stored_field(row, "role", defaults.role)?,
        depth: stored_field(row, "depth", defaults.depth)?,
        position: stored_field(row, "position", defaults.position)?,
        sort_order: stored_field(row, "sort_order", 0)?,
        source: "user".into(),
        is_official: false,
        is_customized: false,
        is_applicable: true,
    };
    rule.normalize();
    Ok(rule)
}

fn decode_official_override_row(
    row: &SqliteRow,
    base: &TarvenRule,
) -> Result<TarvenRule, String> {
    let mut rule = TarvenRule {
        id: base.id.clone(),
        name: stored_field(row, "name", base.name.clone())?,
        rule_type: stored_field(row, "rule_type", base.rule_type.clone())?,
        is_enabled: false,
        content: stored_field(row, "content", base.content.clone())?,
        scope: stored_field(row, "scope", base.scope.clone())?,
        wrap: decode_bool_column(row, "wrap", base.wrap)?,
        role: stored_field(row, "role", base.role.clone())?,
        depth: stored_field(row, "depth", base.depth)?,
        position: stored_field(row, "position", base.position.clone())?,
        sort_order: base.sort_order,
        source: "official".into(),
        is_official: true,
        is_customized: true,
        is_applicable: true,
    };
    rule.normalize();
    rule.is_customized = !rule.same_definition_as(base);
    Ok(rule)
}

async fn read_enabled_rule_ids_on_pool(
    pool: &Pool<Sqlite>,
    owner_type: &str,
    owner_id: &str,
) -> Result<Vec<String>, String> {
    sqlx::query_scalar(
        "SELECT rule_id FROM tarven_owner_rule_states WHERE owner_type = ? AND owner_id = ?",
    )
    .bind(owner_type)
    .bind(owner_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("读取会话对象规则启用状态失败: {e}"))
}

async fn read_all_official_overrides_on_pool(
    pool: &Pool<Sqlite>,
) -> Result<HashMap<String, TarvenRule>, String> {
    let rows = sqlx::query(OFFICIAL_OVERRIDE_QUERY)
        .fetch_all(pool)
        .await
        .map_err(|e| format!("读取官方预设覆写失败: {e}"))?;
    let mut map = HashMap::with_capacity(rows.len());
    for row in &rows {
        let preset_id: String = row.try_get("preset_id").map_err(|e| e.to_string())?;
        let Some(base) = find_official_preset(&preset_id) else {
            continue;
        };
        let decoded = decode_official_override_row(row, base)?;
        if decoded.is_customized {
            map.insert(preset_id, decoded);
        }
    }
    Ok(map)
}

async fn read_all_user_rules_on_pool(pool: &Pool<Sqlite>) -> Result<Vec<TarvenRule>, String> {
    let rows = sqlx::query(USER_RULE_QUERY)
        .fetch_all(pool)
        .await
        .map_err(|e| format!("读取自定义注入规则失败: {e}"))?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let rule = decode_user_rule_row(row)?;
        if is_official_preset_id(&rule.id) {
            continue;
        }
        out.push(rule);
    }
    Ok(out)
}

/// 纯只读聚合当前对象视角下的全部规则（官方预设在前，用户规则按 `sort_order` 在后）。
/// `owner` 为 `None` 时返回全局定义态（`is_enabled = false`，`is_applicable = true`）。
pub(crate) async fn list_rules_for_owner(
    db: &DbState,
    owner: Option<(&str, &str)>,
) -> Result<Vec<TarvenRule>, String> {
    let normalized_owner = match owner {
        Some((owner_type, owner_id)) if !owner_type.trim().is_empty() && !owner_id.trim().is_empty() => {
            let owner_type = owner_type.trim();
            let owner_id = owner_id.trim();
            validate_owner_type(owner_type)?;
            Some((owner_type, owner_id))
        }
        _ => None,
    };

    let (overrides, user_rules, enabled_ids) = match normalized_owner {
        Some((owner_type, owner_id)) => {
            let (ov, ur, ids) = tokio::try_join!(
                read_all_official_overrides_on_pool(&db.pool),
                read_all_user_rules_on_pool(&db.pool),
                read_enabled_rule_ids_on_pool(&db.pool, owner_type, owner_id),
            )?;
            (ov, ur, ids.into_iter().collect::<HashSet<String>>())
        }
        None => {
            let (ov, ur) = tokio::try_join!(
                read_all_official_overrides_on_pool(&db.pool),
                read_all_user_rules_on_pool(&db.pool),
            )?;
            (ov, ur, HashSet::new())
        }
    };

    let owner_type_opt = normalized_owner.map(|(t, _)| t);
    let presets = official_presets();
    let mut combined = Vec::with_capacity(presets.len() + user_rules.len());

    for base in presets {
        let mut rule = overrides.get(&base.id).cloned().unwrap_or_else(|| base.clone());
        let applicable = is_scope_applicable(&rule.scope, owner_type_opt);
        rule.is_applicable = applicable;
        rule.is_enabled = applicable && enabled_ids.contains(&rule.id);
        combined.push(rule);
    }

    for mut rule in user_rules {
        let applicable = is_scope_applicable(&rule.scope, owner_type_opt);
        rule.is_applicable = applicable;
        rule.is_enabled = applicable && enabled_ids.contains(&rule.id);
        combined.push(rule);
    }

    Ok(combined)
}

/// 消息发送热路径：先探查 `WITHOUT ROWID` 状态表主键前缀，默认全关直接短路返回，零多余查表。
pub(crate) async fn fetch_active_rules_for_owner(
    db: &DbState,
    owner_type: &str,
    owner_id: &str,
) -> Result<Vec<TarvenRule>, String> {
    let owner_type = owner_type.trim();
    let owner_id = owner_id.trim();
    if !matches!(owner_type, "agent" | "group") || owner_id.is_empty() {
        return Ok(Vec::new());
    }

    let enabled_ids = read_enabled_rule_ids_on_pool(&db.pool, owner_type, owner_id).await?;
    if enabled_ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut official_ids = Vec::new();
    let mut user_ids = Vec::new();
    for id in enabled_ids {
        if is_official_preset_id(&id) {
            official_ids.push(id);
        } else {
            user_ids.push(id);
        }
    }

    let mut active = Vec::new();

    if !official_ids.is_empty() {
        let official_set: HashSet<&str> = official_ids.iter().map(String::as_str).collect();
        let ids_json = serde_json::to_string(&official_ids).map_err(|e| e.to_string())?;
        let rows = sqlx::query(
            "SELECT preset_id,name,rule_type,content,scope,wrap,role,depth,position \
             FROM tarven_official_overrides WHERE preset_id IN (SELECT value FROM json_each(?))",
        )
        .bind(&ids_json)
        .fetch_all(&db.pool)
        .await
        .map_err(|e| format!("读取激活官方预设覆写失败: {e}"))?;

        let mut override_map = HashMap::with_capacity(rows.len());
        for row in &rows {
            let preset_id: String = row.try_get("preset_id").map_err(|e| e.to_string())?;
            if let Some(base) = find_official_preset(&preset_id) {
                override_map.insert(preset_id, decode_official_override_row(row, base)?);
            }
        }

        // 严格保持内嵌官方清单顺序
        for base in official_presets() {
            if !official_set.contains(base.id.as_str()) {
                continue;
            }
            let mut rule = override_map
                .remove(&base.id)
                .unwrap_or_else(|| base.clone());
            if is_scope_applicable(&rule.scope, Some(owner_type)) {
                rule.is_applicable = true;
                rule.is_enabled = true;
                active.push(rule);
            }
        }
    }

    if !user_ids.is_empty() {
        let ids_json = serde_json::to_string(&user_ids).map_err(|e| e.to_string())?;
        let rows = sqlx::query(
            "SELECT id,name,rule_type,content,scope,wrap,role,depth,position,sort_order \
             FROM tarven_rules WHERE id IN (SELECT value FROM json_each(?)) \
             ORDER BY sort_order ASC, created_at ASC",
        )
        .bind(&ids_json)
        .fetch_all(&db.pool)
        .await
        .map_err(|e| format!("读取激活自定义注入规则失败: {e}"))?;

        for row in &rows {
            let mut rule = decode_user_rule_row(row)?;
            if !is_official_preset_id(&rule.id) && is_scope_applicable(&rule.scope, Some(owner_type))
            {
                rule.is_applicable = true;
                rule.is_enabled = true;
                active.push(rule);
            }
        }
    }

    Ok(active)
}

pub(crate) async fn fetch_topic_created_at(
    pool: &Pool<Sqlite>,
    topic: &TopicKey,
) -> Option<String> {
    match sqlx::query(
        "SELECT created_at FROM topics WHERE owner_type = ? AND owner_id = ? AND topic_id = ?",
    )
    .bind(&topic.owner_type)
    .bind(&topic.owner_id)
    .bind(&topic.topic_id)
    .fetch_optional(pool)
    .await
    {
        Ok(Some(row)) => {
            let created_at: i64 = row.get("created_at");
            Local
                .timestamp_millis_opt(created_at)
                .single()
                .map(|dt| dt.format("%Y-%m-%d %H:%M:%S %Z").to_string())
        }
        Ok(None) => None,
        Err(e) => {
            warn!(
                "Failed to fetch topic created_at for topic_id {}: {:?}",
                topic.topic_id, e
            );
            None
        }
    }
}

pub(crate) async fn save_rule(db: &DbState, mut rule: TarvenRule) -> Result<(), String> {
    rule.id = rule.id.trim().to_string();
    rule.name = rule.name.trim().to_string();
    if rule.id.is_empty() {
        return Err("规则标识不能为空".into());
    }
    if rule.name.is_empty() {
        return Err("规则名称不能为空".into());
    }
    rule.normalize();

    let now = Local::now().timestamp_millis();
    let wrap_int = i64::from(rule.wrap);

    if let Some(base) = find_official_preset(&rule.id) {
        let mut tx = db.write_transaction("context.rule.save_official").await?;
        if rule.same_definition_as(base) {
            sqlx::query("DELETE FROM tarven_official_overrides WHERE preset_id = ?")
                .bind(&rule.id)
                .execute(&mut *tx)
                .await
                .map_err(|e| format!("清理未变更官方预设覆写失败: {e}"))?;
        } else {
            sqlx::query(
                "INSERT INTO tarven_official_overrides \
                 (preset_id, name, rule_type, content, scope, wrap, role, depth, position, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(preset_id) DO UPDATE SET \
                    name = excluded.name, \
                    rule_type = excluded.rule_type, \
                    content = excluded.content, \
                    scope = excluded.scope, \
                    wrap = excluded.wrap, \
                    role = excluded.role, \
                    depth = excluded.depth, \
                    position = excluded.position, \
                    updated_at = excluded.updated_at",
            )
            .bind(&rule.id)
            .bind(&rule.name)
            .bind(&rule.rule_type)
            .bind(&rule.content)
            .bind(&rule.scope)
            .bind(wrap_int)
            .bind(&rule.role)
            .bind(rule.depth)
            .bind(&rule.position)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("保存官方预设覆写失败: {e}"))?;
        }
        tx.commit().await?;
        return Ok(());
    }

    let mut tx = db.write_transaction("context.rule.save_user").await?;
    sqlx::query(
        "INSERT INTO tarven_rules \
         (id, name, rule_type, content, scope, wrap, role, depth, position, sort_order, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(id) DO UPDATE SET \
            name = excluded.name, \
            rule_type = excluded.rule_type, \
            content = excluded.content, \
            scope = excluded.scope, \
            wrap = excluded.wrap, \
            role = excluded.role, \
            depth = excluded.depth, \
            position = excluded.position, \
            sort_order = excluded.sort_order, \
            updated_at = excluded.updated_at",
    )
    .bind(&rule.id)
    .bind(&rule.name)
    .bind(&rule.rule_type)
    .bind(&rule.content)
    .bind(&rule.scope)
    .bind(wrap_int)
    .bind(&rule.role)
    .bind(rule.depth)
    .bind(&rule.position)
    .bind(rule.sort_order)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("保存自定义规则失败: {e}"))?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn reset_official_rule(db: &DbState, id: &str) -> Result<(), String> {
    let id = id.trim();
    if !is_official_preset_id(id) {
        return Err("仅官方预设规则支持恢复默认".into());
    }
    let mut tx = db.write_transaction("context.rule.reset_official").await?;
    sqlx::query("DELETE FROM tarven_official_overrides WHERE preset_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("恢复官方预设失败: {e}"))?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn delete_user_rule(db: &DbState, id: &str) -> Result<(), String> {
    let id = id.trim();
    if id.is_empty() {
        return Err("规则标识不能为空".into());
    }
    if is_official_preset_id(id) {
        return Err("官方预设规则不可删除".into());
    }

    let mut tx = db.write_transaction("context.rule.delete").await?;
    sqlx::query("DELETE FROM tarven_rules WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("删除规则失败: {e}"))?;
    sqlx::query("DELETE FROM tarven_owner_rule_states WHERE rule_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("清理规则启用状态失败: {e}"))?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn set_owner_rule_enabled(
    db: &DbState,
    owner_type: &str,
    owner_id: &str,
    rule_id: &str,
    enabled: bool,
) -> Result<(), String> {
    let owner_type = owner_type.trim();
    let owner_id = owner_id.trim();
    let rule_id = rule_id.trim();
    validate_owner_type(owner_type)?;
    if owner_id.is_empty() {
        return Err("会话对象标识不能为空".into());
    }
    if rule_id.is_empty() {
        return Err("规则标识不能为空".into());
    }

    let mut tx = db
        .write_transaction("context.rule.set_owner_enabled")
        .await?;

    if !enabled {
        sqlx::query(
            "DELETE FROM tarven_owner_rule_states WHERE owner_type = ? AND owner_id = ? AND rule_id = ?",
        )
        .bind(owner_type)
        .bind(owner_id)
        .bind(rule_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("关闭规则失败: {e}"))?;
        tx.commit().await?;
        return Ok(());
    }

    let effective_scope: String = if let Some(base) = find_official_preset(rule_id) {
        let override_scope: Option<String> = sqlx::query_scalar(
            "SELECT scope FROM tarven_official_overrides WHERE preset_id = ?",
        )
        .bind(rule_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| format!("校验官方预设作用域失败: {e}"))?;
        override_scope.unwrap_or_else(|| base.scope.clone())
    } else {
        sqlx::query_scalar("SELECT scope FROM tarven_rules WHERE id = ?")
            .bind(rule_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| format!("校验规则存在性失败: {e}"))?
            .ok_or_else(|| format!("注入规则不存在: {rule_id}"))?
    };

    if !is_scope_applicable(&effective_scope, Some(owner_type)) {
        return Err("该规则的生效范围不适用于当前对话对象".into());
    }

    let now = Local::now().timestamp_millis();
    sqlx::query(
        "INSERT INTO tarven_owner_rule_states (owner_type, owner_id, rule_id, updated_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT(owner_type, owner_id, rule_id) DO UPDATE SET updated_at = excluded.updated_at",
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(rule_id)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("开启规则失败: {e}"))?;

    tx.commit().await?;
    Ok(())
}

pub(crate) async fn reorder_user_rules(
    db: &DbState,
    rule_ids: &[String],
) -> Result<(), String> {
    let now = Local::now().timestamp_millis();
    let mut tx = db.write_transaction("context.rule.reorder").await?;
    let mut user_order: i32 = 0;

    for id in rule_ids {
        let trimmed = id.trim();
        if trimmed.is_empty() || is_official_preset_id(trimmed) {
            continue;
        }
        sqlx::query("UPDATE tarven_rules SET sort_order = ?, updated_at = ? WHERE id = ?")
            .bind(user_order)
            .bind(now)
            .bind(trimmed)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("更新规则排序失败 ({trimmed}): {e}"))?;
        user_order += 1;
    }

    tx.commit().await?;
    Ok(())
}

pub(crate) async fn import_user_rules_in_tx(
    connection: &mut SqliteConnection,
    rules: &[TarvenRule],
) -> Result<(), String> {
    let now = Local::now().timestamp_millis();
    for rule in rules {
        let id = rule.id.trim();
        if id.is_empty() || is_official_preset_id(id) {
            continue;
        }
        let mut normalized = rule.clone();
        normalized.id = id.to_string();
        normalized.normalize();
        let wrap_int = i64::from(normalized.wrap);

        sqlx::query(
            "INSERT INTO tarven_rules \
             (id, name, rule_type, content, scope, wrap, role, depth, position, sort_order, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET \
                name = excluded.name, \
                rule_type = excluded.rule_type, \
                content = excluded.content, \
                scope = excluded.scope, \
                wrap = excluded.wrap, \
                role = excluded.role, \
                depth = excluded.depth, \
                position = excluded.position, \
                sort_order = excluded.sort_order, \
                updated_at = excluded.updated_at",
        )
        .bind(&normalized.id)
        .bind(&normalized.name)
        .bind(&normalized.rule_type)
        .bind(&normalized.content)
        .bind(&normalized.scope)
        .bind(wrap_int)
        .bind(&normalized.role)
        .bind(normalized.depth)
        .bind(&normalized.position)
        .bind(normalized.sort_order)
        .bind(now)
        .bind(now)
        .execute(&mut *connection)
        .await
        .map_err(|e| format!("导入注入规则失败 {}: {}", normalized.id, e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::chat::context_injection::OFFICIAL_SYSTEM_META_ID;
    use sqlx::sqlite::SqlitePoolOptions;
    use std::path::PathBuf;

    async fn setup_test_db() -> DbState {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("run migrations");
        DbState::new(pool, PathBuf::new())
    }

    #[tokio::test]
    async fn owner_states_default_off_isolated_and_triggers_clean_orphans() {
        let db = setup_test_db().await;

        // 1. 默认全关：热路径短路为空，列表返回 3 条官方预设且全关
        let empty_active = fetch_active_rules_for_owner(&db, "agent", "keqing")
            .await
            .unwrap();
        assert!(empty_active.is_empty());

        let initial_list = list_rules_for_owner(&db, Some(("agent", "keqing")))
            .await
            .unwrap();
        assert_eq!(initial_list.len(), 3);
        assert!(initial_list.iter().all(|r| !r.is_enabled && r.is_official));

        // 2. 新建一条仅群聊的用户规则：单聊对象不可开启，群聊对象可开启
        let group_rule = TarvenRule {
            id: "rule_group_only".into(),
            name: "群聊规则".into(),
            rule_type: "user_suffix".into(),
            content: "群聊专属后缀".into(),
            scope: "group".into(),
            wrap: true,
            position: Some("append".into()),
            sort_order: 0,
            ..TarvenRule::default()
        };
        save_rule(&db, group_rule).await.unwrap();

        let err = set_owner_rule_enabled(&db, "agent", "keqing", "rule_group_only", true).await;
        assert!(err.is_err());

        set_owner_rule_enabled(&db, "group", "dev_room", "rule_group_only", true)
            .await
            .unwrap();

        // 3. A 角色开启官方预设不影响 B 角色
        set_owner_rule_enabled(&db, "agent", "keqing", OFFICIAL_SYSTEM_META_ID, true)
            .await
            .unwrap();
        let keqing_active = fetch_active_rules_for_owner(&db, "agent", "keqing")
            .await
            .unwrap();
        assert_eq!(keqing_active.len(), 1);
        assert_eq!(keqing_active[0].id, OFFICIAL_SYSTEM_META_ID);

        let other_active = fetch_active_rules_for_owner(&db, "agent", "ganyu")
            .await
            .unwrap();
        assert!(other_active.is_empty());

        // 4. 编辑官方预设落覆写表，恢复默认自净删除
        let mut edited_official = find_official_preset(OFFICIAL_SYSTEM_META_ID)
            .unwrap()
            .clone();
        edited_official.content = "自定义环境 {{AppVersion}}".into();
        save_rule(&db, edited_official).await.unwrap();

        let after_edit = list_rules_for_owner(&db, Some(("agent", "keqing")))
            .await
            .unwrap();
        let meta_item = after_edit
            .iter()
            .find(|r| r.id == OFFICIAL_SYSTEM_META_ID)
            .unwrap();
        assert!(meta_item.is_customized);
        assert_eq!(meta_item.content, "自定义环境 {{AppVersion}}");

        reset_official_rule(&db, OFFICIAL_SYSTEM_META_ID)
            .await
            .unwrap();
        let after_reset = list_rules_for_owner(&db, Some(("agent", "keqing")))
            .await
            .unwrap();
        let meta_reset = after_reset
            .iter()
            .find(|r| r.id == OFFICIAL_SYSTEM_META_ID)
            .unwrap();
        assert!(!meta_reset.is_customized);

        // 5. SQLite Trigger：Agent 逻辑删除自动清理其规则开关状态；删除用户规则自动清理群聊状态
        {
            let mut tx = db.write_transaction("test.seed_agent").await.unwrap();
            sqlx::query(
                "INSERT INTO agents (owner_type, agent_id, name, model, updated_at) \
                 VALUES ('agent', 'keqing', '刻晴', 'gpt-4o', 1)",
            )
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                "UPDATE agents SET deleted_at = 100 WHERE owner_type = 'agent' AND agent_id = 'keqing'",
            )
            .execute(&mut *tx)
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        let keqing_after_tombstone = fetch_active_rules_for_owner(&db, "agent", "keqing")
            .await
            .unwrap();
        assert!(keqing_after_tombstone.is_empty());

        delete_user_rule(&db, "rule_group_only").await.unwrap();
        let group_after_rule_del = fetch_active_rules_for_owner(&db, "group", "dev_room")
            .await
            .unwrap();
        assert!(group_after_rule_del.is_empty());
    }
}
