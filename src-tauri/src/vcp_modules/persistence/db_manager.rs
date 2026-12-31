use super::db_write::{DbWriteTransaction, WriteCoordinator};
use sqlx::{sqlite::SqlitePoolOptions, Connection, Pool, Row, Sqlite};
use std::fs;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Manager};

#[derive(Clone)]
pub struct DbState {
    pub(crate) pool: Pool<Sqlite>,
    write_pool: Pool<Sqlite>,
    pub(crate) path: std::path::PathBuf,
    writes: WriteCoordinator,
}

fn build_runtime_connect_options(db_path: &Path) -> sqlx::sqlite::SqliteConnectOptions {
    // 运行期连接只配置 connection-local PRAGMA。journal_mode/page_size/auto_vacuum
    // 由 open_and_check_db 在连接池建立前通过单连接统一 bootstrap，避免池扩容时在
    // WriteCoordinator 外重复触发持久数据库写入。
    sqlx::sqlite::SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true)
        .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
        .busy_timeout(std::time::Duration::from_secs(30))
        .pragma("mmap_size", "268435456")
        .pragma("temp_store", "2")
        .pragma("cache_size", "-8000")
        .pragma("foreign_keys", "1")
}

impl DbState {
    pub(crate) fn new(pool: Pool<Sqlite>, path: std::path::PathBuf) -> Self {
        // Physically isolate the 1-connection SQLx writer pool from the 5-connection read pool
        // on file-backed databases so saturated readers can never block writers.
        let write_pool = if path.as_os_str().is_empty() {
            pool.clone()
        } else {
            SqlitePoolOptions::new()
                .max_connections(1)
                .after_connect(|conn, _| Box::pin(super::db_health::protect_sqlx(conn)))
                .connect_lazy_with(super::db_health::pool_options(
                    build_runtime_connect_options(&path),
                ))
        };
        Self {
            pool,
            write_pool,
            path,
            writes: WriteCoordinator::new(),
        }
    }

    pub(crate) async fn write_transaction(
        &self,
        operation: &'static str,
    ) -> Result<DbWriteTransaction, String> {
        self.writes
            .write_transaction(&self.write_pool, operation)
            .await
    }

    pub(crate) fn write_coordinator(&self) -> &WriteCoordinator {
        &self.writes
    }

    /// 执行 SQLite 物理页面碎片分批回收与查询规划器索引优化
    pub async fn run_incremental_vacuum_optimize(
        &self,
        pages_to_vacuum: i32,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self
            .write_transaction("maintenance.sqlite")
            .await
            .map_err(sqlx::Error::Protocol)?;
        // 1. 分批页整理碎片，防堵大面积 I/O 阻塞
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA incremental_vacuum({})",
            pages_to_vacuum
        )))
        .execute(&mut *tx)
        .await?;
        // 2. 重构索引规划器
        sqlx::query("PRAGMA optimize").execute(&mut *tx).await?;
        tx.commit().await.map_err(sqlx::Error::Protocol)
    }
}

pub async fn init_db(app_handle: &AppHandle) -> Result<(Pool<Sqlite>, std::path::PathBuf), String> {
    // Android 保留 app_config_dir（activity.dataDir）；iOS 使用应用私有 Application Support。
    let config_dir = crate::vcp_modules::file_manager::get_support_root_dir(app_handle)
        .map_err(|e| format!("Config dir failed: {}", e))?;

    // 确保父目录存在
    if !config_dir.exists() {
        fs::create_dir_all(&config_dir).map_err(|e| format!("Create dir failed: {}", e))?;
    }

    let mut db_path = config_dir.clone();
    db_path.push("vcp_avatar.db");

    validate_sqlite_file_set(&db_path)?;
    super::db_health::install(&db_path)?;

    log::info!("[DBManager] Initializing SQLite at: {:?}", db_path);

    let connect_options = build_runtime_connect_options(&db_path);

    let pool = match prepare_database(app_handle, &connect_options, &db_path).await {
        Ok(p) => p,
        Err(DbOpenFailure::Unavailable(e)) => {
            return Err(format!("数据库暂不可用，已保留原文件且不会自动重建: {}", e));
        }
        Err(DbOpenFailure::ConfirmedCorruption(reason)) => {
            log::warn!(
                "[DBManager] Confirmed database corruption: {}. Preserving recovery unit...",
                reason
            );

            let archive_path = archive_corrupt_db(&db_path).await?;
            super::db_health::resume_after_verification(&super::db_health::marker_path(&db_path))
                .map_err(|error| format!("解除已归档数据库写入隔离失败: {error}"))?;
            let recovery_message = format!(
                "检测到数据库损坏，原 DB/WAL/SHM 已完整归档至 {}，正在创建干净数据库",
                archive_path.display()
            );
            log::error!("[DBManager] {}", recovery_message);
            let recovered_at = chrono::Utc::now().timestamp_millis();
            let recovery_notice =
                crate::vcp_modules::infra::lifecycle_state::DatabaseRecoveryNotice {
                    message: recovery_message.clone(),
                    archive_path: archive_path.to_string_lossy().into_owned(),
                    recovered_at,
                };
            {
                let lifecycle = app_handle
                    .state::<crate::vcp_modules::infra::lifecycle_state::LifecycleState>(
                );
                *lifecycle.database_recovery.write().await = Some(recovery_notice.clone());
            }
            let _ = app_handle.emit(
                "vcp-system-event",
                serde_json::json!({
                    "type": "vcp-database-recovery",
                    "status": "warning",
                    "message": recovery_message,
                    "archivePath": recovery_notice.archive_path,
                    "recoveredAt": recovered_at,
                    "source": "Core"
                }),
            );

            // 重新尝试创建并建立干净连接
            match prepare_database(app_handle, &connect_options, &db_path).await {
                Ok(pool) => pool,
                Err(err) => {
                    return Err(format!(
                        "数据库已归档至 {}，但干净数据库创建失败: {}",
                        archive_path.display(),
                        err.message()
                    ));
                }
            }
        }
    };

    use crate::vcp_modules::infra::lifecycle_state::{CoreStatus, LifecycleState};
    let lifecycle = app_handle.state::<LifecycleState>();
    if *lifecycle.status.read().await == CoreStatus::Optimizing {
        *lifecycle.status_message.write().await = "核心引擎初始化中...".into();
        *lifecycle.status.write().await = CoreStatus::Initializing;
    }
    Ok((pool, db_path))
}

async fn prepare_database(
    app_handle: &AppHandle,
    options: &sqlx::sqlite::SqliteConnectOptions,
    db_path: &Path,
) -> Result<Pool<Sqlite>, DbOpenFailure> {
    let checking = || report_database_optimization(app_handle, "正在核查数据库完整性…");
    let pool = open_and_check_db(options, db_path, checking).await?;
    if let Err(error) = run_migrations(&pool).await {
        pool.close().await;
        return Err(check_startup_failure(db_path, checking, error).await);
    }
    Ok(pool)
}

async fn check_startup_failure<F: std::future::Future<Output = ()>>(
    db_path: &Path,
    on_check: impl Fn() -> F,
    error: String,
) -> DbOpenFailure {
    let marker = super::db_health::marker_path(db_path);
    match verify_if_needed(db_path, &marker, on_check).await {
        Ok(()) => DbOpenFailure::Unavailable(error),
        Err(failure) => failure,
    }
}

async fn verify_if_needed<F: std::future::Future<Output = ()>>(
    db_path: &Path,
    marker: &Path,
    on_check: impl Fn() -> F,
) -> Result<(), DbOpenFailure> {
    if super::db_health::is_quarantined()
        || tokio::fs::try_exists(marker)
            .await
            .map_err(|e| DbOpenFailure::Unavailable(e.to_string()))?
    {
        on_check().await;
        verify_before_open(db_path, marker).await?;
    }
    Ok(())
}

async fn report_database_optimization(app: &AppHandle, message: &str) {
    use crate::vcp_modules::infra::lifecycle_state::{CoreStatus, LifecycleState};
    let lifecycle = app.state::<LifecycleState>();
    *lifecycle.status_message.write().await = message.into();
    *lifecycle.status.write().await = CoreStatus::Optimizing;
    let _ = app.emit(
        "vcp-system-event",
        serde_json::json!({
            "type": "vcp-core-status", "status": "optimizing", "message": message, "source": "Core"
        }),
    );
}

async fn open_and_check_db<F: std::future::Future<Output = ()>>(
    connect_options: &sqlx::sqlite::SqliteConnectOptions,
    db_path: &std::path::Path,
    on_check: impl Fn() -> F,
) -> Result<Pool<Sqlite>, DbOpenFailure> {
    let marker = super::db_health::marker_path(db_path);
    verify_if_needed(db_path, &marker, &on_check).await?;

    let mut attempt = 0;
    loop {
        let result = async {
            bootstrap_persistent_pragmas(db_path).await?;
            SqlitePoolOptions::new()
                .max_connections(5)
                .after_connect(|conn, _| Box::pin(super::db_health::protect_sqlx(conn)))
                .connect_with(super::db_health::pool_options(connect_options.clone()))
                .await
        }
        .await;
        match result {
            Ok(pool) => return Ok(pool),
            Err(error) if is_corruption_signal(&error) || super::db_health::is_quarantined() => {
                super::db_health::persist_marker(&marker).map_err(|e| {
                    DbOpenFailure::Unavailable(format!("无法保存数据库核查标志: {e}"))
                })?;
                // A transient error which the independent handle could not
                // reproduce never authorizes replacing the original files.
                return Err(check_startup_failure(db_path, on_check, error.to_string()).await);
            }
            Err(error) => {
                attempt += 1;
                if attempt == 3 {
                    return Err(DbOpenFailure::Unavailable(error.to_string()));
                }
                log::warn!("[DBManager] Database open failed (attempt {attempt}): {error}");
                tokio::time::sleep(std::time::Duration::from_millis(attempt * 50)).await;
            }
        }
    }
}

/// Applies file-persistent SQLite settings once before a runtime pool is opened.
async fn bootstrap_persistent_pragmas(db_path: &Path) -> Result<(), sqlx::Error> {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true)
        .busy_timeout(std::time::Duration::from_secs(30));
    let mut connection = sqlx::sqlite::SqliteConnection::connect_with(&options).await?;
    let result = async {
        // page_size and auto_vacuum must be configured before a new database gains tables or WAL.
        sqlx::query("PRAGMA page_size = 16384")
            .execute(&mut connection)
            .await?;
        sqlx::query("PRAGMA auto_vacuum = 2")
            .execute(&mut connection)
            .await?;
        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode = WAL")
            .fetch_one(&mut connection)
            .await?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            return Err(sqlx::Error::Protocol(format!(
                "SQLite refused WAL mode and reported {journal_mode}"
            )));
        }
        Ok(())
    }
    .await;
    let close_result = connection.close().await;
    result?;
    close_result
}

enum DbOpenFailure {
    Unavailable(String),
    ConfirmedCorruption(String),
}

impl DbOpenFailure {
    fn message(&self) -> &str {
        match self {
            Self::Unavailable(message) => message,
            Self::ConfirmedCorruption(reason) => reason,
        }
    }
}

/// Only called while no application pool or writer owns the database. The
/// verifier uses a separate read-only connection which cannot create a lost
/// main file; normal SQLite locking keeps committed WAL data visible.
async fn verify_before_open(db_path: &Path, marker: &Path) -> Result<(), DbOpenFailure> {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(db_path)
        .read_only(true);
    let check: Result<String, sqlx::Error> = async {
        let mut connection = sqlx::SqliteConnection::connect_with(&options).await?;
        let result = sqlx::query_scalar("PRAGMA integrity_check(1)")
            .fetch_one(&mut connection)
            .await;
        connection.close().await?;
        result
    }
    .await;
    match check {
        Ok(result) if result.trim().eq_ignore_ascii_case("ok") => {
            super::db_health::resume_after_verification(marker)
                .map_err(|e| DbOpenFailure::Unavailable(format!("清除数据库核查标志失败: {e}")))
        }
        Ok(result) => Err(DbOpenFailure::ConfirmedCorruption(format!(
            "PRAGMA integrity_check(1) reported corruption: {}",
            result
        ))),
        Err(e) => {
            log::error!("[DBManager] Integrity check failed: {}", e);
            if is_corruption_signal(&e) {
                Err(DbOpenFailure::ConfirmedCorruption(e.to_string()))
            } else {
                Err(DbOpenFailure::Unavailable(format!(
                    "PRAGMA integrity_check(1) could not run: {}",
                    e
                )))
            }
        }
    }
}

fn is_corruption_signal(error: &sqlx::Error) -> bool {
    let Some(database_error) = error.as_database_error() else {
        return false;
    };
    let Some(code) = database_error
        .code()
        .and_then(|code| code.parse::<i32>().ok())
    else {
        return false;
    };

    // SQLite extended result codes keep the primary code in the low byte.
    is_corruption_code(code)
}

pub(super) fn is_corruption_code(code: i32) -> bool {
    matches!(
        code & 0xff,
        rusqlite::ffi::SQLITE_CORRUPT | rusqlite::ffi::SQLITE_NOTADB
    )
}

pub(super) fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut path = db_path.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

fn validate_sqlite_file_set(db_path: &Path) -> Result<(), String> {
    if db_path.exists() {
        return Ok(());
    }

    let wal_path = sqlite_sidecar_path(db_path, "-wal");
    let shm_path = sqlite_sidecar_path(db_path, "-shm");
    if wal_path.exists() || shm_path.exists() {
        return Err(format!(
            "数据库主文件缺失，但检测到未合并的 WAL/SHM；为避免覆盖已提交数据，已停止自动建库。请保全并人工恢复: {}, {}, {}",
            db_path.display(),
            wal_path.display(),
            shm_path.display()
        ));
    }

    Ok(())
}

async fn archive_corrupt_db(db_path: &Path) -> Result<PathBuf, String> {
    if !db_path.exists() {
        return Err(format!(
            "已确认数据库损坏，但主数据库文件不存在: {}",
            db_path.display()
        ));
    }

    let parent = db_path
        .parent()
        .ok_or_else(|| format!("数据库路径没有父目录: {}", db_path.display()))?;
    let file_name = db_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("数据库文件名无效: {}", db_path.display()))?;
    let archive_path = parent.join(format!(
        "{}.recovery.{}-{}",
        file_name,
        chrono::Utc::now().timestamp_millis(),
        uuid::Uuid::new_v4().simple()
    ));

    log::warn!(
        "[DBManager] Archiving SQLite recovery unit from {:?} to {:?}",
        db_path,
        archive_path
    );

    let wal_path = sqlite_sidecar_path(db_path, "-wal");
    let shm_path = sqlite_sidecar_path(db_path, "-shm");
    let mut sources = vec![db_path.to_path_buf()];
    for sidecar in [wal_path, shm_path, super::db_health::marker_path(db_path)] {
        if tokio::fs::try_exists(&sidecar)
            .await
            .map_err(|e| format!("无法检查数据库恢复单元 {}: {e}", sidecar.display()))?
        {
            sources.push(sidecar);
        }
    }
    tokio::fs::create_dir(&archive_path)
        .await
        .map_err(|e| format!("创建数据库恢复目录失败: {}", e))?;
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();

    for source in sources {
        let destination = archive_path.join(
            source
                .file_name()
                .ok_or_else(|| format!("恢复单元文件名无效: {}", source.display()))?,
        );
        if let Err(error) = tokio::fs::rename(&source, &destination).await {
            let mut rollback_errors = Vec::new();
            for (original, archived) in moved.iter().rev() {
                if let Err(rollback_error) = tokio::fs::rename(archived, original).await {
                    rollback_errors.push(format!(
                        "{} -> {}: {}",
                        archived.display(),
                        original.display(),
                        rollback_error
                    ));
                }
            }
            let rollback_detail = if rollback_errors.is_empty() {
                "已回滚此前移动".to_string()
            } else {
                format!("回滚失败: {}", rollback_errors.join("; "))
            };
            return Err(format!(
                "归档恢复单元失败 {} -> {}: {}; {}",
                source.display(),
                destination.display(),
                error,
                rollback_detail
            ));
        }
        moved.push((source, destination));
    }

    Ok(archive_path)
}

#[cfg(test)]
pub(crate) const V2_INITIAL_SCHEMA_SQL: &str =
    include_str!("../../../migrations/0001_initial_schema.sql");

pub(crate) async fn run_migrations(pool: &Pool<Sqlite>) -> Result<(), String> {
    // sqlx 内置迁移引擎：底层用 sqlite3_exec()，每份迁移单事务原子提交
    sqlx::migrate!("./migrations")
        .run(pool)
        .await
        .map_err(|e| format!("数据库初始化失败: {e}"))
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FtsSearchResult {
    pub msg_id: String,
    pub topic_id: String,
    pub role: String,
    pub speaker_name: Option<String>,
    pub timestamp: i64,
    pub topic_title: String,
    pub owner_id: String,
    pub owner_type: String,
    /// FTS5 snippet() 生成的命中摘要（含 <mark> 高亮标记），非完整正文
    pub snippet: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSource {
    Hub,
    Local,
    LocalFallback,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalSearchResponse {
    pub items: Vec<FtsSearchResult>,
    pub source: SearchSource,
}

/// 构造 FTS5 MATCH 查询串：每个词转义后包成双引号短语，AND 连接。
/// trigram 分词器（migration 0008 起）下短语即"保序子串"语义，存原文直接匹配；
/// 双引号加倍转义防 MATCH 语法注入。
pub fn build_fts_match_query(terms: &[String]) -> Option<String> {
    let quoted: Vec<String> = terms
        .iter()
        .map(|t| t.replace('"', "\"\""))
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{}\"", t))
        .collect();
    if quoted.is_empty() {
        None
    } else {
        Some(quoted.join(" AND "))
    }
}

/// trigram 分词器的硬性边界：MATCH 模式少于 3 个字符时**静默返回零结果**
///（无全表扫描兜底，已在 bundled SQLite 上实测验证）。
/// 中文双字词（部署/模型/天气…）是搜索高频词，必须绕开 FTS 走 instr() 子串匹配。
const TRIGRAM_MIN_TERM_CHARS: usize = 3;

/// 按词长分流：(走 FTS 的长词, 走 instr() 子串匹配的短词)
pub fn split_trigram_terms(input: &str) -> (Vec<String>, Vec<String>) {
    let mut long_terms = Vec::new();
    let mut short_terms = Vec::new();
    for term in input.split_whitespace() {
        if term.chars().count() >= TRIGRAM_MIN_TERM_CHARS {
            long_terms.push(term.to_string());
        } else if !term.is_empty() {
            short_terms.push(term.to_string());
        }
    }
    (long_terms, short_terms)
}

/// 纯短词查询的本地 snippet：以首个命中词为中心截取窗口，全部命中包 <mark>。
/// 匹配语义与 SQL instr() 一致（区分大小写；FTS 路径的大小写折叠由 snippet() 自理）。
pub fn build_local_snippet(content: &str, terms: &[String], window_chars: usize) -> String {
    let valid: Vec<&String> = terms.iter().filter(|t| !t.is_empty()).collect();
    let first_hit = valid.iter().filter_map(|t| content.find(t.as_str())).min();
    let total_chars = content.chars().count();
    let (start_char, prefix_ellipsis) = match first_hit {
        Some(pos) => {
            let char_pos = content[..pos].chars().count();
            let half = window_chars / 2;
            if char_pos > half {
                (char_pos - half, true)
            } else {
                (0, false)
            }
        }
        None => (0, false),
    };
    let window: String = content
        .chars()
        .skip(start_char)
        .take(window_chars)
        .collect();
    let suffix_ellipsis = start_char + window_chars < total_chars;

    // 收集窗口内全部命中区间（按起点排序，跳过重叠）
    let mut marks: Vec<(usize, usize)> = Vec::new();
    for term in &valid {
        let mut from = 0;
        while let Some(i) = window[from..].find(term.as_str()) {
            let start = from + i;
            let end = start + term.len();
            marks.push((start, end));
            from = end;
        }
    }
    marks.sort_unstable();

    let mut out = String::with_capacity(window.len() + 64);
    let mut cursor = 0;
    for (start, end) in marks {
        if start < cursor {
            continue; // 与上一命中区间重叠，跳过
        }
        out.push_str(&window[cursor..start]);
        out.push_str("<mark>");
        out.push_str(&window[start..end]);
        out.push_str("</mark>");
        cursor = end;
    }
    out.push_str(&window[cursor..]);

    format!(
        "{}{}{}",
        if prefix_ellipsis { "…" } else { "" },
        out,
        if suffix_ellipsis { "…" } else { "" }
    )
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FtsSearchFilter {
    pub query: String,
    pub topic_id: Option<String>,
    /// 会话归属过滤（决策 B）：topics.owner_id / owner_type，而非消息发送者
    pub owner_id: Option<String>,
    pub owner_type: Option<String>,
    /// 具体发言 Agent；与 owner 归属和 user/assistant/system 消息类型相互独立
    pub agent_id: Option<String>,
    pub role: Option<String>,
    pub start_time: Option<i64>,
    pub end_time: Option<i64>,
    pub limit: Option<i64>,
    /// keyset 分页游标（仅时间倒序模式有效，须成对出现）
    pub before_timestamp: Option<i64>,
    pub before_owner_type: Option<String>,
    pub before_owner_id: Option<String>,
    pub before_topic_id: Option<String>,
    pub before_message_id: Option<String>,
    /// 排序："time"（默认，时间倒序）| "rank"（bm25 相关度，游标分页不可用）
    pub sort: Option<String>,
}

struct ValidatedSearchFilter {
    non_empty: bool,
    long_terms: Vec<String>,
    short_terms: Vec<String>,
    sort_by_rank: bool,
    limit_val: i64,
}

fn validate_search_filter(filter: &FtsSearchFilter) -> Result<ValidatedSearchFilter, String> {
    let trimmed = filter.query.trim();
    if trimmed.chars().count() < 2 {
        return Ok(ValidatedSearchFilter {
            non_empty: false,
            long_terms: Vec::new(),
            short_terms: Vec::new(),
            sort_by_rank: false,
            limit_val: 0,
        });
    }
    if filter.owner_id.is_some() != filter.owner_type.is_some() {
        return Err("search owner filter requires both ownerId and ownerType".to_string());
    }
    if filter.topic_id.is_some() && filter.owner_id.is_none() {
        return Err("search topic filter requires ownerId and ownerType".to_string());
    }
    let cursor_present = [
        filter.before_timestamp.is_some(),
        filter.before_owner_type.is_some(),
        filter.before_owner_id.is_some(),
        filter.before_topic_id.is_some(),
        filter.before_message_id.is_some(),
    ];
    if cursor_present.iter().any(|present| *present)
        && cursor_present.iter().any(|present| !*present)
    {
        return Err(
            "search cursor requires timestamp, ownerType, ownerId, topicId and messageId"
                .to_string(),
        );
    }
    let limit_val = filter.limit.unwrap_or(50).clamp(1, 200);
    let (long_terms, short_terms) = split_trigram_terms(trimmed);
    let use_fts = !long_terms.is_empty();
    let sort_by_rank = use_fts && filter.sort.as_deref() == Some("rank");
    if sort_by_rank && filter.before_timestamp.is_some() {
        return Err("cursor pagination is only supported in time sort mode".to_string());
    }
    Ok(ValidatedSearchFilter {
        non_empty: true,
        long_terms,
        short_terms,
        sort_by_rank,
        limit_val,
    })
}

/// 本机 SQLite FTS5 / 短词子串检索核心（供 host_api、离线检索与 Hub 并发归并共用）。
pub async fn search_messages_fts_local(
    pool: &Pool<Sqlite>,
    filter: &FtsSearchFilter,
    local_only: bool,
) -> Result<Vec<FtsSearchResult>, String> {
    let ValidatedSearchFilter {
        non_empty,
        long_terms,
        short_terms,
        sort_by_rank,
        limit_val,
    } = validate_search_filter(filter)?;
    if !non_empty {
        return Ok(Vec::new());
    }
    let use_fts = !long_terms.is_empty();
    let fts_query = build_fts_match_query(&long_terms);

    let mut sql = if use_fts {
        String::from(
            "SELECT
                m.msg_id,
                m.topic_id,
                m.role,
                m.name AS speaker_name,
                m.timestamp,
                t.title AS topic_title,
                t.owner_id,
                t.owner_type,
                snippet(messages_fts, 2, '<mark>', '</mark>', '…', 48) AS snippet,
                NULL AS full_content
             FROM messages_fts
             INNER JOIN messages m ON m.rowid = messages_fts.rowid
             INNER JOIN topics t ON m.owner_type = t.owner_type
                AND m.owner_id = t.owner_id
                AND m.topic_id = t.topic_id
             WHERE messages_fts.content MATCH ? AND m.deleted_at IS NULL AND t.deleted_at IS NULL AND t.is_archived = 0",
        )
    } else {
        String::from(
            "SELECT
                m.msg_id,
                m.topic_id,
                m.role,
                m.name AS speaker_name,
                m.timestamp,
                t.title AS topic_title,
                t.owner_id,
                t.owner_type,
                '' AS snippet,
                substr(m.content, 1, 262144) AS full_content
             FROM messages m
             INNER JOIN topics t ON m.owner_type = t.owner_type
                AND m.owner_id = t.owner_id
                AND m.topic_id = t.topic_id
             WHERE m.deleted_at IS NULL AND t.deleted_at IS NULL AND t.is_archived = 0",
        )
    };

    if local_only {
        sql.push_str(" AND m.sync_origin = 'local' AND m.remote_ordinal IS NULL");
    } else {
        // Authoritative `TopicCacheState` SegmentClamp: prevent unaligned or evicted `'hub'`
        // rows outside `Full` (`[0..remote_msg_count-1]`) or `Partial` (`tail` / `around`)
        // from leaking through local FTS5 / short-term searches.
        sql.push_str(
            " AND (
                t.remote_msg_count IS NULL
                OR (m.sync_origin = 'local' AND m.remote_ordinal IS NULL)
                OR (
                    t.remote_msg_count > 0
                    AND m.remote_ordinal >= 0
                    AND m.remote_ordinal < t.remote_msg_count
                    AND (
                        t.last_synced_seq > 0
                        OR (t.tail_lo IS NOT NULL AND t.tail_lo >= 0 AND m.remote_ordinal >= t.tail_lo)
                        OR (
                            t.around_lo IS NOT NULL
                            AND t.around_hi IS NOT NULL
                            AND t.around_lo >= 0
                            AND t.around_lo <= t.around_hi
                            AND m.remote_ordinal >= t.around_lo
                            AND m.remote_ordinal <= t.around_hi
                        )
                    )
                )
            )",
        );
    }

    // 短词子串条件（两条路径通用，全部参数化绑定）
    for _ in &short_terms {
        sql.push_str(" AND instr(m.content, ?) > 0");
    }

    // 动态过滤条件（全部参数化绑定，无注入面）
    if filter.topic_id.is_some() {
        sql.push_str(" AND m.topic_id = ?");
    }
    if filter.owner_id.is_some() {
        sql.push_str(" AND m.owner_id = ?");
    }
    if filter.owner_type.is_some() {
        sql.push_str(" AND m.owner_type = ?");
    }
    if filter.agent_id.is_some() {
        sql.push_str(" AND m.agent_id = ?");
    }
    if filter.role.is_some() {
        sql.push_str(" AND m.role = ?");
    }
    if filter.start_time.is_some() {
        sql.push_str(" AND m.timestamp >= ?");
    }
    if filter.end_time.is_some() {
        sql.push_str(" AND m.timestamp <= ?");
    }
    if filter.before_timestamp.is_some() {
        sql.push_str(
            " AND (m.timestamp, m.owner_type, m.owner_id, m.topic_id, m.msg_id) < (?, ?, ?, ?, ?)",
        );
    }

    if sort_by_rank {
        sql.push_str(
            " ORDER BY bm25(messages_fts), m.timestamp DESC, m.owner_type DESC, m.owner_id DESC, m.topic_id DESC, m.msg_id DESC",
        );
    } else {
        sql.push_str(
            " ORDER BY m.timestamp DESC, m.owner_type DESC, m.owner_id DESC, m.topic_id DESC, m.msg_id DESC",
        );
    }
    sql.push_str(" LIMIT ?");

    // 按 SQL 文本顺序绑定：MATCH 词 → 短词 instr → 过滤器 → 游标 → limit
    let mut final_query = sqlx::query(sqlx::AssertSqlSafe(sql));
    if let Some(ref fq) = fts_query {
        final_query = final_query.bind(fq);
    }
    for term in &short_terms {
        final_query = final_query.bind(term);
    }

    if let Some(ref tid) = filter.topic_id {
        final_query = final_query.bind(tid);
    }
    if let Some(ref oid) = filter.owner_id {
        final_query = final_query.bind(oid);
    }
    if let Some(ref ot) = filter.owner_type {
        final_query = final_query.bind(ot);
    }
    if let Some(ref aid) = filter.agent_id {
        final_query = final_query.bind(aid);
    }
    if let Some(ref r) = filter.role {
        final_query = final_query.bind(r);
    }
    if let Some(st) = filter.start_time {
        final_query = final_query.bind(st);
    }
    if let Some(et) = filter.end_time {
        final_query = final_query.bind(et);
    }
    if let (Some(bts), Some(ref bot), Some(ref boi), Some(ref bti), Some(ref bmi)) = (
        filter.before_timestamp,
        &filter.before_owner_type,
        &filter.before_owner_id,
        &filter.before_topic_id,
        &filter.before_message_id,
    ) {
        final_query = final_query
            .bind(bts)
            .bind(bot)
            .bind(boi)
            .bind(bti)
            .bind(bmi);
    }
    final_query = final_query.bind(limit_val);

    let rows = final_query
        .fetch_all(pool)
        .await
        .map_err(|e| format!("全文检索执行失败: {}", e))?;

    let mut results = Vec::with_capacity(rows.len());
    for row in rows {
        // FTS 路径用 snippet()；纯短词路径用本地窗口摘要（高亮全部短词命中）
        let snippet: String = if use_fts {
            row.get("snippet")
        } else {
            let full_content: String = row.get("full_content");
            build_local_snippet(&full_content, &short_terms, 96)
        };
        results.push(FtsSearchResult {
            msg_id: row.get("msg_id"),
            topic_id: row.get("topic_id"),
            role: row.get("role"),
            speaker_name: row.get("speaker_name"),
            timestamp: row.get("timestamp"),
            topic_title: row.get("topic_title"),
            owner_id: row.get("owner_id"),
            owner_type: row.get("owner_type"),
            snippet,
        });
    }

    Ok(results)
}

fn merge_hub_and_local_search_results(
    hub_items: Vec<FtsSearchResult>,
    local_delta: Vec<FtsSearchResult>,
    sort_by_rank: bool,
    limit: usize,
) -> Vec<FtsSearchResult> {
    let mut seen = std::collections::HashSet::with_capacity(hub_items.len() + local_delta.len());
    if sort_by_rank {
        let mut merged = Vec::with_capacity(limit.min(hub_items.len() + local_delta.len()));
        for item in hub_items.into_iter().chain(local_delta) {
            let key = (
                item.owner_type.clone(),
                item.owner_id.clone(),
                item.topic_id.clone(),
                item.msg_id.clone(),
            );
            if seen.insert(key) {
                merged.push(item);
                if merged.len() >= limit {
                    break;
                }
            }
        }
        return merged;
    }

    let mut combined: Vec<FtsSearchResult> =
        Vec::with_capacity(hub_items.len() + local_delta.len());
    for item in hub_items.into_iter().chain(local_delta) {
        let key = (
            item.owner_type.clone(),
            item.owner_id.clone(),
            item.topic_id.clone(),
            item.msg_id.clone(),
        );
        if seen.insert(key) {
            combined.push(item);
        }
    }
    combined.sort_by(|a, b| {
        (
            b.timestamp,
            b.owner_type.as_str(),
            b.owner_id.as_str(),
            b.topic_id.as_str(),
            b.msg_id.as_str(),
        )
            .cmp(&(
                a.timestamp,
                a.owner_type.as_str(),
                a.owner_id.as_str(),
                a.topic_id.as_str(),
                a.msg_id.as_str(),
            ))
    });
    combined.truncate(limit);
    combined
}

/// 零开关 D3 全局搜索路由：
/// - `!HubOnline`: 零网络等待，直接本机 FTS5（`source: "local"`）
/// - `HubOnline`: 并发执行桌面 `POST /hub/search/messages`（2.5s 超时）+ 本机未同步 `'local'` 增量，
///   按 5 元组去重归并截断（`source: "hub"`）；超时/503/断网静默回退全量本机 FTS5（`source: "local_fallback"`）。
#[tauri::command]
pub async fn search_messages_fts(
    db_state: tauri::State<'_, DbState>,
    hub_state: tauri::State<'_, crate::vcp_modules::hub::HubRuntime>,
    filter: FtsSearchFilter,
) -> Result<GlobalSearchResponse, String> {
    let ValidatedSearchFilter {
        non_empty,
        sort_by_rank,
        limit_val,
        ..
    } = validate_search_filter(&filter)?;
    if !non_empty {
        return Ok(GlobalSearchResponse {
            items: Vec::new(),
            source: SearchSource::Local,
        });
    }

    if !crate::vcp_modules::hub::ports::HubReadPort::is_online_runtime(&hub_state) {
        let items = search_messages_fts_local(&db_state.pool, &filter, false).await?;
        return Ok(GlobalSearchResponse {
            items,
            source: SearchSource::Local,
        });
    }

    let limit_usize = limit_val as usize;
    let (hub_res, local_delta_res) = tokio::join!(
        crate::vcp_modules::hub::ports::HubReadPort::search_messages_for_filter(
            &hub_state,
            &filter,
            limit_usize,
            std::time::Duration::from_millis(2500),
        ),
        search_messages_fts_local(&db_state.pool, &filter, true),
    );

    match hub_res {
        Ok(Some(hub_resp)) => {
            let hub_items: Vec<FtsSearchResult> = hub_resp
                .items
                .into_iter()
                .map(|item| FtsSearchResult {
                    msg_id: item.msg_id,
                    topic_id: item.topic_id,
                    role: item.role,
                    speaker_name: item.speaker_name,
                    timestamp: item.timestamp,
                    topic_title: item.topic_title,
                    owner_id: item.owner_id,
                    owner_type: item.owner_type,
                    snippet: item.snippet,
                })
                .collect();
            let local_delta = match local_delta_res {
                Ok(delta) => delta,
                Err(err) => {
                    log::warn!(
                        "[GlobalSearch] Local delta FTS query failed during Hub merge: {err}"
                    );
                    Vec::new()
                }
            };
            let items = merge_hub_and_local_search_results(
                hub_items,
                local_delta,
                sort_by_rank,
                limit_usize,
            );
            Ok(GlobalSearchResponse {
                items,
                source: SearchSource::Hub,
            })
        }
        Ok(None) => {
            let items = search_messages_fts_local(&db_state.pool, &filter, false).await?;
            Ok(GlobalSearchResponse {
                items,
                source: SearchSource::Local,
            })
        }
        Err(err) => {
            log::warn!("[GlobalSearch] Hub search failed, falling back to local FTS5: {err}");
            let items = search_messages_fts_local(&db_state.pool, &filter, false).await?;
            Ok(GlobalSearchResponse {
                items,
                source: SearchSource::LocalFallback,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// VCPMobile 2.0 全新安装直接执行 0001_initial_schema.sql，一次性建齐全部表、列、约束与索引。
    #[tokio::test]
    async fn fresh_install_applies_v2_initial_schema() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open test database");

        run_migrations(&pool).await.expect("run migrations");

        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .expect("read applied versions");
        assert_eq!(versions, vec![1]);

        for (table, column) in [
            ("topics", "remote_msg_count"),
            ("topics", "remote_epoch"),
            ("topics", "remote_reset_seq"),
            ("topics", "tail_lo"),
            ("topics", "tail_seq"),
            ("topics", "around_lo"),
            ("topics", "around_hi"),
            ("messages", "sync_origin"),
            ("messages", "remote_ordinal"),
            ("message_attachments", "hidden_in_context"),
            ("agent_local_preferences", "voice_config"),
            ("attachments", "extraction_version"),
            ("active_generations", "stop_requested"),
        ] {
            let exists: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name = '{column}')"
            )))
            .fetch_one(&pool)
            .await
            .expect("inspect column");
            assert!(exists, "fresh install must define {table}.{column}");
        }

        for index_name in [
            "idx_messages_topic_remote_ordinal_unique",
            "idx_messages_window_order",
        ] {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?)",
            )
            .bind(index_name)
            .fetch_one(&pool)
            .await
            .expect("inspect hub message index");
            assert!(exists, "fresh install must create {index_name}");
        }

        for name in [
            "messages",
            "topics",
            "active_generations",
            "render_cache",
            "config_domains",
            "offline_outbox",
            "hub_sync_state",
            "message_live_references",
            "messages_fts",
        ] {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?)")
                    .bind(name)
                    .fetch_one(&pool)
                    .await
                    .expect("inspect table");
            assert!(exists, "fresh install must create {}", name);
        }

        let has_group_local_settings: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'group_local_settings')",
        )
        .fetch_one(&pool)
        .await
        .expect("inspect absent group_local_settings table");
        assert!(
            !has_group_local_settings,
            "v2 schema must unify group settings into groups table"
        );

        let has_current_share: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'current_share')",
        )
        .fetch_one(&pool)
        .await
        .expect("inspect absent current_share table");
        assert!(
            !has_current_share,
            "v2 schema must not contain current_share"
        );

        for (table, column) in [
            ("agents", "config_hash"),
            ("agents", "content_hash"),
            ("groups", "config_hash"),
            ("groups", "content_hash"),
            ("topics", "config_hash"),
            ("topics", "content_hash"),
        ] {
            let exists: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name = '{column}')"
            )))
            .fetch_one(&pool)
            .await
            .expect("inspect dropped legacy column");
            assert!(
                !exists,
                "v2 schema must not retain legacy sync column {table}.{column}"
            );
        }

        // sync_origin 默认值为 'local'，且 CHECK 约束在数据库层直接拒绝 'legacy'
        sqlx::query(
            "INSERT INTO messages
             (owner_type, owner_id, topic_id, msg_id, role, content, timestamp, created_at, updated_at)
             VALUES ('agent', 'a1', 't1', 'm-default', 'user', 'hi', 1, 1, 1)",
        )
        .execute(&pool)
        .await
        .expect("insert message with default sync_origin");
        let default_origin: String =
            sqlx::query_scalar("SELECT sync_origin FROM messages WHERE msg_id = 'm-default'")
                .fetch_one(&pool)
                .await
                .expect("read default sync_origin");
        assert_eq!(default_origin, "local");

        let legacy_err = sqlx::query(
            "INSERT INTO messages
             (owner_type, owner_id, topic_id, msg_id, role, content, timestamp, created_at, updated_at, sync_origin)
             VALUES ('agent', 'a1', 't1', 'm-legacy', 'user', 'hi', 2, 2, 2, 'legacy')",
        )
        .execute(&pool)
        .await
        .expect_err("v2 schema must reject sync_origin = 'legacy'");
        assert!(
            legacy_err.to_string().contains("CHECK constraint"),
            "unexpected error: {legacy_err}"
        );

        // 重启二次运行应无副作用且通过 checksum 校验
        run_migrations(&pool)
            .await
            .expect("validate committed v2 schema on restart");
    }

    /// trigram FTS 端到端验证：保序子串命中、乱序不命中、逻辑删除触发器清索引。
    #[tokio::test]
    async fn trigram_fts_matches_cjk_in_order_and_respects_delete_trigger() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open test database");
        run_migrations(&pool).await.expect("run migrations");

        sqlx::query(
            "INSERT INTO topics (owner_type, owner_id, topic_id, title, created_at, updated_at)
             VALUES ('agent', 'a1', 't1', '测试话题', 0, 0)",
        )
        .execute(&pool)
        .await
        .expect("insert topic");
        sqlx::query(
            "INSERT INTO messages
             (owner_type, owner_id, topic_id, msg_id, role, content, timestamp, created_at, updated_at)
             VALUES ('agent', 'a1', 't1', 'm1', 'assistant',
                     '我想讨论机器学习模型的部署问题', 1000, 1000, 1000)",
        )
        .execute(&pool)
        .await
        .expect("insert message");
        sqlx::query(
            "INSERT INTO messages_fts (rowid, msg_id, topic_id, content, owner_type, owner_id)
             SELECT rowid, msg_id, topic_id, content, owner_type, owner_id FROM messages",
        )
        .execute(&pool)
        .await
        .expect("backfill fts");

        // 保序子串命中
        let hit: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM messages_fts WHERE content MATCH ?")
                .bind(build_fts_match_query(&["机器学习".to_string()]).unwrap())
                .fetch_one(&pool)
                .await
                .expect("fts match");
        assert_eq!(hit, 1, "in-order substring must match");

        // 乱序不命中（unicode61 单字方案的假阳性在此被消灭）
        let miss: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM messages_fts WHERE content MATCH ?")
                .bind(build_fts_match_query(&["学习机器".to_string()]).unwrap())
                .fetch_one(&pool)
                .await
                .expect("fts match");
        assert_eq!(miss, 0, "out-of-order query must not match");

        // 逻辑删除触发器清索引
        sqlx::query(
            "UPDATE messages SET deleted_at = 2000
             WHERE owner_type='agent' AND owner_id='a1' AND topic_id='t1' AND msg_id='m1'",
        )
        .execute(&pool)
        .await
        .expect("soft delete");
        let after_delete: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM messages_fts WHERE content MATCH ?")
                .bind(build_fts_match_query(&["机器学习".to_string()]).unwrap())
                .fetch_one(&pool)
                .await
                .expect("fts match");
        assert_eq!(after_delete, 0, "logical delete must purge fts entry");
    }

    #[tokio::test]
    async fn search_local_only_and_five_tuple_merge_dedup_correctly() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        sqlx::raw_sql(V2_INITIAL_SCHEMA_SQL)
            .execute(&pool)
            .await
            .expect("v2 initial schema");

        sqlx::query(
            "INSERT INTO agents (owner_type, agent_id, name, model, updated_at)
             VALUES ('agent', 'a1', 'Agent', 'm', 1);
             INSERT INTO topics (owner_type, owner_id, topic_id, title, created_at, updated_at)
             VALUES ('agent', 'a1', 't1', '话题一', 1, 1);
             INSERT INTO messages (owner_type, owner_id, topic_id, msg_id, role, content, timestamp, created_at, updated_at, sync_origin, remote_ordinal)
             VALUES
               ('agent', 'a1', 't1', 'm-hub', 'assistant', '中枢搜索关键词测试', 1000, 1000, 1000, 'hub', 0),
               ('agent', 'a1', 't1', 'm-local', 'user', '本地未同步关键词测试', 2000, 2000, 2000, 'local', NULL);
             INSERT INTO messages_fts (rowid, msg_id, topic_id, content, owner_type, owner_id)
             SELECT rowid, msg_id, topic_id, content, owner_type, owner_id FROM messages;",
        )
        .execute(&pool)
        .await
        .expect("seed messages");

        let filter = FtsSearchFilter {
            query: "关键词".into(),
            topic_id: None,
            owner_id: None,
            owner_type: None,
            agent_id: None,
            role: None,
            start_time: None,
            end_time: None,
            limit: Some(10),
            before_timestamp: None,
            before_owner_type: None,
            before_owner_id: None,
            before_topic_id: None,
            before_message_id: None,
            sort: Some("time".into()),
        };

        let all_local = search_messages_fts_local(&pool, &filter, false)
            .await
            .expect("full local search");
        assert_eq!(
            all_local
                .iter()
                .map(|r| r.msg_id.as_str())
                .collect::<Vec<_>>(),
            vec!["m-local", "m-hub"]
        );

        let delta_only = search_messages_fts_local(&pool, &filter, true)
            .await
            .expect("local_only search");
        assert_eq!(
            delta_only
                .iter()
                .map(|r| r.msg_id.as_str())
                .collect::<Vec<_>>(),
            vec!["m-local"]
        );

        let hub_items = vec![
            FtsSearchResult {
                msg_id: "m-hub-new".into(),
                topic_id: "t1".into(),
                role: "assistant".into(),
                speaker_name: None,
                timestamp: 3000,
                topic_title: "话题一".into(),
                owner_id: "a1".into(),
                owner_type: "agent".into(),
                snippet: "hub new".into(),
            },
            FtsSearchResult {
                msg_id: "m-local".into(), // duplicate identity must be deduplicated
                topic_id: "t1".into(),
                role: "user".into(),
                speaker_name: None,
                timestamp: 2000,
                topic_title: "话题一".into(),
                owner_id: "a1".into(),
                owner_type: "agent".into(),
                snippet: "dup from hub".into(),
            },
            FtsSearchResult {
                msg_id: "m-hub-old".into(),
                topic_id: "t1".into(),
                role: "assistant".into(),
                speaker_name: None,
                timestamp: 1000,
                topic_title: "话题一".into(),
                owner_id: "a1".into(),
                owner_type: "agent".into(),
                snippet: "hub old".into(),
            },
        ];
        let merged = merge_hub_and_local_search_results(hub_items, delta_only, false, 2);
        assert_eq!(
            merged.iter().map(|r| r.msg_id.as_str()).collect::<Vec<_>>(),
            vec!["m-hub-new", "m-local"]
        );

        // Hub-bound Partial topic SegmentClamp: only ordinals inside `tail` / `around` (plus `'local'`) match.
        sqlx::query(
            "INSERT INTO topics (
                owner_type, owner_id, topic_id, title, created_at, updated_at,
                remote_msg_count, remote_epoch, last_synced_seq, tail_lo, tail_seq, around_lo, around_hi
             ) VALUES ('agent', 'a1', 't-partial', '部分话题', 1, 1, 100, 'ep1', 0, 70, 50, NULL, NULL);
             INSERT INTO messages (owner_type, owner_id, topic_id, msg_id, role, content, timestamp, created_at, updated_at, sync_origin, remote_ordinal)
             VALUES
               ('agent', 'a1', 't-partial', 'm-stale-island', 'assistant', '过期搜索孤岛关键词测试', 1500, 1500, 1500, 'hub', 20),
               ('agent', 'a1', 't-partial', 'm-valid-tail', 'assistant', '有效尾部区间关键词测试', 1600, 1600, 1600, 'hub', 75);
             INSERT INTO messages_fts (rowid, msg_id, topic_id, content, owner_type, owner_id)
             SELECT rowid, msg_id, topic_id, content, owner_type, owner_id FROM messages WHERE topic_id = 't-partial';",
        )
        .execute(&pool)
        .await
        .expect("seed partial topic");

        let clamped_filter = FtsSearchFilter {
            topic_id: Some("t-partial".into()),
            owner_id: Some("a1".into()),
            owner_type: Some("agent".into()),
            ..filter
        };
        let clamped_hits = search_messages_fts_local(&pool, &clamped_filter, false)
            .await
            .expect("clamped search");
        assert_eq!(
            clamped_hits
                .iter()
                .map(|r| r.msg_id.as_str())
                .collect::<Vec<_>>(),
            vec!["m-valid-tail"]
        );
    }
}
