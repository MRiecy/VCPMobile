//! `VCPMobileCLI` Android runtime profile 加载与运行期资产完整性校验。
//!
//! 仅校验运行实际需要的 profile 元数据、预算与 staged 资产 SHA-256，
//! 不锁死命令清单或包数量，便于后续自由扩展容器工具链。

use std::fmt;
use std::path::PathBuf;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

const EMBEDDED_COMMAND_PROFILE_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/runtime-assets/vcp-cli/command-profile.json"
));

const HASH_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VcpCliCommandProfile {
    pub profile_id: String,
    pub proot: ProfileProot,
    pub rootfs: ProfileRootfs,
    pub budgets: ProfileBudgets,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileProot {
    pub binary_sha256: String,
    pub binary_bytes: u64,
    pub loader_sha256: String,
    pub loader_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileRootfs {
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub tar_content_sha256: String,
    pub logical_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileBudgets {
    pub foreground_yield_ms: u64,
    pub default_timeout_ms: u64,
    pub max_timeout_ms: u64,
    pub default_poll_bytes: usize,
    pub max_poll_bytes: usize,
    pub artifact_bytes_per_job: u64,
    pub workspace_default_bytes: u64,
    pub default_concurrent_jobs: usize,
    pub max_concurrent_jobs: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedRuntimeAsset {
    pub repository_path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileValidationErrorKind {
    Io,
    InvalidJson,
    Invariant,
    AssetMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileValidationError {
    pub kind: ProfileValidationErrorKind,
    pub field: String,
    pub message: String,
}

impl ProfileValidationError {
    fn new(
        kind: ProfileValidationErrorKind,
        field: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            field: field.into(),
            message: message.into(),
        }
    }

    fn invariant(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(ProfileValidationErrorKind::Invariant, field, message)
    }
}

impl fmt::Display for ProfileValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for ProfileValidationError {}

/// 读取编译期内置的 runtime profile，并做最基本的非空与数值合法性检查。
pub fn embedded_command_profile() -> Result<VcpCliCommandProfile, ProfileValidationError> {
    let profile: VcpCliCommandProfile =
        serde_json::from_str(EMBEDDED_COMMAND_PROFILE_JSON).map_err(|error| {
            ProfileValidationError::new(
                ProfileValidationErrorKind::InvalidJson,
                "embeddedCommandProfile",
                format!("invalid typed JSON: {error}"),
            )
        })?;
    if profile.profile_id.trim().is_empty() {
        return Err(ProfileValidationError::invariant(
            "profileId",
            "must not be empty",
        ));
    }
    if profile.rootfs.archive_bytes == 0
        || profile.proot.binary_bytes == 0
        || profile.proot.loader_bytes == 0
    {
        return Err(ProfileValidationError::invariant(
            "assets",
            "runtime asset byte sizes must be positive",
        ));
    }
    Ok(profile)
}

pub async fn verify_staged_runtime_assets(
    profile: &VcpCliCommandProfile,
    rootfs_archive: PathBuf,
    proot_binary: PathBuf,
    proot_loader: PathBuf,
) -> Result<
    (
        VerifiedRuntimeAsset,
        VerifiedRuntimeAsset,
        VerifiedRuntimeAsset,
    ),
    ProfileValidationError,
> {
    let rootfs = verify_regular_asset(
        rootfs_archive,
        profile.rootfs.archive_bytes,
        &profile.rootfs.archive_sha256,
        "rootfs.archive",
    )
    .await?;
    let proot = verify_regular_asset(
        proot_binary,
        profile.proot.binary_bytes,
        &profile.proot.binary_sha256,
        "proot.binary",
    )
    .await?;
    let loader = verify_regular_asset(
        proot_loader,
        profile.proot.loader_bytes,
        &profile.proot.loader_sha256,
        "proot.loaderBinary",
    )
    .await?;
    Ok((rootfs, proot, loader))
}

async fn verify_regular_asset(
    path: PathBuf,
    expected_bytes: u64,
    expected_sha256: &str,
    field: &str,
) -> Result<VerifiedRuntimeAsset, ProfileValidationError> {
    let metadata = tokio::fs::symlink_metadata(&path).await.map_err(|error| {
        ProfileValidationError::new(
            ProfileValidationErrorKind::Io,
            field,
            format!("cannot inspect {}: {error}", path.display()),
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(ProfileValidationError::new(
            ProfileValidationErrorKind::Io,
            field,
            format!("{} must be a regular non-symlink file", path.display()),
        ));
    }
    if metadata.len() != expected_bytes {
        return Err(ProfileValidationError::new(
            ProfileValidationErrorKind::AssetMismatch,
            field,
            format!(
                "size mismatch for {}: expected {expected_bytes}, found {}",
                path.display(),
                metadata.len()
            ),
        ));
    }

    let mut file = tokio::fs::File::open(&path).await.map_err(|error| {
        ProfileValidationError::new(
            ProfileValidationErrorKind::Io,
            field,
            format!("cannot open {}: {error}", path.display()),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut total_bytes = 0_u64;
    let mut buffer = vec![0_u8; HASH_BUFFER_BYTES];
    loop {
        let read = file.read(&mut buffer).await.map_err(|error| {
            ProfileValidationError::new(
                ProfileValidationErrorKind::Io,
                field,
                format!("cannot stream {}: {error}", path.display()),
            )
        })?;
        if read == 0 {
            break;
        }
        total_bytes = total_bytes.checked_add(read as u64).ok_or_else(|| {
            ProfileValidationError::new(
                ProfileValidationErrorKind::AssetMismatch,
                field,
                "streamed size overflow",
            )
        })?;
        if total_bytes > expected_bytes {
            return Err(ProfileValidationError::new(
                ProfileValidationErrorKind::AssetMismatch,
                field,
                format!("{} grew while being verified", path.display()),
            ));
        }
        hasher.update(&buffer[..read]);
    }

    if total_bytes != expected_bytes {
        return Err(ProfileValidationError::new(
            ProfileValidationErrorKind::AssetMismatch,
            field,
            format!(
                "streamed size mismatch for {}: expected {expected_bytes}, found {total_bytes}",
                path.display()
            ),
        ));
    }
    let actual_sha256 = hex::encode(hasher.finalize());
    if actual_sha256 != expected_sha256 {
        return Err(ProfileValidationError::new(
            ProfileValidationErrorKind::AssetMismatch,
            field,
            format!(
                "SHA-256 mismatch for {}: expected {expected_sha256}, found {actual_sha256}",
                path.display()
            ),
        ));
    }

    Ok(VerifiedRuntimeAsset {
        repository_path: path,
        sha256: actual_sha256,
        bytes: total_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_profile_loads_required_runtime_metadata() {
        let profile = embedded_command_profile().expect("embedded command profile must parse");
        assert!(!profile.profile_id.is_empty());
        assert!(profile.budgets.workspace_default_bytes > 0);
        assert!(profile.budgets.default_concurrent_jobs >= 1);
    }

    #[tokio::test]
    async fn streaming_asset_verifier_checks_size_and_sha256() {
        let directory = tempfile::tempdir().expect("temporary asset directory");
        let asset = directory.path().join("asset.bin");
        tokio::fs::write(&asset, b"streamed-runtime-asset")
            .await
            .expect("write temporary asset");

        let verified = verify_regular_asset(
            asset.clone(),
            22,
            "2608c8c39f28488fc0e3bfc68a9b8f233dbe63b7b93418e6e2bf42f7133ae3fe",
            "asset",
        )
        .await
        .expect("streamed asset must verify");
        assert_eq!(verified.bytes, 22);

        let size_error = verify_regular_asset(
            asset.clone(),
            21,
            "2608c8c39f28488fc0e3bfc68a9b8f233dbe63b7b93418e6e2bf42f7133ae3fe",
            "asset",
        )
        .await
        .expect_err("wrong size must fail");
        assert_eq!(size_error.kind, ProfileValidationErrorKind::AssetMismatch);

        let hash_error = verify_regular_asset(asset, 22, &"0".repeat(64), "asset")
            .await
            .expect_err("wrong hash must fail");
        assert_eq!(hash_error.kind, ProfileValidationErrorKind::AssetMismatch);
    }
}
