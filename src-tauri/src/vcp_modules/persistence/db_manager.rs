pub(crate) use super::db_write::DbWriteMetric;
use super::db_write::{DbWriteTransaction, WriteCoordinator};
use sqlx::{sqlite::SqlitePoolOptions, Connection, Pool, Row, Sqlite};
use std::fs;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Manager};

#[derive(Clone)]
pub struct DbState {
    pub(crate) pool: Pool<Sqlite>,
    pub(crate) path: std::path::PathBuf,
    writes: WriteCoordinator,
}

impl DbState {
    pub(crate) fn new(pool: Pool<Sqlite>, path: std::path::PathBuf) -> Self {
        Self {
            pool,
            path,
            writes: WriteCoordinator::new(),
        }
    }

    pub(crate) async fn write_transaction(
        &self,
        operation: &'static str,
    ) -> Result<DbWriteTransaction, String> {
        self.writes.write_transaction(&self.pool, operation).await
    }

    pub(super) fn write_coordinator(&self) -> &WriteCoordinator {
        &self.writes
    }

    /// Observes privacy-safe metrics for writes that finish while the receiver is active.
    /// Diagnostics are lossy by design and never participate in transaction success.
    pub(crate) fn subscribe_write_metrics(
        &self,
    ) -> tokio::sync::broadcast::Receiver<DbWriteMetric> {
        self.writes.subscribe_metrics()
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

    // 配置连接选项
    let mut connect_options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true);

    // 运行期连接只配置 connection-local PRAGMA。journal_mode/page_size/auto_vacuum
    // 由 open_and_check_db 在连接池建立前通过单连接统一 bootstrap，避免池扩容时在
    // WriteCoordinator 外重复触发持久数据库写入。
    connect_options = connect_options
        .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
        .busy_timeout(std::time::Duration::from_secs(30))
        .pragma("mmap_size", "268435456")
        .pragma("temp_store", "2")
        .pragma("cache_size", "-8000")
        .pragma("foreign_keys", "1");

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
    let preparation = async {
        run_migrations(&pool).await?;
        sqlx::query_scalar::<_, i32>("PRAGMA page_size")
            .fetch_one(&pool)
            .await
            .map_err(|e| format!("读取数据库页大小失败: {e}"))
    }
    .await;
    let page_size = match preparation {
        Ok(size) => size,
        Err(error) => {
            pool.close().await;
            return Err(check_startup_failure(db_path, checking, error).await);
        }
    };

    let pool = if page_size != 16384 {
        log::info!(
            "[DBManager] Legacy page_size {} detected. Running page size VACUUM optimization...",
            page_size
        );

        report_database_optimization(app_handle, "正在优化数据库存储以提高运行效率...").await;

        // SQLite 在 WAL 模式下不允许变更 page_size。
        // 我们必须彻底关闭当前 pool 释放所有锁，然后使用单连接临时切换出 WAL 模式并执行 VACUUM。
        pool.close().await;

        if let Err(error) = upgrade_page_size(db_path).await {
            if is_corruption_signal(&error) {
                super::db_health::persist_marker(&super::db_health::marker_path(db_path))
                    .map_err(|e| DbOpenFailure::Unavailable(e.to_string()))?;
            }
            // The page-size conversion is optional. An ordinary failure can
            // reopen in WAL; a suspected database must pass the verifier first.
            log::warn!("[DBManager] Page size upgrade failed: {error}");
        }
        open_and_check_db(options, db_path, checking).await?
    } else {
        pool
    };

    // 运行系统内置高级规则的多模态无损同步器
    if let Err(error) =
        crate::vcp_modules::chat::context_injection::sync_system_preset_rules(&pool).await
    {
        pool.close().await;
        return Err(check_startup_failure(db_path, checking, error).await);
    }
    Ok(pool)
}

async fn upgrade_page_size(db_path: &Path) -> Result<(), sqlx::Error> {
    super::db_health::ensure_writable().map_err(sqlx::Error::Protocol)?;
    let options = super::db_health::pool_options(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(db_path)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Delete),
    );
    let mut connection = sqlx::SqliteConnection::connect_with(&options).await?;
    let upgrade: Result<(), sqlx::Error> = async {
        super::db_health::protect_sqlx(&mut connection).await?;
        sqlx::query("PRAGMA page_size = 16384")
            .execute(&mut connection)
            .await?;
        super::db_health::ensure_writable().map_err(sqlx::Error::Protocol)?;
        sqlx::query("VACUUM").execute(&mut connection).await?;
        Ok(())
    }
    .await;
    let closed = connection.close().await;
    upgrade?;
    closed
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
        // page_size and auto_vacuum must be requested before a fresh database gains tables or WAL.
        // Existing legacy databases are converted by the explicit DELETE-mode VACUUM path below.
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

/// Baseline 版本号：全新安装快速路径只执行该版本文件（终态 schema 存档点）。
const BASELINE_VERSION: i64 = 100;
/// baseline 创建时增量链的最大版本号。区间 (BASELINE_INCREMENTAL_MAX, BASELINE_VERSION)
/// 内严禁出现新迁移（会被全新安装快速路径 seed 跳过），由单元测试钉死。
const BASELINE_INCREMENTAL_MAX: i64 = 8;

async fn run_migrations(pool: &Pool<Sqlite>) -> Result<(), String> {
    let migrator = sqlx::migrate!("./migrations");
    if is_fresh_install(pool).await? {
        // 全新安装：直接执行 baseline 终态 schema，seed 全部既有迁移记录，
        // 跳过 0001→0008 增量链（永不经过 unicode61 FTS 中间态）
        bootstrap_fresh_install(pool, &migrator).await?;
    } else {
        ensure_current_baseline(pool).await?;
    }
    // sqlx 内置迁移引擎：底层用 sqlite3_exec()，原生支持触发器等多语句 DDL
    migrator
        .run(pool)
        .await
        .map_err(|e| format!("数据库初始化失败: {}", e))
}

/// 全新安装判定：无 messages 业务表且无任何已应用迁移记录。
/// 若 _sqlx_migrations 有记录但 messages 缺失（极端半迁移状态），
/// 交给 migrator 正常续跑，不走快速路径。
async fn is_fresh_install(pool: &Pool<Sqlite>) -> Result<bool, String> {
    let has_messages: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='messages')",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| format!("Fresh check: failed to inspect messages table: {e}"))?;
    if has_messages {
        return Ok(false);
    }
    let has_tracking: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_sqlx_migrations')",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| format!("Fresh check: failed to inspect tracking table: {e}"))?;
    if !has_tracking {
        return Ok(true);
    }
    let applied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
        .fetch_one(pool)
        .await
        .map_err(|e| format!("Fresh check: failed to count applied migrations: {e}"))?;
    Ok(applied == 0)
}

/// 0100 已进行不兼容改写。非空数据库必须已经记录 baseline，随后由 sqlx
/// checksum 判断其是否属于当前 schema；不再为无追踪记录的旧库伪造迁移状态。
async fn ensure_current_baseline(pool: &Pool<Sqlite>) -> Result<(), String> {
    let has_tracking: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_sqlx_migrations')",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| format!("Baseline check: failed to inspect tracking table: {e}"))?;
    if !has_tracking {
        return Err("数据库版本不兼容：本版本不迁移旧数据库，请清除应用数据或重装".to_string());
    }

    let has_baseline: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = ? AND success = 1)",
    )
    .bind(BASELINE_VERSION)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("Baseline check: failed to inspect migration record: {e}"))?;
    if !has_baseline {
        return Err("数据库版本不兼容：本版本不迁移旧数据库，请清除应用数据或重装".to_string());
    }
    Ok(())
}

/// 全新安装快速路径：直接执行 baseline 文件，并将「baseline 创建时已存在」的
/// 全部迁移 seed 为已应用。
///
/// Seed 规则（铁律）：只覆盖 version <= BASELINE_INCREMENTAL_MAX 的增量迁移
/// 和 baseline 自身；baseline 之后新增的迁移（版本号均 > BASELINE_VERSION）
/// 不在 seed 范围内，由 migrator 正常排队执行。
async fn bootstrap_fresh_install(
    pool: &Pool<Sqlite>,
    migrator: &sqlx::migrate::Migrator,
) -> Result<(), String> {
    let baseline = migrator
        .migrations
        .iter()
        .find(|m| m.version == BASELINE_VERSION)
        .ok_or_else(|| {
            format!(
                "Fresh bootstrap: baseline migration v{} not found in ./migrations",
                BASELINE_VERSION
            )
        })?;

    log::info!(
        "[DBManager] Fresh install detected. Running baseline v{} (full schema snapshot)...",
        BASELINE_VERSION
    );

    // Baseline DDL 与覆盖它的迁移记录必须一起提交；否则中断后会留下
    // messages 已存在但没有 baseline 记录、无法再次识别为新安装的半库。
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("Fresh bootstrap: failed to begin transaction: {e}"))?;

    // 整份执行 baseline（sqlx::raw_sql 支持多语句 DDL）
    sqlx::raw_sql(baseline.sql.clone())
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            format!(
                "Fresh bootstrap: baseline v{} execution failed: {e}",
                BASELINE_VERSION
            )
        })?;

    // 在同一事务内 seed 迁移记录，checksum 与 sqlx 运行期校验同源。
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS _sqlx_migrations (
            version        BIGINT PRIMARY KEY,
            description    TEXT NOT NULL,
            installed_on   TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            success        BOOLEAN NOT NULL,
            checksum       BLOB NOT NULL,
            execution_time BIGINT NOT NULL
        )",
    )
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("Fresh bootstrap: failed to create _sqlx_migrations: {e}"))?;

    for migration in migrator.migrations.iter() {
        let covered =
            migration.version <= BASELINE_INCREMENTAL_MAX || migration.version == BASELINE_VERSION;
        if !covered {
            continue;
        }
        sqlx::query(
            "INSERT OR IGNORE INTO _sqlx_migrations
             (version, description, installed_on, success, checksum, execution_time)
             VALUES (?, ?, datetime('now'), 1, ?, 0)",
        )
        .bind(migration.version)
        .bind(migration.description.as_ref())
        .bind(migration.checksum.as_ref())
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            format!(
                "Fresh bootstrap: failed to seed migration v{}: {}",
                migration.version, e
            )
        })?;
    }
    tx.commit()
        .await
        .map_err(|e| format!("Fresh bootstrap: failed to commit baseline and seed records: {e}"))?;

    log::info!(
        "[DBManager] Fresh bootstrap complete: baseline v{} applied, {} migrations seeded.",
        BASELINE_VERSION,
        migrator
            .migrations
            .iter()
            .filter(|m| m.version <= BASELINE_INCREMENTAL_MAX || m.version == BASELINE_VERSION)
            .count()
    );
    Ok(())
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

fn validate_search_filter(filter: &FtsSearchFilter) -> Result<(bool, Vec<String>, Vec<String>, bool, i64), String> {
    let trimmed = filter.query.trim();
    if trimmed.chars().count() < 2 {
        return Ok((false, Vec::new(), Vec::new(), false, 0));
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
    Ok((true, long_terms, short_terms, sort_by_rank, limit_val))
}

/// 本机 SQLite FTS5 / 短词子串检索核心（供 host_api、离线检索与 Hub 并发归并共用）。
pub async fn search_messages_fts_local(
    pool: &Pool<Sqlite>,
    filter: &FtsSearchFilter,
    local_only: bool,
) -> Result<Vec<FtsSearchResult>, String> {
    let (non_empty, long_terms, short_terms, sort_by_rank, limit_val) =
        validate_search_filter(filter)?;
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
             INNER JOIN messages m ON messages_fts.owner_type = m.owner_type
                AND messages_fts.owner_id = m.owner_id
                AND messages_fts.topic_id = m.topic_id
                AND messages_fts.msg_id = m.msg_id
             INNER JOIN topics t ON m.owner_type = t.owner_type
                AND m.owner_id = t.owner_id
                AND m.topic_id = t.topic_id
             WHERE messages_fts.content MATCH ? AND m.deleted_at IS NULL AND t.deleted_at IS NULL",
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
             WHERE m.deleted_at IS NULL AND t.deleted_at IS NULL",
        )
    };

    if local_only {
        sql.push_str(" AND m.sync_origin = 'local' AND m.remote_ordinal IS NULL");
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

    let mut combined: Vec<FtsSearchResult> = Vec::with_capacity(hub_items.len() + local_delta.len());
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
    hub_state: tauri::State<'_, crate::vcp_modules::hub::HubConnectionManager>,
    filter: FtsSearchFilter,
) -> Result<GlobalSearchResponse, String> {
    let (non_empty, _long_terms, _short_terms, sort_by_rank, limit_val) =
        validate_search_filter(&filter)?;
    if !non_empty {
        return Ok(GlobalSearchResponse {
            items: Vec::new(),
            source: SearchSource::Local,
        });
    }

    if !hub_state.is_online().await {
        let items = search_messages_fts_local(&db_state.pool, &filter, false).await?;
        return Ok(GlobalSearchResponse {
            items,
            source: SearchSource::Local,
        });
    }

    let limit_usize = limit_val as usize;
    let cursor = match (
        filter.before_timestamp,
        &filter.before_owner_type,
        &filter.before_owner_id,
        &filter.before_topic_id,
        &filter.before_message_id,
    ) {
        (Some(ts), Some(ot), Some(oid), Some(tid), Some(mid)) => {
            Some(crate::vcp_modules::hub::HubSearchCursor {
                before_timestamp: ts,
                before_owner_type: ot.clone(),
                before_owner_id: oid.clone(),
                before_topic_id: tid.clone(),
                before_message_id: mid.clone(),
            })
        }
        _ => None,
    };
    let hub_req = crate::vcp_modules::hub::HubSearchRequest {
        query: filter.query.trim().to_string(),
        owner_type: filter.owner_type.clone(),
        owner_id: filter.owner_id.clone(),
        topic_id: filter.topic_id.clone(),
        role: filter.role.clone(),
        speaker_agent_id: filter.agent_id.clone(),
        start_time: filter.start_time,
        end_time: filter.end_time,
        sort: filter.sort.clone(),
        limit: Some(limit_usize),
        offset: None,
        cursor,
    };

    let (hub_res, local_delta_res) = tokio::join!(
        hub_state.search_messages_remote(&hub_req, std::time::Duration::from_millis(2500)),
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
                    log::warn!("[GlobalSearch] Local delta FTS query failed during Hub merge: {err}");
                    Vec::new()
                }
            };
            let items =
                merge_hub_and_local_search_results(hub_items, local_delta, sort_by_rank, limit_usize);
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

    #[tokio::test]
    async fn real_corruption_quarantines_only_the_main_database() {
        use super::super::db_health;
        use std::io::{Seek, SeekFrom, Write};

        // SQLite's logger is global. Run each driver in a fresh process so
        // registration can never race the other database tests in this binary.
        const DRIVER: &str = "VCP_SQLITE_QUARANTINE_TEST_DRIVER";
        let Ok(driver) = std::env::var(DRIVER) else {
            let name = std::thread::current().name().unwrap().to_string();
            for driver in ["sqlx", "rusqlite"] {
                let child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &name, "--nocapture"])
                    .env(DRIVER, driver)
                    .output()
                    .unwrap();
                assert!(
                    child.status.success(),
                    "{}",
                    String::from_utf8_lossy(&child.stderr)
                );
                assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
            }
            return;
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vcp_avatar.db");
        let marker = db_health::marker_path(&path);
        db_health::install(&path).unwrap();

        // Break one leaf page, leaving the header, schema and writable table
        // readable. A full scan on the unmarked boot would detect it.
        let offset = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE good(i INTEGER UNIQUE); CREATE TABLE broken(v); INSERT INTO broken VALUES (1)").unwrap();
            let page: i64 = conn
                .query_row(
                    "SELECT rootpage FROM sqlite_schema WHERE name='broken'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let size: i64 = conn
                .pragma_query_value(None, "page_size", |row| row.get(0))
                .unwrap();
            u64::try_from((page - 1) * size).unwrap()
        };
        let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(&[0xff]).unwrap();
        drop(file);

        let other = dir.path().join("unrelated.db");
        fs::write(&other, [0xff; 512]).unwrap();
        let conn = rusqlite::Connection::open(other).unwrap();
        assert!(conn
            .query_row("SELECT count(*) FROM sqlite_schema", [], |r| r
                .get::<_, i64>(0))
            .is_err());
        assert!(!marker.exists());
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .busy_timeout(std::time::Duration::from_millis(40));
        let pool = open_and_check_db(&options, &path, || async {
            panic!("unmarked boot scanned")
        })
        .await
        .unwrap_or_else(|e| panic!("{}", e.message()));
        let db = DbState::new(pool.clone(), path.clone());
        let mut writer = rusqlite::Connection::open(&path).unwrap();
        db_health::protect_rusqlite(&writer).unwrap();
        sqlx::query("INSERT INTO good VALUES (1)")
            .execute(&pool)
            .await
            .unwrap();
        assert!(sqlx::query("INSERT INTO good VALUES (1)")
            .execute(&pool)
            .await
            .is_err());
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let busy = sqlx::query("INSERT INTO good VALUES (3)")
            .execute(&pool)
            .await
            .unwrap_err();
        assert_eq!(
            busy.as_database_error().unwrap().code().as_deref(),
            Some("5")
        );
        writer.execute_batch("ROLLBACK").unwrap();
        {
            let _scope = db_health::MainRusqliteScope::enter();
            let pages: i64 = writer
                .pragma_query_value(None, "page_count", |r| r.get(0))
                .unwrap();
            writer.pragma_update(None, "max_page_count", pages).unwrap();
            let full = writer
                .execute("INSERT INTO good VALUES (zeroblob(1000000))", [])
                .unwrap_err();
            assert_eq!(
                full.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DiskFull)
            );
        }
        assert!(
            !marker.exists(),
            "constraint, BUSY and FULL do not quarantine"
        );

        if driver == "sqlx" {
            let tx = writer.transaction().unwrap();
            tx.execute("INSERT INTO good VALUES (2)", []).unwrap();
            let error = sqlx::query("SELECT v FROM broken")
                .fetch_all(&pool)
                .await
                .unwrap_err();
            assert!(is_corruption_signal(&error));
            assert!(marker.is_file(), "SQLx read did not persist the fault");
            assert!(tx.commit().is_err(), "in-flight rusqlite writer committed");
        } else {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("INSERT INTO good VALUES (2)")
                .execute(&mut *tx)
                .await
                .unwrap();
            {
                let _scope = db_health::MainRusqliteScope::enter();
                assert!(writer
                    .query_row("SELECT v FROM broken", [], |r| r.get::<_, i64>(0))
                    .is_err());
            }
            assert!(marker.is_file(), "rusqlite read did not persist the fault");
            assert!(
                tx.commit().await.is_err(),
                "in-flight SQLx writer committed"
            );
        }
        assert!(db.write_transaction("test.quarantine").await.is_err());
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM good")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        drop(writer);
        pool.close().await;
        assert!(matches!(
            verify_before_open(&path, &marker).await,
            Err(DbOpenFailure::ConfirmedCorruption(_))
        ));
        let archive = archive_corrupt_db(&path).await.unwrap();
        assert!(archive.join("vcp_avatar.db").exists());
        assert!(archive.join("vcp_avatar.db.needs-check").exists());
    }

    #[tokio::test]
    async fn startup_verifier_only_clears_a_marker_after_a_clean_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vcp_avatar.db");
        let marker = super::super::db_health::marker_path(&path);
        super::super::db_health::persist_marker(&marker).unwrap();
        assert!(matches!(
            verify_before_open(&path, &marker).await,
            Err(DbOpenFailure::Unavailable(_))
        ));
        assert!(marker.exists());
        assert!(!path.exists(), "verifier created the missing database");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE intact(x); INSERT INTO intact VALUES (1)")
            .unwrap();
        drop(conn);
        verify_before_open(&path, &marker)
            .await
            .unwrap_or_else(|e| panic!("{}", e.message()));
        assert!(!marker.exists());
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path);
        fs::write(&path, [0xff; 512]).unwrap();
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let result = open_and_check_db(&options, &path, || async {
            checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        })
        .await;
        assert!(matches!(result, Err(DbOpenFailure::ConfirmedCorruption(_))));
        assert_eq!(
            checks.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "opening NOTADB requires an independent check"
        );
        assert!(marker.exists());
    }

    #[tokio::test]
    async fn persistent_pragmas_are_bootstrapped_before_the_runtime_pool() {
        let temp_dir = tempfile::tempdir().expect("create pragma bootstrap directory");
        let db_path = temp_dir.path().join("pragma-bootstrap.sqlite");
        let runtime_options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
            .busy_timeout(std::time::Duration::from_secs(2))
            .pragma("foreign_keys", "1");

        let pool = open_and_check_db(&runtime_options, &db_path, || async {})
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "open pool after persistent pragma bootstrap: {}",
                    error.message()
                )
            });
        let values: (String, i64, i64) = sqlx::query_as(
            "SELECT
                (SELECT journal_mode FROM pragma_journal_mode),
                (SELECT page_size FROM pragma_page_size),
                (SELECT auto_vacuum FROM pragma_auto_vacuum)",
        )
        .fetch_one(&pool)
        .await
        .expect("read bootstrapped pragmas through runtime pool");
        assert_eq!(values, ("wal".to_string(), 16_384, 2));
        let db_state = DbState::new(pool.clone(), db_path.clone());
        db_state
            .run_incremental_vacuum_optimize(1)
            .await
            .expect("run SQLite maintenance inside the owned write transaction");
        pool.close().await;

        let connection = rusqlite::Connection::open(&db_path)
            .expect("reopen database without runtime connect pragmas");
        let journal_mode: String = connection
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .expect("read persisted journal mode");
        let page_size: i64 = connection
            .pragma_query_value(None, "page_size", |row| row.get(0))
            .expect("read persisted page size");
        let auto_vacuum: i64 = connection
            .pragma_query_value(None, "auto_vacuum", |row| row.get(0))
            .expect("read persisted auto vacuum mode");
        assert_eq!(
            (journal_mode, page_size, auto_vacuum),
            ("wal".into(), 16_384, 2)
        );
    }

    #[test]
    fn test_build_local_snippet() {
        let terms = vec!["部署".to_string()];
        // 命中居中 + 双侧省略号 + 高亮
        let content = "今天天气不错，我们来讨论一下服务的部署问题，部署上线后还要观察日志。";
        let snippet = build_local_snippet(content, &terms, 20);
        assert!(
            snippet.contains("<mark>部署</mark>"),
            "snippet: {}",
            snippet
        );
        assert!(snippet.ends_with('…'), "snippet: {}", snippet);
        // 窗口内多次命中全部高亮
        assert_eq!(snippet.matches("<mark>").count(), 2, "snippet: {}", snippet);
        // 无命中时取开头窗口，无 <mark>
        let miss = build_local_snippet(content, &["火星".to_string()], 20);
        assert!(!miss.contains("<mark>"));
        // 短内容无省略号
        let short = build_local_snippet("部署吧", &terms, 96);
        assert_eq!(short, "<mark>部署</mark>吧");
        // 重叠区间跳过（"aba" 在 "ababa" 中两处重叠命中只取第一处）
        let overlap = build_local_snippet("ababa", &["aba".to_string()], 96);
        assert_eq!(overlap, "<mark>aba</mark>ba");
    }

    /// 全新安装先执行 baseline 并登记它覆盖的历史迁移，再实际执行后续迁移。
    #[tokio::test]
    async fn fresh_install_uses_baseline_and_applies_subsequent_migrations() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open test database");

        run_migrations(&pool).await.expect("run migrations");

        // 1..=8 与 baseline 已 seed，后续迁移必须实际执行而不能被 seed 跳过。
        let versions: Vec<i64> =
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await
                .expect("read seeded versions");
        let mut expected: Vec<i64> = (1..=BASELINE_INCREMENTAL_MAX).collect();
        expected.push(BASELINE_VERSION);
        expected.push(101);
        expected.push(102);
        expected.push(103);
        expected.push(104);
        expected.push(105);
        expected.push(106);
        expected.push(107);
        expected.push(108);
        expected.push(109);
        assert_eq!(versions, expected);
        let hub_remote_msg_count_col: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('topics') WHERE name = 'remote_msg_count')",
        )
        .fetch_one(&pool)
        .await
        .expect("inspect topics remote_msg_count column");
        assert!(
            hub_remote_msg_count_col,
            "fresh install must apply the hub foundation topics columns"
        );
        let hub_sync_origin_col: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('messages') WHERE name = 'sync_origin')",
        )
        .fetch_one(&pool)
        .await
        .expect("inspect messages sync_origin column");
        assert!(
            hub_sync_origin_col,
            "fresh install must apply the hub foundation messages columns"
        );
        let hub_ordinal_idx: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_messages_topic_remote_ordinal')",
        )
        .fetch_one(&pool)
        .await
        .expect("inspect hub remote_ordinal index");
        assert!(
            hub_ordinal_idx,
            "fresh install must create idx_messages_topic_remote_ordinal"
        );
        let hidden_column: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('message_attachments') WHERE name = 'hidden_in_context')",
        )
        .fetch_one(&pool)
        .await
        .expect("inspect message_attachments hidden_in_context column");
        assert!(
            hidden_column,
            "fresh install must apply the attachment hidden_in_context migration"
        );
        let voice_column: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('agents') WHERE name = 'voice_config')",
        )
        .fetch_one(&pool)
        .await
        .expect("inspect Agent voice column");
        assert!(
            voice_column,
            "fresh install must apply the Agent voice migration"
        );
        let extraction_version_column: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('attachments') WHERE name = 'extraction_version')",
        )
        .fetch_one(&pool)
        .await
        .expect("inspect attachments extraction_version column");
        assert!(
            extraction_version_column,
            "fresh install must apply the attachment extraction_version migration"
        );

        // 迁移记录齐全仍可能来自误 seed；检查实际建表以确认迁移确已执行。
        for name in [
            "messages",
            "topics",
            "active_generations",
            "render_cache",
            "config_domains",
            "config_recovery",
            "config_metadata",
            "group_local_settings",
            "hub_sync_state",
            "message_live_references",
        ] {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?)")
                    .bind(name)
                    .fetch_one(&pool)
                    .await
                    .expect("inspect table");
            assert!(exists, "fresh install must create {}", name);
        }
        let has_current_share: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'current_share')",
        )
        .fetch_one(&pool)
        .await
        .expect("inspect dropped current_share table");
        assert!(
            !has_current_share,
            "migration 0107 must drop legacy current_share table"
        );
    }

    #[tokio::test]
    async fn fresh_bootstrap_seed_failure_rolls_back_schema_and_records() {
        let temp_dir = tempfile::tempdir().expect("create bootstrap failure directory");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(temp_dir.path().join("bootstrap-failure.sqlite"))
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .expect("open bootstrap failure database");

        // An empty SQLx tracking table is still a fresh install. Fail its final
        // covered record, after the baseline DDL and earlier seed inserts ran.
        sqlx::raw_sql(
            "CREATE TABLE _sqlx_migrations (
                version BIGINT PRIMARY KEY,
                description TEXT NOT NULL,
                installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                success BOOLEAN NOT NULL,
                checksum BLOB NOT NULL,
                execution_time BIGINT NOT NULL
             );
             CREATE TRIGGER fail_baseline_seed BEFORE INSERT ON _sqlx_migrations
             WHEN NEW.version = 100
             BEGIN SELECT RAISE(ABORT, 'bootstrap seed failure'); END;",
        )
        .execute(&pool)
        .await
        .expect("install seed failure trigger");

        let error = run_migrations(&pool)
            .await
            .expect_err("the baseline seed must fail");
        assert!(error.contains("failed to seed migration v100"), "{error}");
        assert!(error.contains("bootstrap seed failure"), "{error}");
        pool.close().await;

        // Reopen the file so the assertions observe durable state, including
        // FTS shadow tables and triggers created by the multi-statement DDL.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("reopen failed bootstrap database");
        let objects: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .expect("inspect rolled-back schema");
        assert_eq!(objects, ["_sqlx_migrations", "fail_baseline_seed"]);
        let applied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .expect("inspect rolled-back seed records");
        assert_eq!(applied, 0);
        assert!(is_fresh_install(&pool).await.expect("check fresh retry"));

        sqlx::query("DROP TRIGGER fail_baseline_seed")
            .execute(&pool)
            .await
            .expect("remove injected failure");
        run_migrations(&pool).await.expect("retry fresh bootstrap");
        run_migrations(&pool)
            .await
            .expect("validate committed migration checksums on restart");
        pool.close().await;
    }

    #[tokio::test]
    async fn legacy_database_is_rejected_without_mutation() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("open test database");
        sqlx::query("CREATE TABLE messages (topic_id TEXT, msg_id TEXT)")
            .execute(&pool)
            .await
            .expect("create legacy fixture");

        let error = run_migrations(&pool)
            .await
            .expect_err("legacy database must be rejected");
        assert!(error.contains("数据库版本不兼容"));

        let has_tracking: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='_sqlx_migrations')",
        )
        .fetch_one(&pool)
        .await
        .expect("inspect tracking table");
        assert!(
            !has_tracking,
            "rejection must not mutate the legacy database"
        );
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
            "INSERT INTO messages_fts (msg_id, topic_id, content, owner_type, owner_id)
             SELECT msg_id, topic_id, content, owner_type, owner_id FROM messages",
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
    async fn archive_and_sidecar_validation_treat_db_wal_shm_as_one_unit() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("vcp_avatar.db");
        let wal_path = sqlite_sidecar_path(&db_path, "-wal");
        let shm_path = sqlite_sidecar_path(&db_path, "-shm");

        // Orphaned sidecars without a main database are rejected and preserved untouched
        tokio::fs::write(&wal_path, b"committed-wal")
            .await
            .expect("write wal fixture");
        tokio::fs::write(&shm_path, b"shared-memory")
            .await
            .expect("write shm fixture");

        let validate_err = validate_sqlite_file_set(&db_path)
            .expect_err("orphaned sidecars must stop initialization before SQLite open");
        assert!(validate_err.contains("主文件缺失"));
        assert!(!db_path.exists());

        let archive_err = archive_corrupt_db(&db_path)
            .await
            .expect_err("missing main database must fail closed");
        assert!(archive_err.contains("主数据库文件不存在"));
        assert_eq!(
            tokio::fs::read(&wal_path).await.expect("wal remains"),
            b"committed-wal"
        );
        assert_eq!(
            tokio::fs::read(&shm_path).await.expect("shm remains"),
            b"shared-memory"
        );

        // When main DB exists, archive moves main DB + WAL + SHM together
        tokio::fs::write(&db_path, b"main-db")
            .await
            .expect("write database fixture");
        let archive = archive_corrupt_db(&db_path).await.expect("archive unit");

        assert!(!db_path.exists());
        assert!(!wal_path.exists());
        assert!(!shm_path.exists());
        assert_eq!(
            tokio::fs::read(archive.join("vcp_avatar.db"))
                .await
                .expect("read archived database"),
            b"main-db"
        );
        assert_eq!(
            tokio::fs::read(archive.join("vcp_avatar.db-wal"))
                .await
                .expect("read archived wal"),
            b"committed-wal"
        );
        assert_eq!(
            tokio::fs::read(archive.join("vcp_avatar.db-shm"))
                .await
                .expect("read archived shm"),
            b"shared-memory"
        );
    }

    #[tokio::test]
    async fn search_local_only_and_five_tuple_merge_dedup_correctly() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        sqlx::raw_sql(include_str!("../../../migrations/0100_baseline_v2.sql"))
            .execute(&pool)
            .await
            .expect("baseline schema");
        sqlx::raw_sql(include_str!("../../../migrations/0109_hub_foundation.sql"))
            .execute(&pool)
            .await
            .expect("hub schema");

        sqlx::query(
            "INSERT INTO agents (owner_type, agent_id, name, model, updated_at)
             VALUES ('agent', 'a1', 'Agent', 'm', 1);
             INSERT INTO topics (owner_type, owner_id, topic_id, title, created_at, updated_at)
             VALUES ('agent', 'a1', 't1', '话题一', 1, 1);
             INSERT INTO messages (owner_type, owner_id, topic_id, msg_id, role, content, timestamp, created_at, updated_at, sync_origin, remote_ordinal)
             VALUES
               ('agent', 'a1', 't1', 'm-hub', 'assistant', '中枢搜索关键词测试', 1000, 1000, 1000, 'hub', 0),
               ('agent', 'a1', 't1', 'm-local', 'user', '本地未同步关键词测试', 2000, 2000, 2000, 'local', NULL);
             INSERT INTO messages_fts (msg_id, topic_id, content, owner_type, owner_id)
             SELECT msg_id, topic_id, content, owner_type, owner_id FROM messages;",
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
            all_local.iter().map(|r| r.msg_id.as_str()).collect::<Vec<_>>(),
            vec!["m-local", "m-hub"]
        );

        let delta_only = search_messages_fts_local(&pool, &filter, true)
            .await
            .expect("local_only search");
        assert_eq!(
            delta_only.iter().map(|r| r.msg_id.as_str()).collect::<Vec<_>>(),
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
    }
}
