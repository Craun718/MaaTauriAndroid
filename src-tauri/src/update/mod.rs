//! In-app self-update.
//!
//! Two sources (MirrorChyan and GitHub Releases), a two-phase flow — an
//! anonymous availability check, then a resolve step that fetches the download
//! URL — a sha256-verified streaming download into the app cache, and a
//! hand-off to the Android package installer. The state machine lives here;
//! the source clients, the downloader and the persisted preferences are
//! sibling modules.

mod credential;
mod downloader;
mod github;
mod http;
mod mirror_chyan;
mod notes;
mod prefs;
mod rate;
mod semver;

pub use prefs::{UpdateChannel, UpdatePrefs, UpdateSource};

use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager, State};

use crate::version::{APP_VERSION, RESOURCE_TAG};

/// Returns the version string representing the installed resource APK when
/// `resource_tag` is non-empty, otherwise falls back to the shell `app_version`
/// for standalone shell builds.
fn installed_version_from(resource_tag: &str, app_version: &str) -> String {
    let trimmed = resource_tag.trim();
    if trimmed.is_empty() {
        app_version.to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn installed_version() -> String {
    installed_version_from(RESOURCE_TAG, APP_VERSION)
}
use downloader::DownloadOutcome;
use http::{ReqwestUpdateClient, UpdateHttpClient};
use rate::TransferRateMeter;

/// Where the update flow currently stands. `available` means "an update is
/// known and ready for the next step" — after a successful check (download
/// button), after a completed download (install button), and after a cancelled
/// or failed download (retry button).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdatePhase {
    Idle,
    Checking,
    UpToDate,
    Available,
    Resolving,
    Downloading,
    InstallPrompted,
    InstallFailed,
}

impl UpdatePhase {
    /// Phases with a task in flight; the UI polls through these.
    fn is_active(self) -> bool {
        matches!(
            self,
            UpdatePhase::Checking | UpdatePhase::Resolving | UpdatePhase::Downloading
        )
    }
}

/// Why the last step failed. Serialized verbatim to the frontend, which owns
/// the user-facing wording; [`UpdateFailure::Cancelled`] never reaches it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateFailure {
    Network,
    InvalidResponse,
    CdkRequired,
    CdkInvalid,
    CdkExpired,
    CdkDisabled,
    CdkQuotaExceeded,
    CdkMismatch,
    ResourceNotFound,
    ResourceUnavailable,
    InvalidDigest,
    NoMatchingAsset,
    DownloadFailed,
    Storage,
    InstallerNotFound,
    Cancelled,
    Internal,
}

/// A failure code plus the English diagnostic that explains it. Backend
/// diagnostics stay English by project convention; the frontend localizes.
#[derive(Debug, Clone)]
pub struct UpdateError {
    pub failure: UpdateFailure,
    pub detail: String,
}

impl UpdateError {
    pub fn new(failure: UpdateFailure, detail: impl Into<String>) -> Self {
        Self {
            failure,
            detail: detail.into(),
        }
    }

    pub(crate) fn network(detail: impl Into<String>) -> Self {
        Self::new(UpdateFailure::Network, detail)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    pub phase: UpdatePhase,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub release_note: Option<String>,
    pub failure: Option<UpdateFailure>,
    pub failure_detail: Option<String>,
    pub downloaded_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub bytes_per_second: Option<u64>,
    pub apk_path: Option<String>,
}

impl UpdateStatus {
    fn new(phase: UpdatePhase) -> Self {
        Self::with_version(phase, installed_version())
    }

    fn with_version(phase: UpdatePhase, current_version: String) -> Self {
        Self {
            phase,
            current_version,
            latest_version: None,
            release_note: None,
            failure: None,
            failure_detail: None,
            downloaded_bytes: None,
            total_bytes: None,
            bytes_per_second: None,
            apk_path: None,
        }
    }
}

/// What a successful check learned; the resolve stage needs the rest.
#[derive(Debug, Clone)]
enum PendingUpdate {
    MirrorChyan { rid: String },
    Github { repo: String, pick: GithubPick },
}

#[derive(Debug, Clone)]
enum GithubPick {
    Resolved { url: String, sha256: String },
    Pinned { version: String },
}

impl PendingUpdate {
    /// Bytes are only known up front for GitHub assets; MirrorChyan reports
    /// the size during the download itself.
    fn size(&self) -> Option<u64> {
        match self {
            PendingUpdate::MirrorChyan { .. } => None,
            PendingUpdate::Github { .. } => None,
        }
    }
}

/// The checked update carried from the check task back into the state.
struct CheckedUpdate {
    pending: PendingUpdate,
    version: String,
    note: Option<String>,
}

struct TaskHandle {
    abort: tokio::task::AbortHandle,
    /// Set before aborting, so a task that raced past its last await point
    /// knows not to write a terminal phase over the cancel.
    cancelled: Arc<AtomicBool>,
    generation: u64,
}

#[derive(Default)]
struct Inner {
    status: UpdateStatus,
    prefs: UpdatePrefs,
    pending: Option<PendingUpdate>,
    task: Option<TaskHandle>,
    generation: u64,
    rate_meter: TransferRateMeter,
    archive_dir: Option<PathBuf>,
    archive_project: String,
    credential: credential::CredentialTracker,
}

impl Default for UpdateStatus {
    fn default() -> Self {
        Self::new(UpdatePhase::Idle)
    }
}

/// Shared update state: the status machine, the saved preferences and at most
/// one in-flight task. Cloneable so spawned tasks can report back; `Default`
/// wires the real reqwest client, tests inject a stub through `with_client`.
#[derive(Clone)]
pub struct UpdateState {
    inner: Arc<Mutex<Inner>>,
    client: Arc<dyn UpdateHttpClient>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl Default for UpdateState {
    fn default() -> Self {
        Self::with_client(Arc::new(ReqwestUpdateClient::new()))
    }
}

impl UpdateState {
    pub fn with_client(client: Arc<dyn UpdateHttpClient>) -> Self {
        Self::with_client_and_version(client, installed_version())
    }

    fn with_client_and_version(client: Arc<dyn UpdateHttpClient>, current_version: String) -> Self {
        let mut inner = Inner::default();
        inner.status = UpdateStatus::with_version(UpdatePhase::Idle, current_version);
        Self {
            inner: Arc::new(Mutex::new(inner)),
            client,
            clock: Arc::new(now_millis),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn has_current_task(inner: &Inner, generation: u64) -> bool {
        inner
            .task
            .as_ref()
            .is_some_and(|task| task.generation == generation)
    }

    /// Reads the saved preferences once at startup; per-command reads use the
    /// cached copy so a slow disk never blocks the UI.
    pub fn load_prefs(&self, dirs: &UpdateDirs) {
        let mut inner = self.lock();
        inner.prefs = UpdatePrefs::load(&dirs.prefs_dir);
        inner.archive_dir = Some(dirs.prefs_dir.clone());
        inner.credential.status.expires_at_seconds =
            credential::load_expiry(&dirs.prefs_dir, &inner.prefs.cdk);
    }

    fn set_prefs(&self, dirs: &UpdateDirs, prefs: UpdatePrefs) -> UpdatePrefs {
        let mut inner = self.lock();
        // Prefs are the inputs of a possibly running task; do not change them
        // underneath one. Echo the saved values back instead.
        if inner.status.phase.is_active() {
            return inner.prefs.clone();
        }
        let mut prefs = prefs.normalized();
        prefs.cdk = prefs.cdk.trim().to_string();
        prefs.github_token = prefs.github_token.trim().to_string();
        if prefs.save(&dirs.prefs_dir).is_err() {
            return inner.prefs.clone();
        }
        if inner.prefs.cdk != prefs.cdk {
            inner.credential.reset();
            let _ = credential::save_expiry(&dirs.prefs_dir, &prefs.cdk, None);
        }
        inner.prefs = prefs.clone();
        prefs
    }

    fn begin_check(&self, info: RepoInfo) -> UpdateStatus {
        let prefs = { self.lock().prefs.clone() };
        let mut inner = self.lock();
        if inner.status.phase.is_active() {
            return inner.status.clone();
        }
        let rid = mirror_chyan::normalize_rid(info.mirrorchyan_rid.as_deref().unwrap_or(""));
        let repo = github::parse_repo(info.github.as_deref().unwrap_or(""));
        let source = match prefs.source {
            UpdateSource::Auto => rid
                .map(|rid| CheckSource::MirrorChyan { rid })
                .or_else(|| repo.map(|repo| CheckSource::Github { repo, rid: None })),
            UpdateSource::Mirrorchyan => rid.map(|rid| CheckSource::MirrorChyan { rid }),
            UpdateSource::Github => repo.map(|repo| CheckSource::Github {
                repo,
                rid: rid.clone(),
            }),
        };
        let current_version = inner.status.current_version.clone();
        let Some(source) = source else {
            // No usable update source in the project metadata: nothing to ask,
            // so answer synchronously with the current version.
            inner.task = None;
            inner.pending = None;
            inner.status = UpdateStatus {
                latest_version: Some(current_version.clone()),
                ..UpdateStatus::with_version(UpdatePhase::UpToDate, current_version)
            };
            inner.rate_meter.reset();
            return inner.status.clone();
        };
        inner.task = None;
        inner.pending = None;
        inner.status = UpdateStatus::with_version(UpdatePhase::Checking, current_version.clone());
        inner.rate_meter.reset();
        inner.generation += 1;
        let generation = inner.generation;

        let cancelled = Arc::new(AtomicBool::new(false));
        let task_cancelled = cancelled.clone();
        let state = self.clone();
        let client = github::authenticated_client(self.client.clone(), prefs.github_token.clone());
        let channel = prefs.channel;
        let handle = tokio::spawn(async move {
            let outcome = match &source {
                CheckSource::MirrorChyan { rid } => {
                    check_mirror_chyan(&client, rid, channel, &current_version).await
                }
                CheckSource::Github { repo, rid } => {
                    check_github(&client, repo, rid.as_deref(), channel, &current_version).await
                }
            };
            state.finish_check(generation, outcome, task_cancelled.load(Ordering::Relaxed));
        });
        inner.task = Some(TaskHandle {
            abort: handle.abort_handle(),
            cancelled,
            generation,
        });
        inner.status.clone()
    }

    fn finish_check(
        &self,
        generation: u64,
        outcome: Result<Option<CheckedUpdate>, UpdateError>,
        cancelled: bool,
    ) {
        let mut inner = self.lock();
        if !Self::has_current_task(&inner, generation) {
            return;
        }
        if cancelled {
            // cancel() already restored a ready phase.
            return;
        }
        inner.task = None;
        inner.status.downloaded_bytes = None;
        inner.status.total_bytes = None;
        inner.status.bytes_per_second = None;
        inner.status.apk_path = None;
        inner.rate_meter.reset();
        match outcome {
            Ok(Some(checked)) => {
                if let (Some(dir), Some(content)) = (&inner.archive_dir, &checked.note) {
                    let source = match &checked.pending {
                        PendingUpdate::MirrorChyan { .. } => "mirrorchyan",
                        PendingUpdate::Github { .. } => "github",
                    };
                    let note = notes::ReleaseNote {
                        project: inner.archive_project.clone(),
                        channel: inner.prefs.channel,
                        version: checked.version.clone(),
                        source: source.into(),
                        content: content.clone(),
                        saved_at_epoch_ms: (self.clock)(),
                        read: false,
                    };
                    if let Err(error) = notes::save(dir, note, &inner.status.current_version) {
                        log::warn!("could not archive release notes: {error}");
                    }
                }
                inner.pending = Some(checked.pending);
                inner.status.phase = UpdatePhase::Available;
                inner.status.latest_version = Some(checked.version);
                inner.status.release_note = checked.note;
                inner.status.failure = None;
                inner.status.failure_detail = None;
            }
            Ok(None) => {
                inner.pending = None;
                inner.status.phase = UpdatePhase::UpToDate;
                inner.status.latest_version = Some(inner.status.current_version.clone());
                inner.status.release_note = None;
                inner.status.failure = None;
                inner.status.failure_detail = None;
            }
            Err(error) => {
                inner.pending = None;
                inner.status.phase = UpdatePhase::Idle;
                inner.status.latest_version = None;
                inner.status.release_note = None;
                inner.status.failure = Some(error.failure);
                inner.status.failure_detail = Some(error.detail);
            }
        }
    }

    fn begin_download(&self, dirs: UpdateDirs) -> UpdateStatus {
        let prefs = { self.lock().prefs.clone() };
        let mut inner = self.lock();
        if !matches!(inner.status.phase, UpdatePhase::Available) || inner.pending.is_none() {
            return inner.status.clone();
        }
        inner.status.phase = UpdatePhase::Resolving;
        inner.status.failure = None;
        inner.status.failure_detail = None;
        inner.status.downloaded_bytes = None;
        inner.status.bytes_per_second = None;
        inner.status.total_bytes = inner.pending.as_ref().and_then(PendingUpdate::size);
        inner.rate_meter.reset();
        let pending = inner.pending.clone().expect("pending checked above");
        inner.generation += 1;
        let generation = inner.generation;
        let cancelled = Arc::new(AtomicBool::new(false));
        let task_cancelled = cancelled.clone();
        let state = self.clone();
        let client = github::authenticated_client(self.client.clone(), prefs.github_token.clone());
        let handle = tokio::spawn(async move {
            let outcome = run_download(
                &state,
                &client,
                &pending,
                &prefs.cdk,
                prefs.channel,
                &task_cancelled,
                generation,
                &dirs,
            )
            .await;
            state.finish_download(generation, outcome, task_cancelled.load(Ordering::Relaxed));
        });
        inner.task = Some(TaskHandle {
            abort: handle.abort_handle(),
            cancelled,
            generation,
        });
        inner.status.clone()
    }

    fn finish_download(
        &self,
        generation: u64,
        outcome: Result<DownloadOutcome, UpdateError>,
        cancelled: bool,
    ) {
        let mut inner = self.lock();
        if !Self::has_current_task(&inner, generation) {
            return;
        }
        if cancelled {
            return;
        }
        inner.task = None;
        inner.status.bytes_per_second = None;
        inner.rate_meter.reset();
        let status = &mut inner.status;
        match outcome {
            Ok(outcome) => {
                status.phase = UpdatePhase::Available;
                status.apk_path = Some(outcome.path.to_string_lossy().into_owned());
                status.downloaded_bytes = Some(outcome.bytes);
                status.total_bytes = Some(outcome.bytes);
                status.failure = None;
                status.failure_detail = None;
            }
            // Resolve and download failures keep the pending update so the
            // user can simply retry; only a fresh check replaces it.
            Err(error) => {
                status.phase = UpdatePhase::Available;
                status.downloaded_bytes = None;
                status.total_bytes = None;
                status.failure = Some(error.failure);
                status.failure_detail = Some(error.detail);
            }
        }
    }

    fn cancel(&self) -> UpdateStatus {
        let mut inner = self.lock();
        if let Some(task) = &inner.task {
            task.cancelled.store(true, Ordering::Relaxed);
            // Aborting a download would drop its staging guard while the
            // blocking writer may still be writing. The downloader polls the
            // flag, closes its channels, and waits for that writer instead.
            if inner.status.phase != UpdatePhase::Downloading {
                task.abort.abort();
            }
        }
        inner.task = None;
        match inner.status.phase {
            UpdatePhase::Checking => inner.status.phase = UpdatePhase::Idle,
            UpdatePhase::Resolving | UpdatePhase::Downloading => {
                inner.status.phase = UpdatePhase::Available;
                inner.status.downloaded_bytes = None;
                inner.status.total_bytes = None;
                inner.status.bytes_per_second = None;
                inner.status.failure = None;
                inner.status.failure_detail = None;
                inner.rate_meter.reset();
            }
            _ => {}
        }
        inner.status.clone()
    }

    fn install(&self) -> UpdateStatus {
        let apk_path = {
            let inner = self.lock();
            match inner.status.phase {
                UpdatePhase::Available
                | UpdatePhase::InstallPrompted
                | UpdatePhase::InstallFailed => inner.status.apk_path.clone(),
                _ => None,
            }
        };
        let Some(apk_path) = apk_path else {
            return self.lock().status.clone();
        };
        let result = install_apk(&apk_path);
        let mut inner = self.lock();
        match result {
            Ok(()) => {
                inner.status.phase = UpdatePhase::InstallPrompted;
                inner.status.failure = None;
                inner.status.failure_detail = None;
            }
            Err(error) => {
                inner.status.phase = UpdatePhase::InstallFailed;
                inner.status.failure = Some(error.failure);
                inner.status.failure_detail = Some(error.detail);
            }
        }
        inner.status.clone()
    }

    fn advance_to_downloading(&self, generation: u64) {
        let mut inner = self.lock();
        if !Self::has_current_task(&inner, generation) {
            return;
        }
        // A cancel between resolve and download already restored `available`;
        // do not resurrect a phase for a task that is about to be dropped.
        if inner.status.phase == UpdatePhase::Resolving {
            inner.status.phase = UpdatePhase::Downloading;
        }
    }

    fn report_progress(&self, generation: u64, received: u64, total: Option<u64>) {
        let mut inner = self.lock();
        if inner.status.phase == UpdatePhase::Downloading
            && Self::has_current_task(&inner, generation)
        {
            inner.status.downloaded_bytes = Some(received);
            inner.status.total_bytes = total;
            inner.status.bytes_per_second = inner.rate_meter.sample((self.clock)(), received);
        }
    }

    fn sample_rate(&self, generation: u64) {
        let mut inner = self.lock();
        if inner.status.phase == UpdatePhase::Downloading
            && Self::has_current_task(&inner, generation)
        {
            let received = inner.status.downloaded_bytes.unwrap_or(0);
            inner.status.bytes_per_second = inner.rate_meter.sample((self.clock)(), received);
        }
    }
}

enum CheckSource {
    MirrorChyan { rid: String },
    Github { repo: String, rid: Option<String> },
}

async fn check_mirror_chyan(
    client: &Arc<dyn UpdateHttpClient>,
    rid: &str,
    channel: UpdateChannel,
    current_version: &str,
) -> Result<Option<CheckedUpdate>, UpdateError> {
    let release =
        mirror_chyan::check(client.as_ref(), rid, channel.as_str(), current_version).await?;
    let Ok(version) = semver::parse(&release.version) else {
        return Err(UpdateError::new(
            UpdateFailure::InvalidResponse,
            format!(
                "MirrorChyan returned an unparsable version ({})",
                release.version
            ),
        ));
    };
    let current = semver::parse(current_version).ok();
    let newer = current.as_ref().is_none_or(|current| version > *current);
    if !newer {
        return Ok(None);
    }
    Ok(Some(CheckedUpdate {
        pending: PendingUpdate::MirrorChyan {
            rid: rid.to_string(),
        },
        version: release.version,
        note: release.note,
    }))
}

async fn check_github(
    client: &Arc<dyn UpdateHttpClient>,
    repo: &str,
    rid: Option<&str>,
    channel: UpdateChannel,
    current_version: &str,
) -> Result<Option<CheckedUpdate>, UpdateError> {
    if let Some((release, version)) = mirror_pinned(client, rid, channel, current_version).await {
        let current = semver::parse(current_version).ok();
        let newer = current.as_ref().is_none_or(|current| version > *current);
        if !newer {
            return Ok(None);
        }
        return Ok(Some(CheckedUpdate {
            pending: PendingUpdate::Github {
                repo: repo.to_string(),
                pick: GithubPick::Pinned {
                    version: release.version.clone(),
                },
            },
            version: release.version,
            note: release.note,
        }));
    }
    let release =
        github::latest_release(client.as_ref(), repo, channel.as_str(), current_version).await?;
    let Some(release) = release else {
        return Ok(None);
    };
    Ok(Some(CheckedUpdate {
        pending: PendingUpdate::Github {
            repo: repo.to_string(),
            pick: GithubPick::Resolved {
                url: release.url,
                sha256: release.sha256,
            },
        },
        version: release.version,
        note: release.note,
    }))
}

/// MirrorChyan's anonymous answer, but only when it carries a parseable
/// version. Any other outcome lets GitHub choose its own latest release.
async fn mirror_pinned(
    client: &Arc<dyn UpdateHttpClient>,
    rid: Option<&str>,
    channel: UpdateChannel,
    current_version: &str,
) -> Option<(mirror_chyan::MirrorRelease, semver::Version)> {
    let release =
        mirror_chyan::precheck(client.as_ref(), rid?, channel.as_str(), current_version).await?;
    let version = semver::parse(&release.version).ok()?;
    Some((release, version))
}

async fn run_download(
    state: &UpdateState,
    client: &Arc<dyn UpdateHttpClient>,
    pending: &PendingUpdate,
    cdk: &str,
    channel: UpdateChannel,
    cancelled: &AtomicBool,
    generation: u64,
    dirs: &UpdateDirs,
) -> Result<DownloadOutcome, UpdateError> {
    let (version_label, current_version) = {
        let inner = state.lock();
        let current = inner.status.current_version.clone();
        let label = inner
            .status
            .latest_version
            .clone()
            .unwrap_or_else(|| current.clone());
        (label, current)
    };
    let (url, digest) = match pending {
        PendingUpdate::MirrorChyan { rid } => {
            let request = CredentialRequest::begin(state.clone(), cdk);
            let (release, observation) = mirror_chyan::resolve_observed(
                client.as_ref(),
                rid,
                channel.as_str(),
                &current_version,
                cdk,
            )
            .await;
            if let Some(request) = request {
                request.finish(observation);
            }
            let release = release?;
            state.advance_to_downloading(generation);
            (
                release.url.expect("resolve validates the URL"),
                release.sha256.expect("resolve validates the digest"),
            )
        }
        PendingUpdate::Github {
            pick: GithubPick::Resolved { url, sha256 },
            ..
        } => {
            state.advance_to_downloading(generation);
            (url.clone(), sha256.clone())
        }
        PendingUpdate::Github {
            repo,
            pick: GithubPick::Pinned { version },
        } => {
            let release = github::release_for_version(client.as_ref(), repo, version)
                .await?
                .ok_or_else(|| {
                    UpdateError::new(
                        UpdateFailure::NoMatchingAsset,
                        format!("GitHub has no release tagged {version}"),
                    )
                })?;
            state.advance_to_downloading(generation);
            (release.url, release.sha256)
        }
    };
    let progress_state = state.clone();
    let sampler_state = state.clone();
    let sampler = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(500));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            sampler_state.sample_rate(generation);
        }
    });
    let outcome = downloader::download_apk(
        client.as_ref(),
        &url,
        &digest,
        &dirs.download_dir,
        &version_label,
        cancelled,
        move |received, total| progress_state.report_progress(generation, received, total),
    )
    .await;
    sampler.abort();
    outcome
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// The project metadata facts the update sources need. Normalization of the
/// raw metadata strings (owner/repo reduction, rid trimming) happens in the
/// source modules.
#[derive(Debug, Clone, Default)]
pub struct RepoInfo {
    pub mirrorchyan_rid: Option<String>,
    pub github: Option<String>,
}

fn repo_info(app_state: &crate::AppState) -> RepoInfo {
    let metadata = app_state
        .project
        .read()
        .ok()
        .and_then(|project| project.as_ref().map(|project| project.metadata.clone()))
        .unwrap_or_default();
    RepoInfo {
        mirrorchyan_rid: metadata.mirrorchyan_rid,
        github: metadata.github,
    }
}

/// Where update artifacts live: preferences beside the rest of the app data,
/// downloads in a scratch subdirectory of the cache.
#[derive(Clone)]
pub struct UpdateDirs {
    prefs_dir: PathBuf,
    download_dir: PathBuf,
}

pub fn resolve_dirs(app: &AppHandle) -> Result<UpdateDirs, String> {
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?;
    let cache_dir = app
        .path()
        .app_cache_dir()
        .map_err(|error| error.to_string())?;
    Ok(UpdateDirs {
        prefs_dir: data_dir,
        download_dir: cache_dir.join("updates"),
    })
}

fn dirs_or_storage_failure(
    app: &AppHandle,
    state: &UpdateState,
) -> Result<UpdateDirs, UpdateStatus> {
    match resolve_dirs(app) {
        Ok(dirs) => Ok(dirs),
        Err(detail) => {
            let mut inner = state.lock();
            inner.status.phase = UpdatePhase::Idle;
            inner.status.failure = Some(UpdateFailure::Storage);
            inner.status.failure_detail = Some(detail);
            Err(inner.status.clone())
        }
    }
}

/// Asks the Android shell to hand the downloaded APK to the system installer.
/// Returns `ok` or a short error code agreed with `RuntimeBridge`.
#[cfg(target_os = "android")]
fn install_apk(path: &str) -> Result<(), UpdateError> {
    let bridge_class = crate::runtime::runtime_bridge_class()
        .map_err(|error| UpdateError::new(UpdateFailure::Internal, error.to_string()))?;
    let vm = crate::runtime::java_vm().ok_or_else(|| {
        UpdateError::new(
            UpdateFailure::Storage,
            "the Java runtime has not been initialized",
        )
    })?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| UpdateError::new(UpdateFailure::Internal, error.to_string()))?;
    let _ = env.exception_clear();
    let java_path = env
        .new_string(path)
        .map_err(|error| UpdateError::new(UpdateFailure::Internal, error.to_string()))?;
    let value = match env.call_static_method(
        bridge_class,
        "installUpdateApk",
        "(Ljava/lang/String;)Ljava/lang/String;",
        &[jni::objects::JValue::Object(&java_path)],
    ) {
        Ok(value) => value,
        Err(error) => {
            let _ = env.exception_clear();
            return Err(UpdateError::new(
                UpdateFailure::Internal,
                format!("installUpdateApk failed: {error}"),
            ));
        }
    };
    let object = value
        .l()
        .map_err(|error| UpdateError::new(UpdateFailure::Internal, error.to_string()))?;
    let text = jni::objects::JString::from(object);
    let code = match env.get_string(&text) {
        Ok(code) => code.to_string_lossy().into_owned(),
        Err(error) => {
            let _ = env.exception_clear();
            return Err(UpdateError::new(
                UpdateFailure::Internal,
                format!("installUpdateApk returned no code: {error}"),
            ));
        }
    };
    match code.as_str() {
        "ok" => Ok(()),
        "fileInvalid" | "noContext" => Err(UpdateError::new(
            UpdateFailure::Storage,
            format!("the installer rejected the APK ({code})"),
        )),
        "installerNotFound" => Err(UpdateError::new(
            UpdateFailure::InstallerNotFound,
            "no package installer activity is available",
        )),
        other => Err(UpdateError::new(
            UpdateFailure::Internal,
            format!("the installer reported {other}"),
        )),
    }
}

/// Desktop builds have nothing to hand the APK to; the error keeps the
/// never-reject command contract intact.
#[cfg(not(target_os = "android"))]
fn install_apk(_path: &str) -> Result<(), UpdateError> {
    Err(UpdateError::new(
        UpdateFailure::InstallerNotFound,
        "in-app install requires the Android shell",
    ))
}

#[tauri::command]
pub async fn update_get_status(state: State<'_, UpdateState>) -> Result<UpdateStatus, ()> {
    Ok(state.lock().status.clone())
}

#[tauri::command]
pub async fn update_check(
    state: State<'_, UpdateState>,
    app_state: State<'_, crate::AppState>,
) -> Result<UpdateStatus, ()> {
    {
        let mut inner = state.lock();
        if !inner.status.phase.is_active() {
            inner.archive_project = app_state
                .project()
                .map(|project| project.name.clone())
                .unwrap_or_default();
        }
    }
    Ok(state.begin_check(repo_info(&app_state)))
}

#[tauri::command]
pub async fn update_resolve(
    app: AppHandle,
    state: State<'_, UpdateState>,
) -> Result<UpdateStatus, ()> {
    match dirs_or_storage_failure(&app, &state) {
        Ok(dirs) => Ok(state.begin_download(dirs)),
        Err(status) => Ok(status),
    }
}

#[tauri::command]
pub async fn update_cancel(state: State<'_, UpdateState>) -> Result<UpdateStatus, ()> {
    Ok(state.cancel())
}

#[tauri::command]
pub async fn update_install(state: State<'_, UpdateState>) -> Result<UpdateStatus, ()> {
    Ok(state.install())
}

#[tauri::command]
pub async fn update_get_prefs(state: State<'_, UpdateState>) -> Result<UpdatePrefs, ()> {
    Ok(state.lock().prefs.clone())
}

#[tauri::command]
pub async fn update_set_prefs(
    app: AppHandle,
    state: State<'_, UpdateState>,
    prefs: UpdatePrefs,
) -> Result<UpdatePrefs, ()> {
    match dirs_or_storage_failure(&app, &state) {
        Ok(dirs) => Ok(state.set_prefs(&dirs, prefs)),
        Err(_) => Ok(state.lock().prefs.clone()),
    }
}

struct CredentialRequest {
    state: UpdateState,
    token: (u64, u64),
}
impl CredentialRequest {
    fn begin(state: UpdateState, expected_cdk: &str) -> Option<Self> {
        let token = {
            let mut inner = state.lock();
            if inner.prefs.cdk != expected_cdk {
                return None;
            }
            inner.credential.begin()
        };
        Some(Self { state, token })
    }
    fn finish(self, result: Result<Option<i64>, UpdateFailure>) {
        let mut inner = self.state.lock();
        if inner
            .credential
            .finish(self.token, result, ((self.state.clock)() / 1000) as i64)
        {
            if let Some(dir) = &inner.archive_dir {
                if let Err(error) = credential::save_expiry(
                    dir,
                    &inner.prefs.cdk,
                    inner.credential.status.expires_at_seconds,
                ) {
                    log::warn!("could not cache credential expiry: {error}");
                }
            }
        }
    }
}
impl Drop for CredentialRequest {
    fn drop(&mut self) {
        self.state.lock().credential.cancel(self.token);
    }
}

#[tauri::command]
pub async fn update_get_credential_status(
    state: State<'_, UpdateState>,
) -> Result<credential::CredentialStatus, ()> {
    Ok(state.lock().credential.status.clone())
}

#[tauri::command]
pub async fn update_validate_credential(
    state: State<'_, UpdateState>,
    app_state: State<'_, crate::AppState>,
) -> Result<credential::CredentialStatus, ()> {
    let prefs = state.lock().prefs.clone();
    let Some(request) = CredentialRequest::begin(state.inner().clone(), &prefs.cdk) else {
        return Ok(state.lock().credential.status.clone());
    };
    let result = match mirror_chyan::normalize_rid(
        repo_info(&app_state)
            .mirrorchyan_rid
            .as_deref()
            .unwrap_or(""),
    ) {
        Some(rid) => {
            mirror_chyan::validate_credential(
                state.client.as_ref(),
                &rid,
                prefs.channel.as_str(),
                &prefs.cdk,
            )
            .await
        }
        None => Err(UpdateFailure::ResourceNotFound),
    };
    request.finish(result);
    Ok(state.lock().credential.status.clone())
}

#[tauri::command]
pub async fn update_validate_github_token(
    state: State<'_, UpdateState>,
) -> Result<bool, UpdateFailure> {
    let token = state.lock().prefs.github_token.clone();
    github::validate_token(state.client.as_ref(), &token).await
}

#[tauri::command]
pub async fn update_get_release_notes(
    app: AppHandle,
    state: State<'_, UpdateState>,
    app_state: State<'_, crate::AppState>,
) -> Result<notes::ReleaseNotes, String> {
    let dirs = resolve_dirs(&app)?;
    let project = app_state.project().map_err(|error| error.to_string())?;
    let (channel, current_version) = {
        let inner = state.lock();
        (inner.prefs.channel, inner.status.current_version.clone())
    };
    Ok(notes::get(
        &dirs.prefs_dir,
        &project.name,
        channel,
        &current_version,
    ))
}

#[tauri::command]
pub async fn update_mark_release_notes_read(
    app: AppHandle,
    state: State<'_, UpdateState>,
    app_state: State<'_, crate::AppState>,
    version: String,
) -> Result<(), String> {
    let dirs = resolve_dirs(&app)?;
    let project = app_state.project().map_err(|error| error.to_string())?;
    let inner = state.lock();
    notes::mark_read(
        &dirs.prefs_dir,
        &project.name,
        inner.prefs.channel,
        &version,
    )
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::http::testing::StubClient;
    use super::*;

    #[test]
    fn credential_requests_bind_the_saved_code_and_leave_update_phase_unchanged() {
        let state = UpdateState::default();
        state.lock().prefs.cdk = "current".into();
        assert!(CredentialRequest::begin(state.clone(), "old").is_none());
        let request = CredentialRequest::begin(state.clone(), "current").unwrap();
        assert_eq!(state.lock().status.phase, UpdatePhase::Idle);
        request.finish(Ok(Some(4_000_000_000)));
        assert_eq!(
            state.lock().credential.status.state,
            credential::CredentialState::Valid
        );
        assert_eq!(state.lock().status.phase, UpdatePhase::Idle);
        assert!(!state.lock().credential.status.checking);
    }

    struct TestEnv {
        _temp: tempfile::TempDir,
        dirs: UpdateDirs,
    }

    fn test_env() -> TestEnv {
        let temp = tempfile::tempdir().unwrap();
        let dirs = UpdateDirs {
            prefs_dir: temp.path().join("data"),
            download_dir: temp.path().join("cache/updates"),
        };
        TestEnv { _temp: temp, dirs }
    }

    fn digest_of(content: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(content))
    }

    async fn wait_for_phase(state: &UpdateState, phase: UpdatePhase) {
        for _ in 0..300 {
            if state.lock().status.phase == phase {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for phase {phase:?}");
    }

    fn mirror_body(version: &str) -> String {
        format!(
            r#"{{"code": 0, "message": "success", "data": {{"version_name": "{version}", "release_note": "note for {version}"}}}}"#
        )
    }

    fn github_prefs() -> UpdatePrefs {
        UpdatePrefs {
            source: UpdateSource::Github,
            channel: UpdateChannel::Stable,
            cdk: String::new(),
            ..UpdatePrefs::default()
        }
    }

    fn state_with_clock(
        client: Arc<StubClient>,
        now_millis: Arc<std::sync::atomic::AtomicU64>,
    ) -> UpdateState {
        UpdateState {
            inner: Arc::new(Mutex::new(Inner::default())),
            client,
            clock: Arc::new(move || now_millis.load(Ordering::Relaxed)),
        }
    }

    #[test]
    fn pending_size_is_unknown_until_the_download_reports_it() {
        let mirror = PendingUpdate::MirrorChyan { rid: "m9a".into() };
        let github_repo = PendingUpdate::Github {
            repo: "owner/repo".into(),
            pick: GithubPick::Resolved {
                url: "https://example.test/a.apk".into(),
                sha256: digest_of(b"a").into(),
            },
        };
        assert_eq!(mirror.size(), None);
        assert_eq!(github_repo.size(), None);
    }

    #[tokio::test]
    async fn a_project_without_update_sources_is_up_to_date() {
        let state = UpdateState::with_client(Arc::new(StubClient::new()));

        let status = state.begin_check(RepoInfo::default());

        assert_eq!(status.phase, UpdatePhase::UpToDate);
        assert_eq!(status.latest_version.as_deref(), Some(APP_VERSION));
        assert!(status.failure.is_none());
    }

    #[tokio::test]
    async fn a_failed_check_lands_on_idle_with_the_failure_code() {
        // MirrorChyan is the default source; the stub has no script, so
        // the request fails with a transport error.
        let state = UpdateState::with_client(Arc::new(StubClient::new()));

        state.begin_check(RepoInfo {
            mirrorchyan_rid: Some("m9a".to_string()),
            github: None,
        });
        wait_for_phase(&state, UpdatePhase::Idle).await;

        let status = state.lock().status.clone();
        assert_eq!(status.failure, Some(UpdateFailure::Network));
        assert!(status.latest_version.is_none());
    }

    #[tokio::test]
    async fn a_newer_mirror_release_becomes_available() {
        let client = Arc::new(StubClient::new().with_body("latest", 200, mirror_body("99.0.0")));
        let state = UpdateState::with_client(client.clone());

        state.begin_check(RepoInfo {
            mirrorchyan_rid: Some("m9a".to_string()),
            github: Some("github.com/owner/repo".to_string()),
        });
        wait_for_phase(&state, UpdatePhase::Available).await;

        let status = state.lock().status.clone();
        assert_eq!(status.latest_version.as_deref(), Some("99.0.0"));
        assert_eq!(status.release_note.as_deref(), Some("note for 99.0.0"));
        assert!(status.failure.is_none());
        // The default source is MirrorChyan, so GitHub is never asked.
        assert_eq!(client.requested_urls().len(), 1);
    }

    #[tokio::test]
    async fn an_equal_mirror_version_is_up_to_date() {
        let client = Arc::new(StubClient::new().with_body("latest", 200, mirror_body(APP_VERSION)));
        let state = UpdateState::with_client(client);

        state.begin_check(RepoInfo {
            mirrorchyan_rid: Some("m9a".to_string()),
            github: None,
        });
        wait_for_phase(&state, UpdatePhase::UpToDate).await;

        let status = state.lock().status.clone();
        assert_eq!(status.phase, UpdatePhase::UpToDate);
        assert_eq!(status.latest_version.as_deref(), Some(APP_VERSION));
    }

    #[tokio::test]
    async fn resolving_without_a_cdk_fails_but_keeps_the_update_available() {
        let client = Arc::new(StubClient::new().with_body("latest", 200, mirror_body("99.0.0")));
        let state = UpdateState::with_client(client.clone());
        let env = test_env();

        state.begin_check(RepoInfo {
            mirrorchyan_rid: Some("m9a".to_string()),
            github: None,
        });
        wait_for_phase(&state, UpdatePhase::Available).await;

        state.begin_download(env.dirs.clone());
        wait_for_phase(&state, UpdatePhase::Available).await;

        let status = state.lock().status.clone();
        assert_eq!(status.failure, Some(UpdateFailure::CdkRequired));
        assert!(status.apk_path.is_none());
        // The resolve call never fired: the CDK gate is local.
        assert_eq!(client.requested_urls().len(), 1);
    }

    #[tokio::test]
    async fn a_full_mirror_flow_downloads_a_verified_apk() {
        let digest = digest_of(b"apk bytes");
        let resolve_body = format!(
            r#"{{"code": 0, "message": "success", "data": {{"version_name": "99.0.0", "url": "https://cdn.test/app.apk", "sha256": "{digest}"}}}}"#
        );
        let stream = http::testing::StreamSpec {
            status: 200,
            content_length: Some(9),
            chunks: vec![Ok(b"apk bytes".to_vec())],
        };
        let client = Arc::new(
            StubClient::new()
                .with_body("latest", 200, mirror_body("99.0.0"))
                .with_body("latest", 200, resolve_body)
                .with_stream("app.apk", stream),
        );
        let state = UpdateState::with_client(client.clone());
        let env = test_env();

        state.begin_check(RepoInfo {
            mirrorchyan_rid: Some("m9a".to_string()),
            github: None,
        });
        wait_for_phase(&state, UpdatePhase::Available).await;

        state.set_prefs(
            &env.dirs,
            UpdatePrefs {
                source: UpdateSource::Auto,
                channel: UpdateChannel::Stable,
                cdk: "  cdk-key  ".to_string(),
                ..UpdatePrefs::default()
            },
        );
        state.begin_download(env.dirs.clone());
        wait_for_phase(&state, UpdatePhase::Available).await;

        let status = state.lock().status.clone();
        assert!(status.failure.is_none(), "{:?}", status.failure_detail);
        let apk_path = status.apk_path.expect("the apk is ready");
        assert_eq!(std::fs::read(&apk_path).unwrap(), b"apk bytes");
        assert_eq!(status.downloaded_bytes, Some(9));
        assert_eq!(status.total_bytes, Some(9));
        // Second request is the resolve, and it carried the trimmed CDK.
        assert!(client.requested_urls()[1].contains("cdk=cdk-key"));
    }

    #[tokio::test]
    async fn the_github_source_flows_through_asset_selection() {
        let digest = digest_of(b"github apk");
        let abi = github::abi_tags()[0];
        let asset_name = format!("app-{abi}.apk");
        let releases = format!(
            r#"[{{"tag_name": "v2.0.0", "prerelease": false, "body": "gh note", "assets": [{{"name": "{asset_name}", "size": 11, "browser_download_url": "https://github.com/owner/repo/releases/download/v2.0.0/{asset_name}", "digest": "sha256:{digest}"}}]}}]"#
        );
        let stream = http::testing::StreamSpec {
            status: 200,
            content_length: Some(10),
            chunks: vec![Ok(b"github apk".to_vec())],
        };
        let client = Arc::new(
            StubClient::new()
                .with_body("page=1", 200, releases)
                .with_body("page=2", 200, "[]")
                .with_stream(&asset_name, stream),
        );
        let state = UpdateState::with_client(client.clone());
        let env = test_env();

        state.set_prefs(
            &env.dirs,
            UpdatePrefs {
                source: UpdateSource::Github,
                ..UpdatePrefs::default()
            },
        );
        state.lock().prefs.github_token = "ghp_test".into();
        state.begin_check(RepoInfo {
            mirrorchyan_rid: None,
            github: Some("https://github.com/owner/repo".to_string()),
        });
        wait_for_phase(&state, UpdatePhase::Available).await;
        assert_eq!(state.lock().status.latest_version.as_deref(), Some("2.0.0"));

        state.begin_download(env.dirs.clone());
        wait_for_phase(&state, UpdatePhase::Available).await;

        let status = state.lock().status.clone();
        assert!(status.failure.is_none(), "{:?}", status.failure_detail);
        assert_eq!(
            std::fs::read(status.apk_path.as_ref().unwrap()).unwrap(),
            b"github apk"
        );
        for (url, headers) in client
            .requested_urls()
            .iter()
            .zip(client.requested_headers())
        {
            let auth = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("authorization"));
            if url.starts_with("https://api.github.com/") {
                assert_eq!(
                    auth.map(|(_, value)| value.as_str()),
                    Some("Bearer ghp_test")
                );
            } else {
                assert!(auth.is_none(), "unexpected token for {url}");
            }
        }
    }

    #[tokio::test]
    async fn the_github_source_takes_its_version_from_mirrorchyan() {
        let client = Arc::new(StubClient::new().with_body("latest", 200, mirror_body("1.5.0")));
        let state = UpdateState::with_client(client.clone());
        let env = test_env();
        state.set_prefs(&env.dirs, github_prefs());

        state.begin_check(RepoInfo {
            mirrorchyan_rid: Some("m9a".to_string()),
            github: Some("https://github.com/owner/repo".to_string()),
        });
        wait_for_phase(&state, UpdatePhase::Available).await;

        let status = state.lock().status.clone();
        assert_eq!(status.latest_version.as_deref(), Some("1.5.0"));
        assert_eq!(status.release_note.as_deref(), Some("note for 1.5.0"));
        assert_eq!(client.requested_urls().len(), 1);
    }

    #[tokio::test]
    async fn an_equal_mirror_pin_on_the_github_source_is_up_to_date() {
        let client = Arc::new(StubClient::new().with_body("latest", 200, mirror_body(APP_VERSION)));
        let state = UpdateState::with_client(client.clone());
        let env = test_env();
        state.set_prefs(&env.dirs, github_prefs());

        state.begin_check(RepoInfo {
            mirrorchyan_rid: Some("m9a".to_string()),
            github: Some("https://github.com/owner/repo".to_string()),
        });
        wait_for_phase(&state, UpdatePhase::UpToDate).await;

        assert_eq!(client.requested_urls().len(), 1);
    }

    #[tokio::test]
    async fn an_unusable_mirror_pin_falls_back_to_github() {
        let digest = digest_of(b"github apk");
        let abi = github::abi_tags()[0];
        let asset_name = format!("app-{abi}.apk");
        let releases = format!(
            r#"[{{"tag_name": "v2.0.0", "prerelease": false, "assets": [{{"name": "{asset_name}", "browser_download_url": "https://github.com/owner/repo/releases/download/v2.0.0/{asset_name}", "digest": "sha256:{digest}"}}]}}]"#
        );
        let client = Arc::new(
            StubClient::new()
                .with_body("latest", 200, mirror_body("nightly"))
                .with_body("page=1", 200, releases)
                .with_body("page=2", 200, "[]"),
        );
        let state = UpdateState::with_client(client.clone());
        let env = test_env();
        state.set_prefs(&env.dirs, github_prefs());

        state.begin_check(RepoInfo {
            mirrorchyan_rid: Some("m9a".to_string()),
            github: Some("https://github.com/owner/repo".to_string()),
        });
        wait_for_phase(&state, UpdatePhase::Available).await;

        assert_eq!(state.lock().status.latest_version.as_deref(), Some("2.0.0"));
        assert_eq!(client.requested_urls().len(), 3);
    }

    #[tokio::test]
    async fn an_unknown_mirror_resource_falls_back_to_github() {
        let digest = digest_of(b"github apk");
        let abi = github::abi_tags()[0];
        let asset_name = format!("app-{abi}.apk");
        let releases = format!(
            r#"[{{"tag_name": "v2.0.0", "prerelease": false, "assets": [{{"name": "{asset_name}", "browser_download_url": "https://github.com/owner/repo/releases/download/v2.0.0/{asset_name}", "digest": "sha256:{digest}"}}]}}]"#
        );
        let client = Arc::new(
            StubClient::new()
                .with_body(
                    "latest",
                    404,
                    br#"{"code":8001,"message":"resource not found","data":null}"#.to_vec(),
                )
                .with_body("page=1", 200, releases)
                .with_body("page=2", 200, "[]"),
        );
        let state = UpdateState::with_client(client.clone());
        let env = test_env();
        state.set_prefs(&env.dirs, github_prefs());

        state.begin_check(RepoInfo {
            mirrorchyan_rid: Some("m9a".to_string()),
            github: Some("https://github.com/owner/repo".to_string()),
        });
        wait_for_phase(&state, UpdatePhase::Available).await;

        assert_eq!(state.lock().status.latest_version.as_deref(), Some("2.0.0"));
        assert_eq!(client.requested_urls().len(), 3);
    }

    #[tokio::test]
    async fn a_mirror_pinned_github_download_uses_the_pinned_tag() {
        let digest = digest_of(b"pinned apk");
        let abi = github::abi_tags()[0];
        let newer_asset = format!("app-1.6.0-{abi}.apk");
        let pinned_asset = format!("app-1.5.0-{abi}.apk");
        let releases = format!(
            r#"[
                {{"tag_name": "v1.6.0", "prerelease": false, "assets": [{{"name": "{newer_asset}", "browser_download_url": "https://github.com/owner/repo/releases/download/v1.6.0/{newer_asset}", "digest": "sha256:{digest}"}}]}},
                {{"tag_name": "v1.5.0", "prerelease": false, "assets": [{{"name": "{pinned_asset}", "browser_download_url": "https://github.com/owner/repo/releases/download/v1.5.0/{pinned_asset}", "digest": "sha256:{digest}"}}]}}
            ]"#
        );
        let stream = http::testing::StreamSpec {
            status: 200,
            content_length: Some(10),
            chunks: vec![Ok(b"pinned apk".to_vec())],
        };
        let client = Arc::new(
            StubClient::new()
                .with_body("latest", 200, mirror_body("1.5.0"))
                .with_body("page=1", 200, releases)
                .with_body("page=2", 200, "[]")
                .with_stream(&pinned_asset, stream),
        );
        let state = UpdateState::with_client(client.clone());
        let env = test_env();
        state.set_prefs(&env.dirs, github_prefs());

        state.lock().prefs.github_token = "ghp_test".into();
        state.begin_check(RepoInfo {
            mirrorchyan_rid: Some("m9a".to_string()),
            github: Some("https://github.com/owner/repo".to_string()),
        });
        wait_for_phase(&state, UpdatePhase::Available).await;
        state.begin_download(env.dirs.clone());
        wait_for_phase(&state, UpdatePhase::Available).await;

        let status = state.lock().status.clone();
        assert!(status.failure.is_none(), "{:?}", status.failure_detail);
        assert_eq!(status.latest_version.as_deref(), Some("1.5.0"));
        assert_eq!(
            std::fs::read(status.apk_path.as_ref().unwrap()).unwrap(),
            b"pinned apk"
        );
        for (url, headers) in client
            .requested_urls()
            .iter()
            .zip(client.requested_headers())
        {
            let auth = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("authorization"));
            if url.starts_with("https://api.github.com/") {
                assert_eq!(
                    auth.map(|(_, value)| value.as_str()),
                    Some("Bearer ghp_test")
                );
            } else {
                assert!(auth.is_none(), "unexpected token for {url}");
            }
        }
    }

    #[tokio::test]
    async fn a_missing_mirror_pinned_tag_reports_no_matching_asset() {
        let digest = digest_of(b"github apk");
        let abi = github::abi_tags()[0];
        let asset_name = format!("app-{abi}.apk");
        let releases = format!(
            r#"[{{"tag_name": "v1.6.0", "prerelease": false, "assets": [{{"name": "{asset_name}", "browser_download_url": "https://github.com/owner/repo/releases/download/v1.6.0/{asset_name}", "digest": "sha256:{digest}"}}]}}]"#
        );
        let client = Arc::new(
            StubClient::new()
                .with_body("latest", 200, mirror_body("1.7.0"))
                .with_body("page=1", 200, releases)
                .with_body("page=2", 200, "[]"),
        );
        let state = UpdateState::with_client(client);
        let env = test_env();
        state.set_prefs(&env.dirs, github_prefs());

        state.begin_check(RepoInfo {
            mirrorchyan_rid: Some("m9a".to_string()),
            github: Some("https://github.com/owner/repo".to_string()),
        });
        wait_for_phase(&state, UpdatePhase::Available).await;
        state.begin_download(env.dirs.clone());
        wait_for_phase(&state, UpdatePhase::Available).await;

        let status = state.lock().status.clone();
        assert_eq!(status.failure, Some(UpdateFailure::NoMatchingAsset));
        assert!(status.apk_path.is_none());
    }

    #[tokio::test]
    async fn installing_without_a_ready_apk_changes_nothing() {
        let state = UpdateState::with_client(Arc::new(StubClient::new()));
        let before = state.lock().status.clone();

        let after = state.install();

        assert_eq!(after.phase, before.phase);
        assert_eq!(after.phase, UpdatePhase::Idle);
    }

    #[tokio::test]
    async fn a_failed_install_lands_on_install_failed() {
        let env = test_env();
        let client = Arc::new(StubClient::new());
        let state = UpdateState::with_client(client);
        // Simulate a completed download without the network.
        let apk_path = env.dirs.download_dir.join("mta-9.9.9-abcdef.apk");
        std::fs::create_dir_all(&env.dirs.download_dir).unwrap();
        std::fs::write(&apk_path, b"apk").unwrap();
        {
            let mut inner = state.lock();
            inner.status = UpdateStatus {
                phase: UpdatePhase::Available,
                latest_version: Some("9.9.9".to_string()),
                apk_path: Some(apk_path.to_string_lossy().into_owned()),
                downloaded_bytes: Some(3),
                total_bytes: Some(3),
                ..UpdateStatus::new(UpdatePhase::Available)
            };
        }

        // On desktop there is no installer; the failure must be reported, not
        // rejected through the IPC boundary.
        let status = state.install();
        assert_eq!(status.phase, UpdatePhase::InstallFailed);
        assert_eq!(status.failure, Some(UpdateFailure::InstallerNotFound));

        // And a retry stays possible from the failed phase.
        let retry = state.install();
        assert_eq!(retry.phase, UpdatePhase::InstallFailed);
    }

    #[tokio::test]
    async fn cancel_without_a_task_is_a_no_op() {
        let state = UpdateState::with_client(Arc::new(StubClient::new()));
        let before = state.lock().status.clone();
        let after = state.cancel();
        assert_eq!(after.phase, before.phase);
    }

    #[tokio::test]
    async fn stale_task_progress_does_not_replace_current_download_state() {
        let state = UpdateState::with_client(Arc::new(StubClient::new()));
        let task = tokio::spawn(std::future::pending::<()>());
        {
            let mut inner = state.lock();
            inner.generation = 7;
            inner.status.phase = UpdatePhase::Downloading;
            inner.status.downloaded_bytes = Some(42);
            inner.status.total_bytes = Some(42);
            inner.task = Some(TaskHandle {
                abort: task.abort_handle(),
                cancelled: Arc::new(AtomicBool::new(false)),
                generation: 7,
            });
        }

        state.report_progress(8, 6, Some(99));

        let status = state.lock().status.clone();
        assert_eq!(status.downloaded_bytes, Some(42));
        assert_eq!(status.total_bytes, Some(42));
        assert_eq!(status.bytes_per_second, None);
        task.abort();
    }

    #[tokio::test]
    async fn download_progress_samples_rate_and_a_stall_drops_it_to_zero() {
        let now = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let state = state_with_clock(Arc::new(StubClient::new()), Arc::clone(&now));
        let task = tokio::spawn(std::future::pending::<()>());
        {
            let mut inner = state.lock();
            inner.generation = 9;
            inner.status.phase = UpdatePhase::Downloading;
            inner.task = Some(TaskHandle {
                abort: task.abort_handle(),
                cancelled: Arc::new(AtomicBool::new(false)),
                generation: 9,
            });
        }

        state.report_progress(9, 0, Some(2048));
        assert_eq!(state.lock().status.bytes_per_second, None);

        now.store(1_000, Ordering::Relaxed);
        state.report_progress(9, 1024, Some(2048));
        assert_eq!(state.lock().status.bytes_per_second, Some(1024));

        now.store(6_000, Ordering::Relaxed);
        state.sample_rate(9);
        assert_eq!(state.lock().status.bytes_per_second, Some(0));
        task.abort();
    }

    #[tokio::test]
    async fn finished_downloads_clear_the_rate() {
        let now = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let state = state_with_clock(Arc::new(StubClient::new()), Arc::clone(&now));
        let task = tokio::spawn(std::future::pending::<()>());
        {
            let mut inner = state.lock();
            inner.generation = 3;
            inner.status.phase = UpdatePhase::Downloading;
            inner.status.downloaded_bytes = Some(2048);
            inner.status.total_bytes = Some(2048);
            inner.task = Some(TaskHandle {
                abort: task.abort_handle(),
                cancelled: Arc::new(AtomicBool::new(false)),
                generation: 3,
            });
        }

        state.sample_rate(3);
        now.store(1_000, Ordering::Relaxed);
        state.sample_rate(3);
        assert_eq!(state.lock().status.bytes_per_second, Some(0));

        state.finish_download(
            3,
            Ok(DownloadOutcome {
                path: PathBuf::from("/tmp/update.apk"),
                bytes: 2048,
            }),
            false,
        );

        let status = state.lock().status.clone();
        assert_eq!(status.bytes_per_second, None);
        task.abort();
    }

    #[tokio::test]
    async fn failed_downloads_clear_the_rate() {
        let now = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let state = state_with_clock(Arc::new(StubClient::new()), Arc::clone(&now));
        let task = tokio::spawn(std::future::pending::<()>());
        {
            let mut inner = state.lock();
            inner.generation = 5;
            inner.status.phase = UpdatePhase::Downloading;
            inner.status.downloaded_bytes = Some(1024);
            inner.status.total_bytes = Some(4096);
            inner.status.bytes_per_second = Some(1024);
            inner.task = Some(TaskHandle {
                abort: task.abort_handle(),
                cancelled: Arc::new(AtomicBool::new(false)),
                generation: 5,
            });
        }

        state.finish_download(
            5,
            Err(UpdateError::new(
                UpdateFailure::DownloadFailed,
                "the stream stopped",
            )),
            false,
        );

        let status = state.lock().status.clone();
        assert_eq!(status.bytes_per_second, None);
        task.abort();
    }

    #[tokio::test]
    async fn cancelling_a_download_clears_the_rate() {
        let now = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let state = state_with_clock(Arc::new(StubClient::new()), Arc::clone(&now));
        let task = tokio::spawn(std::future::pending::<()>());
        {
            let mut inner = state.lock();
            inner.generation = 11;
            inner.status.phase = UpdatePhase::Downloading;
            inner.status.downloaded_bytes = Some(1024);
            inner.status.total_bytes = Some(4096);
            inner.task = Some(TaskHandle {
                abort: task.abort_handle(),
                cancelled: Arc::new(AtomicBool::new(false)),
                generation: 11,
            });
        }

        state.sample_rate(11);
        now.store(1_000, Ordering::Relaxed);
        state.sample_rate(11);
        assert_eq!(state.lock().status.bytes_per_second, Some(0));

        state.cancel();

        let status = state.lock().status.clone();
        assert_eq!(status.phase, UpdatePhase::Available);
        assert_eq!(status.bytes_per_second, None);
        task.abort();
    }

    #[tokio::test]
    async fn a_late_finish_after_cancel_does_not_resurrect_the_download() {
        let state = UpdateState::with_client(Arc::new(StubClient::new()));
        let task = tokio::spawn(std::future::pending::<()>());
        {
            let mut inner = state.lock();
            inner.generation = 4;
            inner.status.phase = UpdatePhase::Downloading;
            inner.task = Some(TaskHandle {
                abort: task.abort_handle(),
                cancelled: Arc::new(AtomicBool::new(false)),
                generation: 4,
            });
        }

        state.cancel();
        state.finish_download(
            4,
            Ok(DownloadOutcome {
                path: PathBuf::from("/tmp/late.apk"),
                bytes: 123,
            }),
            false,
        );

        let status = state.lock().status.clone();
        assert_eq!(status.phase, UpdatePhase::Available);
        assert_eq!(status.downloaded_bytes, None);
        assert_eq!(status.total_bytes, None);
        assert_eq!(status.apk_path, None);
    }

    #[tokio::test]
    async fn prefs_round_trip_through_the_state_and_disk() {
        let env = test_env();
        let state = UpdateState::with_client(Arc::new(StubClient::new()));

        let saved = state.set_prefs(
            &env.dirs,
            UpdatePrefs {
                source: UpdateSource::Mirrorchyan,
                channel: UpdateChannel::Beta,
                cdk: "  key-1  ".to_string(),
                ..UpdatePrefs::default()
            },
        );
        assert_eq!(saved.cdk, "key-1");

        // A fresh state loads the same prefs from disk.
        let reloaded = UpdateState::with_client(Arc::new(StubClient::new()));
        reloaded.load_prefs(&env.dirs);
        assert_eq!(reloaded.lock().prefs, saved);
    }

    #[test]
    fn failed_prefs_save_keeps_the_cached_preferences() {
        let env = test_env();
        let state = UpdateState::with_client(Arc::new(StubClient::new()));
        let mut dirs = env.dirs.clone();
        std::fs::create_dir_all(&dirs.prefs_dir).unwrap();
        let blocked = dirs.prefs_dir.join("file");
        std::fs::write(&blocked, "occupied").unwrap();
        dirs.prefs_dir = blocked;
        let saved = state.set_prefs(&dirs, github_prefs());
        assert_eq!(saved, UpdatePrefs::default());
        assert_eq!(state.lock().prefs, UpdatePrefs::default());
    }

    #[test]
    fn installed_version_prefers_resource_tag_over_app_version() {
        assert_eq!(installed_version_from("v1.5.0", "0.7.0"), "v1.5.0");
        assert_eq!(installed_version_from("  v2.0.0  ", "0.7.0"), "v2.0.0");
        assert_eq!(installed_version_from("", "0.7.0"), "0.7.0");
        assert_eq!(installed_version_from("   ", "0.7.0"), "0.7.0");
        assert_eq!(installed_version_from("abc1234", "0.7.0"), "abc1234");
    }

    #[tokio::test]
    async fn compares_updates_against_resource_version_not_shell_version() {
        let info = RepoInfo {
            mirrorchyan_rid: Some("m9a".to_string()),
            github: None,
        };

        // Equal resource version -> UpToDate (even though APP_VERSION is lower).
        let equal_client =
            Arc::new(StubClient::new().with_body("latest", 200, mirror_body("v1.5.0")));
        let equal_state =
            UpdateState::with_client_and_version(equal_client.clone(), "v1.5.0".to_string());
        equal_state.begin_check(info.clone());
        wait_for_phase(&equal_state, UpdatePhase::UpToDate).await;
        assert_eq!(equal_state.lock().status.current_version, "v1.5.0");
        assert_eq!(
            equal_state.lock().status.latest_version.as_deref(),
            Some("v1.5.0")
        );
        assert!(equal_client.requested_urls()[0].contains("current_version=v1.5.0"));

        // Higher remote version -> Available.
        let newer_client =
            Arc::new(StubClient::new().with_body("latest", 200, mirror_body("v1.6.0")));
        let newer_state = UpdateState::with_client_and_version(newer_client, "v1.5.0".to_string());
        newer_state.begin_check(info.clone());
        wait_for_phase(&newer_state, UpdatePhase::Available).await;
        assert_eq!(
            newer_state.lock().status.latest_version.as_deref(),
            Some("v1.6.0")
        );

        // Lower remote version -> UpToDate.
        let older_client =
            Arc::new(StubClient::new().with_body("latest", 200, mirror_body("v1.4.0")));
        let older_state = UpdateState::with_client_and_version(older_client, "v1.5.0".to_string());
        older_state.begin_check(info);
        wait_for_phase(&older_state, UpdatePhase::UpToDate).await;
        assert_eq!(
            older_state.lock().status.latest_version.as_deref(),
            Some("v1.5.0")
        );
    }
}
