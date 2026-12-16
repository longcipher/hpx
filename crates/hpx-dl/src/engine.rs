//! Download engine: central coordinator for download operations.
//!
//! The [`DownloadEngine`] owns download lifecycle, persistence, scheduling,
//! and event fan-out. Use [`EngineBuilder`] to construct one with the desired
//! [`EngineConfig`] and HTTP client.

use std::{
    collections::HashMap as StdHashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use parking_lot::Mutex;
use scc::HashMap;
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[cfg(feature = "sqlite")]
use crate::storage::SqliteStorage;
use crate::{
    CompositeLimiter, DownloadState, SegmentDownloader, SpeedLimiter,
    checksum::verify_checksum,
    error::DownloadError,
    event::EventBroadcaster,
    persistence::PersistenceHandle,
    queue::{PriorityQueue, QueueEntry},
    segment::{
        MAX_SEGMENTS, RemoteInfo, ResumeState, SegmentProgressUpdate, calculate_segments,
        probe_remote_with_headers, resume_state_from_segments,
    },
    storage::{DownloadRecord, SegmentState, SegmentStatus, Storage},
    types::{DownloadEvent, DownloadId, DownloadRequest, DownloadStatus},
};

/// Default delay before the first scheduler pass when the engine is idle.
///
/// The library default stays conservative for callers that enqueue many
/// downloads in a tight loop. One-off consumers such as `hpx-cli dl` override
/// it to 5 ms, which removed a visible ~43 ms stall from a measured 32 MiB
/// single download (119 ms -> 76 ms) while still batching back-to-back adds.
const SCHEDULER_IDLE_COALESCE_DELAY: Duration = Duration::from_millis(50);

/// Redirect limit for the clients the engine builds itself.
///
/// hpx clients follow no redirects by default, but download links commonly
/// redirect to a CDN (GitHub release assets answer with a 302), so the probe
/// and the segment requests must follow them to reach the file.
const MAX_REDIRECTS: usize = 10;

/// Configuration for the download engine.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct EngineConfig {
    /// Maximum number of concurrent downloads.
    pub max_concurrent_downloads: usize,
    /// Maximum connections per single download.
    pub max_connections_per_download: usize,
    /// Minimum segment size in bytes for splitting downloads.
    pub min_segment_size: u64,
    /// Global speed limit in bytes per second. `None` means unlimited.
    pub global_speed_limit: Option<u64>,
    /// Maximum retry attempts per download.
    pub retry_max_attempts: u32,
    /// Initial delay before first retry.
    pub retry_initial_delay: Duration,
    /// Maximum delay between retries.
    pub retry_max_delay: Duration,
    /// Jitter factor for retry backoff (0.0–1.0).
    pub retry_jitter: f64,
    /// Path to the storage database file.
    ///
    /// Defaults to `$XDG_DATA_HOME/hpx-dl/downloads.db` (or
    /// `~/.local/share/hpx-dl/downloads.db` when `XDG_DATA_HOME` is unset).
    /// Falls back to `./hpx-dl.db` if the home directory cannot be determined.
    pub storage_path: PathBuf,
    /// Coalescing delay the scheduler waits when starting from idle, to batch
    /// rapid successive `add()` calls into a single scheduling pass.
    pub scheduler_coalesce_delay: Duration,
    /// Timeout for the HEAD probe request that discovers remote file metadata.
    ///
    /// Defaults to 30 seconds. If the server does not respond within this
    /// window the download fails with [`DownloadError::Timeout`].
    pub probe_timeout: Duration,
    /// Per-segment idle timeout: maximum time to wait between consecutive
    /// stream chunks before declaring the connection stalled.
    ///
    /// `None` (the default) disables the idle timeout, relying on the
    /// underlying client's TCP-level timeouts. Set to a `Some(duration)` to
    /// detect stalled downloads proactively.
    pub segment_idle_timeout: Option<Duration>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            max_concurrent_downloads: 5,
            max_connections_per_download: 5,
            min_segment_size: 1024 * 1024,
            global_speed_limit: None,
            retry_max_attempts: 3,
            retry_initial_delay: Duration::from_secs(1),
            retry_max_delay: Duration::from_secs(30),
            retry_jitter: 0.25,
            storage_path: default_storage_path(),
            scheduler_coalesce_delay: SCHEDULER_IDLE_COALESCE_DELAY,
            probe_timeout: Duration::from_secs(30),
            segment_idle_timeout: None,
        }
    }
}

impl EngineConfig {
    /// Reject configurations that would break scheduling or backoff.
    ///
    /// The fields are public and settable directly, so validation runs at
    /// [`EngineBuilder::build`] time rather than in each setter.
    pub(crate) fn validate(&self) -> Result<(), DownloadError> {
        if self.max_concurrent_downloads == 0 {
            return Err(DownloadError::InvalidConfiguration(
                "max_concurrent_downloads must be greater than zero".into(),
            ));
        }
        if self.max_connections_per_download == 0 {
            return Err(DownloadError::InvalidConfiguration(
                "max_connections_per_download must be greater than zero".into(),
            ));
        }
        if self.max_connections_per_download > MAX_SEGMENTS {
            return Err(DownloadError::InvalidConfiguration(format!(
                "max_connections_per_download must not exceed {MAX_SEGMENTS}"
            )));
        }
        if !self.retry_jitter.is_finite() || !(0.0..=1.0).contains(&self.retry_jitter) {
            return Err(DownloadError::InvalidConfiguration(
                "retry_jitter must be a finite value in 0.0..=1.0".into(),
            ));
        }
        Ok(())
    }
}

/// Fluent builder for [`DownloadEngine`].
#[derive(Default)]
pub struct EngineBuilder {
    client: Option<hpx::Client>,
    config: EngineConfig,
    storage: Option<Arc<dyn Storage>>,
}

impl std::fmt::Debug for EngineBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineBuilder")
            .field("client", &self.client.as_ref().map(|_| "Client"))
            .field("config", &self.config)
            .field("storage", &self.storage.as_ref().map(|_| "Storage"))
            .finish()
    }
}

impl EngineBuilder {
    /// Create a new builder with default configuration.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the HTTP client.
    #[must_use]
    pub fn client(mut self, client: hpx::Client) -> Self {
        self.client = Some(client);
        self
    }

    /// Replace the full engine configuration.
    #[must_use]
    pub fn config(mut self, config: EngineConfig) -> Self {
        self.config = config;
        self
    }

    /// Inject a custom storage backend.
    #[must_use]
    pub fn storage(mut self, storage: Arc<dyn Storage>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Set the maximum number of concurrent downloads.
    #[must_use]
    pub const fn max_concurrent(mut self, n: usize) -> Self {
        self.config.max_concurrent_downloads = n;
        self
    }

    /// Set the maximum connections per download.
    #[must_use]
    pub const fn max_connections(mut self, n: usize) -> Self {
        self.config.max_connections_per_download = n;
        self
    }

    /// Set the minimum segment size used to split downloads.
    #[must_use]
    pub const fn min_segment_size(mut self, bytes: u64) -> Self {
        self.config.min_segment_size = bytes;
        self
    }

    /// Set the global speed limit in bytes per second. `None` for unlimited.
    #[must_use]
    pub const fn speed_limit(mut self, limit: Option<u64>) -> Self {
        self.config.global_speed_limit = limit;
        self
    }

    /// Set the maximum number of retry attempts per download.
    #[must_use]
    pub const fn retry_max_attempts(mut self, n: u32) -> Self {
        self.config.retry_max_attempts = n;
        self
    }

    /// Set the scheduler idle coalesce delay. When the scheduler starts from
    /// idle (no active tasks, all permits available), it waits this duration
    /// before popping from the queue, to batch rapid successive `add()` calls.
    #[must_use]
    pub const fn scheduler_coalesce_delay(mut self, delay: Duration) -> Self {
        self.config.scheduler_coalesce_delay = delay;
        self
    }

    /// Set the HEAD probe timeout. If the server does not respond within
    /// this duration, the download fails with [`DownloadError::Timeout`].
    #[must_use]
    pub const fn probe_timeout(mut self, timeout: Duration) -> Self {
        self.config.probe_timeout = timeout;
        self
    }

    /// Set the per-segment idle timeout. When `Some`, a segment download is
    /// aborted if no data arrives for the given duration, detecting stalled
    /// connections. `None` disables the idle timeout.
    #[must_use]
    pub const fn segment_idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.config.segment_idle_timeout = timeout;
        self
    }

    /// Set the storage database path.
    #[must_use]
    pub fn storage_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.config.storage_path = path.into();
        self
    }

    /// Build the [`DownloadEngine`].
    ///
    /// If no client was provided, a default `hpx::Client` that follows up to
    /// 10 redirects is constructed. A provided client is used as is.
    pub fn build(self) -> Result<DownloadEngine, DownloadError> {
        self.config.validate()?;
        let client = match self.client {
            Some(client) => client,
            None => hpx::Client::builder()
                .redirect(hpx::redirect::Policy::limited(MAX_REDIRECTS))
                .build()?,
        };
        let events = Arc::new(EventBroadcaster::new(256));
        let downloads = Arc::new(HashMap::new());
        let config = self.config;
        let (storage, legacy_records) = build_storage_backend(&config.storage_path, self.storage)?;

        // Create PersistenceHandle first so all storage I/O goes through its
        // dedicated worker thread instead of spawning ad-hoc runtimes.
        let persistence = Arc::new(PersistenceHandle::start(Arc::clone(&storage))?);

        // Migrate legacy snapshot records (if any) through the persistence handle.
        if let Some(records) = legacy_records {
            for record in &records {
                persistence.upsert(record.clone())?;
            }
        }

        for mut record in persistence.list()? {
            if is_active_state(record.state) || record.state == DownloadState::Queued {
                record.state = DownloadState::Paused;
                record.last_error = None;
                record.updated_at = current_timestamp();
                persistence.upsert(record.clone())?;
            }

            let _ = downloads.insert_sync(record.id, DownloadEntry::from_record(record));
        }

        let inner = Arc::new(EngineInner {
            client,
            config: config.clone(),
            events,
            downloads,
            queue: Mutex::new(PriorityQueue::new()),
            active_tasks: Mutex::new(StdHashMap::new()),
            scheduler_running: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            shutdown_started: AtomicBool::new(false),
            concurrency: Arc::new(Semaphore::new(config.max_concurrent_downloads.max(1))),
            global_limiter: config.global_speed_limit.map(SpeedLimiter::depleted),
            persistence,
        });

        Ok(DownloadEngine { inner })
    }
}

/// Internal state for a tracked download.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DownloadEntry {
    /// The original request.
    request: DownloadRequest,
    /// Current state.
    state: DownloadState,
    /// Bytes downloaded so far.
    bytes_downloaded: u64,
    /// Total bytes if known (from HEAD probe).
    total_bytes: Option<u64>,
    /// ETag from the most recent successful probe.
    etag: Option<String>,
    /// Last-Modified from the most recent successful probe.
    last_modified: Option<String>,
    /// Last failure recorded for this download.
    last_error: Option<String>,
    /// Per-segment completion state used for resume.
    segments: Vec<SegmentState>,
    /// Unix timestamp (seconds) when the entry was created.
    #[serde(default = "current_timestamp")]
    created_at: i64,
    /// Unix timestamp (seconds) when the entry was last updated.
    #[serde(default = "current_timestamp")]
    updated_at: i64,
}

#[cfg(feature = "sqlite")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedDownload {
    id: DownloadId,
    entry: DownloadEntry,
}

impl DownloadEntry {
    fn new(request: DownloadRequest) -> Self {
        let now = current_timestamp();
        Self {
            request,
            state: DownloadState::Queued,
            bytes_downloaded: 0,
            total_bytes: None,
            etag: None,
            last_modified: None,
            last_error: None,
            segments: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }

    fn from_record(record: DownloadRecord) -> Self {
        Self {
            request: record.request,
            state: record.state,
            bytes_downloaded: record.bytes_downloaded,
            total_bytes: record.content_length,
            etag: record.etag,
            last_modified: record.last_modified,
            last_error: record.last_error,
            segments: record.segments,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }

    fn to_record(&self, id: DownloadId) -> DownloadRecord {
        DownloadRecord {
            id,
            request: self.request.clone(),
            state: self.state,
            etag: self.etag.clone(),
            last_modified: self.last_modified.clone(),
            content_length: self.total_bytes,
            bytes_downloaded: self.bytes_downloaded,
            last_error: self.last_error.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
            segments: self.segments.clone(),
        }
    }

    fn touch(&mut self) {
        self.updated_at = current_timestamp();
    }
}

/// RAII guard ensuring a download task's entry is removed from
/// `active_tasks` and the scheduler is re-triggered when the task ends —
/// whether by normal completion, panic, or abort.
///
/// This prevents the `active_tasks` map from leaking entries when a spawned
/// download task fails unexpectedly. The guard is moved into the task body
/// so its [`Drop`] implementation runs in all exit paths.
struct TaskGuard {
    inner: Arc<EngineInner>,
    id: DownloadId,
}

impl TaskGuard {
    const fn new(inner: Arc<EngineInner>, id: DownloadId) -> Self {
        Self { inner, id }
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.inner.active_tasks.lock().remove(&self.id);
        // Avoid spawning fresh scheduler work while the engine is shutting
        // down: the shutdown path aborts tasks and pauses downloads, so any
        // re-trigger would race with teardown.
        if !self.inner.shutting_down.load(Ordering::Acquire) {
            self.inner.trigger_scheduler();
        }
    }
}

struct EngineInner {
    client: hpx::Client,
    config: EngineConfig,
    events: Arc<EventBroadcaster>,
    downloads: Arc<HashMap<DownloadId, DownloadEntry>>,
    queue: Mutex<PriorityQueue>,
    active_tasks: Mutex<StdHashMap<DownloadId, tokio::task::JoinHandle<()>>>,
    scheduler_running: AtomicBool,
    /// Set to `true` at the start of [`EngineInner::shutdown`]. Prevents the
    /// [`TaskGuard`] from re-triggering the scheduler (and spawning new work)
    /// while the engine is tearing down.
    shutting_down: AtomicBool,
    /// Ensures `shutdown()` runs exactly once, whether it is triggered
    /// explicitly or by `Drop`.
    shutdown_started: AtomicBool,
    concurrency: Arc<Semaphore>,
    global_limiter: Option<SpeedLimiter>,
    persistence: Arc<PersistenceHandle>,
}

impl std::fmt::Debug for EngineInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineInner")
            .field("client", &"Client")
            .field("config", &self.config)
            .field("events", &self.events)
            .field("active_tasks", &self.active_tasks.lock().len())
            .finish_non_exhaustive()
    }
}

impl EngineInner {
    fn entry_snapshot(&self, id: DownloadId) -> Result<DownloadEntry, DownloadError> {
        self.downloads
            .read_sync(&id, |_, entry| entry.clone())
            .ok_or(DownloadError::NotFound(id.0))
    }

    /// Atomically update a download entry, persist it, and return the snapshot.
    ///
    /// Uses `update_sync` on the concurrent map to avoid TOCTOU races between
    /// snapshot-read and replace-write. The persist call happens after the
    /// atomic update, reading back the updated entry for consistency.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    async fn update_entry<F>(
        &self,
        id: DownloadId,
        modify: F,
    ) -> Result<DownloadEntry, DownloadError>
    where
        F: FnOnce(&mut DownloadEntry),
    {
        let entry = self
            .downloads
            .update_sync(&id, |_, entry| {
                modify(entry);
                entry.touch();
                entry.clone()
            })
            .ok_or(DownloadError::NotFound(id.0))?;
        let record = entry.to_record(id);
        Arc::clone(&self.persistence).upsert_async(record).await?;
        Ok(entry)
    }

    async fn transition_state(
        &self,
        id: DownloadId,
        state: DownloadState,
    ) -> Result<(), DownloadError> {
        // Validate the transition inside the atomic update so concurrent
        // pause/remove cannot slip a state change in between check and write.
        let mut rejected_from: Option<DownloadState> = None;
        // `update_sync` returns `Option<R>` where `R` is the closure's return
        // type (`Option<DownloadEntry>` here); `None` from the outer wrapper
        // means the key was absent, while an inner `None` means rejected.
        let updated = self.downloads.update_sync(&id, |_, entry| {
            if !is_valid_transition(entry.state, state) {
                rejected_from = Some(entry.state);
                return None;
            }
            entry.state = state;
            if state != DownloadState::Failed {
                entry.last_error = None;
            }
            entry.touch();
            Some(entry.clone())
        });

        let inner = match updated {
            Some(inner) => inner,
            None => return Err(DownloadError::NotFound(id.0)),
        };
        let entry = if let Some(entry) = inner {
            entry
        } else {
            let actual = rejected_from.unwrap_or(state);
            return Err(DownloadError::InvalidState {
                expected: state.to_string(),
                actual: actual.to_string(),
            });
        };

        let record = entry.to_record(id);
        Arc::clone(&self.persistence).upsert_async(record).await?;

        let _ = self.events.emit(DownloadEvent::StateChanged {
            id,
            state: entry.state,
        });
        Ok(())
    }

    async fn update_after_probe(
        &self,
        id: DownloadId,
        remote: &RemoteInfo,
        segment_states: Vec<SegmentState>,
        bytes_downloaded: u64,
    ) -> Result<(), DownloadError> {
        self.update_entry(id, |entry| {
            entry.total_bytes = remote.content_length;
            entry.bytes_downloaded = bytes_downloaded;
            entry.etag.clone_from(&remote.etag);
            entry.last_modified.clone_from(&remote.last_modified);
            entry.last_error = None;
            entry.segments = segment_states;
        })
        .await?;
        Ok(())
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn record_progress(&self, id: DownloadId, delta: u64) -> Result<(), DownloadError> {
        let mut total = None;
        let mut downloaded = None;
        let updated = self.downloads.update_sync(&id, |_, entry| {
            entry.bytes_downloaded = entry.bytes_downloaded.saturating_add(delta);
            entry.touch();
            total = entry.total_bytes;
            downloaded = Some(entry.bytes_downloaded);
        });
        if updated.is_none() {
            return Err(DownloadError::NotFound(id.0));
        }
        let _ = self.events.emit(DownloadEvent::Progress {
            id,
            downloaded: downloaded.unwrap_or(0),
            total,
        });
        Ok(())
    }

    async fn mark_segment_completed(
        &self,
        id: DownloadId,
        index: u32,
        bytes_downloaded: u64,
    ) -> Result<(), DownloadError> {
        self.update_entry(id, |entry| {
            if let Some(segment) = entry.segments.get_mut(index as usize) {
                segment.state = SegmentStatus::Completed;
                segment.bytes_downloaded = bytes_downloaded;
            }
        })
        .await?;
        Ok(())
    }

    /// Mark a segment as actively downloading.
    ///
    /// Updates only the in-memory state to avoid a full persistence round-trip on
    /// every segment start; the `Completed`/`Failed` transitions persist explicitly.
    fn mark_segment_downloading(&self, id: DownloadId, index: u32) -> Result<(), DownloadError> {
        self.downloads
            .update_sync(&id, |_, entry| {
                if let Some(segment) = entry.segments.get_mut(index as usize)
                    && segment.state != SegmentStatus::Completed
                {
                    segment.state = SegmentStatus::Downloading;
                }
                entry.touch();
            })
            .ok_or(DownloadError::NotFound(id.0))?;
        Ok(())
    }

    /// Mark a segment as failed after exhausting its retries, persisting the state
    /// so a later resume can skip completed segments and re-attempt failed ones.
    async fn mark_segment_failed(
        &self,
        id: DownloadId,
        index: u32,
        error: &str,
    ) -> Result<(), DownloadError> {
        self.update_entry(id, |entry| {
            if let Some(segment) = entry.segments.get_mut(index as usize)
                && segment.state != SegmentStatus::Completed
            {
                segment.state = SegmentStatus::Failed;
                entry.last_error = Some(error.to_string());
            }
        })
        .await?;
        Ok(())
    }

    /// Forget all segment progress after the assembled file failed its checksum.
    ///
    /// Segments are persisted as `Completed` as they finish, before the whole
    /// file can be verified. Keeping them would make every resume and mirror
    /// failover skip all segments and fail the same checksum again, forever;
    /// with no completed segment left, the next attempt starts fresh and
    /// truncates the file.
    async fn reset_segments(&self, id: DownloadId) -> Result<(), DownloadError> {
        self.update_entry(id, |entry| {
            entry.bytes_downloaded = 0;
            for segment in &mut entry.segments {
                segment.state = SegmentStatus::Pending;
                segment.bytes_downloaded = 0;
            }
        })
        .await?;
        Ok(())
    }

    /// Apply a segment progress update, routing each variant to its state transition.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    async fn apply_segment_update(&self, id: DownloadId, update: SegmentProgressUpdate) {
        match update {
            SegmentProgressUpdate::Started { index } => {
                let _ = self.mark_segment_downloading(id, index);
            }
            SegmentProgressUpdate::Completed {
                index,
                bytes_downloaded,
            } => {
                let _ = self
                    .mark_segment_completed(id, index, bytes_downloaded)
                    .await;
            }
            SegmentProgressUpdate::Failed { index, error } => {
                // NOTE: per-segment retry re-queue into the scheduler is a future
                // enhancement; for now the failed segment is recorded so a resume
                // can re-attempt only the non-completed segments instead of the
                // whole file.
                let _ = self.mark_segment_failed(id, index, &error).await;
            }
        }
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    async fn complete_download(&self, id: DownloadId, bytes: u64) -> Result<(), DownloadError> {
        let mut completed = None;
        let found = self.downloads.update_sync(&id, |_, entry| {
            // Transitioning into `Completed` must go through the state
            // machine: entries that are paused or already terminal are never
            // silently overwritten.
            if is_valid_transition(entry.state, DownloadState::Completed) {
                entry.state = DownloadState::Completed;
                entry.bytes_downloaded = bytes;
                entry.last_error = None;
                for segment in &mut entry.segments {
                    segment.state = SegmentStatus::Completed;
                    segment.bytes_downloaded = segment.end - segment.start + 1;
                }
                entry.touch();
                completed = Some(entry.clone());
            }
        });
        if found.is_none() {
            return Err(DownloadError::NotFound(id.0));
        }

        if let Some(entry) = completed {
            let record = entry.to_record(id);
            Arc::clone(&self.persistence).upsert_async(record).await?;
            let _ = self.events.emit(DownloadEvent::Completed { id });
        }
        Ok(())
    }

    async fn fail_download(
        &self,
        id: DownloadId,
        error: &DownloadError,
    ) -> Result<(), DownloadError> {
        let message = error.to_string();
        let mut failed = None;
        let found = self.downloads.update_sync(&id, |_, entry| {
            // Same state-machine discipline as `complete_download`: paused or
            // terminal entries are left untouched.
            if is_valid_transition(entry.state, DownloadState::Failed) {
                entry.state = DownloadState::Failed;
                entry.last_error = Some(message.clone());
                entry.touch();
                failed = Some(entry.clone());
            }
        });
        if found.is_none() {
            return Err(DownloadError::NotFound(id.0));
        }

        if let Some(entry) = failed {
            let record = entry.to_record(id);
            Arc::clone(&self.persistence).upsert_async(record).await?;
            let _ = self
                .events
                .emit(DownloadEvent::Failed { id, error: message });
        }
        Ok(())
    }

    async fn requeue(&self, id: DownloadId) -> Result<(), DownloadError> {
        // Validate the state and update atomically to avoid TOCTOU races:
        // only `Paused` and `Failed` downloads can be re-queued. The flag
        // records whether the transition actually happened — re-reading the
        // entry afterwards cannot distinguish "re-queued" from "was already
        // queued", which would silently push a second queue entry for a
        // download that is already scheduled.
        let mut requeued = false;
        let updated = self.downloads.update_sync(&id, |_, entry| {
            if entry.state != DownloadState::Paused && entry.state != DownloadState::Failed {
                return;
            }
            entry.state = DownloadState::Queued;
            entry.last_error = None;
            entry.touch();
            requeued = true;
        });
        if updated.is_none() {
            return Err(DownloadError::NotFound(id.0));
        }
        if !requeued {
            let entry = self.entry_snapshot(id)?;
            return Err(DownloadError::InvalidState {
                expected: "paused or failed".to_string(),
                actual: entry.state.to_string(),
            });
        }

        let entry = self.entry_snapshot(id)?;
        let request = entry.request.clone();
        let priority = request.priority;
        Arc::clone(&self.persistence)
            .upsert_async(entry.to_record(id))
            .await?;

        self.queue
            .lock()
            .push(QueueEntry::new(id, priority, request, 0));

        let _ = self.events.emit(DownloadEvent::StateChanged {
            id,
            state: DownloadState::Queued,
        });
        Ok(())
    }

    async fn pause_download(&self, id: DownloadId) -> Result<(), DownloadError> {
        self.queue.lock().remove(id);

        if let Some(handle) = self.active_tasks.lock().remove(&id) {
            handle.abort();
        }

        // Atomically validate state and transition to avoid TOCTOU races
        // with concurrent progress updates.
        let mut transitioned = false;
        let mut already_paused = false;
        let updated = self.downloads.update_sync(&id, |_, entry| {
            match entry.state {
                DownloadState::Queued | DownloadState::Connecting | DownloadState::Downloading => {
                    entry.state = DownloadState::Paused;
                    entry.last_error = None;
                    entry.touch();
                    transitioned = true;
                }
                DownloadState::Paused => {
                    already_paused = true;
                    transitioned = true;
                }
                DownloadState::Completed | DownloadState::Failed => {
                    // Cannot pause from terminal states.
                    transitioned = false;
                }
            }
        });
        if updated.is_none() {
            return Err(DownloadError::NotFound(id.0));
        }
        if !transitioned {
            let entry = self.entry_snapshot(id)?;
            return Err(DownloadError::InvalidState {
                expected: "queued, connecting, or downloading".to_string(),
                actual: entry.state.to_string(),
            });
        }

        // Already paused — no state change, skip persist/emit.
        if already_paused {
            return Ok(());
        }

        let entry = self.entry_snapshot(id)?;
        Arc::clone(&self.persistence)
            .upsert_async(entry.to_record(id))
            .await?;
        let _ = self.events.emit(DownloadEvent::StateChanged {
            id,
            state: DownloadState::Paused,
        });
        Ok(())
    }

    async fn remove_download(&self, id: DownloadId) -> Result<(), DownloadError> {
        let _ = self.entry_snapshot(id)?;

        self.queue.lock().remove(id);

        if let Some(handle) = self.active_tasks.lock().remove(&id) {
            handle.abort();
        }

        Arc::clone(&self.persistence).delete_async(id).await?;

        let removed = self.downloads.remove_sync(&id);
        if removed.is_none() {
            return Err(DownloadError::NotFound(id.0));
        }

        let _ = self.events.emit(DownloadEvent::Removed { id });
        Ok(())
    }

    fn trigger_scheduler(self: &Arc<Self>) {
        if self
            .scheduler_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let inner = Arc::clone(self);
        tokio::spawn(async move {
            inner.scheduler_loop().await;
        });
    }

    async fn scheduler_loop(self: Arc<Self>) {
        if self.should_coalesce_idle_start() {
            tokio::time::sleep(self.config.scheduler_coalesce_delay).await;
        }

        loop {
            let permit = match Arc::clone(&self.concurrency).try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => break,
            };

            let next = self.queue.lock().pop();
            let Some(entry) = next else {
                drop(permit);
                break;
            };

            let state = self.downloads.read_sync(&entry.id, |_, item| item.state);
            let Some(state) = state else {
                // Entry was removed between queueing and scheduling; skip it.
                tracing::debug!(
                    id = %entry.id.0,
                    "skipping dequeued entry: no longer in registry"
                );
                drop(permit);
                continue;
            };
            if state != DownloadState::Queued {
                drop(permit);
                continue;
            }

            self.spawn_download(entry, permit);
        }

        // CAS loop: atomically release the scheduler lock, but re-enter if
        // new work arrived between our last pop and now.
        loop {
            // Try to transition from running → not-running.
            if self
                .scheduler_running
                .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                // Someone else set it to true (a concurrent add() called
                // trigger_scheduler), so they own the scheduler now.
                return;
            }

            // We hold the lock. Check if more work arrived.
            let has_work =
                !self.queue.lock().is_empty() && self.concurrency.available_permits() > 0;
            if !has_work {
                return;
            }

            // Re-acquire the scheduler slot. If this fails, another
            // trigger_scheduler() already started a new loop.
            if self
                .scheduler_running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }

            // We re-acquired — loop back to process the queued work.
        }
    }

    fn spawn_download(self: &Arc<Self>, queue_entry: QueueEntry, permit: OwnedSemaphorePermit) {
        let id = queue_entry.id;
        let request = queue_entry.request;
        let inner = Arc::clone(self);
        // The guard is moved into the spawned task so its `Drop` runs on
        // normal completion, panic, or abort — guaranteeing the entry is
        // removed from `active_tasks` and the scheduler is re-triggered.
        let guard = TaskGuard::new(Arc::clone(&inner), id);
        let handle = tokio::spawn(async move {
            let _permit = permit;
            let _guard = guard;
            Arc::clone(&inner).execute_download(id, request).await;
        });

        self.active_tasks.lock().insert(id, handle);

        // Re-check after registration: pause()/remove() may have run between
        // the scheduler's pop and this insertion. If the download is no
        // longer schedulable (paused or removed), the just-spawned task must
        // be aborted; otherwise, if the task already ended and its
        // `TaskGuard::drop` ran before the insert above, a stale
        // `JoinHandle` would leak into `active_tasks`.
        let schedulable = self
            .downloads
            .read_sync(&id, |_, entry| {
                matches!(
                    entry.state,
                    DownloadState::Queued | DownloadState::Connecting | DownloadState::Downloading
                )
            })
            .unwrap_or(false);
        if !schedulable && let Some(handle) = self.active_tasks.lock().remove(&id) {
            handle.abort();
        }
    }

    fn should_coalesce_idle_start(&self) -> bool {
        self.active_tasks.lock().is_empty()
            && self.concurrency.available_permits() == self.config.max_concurrent_downloads.max(1)
    }

    async fn execute_download(self: Arc<Self>, id: DownloadId, request: DownloadRequest) {
        let candidate_urls = std::iter::once(request.url.clone()).chain(request.mirrors.clone());
        let mut last_error = None;

        for candidate_url in candidate_urls {
            match self
                .download_from_candidate(id, &request, &candidate_url)
                .await
            {
                Ok(()) => return,
                Err(error) => last_error = Some(error),
            }
        }

        if let Some(error) = last_error {
            let _ = self.fail_download(id, &error).await;
        }
    }

    async fn download_from_candidate(
        &self,
        id: DownloadId,
        request: &DownloadRequest,
        candidate_url: &str,
    ) -> Result<(), DownloadError> {
        self.transition_state(id, DownloadState::Connecting).await?;

        let client = build_client(&self.client, request.proxy.as_ref())?;
        let probe = probe_remote_with_headers(&client, candidate_url, &request.headers);
        let remote = tokio::time::timeout(self.config.probe_timeout, probe)
            .await
            .map_err(|_| DownloadError::Timeout(self.config.probe_timeout))??;
        // A missing Content-Length (chunked responses, proxies that strip the
        // header) means the size is genuinely unknown. Treating it as 0 would
        // silently produce an empty file marked Completed.
        let Some(total_bytes) = remote.content_length else {
            return Err(DownloadError::UnknownContentLength);
        };
        let max_connections = request
            .max_connections
            .unwrap_or(self.config.max_connections_per_download)
            .max(1);
        let effective_connections = if remote.accept_ranges {
            max_connections
        } else {
            1
        };
        let segments = calculate_segments(
            total_bytes,
            effective_connections,
            self.config.min_segment_size,
        );

        let resume_state = self.resume_state(id, &remote, &segments)?;
        let segment_states = build_segment_states(&segments, &resume_state);
        let bytes_completed = bytes_completed(&segment_states);
        self.update_after_probe(id, &remote, segment_states, bytes_completed)
            .await?;

        validate_download_path(&request.destination)?;
        ensure_destination_parent(&request.destination).await?;

        if total_bytes == 0 {
            tokio::fs::File::create(&request.destination).await?;
            if let Some(checksum) = &request.checksum {
                verify_checksum(checksum, &request.destination).await?;
            }
            self.complete_download(id, 0).await?;
            return Ok(());
        }

        self.transition_state(id, DownloadState::Downloading)
            .await?;
        let _ = self.events.emit(DownloadEvent::Started { id });
        if bytes_completed > 0 {
            let _ = self.events.emit(DownloadEvent::Progress {
                id,
                downloaded: bytes_completed,
                total: remote.content_length,
            });
        }

        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel(128);
        let (segment_tx, mut segment_rx) = tokio::sync::mpsc::unbounded_channel();

        let limiter = CompositeLimiter::new(
            self.global_limiter.clone(),
            request.speed_limit.map(SpeedLimiter::depleted),
        );

        // `client` already carries the request's proxy, and it is the client
        // the probe used: segment requests must follow the same redirects.
        let mut downloader = SegmentDownloader::new(
            client,
            candidate_url.to_string(),
            segments.clone(),
            request.destination.clone(),
        );

        downloader = downloader
            .with_retry_config(
                request
                    .retry_max_attempts
                    .unwrap_or(self.config.retry_max_attempts),
                self.config.retry_initial_delay,
                self.config.retry_max_delay,
                self.config.retry_jitter,
            )
            .with_headers(request.headers.clone())
            .with_limiter(limiter)
            .with_segment_updates(segment_tx)
            .with_idle_timeout(self.config.segment_idle_timeout);

        let download_result = downloader.download_with_resume(resume_state, Some(progress_tx));
        tokio::pin!(download_result);

        loop {
            tokio::select! {
                result = &mut download_result => {
                    while let Ok(update) = segment_rx.try_recv() {
                        self.apply_segment_update(id, update).await;
                    }

                    match result {
                        Ok(bytes) => {
                            if let Some(checksum) = &request.checksum
                                && let Err(error) =
                                    verify_checksum(checksum, &request.destination).await
                            {
                                if matches!(error, DownloadError::ChecksumMismatch { .. }) {
                                    self.reset_segments(id).await?;
                                }
                                return Err(error);
                            }
                            self.complete_download(id, bytes_completed.saturating_add(bytes))
                                .await?;
                            return Ok(());
                        }
                        Err(error) => {
                            return Err(error);
                        }
                    }
                }
                maybe_delta = progress_rx.recv() => {
                    if let Some(delta) = maybe_delta {
                        let _ = self.record_progress(id, delta);
                    }
                }
                maybe_update = segment_rx.recv() => {
                    if let Some(update) = maybe_update {
                        self.apply_segment_update(id, update).await;
                    }
                }
            }
        }
    }

    fn resume_state(
        &self,
        id: DownloadId,
        remote: &RemoteInfo,
        segments: &[crate::segment::SegmentRange],
    ) -> Result<ResumeState, DownloadError> {
        let Some(entry) = self.downloads.read_sync(&id, |_, entry| entry.clone()) else {
            return Err(DownloadError::NotFound(id.0));
        };

        let file_exists = entry.request.destination.exists();
        if !file_exists || entry.segments.is_empty() || entry.segments.len() != segments.len() {
            return Ok(ResumeState::Fresh);
        }

        Ok(resume_state_from_segments(
            &entry.etag,
            &entry.last_modified,
            &remote.etag,
            &remote.last_modified,
            &entry.segments,
        ))
    }

    fn shutdown(&self) {
        // Mark the engine as shutting down so TaskGuard drops don't spawn
        // fresh scheduler work while we abort in-flight tasks below.
        self.shutting_down.store(true, Ordering::Release);

        let handles = std::mem::take(&mut *self.active_tasks.lock());
        for (_, handle) in handles {
            handle.abort();
        }

        let mut ids = Vec::new();
        self.downloads.iter_sync(|id, _| {
            ids.push(*id);
            true
        });

        for id in ids {
            let _ = self.downloads.update_sync(&id, |_, entry| {
                if is_active_state(entry.state) || entry.state == DownloadState::Queued {
                    entry.state = DownloadState::Paused;
                    entry.last_error = None;
                    entry.touch();
                }
            });

            if let Ok(entry) = self.entry_snapshot(id) {
                let _ = self.persistence.upsert(entry.to_record(id));
            }
        }
    }
}

/// Central coordinator for managing downloads.
///
/// Construct via [`DownloadEngine::builder`] or [`EngineBuilder`].
pub struct DownloadEngine {
    inner: Arc<EngineInner>,
}

impl std::fmt::Debug for DownloadEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DownloadEngine")
            .field("inner", &self.inner)
            .finish()
    }
}

impl DownloadEngine {
    /// Create a builder for the engine.
    #[must_use]
    pub fn builder() -> EngineBuilder {
        EngineBuilder::new()
    }

    /// Subscribe to download events.
    #[must_use]
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<DownloadEvent> {
        self.inner.events.subscribe()
    }

    /// Emit a download event to all subscribers.
    pub(crate) fn emit(&self, event: DownloadEvent) -> Result<usize, crate::event::EventError> {
        self.inner.events.emit(event)
    }

    /// Return a reference to the engine configuration.
    #[must_use]
    pub fn config(&self) -> &EngineConfig {
        &self.inner.config
    }

    /// Return a reference to the HTTP client.
    #[must_use]
    pub fn client(&self) -> &hpx::Client {
        &self.inner.client
    }

    /// Queue a new download.
    ///
    /// This is an `async` method: the initial record is persisted through the
    /// storage worker without blocking the caller's thread.
    ///
    /// # Errors
    ///
    /// Returns [`DownloadError::AlreadyExists`] on an internal ID collision
    /// and [`DownloadError::Storage`] if the record cannot be persisted.
    pub async fn add(&self, request: DownloadRequest) -> Result<DownloadId, DownloadError> {
        let id = DownloadId::new();
        let entry = DownloadEntry::new(request.clone());

        // Insert into memory first to avoid the window where a persisted
        // record exists but isn't visible in the in-memory map.
        let inserted = self.inner.downloads.insert_sync(id, entry);
        if inserted.is_err() {
            return Err(DownloadError::AlreadyExists(id.0));
        }

        // Persist to storage. If this fails, remove from memory to stay consistent.
        let record = self.inner.entry_snapshot(id)?.to_record(id);
        if let Err(err) = Arc::clone(&self.inner.persistence)
            .upsert_async(record)
            .await
        {
            self.inner.downloads.remove_sync(&id);
            return Err(err);
        }

        self.inner
            .queue
            .lock()
            .push(QueueEntry::new(id, request.priority, request, 0));

        let _ = self.emit(DownloadEvent::Added { id });
        self.inner.trigger_scheduler();
        Ok(id)
    }

    /// Pause an active download.
    pub async fn pause(&self, id: DownloadId) -> Result<(), DownloadError> {
        self.inner.pause_download(id).await
    }

    /// Resume a paused or failed download.
    pub async fn resume(&self, id: DownloadId) -> Result<(), DownloadError> {
        self.inner.requeue(id).await?;
        self.inner.trigger_scheduler();
        Ok(())
    }

    /// Remove a download from the queue or registry.
    pub async fn remove(&self, id: DownloadId) -> Result<(), DownloadError> {
        self.inner.remove_download(id).await
    }

    /// Get the current status of a download.
    pub fn status(&self, id: DownloadId) -> Result<DownloadStatus, DownloadError> {
        let status = self
            .inner
            .downloads
            .read_sync(&id, |_, entry| DownloadStatus {
                id,
                url: entry.request.url.clone(),
                state: entry.state,
                bytes_downloaded: entry.bytes_downloaded,
                total_bytes: entry.total_bytes,
                priority: entry.request.priority,
            });
        status.ok_or(DownloadError::NotFound(id.0))
    }

    /// List all known downloads.
    pub fn list(&self) -> Result<Vec<DownloadStatus>, DownloadError> {
        let mut statuses = Vec::new();
        self.inner.downloads.iter_sync(|id, entry| {
            statuses.push(DownloadStatus {
                id: *id,
                url: entry.request.url.clone(),
                state: entry.state,
                bytes_downloaded: entry.bytes_downloaded,
                total_bytes: entry.total_bytes,
                priority: entry.request.priority,
            });
            true
        });
        Ok(statuses)
    }
}

impl DownloadEngine {
    /// Flush all download state and stop the engine.
    ///
    /// Prefer this over dropping the engine: it waits for persistence to
    /// finish without blocking the caller's async runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if the blocking shutdown task cannot be joined.
    pub async fn shutdown(self) -> Result<(), DownloadError> {
        let inner = Arc::clone(&self.inner);
        if !inner.shutdown_started.swap(true, Ordering::AcqRel) {
            tokio::task::spawn_blocking(move || inner.shutdown())
                .await
                .map_err(|error| DownloadError::TaskJoin(error.to_string()))?;
        }
        Ok(())
    }
}

impl Drop for DownloadEngine {
    fn drop(&mut self) {
        // `shutdown()` performs synchronous persistence and joins the storage
        // worker. Never run that on a caller's async worker; move it to a
        // dedicated thread. Callers that need a completion guarantee should
        // await `DownloadEngine::shutdown()` instead.
        let inner = Arc::clone(&self.inner);
        if inner.shutdown_started.swap(true, Ordering::AcqRel) {
            return;
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::spawn(move || inner.shutdown());
        } else {
            inner.shutdown();
        }
    }
}

/// Result of building the storage backend: the storage handle and any
/// legacy records that need migration.
type StorageBuildResult = Result<(Arc<dyn Storage>, Option<Vec<DownloadRecord>>), DownloadError>;

fn build_storage_backend(
    storage_path: &Path,
    storage: Option<Arc<dyn Storage>>,
) -> StorageBuildResult {
    if let Some(storage) = storage {
        return Ok((storage, None));
    }

    #[cfg(feature = "sqlite")]
    {
        if let Some(parent) = storage_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let legacy_records = load_legacy_snapshot(storage_path)?;
        if legacy_records.is_some() {
            backup_legacy_snapshot(storage_path)?;
        }

        let path = storage_path.to_path_buf();
        let init = move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| DownloadError::Storage(error.to_string()))?;
            runtime.block_on(SqliteStorage::new(&path))
        };

        // If we are already inside a Tokio runtime, creating a nested one
        // would panic. Spawn a dedicated thread instead.
        let sqlite = if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::Builder::new()
                .name("hpx-dl-storage-init".into())
                .spawn(init)
                .map_err(|error| DownloadError::Storage(error.to_string()))?
                .join()
                .map_err(|_| DownloadError::Storage("storage init panicked".into()))?
        } else {
            init()
        }?;

        Ok((Arc::new(sqlite), legacy_records))
    }

    #[cfg(not(feature = "sqlite"))]
    {
        let _ = (storage_path, storage);
        Err(DownloadError::InvalidConfiguration(
            "engine storage requires the sqlite feature or an injected Storage backend".to_string(),
        ))
    }
}

#[cfg(feature = "sqlite")]
fn load_legacy_snapshot(path: &Path) -> Result<Option<Vec<DownloadRecord>>, DownloadError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(DownloadError::Io(error)),
    };

    let first_non_whitespace = bytes
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace());
    if first_non_whitespace.is_none() {
        return Ok(None);
    }
    if first_non_whitespace != Some(b'[') {
        return Ok(None);
    }

    let downloads = serde_json::from_slice::<Vec<PersistedDownload>>(&bytes).map_err(|error| {
        DownloadError::Storage(format!(
            "failed to migrate legacy snapshot {}: {error}",
            path.display()
        ))
    })?;

    Ok(Some(
        downloads
            .into_iter()
            .map(|persisted| persisted.entry.to_record(persisted.id))
            .collect(),
    ))
}

#[cfg(feature = "sqlite")]
fn backup_legacy_snapshot(path: &Path) -> Result<(), DownloadError> {
    let backup_path = path.with_extension("legacy-json.bak");
    if backup_path.exists() {
        std::fs::remove_file(&backup_path)?;
    }
    std::fs::rename(path, backup_path)?;
    Ok(())
}

fn current_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        })
}

/// Compute a platform-appropriate default storage path.
///
/// Uses `$XDG_DATA_HOME/hpx-dl/downloads.db` (defaulting XDG to
/// `$HOME/.local/share`) when the home directory can be determined.
/// Falls back to `./hpx-dl.db` otherwise.
fn default_storage_path() -> PathBuf {
    let data_dir = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|home| PathBuf::from(home).join(".local").join("share"))
        });

    match data_dir {
        Some(dir) => dir.join("hpx-dl").join("downloads.db"),
        None => PathBuf::from("./hpx-dl.db"),
    }
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn build_segment_states(
    segments: &[crate::segment::SegmentRange],
    resume_state: &ResumeState,
) -> Vec<SegmentState> {
    let completed_indices: &[u32] = match resume_state {
        ResumeState::CanResume {
            completed_segments, ..
        } => completed_segments,
        _ => &[],
    };

    let completed: ahash::HashSet<u32> = completed_indices.iter().copied().collect();

    segments
        .iter()
        .enumerate()
        .map(|(index, segment)| {
            let completed = completed.contains(&(index as u32));
            SegmentState {
                index: index as u32,
                start: segment.start,
                end: segment.end,
                state: if completed {
                    SegmentStatus::Completed
                } else {
                    SegmentStatus::Pending
                },
                bytes_downloaded: if completed {
                    segment.end - segment.start + 1
                } else {
                    0
                },
            }
        })
        .collect()
}

fn bytes_completed(segments: &[SegmentState]) -> u64 {
    segments
        .iter()
        .filter(|segment| segment.state == SegmentStatus::Completed)
        .map(|segment| segment.bytes_downloaded)
        .sum()
}

const fn is_active_state(state: DownloadState) -> bool {
    matches!(
        state,
        DownloadState::Connecting | DownloadState::Downloading
    )
}

/// Validate a download lifecycle transition.
///
/// The state machine is enforced centrally here instead of by caller
/// convention. Rules:
/// - `Completed` is terminal: no outgoing transitions.
/// - Forward progress: `Queued -> Connecting -> Downloading` (with a
///   `Queued -> Downloading` shortcut for single-shot flows).
/// - Active states may pause or fail.
/// - `Paused`/`Failed` may only be re-queued.
/// - Same-state transitions are valid no-ops so mirror failover can re-enter
///   `Connecting` for the next candidate URL.
const fn is_valid_transition(from: DownloadState, to: DownloadState) -> bool {
    use DownloadState::{Completed, Connecting, Downloading, Failed, Paused, Queued};

    if matches!(from, Completed) {
        return false;
    }

    match (from, to) {
        (Queued, Connecting | Downloading) => true,
        (Connecting, Downloading | Paused | Failed) => true,
        // Mirror failover: after a candidate URL fails mid-download, the next
        // candidate restarts the connection phase from `Downloading`.
        (Downloading, Connecting | Paused | Failed) => true,
        // Success paths: a finished download is marked completed from either
        // active state. `Completed` itself remains terminal — no outgoing
        // transitions.
        (Connecting | Downloading, Completed) => true,
        (Paused | Failed, Queued) => true,
        // Same-state no-op re-entry for non-terminal states.
        (Queued, Queued)
        | (Connecting, Connecting)
        | (Downloading, Downloading)
        | (Paused, Paused)
        | (Failed, Failed) => true,
        _ => false,
    }
}

fn build_client(
    base: &hpx::Client,
    proxy: Option<&crate::types::ProxyConfig>,
) -> Result<hpx::Client, DownloadError> {
    if let Some(proxy) = proxy {
        let proxy = hpx::Proxy::try_from(proxy.clone())?;
        hpx::Client::builder()
            .proxy(proxy)
            .redirect(hpx::redirect::Policy::limited(MAX_REDIRECTS))
            .build()
            .map_err(Into::into)
    } else {
        Ok(base.clone())
    }
}

/// Validate a download destination path for path traversal attacks.
///
/// Rejects paths containing `..` (parent directory) components to prevent
/// escaping an intended directory root. Absolute paths are permitted: they
/// represent explicit user intent, not a traversal attack. Callers that want
/// to confine downloads to a specific directory should enforce that policy at
/// the application layer.
fn validate_download_path(path: &Path) -> Result<(), DownloadError> {
    for component in path.components() {
        if component == std::path::Component::ParentDir {
            return Err(DownloadError::PathTraversal(format!(
                "path contains '..' component: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

async fn ensure_destination_parent(path: &Path) -> Result<(), DownloadError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use async_trait::async_trait;

    use super::*;
    use crate::{
        DownloadPriority,
        storage::{DownloadRecord, Storage},
    };

    #[derive(Debug, Default)]
    struct TestStorage {
        records: Mutex<HashMap<DownloadId, DownloadRecord>>,
        fail_save: bool,
    }

    impl TestStorage {
        fn with_record(record: DownloadRecord) -> Self {
            let mut records = HashMap::new();
            records.insert(record.id, record);
            Self {
                records: Mutex::new(records),
                fail_save: false,
            }
        }

        fn failing_save() -> Self {
            Self {
                records: Mutex::new(HashMap::new()),
                fail_save: true,
            }
        }
    }

    #[async_trait]
    impl Storage for TestStorage {
        async fn save(&self, download: &DownloadRecord) -> Result<(), DownloadError> {
            if self.fail_save {
                return Err(DownloadError::Storage("save failed".to_string()));
            }

            let mut records = self.records.lock().unwrap();
            if records.insert(download.id, download.clone()).is_some() {
                return Err(DownloadError::AlreadyExists(download.id.0));
            }
            Ok(())
        }

        async fn load(&self, id: DownloadId) -> Result<Option<DownloadRecord>, DownloadError> {
            let records = self.records.lock().unwrap();
            Ok(records.get(&id).cloned())
        }

        async fn list(&self) -> Result<Vec<DownloadRecord>, DownloadError> {
            let records = self.records.lock().unwrap();
            Ok(records.values().cloned().collect())
        }

        async fn delete(&self, id: DownloadId) -> Result<(), DownloadError> {
            let mut records = self.records.lock().unwrap();
            records.remove(&id);
            Ok(())
        }

        async fn update_progress(
            &self,
            id: DownloadId,
            segments: &[SegmentState],
        ) -> Result<(), DownloadError> {
            let mut records = self.records.lock().unwrap();
            let Some(record) = records.get_mut(&id) else {
                return Err(DownloadError::NotFound(id.0));
            };

            record.segments = segments.to_vec();
            record.bytes_downloaded = record
                .segments
                .iter()
                .map(|segment| segment.bytes_downloaded)
                .sum();
            Ok(())
        }

        async fn upsert(&self, download: &DownloadRecord) -> Result<(), DownloadError> {
            if self.fail_save {
                return Err(DownloadError::Storage("save failed".to_string()));
            }
            let mut records = self.records.lock().unwrap();
            records.insert(download.id, download.clone());
            Ok(())
        }
    }

    #[test]
    fn engine_config_default_scheduler_coalesce_delay_is_fifty_milliseconds() {
        assert_eq!(
            EngineConfig::default().scheduler_coalesce_delay,
            Duration::from_millis(50)
        );
    }

    #[test]
    fn engine_config_defaults() {
        let config = EngineConfig::default();
        assert_eq!(config.max_concurrent_downloads, 5);
        assert_eq!(config.max_connections_per_download, 5);
        assert_eq!(config.min_segment_size, 1024 * 1024);
        assert!(config.global_speed_limit.is_none());
        assert_eq!(config.retry_max_attempts, 3);
        assert_eq!(config.retry_initial_delay, Duration::from_secs(1));
        assert_eq!(config.retry_max_delay, Duration::from_secs(30));
        assert!((config.retry_jitter - 0.25).abs() < f64::EPSILON);
        assert_eq!(config.storage_path, default_storage_path());
        assert_eq!(
            config.scheduler_coalesce_delay,
            SCHEDULER_IDLE_COALESCE_DELAY
        );
        assert_eq!(config.probe_timeout, Duration::from_secs(30));
        assert!(config.segment_idle_timeout.is_none());
    }

    #[test]
    fn engine_config_custom() {
        let config = EngineConfig {
            max_concurrent_downloads: 10,
            max_connections_per_download: 8,
            min_segment_size: 2 * 1024 * 1024,
            global_speed_limit: Some(1_000_000),
            retry_max_attempts: 5,
            retry_initial_delay: Duration::from_millis(500),
            retry_max_delay: Duration::from_secs(60),
            retry_jitter: 0.5,
            storage_path: PathBuf::from("/tmp/custom.db"),
            scheduler_coalesce_delay: Duration::from_millis(100),
            probe_timeout: Duration::from_secs(10),
            segment_idle_timeout: Some(Duration::from_secs(60)),
        };
        assert_eq!(config.max_concurrent_downloads, 10);
        assert_eq!(config.global_speed_limit, Some(1_000_000));
        assert_eq!(config.storage_path, PathBuf::from("/tmp/custom.db"));
        assert_eq!(config.scheduler_coalesce_delay, Duration::from_millis(100));
        assert_eq!(config.probe_timeout, Duration::from_secs(10));
        assert_eq!(config.segment_idle_timeout, Some(Duration::from_secs(60)));
    }

    #[test]
    fn builder_defaults_produce_valid_engine() {
        let engine = EngineBuilder::new().build().expect("build engine");
        assert_eq!(engine.config().max_concurrent_downloads, 5);
        assert_eq!(engine.config().max_connections_per_download, 5);
    }

    #[test]
    fn builder_shortcuts_override_defaults() {
        let engine = EngineBuilder::new()
            .max_concurrent(16)
            .max_connections(4)
            .speed_limit(Some(500_000))
            .retry_max_attempts(7)
            .storage_path("/tmp/test.db")
            .build()
            .expect("build engine");

        assert_eq!(engine.config().max_concurrent_downloads, 16);
        assert_eq!(engine.config().max_connections_per_download, 4);
        assert_eq!(engine.config().global_speed_limit, Some(500_000));
        assert_eq!(engine.config().retry_max_attempts, 7);
        assert_eq!(engine.config().storage_path, PathBuf::from("/tmp/test.db"));
    }

    /// The idle coalescing window is only applied when no download is active
    /// and the concurrency budget is untouched; otherwise the scheduler must
    /// start immediately so a queued download is not delayed.
    #[tokio::test]
    async fn idle_coalescing_requires_an_empty_task_set_and_capacity() {
        let engine = EngineBuilder::new().build().expect("build engine");
        assert!(engine.inner.should_coalesce_idle_start());

        let permit = engine
            .inner
            .concurrency
            .clone()
            .try_acquire_owned()
            .expect("free permit");
        assert!(!engine.inner.should_coalesce_idle_start());
        drop(permit);
        assert!(engine.inner.should_coalesce_idle_start());

        let id = DownloadId::new();
        let handle = tokio::spawn(std::future::pending::<()>());
        engine.inner.active_tasks.lock().insert(id, handle);
        assert!(!engine.inner.should_coalesce_idle_start());

        let handle = engine
            .inner
            .active_tasks
            .lock()
            .remove(&id)
            .expect("active task");
        handle.abort();
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn persisted_active_downloads_resume_as_paused() {
        let temp = tempfile::tempdir().expect("temp dir");
        let storage_path = temp.path().join("state.json");
        let now = 1_700_000_000;
        let request =
            DownloadRequest::builder("https://example.com/file.bin", temp.path().join("file.bin"))
                .build()
                .unwrap();
        let persisted = vec![PersistedDownload {
            id: DownloadId::new(),
            entry: DownloadEntry {
                request,
                state: DownloadState::Downloading,
                bytes_downloaded: 42,
                total_bytes: Some(100),
                etag: Some("etag-1".to_string()),
                last_modified: Some("now".to_string()),
                last_error: None,
                segments: Vec::new(),
                created_at: now,
                updated_at: now,
            },
        }];
        std::fs::write(
            &storage_path,
            serde_json::to_vec(&persisted).expect("serialize"),
        )
        .expect("persist state");

        let engine = EngineBuilder::new()
            .storage_path(&storage_path)
            .build()
            .expect("build engine");
        let statuses = engine.list().expect("status list");
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, DownloadState::Paused);
    }

    #[test]
    fn builder_rehydrates_persisted_downloads_from_storage() {
        let id = DownloadId::new();
        let now = 1_700_000_000;
        let request = DownloadRequest::builder("https://example.com/file.bin", "/tmp/file.bin")
            .priority(DownloadPriority::Normal)
            .build()
            .unwrap();
        let storage = Arc::new(TestStorage::with_record(DownloadRecord {
            id,
            request: request.clone(),
            state: DownloadState::Downloading,
            etag: Some("etag".to_string()),
            last_modified: Some("now".to_string()),
            content_length: Some(128),
            bytes_downloaded: 64,
            last_error: None,
            created_at: now,
            updated_at: now,
            segments: Vec::new(),
        }));

        let engine = EngineBuilder::new()
            .storage(storage)
            .build()
            .expect("build with custom storage");

        let statuses = engine.list().expect("status list");
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].id, id);
        assert_eq!(statuses[0].state, DownloadState::Paused);
    }

    #[tokio::test]
    async fn add_returns_storage_error_when_persistence_fails() {
        let engine = EngineBuilder::new()
            .storage(Arc::new(TestStorage::failing_save()))
            .build()
            .expect("build with failing storage");

        let request = DownloadRequest::builder("https://example.com/file.bin", "/tmp/file.bin")
            .build()
            .unwrap();
        let error = engine
            .add(request)
            .await
            .expect_err("add should surface storage failure");
        assert!(
            matches!(error, DownloadError::Storage(message) if message.contains("save failed"))
        );
    }

    #[tokio::test]
    async fn mark_segment_completed_updates_correct_segment() {
        let engine = EngineBuilder::new()
            .storage(Arc::new(TestStorage::default()))
            .build()
            .expect("build engine");

        let request = DownloadRequest::builder("https://example.com/file.bin", "/tmp/file.bin")
            .build()
            .unwrap();
        let id = engine.add(request).await.expect("add download");

        let segments: Vec<SegmentState> = (0..5u32)
            .map(|i| SegmentState {
                index: i,
                start: u64::from(i) * 1024,
                end: u64::from(i) * 1024 + 1023,
                state: SegmentStatus::Pending,
                bytes_downloaded: 0,
            })
            .collect();

        engine.inner.downloads.update_sync(&id, |_, entry| {
            entry.segments = segments;
        });

        engine
            .inner
            .mark_segment_completed(id, 2, 1024)
            .await
            .expect("mark segment completed");

        let entry = engine.inner.entry_snapshot(id).expect("get entry");
        assert_eq!(entry.segments.len(), 5);
        assert_eq!(entry.segments[0].state, SegmentStatus::Pending);
        assert_eq!(entry.segments[0].bytes_downloaded, 0);
        assert_eq!(entry.segments[1].state, SegmentStatus::Pending);
        assert_eq!(entry.segments[1].bytes_downloaded, 0);
        assert_eq!(entry.segments[2].state, SegmentStatus::Completed);
        assert_eq!(entry.segments[2].bytes_downloaded, 1024);
        assert_eq!(entry.segments[3].state, SegmentStatus::Pending);
        assert_eq!(entry.segments[3].bytes_downloaded, 0);
        assert_eq!(entry.segments[4].state, SegmentStatus::Pending);
        assert_eq!(entry.segments[4].bytes_downloaded, 0);
    }

    #[tokio::test]
    async fn clone_reduced_state_transitions_persist_correctly() {
        let storage = Arc::new(TestStorage::default());
        let engine = EngineBuilder::new()
            .storage(storage)
            .build()
            .expect("build engine");

        let url = "https://example.com/file.bin";
        let dest = "/tmp/file.bin";
        let request = DownloadRequest::builder(url, dest).build().unwrap();
        let id = engine.add(request).await.expect("add download");

        // Verify initial persisted state: Queued
        let records = engine
            .inner
            .persistence
            .list()
            .expect("list persisted after add");
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.id, id);
        assert_eq!(record.state, DownloadState::Queued);
        assert_eq!(record.url(), url);
        assert_eq!(record.bytes_downloaded, 0);
        assert!(record.last_error.is_none());
        let created_at = record.created_at;
        let updated_at_after_add = record.updated_at;

        // Transition to Downloading
        engine
            .inner
            .transition_state(id, DownloadState::Downloading)
            .await
            .expect("transition to Downloading");

        let records = engine
            .inner
            .persistence
            .list()
            .expect("list persisted after Downloading");
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.id, id);
        assert_eq!(record.state, DownloadState::Downloading);
        assert_eq!(record.url(), url);
        assert_eq!(record.bytes_downloaded, 0);
        assert!(record.last_error.is_none());
        assert_eq!(record.created_at, created_at);
        let updated_at_after_downloading = record.updated_at;
        assert!(updated_at_after_downloading >= updated_at_after_add);

        // Transition to Completed
        let total_bytes = 1024;
        engine
            .inner
            .complete_download(id, total_bytes)
            .await
            .expect("complete download");

        let records = engine
            .inner
            .persistence
            .list()
            .expect("list persisted after Completed");
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.id, id);
        assert_eq!(record.state, DownloadState::Completed);
        assert_eq!(record.url(), url);
        assert_eq!(record.bytes_downloaded, total_bytes);
        assert_eq!(record.content_length, None);
        assert!(record.last_error.is_none());
        assert_eq!(record.created_at, created_at);
        assert!(record.updated_at >= updated_at_after_downloading);
    }

    #[test]
    fn resume_state_marks_completed_segments() {
        let segments = vec![
            crate::segment::SegmentRange::new(0, 9),
            crate::segment::SegmentRange::new(10, 19),
        ];
        let state = ResumeState::CanResume {
            bytes_completed: 10,
            completed_segments: vec![0],
        };
        let built = build_segment_states(&segments, &state);
        assert_eq!(built[0].state, SegmentStatus::Completed);
        assert_eq!(built[0].bytes_downloaded, 10);
        assert_eq!(built[1].state, SegmentStatus::Pending);
    }

    // --- Path traversal validation tests ---

    #[test]
    fn validate_path_rejects_parent_dir_traversal() {
        let result = validate_download_path(Path::new("../../etc/passwd"));
        assert!(result.is_err(), "should reject path with '..' components");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("'..'"),
            "error should mention '..' component, got: {err}"
        );
    }

    #[test]
    fn validate_path_accepts_absolute_path() {
        // Absolute paths are explicit user intent, not a traversal attack.
        // Applications that need to confine downloads to a sandbox must
        // enforce that policy themselves.
        let result = validate_download_path(Path::new("/etc/passwd"));
        assert!(result.is_ok(), "should accept absolute path");
    }

    #[test]
    fn validate_path_accepts_relative_safe_path() {
        let result = validate_download_path(Path::new("./downloads/file.bin"));
        assert!(result.is_ok(), "should accept safe relative path");
    }

    #[test]
    fn validate_path_accepts_simple_filename() {
        let result = validate_download_path(Path::new("file.bin"));
        assert!(result.is_ok(), "should accept simple filename");
    }

    #[test]
    fn validate_path_accepts_root_path() {
        // `/` is a directory, not a valid download target, but that is an
        // OS-level concern (EISDIR at write time). The traversal validator
        // only rejects `..` escape attempts.
        let result = validate_download_path(Path::new("/"));
        assert!(result.is_ok(), "should accept root path");
    }

    // --- State transition table tests ---

    #[test]
    fn transition_table_allows_forward_progress() {
        assert!(is_valid_transition(
            DownloadState::Queued,
            DownloadState::Connecting
        ));
        assert!(is_valid_transition(
            DownloadState::Queued,
            DownloadState::Downloading
        ));
        assert!(is_valid_transition(
            DownloadState::Connecting,
            DownloadState::Downloading
        ));
    }

    #[test]
    fn transition_table_allows_pause_fail_and_requeue() {
        assert!(is_valid_transition(
            DownloadState::Connecting,
            DownloadState::Paused
        ));
        assert!(is_valid_transition(
            DownloadState::Downloading,
            DownloadState::Failed
        ));
        assert!(is_valid_transition(
            DownloadState::Paused,
            DownloadState::Queued
        ));
        assert!(is_valid_transition(
            DownloadState::Failed,
            DownloadState::Queued
        ));
    }

    #[test]
    fn transition_table_allows_mirror_failover_from_downloading() {
        // Regression: a candidate URL that fails mid-download must be able to
        // re-enter `Connecting` for the next mirror, otherwise mirror
        // failover aborted with an invalid-transition error whenever the
        // failure happened after the `Downloading` transition.
        assert!(is_valid_transition(
            DownloadState::Downloading,
            DownloadState::Connecting
        ));
    }

    #[test]
    fn transition_table_allows_completion_from_active_states() {
        // Incoming edges into `Completed` — these drive `complete_download`.
        assert!(is_valid_transition(
            DownloadState::Connecting,
            DownloadState::Completed
        ));
        assert!(is_valid_transition(
            DownloadState::Downloading,
            DownloadState::Completed
        ));
        // Zero-byte completions are handled from the connection phase only in
        // practice, but both active states may legitimately complete.
        assert!(!is_valid_transition(
            DownloadState::Queued,
            DownloadState::Completed
        ));
        assert!(!is_valid_transition(
            DownloadState::Failed,
            DownloadState::Completed
        ));
    }

    #[test]
    fn transition_table_rejects_invalid_jumps() {
        assert!(!is_valid_transition(
            DownloadState::Queued,
            DownloadState::Completed
        ));
        assert!(!is_valid_transition(
            DownloadState::Paused,
            DownloadState::Downloading
        ));
        assert!(!is_valid_transition(
            DownloadState::Failed,
            DownloadState::Connecting
        ));
        assert!(!is_valid_transition(
            DownloadState::Queued,
            DownloadState::Failed
        ));
    }

    #[test]
    fn completed_is_terminal() {
        for state in [
            DownloadState::Queued,
            DownloadState::Connecting,
            DownloadState::Downloading,
            DownloadState::Paused,
            DownloadState::Failed,
            DownloadState::Completed,
        ] {
            assert!(
                !is_valid_transition(DownloadState::Completed, state),
                "no transition may leave Completed"
            );
        }
    }

    #[test]
    fn same_state_reentry_allowed_for_non_terminal() {
        assert!(is_valid_transition(
            DownloadState::Connecting,
            DownloadState::Connecting
        ));
        assert!(is_valid_transition(
            DownloadState::Downloading,
            DownloadState::Downloading
        ));
        assert!(!is_valid_transition(
            DownloadState::Completed,
            DownloadState::Completed
        ));
    }

    #[tokio::test]
    async fn resume_requeues_a_failed_download() {
        // Regression: `requeue` must accept both terminal states that can be
        // retried — `Paused` and `Failed` — and must reject every other
        // state. Accepting only one of them leaves a failed download stuck in
        // `Failed` forever; accepting extra states pushes a second queue
        // entry for a download that is already scheduled.
        let engine = EngineBuilder::new()
            .storage(Arc::new(TestStorage::default()))
            .build()
            .expect("build engine");

        // Insert directly (bypassing the queue + scheduler) so the scheduler
        // cannot race this test's state assertions.
        let request = DownloadRequest::builder("https://example.com/file.bin", "/tmp/file.bin")
            .build()
            .unwrap();
        let id = DownloadId::new();
        let _ = engine
            .inner
            .downloads
            .insert_sync(id, DownloadEntry::new(request));

        // A queued download is not in a state that can be resumed.
        let err = engine
            .resume(id)
            .await
            .expect_err("resuming a queued download must be rejected");
        assert!(matches!(err, DownloadError::InvalidState { .. }));
        assert_eq!(
            engine.status(id).expect("status").state,
            DownloadState::Queued
        );

        // Drive the download into the failed state.
        engine
            .inner
            .downloads
            .update_sync(&id, |_, entry| entry.state = DownloadState::Failed);
        assert_eq!(
            engine.status(id).expect("status").state,
            DownloadState::Failed
        );

        engine.resume(id).await.expect("resume a failed download");

        assert_eq!(
            engine.status(id).expect("status").state,
            DownloadState::Queued,
            "a failed download must be re-queued by resume()"
        );
    }

    #[tokio::test]
    async fn transition_state_rejects_illegal_transition() {
        let engine = EngineBuilder::new()
            .storage(Arc::new(TestStorage::default()))
            .build()
            .expect("build engine");

        // Insert directly (bypassing the queue + scheduler) so the probe
        // cannot race this test's state assertions.
        let request = DownloadRequest::builder("https://example.com/file.bin", "/tmp/file.bin")
            .build()
            .unwrap();
        let id = DownloadId::new();
        let _ = engine
            .inner
            .downloads
            .insert_sync(id, DownloadEntry::new(request));

        let err = engine
            .inner
            .transition_state(id, DownloadState::Completed)
            .await
            .expect_err("Queued -> Completed must be rejected");
        assert!(matches!(err, DownloadError::InvalidState { .. }));

        // State must remain unchanged after a rejected transition.
        let status = engine.status(id).expect("status");
        assert_eq!(status.state, DownloadState::Queued);
    }
    #[tokio::test]
    async fn pause_resume_remove_and_status() {
        let storage = Arc::new(TestStorage::default());
        let engine = EngineBuilder::new()
            .storage(storage)
            .retry_max_attempts(0)
            .build()
            .expect("engine");
        let request =
            DownloadRequest::builder("http://127.0.0.1:9/file.bin", "/tmp/hpx-dl-pause-test.bin")
                .build()
                .expect("request");
        let id = engine.add(request).await.expect("add");
        engine.pause(id).await.expect("pause");
        let status = engine.status(id).expect("status");
        assert_eq!(status.state, DownloadState::Paused);
        assert_eq!(engine.list().expect("list").len(), 1);
        engine.resume(id).await.expect("resume");
        engine.pause(id).await.expect("pause again");
        engine.remove(id).await.expect("remove");
        assert!(matches!(engine.status(id), Err(DownloadError::NotFound(_))));
        assert!(engine.list().expect("list").is_empty());

        // Missing ids surface typed errors.
        assert!(matches!(
            engine.pause(DownloadId::new()).await,
            Err(DownloadError::NotFound(_))
        ));
        assert!(matches!(
            engine.resume(DownloadId::new()).await,
            Err(DownloadError::NotFound(_))
        ));
        assert!(matches!(
            engine.remove(DownloadId::new()).await,
            Err(DownloadError::NotFound(_))
        ));
        assert_eq!(engine.config().retry_max_attempts, 0);
        let _ = engine.client();
        let _ = engine.subscribe();
    }
}
