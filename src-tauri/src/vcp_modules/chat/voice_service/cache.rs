//! Complete TTS segments survive narration cancellation and process restarts.
//! The caller owns these futures through their filesystem/decode cleanup; cancel
//! through the token, rather than dropping a commit future or aborting its task.

use super::{
    audio_codec::{self, ContainerFormat, DecodeError, DecodedAudio, MAX_AUDIO_FILE_BYTES},
    network::CANCELLED,
};
use crate::vcp_modules::settings_manager::VoiceTtsMode;
use bytes::Bytes;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    future::Future,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Weak},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    sync::{Mutex, MutexGuard},
};
use tokio_util::sync::CancellationToken;

const KEY_VERSION: &[u8] = b"vcp-tts-cache-v1";
const RENAME_RETRY_MS: [u64; 3] = [50, 100, 200];

/// Values come from the prepared request, including its normalized endpoint.
/// Transport mode/container are deliberately absent: both modes share audio.
#[derive(Clone, Debug)]
pub(super) struct TtsCacheIdentity {
    pub endpoint: String,
    pub mode: VoiceTtsMode,
    pub model: Option<String>,
    pub voice: Option<String>,
    pub clone_sample_id: Option<String>,
    pub guidance: Option<String>,
    pub text: String,
}

pub(super) fn segment_key(identity: &TtsCacheIdentity) -> String {
    fn field(hash: &mut Sha256, tag: u8, value: Option<&str>) {
        hash.update([tag]);
        if let Some(value) = value {
            hash.update([1]);
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value.as_bytes());
        } else {
            hash.update([0]);
        }
    }
    let mut hash = Sha256::new();
    hash.update(KEY_VERSION);
    field(&mut hash, 1, Some(&identity.endpoint));
    field(
        &mut hash,
        2,
        Some(match identity.mode {
            VoiceTtsMode::Builtin => "builtin",
            VoiceTtsMode::Clone => "clone",
        }),
    );
    field(&mut hash, 3, identity.model.as_deref());
    field(&mut hash, 4, identity.voice.as_deref());
    field(&mut hash, 5, identity.clone_sample_id.as_deref());
    field(
        &mut hash,
        6,
        identity
            .guidance
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()),
    );
    // Whitespace in spoken text is part of the actual request, not metadata.
    field(&mut hash, 7, Some(&identity.text));
    hex::encode(hash.finalize())
}

#[derive(Default)]
struct RootState {
    recovered: Mutex<bool>,
    publications: Mutex<HashMap<String, Weak<Mutex<PublicationState>>>>,
}

#[derive(Default)]
struct PublicationState {
    // A lookup retains its token through decoding, so a later publication
    // cannot be mistaken for the old file even when sizes/timestamps match.
    generation: Arc<()>,
}

// Keep the once-per-process recovery flag even when no narration owns a cache.
// Only open waits for recovery; independent keys never share an I/O lock.
static ROOTS: LazyLock<Mutex<HashMap<PathBuf, Arc<RootState>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone)]
pub(super) struct TtsCache {
    root: PathBuf,
    state: Arc<RootState>,
}

impl TtsCache {
    pub(super) async fn open(root: PathBuf) -> Result<Self, String> {
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|error| format!("创建语音缓存目录失败：{error}"))?;
        let root = tokio::fs::canonicalize(root)
            .await
            .map_err(|error| format!("读取语音缓存目录失败：{error}"))?;
        let state = ROOTS
            .lock()
            .await
            .entry(root.clone())
            .or_insert_with(|| Arc::new(RootState::default()))
            .clone();
        {
            let mut recovered = state.recovered.lock().await;
            if !*recovered {
                recover_pending(&root).await?;
                *recovered = true;
            }
        }
        Ok(Self { root, state })
    }

    pub(super) async fn lookup(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<u8>>, String> {
        self.lookup_with_decode(key, cancel, |bytes, cancel| async move {
            audio_codec::decode(bytes, &cancel).await
        })
        .await
    }

    async fn publication(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Arc<Mutex<PublicationState>>, String> {
        let mut publications = lock_cancelled(&self.state.publications, cancel).await?;
        // Cache history stays on disk; only concurrent operations retain keys.
        publications.retain(|_, state| state.strong_count() != 0);
        let entry = publications.entry(key.to_owned()).or_default();
        if let Some(state) = entry.upgrade() {
            return Ok(state);
        }
        let state = Arc::new(Mutex::new(PublicationState::default()));
        *entry = Arc::downgrade(&state);
        Ok(state)
    }

    async fn lookup_with_decode<F, Fut>(
        &self,
        key: &str,
        cancel: &CancellationToken,
        mut decode: F,
    ) -> Result<Option<Vec<u8>>, String>
    where
        F: FnMut(Bytes, CancellationToken) -> Fut,
        Fut: Future<Output = Result<DecodedAudio, DecodeError>>,
    {
        validate_key(key)?;
        let publication = self.publication(key, cancel).await?;
        for format in [ContainerFormat::Wav, ContainerFormat::Mp3] {
            check_cancelled(cancel)?;
            let path = self.root.join(format!("{key}.{}", format.extension()));
            let (file, generation) = {
                let state = lock_cancelled(&publication, cancel).await?;
                let file = match tokio::fs::File::open(&path).await {
                    Ok(file) => file,
                    Err(error) if error.kind() == ErrorKind::NotFound => continue,
                    Err(error) => return Err(format!("读取语音缓存失败：{error}")),
                };
                (file, state.generation.clone())
            };
            let metadata = file
                .metadata()
                .await
                .map_err(|error| format!("读取语音缓存信息失败：{error}"))?;
            if !metadata.is_file() {
                return Err("语音缓存路径不是文件。".into());
            }
            if metadata.len() > MAX_AUDIO_FILE_BYTES as u64 {
                return Err("语音缓存音频超过大小限制。".into());
            }
            let mut bytes = Vec::new();
            if metadata.len() > 0 {
                // Bound the read too, in case an external writer changes size.
                file.take(MAX_AUDIO_FILE_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
                    .await
                    .map_err(|error| format!("读取语音缓存失败：{error}"))?;
            } else {
                drop(file);
            }
            check_cancelled(cancel)?;
            if bytes.len() > MAX_AUDIO_FILE_BYTES {
                return Err("语音缓存音频超过大小限制。".into());
            }
            if !bytes.is_empty() {
                match decode(bytes.into(), cancel.clone()).await {
                    Ok(decoded) if decoded.format.extension() == format.extension() => {
                        check_cancelled(cancel)?;
                        return Ok(Some(decoded.pcm_24k_mono));
                    }
                    Ok(_) => {} // A supported container under the wrong suffix is invalid.
                    Err(error) if error.is_corrupt() => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
            check_cancelled(cancel)?;
            let state = lock_cancelled(&publication, cancel).await?;
            // Decode is outside the lock. Delete only the generation that was
            // actually checked; a newer complete publication remains reusable.
            if Arc::ptr_eq(&generation, &state.generation) {
                check_cancelled(cancel)?;
                remove_file(&path).await?;
            }
        }
        check_cancelled(cancel)?;
        Ok(None)
    }

    pub(super) async fn commit(
        &self,
        key: &str,
        format: ContainerFormat,
        bytes: &[u8],
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        self.commit_with_rename(key, format, bytes, cancel, |from, to| async move {
            tokio::fs::rename(from, to).await
        })
        .await
    }

    async fn commit_with_rename<F, Fut>(
        &self,
        key: &str,
        format: ContainerFormat,
        bytes: &[u8],
        cancel: &CancellationToken,
        mut rename: F,
    ) -> Result<(), String>
    where
        F: FnMut(PathBuf, PathBuf) -> Fut,
        Fut: Future<Output = Result<(), std::io::Error>>,
    {
        validate_key(key)?;
        check_cancelled(cancel)?;
        if bytes.is_empty() || bytes.len() > MAX_AUDIO_FILE_BYTES {
            return Err("语音缓存音频大小无效。".into());
        }
        let publication = self.publication(key, cancel).await?;
        let pending = self
            .root
            .join(format!(".pending-{}.tmp", uuid::Uuid::new_v4()));
        let target = self.root.join(format!("{key}.{}", format.extension()));

        // Await the real filesystem work. A cancelled future does not stop a
        // tokio filesystem worker; deleting its path before it finishes races.
        let written = tokio::fs::write(&pending, bytes).await;
        let result = async {
            check_cancelled(cancel)?;
            written.map_err(|error| format!("写入语音缓存失败：{error}"))?;
            let mut retry_delays = RENAME_RETRY_MS.into_iter();
            loop {
                check_cancelled(cancel)?;
                let renamed = {
                    let mut state = lock_cancelled(&publication, cancel).await?;
                    check_cancelled(cancel)?;
                    let renamed = rename(pending.clone(), target.clone()).await;
                    if renamed.is_ok() {
                        state.generation = Arc::new(());
                    }
                    renamed
                };
                match renamed {
                    // Successful rename is the publication point. Cancellation
                    // after it must preserve this complete, reusable audio file.
                    Ok(()) => return check_cancelled(cancel),
                    Err(error) => {
                        let Some(delay_ms) = retry_delays.next() else {
                            return Err(format!("发布语音缓存失败：{error}"));
                        };
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(CANCELLED.into()),
                            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                        }
                    }
                }
            }
        }
        .await;
        // Only this invocation's unique staging file is removed. After a
        // successful rename it is absent; never delete the published target.
        if let Err(cleanup_error) = remove_file(&pending).await {
            return Err(match result {
                Err(error) => format!("{error}；{cleanup_error}"),
                Ok(()) => cleanup_error,
            });
        }
        result
    }
}

fn validate_key(key: &str) -> Result<(), String> {
    if key.len() == 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(())
    } else {
        Err("语音缓存标识无效。".into())
    }
}

fn check_cancelled(cancel: &CancellationToken) -> Result<(), String> {
    if cancel.is_cancelled() {
        Err(CANCELLED.into())
    } else {
        Ok(())
    }
}

async fn lock_cancelled<'a, T>(
    state: &'a Mutex<T>,
    cancel: &CancellationToken,
) -> Result<MutexGuard<'a, T>, String> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(CANCELLED.into()),
        guard = state.lock() => Ok(guard),
    }
}

async fn remove_file(path: &Path) -> Result<(), String> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("清理语音缓存文件失败：{error}")),
    }
}

async fn recover_pending(root: &Path) -> Result<(), String> {
    let mut entries = tokio::fs::read_dir(root)
        .await
        .map_err(|error| format!("扫描语音缓存目录失败：{error}"))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|error| error.to_string())?
    {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix(".pending-"))
            .and_then(|name| name.strip_suffix(".tmp"))
        else {
            continue;
        };
        if uuid::Uuid::parse_str(id).is_ok()
            && entry
                .file_type()
                .await
                .map_err(|error| error.to_string())?
                .is_file()
        {
            remove_file(&entry.path()).await?;
        }
    }
    Ok(())
}
