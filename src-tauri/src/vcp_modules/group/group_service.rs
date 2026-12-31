// GroupService: 处理群组(Agent Group)配置与生命周期的核心模块 (IPC 层)
// 职责: 作为 Tauri 命令入口，处理群组业务逻辑，完全面向 SQLite 存储。

use crate::vcp_modules::chat::{
    chat_focus::DeleteScope, chat_navigation::observe_target_deletion,
    voice_service::VoiceCallState,
};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::group_types::{
    parse_group_mode_settings, parse_member_tags, serialize_member_tags, GroupChatMode,
    GroupConfig, GroupLocalSettings, GroupLocalSettingsPatch, MemberTags,
};
use crate::vcp_modules::infra::utils::desktop_compatible_id_base;
use crate::vcp_modules::topic_types::{
    refresh_topic_activity, MessageKey, OwnerKey, Topic, TopicKey,
};
use dashmap::DashMap;
use sqlx::{Row, SqliteConnection};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as CacheCommitMutex};
use tauri::{AppHandle, Manager, Runtime, State};
use tokio::sync::Mutex;

/// GroupManagerState 的全局状态
pub struct GroupManagerState {
    /// 配置缓存: group_id -> GroupConfig
    pub caches: DashMap<String, GroupConfig>,
    /// 任务队列锁: group_id -> Mutex
    pub locks: DashMap<String, Arc<Mutex<()>>>,
    /// 同步写绕过 Facade 时推进的缓存代次，阻止旧数据库快照迟到回填。
    cache_generation: AtomicU64,
    /// 只保护 generation 校验与 DashMap 提交/清空，不跨任何 await。
    cache_commit: CacheCommitMutex<()>,
}

impl GroupManagerState {
    pub fn new() -> Self {
        Self {
            caches: DashMap::new(),
            locks: DashMap::new(),
            cache_generation: AtomicU64::new(0),
            cache_commit: CacheCommitMutex::new(()),
        }
    }

    pub async fn acquire_lock(&self, group_id: &str) -> Arc<Mutex<()>> {
        self.locks
            .entry(group_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .value()
            .clone()
    }

    fn current_cache_generation(&self) -> u64 {
        self.cache_generation.load(Ordering::Acquire)
    }

    fn insert_cache_if_current(&self, group_id: String, config: GroupConfig, generation: u64) {
        let _commit_guard = self
            .cache_commit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.cache_generation.load(Ordering::Acquire) == generation {
            self.caches.insert(group_id, config);
        }
    }

    pub fn invalidate_cache(&self) {
        let _commit_guard = self
            .cache_commit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.caches.clear();
        self.cache_generation.fetch_add(1, Ordering::Release);
    }
}

fn stored_group_field<T>(
    row: &sqlx::sqlite::SqliteRow,
    column: &str,
    default: T,
    changed: &mut bool,
) -> Result<T, String>
where
    T: for<'r> sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite>,
{
    match row.try_get(column) {
        Ok(value) => Ok(value),
        Err(sqlx::Error::ColumnDecode { .. }) => {
            *changed = true;
            Ok(default)
        }
        Err(error) => Err(error.to_string()),
    }
}

fn decode_group_local_settings_from_row(
    row: &sqlx::sqlite::SqliteRow,
    mode_str: &str,
    changed: &mut bool,
) -> Result<GroupLocalSettings, String> {
    let defaults = GroupLocalSettings::default();
    let chat_mode = GroupChatMode::from_mode_str(mode_str);
    let raw_mode_settings: String =
        stored_group_field(row, "mode_settings_json", "{}".into(), changed)?;
    let mode_settings = parse_group_mode_settings(Some(&raw_mode_settings));
    let canonical_ms = serde_json::to_string(&mode_settings).unwrap_or_else(|_| "{}".to_string());
    if raw_mode_settings != canonical_ms {
        *changed = true;
    }
    let enable_win_raw: i64 =
        stored_group_field(row, "enable_context_message_window", 0, changed)?;
    let enable_context_message_window = match enable_win_raw {
        0 => false,
        1 => true,
        _ => {
            *changed = true;
            defaults.enable_context_message_window
        }
    };
    let win_size_raw: i64 = stored_group_field(
        row,
        "context_message_window_size",
        i64::from(defaults.context_message_window_size),
        changed,
    )?;
    let context_message_window_size = if (1..=10_000).contains(&win_size_raw) {
        win_size_raw as u32
    } else {
        *changed = true;
        defaults.context_message_window_size
    };
    let mut settings = GroupLocalSettings {
        chat_mode,
        mode_settings,
        enable_context_message_window,
        context_message_window_size,
    };
    settings.normalize();
    Ok(settings)
}

/// Decode unified group configuration leaves directly from `groups` table.
fn decode_group_fields(row: &sqlx::sqlite::SqliteRow) -> Result<(GroupConfig, bool), String> {
    let defaults = GroupConfig::default();
    let mut changed = false;
    let name = stored_group_field(row, "name", defaults.name, &mut changed)?;
    let raw_mode = stored_group_field(row, "mode", defaults.mode, &mut changed)?;
    let parsed_mode = GroupChatMode::from_mode_str(&raw_mode);
    let mode = parsed_mode.as_str().to_string();
    if raw_mode != mode {
        changed = true;
    }
    let local_settings = decode_group_local_settings_from_row(row, &mode, &mut changed)?;
    let group_prompt =
        stored_group_field(row, "group_prompt", defaults.group_prompt, &mut changed)?;
    let invite_prompt =
        stored_group_field(row, "invite_prompt", defaults.invite_prompt, &mut changed)?;
    let unified_model =
        stored_group_field(row, "unified_model", defaults.unified_model, &mut changed)?;
    let unified: i64 = stored_group_field(row, "use_unified_model", 0, &mut changed)?;
    let use_unified_model = match unified {
        0 => false,
        1 => true,
        _ => {
            changed = true;
            defaults.use_unified_model
        }
    };
    let tag_match_mode = stored_group_field(
        row,
        "tag_match_mode",
        defaults.tag_match_mode.clone(),
        &mut changed,
    )?;
    let tag_match_mode = match tag_match_mode.as_deref() {
        None | Some("strict" | "natural") => tag_match_mode,
        _ => {
            changed = true;
            defaults.tag_match_mode
        }
    };
    let raw_tags: String = stored_group_field(row, "member_tags", "{}".into(), &mut changed)?;
    let member_tags = match parse_member_tags(&raw_tags) {
        Ok(tags) => tags,
        Err(_) => {
            changed = true;
            // Each dynamic tag is a string leaf; keep valid neighboring tags.
            crate::vcp_modules::settings_manager::schema::parse_config_json(
                &raw_tags,
                &serde_json::json!({}),
            )
            .as_object()
            .cloned()
            .map(|tags| {
                tags.into_iter()
                    .filter(|(id, _)| !id.is_empty())
                    .map(|(id, value)| (id, value.as_str().unwrap_or_default().to_owned()))
                    .collect()
            })
            .unwrap_or_default()
        }
    };
    Ok((
        GroupConfig {
            name,
            mode,
            group_prompt,
            invite_prompt,
            use_unified_model,
            unified_model,
            tag_match_mode,
            member_tags: Some(member_tags),
            local_settings,
            ..GroupConfig::default()
        },
        changed,
    ))
}

async fn stored_group_configuration_rows<'a, E>(
    executor: E,
    group_id: Option<&str>,
) -> Result<Vec<sqlx::sqlite::SqliteRow>, String>
where
    E: sqlx::Executor<'a, Database = sqlx::Sqlite>,
{
    match group_id {
        Some(group_id) => sqlx::query(
            "SELECT * FROM groups WHERE owner_type='group' AND group_id=? AND deleted_at IS NULL",
        )
        .bind(group_id)
        .fetch_all(executor)
        .await,
        None => {
            sqlx::query("SELECT * FROM groups WHERE owner_type='group' AND deleted_at IS NULL")
                .fetch_all(executor)
                .await
        }
    }
    .map_err(|error| error.to_string())
}

/// Repair only the requested group, or all groups for a list read. Re-reading
/// within the write transaction preserves concurrent edits and shared hashes.
pub(crate) async fn normalize_group_configurations<F>(
    db: &DbState,
    group_id: Option<&str>,
    mut on_repaired: F,
) -> Result<bool, String>
where
    F: FnMut() + Send + 'static,
{
    let db = db.clone();
    let group_id = group_id.map(str::to_owned);
    tokio::spawn(async move {
        let rows = stored_group_configuration_rows(&db.pool, group_id.as_deref()).await?;
        let mut needed = false;
        for row in &rows {
            if decode_group_fields(row)?.1 { needed = true; break; }
        }
        if !needed { return Ok(false); }
        let mut tx = db.write_transaction("identity.group.normalize_config").await?;
        let rows = stored_group_configuration_rows(&mut *tx, group_id.as_deref()).await?;
        let mut changed = false;
        for row in rows {
            let (mut config, invalid) = decode_group_fields(&row)?;
            if !invalid { continue; }
            config.id = row.try_get("group_id").map_err(|error| error.to_string())?;
            config.created_at = row.try_get("created_at").map_err(|error| error.to_string())?;
            config.members = sqlx::query_scalar("SELECT agent_id FROM group_members WHERE group_id=? ORDER BY sort_order ASC")
                .bind(&config.id).fetch_all(&mut *tx).await.map_err(|error| error.to_string())?;
            let mode_settings_json = serde_json::to_string(&config.local_settings.mode_settings)
                .map_err(|e| e.to_string())?;
            sqlx::query("UPDATE groups SET name=?,mode=?,mode_settings_json=?,enable_context_message_window=?,context_message_window_size=?,group_prompt=?,invite_prompt=?,use_unified_model=?,unified_model=?,tag_match_mode=?,member_tags=?,updated_at=? WHERE owner_type='group' AND group_id=?")
                .bind(&config.name)
                .bind(&config.mode)
                .bind(&mode_settings_json)
                .bind(i32::from(config.local_settings.enable_context_message_window))
                .bind(config.local_settings.context_message_window_size as i32)
                .bind(&config.group_prompt).bind(&config.invite_prompt)
                .bind(i32::from(config.use_unified_model)).bind(&config.unified_model).bind(&config.tag_match_mode)
                .bind(serialize_member_tags(config.member_tags.as_ref())?)
                .bind(crate::vcp_modules::infra::utils::now_millis()).bind(&config.id)
                .execute(&mut *tx).await.map_err(|error| error.to_string())?;
            changed = true;
        }
        tx.commit().await.map_err(|error| error.to_string())?;
        if changed { on_repaired(); }
        Ok(changed)
    }).await.map_err(|error| format!("群组配置修复任务异常：{error}"))?
}

/// Export group behavior preferences directly from the unified `groups` table.
pub async fn export_group_local_settings(
    db: &DbState,
) -> Result<BTreeMap<String, GroupLocalSettings>, String> {
    let rows = sqlx::query(
        "SELECT group_id, mode, mode_settings_json, enable_context_message_window, context_message_window_size
         FROM groups WHERE owner_type = 'group' AND deleted_at IS NULL ORDER BY group_id",
    )
    .fetch_all(&db.pool)
    .await
    .map_err(|error| error.to_string())?;
    let mut out = BTreeMap::new();
    for row in rows {
        let group_id: String = row.try_get("group_id").map_err(|error| error.to_string())?;
        let mode: String = row.try_get("mode").unwrap_or_else(|_| "sequential".into());
        let mut ignored = false;
        let settings = decode_group_local_settings_from_row(&row, &mode, &mut ignored)?;
        out.insert(group_id, settings);
    }
    Ok(out)
}

pub fn parse_group_local_settings_backup(
    value: &serde_json::Value,
) -> Result<BTreeMap<String, GroupLocalSettingsPatch>, String> {
    let mut preferences = BTreeMap::new();
    let Some(source) = value.as_object() else {
        return Ok(preferences);
    };
    for (group_id, value) in source {
        if group_id.trim().is_empty() {
            continue;
        }
        let patch = GroupLocalSettingsPatch::parse(value)?;
        if !patch.is_empty() {
            preferences.insert(group_id.clone(), patch);
        }
    }
    Ok(preferences)
}

/// 调用者持有 settings 导入事务；本函数不提交，提交后须失效 GroupManagerState 缓存。
/// 缺失字段保留原值；仅恢复本机已有存活群。返回是否有尚未同步的群，墓碑静默跳过。
pub async fn import_group_local_settings(
    connection: &mut SqliteConnection,
    preferences: &BTreeMap<String, GroupLocalSettingsPatch>,
) -> Result<bool, String> {
    let mut missing_groups = false;
    for (group_id, patch) in preferences {
        if group_id.trim().is_empty() || patch.is_empty() {
            continue;
        }
        let row = sqlx::query(
            "SELECT deleted_at, mode, mode_settings_json, enable_context_message_window, context_message_window_size
             FROM groups WHERE owner_type='group' AND group_id=?",
        )
        .bind(group_id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|error| error.to_string())?;
        let Some(row) = row else {
            missing_groups = true;
            continue;
        };
        let deleted_at: Option<i64> = row.try_get("deleted_at").map_err(|e| e.to_string())?;
        if deleted_at.is_some() {
            continue;
        }
        let mode: String = row.try_get("mode").unwrap_or_else(|_| "sequential".into());
        let mut ignored = false;
        let current = decode_group_local_settings_from_row(&row, &mode, &mut ignored)?;
        let mut restored = patch.apply(&current)?;
        restored.normalize();
        let mode_settings_json =
            serde_json::to_string(&restored.mode_settings).map_err(|e| e.to_string())?;
        sqlx::query(
            "UPDATE groups
             SET mode = ?, mode_settings_json = ?,
                 enable_context_message_window = ?, context_message_window_size = ?
             WHERE owner_type = 'group' AND group_id = ? AND deleted_at IS NULL",
        )
        .bind(restored.chat_mode.as_str())
        .bind(&mode_settings_json)
        .bind(i32::from(restored.enable_context_message_window))
        .bind(restored.context_message_window_size as i32)
        .bind(group_id)
        .execute(&mut *connection)
        .await
        .map_err(|error| error.to_string())?;
    }
    Ok(missing_groups)
}

#[tauri::command]
pub async fn read_group_config<R: Runtime>(
    app_handle: AppHandle<R>,
    state: State<'_, GroupManagerState>,
    group_id: String,
) -> Result<GroupConfig, String> {
    read_group_config_internal(&app_handle, &state, &group_id).await
}

pub async fn read_group_config_internal<R: Runtime>(
    app_handle: &AppHandle<R>,
    state: &GroupManagerState,
    group_id: &str,
) -> Result<GroupConfig, String> {
    let mutex = state.acquire_lock(group_id).await;
    let _lock = mutex.lock().await;
    read_group_config_locked(app_handle, state, group_id).await
}

async fn read_group_config_locked<R: Runtime>(
    app_handle: &AppHandle<R>,
    state: &GroupManagerState,
    group_id: &str,
) -> Result<GroupConfig, String> {
    if let Some(cached) = state.caches.get(group_id) {
        return Ok(cached.value().clone());
    }
    let db_state = app_handle.state::<DbState>();
    let app = app_handle.clone();
    normalize_group_configurations(&db_state, Some(group_id), move || {
        if let Some(state) = app.try_state::<GroupManagerState>() {
            state.invalidate_cache();
        }
    })
    .await?;
    let cache_generation = state.current_cache_generation();
    let pool = &db_state.pool;

    let group_row: Option<sqlx::sqlite::SqliteRow> = sqlx::query(
        "SELECT g.name, g.mode, g.mode_settings_json, g.enable_context_message_window, g.context_message_window_size, g.group_prompt, g.invite_prompt, g.use_unified_model, g.unified_model, g.tag_match_mode, g.member_tags, g.created_at, av.dominant_color
         FROM groups g
         LEFT JOIN avatars av ON av.owner_id = g.group_id AND av.owner_type = 'group' AND av.deleted_at IS NULL
         WHERE g.owner_type = 'group' AND g.group_id = ? AND g.deleted_at IS NULL"
    )
    .bind(group_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;

    if let Some(row) = group_row {
        use sqlx::Row;
        let avatar_calculated_color = row
            .try_get::<Option<String>, _>("dominant_color")
            .ok()
            .flatten();

        let member_rows: Vec<sqlx::sqlite::SqliteRow> = sqlx::query(
            "SELECT agent_id FROM group_members WHERE group_id = ? ORDER BY sort_order ASC",
        )
        .bind(group_id)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;

        let mut members = Vec::new();
        for mr in member_rows {
            let aid: String = mr.try_get("agent_id").map_err(|error| error.to_string())?;
            members.push(aid);
        }
        let (fields, _) = decode_group_fields(&row)?;

        let topic_rows: Vec<sqlx::sqlite::SqliteRow> = sqlx::query(
            "SELECT topic_id, title, created_at, unread, unread_count, msg_count 
             FROM topics WHERE owner_type = 'group' AND owner_id = ? AND deleted_at IS NULL AND is_archived = 0 ORDER BY updated_at DESC"
        )
        .bind(group_id)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;

        let mut topics = Vec::new();
        for tr in topic_rows {
            topics.push(Topic {
                id: tr.get("topic_id"),
                name: tr.get("title"),
                created_at: tr.get("created_at"),
                unread: tr.get::<i32, _>("unread") != 0,
                unread_count: tr.get("unread_count"),
                msg_count: tr.get("msg_count"),
                owner_id: group_id.to_string(),
                owner_type: "group".to_string(),
            });
        }

        let config = GroupConfig {
            id: group_id.to_string(),
            avatar_calculated_color,
            members,
            topics,
            created_at: row
                .try_get("created_at")
                .map_err(|error| error.to_string())?,
            ..fields
        };

        state.insert_cache_if_current(group_id.to_string(), config.clone(), cache_generation);
        return Ok(config);
    }

    Err(format!("Group {} not found", group_id))
}

#[tauri::command]
pub async fn save_group_config(
    app_handle: AppHandle,
    state: State<'_, GroupManagerState>,
    mut group: GroupConfig,
) -> Result<GroupConfig, String> {
    let group_id = if group.id.is_empty() {
        return Err("Group ID cannot be empty".to_string());
    } else {
        group.id.clone()
    };
    group.sync_unified_mode(true);

    let mutex = state.acquire_lock(&group_id).await;
    let _lock = mutex.lock().await;

    internal_write_group_config(&app_handle, &state, &group_id, &group).await
}

#[tauri::command]
pub async fn get_groups(
    app_handle: AppHandle,
    _state: State<'_, GroupManagerState>,
) -> Result<Vec<GroupConfig>, String> {
    let start_total = std::time::Instant::now();
    let db_state = app_handle.state::<DbState>();
    let app = app_handle.clone();
    normalize_group_configurations(&db_state, None, move || {
        if let Some(state) = app.try_state::<GroupManagerState>() {
            state.invalidate_cache();
        }
    })
    .await?;
    let pool = &db_state.pool;

    let start_groups = std::time::Instant::now();
    // 1. 查询所有未删除群组的基础配置及 avatars 主色
    let group_rows = sqlx::query(
        "SELECT g.group_id, g.name, g.mode, g.mode_settings_json, g.enable_context_message_window, g.context_message_window_size, g.group_prompt, g.invite_prompt, g.use_unified_model, g.unified_model, g.tag_match_mode, g.member_tags, g.created_at, av.dominant_color
         FROM groups g
         LEFT JOIN avatars av ON av.owner_id = g.group_id AND av.owner_type = 'group' AND av.deleted_at IS NULL
         WHERE g.owner_type = 'group' AND g.deleted_at IS NULL"
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let duration_groups = start_groups.elapsed();

    if group_rows.is_empty() {
        log::info!(
            "[Profile] get_groups total: {}ms (empty)",
            start_total.elapsed().as_millis()
        );
        return Ok(Vec::new());
    }

    let start_members = std::time::Instant::now();
    // 2. 一次性查询所有群组成员
    let member_rows = sqlx::query(
        "SELECT group_id, agent_id
         FROM group_members 
         ORDER BY group_id, sort_order ASC",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let duration_members = start_members.elapsed();

    let start_mapping = std::time::Instant::now();
    use std::collections::HashMap;

    // 分组整理 members；完整 memberTags 由 groups 表直接保存。
    let mut group_members: HashMap<String, Vec<String>> = HashMap::new();

    for mr in member_rows {
        use sqlx::Row;
        let gid: String = mr.try_get("group_id").map_err(|error| error.to_string())?;
        let aid: String = mr.try_get("agent_id").map_err(|error| error.to_string())?;

        group_members.entry(gid).or_default().push(aid);
    }

    // 组装列表；实体缓存只允许在 per-ID 锁内填充。
    let mut groups = Vec::new();
    for row in group_rows {
        use sqlx::Row;
        let group_id: String = row.try_get("group_id").map_err(|error| error.to_string())?;
        let avatar_calculated_color = row
            .try_get::<Option<String>, _>("dominant_color")
            .ok()
            .flatten();

        let members = group_members.remove(&group_id).unwrap_or_default();
        let (fields, _) = decode_group_fields(&row)?;

        let config = GroupConfig {
            id: group_id.clone(),
            avatar_calculated_color,
            members,
            topics: vec![], // 优化：话题改为前端选中时流式懒加载，初始置为空
            created_at: row
                .try_get("created_at")
                .map_err(|error| error.to_string())?,
            ..fields
        };

        groups.push(config);
    }
    let duration_mapping = start_mapping.elapsed();

    log::info!(
        "[Profile] get_groups finished. Total: {}ms | SQL Groups: {}ms | SQL Members: {}ms | Map & Cache: {}ms",
        start_total.elapsed().as_millis(),
        duration_groups.as_millis(),
        duration_members.as_millis(),
        duration_mapping.as_millis()
    );

    Ok(groups)
}

#[tauri::command]
pub async fn update_group_config(
    app_handle: AppHandle,
    state: State<'_, GroupManagerState>,
    group_id: String,
    updates: serde_json::Value,
) -> Result<GroupConfig, String> {
    let mutex = state.acquire_lock(&group_id).await;
    let _lock = mutex.lock().await;

    let updates_obj = updates
        .as_object()
        .ok_or_else(|| "群配置补丁必须为对象".to_string())?;

    // 增量编辑必须从最新持久视图读取；同步写入不通过 GroupManagerState 的缓存。
    state.caches.remove(&group_id);
    let config = read_group_config_locked(&app_handle, &state, &group_id).await?;

    let mut config_val = serde_json::to_value(&config).map_err(|e| e.to_string())?;

    // Apply nested modeSettings / local settings patches cleanly without wiping untouched subfields.
    let mut patched_local = config.local_settings.clone();
    let local_patch = GroupLocalSettingsPatch::parse(&updates)?;
    if !local_patch.is_empty() {
        patched_local = local_patch.apply(&patched_local)?;
    }

    let prefer_chat_mode = updates_obj.contains_key("chatMode") || !updates_obj.contains_key("mode");
    if let Some(config_obj) = config_val.as_object_mut() {
        for (k, v) in updates_obj {
            config_obj.insert(k.clone(), v.clone());
        }
    }

    let mut new_config: GroupConfig =
        serde_json::from_value(config_val).map_err(|e| e.to_string())?;
    if !local_patch.is_empty() {
        new_config.local_settings = patched_local;
    }
    new_config.sync_unified_mode(prefer_chat_mode);

    internal_write_group_config(&app_handle, &state, &group_id, &new_config).await
}

#[tauri::command]
pub async fn create_group(
    app_handle: AppHandle,
    state: State<'_, GroupManagerState>,
    name: String,
) -> Result<GroupConfig, String> {
    let cache_generation = state.current_cache_generation();
    let timestamp = crate::vcp_modules::infra::utils::now_millis();

    let base_id = desktop_compatible_id_base(&name);
    let group_id = format!("{}_{}", base_id, timestamp);

    let default_topic_id = format!("group_topic_{}", timestamp);

    let db_state = app_handle.state::<DbState>();

    let mut tx = db_state.write_transaction("identity.group.create").await?;

    let default_topic = Topic {
        id: default_topic_id.clone(),
        name: "主要群聊".to_string(),
        created_at: timestamp,
        unread: false,
        unread_count: 0,
        msg_count: 0,
        owner_id: group_id.clone(),
        owner_type: "group".to_string(),
    };

    let config = GroupConfig {
        id: group_id.clone(),
        name: name.clone(),
        avatar_calculated_color: None,
        members: vec![],
        mode: "sequential".to_string(),
        member_tags: Some(MemberTags::new()),
        group_prompt: Some("".to_string()),
        invite_prompt: Some("现在轮到你{{VCPChatAgentName}}发言了。系统已经为大家添加[xxx的发言：]这样的标记头，以用于区分不同发言来自谁。大家不用自己再输出自己的发言标记头，也不需要讨论发言标记系统，正常聊天即可。".to_string()),
        use_unified_model: false,
        unified_model: Some("".to_string()),
        topics: vec![default_topic.clone()],
        tag_match_mode: Some("strict".to_string()),
        created_at: timestamp,
        local_settings: GroupLocalSettings::default(),
    };

    let member_tags = serialize_member_tags(config.member_tags.as_ref())
        .map_err(|error| format!("Group {group_id} memberTags encode failed: {error}"))?;

    let mode_settings_json =
        serde_json::to_string(&config.local_settings.mode_settings).map_err(|e| e.to_string())?;

    sqlx::query(
        "INSERT INTO groups (
            owner_type, group_id, name, mode, mode_settings_json,
            enable_context_message_window, context_message_window_size,
            group_prompt, invite_prompt, use_unified_model, unified_model,
            tag_match_mode, member_tags, created_at, updated_at
         ) VALUES ('group', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&group_id)
    .bind(&name)
    .bind(&config.mode)
    .bind(&mode_settings_json)
    .bind(i32::from(config.local_settings.enable_context_message_window))
    .bind(config.local_settings.context_message_window_size as i32)
    .bind(&config.group_prompt)
    .bind(&config.invite_prompt)
    .bind(if config.use_unified_model { 1 } else { 0 })
    .bind(&config.unified_model)
    .bind(&config.tag_match_mode)
    .bind(member_tags)
    .bind(timestamp)
    .bind(timestamp)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    for topic in &config.topics {
        sqlx::query(
            "INSERT INTO topics (topic_id, owner_type, owner_id, title, created_at, updated_at) 
             VALUES (?, 'group', ?, ?, ?, ?)",
        )
        .bind(&topic.id)
        .bind(&group_id)
        .bind(&topic.name)
        .bind(topic.created_at)
        .bind(timestamp)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        let key = TopicKey::new("group", &group_id, &topic.id);
        refresh_topic_activity(&mut tx, &key).await?;
    }

    let hub_tracking =
        crate::vcp_modules::hub::ports::HubMutationPort::is_tracking_enabled(&app_handle);
    let mut recorded = false;
    if hub_tracking {
        let mut create_config = group_config_to_hub_json(&config);
        if let Some(obj) = create_config.as_object_mut() {
            obj.insert(
                "topics".to_string(),
                serde_json::Value::Array(
                    config
                        .topics
                        .iter()
                        .map(|t| {
                            serde_json::json!({
                                "id": t.id,
                                "name": t.name,
                                "createdAt": t.created_at,
                            })
                        })
                        .collect(),
                ),
            );
        }
        recorded |= crate::vcp_modules::hub::ports::HubMutationPort::record_in_tx(
            &mut tx,
            true,
            crate::vcp_modules::hub::ports::HubMutation::OwnerCreate {
                owner_type: "group",
                owner_id: &group_id,
                name: &config.name,
                config: create_config,
            },
        )
        .await?;
        for topic in &config.topics {
            let key = TopicKey::new("group", &group_id, &topic.id);
            recorded |= crate::vcp_modules::hub::ports::HubMutationPort::record_in_tx(
                &mut tx,
                true,
                crate::vcp_modules::hub::ports::HubMutation::TopicCreate {
                    key: &key,
                    title: &topic.name,
                },
            )
            .await?;
        }
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    crate::vcp_modules::hub::ports::HubMutationPort::notify_if_recorded(&app_handle, recorded);
    state.insert_cache_if_current(group_id, config.clone(), cache_generation);
    Ok(config)
}

fn group_config_to_hub_json(config: &GroupConfig) -> serde_json::Value {
    serde_json::json!({
        "name": config.name,
        "mode": config.mode,
        "members": config.members,
        "groupPrompt": config.group_prompt,
        "invitePrompt": config.invite_prompt,
        "useUnifiedModel": config.use_unified_model,
        "unifiedModel": config.unified_model,
        "tagMatchMode": config.tag_match_mode,
        "memberTags": config.member_tags,
        "modeSettings": config.local_settings.mode_settings,
        "enableContextMessageWindow": config.local_settings.enable_context_message_window,
        "contextMessageWindowSize": config.local_settings.context_message_window_size,
    })
}

async fn internal_write_group_config<R: Runtime>(
    app_handle: &AppHandle<R>,
    state: &GroupManagerState,
    group_id: &str,
    config: &GroupConfig,
) -> Result<GroupConfig, String> {
    let cache_generation = state.current_cache_generation();
    let db_state = app_handle.state::<DbState>();
    let hub_tracking =
        crate::vcp_modules::hub::ports::HubMutationPort::is_tracking_enabled(app_handle);

    let now = crate::vcp_modules::infra::utils::now_millis();

    let mut tx = db_state.write_transaction("identity.group.save").await?;

    let existing_row = sqlx::query(
        "SELECT deleted_at, name, mode, mode_settings_json, enable_context_message_window,
                context_message_window_size, group_prompt, invite_prompt, use_unified_model,
                unified_model, tag_match_mode, member_tags, created_at
         FROM groups WHERE owner_type = 'group' AND group_id = ?",
    )
    .bind(group_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if existing_row
        .as_ref()
        .is_some_and(|row| row.try_get::<Option<i64>, _>("deleted_at").ok().flatten().is_some())
    {
        tx.commit().await.map_err(|e| e.to_string())?;
        return Err(format!("Group {group_id} has been deleted"));
    }

    let existing_members: Vec<String> = sqlx::query_scalar(
        "SELECT agent_id FROM group_members WHERE group_id = ? ORDER BY sort_order ASC",
    )
    .bind(group_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    // 仅排除已逻辑删除的成员；保留前向引用成员，避免依赖到达顺序。
    let mut canonical_config = config.clone();
    let mut live_members = Vec::with_capacity(config.members.len());
    for agent_id in &config.members {
        let deleted_at = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT deleted_at FROM agents WHERE agent_id = ?",
        )
        .bind(agent_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        if !matches!(deleted_at, Some(Some(_))) {
            live_members.push(agent_id.clone());
        }
    }
    canonical_config.members = live_members;
    canonical_config.sync_unified_mode(true);
    let member_tags = serialize_member_tags(canonical_config.member_tags.as_ref())
        .map_err(|error| format!("Group {group_id} memberTags encode failed: {error}"))?;
    let mode_settings_json = serde_json::to_string(&canonical_config.local_settings.mode_settings)
        .map_err(|e| e.to_string())?;
    let enable_win = i32::from(canonical_config.local_settings.enable_context_message_window);
    let win_size = canonical_config.local_settings.context_message_window_size as i32;
    let use_unified_int = i32::from(canonical_config.use_unified_model);

    let name_changed = existing_row.as_ref().is_none_or(|row| {
        row.try_get::<String, _>("name").ok().as_deref() != Some(canonical_config.name.as_str())
    });
    let mode_changed = existing_row.as_ref().is_none_or(|row| {
        row.try_get::<String, _>("mode").ok().as_deref() != Some(canonical_config.mode.as_str())
    });
    let mode_settings_changed = existing_row.as_ref().is_none_or(|row| {
        row.try_get::<String, _>("mode_settings_json").ok().as_deref()
            != Some(mode_settings_json.as_str())
    });
    let enable_win_changed = existing_row.as_ref().is_none_or(|row| {
        row.try_get::<i64, _>("enable_context_message_window").ok() != Some(i64::from(enable_win))
    });
    let win_size_changed = existing_row.as_ref().is_none_or(|row| {
        row.try_get::<i64, _>("context_message_window_size").ok() != Some(i64::from(win_size))
    });
    let group_prompt_changed = existing_row.as_ref().is_none_or(|row| {
        row.try_get::<Option<String>, _>("group_prompt")
            .ok()
            .flatten()
            != canonical_config.group_prompt
    });
    let invite_prompt_changed = existing_row.as_ref().is_none_or(|row| {
        row.try_get::<Option<String>, _>("invite_prompt")
            .ok()
            .flatten()
            != canonical_config.invite_prompt
    });
    let use_unified_changed = existing_row.as_ref().is_none_or(|row| {
        row.try_get::<i64, _>("use_unified_model").ok() != Some(i64::from(use_unified_int))
    });
    let unified_model_changed = existing_row.as_ref().is_none_or(|row| {
        row.try_get::<Option<String>, _>("unified_model")
            .ok()
            .flatten()
            != canonical_config.unified_model
    });
    let tag_match_mode_changed = existing_row.as_ref().is_none_or(|row| {
        row.try_get::<Option<String>, _>("tag_match_mode")
            .ok()
            .flatten()
            != canonical_config.tag_match_mode
    });
    let member_tags_changed = existing_row.as_ref().is_none_or(|row| {
        row.try_get::<String, _>("member_tags").ok().as_deref() != Some(member_tags.as_str())
    });
    let created_at_changed = existing_row.as_ref().is_none_or(|row| {
        row.try_get::<i64, _>("created_at").ok() != Some(canonical_config.created_at)
    });
    let members_changed = existing_members != canonical_config.members;

    let any_changed = name_changed
        || mode_changed
        || mode_settings_changed
        || enable_win_changed
        || win_size_changed
        || group_prompt_changed
        || invite_prompt_changed
        || use_unified_changed
        || unified_model_changed
        || tag_match_mode_changed
        || member_tags_changed
        || created_at_changed
        || members_changed;
    if any_changed {
        sqlx::query(
            "INSERT INTO groups (
            owner_type, group_id, name, mode, mode_settings_json,
            enable_context_message_window, context_message_window_size,
            group_prompt, invite_prompt, use_unified_model, unified_model, 
            tag_match_mode, member_tags, created_at, updated_at
        ) VALUES ('group', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(owner_type, group_id) DO UPDATE SET
            name = excluded.name,
            mode = excluded.mode,
            mode_settings_json = excluded.mode_settings_json,
            enable_context_message_window = excluded.enable_context_message_window,
            context_message_window_size = excluded.context_message_window_size,
            group_prompt = excluded.group_prompt,
            invite_prompt = excluded.invite_prompt,
            use_unified_model = excluded.use_unified_model,
            unified_model = excluded.unified_model,
            tag_match_mode = excluded.tag_match_mode,
            member_tags = excluded.member_tags,
            created_at = excluded.created_at,
            updated_at = excluded.updated_at",
        )
        .bind(group_id)
        .bind(&canonical_config.name)
        .bind(&canonical_config.mode)
        .bind(&mode_settings_json)
        .bind(enable_win)
        .bind(win_size)
        .bind(&canonical_config.group_prompt)
        .bind(&canonical_config.invite_prompt)
        .bind(use_unified_int)
        .bind(&canonical_config.unified_model)
        .bind(&canonical_config.tag_match_mode)
        .bind(member_tags)
        .bind(canonical_config.created_at)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        sqlx::query("DELETE FROM group_members WHERE group_id = ?")
            .bind(group_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;

        for (idx, agent_id) in canonical_config.members.iter().enumerate() {
            sqlx::query(
                "INSERT INTO group_members (
                group_id, agent_id, sort_order, updated_at
            ) VALUES (?, ?, ?, ?)",
            )
            .bind(group_id)
            .bind(agent_id)
            .bind(idx as i32)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }

        if hub_tracking {
            // MOB-G8: emit minimal partial patch so single-field edits on mobile do not
            // overwrite unrelated desktop group fields (`saveAgentGroupConfig` merges patches).
            let mut patch_obj = serde_json::Map::new();
            if name_changed {
                patch_obj.insert("name".into(), serde_json::json!(canonical_config.name));
            }
            if mode_changed {
                patch_obj.insert("mode".into(), serde_json::json!(canonical_config.mode));
            }
            if members_changed || existing_row.is_none() {
                patch_obj.insert("members".into(), serde_json::json!(canonical_config.members));
            }
            if group_prompt_changed {
                patch_obj.insert(
                    "groupPrompt".into(),
                    serde_json::json!(canonical_config.group_prompt),
                );
            }
            if invite_prompt_changed {
                patch_obj.insert(
                    "invitePrompt".into(),
                    serde_json::json!(canonical_config.invite_prompt),
                );
            }
            if use_unified_changed {
                patch_obj.insert(
                    "useUnifiedModel".into(),
                    serde_json::json!(canonical_config.use_unified_model),
                );
            }
            if unified_model_changed {
                patch_obj.insert(
                    "unifiedModel".into(),
                    serde_json::json!(canonical_config.unified_model),
                );
            }
            if tag_match_mode_changed {
                patch_obj.insert(
                    "tagMatchMode".into(),
                    serde_json::json!(canonical_config.tag_match_mode),
                );
            }
            if member_tags_changed {
                patch_obj.insert(
                    "memberTags".into(),
                    serde_json::json!(canonical_config.member_tags),
                );
            }
            if mode_settings_changed {
                patch_obj.insert(
                    "modeSettings".into(),
                    serde_json::json!(canonical_config.local_settings.mode_settings),
                );
            }
            if enable_win_changed {
                patch_obj.insert(
                    "enableContextMessageWindow".into(),
                    serde_json::json!(canonical_config.local_settings.enable_context_message_window),
                );
            }
            if win_size_changed {
                patch_obj.insert(
                    "contextMessageWindowSize".into(),
                    serde_json::json!(canonical_config.local_settings.context_message_window_size),
                );
            }
            if !patch_obj.is_empty() {
                crate::vcp_modules::hub::ports::HubMutationPort::record_in_tx(
                    &mut tx,
                    true,
                    crate::vcp_modules::hub::ports::HubMutation::OwnerPatch {
                        owner_type: "group",
                        owner_id: group_id,
                        patch: patch_obj,
                    },
                )
                .await?;
            }
        }
    }

    tx.commit().await.map_err(|e| e.to_string())?;
    crate::vcp_modules::hub::ports::HubMutationPort::notify_if_recorded(
        app_handle,
        any_changed && hub_tracking,
    );
    state.insert_cache_if_current(
        group_id.to_string(),
        canonical_config.clone(),
        cache_generation,
    );
    if any_changed {
        if let Some(turns) =
            app_handle.try_state::<crate::vcp_modules::vcp_client::ActiveGroupTurns>()
        {
            turns.notify_group_changed(group_id);
        }
    }

    Ok(canonical_config)
}

#[tauri::command]
pub async fn delete_group(
    app_handle: AppHandle,
    state: State<'_, GroupManagerState>,
    group_id: String,
) -> Result<bool, String> {
    let _ = delete_group_internal(&app_handle, &state, &group_id).await?;
    Ok(true)
}

pub async fn delete_group_internal<R: Runtime>(
    app_handle: &AppHandle<R>,
    state: &GroupManagerState,
    group_id: &str,
) -> Result<i64, String> {
    let scope = DeleteScope::Owner(OwnerKey::new("group", group_id));
    let calls = app_handle.state::<VoiceCallState>();
    let reservation = calls.reserve_local_delete(scope.clone())?;
    // 与 save/update 共享同一把实体锁，避免迟到写入在删除后重新填充 cache。
    // 锁条目有意保留：删除后若同 ID 被重新创建，仍必须沿用同一所有权串行化。
    let mutex = state.acquire_lock(group_id).await;
    let owner_guard = mutex.lock().await;

    let db_state = app_handle.state::<DbState>();
    let now = crate::vcp_modules::infra::utils::now_millis();
    let mut tx = db_state.write_transaction("identity.group.delete").await?;

    let existing_deleted_at: Option<Option<i64>> = sqlx::query_scalar(
        "SELECT deleted_at FROM groups WHERE owner_type = 'group' AND group_id = ?",
    )
    .bind(group_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    match existing_deleted_at {
        None => {
            tx.commit().await.map_err(|e| e.to_string())?;
            return Err(format!("Group {group_id} does not exist"));
        }
        Some(Some(existing)) => {
            tx.commit().await.map_err(|e| e.to_string())?;
            state.caches.remove(group_id);
            drop(owner_guard);
            observe_target_deletion(app_handle, &scope).await;
            return Ok(existing);
        }
        Some(None) => {}
    }

    let group_delete = sqlx::query(
        "UPDATE groups SET deleted_at = ?
             WHERE owner_type = 'group' AND group_id = ? AND deleted_at IS NULL",
    )
    .bind(now)
    .bind(group_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if group_delete.rows_affected() != 1 {
        return Err(format!("Group {group_id} disappeared during delete"));
    }

    // 级联将该 Group 下的所有话题标记为逻辑删除
    sqlx::query("UPDATE topics SET deleted_at = ? WHERE owner_id = ? AND owner_type = 'group' AND deleted_at IS NULL")
        .bind(now)
        .bind(group_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

    // 级联将该 Group 下所有话题的所有消息标记为逻辑删除
    sqlx::query(
        "UPDATE messages SET deleted_at = ?
         WHERE owner_type = 'group' AND owner_id = ? AND deleted_at IS NULL",
    )
    .bind(now)
    .bind(group_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    // group_members 不是墓碑实体；父 Group 删除后不再保留无消费者的成员关系。
    sqlx::query("DELETE FROM group_members WHERE group_id = ?")
        .bind(group_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

    sqlx::query(
        "DELETE FROM message_attachments
         WHERE owner_type = 'group' AND owner_id = ?",
    )
    .bind(group_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    sqlx::query("DELETE FROM render_cache WHERE owner_type = 'group' AND owner_id = ?")
        .bind(group_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

    sqlx::query("DELETE FROM avatars WHERE owner_type = 'group' AND owner_id = ?")
        .bind(group_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

    let active_keys: Vec<MessageKey> = sqlx::query_as::<_, (String, String)>(
        "SELECT topic_id, msg_id FROM active_generations
         WHERE owner_type = 'group' AND owner_id = ?",
    )
    .bind(group_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .into_iter()
    .map(|(topic_id, msg_id)| MessageKey::new(TopicKey::new("group", group_id, topic_id), msg_id))
    .collect();

    // 级联清除该 Group 下的所有活跃生成，杜绝已删除消息复活
    sqlx::query("DELETE FROM active_generations WHERE owner_id = ? AND owner_type = 'group'")
        .bind(group_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

    let hub_tracking =
        crate::vcp_modules::hub::ports::HubMutationPort::is_tracking_enabled(app_handle);
    let recorded = crate::vcp_modules::hub::ports::HubMutationPort::record_in_tx(
        &mut tx,
        hub_tracking,
        crate::vcp_modules::hub::ports::HubMutation::OwnerDelete {
            owner_type: "group",
            owner_id: group_id,
        },
    )
    .await?;

    tx.commit().await.map_err(|e| e.to_string())?;
    crate::vcp_modules::hub::ports::HubMutationPort::notify_if_recorded(app_handle, recorded);
    if let Some(turns) = app_handle.try_state::<crate::vcp_modules::vcp_client::ActiveGroupTurns>()
    {
        turns.cancel_owner("group", group_id);
    }
    state.caches.remove(group_id);
    drop(owner_guard);
    observe_target_deletion(app_handle, &scope).await;
    drop(reservation);
    for key in active_keys {
        crate::vcp_modules::vcp_client::discard_deleted_generation(app_handle, &key).await;
    }
    Ok(now)
}
