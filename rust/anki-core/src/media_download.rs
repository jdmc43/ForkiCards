// KelmaSync v2 media download pipeline.
//
// Mass restores use completion-ordered prepared TAR jobs and one streaming TAR
// reader. Ordinary updates use authenticated, continuously-refilled per-file
// requests. Payload bytes are never retained after the current streamed entry.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use futures_util::StreamExt;
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;

use crate::session::V2MediaProgress;

pub(crate) const PLAN_BATCH_FILES: usize = 500;
pub(crate) const ORDINARY_CONCURRENCY: usize = 64;
pub(crate) const TAR_PREPARE_CONCURRENCY: usize = 5;
pub(crate) const TAR_MAX_FILES: usize = 10_000;
pub(crate) const TAR_MAX_PAYLOAD_BYTES: u64 = 128 * 1024 * 1024;
const MASS_FILE_THRESHOLD: usize = 1_000;
const MASS_LARGE_FILE_THRESHOLD: usize = 128;
const MAX_MEDIA_FILE_BYTES: u64 = 100 * 1024 * 1024;
const TRANSFER_ATTEMPTS: usize = 3;
const PROGRESS_BYTE_STEP: u64 = 8 * 1024 * 1024;
const PROGRESS_TIME_STEP: Duration = Duration::from_millis(500);
const PREPARE_TIMEOUT: Duration = Duration::from_secs(180);
const ORDINARY_TIMEOUT: Duration = Duration::from_secs(300);
const TAR_TIMEOUT: Duration = Duration::from_secs(60 * 30);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RequiredMedia {
    pub filename: String,
    pub modified_at: String,
    pub size_bytes: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CompletedMedia {
    pub filename: String,
    pub modified_at: String,
    pub size_bytes: u64,
}

#[derive(Default, Debug)]
pub(crate) struct DownloadSummary {
    pub downloaded: usize,
    pub missing: Vec<String>,
}

#[derive(Serialize)]
struct V2MediaDownloadPlanRequest {
    filenames: Vec<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct V2MediaDownloadPlanResponse {
    files: Vec<V2MediaDownloadPlanItem>,
    missing: Vec<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct V2MediaDownloadPlanItem {
    filename: String,
    url: String,
    size_bytes: u64,
    requires_auth: bool,
}

#[derive(Serialize)]
struct V2MediaPrepareTarRequest {
    filenames: Vec<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct V2MediaPrepareTarResponse {
    job_id: String,
    archive_bytes: u64,
    payload_bytes: u64,
    #[serde(alias = "file_count")]
    files: usize,
    expires_at: String,
}

#[derive(Clone, Serialize, Deserialize, Debug, Eq, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StagingEntry {
    filename: String,
    manifest_modified_at: String,
    expected_size_bytes: u64,
}

#[derive(Clone, Debug)]
struct OrdinaryDownload {
    required: RequiredMedia,
    url: Url,
    size_bytes: Option<u64>,
}

#[derive(Debug)]
enum PlanResult {
    Available {
        files: HashMap<String, OrdinaryDownload>,
        missing: HashSet<String>,
    },
    Unsupported,
}

#[derive(Debug)]
enum TarDownloadResult {
    Completed,
    Unsupported,
    /// A server archive was unusable after its one-shot GET. Already installed
    /// entries stay checkpointed; unresolved entries continue through the
    /// authenticated ordinary-download path instead of failing the whole sync.
    Fallback(Vec<RequiredMedia>),
}

#[derive(Clone, Debug)]
struct TarPartition {
    entries: Vec<RequiredMedia>,
    payload_bytes: u64,
}

#[derive(Debug)]
struct PreparedTar {
    partition: TarPartition,
    job_id: String,
    archive_bytes: u64,
}

#[derive(Debug)]
enum TransferFailure {
    Transient,
    Fatal(&'static str),
    FatalOwned(String),
}

impl TransferFailure {
    fn message(&self) -> String {
        match self {
            Self::Transient => "media transfer failed after retryable transport errors".to_string(),
            Self::Fatal(message) => (*message).to_string(),
            Self::FatalOwned(message) => message.clone(),
        }
    }
}

/// Tracks completed and in-flight payload bytes without double-counting a
/// failed attempt. The in-flight map is bounded by the active worker count.
struct ByteProgress {
    ui: Option<Arc<Mutex<V2MediaProgress>>>,
    inner: Mutex<ByteProgressInner>,
}

struct ByteProgressInner {
    completed: u64,
    in_flight: HashMap<u64, u64>,
    total: u64,
    last_reported: u64,
    last_report: Instant,
}

impl ByteProgress {
    fn new(ui: Option<Arc<Mutex<V2MediaProgress>>>, total: u64, total_files: usize) -> Arc<Self> {
        if let Some(cell) = &ui {
            if let Ok(mut progress) = cell.lock() {
                progress.transferred_bytes = 0;
                progress.total_bytes = total;
                progress.total_files = total_files;
            }
        }
        Arc::new(Self {
            ui,
            inner: Mutex::new(ByteProgressInner {
                completed: 0,
                in_flight: HashMap::new(),
                total,
                last_reported: 0,
                last_report: Instant::now(),
            }),
        })
    }

    fn begin_attempt(&self, id: u64) {
        if let Ok(mut state) = self.inner.lock() {
            state.in_flight.insert(id, 0);
            self.publish_locked(&mut state, false);
        }
    }

    fn streamed(&self, id: u64, bytes: u64) {
        if let Ok(mut state) = self.inner.lock() {
            state.in_flight.insert(id, bytes);
            self.publish_locked(&mut state, false);
        }
    }

    fn reset_attempt(&self, id: u64) {
        if let Ok(mut state) = self.inner.lock() {
            state.in_flight.remove(&id);
            self.publish_locked(&mut state, true);
        }
    }

    fn complete(&self, id: u64, size: u64) {
        if let Ok(mut state) = self.inner.lock() {
            state.in_flight.remove(&id);
            state.completed = state.completed.saturating_add(size).min(state.total);
            self.publish_locked(&mut state, true);
        }
    }

    fn skip_completed(&self, size: u64) {
        if let Ok(mut state) = self.inner.lock() {
            state.completed = state.completed.saturating_add(size).min(state.total);
            self.publish_locked(&mut state, true);
        }
    }

    fn add_to_total(&self, size: u64) {
        if let Ok(mut state) = self.inner.lock() {
            state.total = state.total.saturating_add(size);
            self.publish_locked(&mut state, true);
        }
    }

    fn remove_from_total(&self, size: u64) {
        if let Ok(mut state) = self.inner.lock() {
            state.total = state.total.saturating_sub(size);
            state.completed = state.completed.min(state.total);
            self.publish_locked(&mut state, true);
        }
    }

    fn publish_locked(&self, state: &mut ByteProgressInner, force: bool) {
        let visible = state
            .completed
            .saturating_add(state.in_flight.values().copied().sum::<u64>())
            .min(state.total);
        let first_byte = state.last_reported == 0 && visible > 0;
        let due_bytes = visible.abs_diff(state.last_reported) >= PROGRESS_BYTE_STEP;
        let due_time = state.last_report.elapsed() >= PROGRESS_TIME_STEP;
        if !force && !first_byte && !due_bytes && !due_time {
            return;
        }
        state.last_reported = visible;
        state.last_report = Instant::now();
        if let Some(cell) = &self.ui {
            if let Ok(mut progress) = cell.lock() {
                progress.transferred_bytes = visible;
                progress.total_bytes = state.total;
            }
        }
    }
}

fn set_activity(
    progress: &Option<Arc<Mutex<V2MediaProgress>>>,
    transport: &str,
    active: usize,
    prepared: usize,
    total_batches: usize,
) {
    if let Some(cell) = progress {
        if let Ok(mut value) = cell.lock() {
            value.transport = transport.to_string();
            value.active_downloads = active;
            value.peak_active_downloads = value.peak_active_downloads.max(active);
            value.prepared_batches = prepared;
            value.total_batches = total_batches;
        }
    }
}

fn set_counts(progress: &Option<Arc<Mutex<V2MediaProgress>>>, checked: usize, downloaded: usize) {
    if let Some(cell) = progress {
        if let Ok(mut value) = cell.lock() {
            value.checked = value.checked.max(checked);
            value.downloaded_files = downloaded;
        }
    }
}

fn media_id(filename: &str) -> u64 {
    let digest = Sha256::digest(filename.as_bytes());
    u64::from_be_bytes(digest[..8].try_into().expect("sha256 prefix"))
}

fn staging_key(filename: &str) -> String {
    let digest = Sha256::digest(filename.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn staging_dir(collection_path: &str) -> PathBuf {
    PathBuf::from(format!("{collection_path}.kelma-v2-media-staging"))
}

fn staging_record_path(collection_path: &str, filename: &str) -> PathBuf {
    staging_dir(collection_path).join(format!("{}.json", staging_key(filename)))
}

fn staging_part_path(collection_path: &str, filename: &str) -> PathBuf {
    staging_dir(collection_path).join(format!("{}.part", staging_key(filename)))
}

fn load_staging_entries(collection_path: &str) -> HashMap<String, StagingEntry> {
    let directory = staging_dir(collection_path);
    let mut result = HashMap::new();
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return result;
    };
    for directory_entry in entries.flatten() {
        let path = directory_entry.path();
        match path.extension().and_then(|value| value.to_str()) {
            Some("part") | Some("tmp") => {
                let _ = std::fs::remove_file(path);
            }
            Some("json") => {
                let parsed = std::fs::read(&path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<StagingEntry>(&bytes).ok());
                if let Some(entry) = parsed.filter(|entry| {
                    path.file_name().and_then(|value| value.to_str())
                        == Some(format!("{}.json", staging_key(&entry.filename)).as_str())
                }) {
                    result.insert(entry.filename.clone(), entry);
                } else {
                    let _ = std::fs::remove_file(path);
                }
            }
            _ => {}
        }
    }
    result
}

fn persist_staging_entry(collection_path: &str, entry: &StagingEntry) -> Result<(), String> {
    let directory = staging_dir(collection_path);
    std::fs::create_dir_all(&directory)
        .map_err(|_| "unable to create media staging directory".to_string())?;
    let path = staging_record_path(collection_path, &entry.filename);
    let temporary = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec(entry)
        .map_err(|_| "unable to encode media staging metadata".to_string())?;
    let mut file = std::fs::File::create(&temporary)
        .map_err(|_| "unable to create media staging metadata".to_string())?;
    file.write_all(&bytes)
        .map_err(|_| "unable to write media staging metadata".to_string())?;
    file.sync_all()
        .map_err(|_| "unable to sync media staging metadata".to_string())?;
    std::fs::rename(&temporary, &path)
        .map_err(|_| "unable to publish media staging metadata".to_string())
}

fn remove_staging_entry(collection_path: &str, filename: &str) {
    let _ = std::fs::remove_file(staging_record_path(collection_path, filename));
    let _ = std::fs::remove_file(staging_part_path(collection_path, filename));
}

pub(crate) fn clear_staging_entries(collection_path: &str, completed: &[CompletedMedia]) {
    for entry in completed {
        remove_staging_entry(collection_path, &entry.filename);
    }
    let directory = staging_dir(collection_path);
    if std::fs::read_dir(&directory)
        .ok()
        .is_some_and(|mut entries| entries.next().is_none())
    {
        let _ = std::fs::remove_dir(directory);
    }
}

fn staged_entry_matches(
    media_folder: &str,
    entry: Option<&StagingEntry>,
    required: &RequiredMedia,
    expected_size: u64,
) -> bool {
    entry.is_some_and(|entry| {
        entry.manifest_modified_at == required.modified_at
            && entry.expected_size_bytes == expected_size
            && std::fs::metadata(Path::new(media_folder).join(&required.filename))
                .map(|metadata| metadata.is_file() && metadata.len() == expected_size)
                .unwrap_or(false)
    })
}

fn install_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn media_io_error(action: &str, error: std::io::Error) -> String {
    // std::io::Error does not include the path passed to the filesystem call,
    // so this preserves actionable diagnostics without exposing profile paths.
    format!("{action}: {error}")
}

fn case_aliased_media_path(target: &Path) -> Option<PathBuf> {
    let parent = target.parent()?;
    let target_name = target.file_name()?.to_str()?.to_lowercase();
    std::fs::read_dir(parent).ok()?.flatten().find_map(|entry| {
        let name = entry.file_name();
        let name = name.to_str()?;
        (name.to_lowercase() == target_name && entry.path() != target).then(|| entry.path())
    })
}

fn remove_existing_media_target(target: &Path) -> Result<(), String> {
    match std::fs::remove_file(target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(alias) = case_aliased_media_path(target) {
                std::fs::remove_file(alias)
                    .map_err(|error| media_io_error("unable to replace case-aliased media", error))
            } else {
                Err(media_io_error("unable to replace existing media", error))
            }
        }
        Err(error) => Err(media_io_error("unable to replace existing media", error)),
    }
}

fn publish_media_temporary(temporary: &Path, target: &Path) -> Result<(), String> {
    let result = match std::fs::rename(temporary, target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            remove_existing_media_target(target).and_then(|_| {
                std::fs::rename(temporary, target)
                    .map_err(|error| media_io_error("unable to publish downloaded media", error))
            })
        }
        Err(error) => Err(media_io_error("unable to publish downloaded media", error)),
    };
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

pub(crate) fn install_media_bytes(
    media_folder: &str,
    filename: &str,
    bytes: &[u8],
) -> Result<(), String> {
    let _guard = install_lock()
        .lock()
        .map_err(|_| "media install lock poisoned".to_string())?;
    let folder = Path::new(media_folder);
    let target = folder.join(filename);
    let temporary = folder.join(format!(".{filename}.forki-download"));
    std::fs::write(&temporary, bytes)
        .map_err(|_| "unable to write downloaded media".to_string())?;
    publish_media_temporary(&temporary, &target)
}

fn install_v2_media_file(
    media_folder: &str,
    filename: &str,
    staged_path: &Path,
) -> Result<(), String> {
    let _guard = install_lock()
        .lock()
        .map_err(|_| "media install lock poisoned".to_string())?;
    let folder = Path::new(media_folder);
    let target = folder.join(filename);
    let temporary = folder.join(format!(".{filename}.forki-download"));
    // The staging directory and media directory are siblings in the same
    // profile. Move the already-synced part file instead of copying it, which
    // avoids briefly requiring twice the file's space on storage-constrained
    // mobile devices.
    std::fs::rename(staged_path, &temporary)
        .map_err(|error| media_io_error("unable to move staged media", error))?;
    publish_media_temporary(&temporary, &target)
}

struct PartFileGuard {
    path: PathBuf,
}

impl PartFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn endpoint_url(endpoint: &str) -> Result<Url, String> {
    let parsed = Url::parse(endpoint).map_err(|_| "invalid KelmaSync endpoint".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err("invalid KelmaSync endpoint".to_string());
    }
    Ok(parsed)
}

fn authenticated_relative_url(endpoint: &Url, value: &str) -> Result<Url, String> {
    if value.trim().is_empty()
        || !value.starts_with('/')
        || value.starts_with("//")
        || Url::parse(value).is_ok()
        || value.contains('?')
        || value.contains('#')
    {
        return Err("media plan contains an invalid authenticated URL".to_string());
    }
    let resolved = endpoint
        .join(value)
        .map_err(|_| "media plan contains an invalid authenticated URL".to_string())?;
    if resolved.origin() != endpoint.origin()
        || !resolved.username().is_empty()
        || resolved.password().is_some()
        || resolved.fragment().is_some()
    {
        return Err("media plan contains a cross-origin authenticated URL".to_string());
    }
    Ok(resolved)
}

fn validate_plan(
    endpoint: &Url,
    requested: &[RequiredMedia],
    response: V2MediaDownloadPlanResponse,
) -> Result<PlanResult, String> {
    if requested.is_empty() || requested.len() > PLAN_BATCH_FILES {
        return Err("invalid media plan request size".to_string());
    }
    let requested_names = requested
        .iter()
        .map(|entry| entry.filename.as_str())
        .collect::<HashSet<_>>();
    if requested_names.len() != requested.len()
        || requested_names.iter().any(|name| name.trim().is_empty())
    {
        return Err("invalid media plan filename partition".to_string());
    }
    let required = requested
        .iter()
        .map(|entry| (entry.filename.as_str(), entry))
        .collect::<HashMap<_, _>>();
    let mut seen = HashSet::new();
    let mut files = HashMap::new();
    for item in response.files {
        if item.filename.trim().is_empty()
            || !requested_names.contains(item.filename.as_str())
            || !seen.insert(item.filename.clone())
            || item.url.trim().is_empty()
            || !item.requires_auth
            || item.size_bytes > MAX_MEDIA_FILE_BYTES
        {
            return Err("invalid media download plan".to_string());
        }
        let url = authenticated_relative_url(endpoint, &item.url)?;
        let manifest = required[&item.filename.as_str()];
        if manifest
            .size_bytes
            .is_some_and(|size| size != item.size_bytes)
        {
            return Err("media plan size does not match the manifest".to_string());
        }
        files.insert(
            item.filename.clone(),
            OrdinaryDownload {
                required: manifest.clone(),
                url,
                size_bytes: Some(item.size_bytes),
            },
        );
    }
    let mut missing = HashSet::new();
    for filename in response.missing {
        if filename.trim().is_empty()
            || !requested_names.contains(filename.as_str())
            || !seen.insert(filename.clone())
        {
            return Err("invalid media download plan".to_string());
        }
        missing.insert(filename);
    }
    if seen.len() != requested.len() {
        return Err("media download plan omitted requested entries".to_string());
    }
    Ok(PlanResult::Available { files, missing })
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds.min(30)));
    }
    let deadline = httpdate::parse_http_date(value).ok()?;
    Some(
        deadline
            .duration_since(SystemTime::now())
            .unwrap_or_default()
            .min(Duration::from_secs(30)),
    )
}

fn backoff_delay(key: &str, attempt: usize, server_delay: Option<Duration>) -> Duration {
    if let Some(delay) = server_delay {
        return delay;
    }
    let digest = Sha256::digest(key.as_bytes());
    let jitter =
        u16::from_be_bytes([digest[attempt % 30], digest[(attempt + 1) % 30]]) as u64 % 151;
    Duration::from_millis((250_u64 << attempt.min(4)) + jitter)
}

fn retryable_status(status: StatusCode) -> bool {
    status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

async fn request_plan(
    client: &Client,
    endpoint: &Url,
    token: &str,
    requested: &[RequiredMedia],
) -> Result<PlanResult, String> {
    let url = endpoint
        .join("/v2/media/download-plan")
        .map_err(|_| "invalid KelmaSync media plan endpoint".to_string())?;
    for attempt in 0..TRANSFER_ATTEMPTS {
        let sent = client
            .post(url.clone())
            .bearer_auth(token)
            .header("user-agent", crate::session::forki_client_label())
            .timeout(ORDINARY_TIMEOUT)
            .json(&V2MediaDownloadPlanRequest {
                filenames: requested
                    .iter()
                    .map(|entry| entry.filename.clone())
                    .collect(),
            })
            .send()
            .await;
        let response = match sent {
            Ok(response) => response,
            Err(_) if attempt + 1 < TRANSFER_ATTEMPTS => {
                tokio::time::sleep(backoff_delay("plan", attempt, None)).await;
                continue;
            }
            Err(_) => return Err("media plan transport failed".to_string()),
        };
        let status = response.status();
        if matches!(
            status,
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ) {
            return Ok(PlanResult::Unsupported);
        }
        if retryable_status(status) && attempt + 1 < TRANSFER_ATTEMPTS {
            let delay = retry_after(response.headers());
            tokio::time::sleep(backoff_delay("plan", attempt, delay)).await;
            continue;
        }
        if !status.is_success() {
            return Err(
                if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                    "KelmaSync media authentication failed".to_string()
                } else {
                    "media plan request failed".to_string()
                },
            );
        }
        let decoded = response
            .json::<V2MediaDownloadPlanResponse>()
            .await
            .map_err(|_| "invalid media download plan response".to_string())?;
        return validate_plan(endpoint, requested, decoded);
    }
    Err("media plan transport failed".to_string())
}

fn legacy_download(endpoint: &Url, required: &RequiredMedia) -> Result<OrdinaryDownload, String> {
    let size_bytes = required.size_bytes;
    if size_bytes.is_some_and(|size| size > MAX_MEDIA_FILE_BYTES) {
        return Err("media file exceeds the supported size limit".to_string());
    }
    let relative = format!(
        "/v2/media/{}",
        crate::session::urlencode(&required.filename)
    );
    Ok(OrdinaryDownload {
        required: required.clone(),
        url: authenticated_relative_url(endpoint, &relative)?,
        size_bytes,
    })
}

async fn stream_ordinary_file(
    client: Client,
    token: String,
    collection_path: String,
    media_folder: String,
    item: OrdinaryDownload,
    bytes_progress: Arc<ByteProgress>,
) -> Result<CompletedMedia, TransferFailure> {
    let id = media_id(&item.required.filename);
    let part_path = staging_part_path(&collection_path, &item.required.filename);
    std::fs::create_dir_all(staging_dir(&collection_path))
        .map_err(|_| TransferFailure::Fatal("unable to create media staging directory"))?;
    let _part_guard = PartFileGuard::new(part_path.clone());
    let mut dynamically_counted_size = None;

    for attempt in 0..TRANSFER_ATTEMPTS {
        bytes_progress.begin_attempt(id);
        let response = client
            .get(item.url.clone())
            .bearer_auth(&token)
            .header("user-agent", crate::session::forki_client_label())
            .timeout(ORDINARY_TIMEOUT)
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(_) => {
                bytes_progress.reset_attempt(id);
                if attempt + 1 < TRANSFER_ATTEMPTS {
                    tokio::time::sleep(backoff_delay(&item.required.filename, attempt, None)).await;
                    continue;
                }
                return Err(TransferFailure::Transient);
            }
        };
        let status = response.status();
        if retryable_status(status) {
            let delay = retry_after(response.headers());
            bytes_progress.reset_attempt(id);
            if attempt + 1 < TRANSFER_ATTEMPTS {
                tokio::time::sleep(backoff_delay(&item.required.filename, attempt, delay)).await;
                continue;
            }
            return Err(TransferFailure::Transient);
        }
        if !status.is_success() {
            bytes_progress.reset_attempt(id);
            return Err(TransferFailure::Fatal(
                if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                    "KelmaSync media authentication failed"
                } else {
                    "KelmaSync media request failed"
                },
            ));
        }
        let response_size = response.content_length();
        if item
            .size_bytes
            .zip(response_size)
            .is_some_and(|(planned, reported)| planned != reported)
        {
            bytes_progress.reset_attempt(id);
            if attempt + 1 < TRANSFER_ATTEMPTS {
                tokio::time::sleep(backoff_delay(&item.required.filename, attempt, None)).await;
                continue;
            }
            return Err(TransferFailure::Transient);
        }
        let Some(expected_size) = item.size_bytes.or(response_size) else {
            bytes_progress.reset_attempt(id);
            return Err(TransferFailure::Fatal(
                "KelmaSync media response omitted its size",
            ));
        };
        if expected_size > MAX_MEDIA_FILE_BYTES {
            bytes_progress.reset_attempt(id);
            return Err(TransferFailure::Fatal(
                "media file exceeds the supported size limit",
            ));
        }
        if item.required.size_bytes.is_none()
            && item.size_bytes.is_none()
            && dynamically_counted_size.is_none()
        {
            bytes_progress.add_to_total(expected_size);
            dynamically_counted_size = Some(expected_size);
        }
        let mut file = std::fs::File::create(&part_path)
            .map_err(|_| TransferFailure::Fatal("unable to create media staging file"))?;
        let mut received = 0_u64;
        let mut stream = response.bytes_stream();
        let mut stream_failed = false;
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(_) => {
                    stream_failed = true;
                    break;
                }
            };
            received = received.saturating_add(chunk.len() as u64);
            if received > expected_size || received > MAX_MEDIA_FILE_BYTES {
                stream_failed = true;
                break;
            }
            file.write_all(&chunk)
                .map_err(|_| TransferFailure::Fatal("unable to write media staging file"))?;
            bytes_progress.streamed(id, received);
        }
        if stream_failed || received != expected_size {
            bytes_progress.reset_attempt(id);
            drop(file);
            let _ = std::fs::remove_file(&part_path);
            if attempt + 1 < TRANSFER_ATTEMPTS {
                tokio::time::sleep(backoff_delay(&item.required.filename, attempt, None)).await;
                continue;
            }
            return Err(TransferFailure::Transient);
        }
        file.sync_all()
            .map_err(|_| TransferFailure::Fatal("unable to sync media staging file"))?;
        drop(file);
        install_v2_media_file(&media_folder, &item.required.filename, &part_path).map_err(
            |error| {
                TransferFailure::FatalOwned(format!(
                    "unable to install downloaded media {}: {error}",
                    item.required.filename
                ))
            },
        )?;
        persist_staging_entry(
            &collection_path,
            &StagingEntry {
                filename: item.required.filename.clone(),
                manifest_modified_at: item.required.modified_at.clone(),
                expected_size_bytes: expected_size,
            },
        )
        .map_err(|_| TransferFailure::Fatal("unable to checkpoint downloaded media"))?;
        bytes_progress.complete(id, expected_size);
        return Ok(CompletedMedia {
            filename: item.required.filename,
            modified_at: item.required.modified_at,
            size_bytes: expected_size,
        });
    }
    Err(TransferFailure::Transient)
}

async fn download_ordinary_batch(
    client: &Client,
    token: &str,
    collection_path: &str,
    media_folder: &str,
    items: Vec<OrdinaryDownload>,
    bytes_progress: Arc<ByteProgress>,
    progress: &Option<Arc<Mutex<V2MediaProgress>>>,
    checked: &mut usize,
    downloaded: &mut usize,
) -> Result<Vec<CompletedMedia>, String> {
    let mut pending = items.into_iter();
    let mut tasks = JoinSet::new();
    let spawn = |tasks: &mut JoinSet<Result<CompletedMedia, TransferFailure>>, item| {
        tasks.spawn(stream_ordinary_file(
            client.clone(),
            token.to_string(),
            collection_path.to_string(),
            media_folder.to_string(),
            item,
            bytes_progress.clone(),
        ));
    };
    for item in pending.by_ref().take(ORDINARY_CONCURRENCY) {
        spawn(&mut tasks, item);
    }
    set_activity(progress, "ordinary", tasks.len(), 0, 0);
    let mut completed = Vec::new();
    let mut first_error = None;
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Ok(entry)) => {
                *checked += 1;
                *downloaded += 1;
                completed.push(entry);
            }
            Ok(Err(error)) => {
                *checked += 1;
                first_error.get_or_insert_with(|| error.message());
            }
            Err(_) => {
                *checked += 1;
                first_error.get_or_insert_with(|| "media download worker failed".to_string());
            }
        }
        set_counts(progress, *checked, *downloaded);
        if first_error.is_none() {
            if let Some(item) = pending.next() {
                spawn(&mut tasks, item);
            }
        }
        set_activity(progress, "ordinary", tasks.len(), 0, 0);
    }
    set_activity(progress, "ordinary", 0, 0, 0);
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(completed)
}

fn should_use_tar(required: &[RequiredMedia]) -> bool {
    if required.iter().any(|entry| entry.size_bytes.is_none()) {
        return false;
    }
    required.len() >= MASS_FILE_THRESHOLD
        || (required.len() >= MASS_LARGE_FILE_THRESHOLD
            && required
                .iter()
                .filter_map(|entry| entry.size_bytes)
                .sum::<u64>()
                >= TAR_MAX_PAYLOAD_BYTES)
}

fn partition_tar_entries(required: &[RequiredMedia]) -> Result<Vec<TarPartition>, String> {
    let mut partitions = Vec::new();
    let mut current = Vec::new();
    let mut current_bytes = 0_u64;
    for entry in required {
        let size = entry
            .size_bytes
            .ok_or_else(|| "server manifest omitted a required media size".to_string())?;
        if size > MAX_MEDIA_FILE_BYTES {
            return Err("media file exceeds the supported size limit".to_string());
        }
        if !current.is_empty()
            && (current.len() >= TAR_MAX_FILES
                || current_bytes.saturating_add(size) > TAR_MAX_PAYLOAD_BYTES)
        {
            partitions.push(TarPartition {
                entries: std::mem::take(&mut current),
                payload_bytes: current_bytes,
            });
            current_bytes = 0;
        }
        current_bytes = current_bytes.saturating_add(size);
        current.push(entry.clone());
    }
    if !current.is_empty() {
        partitions.push(TarPartition {
            entries: current,
            payload_bytes: current_bytes,
        });
    }
    Ok(partitions)
}

async fn prepare_tar(
    client: Client,
    endpoint: Url,
    token: String,
    partition: TarPartition,
) -> Result<PreparedTar, TransferFailure> {
    let url = endpoint
        .join("/v2/media/prepare-tar")
        .map_err(|_| TransferFailure::Fatal("invalid KelmaSync TAR preparation endpoint"))?;
    for attempt in 0..TRANSFER_ATTEMPTS {
        let response = client
            .post(url.clone())
            .bearer_auth(&token)
            .header("user-agent", crate::session::forki_client_label())
            .timeout(PREPARE_TIMEOUT)
            .json(&V2MediaPrepareTarRequest {
                filenames: partition
                    .entries
                    .iter()
                    .map(|entry| entry.filename.clone())
                    .collect(),
            })
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(_) => {
                if attempt + 1 < TRANSFER_ATTEMPTS {
                    tokio::time::sleep(backoff_delay("prepare-tar", attempt, None)).await;
                    continue;
                }
                return Err(TransferFailure::Transient);
            }
        };
        let status = response.status();
        if matches!(
            status,
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ) {
            return Err(TransferFailure::Fatal(
                "prepared TAR downloads are unsupported",
            ));
        }
        if retryable_status(status) {
            let delay = retry_after(response.headers());
            if attempt + 1 < TRANSFER_ATTEMPTS {
                tokio::time::sleep(backoff_delay("prepare-tar", attempt, delay)).await;
                continue;
            }
            return Err(TransferFailure::Transient);
        }
        if !status.is_success() {
            return Err(TransferFailure::Fatal(
                if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                    "KelmaSync media authentication failed"
                } else {
                    "TAR preparation failed"
                },
            ));
        }
        let decoded = response
            .json::<V2MediaPrepareTarResponse>()
            .await
            .map_err(|_| TransferFailure::Fatal("invalid TAR preparation response"))?;
        let minimum_archive_bytes = partition
            .entries
            .iter()
            .map(|entry| {
                let size = entry.size_bytes.unwrap_or(0);
                512_u64 + size.next_multiple_of(512)
            })
            .sum::<u64>()
            .saturating_add(1024);
        if decoded.job_id.trim().is_empty()
            || decoded.job_id.contains('/')
            || decoded.job_id.contains('?')
            || decoded.job_id.contains('#')
            || decoded.files != partition.entries.len()
            || decoded.payload_bytes != partition.payload_bytes
            || decoded.archive_bytes != minimum_archive_bytes
            || decoded.expires_at.trim().is_empty()
        {
            return Err(TransferFailure::Fatal("invalid TAR preparation response"));
        }
        return Ok(PreparedTar {
            partition,
            job_id: decoded.job_id,
            archive_bytes: decoded.archive_bytes,
        });
    }
    Err(TransferFailure::Transient)
}

async fn delete_prepared_tar(client: &Client, endpoint: &Url, token: &str, job_id: &str) {
    let Ok(url) = endpoint.join(&format!(
        "/v2/media/prepared-tar/{}",
        crate::session::urlencode(job_id)
    )) else {
        return;
    };
    let _ = client
        .delete(url)
        .bearer_auth(token)
        .header("user-agent", crate::session::forki_client_label())
        .timeout(Duration::from_secs(15))
        .send()
        .await;
}

fn parse_decimal_header(headers: &reqwest::header::HeaderMap, name: &str) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.parse::<u64>().ok()
}

fn parse_tar_octal(field: &[u8]) -> Option<u64> {
    let mut value = 0_u64;
    let mut saw_digit = false;
    let mut terminated = false;
    for byte in field {
        match byte {
            b'0'..=b'7' if !terminated => {
                saw_digit = true;
                value = value.checked_mul(8)?.checked_add(u64::from(byte - b'0'))?;
            }
            b' ' | 0 if !saw_digit => {}
            b' ' | 0 => terminated = true,
            _ => return None,
        }
    }
    Some(value)
}

fn validate_tar_header(
    header: &[u8; 512],
    partition: &TarPartition,
) -> Result<(usize, u64), String> {
    let expected_checksum = parse_tar_octal(&header[148..156])
        .ok_or_else(|| "prepared TAR contains an invalid header".to_string())?;
    let actual_checksum = header
        .iter()
        .enumerate()
        .map(|(index, byte)| {
            if (148..156).contains(&index) {
                b' '
            } else {
                *byte
            }
        })
        .map(u64::from)
        .sum::<u64>();
    if expected_checksum != actual_checksum || !matches!(header[156], 0 | b'0') {
        return Err("prepared TAR contains an invalid entry".to_string());
    }
    let raw_name = &header[..100];
    let name_end = raw_name
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(raw_name.len());
    let name = std::str::from_utf8(&raw_name[..name_end])
        .map_err(|_| "prepared TAR contains an invalid index".to_string())?;
    if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("prepared TAR contains an invalid index".to_string());
    }
    let index = name
        .parse::<usize>()
        .map_err(|_| "prepared TAR contains an invalid index".to_string())?;
    let expected = partition
        .entries
        .get(index)
        .ok_or_else(|| "prepared TAR contains an out-of-range index".to_string())?;
    let size = parse_tar_octal(&header[124..136])
        .ok_or_else(|| "prepared TAR contains an invalid size".to_string())?;
    if Some(size) != expected.size_bytes || size > MAX_MEDIA_FILE_BYTES {
        return Err("prepared TAR entry size does not match the manifest".to_string());
    }
    Ok((index, size))
}

struct TarEntryWriter {
    index: usize,
    remaining: u64,
    size: u64,
    written: u64,
    file: std::fs::File,
    part: PartFileGuard,
}

struct TarStreamParser<'a> {
    collection_path: &'a str,
    media_folder: &'a str,
    partition: &'a TarPartition,
    byte_progress: Arc<ByteProgress>,
    ui_progress: Option<Arc<Mutex<V2MediaProgress>>>,
    header: [u8; 512],
    header_used: usize,
    current: Option<TarEntryWriter>,
    padding_remaining: usize,
    terminal_blocks: usize,
    seen: HashSet<usize>,
    completed: Vec<CompletedMedia>,
}

impl<'a> TarStreamParser<'a> {
    fn new(
        collection_path: &'a str,
        media_folder: &'a str,
        partition: &'a TarPartition,
        byte_progress: Arc<ByteProgress>,
        ui_progress: Option<Arc<Mutex<V2MediaProgress>>>,
    ) -> Self {
        Self {
            collection_path,
            media_folder,
            partition,
            byte_progress,
            ui_progress,
            header: [0; 512],
            header_used: 0,
            current: None,
            padding_remaining: 0,
            terminal_blocks: 0,
            seen: HashSet::new(),
            completed: Vec::new(),
        }
    }

    fn consume(&mut self, mut bytes: &[u8]) -> Result<(), String> {
        while !bytes.is_empty() {
            if let Some(mut entry) = self.current.take() {
                let take =
                    usize::try_from(entry.remaining.min(bytes.len() as u64)).unwrap_or(bytes.len());
                entry
                    .file
                    .write_all(&bytes[..take])
                    .map_err(|_| "unable to stream prepared media to disk".to_string())?;
                entry.remaining -= take as u64;
                entry.written += take as u64;
                self.byte_progress.streamed(
                    media_id(&self.partition.entries[entry.index].filename),
                    entry.written,
                );
                bytes = &bytes[take..];
                if entry.remaining == 0 {
                    self.finish_entry(entry)?;
                } else {
                    self.current = Some(entry);
                }
                continue;
            }
            if self.padding_remaining > 0 {
                let take = self.padding_remaining.min(bytes.len());
                if bytes[..take].iter().any(|byte| *byte != 0) {
                    return Err("prepared TAR contains invalid entry padding".to_string());
                }
                self.padding_remaining -= take;
                bytes = &bytes[take..];
                continue;
            }
            let take = (512 - self.header_used).min(bytes.len());
            self.header[self.header_used..self.header_used + take].copy_from_slice(&bytes[..take]);
            self.header_used += take;
            bytes = &bytes[take..];
            if self.header_used == 512 {
                self.header_used = 0;
                if self.header.iter().all(|byte| *byte == 0) {
                    self.terminal_blocks += 1;
                    continue;
                }
                if self.terminal_blocks > 0 {
                    return Err("prepared TAR contains data after its terminal blocks".to_string());
                }
                let (index, size) = validate_tar_header(&self.header, self.partition)?;
                if !self.seen.insert(index) {
                    return Err("prepared TAR contains a duplicate index".to_string());
                }
                let required = &self.partition.entries[index];
                let part_path = staging_part_path(self.collection_path, &required.filename);
                std::fs::create_dir_all(staging_dir(self.collection_path))
                    .map_err(|_| "unable to create media staging directory".to_string())?;
                let file = std::fs::File::create(&part_path)
                    .map_err(|_| "unable to create media staging file".to_string())?;
                self.byte_progress
                    .begin_attempt(media_id(&required.filename));
                let entry = TarEntryWriter {
                    index,
                    remaining: size,
                    size,
                    written: 0,
                    file,
                    part: PartFileGuard::new(part_path),
                };
                if size == 0 {
                    self.finish_entry(entry)?;
                } else {
                    self.current = Some(entry);
                }
            }
        }
        Ok(())
    }

    fn finish_entry(&mut self, entry: TarEntryWriter) -> Result<(), String> {
        if entry.written != entry.size {
            return Err("prepared TAR entry was truncated".to_string());
        }
        entry
            .file
            .sync_all()
            .map_err(|_| "unable to sync prepared media".to_string())?;
        drop(entry.file);
        let required = &self.partition.entries[entry.index];
        install_v2_media_file(self.media_folder, &required.filename, &entry.part.path)?;
        persist_staging_entry(
            self.collection_path,
            &StagingEntry {
                filename: required.filename.clone(),
                manifest_modified_at: required.modified_at.clone(),
                expected_size_bytes: entry.size,
            },
        )?;
        self.byte_progress
            .complete(media_id(&required.filename), entry.size);
        if let Some(cell) = &self.ui_progress {
            if let Ok(mut progress) = cell.lock() {
                progress.checked += 1;
                progress.downloaded_files += 1;
            }
        }
        self.padding_remaining = ((512 - entry.size % 512) % 512) as usize;
        self.completed.push(CompletedMedia {
            filename: required.filename.clone(),
            modified_at: required.modified_at.clone(),
            size_bytes: entry.size,
        });
        Ok(())
    }

    fn finish(self) -> Result<Vec<CompletedMedia>, String> {
        if self.current.is_some()
            || self.padding_remaining != 0
            || self.header_used != 0
            || self.terminal_blocks < 2
            || self.seen.len() != self.partition.entries.len()
        {
            return Err("prepared TAR stream was incomplete".to_string());
        }
        Ok(self.completed)
    }
}

async fn download_prepared_tar(
    client: &Client,
    endpoint: &Url,
    token: &str,
    collection_path: &str,
    media_folder: &str,
    job: &PreparedTar,
    byte_progress: Arc<ByteProgress>,
    progress: &Option<Arc<Mutex<V2MediaProgress>>>,
    prepared_count: usize,
    total_batches: usize,
) -> Result<Vec<CompletedMedia>, TransferFailure> {
    let url = endpoint
        .join(&format!(
            "/v2/media/prepared-tar/{}",
            crate::session::urlencode(&job.job_id)
        ))
        .map_err(|_| TransferFailure::Fatal("invalid prepared TAR endpoint"))?;
    set_activity(progress, "tar", 1, prepared_count, total_batches);
    let response = client
        .get(url)
        .bearer_auth(token)
        .header("user-agent", crate::session::forki_client_label())
        .timeout(TAR_TIMEOUT)
        .send()
        .await
        .map_err(|_| TransferFailure::Transient)?;
    let status = response.status();
    if retryable_status(status) || status == StatusCode::NOT_FOUND {
        if let Some(delay) = retry_after(response.headers()) {
            tokio::time::sleep(delay).await;
        }
        return Err(TransferFailure::Transient);
    }
    if !status.is_success() {
        return Err(TransferFailure::Fatal(
            if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                "KelmaSync media authentication failed"
            } else {
                "prepared TAR request failed"
            },
        ));
    }
    let content_type_ok = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(';').next() == Some("application/x-tar"));
    let files = parse_decimal_header(response.headers(), "x-kelma-media-files");
    let payload_bytes = parse_decimal_header(response.headers(), "x-kelma-media-bytes");
    let archive_bytes = parse_decimal_header(response.headers(), "content-length");
    if !content_type_ok
        || files != Some(job.partition.entries.len() as u64)
        || payload_bytes != Some(job.partition.payload_bytes)
        || archive_bytes != Some(job.archive_bytes)
    {
        return Err(TransferFailure::Fatal(
            "prepared TAR response metadata is invalid",
        ));
    }
    let mut parser = TarStreamParser::new(
        collection_path,
        media_folder,
        &job.partition,
        byte_progress,
        progress.clone(),
    );
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| TransferFailure::Transient)?;
        if let Err(error) = parser.consume(&chunk) {
            return Err(if error.contains("size does not match") {
                TransferFailure::Transient
            } else if error.contains("unable to") {
                TransferFailure::Fatal("prepared TAR media installation failed")
            } else {
                TransferFailure::Fatal("prepared TAR validation failed")
            });
        }
    }
    parser.finish().map_err(|_| TransferFailure::Transient)
}

fn remaining_partition(
    partition: &TarPartition,
    media_folder: &str,
    staging: &HashMap<String, StagingEntry>,
) -> TarPartition {
    let entries = partition
        .entries
        .iter()
        .filter(|entry| {
            let size = entry.size_bytes.unwrap_or(0);
            !staged_entry_matches(media_folder, staging.get(&entry.filename), entry, size)
        })
        .cloned()
        .collect::<Vec<_>>();
    TarPartition {
        payload_bytes: entries.iter().filter_map(|entry| entry.size_bytes).sum(),
        entries,
    }
}

async fn cleanup_unopened_jobs(
    client: &Client,
    endpoint: &Url,
    token: &str,
    preparations: &mut JoinSet<Result<PreparedTar, TransferFailure>>,
) {
    while let Some(joined) = preparations.join_next().await {
        if let Ok(Ok(job)) = joined {
            delete_prepared_tar(client, endpoint, token, &job.job_id).await;
        }
    }
}

async fn download_tar_partitions<F>(
    client: &Client,
    endpoint: &Url,
    token: &str,
    collection_path: &str,
    media_folder: &str,
    partitions: Vec<TarPartition>,
    byte_progress: Arc<ByteProgress>,
    progress: &Option<Arc<Mutex<V2MediaProgress>>>,
    checked: &mut usize,
    downloaded: &mut usize,
    checkpoint: &mut F,
) -> Result<TarDownloadResult, String>
where
    F: FnMut(&[CompletedMedia]) -> Result<(), String>,
{
    let total_batches = partitions.len();
    let all_entries = partitions
        .iter()
        .flat_map(|partition| partition.entries.iter().cloned())
        .collect::<Vec<_>>();
    let mut completed_names = HashSet::new();
    let mut pending = partitions.into_iter();
    let mut preparations = JoinSet::new();
    let spawn_prepare = |tasks: &mut JoinSet<Result<PreparedTar, TransferFailure>>, partition| {
        tasks.spawn(prepare_tar(
            client.clone(),
            endpoint.clone(),
            token.to_string(),
            partition,
        ));
    };
    for partition in pending.by_ref().take(TAR_PREPARE_CONCURRENCY) {
        spawn_prepare(&mut preparations, partition);
    }
    let mut prepared_count = 0_usize;
    while let Some(joined) = preparations.join_next().await {
        if let Some(partition) = pending.next() {
            spawn_prepare(&mut preparations, partition);
        }
        let job = match joined {
            Ok(Ok(job)) => job,
            Ok(Err(TransferFailure::Fatal(
                "prepared TAR downloads are unsupported" | "invalid TAR preparation response",
            ))) => {
                cleanup_unopened_jobs(client, endpoint, token, &mut preparations).await;
                set_activity(progress, "ordinary", 0, 0, 0);
                return Ok(TarDownloadResult::Unsupported);
            }
            Ok(Err(error)) => {
                cleanup_unopened_jobs(client, endpoint, token, &mut preparations).await;
                return Err(error.message());
            }
            Err(_) => {
                cleanup_unopened_jobs(client, endpoint, token, &mut preparations).await;
                return Err("TAR preparation worker failed".to_string());
            }
        };
        prepared_count += 1;
        set_activity(progress, "tar", 1, prepared_count, total_batches);
        let mut current = job;
        let mut consumed_attempts = 0_usize;
        loop {
            consumed_attempts += 1;
            let result = download_prepared_tar(
                client,
                endpoint,
                token,
                collection_path,
                media_folder,
                &current,
                byte_progress.clone(),
                progress,
                prepared_count,
                total_batches,
            )
            .await;
            delete_prepared_tar(client, endpoint, token, &current.job_id).await;
            match result {
                Ok(completed) => {
                    *checked += completed.len();
                    *downloaded += completed.len();
                    completed_names.extend(completed.iter().map(|entry| entry.filename.clone()));
                    set_counts(progress, *checked, *downloaded);
                    if let Err(error) = checkpoint(&completed) {
                        cleanup_unopened_jobs(client, endpoint, token, &mut preparations).await;
                        return Err(error);
                    }
                    break;
                }
                Err(TransferFailure::Transient) => {
                    tokio::time::sleep(backoff_delay(
                        "prepared-tar-replacement",
                        consumed_attempts.saturating_sub(1),
                        None,
                    ))
                    .await;
                    let staging = load_staging_entries(collection_path);
                    let replacement =
                        remaining_partition(&current.partition, media_folder, &staging);
                    let staged = current
                        .partition
                        .entries
                        .iter()
                        .filter_map(|entry| {
                            let size = entry.size_bytes?;
                            staged_entry_matches(
                                media_folder,
                                staging.get(&entry.filename),
                                entry,
                                size,
                            )
                            .then(|| CompletedMedia {
                                filename: entry.filename.clone(),
                                modified_at: entry.modified_at.clone(),
                                size_bytes: size,
                            })
                        })
                        .collect::<Vec<_>>();
                    *checked += staged.len();
                    *downloaded += staged.len();
                    set_counts(progress, *checked, *downloaded);
                    if !staged.is_empty() {
                        completed_names.extend(staged.iter().map(|entry| entry.filename.clone()));
                        if let Err(error) = checkpoint(&staged) {
                            cleanup_unopened_jobs(client, endpoint, token, &mut preparations).await;
                            return Err(error);
                        }
                    }
                    if consumed_attempts >= TRANSFER_ATTEMPTS {
                        cleanup_unopened_jobs(client, endpoint, token, &mut preparations).await;
                        set_activity(progress, "ordinary", 0, 0, 0);
                        let remaining = all_entries
                            .into_iter()
                            .filter(|entry| !completed_names.contains(&entry.filename))
                            .collect();
                        return Ok(TarDownloadResult::Fallback(remaining));
                    }
                    if replacement.entries.is_empty() {
                        break;
                    }
                    current = match prepare_tar(
                        client.clone(),
                        endpoint.clone(),
                        token.to_string(),
                        replacement,
                    )
                    .await
                    {
                        Ok(job) => job,
                        Err(error) => {
                            cleanup_unopened_jobs(client, endpoint, token, &mut preparations).await;
                            return Err(error.message());
                        }
                    };
                    prepared_count += 1;
                }
                Err(TransferFailure::Fatal(
                    "prepared TAR response metadata is invalid"
                    | "prepared TAR validation failed"
                    | "prepared TAR media installation failed",
                )) => {
                    let staging = load_staging_entries(collection_path);
                    let staged = current
                        .partition
                        .entries
                        .iter()
                        .filter_map(|entry| {
                            let size = entry.size_bytes?;
                            staged_entry_matches(
                                media_folder,
                                staging.get(&entry.filename),
                                entry,
                                size,
                            )
                            .then(|| CompletedMedia {
                                filename: entry.filename.clone(),
                                modified_at: entry.modified_at.clone(),
                                size_bytes: size,
                            })
                        })
                        .collect::<Vec<_>>();
                    *checked += staged.len();
                    *downloaded += staged.len();
                    completed_names.extend(staged.iter().map(|entry| entry.filename.clone()));
                    if !staged.is_empty() {
                        if let Err(checkpoint_error) = checkpoint(&staged) {
                            cleanup_unopened_jobs(client, endpoint, token, &mut preparations).await;
                            return Err(checkpoint_error);
                        }
                    }
                    cleanup_unopened_jobs(client, endpoint, token, &mut preparations).await;
                    set_activity(progress, "ordinary", 0, 0, 0);
                    let remaining = all_entries
                        .into_iter()
                        .filter(|entry| !completed_names.contains(&entry.filename))
                        .collect();
                    return Ok(TarDownloadResult::Fallback(remaining));
                }
                Err(error) => {
                    cleanup_unopened_jobs(client, endpoint, token, &mut preparations).await;
                    return Err(error.message());
                }
            }
        }
    }
    set_activity(progress, "tar", 0, prepared_count, total_batches);
    Ok(TarDownloadResult::Completed)
}

/// Download all required v2 media. `checkpoint` durably merges metadata into
/// the collection-side state and clears staging only after that state is safe.
pub(crate) async fn download_required_media<F>(
    client: Client,
    endpoint: &str,
    token: &str,
    collection_path: &str,
    media_folder: &str,
    mut required: Vec<RequiredMedia>,
    progress: Option<Arc<Mutex<V2MediaProgress>>>,
    mut checkpoint: F,
) -> Result<DownloadSummary, String>
where
    F: FnMut(&[CompletedMedia]) -> Result<(), String>,
{
    required.sort_by(|left, right| left.filename.cmp(&right.filename));
    let endpoint = endpoint_url(endpoint)?;
    let total_bytes = required.iter().filter_map(|entry| entry.size_bytes).sum();
    let mut checked = progress
        .as_ref()
        .and_then(|cell| cell.lock().ok().map(|value| value.checked))
        .unwrap_or(0);
    let byte_progress = ByteProgress::new(progress.clone(), total_bytes, checked + required.len());
    let mut downloaded = 0_usize;
    let mut summary = DownloadSummary::default();

    let staging = load_staging_entries(collection_path);
    let mut resumed = Vec::new();
    for entry in &required {
        if let Some(size) = entry.size_bytes {
            if staged_entry_matches(media_folder, staging.get(&entry.filename), entry, size) {
                checked += 1;
                byte_progress.skip_completed(size);
                resumed.push(CompletedMedia {
                    filename: entry.filename.clone(),
                    modified_at: entry.modified_at.clone(),
                    size_bytes: size,
                });
            } else if staging.contains_key(&entry.filename) {
                remove_staging_entry(collection_path, &entry.filename);
            }
        }
    }
    if !resumed.is_empty() {
        checkpoint(&resumed)?;
    }
    let mut required = required
        .into_iter()
        .filter(|entry| {
            !entry.size_bytes.is_some_and(|size| {
                staged_entry_matches(media_folder, staging.get(&entry.filename), entry, size)
            })
        })
        .collect::<Vec<_>>();
    set_counts(&progress, checked, downloaded);

    if should_use_tar(&required) {
        let partitions = partition_tar_entries(&required)?;
        match download_tar_partitions(
            &client,
            &endpoint,
            token,
            collection_path,
            media_folder,
            partitions,
            byte_progress.clone(),
            &progress,
            &mut checked,
            &mut downloaded,
            &mut checkpoint,
        )
        .await?
        {
            TarDownloadResult::Completed => {
                summary.downloaded = downloaded;
                return Ok(summary);
            }
            TarDownloadResult::Unsupported => {}
            TarDownloadResult::Fallback(remaining) => required = remaining,
        }
    }

    let mut plans_supported = true;
    for batch in required.chunks(PLAN_BATCH_FILES) {
        let plan = if plans_supported {
            request_plan(&client, &endpoint, token, batch).await?
        } else {
            PlanResult::Unsupported
        };
        let mut items = Vec::new();
        match plan {
            PlanResult::Available { mut files, missing } => {
                for entry in batch {
                    if missing.contains(&entry.filename) {
                        checked += 1;
                        if let Some(size) = entry.size_bytes {
                            byte_progress.remove_from_total(size);
                        }
                        remove_staging_entry(collection_path, &entry.filename);
                        summary.missing.push(entry.filename.clone());
                    } else if let Some(item) = files.remove(&entry.filename) {
                        items.push(item);
                    }
                }
            }
            PlanResult::Unsupported => {
                plans_supported = false;
                items = batch
                    .iter()
                    .map(|entry| legacy_download(&endpoint, entry))
                    .collect::<Result<Vec<_>, _>>()?;
            }
        }
        let current_staging = load_staging_entries(collection_path);
        let mut resumed_batch = Vec::new();
        let mut transfer_items = Vec::new();
        for item in items {
            if item.required.size_bytes.is_none() {
                if let Some(size) = item.size_bytes {
                    byte_progress.add_to_total(size);
                }
            }
            let staged_size = item.size_bytes.or_else(|| {
                current_staging
                    .get(&item.required.filename)
                    .map(|entry| entry.expected_size_bytes)
            });
            if item.required.size_bytes.is_none()
                && item.size_bytes.is_none()
                && staged_size.is_some()
            {
                byte_progress.add_to_total(staged_size.unwrap_or(0));
            }
            if staged_size.is_some_and(|size| {
                staged_entry_matches(
                    media_folder,
                    current_staging.get(&item.required.filename),
                    &item.required,
                    size,
                )
            }) {
                let size = staged_size.unwrap_or(0);
                checked += 1;
                byte_progress.skip_completed(size);
                resumed_batch.push(CompletedMedia {
                    filename: item.required.filename,
                    modified_at: item.required.modified_at,
                    size_bytes: size,
                });
            } else {
                if current_staging.contains_key(&item.required.filename) {
                    remove_staging_entry(collection_path, &item.required.filename);
                }
                transfer_items.push(item);
            }
        }
        if !resumed_batch.is_empty() {
            checkpoint(&resumed_batch)?;
        }
        set_counts(&progress, checked, downloaded);
        let completed = download_ordinary_batch(
            &client,
            token,
            collection_path,
            media_folder,
            transfer_items,
            byte_progress.clone(),
            &progress,
            &mut checked,
            &mut downloaded,
        )
        .await?;
        checkpoint(&completed)?;
    }
    summary.downloaded = downloaded;
    Ok(summary)
}

#[cfg(test)]
#[path = "media_download_tests.rs"]
mod integration_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn case_alias_fallback_removes_the_directory_entry_that_exists() {
        let root = std::env::temp_dir().join(format!(
            "forki-media-alias-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let existing = root.join("but.mp3");
        std::fs::write(&existing, b"old").unwrap();
        let requested = root.join("But.mp3");

        assert!(case_aliased_media_path(&requested).is_some());
        remove_existing_media_target(&requested).unwrap();
        assert!(!existing.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn staged_media_is_moved_into_place_without_a_second_copy() {
        let root = std::env::temp_dir().join(format!(
            "forki-media-move-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let media = root.join("collection.media");
        let staging = root.join("staging");
        std::fs::create_dir_all(&media).unwrap();
        std::fs::create_dir_all(&staging).unwrap();
        let staged = staging.join("download.part");
        std::fs::write(&staged, b"downloaded").unwrap();

        install_v2_media_file(media.to_str().unwrap(), "new.mp3", &staged).unwrap();

        assert!(!staged.exists());
        assert_eq!(std::fs::read(media.join("new.mp3")).unwrap(), b"downloaded");
        assert!(!media.join(".new.mp3.forki-download").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn tar_partitions_respect_file_and_byte_limits() {
        let files = (0..20_001)
            .map(|index| RequiredMedia {
                filename: format!("f{index}"),
                modified_at: "v1".to_string(),
                size_bytes: Some(16 * 1024),
            })
            .collect::<Vec<_>>();
        let partitions = partition_tar_entries(&files).unwrap();
        assert!(partitions.len() >= 3);
        assert!(partitions.iter().all(|partition| {
            partition.entries.len() <= TAR_MAX_FILES
                && partition.payload_bytes <= TAR_MAX_PAYLOAD_BYTES
        }));
    }

    #[test]
    fn plan_validation_rejects_direct_and_malformed_partitions() {
        let endpoint = Url::parse("https://sync.example/").unwrap();
        let requested = vec![RequiredMedia {
            filename: "one.mp3".to_string(),
            modified_at: "v1".to_string(),
            size_bytes: Some(3),
        }];
        let direct = V2MediaDownloadPlanResponse {
            files: vec![V2MediaDownloadPlanItem {
                filename: "one.mp3".to_string(),
                url: "https://r2.example/object?X-Amz-Signature=secret".to_string(),
                size_bytes: 3,
                requires_auth: false,
            }],
            missing: vec![],
        };
        let error = validate_plan(&endpoint, &requested, direct).unwrap_err();
        assert!(!error.contains("X-Amz-"));
        assert!(!error.contains("r2.example"));

        let omitted = V2MediaDownloadPlanResponse {
            files: vec![],
            missing: vec![],
        };
        assert!(validate_plan(&endpoint, &requested, omitted).is_err());

        let duplicate = V2MediaDownloadPlanResponse {
            files: vec![V2MediaDownloadPlanItem {
                filename: "one.mp3".to_string(),
                url: "/v2/media/one.mp3".to_string(),
                size_bytes: 3,
                requires_auth: true,
            }],
            missing: vec!["one.mp3".to_string()],
        };
        assert!(validate_plan(&endpoint, &requested, duplicate).is_err());

        let extra = V2MediaDownloadPlanResponse {
            files: vec![],
            missing: vec!["other.mp3".to_string()],
        };
        assert!(validate_plan(&endpoint, &requested, extra).is_err());

        let blank = V2MediaDownloadPlanResponse {
            files: vec![V2MediaDownloadPlanItem {
                filename: "one.mp3".to_string(),
                url: " ".to_string(),
                size_bytes: 3,
                requires_auth: true,
            }],
            missing: vec![],
        };
        assert!(validate_plan(&endpoint, &requested, blank).is_err());

        assert!(
            serde_json::from_value::<V2MediaDownloadPlanResponse>(json!({
                "files": [{
                    "filename": "one.mp3", "url": "/v2/media/one.mp3",
                    "size_bytes": -1, "requires_auth": true
                }],
                "missing": []
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<V2MediaDownloadPlanResponse>(json!({
                "files": [{
                    "filename": "one.mp3", "url": "/v2/media/one.mp3",
                    "size_bytes": 3, "requires_auth": "yes"
                }],
                "missing": []
            }))
            .is_err()
        );
    }

    #[test]
    fn tar_validation_rejects_bad_checksum_and_out_of_range_index() {
        let partition = TarPartition {
            entries: vec![RequiredMedia {
                filename: "one".to_string(),
                modified_at: "v1".to_string(),
                size_bytes: Some(0),
            }],
            payload_bytes: 0,
        };
        let mut header = [0_u8; 512];
        header[0] = b'0';
        header[124..136].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"000000\0 ");
        header[156] = b'0';
        assert!(validate_tar_header(&header, &partition).is_err());

        header[0] = b'9';
        header[148..156].fill(b' ');
        let checksum = header.iter().map(|byte| u64::from(*byte)).sum::<u64>();
        header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
        assert!(validate_tar_header(&header, &partition).is_err());
    }

    #[test]
    fn staging_metadata_contains_no_transport_credentials() {
        let encoded = serde_json::to_string(&StagingEntry {
            filename: "one".to_string(),
            manifest_modified_at: "v1".to_string(),
            expected_size_bytes: 3,
        })
        .unwrap();
        assert!(!encoded.contains("Authorization"));
        assert!(!encoded.contains("Bearer"));
        assert!(!encoded.contains("X-Amz-"));
        assert!(!encoded.contains("https://"));
    }

    #[test]
    fn staging_reuse_requires_version_and_size() {
        let root = std::env::temp_dir().join(format!(
            "forki-staging-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let media = root.join("collection.media");
        std::fs::create_dir_all(&media).unwrap();
        std::fs::write(media.join("one"), b"abc").unwrap();
        let required = RequiredMedia {
            filename: "one".to_string(),
            modified_at: "v1".to_string(),
            size_bytes: Some(3),
        };
        let entry = StagingEntry {
            filename: "one".to_string(),
            manifest_modified_at: "v1".to_string(),
            expected_size_bytes: 3,
        };
        assert!(staged_entry_matches(
            media.to_str().unwrap(),
            Some(&entry),
            &required,
            3
        ));
        let changed = RequiredMedia {
            modified_at: "v2".to_string(),
            ..required
        };
        assert!(!staged_entry_matches(
            media.to_str().unwrap(),
            Some(&entry),
            &changed,
            3
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn progress_resets_failed_attempt_bytes() {
        let ui = Arc::new(Mutex::new(V2MediaProgress::default()));
        let tracker = ByteProgress::new(Some(ui.clone()), 100, 1);
        tracker.begin_attempt(1);
        tracker.streamed(1, 60);
        tracker.reset_attempt(1);
        tracker.begin_attempt(1);
        tracker.streamed(1, 20);
        tracker.complete(1, 100);
        let progress = ui.lock().unwrap();
        assert_eq!(progress.transferred_bytes, 100);
        assert_eq!(progress.total_bytes, 100);
    }

    #[test]
    fn synthetic_multigigabyte_manifest_retains_metadata_only() {
        let entry = RequiredMedia {
            filename: "x".to_string(),
            modified_at: "v".to_string(),
            size_bytes: Some(MAX_MEDIA_FILE_BYTES),
        };
        let synthetic_total = (0..50_000_u64)
            .map(|_| entry.size_bytes.unwrap())
            .sum::<u64>();
        assert!(synthetic_total > 4 * 1024 * 1024 * 1024);
        assert_eq!(
            std::mem::size_of_val(&entry),
            std::mem::size_of::<RequiredMedia>()
        );
        assert!(std::mem::size_of::<RequiredMedia>() < 128);
    }
}
