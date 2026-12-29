//! Domain configuration storage and the commit/publication boundary.
//!
//! Reads and saves persist the current typed defaults for invalid fields while
//! retaining valid siblings. Field-base conflict checks still protect concurrent
//! edits. Database and cache publication have
//! one durable owner even when the caller disappears while COMMIT is pending.

use super::schema::{
    domain_defaults, domain_fields, normalize_changes, normalize_domain, parse_config_json,
    set_value_at_path, settings_from_domains, value_at_path,
};
use super::types::{
    ConfigBackupImportResult, ConfigDomain, ConfigSaveResult, ConfigSnapshot, ConfigUpdate,
    DomainStatus, FieldIssue, Settings,
};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::group::group_types::GroupLocalSettingsPatch;
use crate::vcp_modules::infra::vcp_ws_endpoint::{
    compile_distributed_connection, compile_log_connection, resolve_distributed_connection,
    BaseKind, EndpointField,
};
use serde_json::Value;
use sqlx::{Row, SqliteConnection};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedMutexGuard, RwLock};

#[derive(Clone)]
pub struct SettingsState {
    inner: Arc<SettingsInner>,
}

struct SettingsInner {
    cache: RwLock<Option<Arc<LoadedConfig>>>,
    // Orders the single configuration publisher. Physical SQLite admission is
    // still exclusively owned by DbState's existing write coordinator.
    writer: Arc<Mutex<()>>,
    runtime_generation: AtomicU64,
    runtime_pending: AtomicU8,
    runtime_reconcile: Arc<Mutex<()>>,
}

struct LoadedConfig {
    snapshot: Arc<ConfigSnapshot>,
    settings: Arc<Settings>,
}

#[derive(Clone)]
struct DomainRecord {
    schema_version: u32,
    revision: i64,
    value: Value,
}

#[derive(Default, Clone, Debug)]
pub struct BackupImportPayload {
    pub group_preferences: BTreeMap<String, GroupLocalSettingsPatch>,
    pub agent_preferences:
        BTreeMap<String, crate::vcp_modules::agent::agent_types::AgentLocalSettingsPatch>,
    pub model_favorites: Vec<String>,
    pub tarven_rules: Vec<crate::vcp_modules::chat::context_injection::TarvenRule>,
}

impl BackupImportPayload {
    pub fn is_empty(&self) -> bool {
        self.group_preferences.is_empty()
            && self.agent_preferences.is_empty()
            && self.model_favorites.is_empty()
            && self.tarven_rules.is_empty()
    }
}

impl From<BTreeMap<String, GroupLocalSettingsPatch>> for BackupImportPayload {
    fn from(group_preferences: BTreeMap<String, GroupLocalSettingsPatch>) -> Self {
        Self {
            group_preferences,
            agent_preferences: BTreeMap::new(),
            model_favorites: Vec::new(),
            tarven_rules: Vec::new(),
        }
    }
}

enum ConfigMutation {
    Update(ConfigUpdate),
    Import(ConfigUpdate, BackupImportPayload),
}

impl Default for SettingsState {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsState {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(SettingsInner {
                cache: RwLock::new(None),
                writer: Arc::new(Mutex::new(())),
                runtime_generation: AtomicU64::new(0),
                runtime_pending: AtomicU8::new(0),
                runtime_reconcile: Arc::new(Mutex::new(())),
            }),
        }
    }

    pub(crate) async fn lock_runtime_reconcile(&self) -> OwnedMutexGuard<()> {
        self.inner.runtime_reconcile.clone().lock_owned().await
    }

    pub(crate) fn reserve_runtime_reconcile(&self, flags: u8) -> u64 {
        self.inner.runtime_pending.fetch_or(flags, Ordering::SeqCst);
        self.inner.runtime_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(crate) fn take_runtime_changes(&self) -> u8 {
        self.inner.runtime_pending.swap(0, Ordering::SeqCst)
    }

    pub(crate) fn is_runtime_generation_current(&self, generation: u64) -> bool {
        self.inner.runtime_generation.load(Ordering::SeqCst) == generation
    }

    pub(crate) async fn read_snapshot(&self, db: &DbState) -> Result<ConfigSnapshot, String> {
        Ok(self.load(db).await?.snapshot.as_ref().clone())
    }

    pub(crate) async fn read_config(&self, db: &DbState) -> Result<Arc<Settings>, String> {
        Ok(self.load(db).await?.settings.clone())
    }

    async fn load(&self, db: &DbState) -> Result<Arc<LoadedConfig>, String> {
        if let Some(current) = self.inner.cache.read().await.as_ref() {
            return Ok(current.clone());
        }
        let guard = self.inner.writer.clone().lock_owned().await;
        if let Some(current) = self.inner.cache.read().await.as_ref() {
            return Ok(current.clone());
        }
        let state = self.clone();
        let db = db.clone();
        // Initial normalization can commit too, so initial publication uses the
        // same durable ownership as ordinary saves. Only waiting for admission is cancellable.
        tokio::spawn(async move {
            let _guard = guard;
            let mut transaction = db.write_transaction("settings.normalize").await?;
            let mut records = read_records(&mut transaction).await?;
            normalize_records(&mut transaction, &mut records).await?;
            let loaded = Arc::new(project_records(&records)?);
            transaction.commit().await?;
            *state.inner.cache.write().await = Some(loaded.clone());
            Ok(loaded)
        })
        .await
        .map_err(|error| format!("配置加载任务失败: {error}"))?
    }

    pub(crate) async fn apply<F>(
        &self,
        db: &DbState,
        request: ConfigUpdate,
        on_committed: F,
    ) -> Result<ConfigSaveResult, String>
    where
        F: FnOnce(Arc<Settings>, Arc<ConfigSnapshot>) + Send + 'static,
    {
        self.mutate(db, ConfigMutation::Update(request), on_committed)
            .await
            .map(|response| response.result)
    }

    pub(crate) async fn import_backup<F, P>(
        &self,
        db: &DbState,
        request: ConfigUpdate,
        payload: P,
        on_committed: F,
    ) -> Result<ConfigBackupImportResult, String>
    where
        P: Into<BackupImportPayload> + Send + 'static,
        F: FnOnce(Arc<Settings>, Arc<ConfigSnapshot>) + Send + 'static,
    {
        self.mutate(
            db,
            ConfigMutation::Import(request, payload.into()),
            on_committed,
        )
        .await
    }

    async fn mutate<F>(
        &self,
        db: &DbState,
        request: ConfigMutation,
        on_committed: F,
    ) -> Result<ConfigBackupImportResult, String>
    where
        F: FnOnce(Arc<Settings>, Arc<ConfigSnapshot>) + Send + 'static,
    {
        let guard = self.inner.writer.clone().lock_owned().await;
        let state = self.clone();
        let db = db.clone();
        tokio::spawn(async move { state.apply_owned(&db, request, guard, on_committed).await })
            .await
            .map_err(|error| format!("配置保存任务失败: {error}"))?
    }

    async fn apply_owned<F>(
        &self,
        db: &DbState,
        request: ConfigMutation,
        guard: OwnedMutexGuard<()>,
        on_committed: F,
    ) -> Result<ConfigBackupImportResult, String>
    where
        F: FnOnce(Arc<Settings>, Arc<ConfigSnapshot>),
    {
        let mut transaction = db.write_transaction("settings.save-domains").await?;
        // Read under the same physical transaction as writes. Revision conflict
        // detection cannot rely only on an earlier in-memory snapshot.
        let previous_settings = self
            .inner
            .cache
            .read()
            .await
            .as_ref()
            .map(|loaded| loaded.settings.clone());
        let mut records = read_records(&mut transaction).await?;
        let normalized = normalize_records(&mut transaction, &mut records).await?;
        let current = Arc::new(project_records(&records)?);
        let (prepared, import_payload) = match request {
            ConfigMutation::Update(request) => (
                prepare_update(&records, &current.snapshot, request)?,
                BackupImportPayload::default(),
            ),
            ConfigMutation::Import(request, payload) => (
                prepare_update(&records, &current.snapshot, request)?,
                payload,
            ),
        };
        let writes = match prepared {
            PreparedUpdate::Rejected(issues) => {
                transaction.commit().await?;
                *self.inner.cache.write().await = Some(current.clone());
                drop(guard);
                if normalized {
                    on_committed(
                        previous_settings.unwrap_or_else(|| current.settings.clone()),
                        current.snapshot.clone(),
                    );
                }
                return Ok(ConfigBackupImportResult {
                    result: ConfigSaveResult::Rejected { issues },
                    missing_groups: false,
                    missing_agents: false,
                });
            }
            PreparedUpdate::Conflict(conflicts) => {
                transaction.commit().await?;
                *self.inner.cache.write().await = Some(current.clone());
                drop(guard);
                if normalized {
                    on_committed(
                        previous_settings.unwrap_or_else(|| current.settings.clone()),
                        current.snapshot.clone(),
                    );
                }
                return Ok(ConfigBackupImportResult {
                    result: ConfigSaveResult::Conflict {
                        snapshot: current.snapshot.as_ref().clone(),
                        conflicts,
                    },
                    missing_groups: false,
                    missing_agents: false,
                });
            }
            PreparedUpdate::Ready(writes) => writes,
        };
        if writes.is_empty() && import_payload.is_empty() {
            transaction.commit().await?;
            *self.inner.cache.write().await = Some(current.clone());
            drop(guard);
            if normalized {
                on_committed(
                    previous_settings.unwrap_or_else(|| current.settings.clone()),
                    current.snapshot.clone(),
                );
            }
            return Ok(ConfigBackupImportResult {
                result: ConfigSaveResult::Saved {
                    snapshot: current.snapshot.as_ref().clone(),
                },
                missing_groups: false,
                missing_agents: false,
            });
        }

        // 1. Domains: write config_domains
        let mut next_records = records;
        for write in writes {
            persist_record(&mut transaction, write.domain, &write.record).await?;
            next_records.insert(write.domain, write.record);
        }

        // 2. Group local settings
        let missing_groups = if !import_payload.group_preferences.is_empty() {
            crate::vcp_modules::group::group_service::import_group_local_settings(
                &mut transaction,
                &import_payload.group_preferences,
            )
            .await?
        } else {
            false
        };

        // 3. Agent local settings
        let missing_agents = if !import_payload.agent_preferences.is_empty() {
            crate::vcp_modules::agent::agent_service::import_agent_local_settings(
                &mut transaction,
                &import_payload.agent_preferences,
            )
            .await?
        } else {
            false
        };

        // 4. Model favorites
        if !import_payload.model_favorites.is_empty() {
            crate::vcp_modules::infra::model_manager::import_model_favorites(
                &mut transaction,
                &import_payload.model_favorites,
            )
            .await?;
        }

        // 5. Tarven rules
        if !import_payload.tarven_rules.is_empty() {
            crate::vcp_modules::chat::context_injection::import_tarven_rules(
                &mut transaction,
                &import_payload.tarven_rules,
            )
            .await?;
        }

        // Projection is fallible; finish it before committing so an internal
        // schema error cannot leave committed data without a publishable state.
        let next = Arc::new(project_records(&next_records)?);
        transaction.commit().await?;
        *self.inner.cache.write().await = Some(next.clone());
        drop(guard);
        // This synchronous hook only schedules domain side effects. It is inside
        // the durable owner and must run even if the IPC JoinHandle is dropped.
        on_committed(
            previous_settings.unwrap_or_else(|| current.settings.clone()),
            next.snapshot.clone(),
        );
        Ok(ConfigBackupImportResult {
            result: ConfigSaveResult::Saved {
                snapshot: next.snapshot.as_ref().clone(),
            },
            missing_groups,
            missing_agents,
        })
    }
}

fn storage_error(error: sqlx::Error) -> String {
    format!("配置数据库操作失败: {error}")
}

async fn persist_record(
    connection: &mut SqliteConnection,
    domain: ConfigDomain,
    record: &DomainRecord,
) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO config_domains (domain, schema_version, revision, value, updated_at)
         VALUES (?, ?, ?, ?, ?) ON CONFLICT(domain) DO UPDATE SET
         schema_version = excluded.schema_version, revision = excluded.revision,
         value = excluded.value, updated_at = excluded.updated_at",
    )
    .bind(domain.as_str())
    .bind(i64::from(record.schema_version))
    .bind(record.revision)
    .bind(record.value.to_string())
    .bind(crate::vcp_modules::infra::utils::now_millis())
    .execute(connection)
    .await
    .map_err(storage_error)?;
    Ok(())
}

async fn normalize_records(
    connection: &mut SqliteConnection,
    records: &mut BTreeMap<ConfigDomain, DomainRecord>,
) -> Result<bool, String> {
    let mut changed = false;
    for domain in ConfigDomain::ALL {
        let existing = records.get(&domain);
        let value = normalize_domain(
            domain,
            existing.map(|record| &record.value).unwrap_or(&Value::Null),
        );
        if existing.is_some_and(|record| {
            record.schema_version == domain.schema_version() && record.value == value
        }) {
            continue;
        }
        let revision = existing
            .map_or(0, |record| record.revision)
            .checked_add(1)
            .ok_or_else(|| "配置版本号已达到上限".to_string())?;
        let record = DomainRecord {
            schema_version: domain.schema_version(),
            revision,
            value,
        };
        persist_record(connection, domain, &record).await?;
        records.insert(domain, record);
        changed = true;
    }
    Ok(changed)
}

async fn read_records(
    connection: &mut SqliteConnection,
) -> Result<BTreeMap<ConfigDomain, DomainRecord>, String> {
    let rows = sqlx::query(
        "SELECT domain, schema_version, revision, value,
                typeof(schema_version) AS schema_type, typeof(revision) AS revision_type,
                typeof(value) AS value_type FROM config_domains",
    )
    .fetch_all(&mut *connection)
    .await
    .map_err(storage_error)?;
    let mut records = BTreeMap::new();
    for row in rows {
        let name: String = row.try_get("domain").map_err(storage_error)?;
        let Some(domain) = ConfigDomain::ALL
            .into_iter()
            .find(|domain| domain.as_str() == name)
        else {
            sqlx::query("DELETE FROM config_domains WHERE domain = ?")
                .bind(name)
                .execute(&mut *connection)
                .await
                .map_err(storage_error)?;
            continue;
        };
        // SQLite affinity is not a type constraint. A bad schema marker can be
        // repaired without discarding otherwise valid configuration values.
        let schema_version = if row
            .try_get::<String, _>("schema_type")
            .map_err(storage_error)?
            == "integer"
        {
            let version: i64 = row.try_get("schema_version").map_err(storage_error)?;
            u32::try_from(version).unwrap_or(0)
        } else {
            0
        };
        // Revision is an optimistic-concurrency token, not a user preference.
        // Resetting it to a default could admit an old request with the same token.
        if row
            .try_get::<String, _>("revision_type")
            .map_err(storage_error)?
            != "integer"
        {
            return Err(format!("配置领域 {domain} 的版本号类型无效，已保留原记录"));
        }
        let revision: i64 = row.try_get("revision").map_err(storage_error)?;
        if revision < 1 || revision == i64::MAX {
            return Err(format!(
                "配置领域 {domain} 的版本号无效或已达到上限，已保留原记录"
            ));
        }
        let value = if row
            .try_get::<String, _>("value_type")
            .map_err(storage_error)?
            == "text"
        {
            match row.try_get::<String, _>("value") {
                Ok(raw) => parse_config_json(&raw, &domain_defaults(domain)),
                // Invalid UTF-8 is corrupted stored content, not an IO failure.
                Err(sqlx::Error::ColumnDecode { .. }) => Value::Null,
                Err(error) => return Err(storage_error(error)),
            }
        } else {
            Value::Null
        };
        records.insert(
            domain,
            DomainRecord {
                schema_version,
                revision,
                value,
            },
        );
    }
    Ok(records)
}

fn project_records(records: &BTreeMap<ConfigDomain, DomainRecord>) -> Result<LoadedConfig, String> {
    let mut values = BTreeMap::new();
    let mut domains = BTreeMap::new();
    for domain in ConfigDomain::ALL {
        let record = records.get(&domain);
        values.insert(
            domain,
            record
                .map(|record| record.value.clone())
                .unwrap_or_else(|| domain_defaults(domain)),
        );
        domains.insert(
            domain,
            DomainStatus {
                revision: record.map_or(0, |record| record.revision).to_string(),
                schema_version: domain.schema_version(),
            },
        );
    }
    let settings = settings_from_domains(&values)?;
    Ok(LoadedConfig {
        snapshot: Arc::new(ConfigSnapshot {
            data: settings.clone(),
            domains,
        }),
        settings: Arc::new(settings),
    })
}

struct DomainWrite {
    domain: ConfigDomain,
    record: DomainRecord,
}

enum PreparedUpdate {
    Ready(Vec<DomainWrite>),
    Rejected(Vec<FieldIssue>),
    Conflict(Vec<FieldIssue>),
}

#[derive(Default)]
struct ConnectionEdits {
    log: bool,
    distributed: bool,
    distributed_enabled: bool,
    hub: bool,
    hub_standalone_changed: bool,
}

fn connection_issues(settings: &Settings, edits: &ConnectionEdits) -> Vec<FieldIssue> {
    let mut issues = Vec::new();
    if edits.log {
        if let Err(error) = compile_log_connection(&settings.log.url, &settings.log.key) {
            let field = match error.field {
                EndpointField::Url => "url",
                EndpointField::Key => "key",
            };
            issues.push(issue(ConfigDomain::Log, field, error.code, error.message));
        }
    }
    if edits.distributed {
        if let Err(error) = compile_distributed_connection(
            &settings.distributed.ws_url,
            &settings.distributed.vcp_key,
            BaseKind::Distributed,
        ) {
            let field = match error.field {
                EndpointField::Url => "wsUrl",
                EndpointField::Key => "vcpKey",
            };
            issues.push(issue(
                ConfigDomain::Distributed,
                field,
                error.code,
                error.message,
            ));
        }
    }
    if settings.distributed.enabled && (edits.log || edits.distributed || edits.distributed_enabled)
    {
        let input = resolve_distributed_connection(settings);
        if let Err(error) = compile_distributed_connection(input.url, input.key, input.base_kind())
        {
            let (domain, field) = match error.field {
                EndpointField::Url if input.url_from_log => (ConfigDomain::Log, "url"),
                EndpointField::Url => (ConfigDomain::Distributed, "wsUrl"),
                EndpointField::Key if input.key_from_log => (ConfigDomain::Log, "key"),
                EndpointField::Key => (ConfigDomain::Distributed, "vcpKey"),
            };
            let issue = issue(domain, field, error.code, error.message);
            if !issues.contains(&issue) {
                issues.push(issue);
            }
        }
    }
    if edits.hub || (!settings.hub.standalone_mode && edits.hub_standalone_changed) {
        let url = settings.hub.url.trim();
        let token = settings.hub.token.trim();
        if !url.is_empty() {
            match crate::vcp_modules::infra::vcp_http_endpoint::validate_http_url(url) {
                Ok(parsed) => {
                    if parsed.query().is_some() {
                        issues.push(issue(
                            ConfigDomain::Hub,
                            "url",
                            "invalidUrl",
                            "中枢地址不能包含查询参数，访问令牌请填写在下方令牌栏。",
                        ));
                    }
                }
                Err(error) => {
                    issues.push(issue(
                        ConfigDomain::Hub,
                        "url",
                        "invalidUrl",
                        &error.to_string(),
                    ));
                }
            }
            if !settings.hub.standalone_mode && token.is_empty() {
                issues.push(issue(
                    ConfigDomain::Hub,
                    "token",
                    "required",
                    "填写中枢地址时请同时填写访问令牌。",
                ));
            }
        } else if !settings.hub.standalone_mode && !token.is_empty() {
            issues.push(issue(
                ConfigDomain::Hub,
                "url",
                "required",
                "填写访问令牌时请同时填写中枢地址。",
            ));
        }
    }
    issues
}

fn prepare_update(
    records: &BTreeMap<ConfigDomain, DomainRecord>,
    snapshot: &ConfigSnapshot,
    request: ConfigUpdate,
) -> Result<PreparedUpdate, String> {
    let mut seen = BTreeSet::new();
    let mut issues = Vec::new();
    let mut conflicts = Vec::new();
    let mut candidates = BTreeMap::new();
    let mut connection_edits = ConnectionEdits::default();
    for mut patch in request.patches {
        let domain = patch.domain;
        if !seen.insert(domain) {
            issues.push(issue(
                domain,
                "",
                "duplicateDomain",
                "一次保存只能包含该领域的一份修改。",
            ));
            continue;
        }
        let descriptors = domain_fields(domain);
        let unknown: Vec<_> = patch
            .changes
            .keys()
            .filter(|path| !descriptors.iter().any(|field| field.path == **path))
            .collect();
        if !unknown.is_empty() {
            issues.extend(
                unknown
                    .into_iter()
                    .map(|path| issue(domain, path, "unknownField", "该配置字段不存在。")),
            );
            continue;
        }
        // Presence expresses the submitted group, even if normalization or an
        // idempotent replay later makes its values equal to the stored values.
        match domain {
            ConfigDomain::Log => {
                connection_edits.log =
                    patch.changes.contains_key("url") || patch.changes.contains_key("key");
            }
            ConfigDomain::Distributed => {
                connection_edits.distributed =
                    patch.changes.contains_key("wsUrl") || patch.changes.contains_key("vcpKey");
                connection_edits.distributed_enabled = patch.changes.contains_key("enabled");
            }
            ConfigDomain::Hub => {
                connection_edits.hub =
                    patch.changes.contains_key("url") || patch.changes.contains_key("token");
                connection_edits.hub_standalone_changed =
                    patch.changes.contains_key("standaloneMode");
            }
            _ => {}
        }
        patch.changes = normalize_changes(domain, &patch.changes);
        let Some(status) = snapshot.domains.get(&domain) else {
            return Err("配置领域状态缺失".into());
        };
        let existing = records.get(&domain);
        let current_value = existing
            .map(|record| record.value.clone())
            .unwrap_or_else(|| domain_defaults(domain));
        let revision_changed = patch.expected_revision != status.revision;
        if revision_changed {
            for (path, value) in &patch.changes {
                let current = value_at_path(&current_value, path);
                // A repeated request that already reached the desired value is
                // idempotent. Otherwise only the edited field's base matters.
                if current != Some(value) && current != patch.base_values.get(path) {
                    conflicts.push(issue(
                        domain,
                        path,
                        "fieldConflict",
                        "该选项已被其他操作修改，请确认后重新保存。",
                    ));
                }
            }
            if !conflicts.is_empty() {
                continue;
            }
        }
        let mut next = current_value.clone();
        for (path, value) in &patch.changes {
            set_value_at_path(&mut next, path, value.clone())?;
        }
        let next = normalize_domain(domain, &next);
        candidates.insert(domain, (current_value, next));
    }
    if !issues.is_empty() {
        return Ok(PreparedUpdate::Rejected(issues));
    }
    if !conflicts.is_empty() {
        return Ok(PreparedUpdate::Conflict(conflicts));
    }

    // Resolve cross-domain consumers only after every patch has contributed to
    // the candidate. Import order must not select a stale URL or credential.
    if connection_edits.log
        || connection_edits.distributed
        || connection_edits.distributed_enabled
        || connection_edits.hub
        || connection_edits.hub_standalone_changed
    {
        let mut values: BTreeMap<_, _> = records
            .iter()
            .map(|(domain, record)| (*domain, record.value.clone()))
            .collect();
        for (domain, (_, next)) in &candidates {
            values.insert(*domain, next.clone());
        }
        let settings = settings_from_domains(&values)?;
        let issues = connection_issues(&settings, &connection_edits);
        if !issues.is_empty() {
            return Ok(PreparedUpdate::Rejected(issues));
        }
    }

    let mut writes = Vec::new();
    for (domain, (current_value, next)) in candidates {
        if current_value == next {
            continue;
        }
        let existing = records.get(&domain);
        let revision = existing
            .map_or(0, |record| record.revision)
            .checked_add(1)
            .ok_or_else(|| "配置版本号已达到上限".to_string())?;
        writes.push(DomainWrite {
            domain,
            record: DomainRecord {
                schema_version: domain.schema_version(),
                revision,
                value: next,
            },
        });
    }
    Ok(PreparedUpdate::Ready(writes))
}

fn issue(domain: ConfigDomain, field: &str, code: &str, message: &str) -> FieldIssue {
    FieldIssue {
        domain,
        field: field.into(),
        code: code.into(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::DomainPatch;
    use super::*;
    use serde_json::{json, Map};

    async fn database() -> DbState {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(crate::vcp_modules::db_manager::V2_INITIAL_SCHEMA_SQL)
            .execute(&pool)
            .await
            .unwrap();
        DbState::new(pool, std::path::PathBuf::new())
    }

    fn patch(snapshot: &ConfigSnapshot, domain: ConfigDomain, changes: Value) -> DomainPatch {
        let values = super::super::schema::settings_to_domains(&snapshot.data).unwrap();
        let changes = changes.as_object().unwrap().clone();
        let base_values = changes
            .keys()
            .map(|path| {
                (
                    path.clone(),
                    value_at_path(&values[&domain], path).unwrap().clone(),
                )
            })
            .collect();
        DomainPatch {
            domain,
            expected_revision: snapshot.domains[&domain].revision.clone(),
            changes,
            base_values,
        }
    }

    async fn save(
        state: &SettingsState,
        db: &DbState,
        patches: Vec<DomainPatch>,
    ) -> ConfigSaveResult {
        state
            .apply(db, ConfigUpdate { patches }, |_, _| {})
            .await
            .unwrap()
    }

    fn saved(result: ConfigSaveResult) -> ConfigSnapshot {
        match result {
            ConfigSaveResult::Saved { snapshot } => snapshot,
            other => panic!("expected committed save, got {other:?}"),
        }
    }

    fn rejected_fields(result: ConfigSaveResult) -> Vec<(ConfigDomain, String)> {
        match result {
            ConfigSaveResult::Rejected { issues } => issues
                .into_iter()
                .map(|issue| (issue.domain, issue.field))
                .collect(),
            other => panic!("expected rejection, got {other:?}"),
        }
    }
    #[tokio::test]
    async fn patch_validation_field_merge_and_stale_writer_conflicts() {
        {
            let db = database().await;
        let state = SettingsState::new();
        let base = state.read_snapshot(&db).await.unwrap();
        let after = saved(
            save(
                &state,
                &db,
                vec![patch(
                    &base,
                    ConfigDomain::Voice,
                    json!({"asr.stream":"bad-type","tts.mode":false,"guidance.rules":"valid sibling"}),
                )],
            )
            .await,
        );
        assert_eq!(
            after.data.voice.asr.stream,
            Settings::default().voice.asr.stream
        );
        assert_eq!(
            after.data.voice.tts.mode,
            super::super::VoiceTtsMode::Builtin
        );
        assert_eq!(after.data.voice.guidance.rules, "valid sibling");

        let invalid = DomainPatch {
            domain: ConfigDomain::Server,
            expected_revision: after.domains[&ConfigDomain::Server].revision.clone(),
            changes: json!({"arbitrary":"private-input"})
                .as_object()
                .unwrap()
                .clone(),
            base_values: Map::new(),
        };
        let result = save(
            &state,
            &db,
            vec![
                invalid,
                patch(
                    &after,
                    ConfigDomain::Identity,
                    json!({"userName":"must-not-commit"}),
                ),
            ],
        )
        .await;
        assert!(matches!(result, ConfigSaveResult::Rejected { .. }));
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("private-input"));
        assert_eq!(state.read_snapshot(&db).await.unwrap(), after);
        }

        {
            let db = database().await;
        let state = SettingsState::new();
        let base = state.read_snapshot(&db).await.unwrap();
        let first = saved(
            save(
                &state,
                &db,
                vec![patch(
                    &base,
                    ConfigDomain::Server,
                    json!({"url":"https://one.test"}),
                )],
            )
            .await,
        );
        let merged = saved(
            save(
                &state,
                &db,
                vec![patch(
                    &base,
                    ConfigDomain::Server,
                    json!({"apiKey":"new-token"}),
                )],
            )
            .await,
        );
        assert_eq!(merged.data.server.url, "https://one.test");
        assert_eq!(merged.data.server.api_key, "new-token");
        assert_ne!(
            first.domains[&ConfigDomain::Server].revision,
            merged.domains[&ConfigDomain::Server].revision
        );
        let result = save(
            &state,
            &db,
            vec![
                patch(
                    &base,
                    ConfigDomain::Identity,
                    json!({"userName":"must-not-commit"}),
                ),
                patch(
                    &base,
                    ConfigDomain::Server,
                    json!({"url":"https://two.test"}),
                ),
            ],
        )
        .await;
        match result {
            ConfigSaveResult::Conflict {
                conflicts,
                snapshot,
            } => {
                assert_eq!(conflicts.len(), 1);
                assert_eq!(conflicts[0].field, "url");
                assert_eq!(snapshot.data.server.url, "https://one.test");
                assert_eq!(
                    snapshot.data.identity.user_name,
                    base.data.identity.user_name
                );
            }
            other => panic!("expected field conflict, got {other:?}"),
        }
        assert_eq!(state.read_snapshot(&db).await.unwrap(), merged);
        // Replaying a stale update whose intended value already exists is safe.
        assert_eq!(
            saved(
                save(
                    &state,
                    &db,
                    vec![patch(
                        &base,
                        ConfigDomain::Server,
                        json!({"url":"https://one.test"}),
                    )],
                )
                .await
            ),
            merged
        );

        // Normalized configuration still protects newer edits from stale writers
        sqlx::query("UPDATE config_domains SET value=? WHERE domain='voice'")
            .bind(r#"{"vad":"broken-group","guidance":{"rules":"原来的规则"}}"#)
            .execute(&db.pool)
            .await
            .unwrap();
        let state_a = SettingsState::new();
        let base_a = state_a.read_snapshot(&db).await.unwrap();
        let stale_req = patch(
            &base_a,
            ConfigDomain::Voice,
            json!({"guidance.rules":"stale draft"}),
        );
        let state_b = SettingsState::new();
        let newer = saved(
            save(
                &state_b,
                &db,
                vec![patch(
                    &base_a,
                    ConfigDomain::Voice,
                    json!({"guidance.rules":"另一个操作保存的规则"}),
                )],
            )
            .await,
        );
        match save(&state_a, &db, vec![stale_req]).await {
            ConfigSaveResult::Conflict {
                snapshot,
                conflicts,
            } => {
                assert_eq!(conflicts[0].field, "guidance.rules");
                assert_eq!(conflicts[0].code, "fieldConflict");
                assert_eq!(snapshot, newer);
            }
            other => panic!("expected field conflict, got {other:?}"),
        }
        }
    }
    #[tokio::test]
    async fn hub_domain_validation_enforces_url_token_and_rejects_query_params() {
        let db = database().await;
        let state = SettingsState::new();
        let base = state.read_snapshot(&db).await.unwrap();
        assert!(!base.data.hub.standalone_mode);
        assert!(!base.data.hub.auto_cache_history);

        // Filling URL without token in non-standalone mode is rejected
        let missing_token = save(
            &state,
            &db,
            vec![patch(
                &base,
                ConfigDomain::Hub,
                json!({"url": "https://example.com/vcp"}),
            )],
        )
        .await;
        assert_eq!(
            rejected_fields(missing_token),
            vec![(ConfigDomain::Hub, "token".into())]
        );

        // Filling token without URL in non-standalone mode is rejected
        let missing_url = save(
            &state,
            &db,
            vec![patch(
                &base,
                ConfigDomain::Hub,
                json!({"token": "secret-token"}),
            )],
        )
        .await;
        assert_eq!(
            rejected_fields(missing_url),
            vec![(ConfigDomain::Hub, "url".into())]
        );

        // Query parameters in hub URL (e.g. ?token=...) are rejected
        let bad_query = save(
            &state,
            &db,
            vec![patch(
                &base,
                ConfigDomain::Hub,
                json!({"url": "http://192.168.1.5:5976?token=abc", "token": "secret"}),
            )],
        )
        .await;
        assert_eq!(
            rejected_fields(bad_query),
            vec![(ConfigDomain::Hub, "url".into())]
        );

        // Valid subpath URL + token + autoCacheHistory succeeds
        let ok = saved(
            save(
                &state,
                &db,
                vec![patch(
                    &base,
                    ConfigDomain::Hub,
                    json!({
                        "url": "https://example.com/vcp",
                        "token": "secret-token",
                        "autoCacheHistory": true
                    }),
                )],
            )
            .await,
        );
        assert!(!ok.data.hub.standalone_mode);
        assert_eq!(ok.data.hub.url, "https://example.com/vcp");
        assert_eq!(ok.data.hub.token, "secret-token");
        assert!(ok.data.hub.auto_cache_history);

        // Enabling standaloneMode succeeds without requiring credentials
        let standalone = saved(
            save(
                &state,
                &db,
                vec![patch(&ok, ConfigDomain::Hub, json!({"standaloneMode": true}))],
            )
            .await,
        );
        assert!(standalone.data.hub.standalone_mode);
    }
}
