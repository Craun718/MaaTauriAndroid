use crate::agent::AgentSession;
use crate::domain::types::{
    ControllerDefinition, ControllerSpec, ResolvedTask, ResourceDefinition,
};
use crate::run_diagnosis::{DiagSink, PipelineTransition};
#[cfg(target_os = "android")]
use jni::objects::{GlobalRef, JClass, JString};
use maa_framework::{
    common::MaaStatus, controller::Controller, notification::ResourceLoadError, resource::Resource,
    tasker::Tasker, AndroidNativeControllerConfig, AndroidScreenResolution,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("MaaFramework is unavailable: {0}")]
    LibraryNotLoaded(String),
    #[error("Android JNI bridge is unavailable: {0}")]
    JniBridge(String),
    #[error("the control unit is not connected")]
    ControlDisconnected,
    #[error("OCR model is incomplete: {0}")]
    OcrModelIncomplete(String),
    #[error("NCNN model is invalid: {0}")]
    NcnnModelInvalid(String),
    #[error("resource bundle {path} could not be loaded{details}")]
    ResourceBundleLoad { path: PathBuf, details: String },
    #[error("custom controller library {path} is unavailable: {reason}")]
    CustomControllerLibrary { path: PathBuf, reason: String },
    #[error("screen dimensions are unavailable")]
    ScreenSizeUnavailable,
    #[error("MaaFramework error: {0}")]
    Maa(String),
}

impl From<maa_framework::MaaError> for RuntimeError {
    fn from(value: maa_framework::MaaError) -> Self {
        Self::Maa(value.to_string())
    }
}

pub struct ActiveRun {
    pub execution_id: String,
    pub tasker: Arc<Tasker>,
    pub agent: Option<Arc<AgentSession>>,
}

pub struct MaaSessions {
    lease: Mutex<SessionLease>,
    pending_stop: Mutex<Option<String>>,
    finished_run: Mutex<Option<String>>,
    stop_requested: AtomicBool,
    /// Latched cause of the current run's stop, read when it ends. Only ever
    /// upgraded from the `User` default so a late manual tap cannot relabel a
    /// run the supervisor aborted.
    stop_origin: Mutex<StopOrigin>,
    /// Native taskers that refused to go idle within the drain timeout.
    ///
    /// MaaFramework destroys its `RuntimeCache` before joining the pipeline
    /// thread, so dropping the last handle while a task is still running is a
    /// use-after-free. Keeping the handle alive is the only safe fallback when
    /// the framework does not report idle.
    retired: Mutex<Vec<Arc<Tasker>>>,
}

static MAA_LIBRARY: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();

const TASKER_IDLE_POLL_INTERVAL: Duration = Duration::from_millis(5);
const TASKER_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_REPOST_INTERVAL: Duration = Duration::from_millis(800);

enum SessionLease {
    Idle,
    Preparing(String),
    Active(ActiveRun),
    Finishing(String),
}

impl Default for MaaSessions {
    fn default() -> Self {
        Self {
            lease: Mutex::new(SessionLease::Idle),
            pending_stop: Mutex::new(None),
            finished_run: Mutex::new(None),
            stop_requested: AtomicBool::new(false),
            stop_origin: Mutex::new(StopOrigin::default()),
            retired: Mutex::new(Vec::new()),
        }
    }
}

impl Drop for MaaSessions {
    fn drop(&mut self) {
        // A retired run is kept only because dropping it could abort the
        // process. At shutdown the OS reclaims those native objects.
        let mut retired = self
            .retired
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for tasker in retired.drain(..) {
            std::mem::forget(tasker);
        }
        drop(retired);

        let mut lease = self
            .lease
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let SessionLease::Active(run) = std::mem::replace(&mut *lease, SessionLease::Idle) {
            if let Some(agent) = &run.agent {
                agent.shutdown();
            }
            std::mem::forget(run.tasker);
        }
    }
}

impl MaaSessions {
    pub fn preparing_stop_requested(&self, execution_id: &str) -> bool {
        self.pending_stop
            .lock()
            .expect("pending stop lock poisoned")
            .as_deref()
            == Some(execution_id)
    }

    pub fn begin_preparing(&self, execution_id: &str) -> Result<bool, RuntimeError> {
        self.reclaim_retired();
        let previous = {
            let mut lease = self.lease.lock().expect("Maa run lock poisoned");
            match &*lease {
                SessionLease::Preparing(existing) if existing == execution_id => {
                    return Err(RuntimeError::Maa(
                        "the run is already preparing".to_string(),
                    ));
                }
                SessionLease::Preparing(_) => {
                    return Err(RuntimeError::Maa("another run is preparing".to_string()));
                }
                SessionLease::Active(run) => {
                    if run.tasker.is_running() || run.tasker.stopping() {
                        return Err(RuntimeError::Maa("a run is already active".to_string()));
                    }
                }
                SessionLease::Finishing(_) => {
                    return Err(RuntimeError::Maa(
                        "the previous run is still shutting down".to_string(),
                    ));
                }
                SessionLease::Idle => {}
            }
            // A run reached `Active` but never completed its teardown. It
            // reports idle above, so dropping it cannot race the pipeline
            // thread.
            let previous = take_active(&mut lease);
            *lease = SessionLease::Preparing(execution_id.to_string());
            previous
        };
        drop(previous);
        *self
            .finished_run
            .lock()
            .expect("finished run lock poisoned") = None;
        *self.stop_origin.lock().expect("stop origin lock poisoned") = StopOrigin::User;
        let stop_requested = self
            .pending_stop
            .lock()
            .expect("pending stop lock poisoned")
            .as_deref()
            == Some(execution_id);
        Ok(stop_requested)
    }

    pub fn request_stop(&self, execution_id: Option<&str>) -> Result<bool, RuntimeError> {
        self.request_stop_with(execution_id, || {})
    }

    /// Records a stop the run supervisor owns (a fatal health finding or the
    /// run duration limit) so the terminal message and telemetry do not report
    /// it as a manual stop.
    pub fn request_stop_origin(
        &self,
        execution_id: Option<&str>,
        origin: StopOrigin,
    ) -> Result<bool, RuntimeError> {
        self.request_stop_with_origin(execution_id, origin, || {})
    }

    pub fn request_stop_with<F>(
        &self,
        execution_id: Option<&str>,
        on_stopping: F,
    ) -> Result<bool, RuntimeError>
    where
        F: FnOnce(),
    {
        self.request_stop_with_origin(execution_id, StopOrigin::User, on_stopping)
    }

    pub fn request_stop_with_origin<F>(
        &self,
        execution_id: Option<&str>,
        origin: StopOrigin,
        on_stopping: F,
    ) -> Result<bool, RuntimeError>
    where
        F: FnOnce(),
    {
        {
            let lease = self.lease.lock().expect("Maa run lock poisoned");
            let lease_id = lease_id(&*lease);
            if let Some(requested) = execution_id {
                if lease_id.is_some_and(|current| current != requested) {
                    return Err(RuntimeError::Maa(
                        "execution id does not match the active run".to_string(),
                    ));
                }
            }
            // Latch a supervisor-owned cause. `User` is the default, so a
            // later manual tap cannot relabel a run the supervisor aborted.
            if origin != StopOrigin::User {
                *self.stop_origin.lock().expect("stop origin lock poisoned") = origin;
            }
            // The run has already been detached for draining. Do not post
            // another stop into a tasker that is on its way out, but report
            // the stop as accepted so the UI keeps showing "stopping".
            if matches!(&*lease, SessionLease::Finishing(_)) {
                on_stopping();
                return Ok(true);
            }
            let Some(target) = execution_id.or(lease_id) else {
                return Ok(false);
            };
            if matches!(&*lease, SessionLease::Idle)
                && *self
                    .finished_run
                    .lock()
                    .expect("finished run lock poisoned")
                    == Some(target.to_string())
            {
                return Ok(false);
            }
            let mut pending = self
                .pending_stop
                .lock()
                .expect("pending stop lock poisoned");
            *pending = Some(target.to_string());
            if let SessionLease::Active(run) = &*lease {
                self.stop_requested.store(true, Ordering::SeqCst);
                if let Err(error) = run.tasker.post_stop() {
                    if run.tasker.is_running() || run.tasker.stopping() {
                        // Keep the accepted stop so the drain loop can repost
                        // it instead of exposing a stale submission error.
                        log::warn!(
                            "the first stop post for run {target} failed; the tasker is still active ({error})"
                        );
                    } else {
                        log::warn!(
                            "stop post for run {target} failed after the tasker went idle ({error})"
                        );
                        self.stop_requested.store(false, Ordering::SeqCst);
                        *pending = None;
                        drop(pending);
                        *self
                            .finished_run
                            .lock()
                            .expect("finished run lock poisoned") = Some(target.to_string());
                        return Ok(false);
                    }
                }
            }
            on_stopping();
        }
        Ok(true)
    }

    pub fn begin(
        &self,
        execution_id: &str,
        tasker: Tasker,
        agent: Option<AgentSession>,
    ) -> Result<Arc<Tasker>, RuntimeError> {
        self.reclaim_retired();
        let (previous, tasker, stop_requested) = {
            let mut lease = self.lease.lock().expect("Maa run lock poisoned");
            match &*lease {
                SessionLease::Active(run) => {
                    if run.tasker.is_running() || run.tasker.stopping() {
                        return Err(RuntimeError::Maa("a run is already active".to_string()));
                    }
                }
                SessionLease::Finishing(_) => {
                    return Err(RuntimeError::Maa(
                        "the previous run is still shutting down".to_string(),
                    ));
                }
                _ => {}
            }
            let previous = take_active(&mut lease);
            let stop_requested = self
                .pending_stop
                .lock()
                .expect("pending stop lock poisoned")
                .as_deref()
                == Some(execution_id);
            self.stop_requested.store(stop_requested, Ordering::SeqCst);
            let tasker = Arc::new(tasker);
            let agent = agent.map(Arc::new);
            *lease = SessionLease::Active(ActiveRun {
                execution_id: execution_id.to_string(),
                tasker: tasker.clone(),
                agent,
            });
            (previous, tasker, stop_requested)
        };
        drop(previous);
        if stop_requested {
            tasker.post_stop()?;
        }
        Ok(tasker)
    }

    pub fn finish(&self, execution_id: &str) {
        self.finish_with(execution_id, || {})
    }

    pub fn finish_with<F>(&self, execution_id: &str, on_finished: F)
    where
        F: FnOnce(),
    {
        // Detach the native run and move the lease to `Finishing` before
        // draining. While it is in that state no stop can post to the tasker
        // and no new run can adopt it. The lock is released before waiting so
        // a concurrent status query cannot block behind the drain.
        let detached: Option<Option<ActiveRun>> = {
            let mut lease = self.lease.lock().expect("Maa run lock poisoned");
            let detached = if lease_id(&*lease) == Some(execution_id) {
                match std::mem::replace(&mut *lease, SessionLease::Idle) {
                    SessionLease::Active(run) => {
                        *lease = SessionLease::Finishing(execution_id.to_string());
                        Some(Some(run))
                    }
                    SessionLease::Preparing(_) => {
                        *lease = SessionLease::Finishing(execution_id.to_string());
                        Some(None)
                    }
                    previous => {
                        *lease = previous;
                        None
                    }
                }
            } else {
                None
            };
            if detached.is_some() {
                *self
                    .finished_run
                    .lock()
                    .expect("finished run lock poisoned") = Some(execution_id.to_string());
            }
            let mut pending = self
                .pending_stop
                .lock()
                .expect("pending stop lock poisoned");
            if pending.as_deref() == Some(execution_id) {
                *pending = None;
            }
            detached
        };

        let Some(detached) = detached else {
            return;
        };

        if let Some(run) = detached {
            self.finish_active_run(run);
        }

        let mut lease = self.lease.lock().expect("Maa run lock poisoned");
        if matches!(&*lease, SessionLease::Finishing(id) if id.as_str() == execution_id) {
            *lease = SessionLease::Idle;
            // Keep the lease locked until the terminal callback finishes so
            // a concurrent start cannot publish its own state first.
            on_finished();
        }
    }

    fn finish_active_run(&self, run: ActiveRun) {
        let repost_stop = self.stop_requested.load(Ordering::SeqCst);
        if !wait_for_tasker_idle_with_stop(
            &run.tasker,
            TASKER_IDLE_TIMEOUT,
            repost_stop,
            &run.execution_id,
        ) {
            log::error!(
                "Maa tasker for run {} did not become idle within {:?}; keeping the native handle alive to avoid destroying a running task",
                run.execution_id,
                TASKER_IDLE_TIMEOUT
            );
            if let Some(agent) = &run.agent {
                agent.shutdown();
            }
            self.retired
                .lock()
                .expect("retired run lock poisoned")
                .push(run.tasker);
            return;
        }
        if let Some(agent) = &run.agent {
            agent.shutdown();
        }
    }

    /// Drop retired handles that have since gone idle. Retired handles are a
    /// last resort for the case where draining timed out; reclaiming them
    /// keeps the leak bounded to runs that are genuinely stuck.
    fn reclaim_retired(&self) {
        let now_idle = {
            let mut retired = self.retired.lock().expect("retired run lock poisoned");
            let mut still_running = Vec::with_capacity(retired.len());
            let mut idle = Vec::new();
            for tasker in retired.drain(..) {
                if tasker.is_running() || tasker.stopping() {
                    still_running.push(tasker);
                } else {
                    idle.push(tasker);
                }
            }
            *retired = still_running;
            idle
        };
        drop(now_idle);
    }

    /// Cause latched for the current (or most recently stopped) run.
    pub fn stop_origin(&self) -> StopOrigin {
        *self.stop_origin.lock().expect("stop origin lock poisoned")
    }

    /// Execution and state currently owned by a preparing or active lease. A
    /// finishing or stopping run is deliberately excluded: its cleanup is
    /// already underway, and a backend loss must not relabel that outcome as
    /// a new fatal abort.
    pub fn live_execution(&self) -> Option<(String, RunState)> {
        let lease = self.lease.lock().expect("Maa run lock poisoned");
        match &*lease {
            SessionLease::Preparing(execution_id) => {
                Some((execution_id.clone(), RunState::Preparing))
            }
            SessionLease::Active(run) if run.tasker.stopping() => None,
            SessionLease::Active(run) => Some((run.execution_id.clone(), RunState::Running)),
            SessionLease::Idle | SessionLease::Finishing(_) => None,
        }
    }

    pub fn status(&self) -> RunState {
        let lease = self.lease.lock().expect("Maa run lock poisoned");
        match &*lease {
            SessionLease::Active(run) if run.tasker.stopping() => RunState::Stopping,
            SessionLease::Active(run) if run.tasker.is_running() => RunState::Running,
            SessionLease::Preparing(_) => RunState::Preparing,
            SessionLease::Finishing(_) => RunState::Stopping,
            _ => RunState::Idle,
        }
    }
}

fn ensure_maa_library(path: &Path) -> Result<(), RuntimeError> {
    ensure_maa_library_with(&MAA_LIBRARY, path, maa_framework::load_library)?;
    Ok(())
}

/// Asks the freshly loaded library for its version and logs it once.
///
/// This is the *runtime* version, as opposed to `version::MAA_FRAMEWORK_VERSION`
/// (the release the vendored `.so` files were downloaded from). Logging both is what
/// makes a mismatch visible. `MaaVersion()` panics unless the library is loaded, so
/// this must only run after a successful load.
fn log_maa_framework_loaded() {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    LOGGED.call_once(|| {
        log::info!(
            "MaaFramework loaded: {}",
            normalized_framework_version(maa_framework::maa_version())
        );
    });
}

/// MaaFwApp normalizes the same way: `MaaVersion()` may or may not carry the `v`.
fn normalized_framework_version(version: &str) -> String {
    if version.is_empty() {
        return "unknown".to_string();
    }
    if version.starts_with('v') {
        version.to_string()
    } else {
        format!("v{version}")
    }
}

fn ensure_maa_library_with(
    state: &std::sync::OnceLock<Result<(), String>>,
    path: &Path,
    load: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), RuntimeError> {
    state.get_or_init(|| load(path)).clone().map_err(set_error)
}

fn lease_id(lease: &SessionLease) -> Option<&str> {
    match lease {
        SessionLease::Preparing(execution_id) => Some(execution_id),
        SessionLease::Active(run) => Some(&run.execution_id),
        SessionLease::Finishing(execution_id) => Some(execution_id),
        SessionLease::Idle => None,
    }
}

fn take_active(lease: &mut SessionLease) -> Option<ActiveRun> {
    if !matches!(&*lease, SessionLease::Active(_)) {
        return None;
    }
    match std::mem::replace(lease, SessionLease::Idle) {
        SessionLease::Active(run) => Some(run),
        _ => None,
    }
}

/// Wait until MaaFramework reports that no task is running.
///
/// `MaaTaskerWait` only returns once the task status is written; the runner
/// thread still has bookkeeping to do afterwards. `MaaTaskerRunning()` stays
/// true for that window, and `MaaTaskerDestroy` destroys `RuntimeCache` before
/// joining the thread, so destroying the handle there is a use-after-free.
fn wait_for_tasker_idle(tasker: &Tasker, timeout: Duration) -> bool {
    wait_for_tasker_idle_with_stop(tasker, timeout, false, "")
}

fn wait_for_tasker_idle_with_stop(
    tasker: &Tasker,
    timeout: Duration,
    repost_stop: bool,
    execution_id: &str,
) -> bool {
    let deadline = Instant::now() + timeout;
    let mut next_repost = Instant::now() + STOP_REPOST_INTERVAL;
    while tasker.is_running() || tasker.stopping() {
        if Instant::now() >= deadline {
            return false;
        }
        if repost_stop && Instant::now() >= next_repost {
            if let Err(error) = tasker.post_stop() {
                log::warn!("reposting stop for run {execution_id} failed: {error}");
            }
            next_repost = Instant::now() + STOP_REPOST_INTERVAL;
        }
        std::thread::sleep(TASKER_IDLE_POLL_INTERVAL);
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunState {
    Idle,
    Preparing,
    Running,
    Stopping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunResultSeverity {
    Info,
    Error,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunResult {
    pub execution_id: Option<String>,
    pub state: RunState,
    pub severity: RunResultSeverity,
    pub message: String,
}

impl RunResult {
    pub fn idle() -> Self {
        Self {
            execution_id: None,
            state: RunState::Idle,
            severity: RunResultSeverity::Info,
            message: "No run has been started in this session".to_string(),
        }
    }
}

fn set_error(message: String) -> RuntimeError {
    RuntimeError::Maa(message)
}

fn library_path() -> Result<PathBuf, RuntimeError> {
    if let Ok(path) = std::env::var("MAA_LIBRARY_PATH") {
        let path = PathBuf::from(path);
        if path.exists() {
            return Ok(path);
        }
    }

    #[cfg(target_os = "android")]
    return android_library_path("MaaFramework");

    #[cfg(not(target_os = "android"))]
    return desktop_maps_library_path();
}

#[cfg(target_os = "android")]
fn android_library_path(name: &str) -> Result<PathBuf, RuntimeError> {
    let map_error = |error: jni::errors::Error| RuntimeError::JniBridge(error.to_string());
    let vm = java_vm().ok_or_else(|| RuntimeError::JniBridge("not initialized".to_string()))?;
    let mut env = vm.attach_current_thread().map_err(map_error)?;
    let library_name = env.new_string(name).map_err(map_error)?;
    let path = env
        .call_static_method(
            runtime_bridge_class()?,
            "nativeLibraryPath",
            "(Ljava/lang/String;)Ljava/lang/String;",
            &[jni::objects::JValue::Object(&library_name)],
        )
        .and_then(|value| value.l())
        .map_err(map_error)?;
    let android_path = JString::from(path);
    let java_path = env.get_string(&android_path).map_err(map_error)?;
    let path = java_path.to_string_lossy();
    if path.is_empty() {
        return Err(RuntimeError::LibraryNotLoaded(format!(
            "the Android library path for {name} is empty"
        )));
    }
    Ok(PathBuf::from(path.into_owned()))
}

#[cfg(not(target_os = "android"))]
fn control_library_path(maa_path: &Path) -> Result<PathBuf, RuntimeError> {
    let path = maa_path
        .parent()
        .ok_or_else(|| RuntimeError::LibraryNotLoaded(maa_path.display().to_string()))?
        .join("libMaaAndroidNativeControlUnit.so");
    if path.is_file() {
        Ok(path)
    } else {
        Err(RuntimeError::LibraryNotLoaded(path.display().to_string()))
    }
}

#[cfg(target_os = "android")]
fn control_library_path(_maa_path: &Path) -> Result<PathBuf, RuntimeError> {
    // MaaRuntime loads the app bridge first; dlopen by SONAME reuses that instance.
    Ok(PathBuf::from("libmaa_tauri_android_control.so"))
}

#[cfg(not(target_os = "android"))]
fn desktop_maps_library_path() -> Result<PathBuf, RuntimeError> {
    let maps = std::fs::read_to_string("/proc/self/maps")
        .map_err(|error| RuntimeError::LibraryNotLoaded(error.to_string()))?;
    maps.lines()
        .rev()
        .find_map(|line| {
            let path = line.split_whitespace().next_back()?;
            Path::new(path)
                .ends_with("libMaaFramework.so")
                .then(|| PathBuf::from(path))
        })
        .ok_or_else(|| {
            RuntimeError::LibraryNotLoaded(
                "libMaaFramework.so was not found in /proc/self/maps".to_string(),
            )
        })
}

fn resource_path(project_root: &str, relative: &str) -> PathBuf {
    let root = PathBuf::from(project_root);
    let path = PathBuf::from(relative);
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}

pub fn android_controller_config(
    display_id: u32,
    force_stop: bool,
) -> Result<AndroidNativeControllerConfig, RuntimeError> {
    let (width, height) = screen_size().ok_or(RuntimeError::ScreenSizeUnavailable)?;
    let maa_library = library_path()?;
    let control_library = control_library_path(&maa_library)?;
    Ok(AndroidNativeControllerConfig {
        library_path: control_library.to_string_lossy().into_owned(),
        screen_resolution: AndroidScreenResolution { width, height },
        display_id: Some(display_id),
        force_stop: Some(force_stop),
    })
}

const OCR_ONNX_MODEL_FILES: [&str; 3] = ["det.onnx", "rec.onnx", "keys.txt"];
/// Required files for MaaFramework's Android NCNN OCR backend.
///
/// `det.ncnn.json` and `rec.ncnn.json` are optional sidecars in MaaFramework
/// (used only for per-model `options` such as FP16 flags) and are validated
/// whenever present.
const OCR_NCNN_MODEL_FILES: [&str; 5] = [
    "det.ncnn.param",
    "det.ncnn.bin",
    "rec.ncnn.param",
    "rec.ncnn.bin",
    "keys.txt",
];
const OCR_NCNN_SIDECAR_FILES: [&str; 2] = ["det.ncnn.json", "rec.ncnn.json"];
const NCNN_FP16_OPTION_KEYS: [&str; 3] =
    ["use_fp16_packed", "use_fp16_storage", "use_fp16_arithmetic"];

#[derive(Debug, Clone, PartialEq, Eq)]
enum InferenceBackend {
    OnnxRuntime,
    Ncnn { trigger: String },
}

fn display_relative_path(project_root: &str, path: &Path) -> String {
    let root = Path::new(project_root);
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Selects the inference backend for a resource and its matched attachments.
///
/// MaaFramework's NCNN backend is an all-or-nothing switch for both neural
/// network recognition and OCR, so the first `.ncnn.param` file anywhere under
/// a resource's `model/` tree selects it for that resource.
#[cfg(not(target_os = "android"))]
fn detect_inference_backend(project_root: &str, paths: &[&str]) -> InferenceBackend {
    for path in paths {
        let model_dir = resource_path(project_root, path).join("model");
        if let Some(entry) = walkdir::WalkDir::new(&model_dir)
            .sort_by_file_name()
            .into_iter()
            .filter_map(Result::ok)
            .find(|entry| {
                entry.file_type().is_file()
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.ends_with(".ncnn.param"))
            })
        {
            return InferenceBackend::Ncnn {
                trigger: display_relative_path(project_root, entry.path()),
            };
        }
    }
    InferenceBackend::OnnxRuntime
}

#[cfg(target_os = "android")]
fn detect_inference_backend(_project_root: &str, _paths: &[&str]) -> InferenceBackend {
    if env!("MTA_INFERENCE_BACKEND") == "ncnn" {
        InferenceBackend::Ncnn {
            trigger: "Android build configuration".to_owned(),
        }
    } else {
        InferenceBackend::OnnxRuntime
    }
}

fn matching_attached_resource_paths(
    resource: &ResourceDefinition,
    controllers: &[ControllerDefinition],
) -> Vec<String> {
    controllers
        .iter()
        .filter(|controller| {
            resource.controllers.is_empty()
                || resource
                    .controllers
                    .iter()
                    .any(|name| name == &controller.name)
        })
        .flat_map(controller_attach_resource_paths)
        .collect()
}

fn is_ocr_ncnn_param(model_dir: &Path, param_path: &Path) -> bool {
    let Ok(relative) = param_path.strip_prefix(model_dir) else {
        return false;
    };
    relative.starts_with("ocr")
        && matches!(
            relative.file_name().and_then(std::ffi::OsStr::to_str),
            Some("det.ncnn.param" | "rec.ncnn.param")
        )
}

fn validate_ncnn_sidecar(
    project_root: &str,
    sidecar_path: &Path,
    require_input_shape: bool,
) -> Result<(), RuntimeError> {
    let display = display_relative_path(project_root, sidecar_path);
    let content = std::fs::read_to_string(sidecar_path)
        .map_err(|error| RuntimeError::NcnnModelInvalid(format!("{display}: {error}")))?;
    let value: Value = serde_json::from_str(&content).map_err(|error| {
        RuntimeError::NcnnModelInvalid(format!("{display} is not valid JSON: {error}"))
    })?;
    let object = value.as_object().ok_or_else(|| {
        RuntimeError::NcnnModelInvalid(format!("{display} must contain a JSON object"))
    })?;

    if require_input_shape {
        let shape_value = object.get("input_shape").ok_or_else(|| {
            RuntimeError::NcnnModelInvalid(format!(
                "{display} is missing required input_shape [1, C, H, W]"
            ))
        })?;
        let dims = shape_value.as_array().ok_or_else(|| {
            RuntimeError::NcnnModelInvalid(format!(
                "{display} has invalid input_shape: expected [1, C, H, W]"
            ))
        })?;
        let valid_dims = dims.len() == 4
            && dims.first().and_then(Value::as_u64) == Some(1)
            && dims
                .iter()
                .all(|dim| dim.as_u64().is_some_and(|value| value > 0));
        if !valid_dims {
            return Err(RuntimeError::NcnnModelInvalid(format!(
                "{display} has invalid input_shape: expected [1, C, H, W] with positive integers"
            )));
        }
    }

    if let Some(options_value) = object.get("options") {
        let options = options_value.as_object().ok_or_else(|| {
            RuntimeError::NcnnModelInvalid(format!("{display} options must be a JSON object"))
        })?;
        for key in NCNN_FP16_OPTION_KEYS {
            if let Some(flag) = options.get(key) {
                if !flag.is_boolean() {
                    return Err(RuntimeError::NcnnModelInvalid(format!(
                        "{display} options.{key} must be a boolean"
                    )));
                }
            }
        }
    }

    Ok(())
}

fn validate_non_ocr_ncnn_models(project_root: &str, paths: &[&str]) -> Result<(), RuntimeError> {
    for path in paths {
        let model_dir = resource_path(project_root, path).join("model");
        let models = walkdir::WalkDir::new(&model_dir)
            .sort_by_file_name()
            .into_iter();
        #[cfg(target_os = "android")]
        let models = models.filter_entry(|entry| {
            entry.depth() != 1
                || matches!(
                    entry.file_name().to_str(),
                    Some("ocr" | "detect" | "classify")
                )
        });
        for entry in models.filter_map(Result::ok) {
            if !entry.file_type().is_file() {
                continue;
            }
            let Some(file_name) = entry.file_name().to_str() else {
                continue;
            };
            let Some(stem) = file_name.strip_suffix(".ncnn.param") else {
                continue;
            };
            let param_path = entry.path();
            let ocr = is_ocr_ncnn_param(&model_dir, param_path);
            let Some(parent) = param_path.parent() else {
                continue;
            };
            let display_param = display_relative_path(project_root, param_path);
            let bin_path = parent.join(format!("{stem}.ncnn.bin"));
            let json_path = parent.join(format!("{stem}.ncnn.json"));
            let mut missing = Vec::new();
            if !bin_path.is_file() {
                missing.push(format!("{stem}.ncnn.bin"));
            }
            if !ocr && !json_path.is_file() {
                missing.push(format!("{stem}.ncnn.json"));
            }
            if !missing.is_empty() {
                return Err(RuntimeError::NcnnModelInvalid(format!(
                    "{display_param} is missing {} (expect .ncnn.param/.ncnn.bin/.ncnn.json)",
                    missing.join(", ")
                )));
            }
            if !ocr || json_path.is_file() {
                validate_ncnn_sidecar(project_root, &json_path, !ocr)?;
            }
        }
    }
    Ok(())
}

/// Verifies every declared Project Interface resource can supply its OCR model
/// and, when NCNN is selected, complete NCNN model triples and sidecar JSON
/// before the app starts a run. Multiple bundles may split the files across
/// resource paths, matching how MaaFramework loads the bundles in sequence.
pub fn validate_ocr_models(
    project_root: &str,
    resources: &[ResourceDefinition],
    controllers: &[ControllerDefinition],
) -> Result<(), RuntimeError> {
    for resource in resources {
        #[cfg(target_os = "android")]
        if !resource.controllers.is_empty()
            && !controllers
                .iter()
                .any(|controller| resource.controllers.contains(&controller.name))
        {
            continue;
        }
        let attached_paths = matching_attached_resource_paths(resource, controllers);
        let paths = resource
            .paths
            .iter()
            .map(String::as_str)
            .chain(attached_paths.iter().map(String::as_str))
            .collect::<Vec<_>>();
        let backend = detect_inference_backend(project_root, &paths);
        let model_files: &[&str] = match &backend {
            InferenceBackend::Ncnn { .. } => &OCR_NCNN_MODEL_FILES,
            InferenceBackend::OnnxRuntime => &OCR_ONNX_MODEL_FILES,
        };
        let model_dirs: Vec<PathBuf> = paths
            .iter()
            .map(|path| resource_path(project_root, path).join("model").join("ocr"))
            .collect();
        let missing_files: Vec<&str> = model_files
            .iter()
            .copied()
            .filter(|file| {
                !model_dirs
                    .iter()
                    .any(|directory| directory.join(file).is_file())
            })
            .collect();
        if !missing_files.is_empty() {
            let directories = model_dirs
                .iter()
                .map(|directory| directory.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let hint = match &backend {
                InferenceBackend::Ncnn { trigger } => {
                    format!(" (NCNN backend selected by {trigger}; NCNN has no ONNX fallback)")
                }
                InferenceBackend::OnnxRuntime => String::new(),
            };
            return Err(RuntimeError::OcrModelIncomplete(format!(
                "resource '{}' at {directories} is missing {}{hint}",
                resource.name,
                missing_files.join(", "),
            )));
        }
        if matches!(backend, InferenceBackend::Ncnn { .. }) {
            for directory in &model_dirs {
                for sidecar in OCR_NCNN_SIDECAR_FILES {
                    let sidecar_path = directory.join(sidecar);
                    if sidecar_path.is_file() {
                        validate_ncnn_sidecar(project_root, &sidecar_path, false)?;
                    }
                }
            }
            validate_non_ocr_ncnn_models(project_root, &paths)?;
        }
    }
    Ok(())
}

pub fn task_pipeline(base: &Value, task: Option<&ResolvedTask>) -> Value {
    let mut output = base.as_object().cloned().unwrap_or_else(Map::new);
    let Some(task) = task else {
        return Value::Object(output);
    };
    merge_value(&mut output, &task.task.pipeline_override);
    merge_value(&mut output, &task.pipeline_override);
    Value::Object(output)
}

fn merge_value(target: &mut Map<String, Value>, source: &Value) {
    let Some(source) = source.as_object() else {
        return;
    };
    for (key, value) in source {
        match (target.get_mut(key), value) {
            (Some(Value::Object(existing)), Value::Object(next)) => {
                merge_value(existing, &Value::Object(next.clone()));
            }
            _ => {
                target.insert(key.clone(), value.clone());
            }
        };
    }
}

fn screen_size() -> Option<(i32, i32)> {
    let packed = SCREEN_SIZE.load(Ordering::SeqCst);
    if packed == 0 {
        return None;
    }
    let width = (packed & 0xffff_ffff) as u32 as i32;
    let height = ((packed >> 32) & 0xffff_ffff) as u32 as i32;
    (width > 0 && height > 0).then_some((width, height))
}

static SCREEN_SIZE: AtomicI64 = AtomicI64::new(0);
static ACTIVE_DISPLAY_ID: AtomicI32 = AtomicI32::new(0);
static CONTROL_STATE: AtomicI64 = AtomicI64::new(0);
static CONTROL_MESSAGE: Mutex<Option<String>> = Mutex::new(None);
static PRIVILEGED_BACKEND_ROOT: AtomicBool = AtomicBool::new(false);
static RUN_RESULT: Mutex<Option<RunResult>> = Mutex::new(None);

/// Top and bottom insets the web layer must keep clear of, in physical pixels.
///
/// Android WebView only delivers system-bar and cutout insets to CSS
/// `env(safe-area-inset-*)` from recent Chromium versions, so the frontend
/// reads these over IPC and applies them itself (see `src/lib/safe-area.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowInsets {
    pub top: i32,
    pub bottom: i32,
}

/// System display settings that can break recognition. Both values are
/// advisory: a failed probe is treated as "not detected" rather than blocking
/// a run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayHazards {
    pub smart_resolution: bool,
    #[serde(default)]
    pub adb_input_restricted: bool,
    pub eye_protection_source: Option<String>,
}

/// Reads the insets from the Android shell. `None` on desktop, before the JNI
/// bridge is attached, or when no activity is alive to report insets.
#[cfg(target_os = "android")]
pub fn window_insets() -> Option<WindowInsets> {
    let json = crate::diagnostics::bridge_string("windowInsets").ok()?;
    parse_json(&json)
}

#[cfg(not(target_os = "android"))]
pub fn window_insets() -> Option<WindowInsets> {
    None
}

/// Reads the current display-hazard snapshot from the Android shell. `None`
/// means the bridge is unavailable; the caller treats that as no hazard.
#[cfg(target_os = "android")]
pub fn display_hazards() -> Option<DisplayHazards> {
    let json = crate::diagnostics::bridge_string("displayHazards").ok()?;
    parse_json(&json)
}

#[cfg(not(target_os = "android"))]
pub fn display_hazards() -> Option<DisplayHazards> {
    None
}

fn parse_json<T: serde::de::DeserializeOwned>(json: &str) -> Option<T> {
    serde_json::from_str(json).ok()
}

#[cfg(any(target_os = "android", test))]
pub fn configure_screen(width: i32, height: i32) {
    if width <= 0 || height <= 0 {
        return;
    }
    let packed = (height as i64) << 32 | (width as i64 & 0xffff_ffff);
    SCREEN_SIZE.store(packed, Ordering::SeqCst);
}

pub fn set_active_display(display_id: i32) {
    if display_id < 0 {
        return;
    }
    ACTIVE_DISPLAY_ID.store(display_id, Ordering::SeqCst);
}

pub fn active_display_id() -> u32 {
    ACTIVE_DISPLAY_ID.load(Ordering::SeqCst).max(0) as u32
}

#[cfg(target_os = "android")]
pub fn set_control_state(state: i64, message: String) {
    CONTROL_STATE.store(state, Ordering::SeqCst);
    *CONTROL_MESSAGE
        .lock()
        .expect("control status lock poisoned") = Some(message);
}

pub fn control_state() -> (i64, String) {
    let message = CONTROL_MESSAGE
        .lock()
        .expect("control status lock poisoned")
        .clone()
        .unwrap_or_else(|| "The privileged control unit is starting".to_string());
    (CONTROL_STATE.load(Ordering::SeqCst), message)
}

pub fn privileged_backend() -> &'static str {
    if PRIVILEGED_BACKEND_ROOT.load(Ordering::SeqCst) {
        "root"
    } else {
        "shizuku"
    }
}

pub fn set_privileged_backend(backend: &str) {
    PRIVILEGED_BACKEND_ROOT.store(backend == "root", Ordering::SeqCst);
}

pub fn clear_run_result() {
    *RUN_RESULT.lock().expect("run result lock poisoned") = None;
}

pub fn set_execution_result(
    execution_id: Option<&str>,
    state: RunState,
    severity: RunResultSeverity,
    message: String,
) {
    *RUN_RESULT.lock().expect("run result lock poisoned") = Some(RunResult {
        execution_id: execution_id.map(str::to_string),
        state,
        severity,
        message,
    });
}

#[cfg(target_os = "android")]
pub fn initialize_secret_bridge(
    env: &mut jni::JNIEnv,
    runtime_bridge_class: &JClass,
) -> Result<(), crate::secrets::SecretError> {
    if let Err(error) = initialize_jni_bridge(env, runtime_bridge_class) {
        return Err(crate::secrets::SecretError::Jni(error.to_string()));
    }
    crate::secrets::android::initialize(env)
}

#[cfg(target_os = "android")]
fn initialize_jni_bridge(
    env: &mut jni::JNIEnv,
    runtime_bridge_class: &JClass,
) -> Result<(), RuntimeError> {
    let map_error = |error: jni::errors::Error| RuntimeError::JniBridge(error.to_string());
    let vm = env.get_java_vm().map_err(map_error)?;
    let runtime_bridge_class = env
        .new_global_ref(runtime_bridge_class)
        .map_err(map_error)?;
    let control_host_class = env
        .find_class("top/natsuu/mta/control/ControlHost")
        .map_err(map_error)?;
    let control_host_class = env.new_global_ref(control_host_class).map_err(map_error)?;
    if ANDROID_JNI.get().is_some() {
        return Ok(());
    }
    if ANDROID_JNI
        .set(AndroidJni {
            vm,
            runtime_bridge_class,
            control_host_class,
        })
        .is_err()
    {
        return Ok(());
    }
    Ok(())
}

#[cfg(target_os = "android")]
pub fn java_vm() -> Option<&'static jni::JavaVM> {
    ANDROID_JNI.get().map(|jni| &jni.vm)
}

#[cfg(target_os = "android")]
pub fn runtime_bridge_class() -> Result<&'static GlobalRef, RuntimeError> {
    ANDROID_JNI
        .get()
        .map(|jni| &jni.runtime_bridge_class)
        .ok_or_else(|| RuntimeError::JniBridge("not initialized".to_string()))
}

#[cfg(target_os = "android")]
pub fn control_host_class() -> Result<&'static GlobalRef, RuntimeError> {
    ANDROID_JNI
        .get()
        .map(|jni| &jni.control_host_class)
        .ok_or_else(|| RuntimeError::JniBridge("not initialized".to_string()))
}

#[cfg(target_os = "android")]
pub fn ensure_control_service(timeout_ms: u64) -> Result<bool, RuntimeError> {
    let vm = java_vm().ok_or_else(|| RuntimeError::JniBridge("not initialized".to_string()))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| RuntimeError::JniBridge(error.to_string()))?;
    let connected = env
        .call_static_method(
            runtime_bridge_class()?,
            "connectPrivilegedService",
            "(J)Z",
            &[jni::objects::JValue::Long(timeout_ms as jni::sys::jlong)],
        )
        .and_then(|value| value.z())
        .map_err(|error| RuntimeError::JniBridge(error.to_string()))?;
    Ok(connected)
}

/// Restarts the Android app through the Kotlin bridge, which re-launches the
/// launcher intent and terminates the process. Tauri's own restart only
/// respawns the current binary, which the Android app runtime cannot relaunch.
/// The call never returns when the restart succeeds.
#[cfg(target_os = "android")]
pub fn restart_app() -> Result<(), RuntimeError> {
    let vm = java_vm().ok_or_else(|| RuntimeError::JniBridge("not initialized".to_string()))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| RuntimeError::JniBridge(error.to_string()))?;
    let restarted = env
        .call_static_method(runtime_bridge_class()?, "restartApp", "()Z", &[])
        .and_then(|value| value.z())
        .map_err(|error| RuntimeError::JniBridge(error.to_string()))?;
    if restarted {
        Ok(())
    } else {
        Err(RuntimeError::JniBridge("app restart failed".to_string()))
    }
}

/// Releases the Android splash after the frontend has mounted its first real
/// page. The web layer also calls this on bootstrap failure so an error dialog
/// cannot remain hidden behind the native splash.
#[cfg(target_os = "android")]
pub fn release_startup_splash() -> Result<(), RuntimeError> {
    let vm = java_vm().ok_or_else(|| RuntimeError::JniBridge("not initialized".to_string()))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| RuntimeError::JniBridge(error.to_string()))?;
    env.call_static_method(runtime_bridge_class()?, "releaseStartupSplash", "()V", &[])
        .map_err(|error| RuntimeError::JniBridge(error.to_string()))?;
    Ok(())
}

#[cfg(target_os = "android")]
struct AndroidJni {
    vm: jni::JavaVM,
    runtime_bridge_class: GlobalRef,
    control_host_class: GlobalRef,
}

#[cfg(target_os = "android")]
static ANDROID_JNI: std::sync::OnceLock<AndroidJni> = std::sync::OnceLock::new();

static MAA_LOG_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

static MAA_DEBUG_MODE: AtomicBool = AtomicBool::new(false);

/// Directory MaaFramework writes `maa.log` into; configured from the Tauri
/// setup so the standalone log export knows where to collect it.
pub fn set_maa_log_dir(path: PathBuf) {
    let _ = MAA_LOG_DIR.set(path);
}

pub fn maa_log_dir() -> Option<&'static Path> {
    MAA_LOG_DIR.get().map(PathBuf::as_path)
}

/// Applies the user-facing debug switch. The app's own log level takes effect
/// immediately; MaaFramework reads the flag when the next run configures the
/// framework (see [`configure_framework_logging`]).
pub fn apply_debug_mode(enabled: bool) {
    MAA_DEBUG_MODE.store(enabled, Ordering::Relaxed);
    #[cfg(target_os = "android")]
    sync_android_debug_mode(enabled);
    log::set_max_level(if enabled {
        log::LevelFilter::Debug
    } else {
        log::LevelFilter::Info
    });
}

#[cfg(target_os = "android")]
fn sync_android_debug_mode(enabled: bool) {
    let Ok(bridge_class) = runtime_bridge_class() else {
        return;
    };
    let Some(vm) = java_vm() else {
        return;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };
    let _ = env.exception_clear();
    let _ = env.call_static_method(
        bridge_class,
        "setDebugMode",
        "(Z)V",
        &[jni::objects::JValue::Bool(u8::from(enabled))],
    );
}

pub fn maa_debug_mode() -> bool {
    MAA_DEBUG_MODE.load(Ordering::Relaxed)
}

/// Points MaaFramework's file log at the app-owned directory and saves error
/// screenshots beside it. Best effort: the framework falls back to the process
/// working directory when this fails.
fn configure_framework_logging() {
    let Some(log_dir) = maa_log_dir() else {
        return;
    };
    let warn = |message: String| {
        if let Some(logger) = crate::run_log::latest_global() {
            let _ = logger.append(
                crate::run_log::RunEventKind::Warning,
                RunState::Preparing,
                message,
                None,
                None,
            );
        }
    };
    match crate::directory_access::probe("maaLogs", &log_dir) {
        Ok(()) => {
            if let Err(error) = maa_framework::configure_logging(&log_dir.to_string_lossy()) {
                warn(format!(
                    "MaaFramework log directory could not be set: {error}"
                ));
            }
        }
        Err(error) => {
            log::warn!("MaaFramework log directory is unavailable: {error}");
            if let Some(logger) = crate::run_log::latest_global() {
                let _ = logger.append(
                    crate::run_log::RunEventKind::Warning, RunState::Preparing,
                    format!("MaaFramework log directory is unavailable: {error}"), None,
                    Some(serde_json::json!({"diagnostic": "directoryAccess", "directoryAccess": error})),
                );
            }
        }
    }
    if let Err(error) = maa_framework::set_save_on_error(true) {
        warn(format!(
            "MaaFramework error screenshots could not be enabled: {error}"
        ));
    }
    // Debug mode attaches the raw recognition image and debug draws to the
    // reco details; the maa.log file itself is always written in full detail.
    if let Err(error) = maa_framework::set_debug_mode(maa_debug_mode()) {
        warn(format!("MaaFramework debug mode could not be set: {error}"));
    }
}

/// Re-applies the framework logging configuration so MaaFramework reopens
/// `maafw.log` after the log directory was cleared. Setting the `LogDir`
/// global option again closes the stream that still points at a deleted file
/// and recreates a fresh log, so no restart is needed. Calls into MaaFramework
/// would panic before `load_library`, so this no-ops until a run has loaded it.
pub fn reconfigure_maa_logging() {
    if !maa_library_loaded(&MAA_LIBRARY) {
        return;
    }
    configure_framework_logging();
}

fn maa_library_loaded(state: &std::sync::OnceLock<Result<(), String>>) -> bool {
    state.get().is_some_and(Result::is_ok)
}

pub fn run_result() -> Option<RunResult> {
    RUN_RESULT.lock().expect("run result lock poisoned").clone()
}

fn ensure_ncnn_openmp_pinned() -> Result<(), String> {
    // Session creation runs on a temporary Tokio worker. The bridge registers
    // a root on the Android preparation worker and waits for it before loading.
    #[cfg(target_os = "android")]
    if !crate::call_runtime_bridge_boolean("ensureNcnnOpenMpPinned")
        .map_err(|error| error.to_string())?
    {
        return Err("the Android preparation worker could not register an OpenMP root".into());
    }
    Ok(())
}

fn configure_inference_backend(
    backend: &InferenceBackend,
    logger: Option<&crate::run_log::RunLogger>,
    pin_openmp: impl FnOnce() -> Result<(), String>,
    enable_ncnn: impl FnOnce() -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    use crate::run_log::RunEventKind;

    let (message, data) = match backend {
        InferenceBackend::Ncnn { trigger } => (
            format!("Using inference backend: NCNN (CPU) (triggered by {trigger})"),
            serde_json::json!({"backend": "ncnn", "device": "cpu", "trigger": trigger}),
        ),
        InferenceBackend::OnnxRuntime => (
            "Using inference backend: ONNXRuntime".to_string(),
            serde_json::json!({"backend": "onnxruntime"}),
        ),
    };
    log::info!("{message}");
    if let Some(logger) = logger {
        let _ = logger.append(
            RunEventKind::Preparing,
            RunState::Preparing,
            message,
            None,
            Some(data),
        );
    }

    if matches!(backend, InferenceBackend::Ncnn { .. }) {
        if let Err(error) = pin_openmp() {
            let warning = format!(
                "Failed to pin NCNN OpenMP runtime ({error}). Continuing without protection."
            );
            log::warn!("{warning}");
            if let Some(logger) = logger {
                let _ = logger.append(
                    RunEventKind::Warning,
                    RunState::Preparing,
                    warning,
                    None,
                    None,
                );
            }
        }
        enable_ncnn()?;
    }
    Ok(())
}

pub fn create_session(
    execution_id: &str,
    project_root: &str,
    resolved: &crate::domain::types::ResolvedRun,
    display_id: u32,
    force_stop: bool,
    agent: Option<&crate::agent::PreparedAgent>,
    pi_env: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<CreatedSession, RuntimeError> {
    let maa_library = library_path()?;
    ensure_maa_library(&maa_library)?;
    log_maa_framework_loaded();
    configure_framework_logging();
    let mut pi_environment = pi_env.cloned().unwrap_or_default();

    let controller = create_controller(project_root, &resolved.controller, display_id, force_stop)?;
    if let Some(logger) = crate::run_log::latest_global() {
        if logger.execution_id() == execution_id {
            let _ = logger.append_to_ui(
                crate::run_log::RunEventKind::Preparing,
                RunState::Preparing,
                "Connecting to device...",
                None,
                None,
            );
        }
    }
    let connection_id = controller.post_connection()?;
    if !controller.wait(connection_id).is_success() || !controller.connected() {
        return Err(RuntimeError::ControlDisconnected);
    }

    let resource = Resource::new()?;

    // Apply NCNN before the first post_bundle locks MaaFramework's provider.
    // Android uses the configured build backend. Desktop checks the resource
    // and controller attachments against the loaded framework.
    let attached_paths = controller_attach_resource_paths(&resolved.controller);
    let resource_paths = resolved
        .resource
        .paths
        .iter()
        .map(String::as_str)
        .chain(attached_paths.iter().map(String::as_str))
        .collect::<Vec<_>>();
    configure_inference_backend(
        &detect_inference_backend(project_root, &resource_paths),
        crate::run_log::latest_global()
            .as_deref()
            .filter(|logger| logger.execution_id() == execution_id),
        ensure_ncnn_openmp_pinned,
        || {
            resource.use_ncnn().map_err(|error| {
                RuntimeError::Maa(format!("failed to enable NCNN backend: {error}"))
            })
        },
    )?;

    let agent_session = match agent {
        Some(prepared) if !prepared.descriptor.runtimes.is_empty() => {
            crate::agent::set_maa_framework_version(
                &mut pi_environment,
                maa_framework::maa_version(),
            );
            Some(
                crate::agent::start_session(
                    execution_id,
                    &resource,
                    &prepared.descriptor,
                    prepared.host.clone(),
                    &pi_environment,
                )
                .map_err(|error| RuntimeError::Maa(error.to_string()))?,
            )
        }
        _ => None,
    };

    load_resource_bundles(project_root, &resolved.resource.paths, |path| {
        load_resource_bundle(&resource, path)
    })?;
    if !resource.loaded() {
        return Err(RuntimeError::Maa("resource loading failed".to_string()));
    }

    if let Some(declared_hash) = &resolved.resource.hash {
        match resource.hash() {
            Ok(actual_hash) => {
                if actual_hash != *declared_hash {
                    if let Some(logger) = crate::run_log::latest_global() {
                        let _ = logger.append(
                            crate::run_log::RunEventKind::Warning,
                            RunState::Preparing,
                            format!(
                                "resource hash does not match its declaration; the resource may be incomplete or outdated. Expected {declared_hash}, got {actual_hash}; the run will continue"
                            ),
                            None,
                            Some(serde_json::json!({
                                "expected": declared_hash,
                                "actual": actual_hash
                            })),
                        );
                    }
                }
            }
            Err(error) => {
                if let Some(logger) = crate::run_log::latest_global() {
                    let _ = logger.append(
                        crate::run_log::RunEventKind::Warning,
                        RunState::Preparing,
                        format!("resource hash could not be verified: {error}"),
                        None,
                        Some(serde_json::json!({ "expected": declared_hash })),
                    );
                }
            }
        }
    }

    load_resource_bundles(project_root, &attached_paths, |path| {
        load_resource_bundle(&resource, path)
    })?;
    if !resource.loaded() {
        return Err(RuntimeError::Maa(
            "attached resource loading failed".to_string(),
        ));
    }

    let tasker = Tasker::new()?;
    tasker.bind_resource(&resource)?;
    tasker.bind_controller(&controller)?;
    if !tasker.inited() {
        drop(agent_session);
        return Err(RuntimeError::Maa(
            "Maa tasker initialization failed".to_string(),
        ));
    }
    Ok(CreatedSession {
        tasker,
        agent: agent_session,
    })
}

fn create_controller(
    project_root: &str,
    controller: &ControllerDefinition,
    display_id: u32,
    force_stop: bool,
) -> Result<Controller, RuntimeError> {
    match &controller.spec {
        ControllerSpec::AndroidNative => {
            let config = android_controller_config(display_id, force_stop)?;
            Ok(Controller::new_android_native(&config)?)
        }
        ControllerSpec::Custom { library, config } => {
            let path = resolve_custom_controller_library(project_root, library)?;
            let path_str = path.to_string_lossy();
            // SAFETY: The caller-configured library is validated to live inside
            // the trusted project root and must implement MaaCustomController.
            Ok(unsafe { Controller::new_custom_from_library(&path_str, config) }?)
        }
    }
}

fn resolve_custom_controller_library(
    project_root: &str,
    library: &str,
) -> Result<PathBuf, RuntimeError> {
    let trimmed = library.trim();
    let relative = Path::new(trimmed);
    if trimmed.is_empty()
        || relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(RuntimeError::CustomControllerLibrary {
            path: PathBuf::from(library),
            reason: "library path must stay within the project root".to_string(),
        });
    }
    let root = PathBuf::from(project_root);
    let candidate = root.join(relative);
    if !candidate.is_file() {
        return Err(RuntimeError::CustomControllerLibrary {
            path: candidate,
            reason: "file does not exist".to_string(),
        });
    }
    let canonical_root =
        std::fs::canonicalize(&root).map_err(|error| RuntimeError::CustomControllerLibrary {
            path: candidate.clone(),
            reason: error.to_string(),
        })?;
    let canonical_candidate = std::fs::canonicalize(&candidate).map_err(|error| {
        RuntimeError::CustomControllerLibrary {
            path: candidate.clone(),
            reason: error.to_string(),
        }
    })?;
    if !canonical_candidate.starts_with(&canonical_root) {
        return Err(RuntimeError::CustomControllerLibrary {
            path: candidate,
            reason: "library path escapes the project root".to_string(),
        });
    }
    Ok(canonical_candidate)
}

fn load_resource_bundles(
    project_root: &str,
    paths: &[String],
    mut load: impl FnMut(&Path) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    for relative in paths {
        load(&resource_path(project_root, relative))?;
    }
    Ok(())
}

fn load_resource_bundle(resource: &Resource, path: &Path) -> Result<(), RuntimeError> {
    if !path.is_dir() {
        return Err(RuntimeError::ResourceBundleLoad {
            path: path.to_path_buf(),
            details: ": directory does not exist".to_string(),
        });
    }
    let job = resource
        .post_bundle(&path.to_string_lossy())
        .map_err(|error| RuntimeError::ResourceBundleLoad {
            path: path.to_path_buf(),
            details: format!(": {error}"),
        })?;
    if job.wait().is_success() {
        return Ok(());
    }
    let errors = resource
        .get_load_detail(job.id)
        .ok()
        .flatten()
        .and_then(|detail| detail.errors)
        .unwrap_or_default();
    Err(resource_bundle_load_error(path, &errors))
}

fn resource_bundle_load_error(path: &Path, errors: &[ResourceLoadError]) -> RuntimeError {
    let mut details = String::new();
    for error in errors {
        details.push_str(if details.is_empty() { ": " } else { "; " });
        details.push_str(&error.code);
        for (name, value) in [
            ("file", &error.file),
            ("node", &error.node),
            ("field", &error.field),
            ("pointer", &error.pointer),
        ] {
            if let Some(value) = value {
                details.push_str(&format!(", {name}={value}"));
            }
        }
    }
    RuntimeError::ResourceBundleLoad {
        path: path.to_path_buf(),
        details,
    }
}

/// `controller.attach_resource_path` extras loaded after the selected resource's
/// own paths (and after the resource hash check, matching the Project Interface).
fn controller_attach_resource_paths(controller: &ControllerDefinition) -> Vec<String> {
    controller
        .raw
        .get("attach_resource_path")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub struct CreatedSession {
    pub tasker: Tasker,
    pub agent: Option<AgentSession>,
}

/// Why a run stopped. Every stop used to read as "the run was stopped", which
/// is wrong for a run the supervisor aborted (target exit, display loss, a
/// privileged service that died) or one that reached its configured duration
/// limit — those are exactly the cases a user needs to tell apart from a
/// manual stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StopOrigin {
    #[default]
    User,
    /// A fatal health finding from the run supervisor.
    Fatal,
    /// The configured maximum run duration was reached.
    RunDurationLimit,
}

impl StopOrigin {
    /// Telemetry label for the run outcome.
    pub fn outcome_label(self) -> &'static str {
        match self {
            StopOrigin::User => "stopped",
            StopOrigin::Fatal => "aborted",
            StopOrigin::RunDurationLimit => "time_limit",
        }
    }

    /// Terminal run-log sentence; only `User` reads as a manual stop.
    pub fn message(self) -> &'static str {
        match self {
            StopOrigin::User => "The run was stopped",
            StopOrigin::Fatal => "The run was aborted because it could not continue",
            StopOrigin::RunDurationLimit => {
                "The run was stopped after reaching the configured maximum duration"
            }
        }
    }
}

pub enum RunOutcome {
    Completed,
    Stopped,
    Failed {
        entry: String,
        task_name: String,
        status: MaaStatus,
        /// English diagnosis of why the task failed (see
        /// `crate::run_diagnosis`), or `None` when the controlled display
        /// could not be interrogated.
        diagnosis: Option<String>,
        diagnostic_code: Option<&'static str>,
        transitions: Vec<PipelineTransition>,
        /// Failure screenshot taken at the moment of the failure, or why it
        /// could not be captured. Captured there rather than at the end of the
        /// run because later tasks keep changing the picture.
        screenshot: Result<PathBuf, String>,
        /// The user stopped the run while a later task was still running, so
        /// this failure is the run's real result even though the run was cut
        /// short (MXU reports it the same way instead of discarding it).
        /// Reported like any other failure, but a stop is not a natural ending:
        /// the target app stays open.
        stopped: bool,
    },
}

impl RunOutcome {
    /// Whether the run executed to its natural end (the MaaFwApp
    /// "closeAppAfterTask" semantics): completed and failed runs qualify, a
    /// user stop leaves the device exactly as the user left it.
    ///
    /// A failure followed by a user stop is reported as that failure but is not
    /// a natural ending — the user cut the run short on purpose.
    pub fn is_natural_end(&self) -> bool {
        matches!(
            self,
            RunOutcome::Completed | RunOutcome::Failed { stopped: false, .. }
        )
    }
}

/// The user-facing failure event. The frontend gets a short, self-contained
/// message; the full diagnosis travels in the event payload (logged to the
/// background logs and expanded in run history) instead of the live feed.
pub fn task_failed_event(
    entry: &str,
    status: &MaaStatus,
    diagnosis: Option<&str>,
    diagnostic_code: Option<&'static str>,
    transitions: &[PipelineTransition],
) -> (String, Option<Value>) {
    let message = format!("Maa task {entry} failed: {status}");
    let mut data = match diagnostic_code {
        Some(diagnostic_code) => Some(serde_json::json!({
            "diagnosis": diagnosis,
            "diagnostic": diagnostic_code,
        })),
        None => diagnosis.map(|diagnosis| serde_json::json!({ "diagnosis": diagnosis })),
    };
    if !transitions.is_empty() {
        data.get_or_insert_with(|| serde_json::json!({}))["pipelineTransitions"] =
            serde_json::json!(transitions);
    }
    (message, data)
}

/// Modal focus messages pause queue advancement until the user confirms
/// them in the UI. MaaFramework has no pause API, so the in-flight task
/// keeps running — the gate only holds back the next task. Stopping the
/// run breaks the wait.
fn wait_for_modal_acks(tasker: &Arc<Tasker>) -> bool {
    while crate::focus::pending_modals() > 0 {
        if tasker.stopping() {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    !tasker.stopping()
}

fn task_was_stopped(status: MaaStatus, stopping: impl FnOnce() -> bool) -> bool {
    status.cancelled() || (!status.is_success() && stopping())
}

/// Collects task failures while the queue keeps advancing. MaaFwApp (and MXU)
/// semantics: one failing task normally does not abort the rest of the run,
/// and the run reports the *first* failure — it is the causal one, later ones
/// are usually cascades of the same root cause. An empty controlled display is
/// the exception: every later task would only repeat the same failure.
#[derive(Default)]
struct FailureLog {
    first: Option<TaskFailure>,
}

struct TaskFailure {
    entry: String,
    task_name: String,
    status: MaaStatus,
    diagnosis: Option<String>,
    diagnostic_code: Option<&'static str>,
    transitions: Vec<PipelineTransition>,
    screenshot: Result<PathBuf, String>,
}

impl FailureLog {
    /// Keeps only the first failure; the rest are already in the live feed.
    fn record(&mut self, failure: TaskFailure) {
        self.first.get_or_insert(failure);
    }

    fn into_outcome(self) -> Option<RunOutcome> {
        self.into_failed(false)
    }

    /// The run was stopped by the user. A failure recorded before the stop is
    /// still the run's result — it happened, and it is what the user needs to
    /// see — but it is flagged as cut short. Without one, the stop itself is
    /// the outcome.
    fn into_stopped_outcome(self) -> RunOutcome {
        self.into_failed(true).unwrap_or(RunOutcome::Stopped)
    }

    fn into_failed(self, stopped: bool) -> Option<RunOutcome> {
        self.first.map(|failure| RunOutcome::Failed {
            entry: failure.entry,
            task_name: failure.task_name,
            status: failure.status,
            diagnosis: failure.diagnosis,
            diagnostic_code: failure.diagnostic_code,
            transitions: failure.transitions,
            screenshot: failure.screenshot,
            stopped,
        })
    }
}

/// `state_probe` asks the privileged side for one snapshot of the controlled
/// display (`crate::run_diagnosis`); on desktop builds or a failed query it
/// answers `None` and diagnosis stays silent. The snapshot is
/// consumed before the first task (an empty-display hint) and on a task
/// failure (the concrete cause).
///
/// A failing task is logged and remembered as the run's first failure. Unless
/// the controlled display is empty, the next task still runs; only a user stop
/// or an empty-display failure ends the run early. Tasks are posted one at a
/// time rather than pre-queued because the modal focus gate holds back the
/// *next* post until the user confirms a dialog.
///
/// A stop reports a failure that already happened (MXU does the same) rather than
/// swallowing it, but keeps this repo's distinct `Stopped` outcome when nothing
/// failed: MXU marks still-pending tasks failed, so every cancel reads as a
/// failure there, while this app has a real cancelled state to report.
pub fn run_tasks(
    tasker: &Arc<Tasker>,
    tasks: &[ResolvedTask],
    base_pipeline: &Value,
    logger: &crate::run_log::RunLogger,
    diagnostics: &DiagSink,
    progress: &dyn Fn(u32, u32, &ResolvedTask),
    state_probe: &dyn Fn() -> Option<crate::run_diagnosis::TargetAppState>,
) -> Result<RunOutcome, RuntimeError> {
    crate::run_diagnosis::reset_misses();
    // A soft, informational pre-flight hint. An empty display is a legal
    // starting point when a task starts the game, so this never refuses to
    // run — it only points out the "game expected but nothing starts it"
    // combination while there is still time to tick the right boxes.
    if state_probe().is_some_and(|state| state.display_alive && state.top_package.is_none()) {
        // This stays diagnostic context in the application log only; it is
        // not written to the user-facing task log (live feed or run history).
        log::info!(
            target: crate::run_log::RUN_EVENT_TARGET,
            "The controlled display is empty; tasks that expect a running game will fail \
             recognition unless a task starts it."
        );
    }
    let total = tasks.iter().filter(|task| task.enabled).count() as u32;
    let mut failures = FailureLog::default();
    for (index, task) in tasks.iter().filter(|task| task.enabled).enumerate() {
        if !wait_for_modal_acks(tasker) {
            return Ok(failures.into_stopped_outcome());
        }
        progress(index as u32 + 1, total, task);
        logger
            .append_to_ui(
                crate::run_log::RunEventKind::Task,
                RunState::Running,
                format!("Maa task {} started", task.task.entry),
                Some(task.task.name.clone()),
                None,
            )
            .map_err(|error| RuntimeError::Maa(error.to_string()))?;
        let pipeline = task_pipeline(base_pipeline, Some(task));
        diagnostics.begin_task();
        // A failure to *post* is not a task failure: the queue never started,
        // so it ends the run instead of being remembered and stepped over.
        let job = tasker
            .post_task(&task.task.entry, &pipeline.to_string())
            .map_err(RuntimeError::from)?;
        let status = job.wait();
        if task_was_stopped(status, || tasker.stopping()) {
            return Ok(failures.into_stopped_outcome());
        }
        if status.is_success() {
            continue;
        }
        let entry = task.task.entry.clone();
        let task_name = task.task.name.clone();
        logger
            .append_to_ui(
                crate::run_log::RunEventKind::Task,
                RunState::Running,
                format!("Maa task {entry} failed: {status}"),
                Some(task_name.clone()),
                None,
            )
            .map_err(|error| RuntimeError::Maa(error.to_string()))?;
        // Capture and classify right away: the picture, the miss trail and the
        // display snapshot all describe *this* failure, and every one of them
        // has moved on by the time the run ends. Later failures are the same
        // work again — usually cascades of the first one — so they stay in the
        // live feed and only the first is recorded for the run outcome.
        if failures.first.is_none() {
            let cause = crate::run_diagnosis::classify(
                state_probe().as_ref(),
                &crate::run_diagnosis::missed_nodes(),
            );
            let diagnosis = crate::run_diagnosis::render(&cause);
            let diagnostic_code = failure_diagnostic_code(&cause);
            let screenshot =
                crate::diagnostics::capture_failure_screenshot(logger.run_dir(), &entry)
                    .map_err(|error| error.to_string());
            failures.record(TaskFailure {
                entry,
                task_name,
                status,
                diagnosis,
                diagnostic_code,
                transitions: diagnostics.recent_transitions(),
                screenshot,
            });
            if failure_stops_queue(&cause) {
                break;
            }
        }
    }
    match failures.into_outcome() {
        Some(outcome) => Ok(outcome),
        None => Ok(RunOutcome::Completed),
    }
}

fn failure_diagnostic_code(cause: &crate::run_diagnosis::FailureCause) -> Option<&'static str> {
    match cause {
        crate::run_diagnosis::FailureCause::ScreenEmpty => Some("screenEmpty"),
        _ => None,
    }
}

fn failure_stops_queue(cause: &crate::run_diagnosis::FailureCause) -> bool {
    matches!(cause, crate::run_diagnosis::FailureCause::ScreenEmpty)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::types::{
        ConfiguredTask, ControllerDefinition, ResolvedRun, ResolvedTask, ResourceDefinition,
        TaskDefinition,
    };
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn display_hazards_parse_the_bridge_payload() {
        let hazards = parse_json::<DisplayHazards>(
            r#"{"smartResolution":true,"eyeProtectionSource":"xiaomi:screen_paper_mode_enabled"}"#,
        )
        .expect("valid display hazards");

        assert!(hazards.smart_resolution);
        assert_eq!(
            hazards.eye_protection_source.as_deref(),
            Some("xiaomi:screen_paper_mode_enabled")
        );
        assert_eq!(
            serde_json::to_value(&hazards).unwrap(),
            serde_json::json!({
                "smartResolution": true,
                "adbInputRestricted": false,
                "eyeProtectionSource": "xiaomi:screen_paper_mode_enabled"
            })
        );
    }

    #[test]
    fn invalid_display_hazards_payload_is_ignored() {
        assert_eq!(parse_json::<DisplayHazards>("not json"), None);
    }

    #[test]
    fn unavailable_display_hazards_report_no_hazard() {
        let hazards = DisplayHazards::default();

        assert!(!hazards.smart_resolution);
        assert_eq!(hazards.eye_protection_source, None);
        assert_eq!(
            serde_json::to_value(&hazards).unwrap(),
            serde_json::json!({
                "smartResolution": false,
                "adbInputRestricted": false,
                "eyeProtectionSource": null
            })
        );
    }

    #[test]
    fn bundles_load_in_order_and_a_later_success_cannot_mask_a_failure() {
        let paths = [
            "base".to_string(),
            "broken".to_string(),
            "extra".to_string(),
        ];
        let mut visited = Vec::new();
        let error = load_resource_bundles("/project", &paths, |path| {
            visited.push(path.to_path_buf());
            if path.ends_with("broken") {
                return Err(resource_bundle_load_error(path, &[]));
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(
            visited,
            [
                PathBuf::from("/project/base"),
                PathBuf::from("/project/broken")
            ]
        );
        assert_eq!(
            error.to_string(),
            "resource bundle /project/broken could not be loaded"
        );
    }

    #[test]
    fn attached_bundle_failure_names_its_source_after_the_base_bundles_load() {
        let mut visited = Vec::new();
        let errors = [ResourceLoadError {
            code: "node_reference_not_found".to_string(),
            file: Some("pipeline/example.json".to_string()),
            node: Some("Start".to_string()),
            pointer: Some("/Start/next/0".to_string()),
            field: Some("next".to_string()),
            target: None,
        }];
        let mut load = |path: &Path| {
            visited.push(path.to_path_buf());
            if path.ends_with("attached") {
                return Err(resource_bundle_load_error(path, &errors));
            }
            Ok(())
        };
        load_resource_bundles(
            "/project",
            &["base".to_string(), "overlay".to_string()],
            &mut load,
        )
        .unwrap();
        let error = load_resource_bundles("/project", &["attached".to_string()], load).unwrap_err();
        assert_eq!(
            visited,
            [
                PathBuf::from("/project/base"),
                PathBuf::from("/project/overlay"),
                PathBuf::from("/project/attached"),
            ]
        );
        assert_eq!(
            error.to_string(),
            "resource bundle /project/attached could not be loaded: node_reference_not_found, file=pipeline/example.json, node=Start, field=next, pointer=/Start/next/0"
        );
    }

    #[test]
    fn only_natural_run_endings_qualify_for_closing_the_target_app() {
        assert!(RunOutcome::Completed.is_natural_end());
        assert!(RunOutcome::Failed {
            entry: "login".to_string(),
            task_name: "Login".to_string(),
            status: MaaStatus::FAILED,
            diagnosis: None,
            diagnostic_code: None,
            transitions: Vec::new(),
            screenshot: Err("not captured in this test".to_string()),
            stopped: false,
        }
        .is_natural_end());
        assert!(!RunOutcome::Stopped.is_natural_end());
        // A failure the user cut short is still a failure, but stopping is not a
        // natural ending: the target app must stay open.
        assert!(!RunOutcome::Failed {
            entry: "login".to_string(),
            task_name: "Login".to_string(),
            status: MaaStatus::FAILED,
            diagnosis: None,
            diagnostic_code: None,
            transitions: Vec::new(),
            screenshot: Err("not captured in this test".to_string()),
            stopped: true,
        }
        .is_natural_end());
    }

    #[test]
    fn a_run_without_failures_completes() {
        assert!(FailureLog::default().into_outcome().is_none());
    }

    #[test]
    fn stopping_without_a_failure_is_a_stop() {
        assert!(matches!(
            FailureLog::default().into_stopped_outcome(),
            RunOutcome::Stopped
        ));
    }

    #[test]
    fn cancelled_status_is_terminal_even_after_the_tasker_settles() {
        assert!(task_was_stopped(MaaStatus::CANCELLED, || false));
    }

    #[test]
    fn task_failure_and_pipeline_stop_task_keep_their_framework_results() {
        assert!(!task_was_stopped(MaaStatus::FAILED, || false));
        assert!(task_was_stopped(MaaStatus::FAILED, || true));
        assert!(!task_was_stopped(MaaStatus::SUCCEEDED, || true));
    }

    #[test]
    fn only_an_empty_screen_stops_the_remaining_task_queue() {
        assert!(failure_stops_queue(
            &crate::run_diagnosis::FailureCause::ScreenEmpty
        ));
        assert!(!failure_stops_queue(
            &crate::run_diagnosis::FailureCause::DisplayGone
        ));
        assert!(!failure_stops_queue(
            &crate::run_diagnosis::FailureCause::RecognitionMissed { missed: Vec::new() }
        ));
        assert_eq!(
            failure_diagnostic_code(&crate::run_diagnosis::FailureCause::ScreenEmpty),
            Some("screenEmpty")
        );
        assert_eq!(
            failure_diagnostic_code(&crate::run_diagnosis::FailureCause::DisplayGone),
            None
        );
    }

    #[test]
    fn stopping_after_a_failure_still_reports_that_failure() {
        let mut failures = FailureLog::default();
        failures.record(TaskFailure {
            entry: "SellProduct".to_string(),
            task_name: "OutpostTrading".to_string(),
            status: MaaStatus::FAILED,
            diagnosis: Some("no app was running on the controlled display".to_string()),
            diagnostic_code: Some("screenEmpty"),
            transitions: Vec::new(),
            screenshot: Err("not captured in this test".to_string()),
        });

        assert!(task_was_stopped(MaaStatus::CANCELLED, || false));
        match failures.into_stopped_outcome() {
            RunOutcome::Failed {
                entry,
                diagnosis,
                diagnostic_code,
                stopped,
                ..
            } => {
                assert_eq!(entry, "SellProduct");
                // The diagnosis only ever travels in the run's final event, so
                // discarding it here would hide it from the user entirely.
                assert_eq!(
                    diagnosis.as_deref(),
                    Some("no app was running on the controlled display")
                );
                assert_eq!(diagnostic_code, Some("screenEmpty"));
                assert!(stopped);
            }
            _ => panic!("a failure that already happened must still be reported"),
        }
    }

    #[test]
    fn a_failing_task_does_not_hide_later_tasks_and_the_first_failure_is_reported() {
        let mut failures = FailureLog::default();
        failures.record(TaskFailure {
            entry: "SellProduct".to_string(),
            task_name: "OutpostTrading".to_string(),
            status: MaaStatus::FAILED,
            diagnosis: Some("the virtual display was lost".to_string()),
            diagnostic_code: None,
            transitions: Vec::new(),
            screenshot: Ok(PathBuf::from("screens/failure.png")),
        });
        // The queue kept going: a later task succeeded, then another failed.
        failures.record(TaskFailure {
            entry: "Collect".to_string(),
            task_name: "DailyRewards".to_string(),
            status: MaaStatus::FAILED,
            diagnosis: Some("this diagnosis must be dropped".to_string()),
            diagnostic_code: None,
            transitions: Vec::new(),
            screenshot: Ok(PathBuf::from("screens/failure.png")),
        });

        let outcome = failures
            .into_outcome()
            .expect("a failure must be reported as the run outcome");
        match outcome {
            RunOutcome::Failed {
                entry,
                task_name,
                status,
                diagnosis,
                diagnostic_code,
                screenshot,
                stopped,
                ..
            } => {
                assert_eq!(entry, "SellProduct");
                assert_eq!(task_name, "OutpostTrading");
                assert_eq!(status, MaaStatus::FAILED);
                assert_eq!(diagnosis.as_deref(), Some("the virtual display was lost"));
                assert_eq!(diagnostic_code, None);
                assert_eq!(screenshot.unwrap(), PathBuf::from("screens/failure.png"));
                assert!(!stopped);
            }
            _ => panic!("a run that contains a failure must not report success"),
        }
    }

    #[test]
    fn task_failure_event_keeps_diagnosis_out_of_the_short_message() {
        let (message, data) = task_failed_event(
            "StartUp",
            &MaaStatus::FAILED,
            Some("recognition matched nothing; last unmatched nodes: CandyCancel"),
            None,
            &[],
        );
        assert_eq!(message, "Maa task StartUp failed: Failed");
        assert_eq!(
            data,
            Some(serde_json::json!({
                "diagnosis": "recognition matched nothing; last unmatched nodes: CandyCancel"
            }))
        );

        let (message, data) = task_failed_event(
            "StartUp",
            &MaaStatus::FAILED,
            None,
            Some("screenEmpty"),
            &[],
        );
        assert_eq!(message, "Maa task StartUp failed: Failed");
        assert_eq!(
            data,
            Some(serde_json::json!({
                "diagnosis": null,
                "diagnostic": "screenEmpty"
            }))
        );

        let (_, data) = task_failed_event("StartUp", &MaaStatus::FAILED, None, None, &[]);
        assert_eq!(data, None);
    }

    #[test]
    fn debug_mode_switches_both_the_app_log_level_and_the_framework_flag() {
        apply_debug_mode(true);
        assert!(maa_debug_mode());
        assert_eq!(log::max_level(), log::LevelFilter::Debug);

        apply_debug_mode(false);
        assert!(!maa_debug_mode());
        assert_eq!(log::max_level(), log::LevelFilter::Info);
    }

    #[test]
    fn task_pipeline_overrides_are_scoped_to_task() {
        let task = ResolvedTask {
            task: TaskDefinition {
                name: "Task".to_string(),
                label: "Task".to_string(),
                entry: "Entry".to_string(),
                description: None,
                groups: Vec::new(),
                controllers: Vec::new(),
                resources: Vec::new(),
                options: Vec::new(),
                pipeline_override: serde_json::json!({"Task": {"next": ["A"]}}),
                default_check: true,
                icon: None,
            },
            configured: None,
            enabled: true,
            unavailable_reason: None,
            pipeline_override: serde_json::json!({"Task": {"timeout": 1000}}),
        };

        let pipeline = task_pipeline(
            &serde_json::json!({"Task": {"timeout": 5000}, "Global": true}),
            Some(&task),
        );
        assert_eq!(
            pipeline,
            serde_json::json!({"Task": {"timeout": 1000, "next": ["A"]}, "Global": true})
        );
    }

    #[test]
    fn maa_library_initialization_is_cached() {
        let state = std::sync::OnceLock::new();
        let load_count = std::sync::Arc::new(AtomicUsize::new(0));
        let loader_count = load_count.clone();

        ensure_maa_library_with(&state, Path::new("maa"), move |_path| {
            loader_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
        .expect("first load should succeed");
        ensure_maa_library_with(&state, Path::new("maa"), |_path| {
            panic!("a cached library must not be loaded again");
        })
        .expect("the cached load should succeed");

        assert_eq!(load_count.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn maa_library_failure_is_cached() {
        let state = std::sync::OnceLock::new();

        let first = ensure_maa_library_with(&state, Path::new("maa"), |_path| {
            Err("load failed".to_string())
        });
        let second = ensure_maa_library_with(&state, Path::new("maa"), |_path| {
            panic!("a cached failure must not be loaded again");
        });

        assert!(matches!(first, Err(RuntimeError::Maa(message)) if message == "load failed"));
        assert!(matches!(second, Err(RuntimeError::Maa(message)) if message == "load failed"));
    }

    #[test]
    fn framework_logging_is_reconfigured_only_after_library_load() {
        let state = std::sync::OnceLock::new();
        assert!(!maa_library_loaded(&state));

        ensure_maa_library_with(&state, Path::new("maa"), |_path| Ok(())).unwrap();

        assert!(maa_library_loaded(&state));
    }

    #[test]
    fn framework_logging_skips_reconfiguration_after_load_failure() {
        let state = std::sync::OnceLock::new();

        ensure_maa_library_with(&state, Path::new("maa"), |_path| {
            Err("load failed".to_string())
        })
        .unwrap_err();

        assert!(!maa_library_loaded(&state));
    }

    #[test]
    fn ocr_model_validation_accepts_files_across_resource_paths() {
        let root = std::env::temp_dir().join(format!("mta-ocr-{}", uuid::Uuid::new_v4()));
        let base = root.join("base/model/ocr");
        let extra = root.join("extra/model/ocr");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&extra).unwrap();
        std::fs::write(base.join("det.onnx"), b"det").unwrap();
        std::fs::write(extra.join("rec.onnx"), b"rec").unwrap();
        std::fs::write(extra.join("keys.txt"), b"keys").unwrap();

        let result = validate_ocr_models(
            &root.to_string_lossy(),
            &[ResourceDefinition {
                name: "official".to_string(),
                label: "Official".to_string(),
                description: None,
                paths: vec!["base".to_string(), "extra".to_string()],
                controllers: Vec::new(),
                options: Vec::new(),
                hash: None,
                raw: serde_json::Value::Null,
            }],
            &[],
        );

        assert!(result.is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ocr_model_validation_rejects_a_missing_directory() {
        let root = std::env::temp_dir().join(format!("mta-ocr-{}", uuid::Uuid::new_v4()));

        let error = validate_ocr_models(
            &root.to_string_lossy(),
            &[ResourceDefinition {
                name: "official".to_string(),
                label: "Official".to_string(),
                description: None,
                paths: vec!["base".to_string()],
                controllers: Vec::new(),
                options: Vec::new(),
                hash: None,
                raw: serde_json::Value::Null,
            }],
            &[],
        )
        .unwrap_err();

        assert!(matches!(error, RuntimeError::OcrModelIncomplete(_)));
        assert!(error.to_string().contains("det.onnx"));
        assert!(error.to_string().contains("rec.onnx"));
        assert!(error.to_string().contains("keys.txt"));
    }

    #[test]
    fn ocr_model_validation_rejects_a_partial_model() {
        let root = std::env::temp_dir().join(format!("mta-ocr-{}", uuid::Uuid::new_v4()));
        let model = root.join("base/model/ocr");
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(model.join("det.onnx"), b"det").unwrap();
        std::fs::write(model.join("keys.txt"), b"keys").unwrap();

        let error = validate_ocr_models(
            &root.to_string_lossy(),
            &[ResourceDefinition {
                name: "official".to_string(),
                label: "Official".to_string(),
                description: None,
                paths: vec!["base".to_string()],
                controllers: Vec::new(),
                options: Vec::new(),
                hash: None,
                raw: serde_json::Value::Null,
            }],
            &[],
        )
        .unwrap_err();

        assert!(error.to_string().contains("rec.onnx"));
        std::fs::remove_dir_all(root).unwrap();
    }

    fn test_resource(paths: &[&str]) -> ResourceDefinition {
        ResourceDefinition {
            name: "official".to_string(),
            label: "Official".to_string(),
            description: None,
            paths: paths.iter().map(|path| (*path).to_string()).collect(),
            controllers: Vec::new(),
            options: Vec::new(),
            hash: None,
            raw: serde_json::Value::Null,
        }
    }

    fn test_controller(paths: &[&str]) -> ControllerDefinition {
        ControllerDefinition {
            name: "ADB".to_string(),
            label: "Android".to_string(),
            controller_type: "AndroidNative".to_string(),
            spec: Default::default(),
            raw: serde_json::json!({
                "attach_resource_path": paths,
            }),
        }
    }

    #[test]
    fn ncnn_pinning_precedes_configuration_and_only_failures_warn() {
        use crate::run_log::{RunEventKind, RunLogger};

        let root = tempfile::tempdir().unwrap();
        let backend = InferenceBackend::Ncnn {
            trigger: "attached/model/detect/yolo.ncnn.param".into(),
        };
        for (id, pin_result) in [
            ("failed", Err("bridge unavailable".into())),
            ("pinned", Ok(())),
        ] {
            let logger = RunLogger::create(root.path(), id, 1).unwrap();
            let calls = std::cell::RefCell::new(Vec::new());
            configure_inference_backend(
                &backend,
                Some(&logger),
                || {
                    calls.borrow_mut().push("pin");
                    pin_result
                },
                || {
                    calls.borrow_mut().push("enable");
                    Ok(())
                },
            )
            .unwrap();

            assert_eq!(calls.into_inner(), ["pin", "enable"]);
            let events = crate::run_history::read(root.path(), id).unwrap();
            assert_eq!(events[0].kind, RunEventKind::Preparing);
            assert_eq!(events[0].data.as_ref().unwrap()["backend"], "ncnn");
            if id == "failed" {
                assert_eq!(events.len(), 2);
                assert_eq!(events[1].kind, RunEventKind::Warning);
                assert_eq!(events[1].state, RunState::Preparing);
                assert!(events[1].message.contains("bridge unavailable"));
            } else {
                assert_eq!(events.len(), 1);
            }
        }
    }

    #[test]
    fn ncnn_option_errors_still_fail_session_preparation() {
        let result = configure_inference_backend(
            &InferenceBackend::Ncnn {
                trigger: "model".into(),
            },
            None,
            || Err("pin failed".into()),
            || Err(RuntimeError::Maa("option rejected".into())),
        );
        assert!(matches!(result, Err(RuntimeError::Maa(message)) if message == "option rejected"));
    }

    #[test]
    fn onnx_skips_openmp_and_ncnn_options() {
        configure_inference_backend(
            &InferenceBackend::OnnxRuntime,
            None,
            || panic!("ONNX must skip OpenMP registration"),
            || panic!("ONNX must keep the default provider"),
        )
        .unwrap();
    }

    #[test]
    fn ncnn_detection_finds_a_model_anywhere_in_a_path_tree() {
        let root = std::env::temp_dir().join(format!("mta-ncnn-{}", uuid::Uuid::new_v4()));
        let model = root.join("base/model/detect");
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(model.join("yolo.ncnn.param"), b"param").unwrap();

        assert_eq!(
            detect_inference_backend(&root.to_string_lossy(), &["base"]),
            InferenceBackend::Ncnn {
                trigger: "base/model/detect/yolo.ncnn.param".to_string(),
            }
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ncnn_detection_includes_controller_attached_paths() {
        let root = std::env::temp_dir().join(format!("mta-ncnn-{}", uuid::Uuid::new_v4()));
        let onnx_model = root.join("base/model/ocr");
        let attached_model = root.join("attached/model/detect");
        std::fs::create_dir_all(&onnx_model).unwrap();
        std::fs::create_dir_all(&attached_model).unwrap();
        std::fs::write(onnx_model.join("det.onnx"), b"det").unwrap();
        std::fs::write(attached_model.join("yolo.ncnn.param"), b"param").unwrap();

        assert_eq!(
            detect_inference_backend(&root.to_string_lossy(), &["base", "attached"]),
            InferenceBackend::Ncnn {
                trigger: "attached/model/detect/yolo.ncnn.param".to_string(),
            }
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ncnn_detection_ignores_onnx_and_empty_path_trees() {
        let onnx_root = std::env::temp_dir().join(format!("mta-ncnn-{}", uuid::Uuid::new_v4()));
        let onnx_model = onnx_root.join("base/model/ocr");
        std::fs::create_dir_all(&onnx_model).unwrap();
        std::fs::write(onnx_model.join("det.onnx"), b"det").unwrap();

        let empty_root = std::env::temp_dir().join(format!("mta-ncnn-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(empty_root.join("base/model/ocr")).unwrap();

        assert_eq!(
            detect_inference_backend(&onnx_root.to_string_lossy(), &["base"]),
            InferenceBackend::OnnxRuntime
        );
        assert_eq!(
            detect_inference_backend(&empty_root.to_string_lossy(), &["base"]),
            InferenceBackend::OnnxRuntime
        );
        std::fs::remove_dir_all(onnx_root).unwrap();
        std::fs::remove_dir_all(empty_root).unwrap();
    }

    #[test]
    fn ocr_model_validation_accepts_a_complete_ncnn_model_without_sidecars() {
        let root = std::env::temp_dir().join(format!("mta-ocr-{}", uuid::Uuid::new_v4()));
        let model = root.join("base/model/ocr");
        std::fs::create_dir_all(&model).unwrap();
        let expected_files = [
            "det.ncnn.param",
            "det.ncnn.bin",
            "rec.ncnn.param",
            "rec.ncnn.bin",
            "keys.txt",
        ];
        assert_eq!(OCR_NCNN_MODEL_FILES.as_slice(), expected_files.as_slice());
        for file in expected_files {
            std::fs::write(model.join(file), file).unwrap();
        }

        let result = validate_ocr_models(&root.to_string_lossy(), &[test_resource(&["base"])], &[]);
        assert!(result.is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ocr_model_validation_enforces_every_ncnn_requirement() {
        let expected_files = [
            "det.ncnn.param",
            "det.ncnn.bin",
            "rec.ncnn.param",
            "rec.ncnn.bin",
            "keys.txt",
        ];
        for missing_file in expected_files {
            let root = std::env::temp_dir().join(format!("mta-ocr-{}", uuid::Uuid::new_v4()));
            let model = root.join("base/model/ocr");
            std::fs::create_dir_all(&model).unwrap();
            for file in expected_files {
                if file != missing_file {
                    std::fs::write(model.join(file), file).unwrap();
                }
            }

            let error =
                validate_ocr_models(&root.to_string_lossy(), &[test_resource(&["base"])], &[])
                    .unwrap_err();

            assert!(matches!(error, RuntimeError::OcrModelIncomplete(_)));
            assert!(error.to_string().contains(missing_file));
            assert!(error.to_string().contains("no ONNX fallback"));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn ocr_model_validation_validates_optional_ncnn_ocr_sidecars() {
        let root = std::env::temp_dir().join(format!("mta-ocr-{}", uuid::Uuid::new_v4()));
        let model = root.join("base/model/ocr");
        std::fs::create_dir_all(&model).unwrap();
        for file in OCR_NCNN_MODEL_FILES {
            std::fs::write(model.join(file), file).unwrap();
        }
        std::fs::write(
            model.join("det.ncnn.json"),
            r#"{"input_shape":[1,3,48,-1],"options":{"use_fp16_packed":true,"use_fp16_storage":true,"use_fp16_arithmetic":true}}"#,
        )
        .unwrap();
        assert!(
            validate_ocr_models(&root.to_string_lossy(), &[test_resource(&["base"])], &[]).is_ok()
        );

        std::fs::write(
            model.join("rec.ncnn.json"),
            r#"{"options":{"use_fp16_storage":"yes"}}"#,
        )
        .unwrap();
        let error = validate_ocr_models(&root.to_string_lossy(), &[test_resource(&["base"])], &[])
            .unwrap_err();
        assert!(matches!(error, RuntimeError::NcnnModelInvalid(_)));
        assert!(error.to_string().contains("use_fp16_storage"));

        std::fs::write(model.join("rec.ncnn.json"), "{invalid json").unwrap();
        let error = validate_ocr_models(&root.to_string_lossy(), &[test_resource(&["base"])], &[])
            .unwrap_err();
        assert!(matches!(error, RuntimeError::NcnnModelInvalid(_)));
        assert!(error.to_string().contains("not valid JSON"));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ncnn_validation_requires_complete_non_ocr_triple_and_input_shape() {
        let root = std::env::temp_dir().join(format!("mta-ncnn-{}", uuid::Uuid::new_v4()));
        let ocr = root.join("base/model/ocr");
        let detect = root.join("base/model/detect");
        std::fs::create_dir_all(&ocr).unwrap();
        std::fs::create_dir_all(&detect).unwrap();
        for file in OCR_NCNN_MODEL_FILES {
            std::fs::write(ocr.join(file), file).unwrap();
        }
        std::fs::write(detect.join("yolo.ncnn.param"), b"param").unwrap();

        let missing =
            validate_ocr_models(&root.to_string_lossy(), &[test_resource(&["base"])], &[])
                .unwrap_err();
        assert!(matches!(missing, RuntimeError::NcnnModelInvalid(_)));
        assert!(missing.to_string().contains("yolo.ncnn.bin"));
        assert!(missing.to_string().contains("yolo.ncnn.json"));

        std::fs::write(detect.join("yolo.ncnn.bin"), b"bin").unwrap();
        std::fs::write(detect.join("yolo.ncnn.json"), "{}").unwrap();
        let no_shape =
            validate_ocr_models(&root.to_string_lossy(), &[test_resource(&["base"])], &[])
                .unwrap_err();
        assert!(matches!(no_shape, RuntimeError::NcnnModelInvalid(_)));
        assert!(no_shape.to_string().contains("input_shape"));

        std::fs::write(
            detect.join("yolo.ncnn.json"),
            r#"{"input_shape":[2,3,640,640]}"#,
        )
        .unwrap();
        let bad_shape =
            validate_ocr_models(&root.to_string_lossy(), &[test_resource(&["base"])], &[])
                .unwrap_err();
        assert!(matches!(bad_shape, RuntimeError::NcnnModelInvalid(_)));
        assert!(bad_shape.to_string().contains("input_shape"));

        std::fs::write(
            detect.join("yolo.ncnn.json"),
            r#"{"input_shape":[1,3,640,640]}"#,
        )
        .unwrap();
        assert!(
            validate_ocr_models(&root.to_string_lossy(), &[test_resource(&["base"])], &[]).is_ok()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ocr_model_validation_filters_controller_attachments_by_resource_controllers() {
        let root = std::env::temp_dir().join(format!("mta-ocr-{}", uuid::Uuid::new_v4()));
        let base_model = root.join("base/model/ocr");
        let attached_model = root.join("attached/model/detect");
        std::fs::create_dir_all(&base_model).unwrap();
        std::fs::create_dir_all(&attached_model).unwrap();
        for file in OCR_ONNX_MODEL_FILES {
            std::fs::write(base_model.join(file), file).unwrap();
        }
        std::fs::write(attached_model.join("model.ncnn.param"), b"param").unwrap();

        let mut restricted = test_resource(&["base"]);
        restricted.controllers = vec!["Win32".to_string()];

        assert!(validate_ocr_models(
            &root.to_string_lossy(),
            &[restricted],
            &[test_controller(&["attached"])],
        )
        .is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ocr_model_validation_requires_ncnn_files_from_controller_attachments() {
        let root = std::env::temp_dir().join(format!("mta-ocr-{}", uuid::Uuid::new_v4()));
        let base_model = root.join("base/model/ocr");
        let attached_model = root.join("attached/model/ocr");
        std::fs::create_dir_all(&base_model).unwrap();
        std::fs::create_dir_all(&attached_model).unwrap();
        std::fs::write(base_model.join("det.onnx"), b"onnx").unwrap();
        std::fs::write(attached_model.join("model.ncnn.param"), b"param").unwrap();

        let error = validate_ocr_models(
            &root.to_string_lossy(),
            &[test_resource(&["base"])],
            &[test_controller(&["attached"])],
        )
        .unwrap_err();

        assert!(matches!(error, RuntimeError::OcrModelIncomplete(_)));
        assert!(error.to_string().contains("det.ncnn.param"));
        assert!(error
            .to_string()
            .contains("attached/model/ocr/model.ncnn.param"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ocr_model_validation_accepts_ncnn_files_across_attachments() {
        let root = std::env::temp_dir().join(format!("mta-ocr-{}", uuid::Uuid::new_v4()));
        let base_model = root.join("base/model/detect");
        let attached_model = root.join("attached/model/ocr");
        std::fs::create_dir_all(&base_model).unwrap();
        std::fs::create_dir_all(&attached_model).unwrap();
        std::fs::write(base_model.join("detector.ncnn.param"), b"param").unwrap();
        std::fs::write(base_model.join("detector.ncnn.bin"), b"bin").unwrap();
        std::fs::write(
            base_model.join("detector.ncnn.json"),
            r#"{"input_shape":[1,3,640,640]}"#,
        )
        .unwrap();
        for file in OCR_NCNN_MODEL_FILES {
            std::fs::write(attached_model.join(file), file).unwrap();
        }

        let result = validate_ocr_models(
            &root.to_string_lossy(),
            &[test_resource(&["base"])],
            &[test_controller(&["attached"])],
        );

        assert!(result.is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn configure_screen_stores_a_valid_size() {
        configure_screen(1080, 2400);
        assert!(screen_size().is_some());
        configure_screen(1080, 2400);
        assert_eq!(screen_size(), Some((1080, 2400)));
    }

    #[test]
    fn active_display_id_rejects_negative_values() {
        set_active_display(17);
        assert_eq!(active_display_id(), 17);
        set_active_display(-1);
        assert_eq!(active_display_id(), 17);
        set_active_display(0);
        assert_eq!(active_display_id(), 0);
    }

    #[test]
    fn execution_results_expose_restoration_severity() {
        clear_run_result();
        set_execution_result(
            Some("run-1"),
            RunState::Idle,
            RunResultSeverity::Error,
            "the control unit is not connected".to_string(),
        );
        let failure = run_result().expect("failure result");
        assert_eq!(failure.severity, RunResultSeverity::Error);
        assert_eq!(
            serde_json::to_value(&failure).unwrap()["severity"],
            serde_json::json!("error")
        );

        clear_run_result();
        set_execution_result(
            Some("run-1"),
            RunState::Idle,
            RunResultSeverity::Info,
            "The run completed".to_string(),
        );
        let completed = run_result().expect("completed result");
        assert_eq!(completed.severity, RunResultSeverity::Info);
        assert_eq!(
            serde_json::to_value(&completed).unwrap()["severity"],
            serde_json::json!("info")
        );
        clear_run_result();
    }

    #[test]
    fn idle_run_result_serializes_without_an_execution_id() {
        let idle = RunResult::idle();
        assert_eq!(idle.state, RunState::Idle);
        assert_eq!(idle.severity, RunResultSeverity::Info);
        assert_eq!(idle.execution_id, None);

        let value = serde_json::to_value(&idle).expect("idle result should serialize");
        assert_eq!(value["executionId"], serde_json::Value::Null);
        assert_eq!(value["state"], serde_json::json!("Idle"));
        assert_eq!(value["severity"], serde_json::json!("info"));
    }

    #[test]
    fn attach_resource_paths_come_from_the_controller() {
        let controller = test_controller(&["resource/extra", "resource/shared"]);

        assert_eq!(
            controller_attach_resource_paths(&controller),
            vec!["resource/extra".to_string(), "resource/shared".to_string()]
        );
    }

    #[test]
    fn preparing_lease_rejects_a_second_start() {
        let sessions = MaaSessions::default();
        assert_eq!(sessions.status(), RunState::Idle);
        assert!(!sessions.begin_preparing("run-1").unwrap());
        assert_eq!(
            sessions.live_execution(),
            Some(("run-1".to_string(), RunState::Preparing))
        );
        assert_eq!(sessions.status(), RunState::Preparing);
        assert!(sessions
            .begin_preparing("run-2")
            .unwrap_err()
            .to_string()
            .contains("another run is preparing"));
        sessions.finish("run-1");
        assert_eq!(sessions.status(), RunState::Idle);
        assert_eq!(sessions.live_execution(), None);
    }

    #[test]
    fn pending_stop_is_scoped_to_execution_id() {
        let sessions = MaaSessions::default();
        assert!(sessions.request_stop(Some("run-1")).unwrap());
        assert!(sessions.begin_preparing("run-1").is_ok());
        sessions.finish("run-1");
        assert!(sessions.begin_preparing("run-1").is_ok());
        assert!(sessions.request_stop(Some("run-2")).is_err());
        assert_eq!(sessions.status(), RunState::Preparing);
    }

    #[test]
    fn finished_run_rejects_a_late_stop() {
        let sessions = MaaSessions::default();
        sessions.begin_preparing("run-1").unwrap();
        let mut terminal_message = None;
        sessions.finish_with("run-1", || terminal_message = Some("completed"));

        assert_eq!(terminal_message, Some("completed"));
        assert!(!sessions.request_stop(Some("run-1")).unwrap());
        assert_eq!(sessions.status(), RunState::Idle);
    }

    #[test]
    fn a_failed_preparation_releases_the_wedged_lease() {
        let sessions = MaaSessions::default();
        sessions.begin_preparing("run-1").unwrap();

        // A stop arrives while the run is still preparing.
        assert!(sessions.request_stop(Some("run-1")).unwrap());
        assert_eq!(sessions.status(), RunState::Preparing);

        // start_run fails before Maa starts (for example, the privileged
        // control service rejected the virtual display) and must finish the
        // lease, or every later start and stop stays stuck on this run.
        sessions.finish("run-1");
        assert_eq!(sessions.status(), RunState::Idle);
        assert!(!sessions.request_stop(Some("run-1")).unwrap());
        assert!(sessions.begin_preparing("run-2").is_ok());
    }

    #[test]
    fn a_new_run_can_stop_after_an_old_run_finished() {
        let sessions = MaaSessions::default();
        sessions.begin_preparing("run-1").unwrap();
        sessions.finish("run-1");

        assert!(sessions.begin_preparing("run-2").is_ok());
        let mut stopping_message = None;
        assert!(sessions
            .request_stop_with(Some("run-2"), || stopping_message = Some("stopping"))
            .unwrap());
        assert_eq!(stopping_message, Some("stopping"));
    }

    // A stop the supervisor owns must not read as a manual stop when the run
    // ends, and a late manual tap must not relabel it.
    #[test]
    fn a_supervisor_stop_keeps_its_origin() {
        let sessions = MaaSessions::default();
        sessions.begin_preparing("run-1").unwrap();
        assert_eq!(sessions.stop_origin(), StopOrigin::User);

        assert!(sessions
            .request_stop_origin(Some("run-1"), StopOrigin::RunDurationLimit)
            .unwrap());
        assert_eq!(sessions.stop_origin(), StopOrigin::RunDurationLimit);

        // The user taps stop after the limit fired: the run still reads as a
        // duration-limit stop, not a manual one.
        assert!(sessions.request_stop(Some("run-1")).unwrap());
        assert_eq!(sessions.stop_origin(), StopOrigin::RunDurationLimit);
        assert_eq!(sessions.stop_origin().outcome_label(), "time_limit");
    }

    #[test]
    fn a_new_run_resets_the_latched_origin() {
        let sessions = MaaSessions::default();
        sessions.begin_preparing("run-1").unwrap();
        sessions
            .request_stop_origin(Some("run-1"), StopOrigin::Fatal)
            .unwrap();
        sessions.finish("run-1");

        assert!(sessions.begin_preparing("run-2").is_ok());
        assert_eq!(sessions.stop_origin(), StopOrigin::User);
    }

    #[test]
    fn stop_origin_phrases_only_the_manual_case_as_a_stop() {
        assert_eq!(StopOrigin::User.outcome_label(), "stopped");
        assert_eq!(StopOrigin::Fatal.outcome_label(), "aborted");
        assert_eq!(StopOrigin::RunDurationLimit.outcome_label(), "time_limit");
        assert_eq!(StopOrigin::User.message(), "The run was stopped");
        assert!(StopOrigin::Fatal.message().contains("aborted"));
        assert!(StopOrigin::RunDurationLimit
            .message()
            .contains("maximum duration"));
    }

    #[test]
    fn finishing_lease_blocks_new_runs_and_accepts_a_stop() {
        let sessions = MaaSessions::default();
        *sessions.lease.lock().unwrap() = SessionLease::Finishing("run-1".to_string());

        assert_eq!(sessions.status(), RunState::Stopping);
        assert_eq!(sessions.live_execution(), None);
        assert!(sessions.begin_preparing("run-2").is_err());

        let mut stopping_message = None;
        assert!(sessions
            .request_stop_with(Some("run-1"), || stopping_message = Some("stopping"))
            .unwrap());
        assert_eq!(stopping_message, Some("stopping"));
    }

    #[test]
    fn finishing_lease_rejects_a_stop_for_another_run() {
        let sessions = MaaSessions::default();
        *sessions.lease.lock().unwrap() = SessionLease::Finishing("run-1".to_string());

        assert!(sessions.request_stop(Some("run-2")).is_err());
    }

    #[test]
    fn finish_with_reports_a_preparing_run_once() {
        let sessions = MaaSessions::default();
        sessions.begin_preparing("run-1").unwrap();

        let mut finished = 0;
        sessions.finish_with("run-1", || finished += 1);
        sessions.finish_with("run-1", || finished += 1);

        assert_eq!(finished, 1);
        assert_eq!(sessions.status(), RunState::Idle);
    }

    #[test]
    fn task_definitions_remain_cloneable_for_runtime_queue() {
        let task = ConfiguredTask {
            instance_id: "test".to_string(),
            task_name: "Task".to_string(),
            enabled: true,
            option_values: BTreeMap::new(),
            custom_label: None,
        };
        let _clone = task.clone();
        let _controller = ControllerDefinition {
            name: "controller".to_string(),
            label: "Controller".to_string(),
            controller_type: "AndroidNative".to_string(),
            spec: Default::default(),
            raw: serde_json::Value::Null,
        };
    }

    #[test]
    fn custom_controller_library_must_exist_inside_project_root() {
        let root = std::env::temp_dir().join(format!("mta-custom-ctrl-{}", uuid::Uuid::new_v4()));
        let lib_dir = root.join("controllers");
        std::fs::create_dir_all(&lib_dir).unwrap();
        let lib_file = lib_dir.join("libcustom.so");
        std::fs::write(&lib_file, b"").unwrap();

        let resolved =
            resolve_custom_controller_library(&root.to_string_lossy(), "controllers/libcustom.so")
                .expect("relative library inside project root should resolve");
        assert_eq!(resolved, std::fs::canonicalize(&lib_file).unwrap());

        for invalid in [
            "",
            "/etc/libcustom.so",
            "../outside.so",
            "controllers/missing.so",
        ] {
            assert!(
                resolve_custom_controller_library(&root.to_string_lossy(), invalid).is_err(),
                "expected error for {invalid:?}"
            );
        }

        std::fs::remove_dir_all(&root).ok();
        let _resource = ResourceDefinition {
            name: "resource".to_string(),
            label: "Resource".to_string(),
            description: None,
            paths: Vec::new(),
            controllers: Vec::new(),
            options: Vec::new(),
            hash: None,
            raw: serde_json::Value::Null,
        };
    }
}
