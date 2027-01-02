mod agent;
mod atomic_io;
mod background_image;
mod configuration_backup;
mod diagnostics;
mod directory_access;
mod domain;
mod focus;
#[cfg(target_os = "android")]
mod ncnn_openmp;
mod option_path;
mod persistence;
mod pretask;
mod run_diagnosis;
mod run_history;
mod run_log;
mod run_progress;
mod run_supervisor;
mod runtime;
mod schedule;
mod secrets;
mod system_notification;
mod telemetry;
mod update;
mod version;

use domain::loader::ProjectLoader;
use domain::resolver::{resolve_run, task_unavailable_reason, ResolverError};
use domain::types::{
    ConfigurationTemplate, ConfiguredTask, Project, RunConfiguration, UserConfiguration,
};
use domain::welcome;
use persistence::{
    ConfigurationRecovery, LoadedConfiguration, PersistenceError, UserConfigurationStore,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Condvar, Mutex, RwLock,
};

#[cfg(target_os = "android")]
use std::sync::OnceLock;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_log::{RotationStrategy, Target, TargetKind, TimezoneStrategy};
use uuid::Uuid;

#[cfg(target_os = "android")]
static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

/// Latched as soon as a natural run decides to terminate the app. This closes
/// the tiny race where the run lease returns to Idle before the process exits.
#[cfg(target_os = "android")]
static EXIT_APP_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "android")]
pub fn android_app_handle() -> Option<&'static AppHandle> {
    APP_HANDLE.get()
}

#[cfg(not(target_os = "android"))]
fn android_app_handle() -> Option<&'static AppHandle> {
    None
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AppStateSnapshot {
    project: Option<Project>,
    configuration: UserConfiguration,
    project_path: Option<String>,
    welcome_revision: u64,
    /// Rides along with the snapshot so the About card reflects the project that
    /// was just loaded, without a second IPC round trip.
    versions: version::VersionInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    configuration_recovery: Option<ConfigurationRecovery>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct PreparationProgress {
    phase: String,
    copied_bytes: u64,
    total_archive_bytes: u64,
    extracted_entries: u32,
    total_entries: u32,
    current_file: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct PreparationState {
    revision: u64,
    status: String,
    stage: String,
    project_ready: bool,
    ui_ready: bool,
    engine_ready: bool,
    project_root: Option<String>,
    progress: Option<PreparationProgress>,
    error: Option<String>,
}

impl Default for PreparationState {
    fn default() -> Self {
        Self {
            revision: 0,
            status: "idle".to_string(),
            stage: "idle".to_string(),
            project_ready: false,
            ui_ready: false,
            engine_ready: false,
            project_root: None,
            progress: None,
            error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct WelcomeState {
    revision: u64,
    welcome: Vec<String>,
    welcome_fingerprint: Option<String>,
    welcome_pending: bool,
    welcome_errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct ProjectTextRead {
    path: String,
    text: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NativePreparationUpdate {
    status: String,
    stage: String,
    #[serde(default)]
    project_ready: bool,
    #[serde(default)]
    engine_ready: bool,
    #[serde(default)]
    project_root: Option<String>,
    #[serde(default)]
    progress: Option<PreparationProgress>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Default)]
struct PreparationStore {
    state: Mutex<PreparationState>,
    project_ready: Condvar,
}

static PREPARATION_STORE: std::sync::OnceLock<PreparationStore> = std::sync::OnceLock::new();

fn preparation_store() -> &'static PreparationStore {
    PREPARATION_STORE.get_or_init(PreparationStore::default)
}

fn preparation_state() -> PreparationState {
    preparation_store()
        .state
        .lock()
        .expect("preparation state lock poisoned")
        .clone()
}

fn set_preparation_stage(stage: &str) {
    let app = android_app_handle().cloned();
    let state = {
        let mut guard = preparation_store()
            .state
            .lock()
            .expect("preparation state lock poisoned");
        guard.revision += 1;
        guard.status = "running".to_string();
        guard.stage = stage.to_string();
        guard.progress = None;
        guard.error = None;
        guard.clone()
    };
    if let Some(app) = app {
        let _ = app.emit("preparation-state", state);
    }
}

fn mark_preparation_ui_ready() -> Result<(), String> {
    let app = android_app_handle().cloned();
    let state = {
        let mut guard = preparation_store()
            .state
            .lock()
            .expect("preparation state lock poisoned");
        apply_preparation_ui_ready(&mut guard)?;
        guard.clone()
    };
    if let Some(app) = app {
        let _ = app.emit("preparation-state", state);
    }
    Ok(())
}

fn apply_preparation_ui_ready(current: &mut PreparationState) -> Result<(), String> {
    if let Some(error) = current.error.clone() {
        if !current.project_ready {
            return Err(error);
        }
    }

    current.revision += 1;
    current.ui_ready = true;
    if current.error.is_some() {
        // A native failure after the project root became available must not
        // invalidate the project UI. Keep the engine failure for the run panel.
        current.status = "failed".to_string();
        current.engine_ready = false;
        return Ok(());
    }

    current.status = "running".to_string();
    current.stage = "uiReady".to_string();
    #[cfg(not(target_os = "android"))]
    {
        current.engine_ready = true;
    }
    if current.engine_ready {
        current.status = "ready".to_string();
        current.stage = "engineReady".to_string();
    }
    current.error = None;
    Ok(())
}

fn mark_preparation_failed(error: String) {
    let app = android_app_handle().cloned();
    let state = {
        let mut guard = preparation_store()
            .state
            .lock()
            .expect("preparation state lock poisoned");
        guard.revision += 1;
        guard.status = "failed".to_string();
        guard.stage = "failed".to_string();
        guard.project_ready = false;
        guard.engine_ready = false;
        guard.error = Some(error);
        guard.clone()
    };
    if let Some(app) = app {
        let _ = app.emit("preparation-state", state);
    }
}

#[cfg(target_os = "android")]
fn report_native_preparation(update: NativePreparationUpdate) {
    let app = android_app_handle().cloned();
    let state = {
        let mut guard = preparation_store()
            .state
            .lock()
            .expect("preparation state lock poisoned");
        apply_native_preparation(&mut guard, update);
        let state = guard.clone();
        preparation_store().project_ready.notify_all();
        state
    };
    if let Some(app) = app {
        let _ = app.emit("preparation-state", state);
    }
}

fn apply_native_preparation(current: &mut PreparationState, update: NativePreparationUpdate) {
    current.revision += 1;
    current.status = if update.engine_ready {
        "ready".to_string()
    } else {
        update.status
    };
    current.stage = update.stage;
    current.project_ready = update.project_ready;
    current.engine_ready = update.engine_ready;
    if let Some(project_root) = update.project_root {
        current.project_root = Some(project_root);
    }
    current.progress = update.progress;
    current.error = update.error;
}

fn reset_preparation_for_retry(current: &mut PreparationState) {
    current.revision += 1;
    current.status = "running".to_string();
    current.stage = "retrying".to_string();
    current.project_ready = false;
    current.ui_ready = false;
    current.engine_ready = false;
    current.project_root = None;
    current.progress = None;
    current.error = None;
}

#[cfg(target_os = "android")]
fn wait_for_native_project(timeout: std::time::Duration) -> Result<String, AppError> {
    let deadline = std::time::Instant::now() + timeout;
    let mut guard = preparation_store()
        .state
        .lock()
        .expect("preparation state lock poisoned");
    loop {
        if let Some(error) = guard.error.clone() {
            return Err(AppError::Message(error));
        }
        if guard.project_ready {
            return Ok(guard.project_root.clone().ok_or_else(|| {
                AppError::Message("The prepared project root is missing".to_string())
            })?);
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(AppError::Message(
                "App preparation timed out before the project was ready".to_string(),
            ));
        }
        let (updated, timeout_result) = preparation_store()
            .project_ready
            .wait_timeout(guard, deadline - now)
            .expect("preparation state lock poisoned");
        if timeout_result.timed_out() && !updated.project_ready {
            return Err(AppError::Message(
                "App preparation timed out before the project was ready".to_string(),
            ));
        }
        guard = updated;
    }
}

struct AppState {
    project: RwLock<Option<Project>>,
    configuration: RwLock<UserConfiguration>,
    persistence: Mutex<()>,
    project_path: RwLock<Option<PathBuf>>,
    store: RwLock<Option<UserConfigurationStore>>,
    maa: Arc<runtime::MaaSessions>,
    runs_dir: RwLock<Option<PathBuf>>,
    latest_log: RwLock<Option<Arc<run_log::RunLogger>>>,
    run_storage: tokio::sync::Mutex<()>,
    log_export: tokio::sync::Mutex<()>,
    preparation_task: Arc<tokio::sync::Mutex<()>>,
    welcome_revision: AtomicU64,
    schedule_store: RwLock<Option<Arc<schedule::ScheduleStore>>>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            project: RwLock::new(None),
            configuration: RwLock::new(UserConfiguration::default()),
            persistence: Mutex::new(()),
            project_path: RwLock::new(None),
            store: RwLock::new(None),
            maa: Arc::new(runtime::MaaSessions::default()),
            runs_dir: RwLock::new(None),
            latest_log: RwLock::new(None),
            run_storage: tokio::sync::Mutex::new(()),
            log_export: tokio::sync::Mutex::new(()),
            preparation_task: Arc::new(tokio::sync::Mutex::new(())),
            welcome_revision: AtomicU64::new(0),
            schedule_store: RwLock::new(None),
        }
    }
}

impl AppState {
    fn project(&self) -> Result<Project, AppError> {
        self.project
            .read()
            .expect("project lock poisoned")
            .clone()
            .ok_or(AppError::NoProject)
    }

    fn configuration(&self) -> Result<UserConfiguration, AppError> {
        Ok(self
            .configuration
            .read()
            .expect("configuration lock poisoned")
            .clone())
    }

    fn project_and_configuration(&self) -> Result<(Project, UserConfiguration), AppError> {
        let project = self.project.read().expect("project lock poisoned");
        let configuration = self
            .configuration
            .read()
            .expect("configuration lock poisoned");
        project
            .as_ref()
            .map(|project| (project.clone(), configuration.clone()))
            .ok_or(AppError::NoProject)
    }

    fn set_project(&self, path: Option<PathBuf>, project: Project) {
        *self.project.write().expect("project lock poisoned") = Some(project);
        *self
            .project_path
            .write()
            .expect("project path lock poisoned") = path;
    }

    fn current_welcome_revision(&self) -> u64 {
        self.welcome_revision.load(Ordering::SeqCst)
    }

    fn apply_welcome_state(&self, revision: u64, state: WelcomeState) -> bool {
        if self.current_welcome_revision() != revision {
            return false;
        }
        let mut project = self.project.write().expect("project lock poisoned");
        let Some(project) = project.as_mut() else {
            return false;
        };
        project.metadata.welcome = state.welcome;
        project.metadata.welcome_fingerprint = state.welcome_fingerprint;
        project.metadata.welcome_pending = state.welcome_pending;
        project.metadata.welcome_errors = state.welcome_errors;
        true
    }

    fn runs_dir(&self) -> Result<PathBuf, AppError> {
        self.runs_dir
            .read()
            .expect("runs directory lock poisoned")
            .clone()
            .ok_or_else(|| AppError::Message("Run storage is not initialized".to_string()))
    }

    fn set_runs_dir(&self, path: PathBuf) {
        *self.runs_dir.write().expect("runs directory lock poisoned") = Some(path);
    }

    fn schedule_store(&self) -> Result<Arc<schedule::ScheduleStore>, AppError> {
        self.schedule_store
            .read()
            .expect("schedule store lock poisoned")
            .as_ref()
            .ok_or_else(|| AppError::Message("Schedule storage is not initialized".to_string()))
            .cloned()
    }

    fn set_schedule_data_dir(&self, path: PathBuf) {
        *self
            .schedule_store
            .write()
            .expect("schedule store lock poisoned") =
            Some(Arc::new(schedule::ScheduleStore::new(path)));
    }

    fn set_latest_log(&self, logger: Arc<run_log::RunLogger>) {
        *self
            .latest_log
            .write()
            .expect("latest run log lock poisoned") = Some(logger);
    }

    fn clear_latest_log(&self) {
        *self
            .latest_log
            .write()
            .expect("latest run log lock poisoned") = None;
    }

    fn latest_log(&self) -> Result<Arc<run_log::RunLogger>, AppError> {
        self.latest_log
            .read()
            .expect("latest run log lock poisoned")
            .clone()
            .ok_or_else(|| AppError::Message("No run has been started in this session".to_string()))
    }

    fn set_configuration(&self, configuration: UserConfiguration) -> Result<(), PersistenceError> {
        // Keep the guard across publication so two overlapping saves cannot
        // finish in one order and publish their snapshots in the other order.
        let _persistence = self.persistence.lock().expect("persistence lock poisoned");
        self.persist_configuration_locked(&configuration)?;
        *self
            .configuration
            .write()
            .expect("configuration lock poisoned") = configuration;
        Ok(())
    }

    fn persist_configuration_locked(
        &self,
        configuration: &UserConfiguration,
    ) -> Result<(), PersistenceError> {
        let store_path = self
            .store
            .read()
            .expect("store lock poisoned")
            .as_ref()
            .map(|store| store.path().to_path_buf());
        let Some(store_path) = store_path else {
            return Ok(());
        };
        let project = self
            .project
            .read()
            .expect("project lock poisoned")
            .clone()
            .ok_or_else(|| {
                PersistenceError::Secret(crate::secrets::SecretError::BridgeUnavailable)
            })?;
        UserConfigurationStore::new(store_path).save(&project, configuration)
    }

    fn install(
        &self,
        config_path: PathBuf,
        project_path: Option<PathBuf>,
        project: Project,
        mut configuration: UserConfiguration,
    ) -> Result<UserConfiguration, AppError> {
        let _welcome_revision = self.welcome_revision.fetch_add(1, Ordering::SeqCst);
        normalize_configuration(&project, &mut configuration);
        let _persistence = self.persistence.lock().expect("persistence lock poisoned");
        *self.store.write().expect("store lock poisoned") =
            Some(UserConfigurationStore::new(config_path));
        self.set_project(project_path, project);
        self.persist_configuration_locked(&configuration)?;
        *self
            .configuration
            .write()
            .expect("configuration lock poisoned") = configuration.clone();
        let project = self.project().expect("the project was just installed");
        configure_telemetry(&project, &configuration);
        log_loaded_project(&project, &configuration);
        Ok(configuration)
    }

    /// Replaces the whole user data set with backup validation already done.
    /// The persistence lock covers both stores so an ordinary save cannot
    /// interleave between writing the imported configuration and schedules.
    fn replace_configuration_and_schedules(
        &self,
        configuration: UserConfiguration,
        schedule_rules: Vec<crate::schedule::ScheduleRule>,
    ) -> Result<(), AppError> {
        let _persistence = self.persistence.lock().expect("persistence lock poisoned");
        let original = self.configuration()?;
        let configuration =
            configuration_backup::remove_password_values(&self.project()?, configuration);
        self.persist_configuration_locked(&configuration)?;

        let replacement = self
            .schedule_store()
            .and_then(|store| store.replace_rules(schedule_rules).map_err(AppError::from));
        if let Err(error) = replacement {
            self.persist_configuration_locked(&original).map_err(|rollback| {
                AppError::Message(format!(
                    "the schedule import failed ({error}); restoring the previous configuration also failed: {rollback}"
                ))
            })?;
            *self
                .configuration
                .write()
                .expect("configuration lock poisoned") = original;
            return Err(error);
        }

        *self
            .configuration
            .write()
            .expect("configuration lock poisoned") = configuration;
        Ok(())
    }
}

/// Applies the project's telemetry declaration and the user's consent whenever a
/// project is installed or a configuration is saved.
fn configure_telemetry(project: &Project, configuration: &UserConfiguration) {
    telemetry::configure(
        project.metadata.telemetry.as_ref(),
        configuration.telemetry_enabled,
    );
    telemetry::tag_project(Some(&project.name), project.version.as_deref());
}

/// Names the loaded Project Interface, its version, and the resource this run will
/// use. Logged from `install`, the one funnel both `bootstrap` and `load_project`
/// pass through, so every project load appears exactly once.
fn log_loaded_project(project: &Project, configuration: &UserConfiguration) {
    log::info!(
        "{}",
        version::project_line(
            &project.name,
            project.version.as_deref(),
            project.interface_version,
            configuration.active_resource.as_deref(),
        )
    );
}

fn normalize_configuration(project: &Project, configuration: &mut UserConfiguration) {
    let first_install = !configuration.initialized;
    configuration
        .pretask_values
        .retain(|name, _| project.pretasks.iter().any(|task| &task.name == name));
    for task in &project.pretasks {
        let configured = configuration
            .pretask_values
            .entry(task.name.clone())
            .or_default();
        let declared = domain::pretask::declared_options(project, &task.options);
        configured
            .option_values
            .retain(|name, _| declared.contains(name));
    }

    let controller_name = project.controllers.first().map(|item| item.name.as_str());
    let compatible_resources: Vec<&crate::domain::types::ResourceDefinition> = project
        .resources
        .iter()
        .filter(|resource| controller_name.is_none_or(|name| resource.supports_controller(name)))
        .collect();
    if !compatible_resources
        .iter()
        .any(|resource| Some(&resource.name) == configuration.active_resource.as_ref())
    {
        configuration.active_resource = compatible_resources.first().map(|item| item.name.clone());
    }

    if configuration.active_run_configuration_id.is_none()
        || !configuration
            .run_configurations
            .iter()
            .any(|run| Some(&run.id) == configuration.active_run_configuration_id.as_ref())
    {
        let default_run = default_run_configuration(project, "Default");
        configuration.active_run_configuration_id = Some(default_run.id.clone());
        configuration.run_configurations.insert(0, default_run);
    }

    if !first_install {
        add_new_tasks_in_configured_groups(project, configuration);
    }
    configuration.task_groups = project
        .tasks
        .iter()
        .map(|task| (task.name.clone(), task.groups.clone()))
        .collect();
    configuration.background_image =
        background_image::normalize_reference(configuration.background_image.take());
    configuration.initialized = true;
    // Telemetry ships opted-in for the first install (Project Interface v2.9
    // recommends default-on, revocable); persisted choices always win afterwards.
    if first_install {
        configuration.telemetry_enabled = true;
    }
}

fn default_run_configuration(project: &Project, name: &str) -> RunConfiguration {
    RunConfiguration {
        id: Uuid::new_v4().to_string(),
        name: name.to_string(),
        tasks: project
            .tasks
            .iter()
            .map(|task| ConfiguredTask {
                instance_id: format!("{}:{}", task.name, Uuid::new_v4()),
                task_name: task.name.clone(),
                enabled: task.default_check,
                option_values: BTreeMap::new(),
                custom_label: None,
            })
            .collect(),
    }
}

/// Adds tasks introduced by a resource update when they share an interface
/// group with a task the user already configured in that run. Grouping is a
/// display hint, so this is intentionally narrower than adopting every new
/// task: the user's per-run queue still decides which groups participate.
fn add_new_tasks_in_configured_groups(project: &Project, configuration: &mut UserConfiguration) {
    let previous_groups = configuration.task_groups.clone();
    let had_snapshot = !previous_groups.is_empty();
    let current_groups: BTreeMap<&str, &[String]> = project
        .tasks
        .iter()
        .map(|task| (task.name.as_str(), task.groups.as_slice()))
        .collect();
    let Some(controller) = project.controllers.first().map(|item| item.name.as_str()) else {
        return;
    };
    let Some(resource) = project
        .resources
        .iter()
        .find(|item| Some(&item.name) == configuration.active_resource.as_ref())
        .or_else(|| project.resources.first())
        .map(|item| item.name.as_str())
    else {
        return;
    };

    for run in &mut configuration.run_configurations {
        let configured_groups: Vec<&[String]> = run
            .tasks
            .iter()
            .map(|configured| {
                current_groups
                    .get(configured.task_name.as_str())
                    .copied()
                    .unwrap_or_else(|| {
                        previous_groups
                            .get(&configured.task_name)
                            .map(Vec::as_slice)
                            .unwrap_or_default()
                    })
            })
            .collect();
        let configured_names: BTreeSet<&str> = run
            .tasks
            .iter()
            .map(|configured| configured.task_name.as_str())
            .collect();

        let mut inserts: BTreeMap<usize, Vec<ConfiguredTask>> = BTreeMap::new();
        for task in &project.tasks {
            // Before the first snapshot exists, any same-group task absent from
            // this run is a candidate. This gives existing users the same
            // upgrade behavior without waiting for the next resource update.
            let is_new = if had_snapshot {
                !configuration.task_groups.contains_key(task.name.as_str())
            } else {
                !configured_names.contains(task.name.as_str())
            };
            let Some(anchor) = configured_groups
                .iter()
                .position(|groups| intersects(groups, &task.groups))
            else {
                continue;
            };
            if !is_new || task_unavailable_reason(task, controller, resource).is_some() {
                continue;
            }

            let group_was_enabled = run
                .tasks
                .iter()
                .zip(&configured_groups)
                .any(|(configured, groups)| configured.enabled && intersects(groups, &task.groups));
            // Keep an existing task ahead of newcomers, but let a replacement
            // inherit the queue position of the missing task it replaces.
            let anchor_exists = current_groups.contains_key(run.tasks[anchor].task_name.as_str());
            inserts
                .entry(if anchor_exists { anchor + 1 } else { anchor })
                .or_default()
                .push(ConfiguredTask {
                    instance_id: format!("{}:{}", task.name, Uuid::new_v4()),
                    task_name: task.name.clone(),
                    enabled: task.default_check && group_was_enabled,
                    option_values: BTreeMap::new(),
                    custom_label: None,
                });
        }

        if inserts.is_empty() {
            continue;
        }
        let mut next_tasks = Vec::with_capacity(run.tasks.len() + inserts.len());
        for (index, configured) in run.tasks.drain(..).enumerate() {
            next_tasks.extend(inserts.remove(&index).unwrap_or_default());
            next_tasks.push(configured);
        }
        next_tasks.extend(inserts.into_values().flatten());
        run.tasks = next_tasks;
    }
}

fn intersects(left: &[String], right: &[String]) -> bool {
    left.iter().any(|item| right.contains(item))
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum PrivilegedBackend {
    Shizuku,
    Root,
}

impl PrivilegedBackend {
    fn as_str(self) -> &'static str {
        match self {
            Self::Shizuku => "shizuku",
            Self::Root => "root",
        }
    }

    fn parse(value: &str) -> Self {
        if value == "root" {
            Self::Root
        } else {
            Self::Shizuku
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum PrivilegedStatus {
    Starting {
        message: String,
        setup_required: Vec<String>,
        backend: PrivilegedBackend,
    },
    Connected {
        message: String,
        backend: PrivilegedBackend,
    },
    PermissionRequired {
        message: String,
        setup_required: Vec<String>,
        backend: PrivilegedBackend,
    },
    NotInstalled {
        message: String,
        setup_required: Vec<String>,
        backend: PrivilegedBackend,
    },
    Disconnected {
        message: String,
        setup_required: Vec<String>,
        backend: PrivilegedBackend,
    },
    Error {
        message: String,
        setup_required: Vec<String>,
        backend: PrivilegedBackend,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StartRunStatus {
    execution_id: String,
    message: String,
    task_count: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
enum TaskRunSelectionMode {
    Current,
    CurrentAndFollowing,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskRunSelection {
    run_configuration_id: String,
    instance_id: String,
    mode: TaskRunSelectionMode,
}

/// Chooses the tasks for one run without changing the persisted configuration.
/// A selected anchor must itself be runnable; later tasks still honor their
/// enabled flags and resource availability.
fn startup_tasks(
    tasks: &[crate::domain::types::ResolvedTask],
    selection: Option<&TaskRunSelection>,
) -> Result<Vec<crate::domain::types::ResolvedTask>, AppError> {
    let Some(selection) = selection else {
        return Ok(tasks
            .iter()
            .filter(|task| task.enabled && task.unavailable_reason.is_none())
            .cloned()
            .collect());
    };

    let anchor_index = tasks
        .iter()
        .position(|task| {
            task.configured
                .as_ref()
                .is_some_and(|configured| configured.instance_id == selection.instance_id)
        })
        .ok_or_else(|| {
            AppError::Message(
                "The selected task is no longer in the active run configuration".to_string(),
            )
        })?;
    let anchor = &tasks[anchor_index];
    if !anchor.enabled || anchor.unavailable_reason.is_some() {
        return Err(AppError::Message(
            "The selected task is not available for this run".to_string(),
        ));
    }

    let end = match selection.mode {
        TaskRunSelectionMode::Current => anchor_index + 1,
        TaskRunSelectionMode::CurrentAndFollowing => tasks.len(),
    };
    Ok(tasks
        .iter()
        .enumerate()
        .filter(|(index, task)| {
            *index >= anchor_index
                && *index < end
                && task.enabled
                && task.unavailable_reason.is_none()
        })
        .map(|(_, task)| task.clone())
        .collect())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ManualScreenshot {
    execution_id: String,
    path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ClearedDiagnostics {
    deleted_run_count: usize,
    runs_dir: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct VirtualDisplayStatus {
    active: bool,
    display_id: i32,
    width: i32,
    height: i32,
    frame_count: i64,
    capabilities: Option<VirtualDisplayCapabilities>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct VirtualDisplayCapabilities {
    flag_tier: i32,
    requested_flags: i32,
    effective_flags: i32,
    display_group_id: i32,
    compatibility_mode: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct VirtualDisplayStream {
    url: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct VirtualDisplayTouchResult {
    accepted: bool,
    code: i32,
    message: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VirtualDisplayTouchMarker {
    id: i32,
    x: i32,
    y: i32,
    action: i32,
    contact: i32,
}

/// Physical-pixel insets the web layer must keep clear of. `None` lets the
/// frontend fall back to its CSS `env()` defaults (desktop, or no activity).
#[tauri::command]
fn window_insets() -> Option<runtime::WindowInsets> {
    runtime::window_insets()
}

#[tauri::command]
fn display_hazards() -> runtime::DisplayHazards {
    runtime::display_hazards().unwrap_or_default()
}

#[tauri::command]
async fn enable_adb_input() -> Result<bool, AppError> {
    #[cfg(target_os = "android")]
    {
        tokio::task::spawn_blocking(|| call_runtime_bridge_boolean("enableAdbInput"))
            .await
            .map_err(|error| AppError::Message(error.to_string()))?
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(false)
    }
}

#[tauri::command]
fn open_developer_settings() -> Result<bool, AppError> {
    #[cfg(target_os = "android")]
    {
        call_runtime_bridge_boolean("openDeveloperSettings")
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(false)
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn should_warn_smart_resolution(
    foreground_mode: bool,
    hazards: Option<&runtime::DisplayHazards>,
) -> bool {
    !foreground_mode && hazards.is_some_and(|hazards| hazards.smart_resolution)
}

/// Whether Android lets the app draw over other apps. The foreground floating
/// panel is only useful with it, so the settings screen reports it.
#[tauri::command]
fn overlay_permission_status() -> bool {
    #[cfg(target_os = "android")]
    {
        call_runtime_bridge_boolean("hasOverlayPermission").unwrap_or(false)
    }
    #[cfg(not(target_os = "android"))]
    {
        false
    }
}

/// Opens the system "display over other apps" screen for this app.
#[tauri::command]
fn request_overlay_permission() -> Result<(), AppError> {
    #[cfg(target_os = "android")]
    {
        call_runtime_bridge_boolean("requestOverlayPermission").map(|_| ())
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(())
    }
}

#[tauri::command]
async fn bootstrap(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<AppStateSnapshot, AppError> {
    prepare_app(app, state).await
}

#[tauri::command]
async fn prepare_app(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<AppStateSnapshot, AppError> {
    let prepare_started = std::time::Instant::now();
    log_startup_stage("prepare_app_start", prepare_started);
    let _preparation_guard = state.preparation_task.lock().await;
    let current = preparation_state();
    if current.ui_ready && state.project().is_ok() {
        log_startup_stage("prepare_app_cached", prepare_started);
        return Ok(current_snapshot(&state));
    }

    #[cfg(target_os = "android")]
    let bundled_root = {
        if let Some(error) = preparation_state().error {
            let error = AppError::Message(error);
            return Err(error);
        }
        set_preparation_stage("waitingForNativePreparation");
        let native_wait_started = std::time::Instant::now();
        let root = tauri::async_runtime::spawn_blocking(|| {
            wait_for_native_project(std::time::Duration::from_secs(120))
        })
        .await
        .map_err(|error| AppError::Message(error.to_string()))??;
        log_startup_stage("native_project_wait", native_wait_started);
        set_preparation_stage("loadingProject");
        Some(PathBuf::from(root))
    };

    #[cfg(not(target_os = "android"))]
    let bundled_root = {
        set_preparation_stage("loadingProject");
        Option::<PathBuf>::None
    };

    let project_root = bundled_root.as_deref().and_then(std::path::Path::to_str);

    let backend_parse_started = std::time::Instant::now();
    let result = bootstrap_snapshot(&app, &state, project_root).await;
    log_startup_stage("backend_parse", backend_parse_started);
    match result {
        Ok(snapshot) => {
            mark_preparation_ui_ready().map_err(AppError::Message)?;
            log_startup_stage("prepare_app_return", prepare_started);
            Ok(snapshot)
        }
        Err(error) => {
            mark_preparation_failed(error.to_string());
            log_startup_stage("prepare_app_return", prepare_started);
            Err(error)
        }
    }
}

fn log_startup_stage(stage: &str, started_at: std::time::Instant) {
    log::info!(
        "startup stage={stage} elapsed_ms={}",
        started_at.elapsed().as_millis()
    );
}

#[tauri::command]
fn get_preparation_status() -> Result<PreparationState, AppError> {
    Ok(preparation_state())
}

#[tauri::command]
async fn retry_preparation() -> Result<PreparationState, AppError> {
    let app = android_app_handle().cloned();
    let state = {
        let mut guard = preparation_store()
            .state
            .lock()
            .expect("preparation state lock poisoned");
        reset_preparation_for_retry(&mut guard);
        guard.clone()
    };
    if let Some(app) = app {
        let _ = app.emit("preparation-state", state.clone());
    }

    #[cfg(target_os = "android")]
    {
        let result = match crate::diagnostics::bridge_string("retryPreparation") {
            Ok(result) => result,
            Err(error) => {
                let message = error.to_string();
                mark_preparation_failed(message.clone());
                return Err(AppError::Message(message));
            }
        };
        if result != "started" {
            let message = format!("App preparation retry was not started: {result}");
            mark_preparation_failed(message.clone());
            return Err(AppError::Message(message));
        }
    }

    Ok(state)
}

async fn bootstrap_snapshot(
    app: &AppHandle,
    state: &AppState,
    bundled_root: Option<&str>,
) -> Result<AppStateSnapshot, AppError> {
    let config_path = app
        .path()
        .app_data_dir()
        .map_err(|error| AppError::Path(error.to_string()))?
        .join("configuration.json");
    let mut project = match bundled_root {
        Some(root) => {
            ProjectLoader::default().load(PathBuf::from(root).join("interface.json"), "zh_cn")?
        }
        None => {
            let fixture =
                serde_json::from_str(include_str!("../fixtures/pi/minimal/interface.json"))
                    .map_err(AppError::ProjectLoad)?;
            let translations = serde_json::from_str::<BTreeMap<String, String>>(include_str!(
                "../fixtures/pi/minimal/locale/zh_cn.json"
            ))?;
            ProjectLoader::default().load_embedded(fixture, translations, "zh_cn")?
        }
    };
    welcome::defer_remote_announcements(&mut project.metadata);
    #[cfg(target_os = "android")]
    runtime::validate_ocr_models(&project.root, &project.resources, &project.controllers)?;
    let loaded = UserConfigurationStore::new(config_path.clone()).load(&project)?;
    let LoadedConfiguration {
        configuration: stored,
        recovery,
    } = loaded;
    let configuration = state.install(config_path, None, project, stored)?;
    let welcome_revision = state.current_welcome_revision();
    spawn_welcome_resolution(app.clone(), welcome_revision);
    runtime::apply_debug_mode(configuration.debug_mode);
    let environment = version::environment();
    Ok(AppStateSnapshot {
        versions: version::VersionInfo::new(environment),
        project: state.project().ok(),
        configuration,
        project_path: bundled_root.map(str::to_string),
        welcome_revision,
        configuration_recovery: recovery,
    })
}

fn spawn_welcome_resolution(app: AppHandle, revision: u64) {
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let Some(mut project) = state.project().ok() else {
            return;
        };
        if !project.metadata.welcome_pending {
            return;
        }

        welcome::resolve_project(&mut project).await;
        let payload = WelcomeState {
            revision,
            welcome: project.metadata.welcome.clone(),
            welcome_fingerprint: project.metadata.welcome_fingerprint.clone(),
            welcome_pending: project.metadata.welcome_pending,
            welcome_errors: project.metadata.welcome_errors.clone(),
        };
        if state.apply_welcome_state(revision, payload.clone()) {
            let _ = app.emit("welcome-state", payload);
        }
    });
}

fn current_snapshot(state: &AppState) -> AppStateSnapshot {
    AppStateSnapshot {
        versions: version::VersionInfo::new(version::environment()),
        project: state.project().ok(),
        configuration: state.configuration().unwrap_or_default(),
        project_path: state
            .project_path
            .read()
            .expect("project path lock poisoned")
            .as_deref()
            .map(|path| path.to_string_lossy().into_owned()),
        welcome_revision: state.current_welcome_revision(),
        configuration_recovery: None,
    }
}

#[tauri::command]
fn read_project_image(
    state: State<'_, AppState>,
    path: String,
) -> Result<tauri::ipc::Response, AppError> {
    let project = state.project()?;
    let asset = project_asset_path(Path::new(&project.root), &path)?;
    if std::fs::metadata(&asset)?.len() > MAX_PROJECT_IMAGE_BYTES as u64 {
        return Err(AppError::Message(
            "The Project Interface image exceeds the size limit".to_string(),
        ));
    }

    let bytes = std::fs::read(asset)?;
    Ok(tauri::ipc::Response::new(bytes))
}

const MAX_PROJECT_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_PROJECT_TEXT_BYTES: usize = 8 * 1024 * 1024;

fn project_asset_path(root: &Path, relative: &str) -> Result<PathBuf, AppError> {
    if image_mime(relative).is_none() {
        return Err(AppError::Message(
            "Only image assets can be loaded from the Project Interface".to_string(),
        ));
    }

    let relative_path = Path::new(relative);
    if relative_path.is_absolute()
        || relative_path
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(AppError::Message(
            "Project Interface assets must use a safe relative path".to_string(),
        ));
    }

    let root = root.canonicalize()?;
    let asset = root.join(relative_path).canonicalize()?;
    if !asset.starts_with(&root) {
        return Err(AppError::Message(
            "Project Interface assets must stay inside the project".to_string(),
        ));
    }
    Ok(asset)
}

fn image_mime(path: &str) -> Option<&'static str> {
    let extension = path.rsplit_once('.')?.1.to_ascii_lowercase();
    match extension.as_str() {
        "avif" => Some("image/avif"),
        "bmp" => Some("image/bmp"),
        "gif" => Some("image/gif"),
        "ico" => Some("image/x-icon"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

#[tauri::command]
fn read_project_text(state: State<'_, AppState>, path: String) -> Result<String, AppError> {
    let project = state.project()?;
    read_scoped_project_text(Path::new(&project.root), &path)
}

#[tauri::command]
fn read_project_texts(
    state: State<'_, AppState>,
    paths: Vec<String>,
) -> Result<Vec<ProjectTextRead>, AppError> {
    let project = state.project()?;
    Ok(read_scoped_project_texts(Path::new(&project.root), &paths))
}

fn read_scoped_project_text(root: &Path, relative: &str) -> Result<String, AppError> {
    let text_path = project_text_path(root, relative)?;
    if std::fs::metadata(&text_path)?.len() > MAX_PROJECT_TEXT_BYTES as u64 {
        return Err(AppError::Message(
            "The Project Interface text file exceeds the size limit".to_string(),
        ));
    }

    let bytes = std::fs::read(&text_path)?;
    String::from_utf8(bytes)
        .map_err(|_| AppError::Message("Project Interface text files must be UTF-8".to_string()))
}

fn read_scoped_project_texts(root: &Path, paths: &[String]) -> Vec<ProjectTextRead> {
    paths
        .iter()
        .map(|path| match read_scoped_project_text(root, path) {
            Ok(text) => ProjectTextRead {
                path: path.clone(),
                text: Some(text),
                error: None,
            },
            Err(error) => ProjectTextRead {
                path: path.clone(),
                text: None,
                error: Some(error.to_string()),
            },
        })
        .collect()
}

fn project_text_path(root: &Path, relative: &str) -> Result<PathBuf, AppError> {
    if relative.is_empty() {
        return Err(AppError::Message(
            "Project Interface text paths cannot be empty".to_string(),
        ));
    }

    let relative_path = Path::new(relative);
    let mut depth = 0usize;
    let mut safe_components = true;
    for component in relative_path.components() {
        match component {
            std::path::Component::Normal(_) => depth += 1,
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if depth == 0 {
                    safe_components = false;
                } else {
                    depth -= 1;
                }
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                safe_components = false;
            }
        }
    }
    if !safe_components {
        return Err(AppError::Message(
            "Project Interface text paths must use a safe relative path".to_string(),
        ));
    }

    let root = root.canonicalize()?;
    let text_path = root.join(relative_path).canonicalize()?;
    if !text_path.starts_with(&root) {
        return Err(AppError::Message(
            "Project Interface text paths must stay inside the project".to_string(),
        ));
    }
    Ok(text_path)
}

#[tauri::command]
async fn load_project(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    language: Option<String>,
) -> Result<AppStateSnapshot, AppError> {
    let _preparation_guard = state.preparation_task.lock().await;
    let preferred_language = language.unwrap_or_else(|| "zh_cn".to_string());
    let mut project = ProjectLoader::default().load(&path, &preferred_language)?;
    welcome::defer_remote_announcements(&mut project.metadata);
    let stored = state.configuration()?;
    let config_path = state
        .store
        .read()
        .expect("store lock poisoned")
        .as_ref()
        .map(|store| store.path().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("configuration.json"));
    let configuration = state.install(
        config_path,
        Some(PathBuf::from(path.clone())),
        project,
        stored,
    )?;
    let welcome_revision = state.current_welcome_revision();
    spawn_welcome_resolution(app, welcome_revision);
    let environment = version::environment();
    Ok(AppStateSnapshot {
        versions: version::VersionInfo::new(environment),
        project: state.project().ok(),
        configuration,
        project_path: Some(path),
        welcome_revision,
        configuration_recovery: None,
    })
}

#[tauri::command]
fn save_configuration(
    state: State<'_, AppState>,
    configuration: UserConfiguration,
) -> Result<UserConfiguration, AppError> {
    let project = state.project()?;
    let mut configuration = configuration;
    normalize_configuration(&project, &mut configuration);
    state.set_configuration(configuration.clone())?;
    #[cfg(target_os = "android")]
    let _ = set_virtual_display_touch_markers(configuration.show_virtual_display_touches);
    run_progress::set_run_overlay_foreground(
        configuration.foreground_mode && configuration.foreground_overlay,
    );
    configure_telemetry(&project, &configuration);
    runtime::apply_debug_mode(configuration.debug_mode);
    Ok(configuration)
}

#[tauri::command]
fn apply_preset(
    state: State<'_, AppState>,
    preset_name: String,
) -> Result<UserConfiguration, AppError> {
    let project = state.project()?;
    let mut configuration = state.configuration()?;
    let preset = project
        .presets
        .iter()
        .find(|preset| preset.name == preset_name)
        .cloned()
        .ok_or_else(|| AppError::Message(format!("Unknown preset: {preset_name}")))?;
    let active_run = configuration
        .active_run_configuration_id
        .clone()
        .ok_or_else(|| AppError::Message("No active run configuration".to_string()))?;
    let run = configuration
        .run_configurations
        .iter_mut()
        .find(|run| run.id == active_run)
        .ok_or_else(|| AppError::Message("Active run configuration disappeared".to_string()))?;
    let existing_tasks = run.tasks.clone();
    run.tasks = configuration_tasks_from_preset(&project, &preset, &existing_tasks);
    for task in &mut run.tasks {
        domain::preset::remove_password_values(&project.options, &mut task.option_values);
    }
    domain::preset::apply_pretasks(&project, &preset, &mut configuration);
    state.set_configuration(configuration.clone())?;
    Ok(configuration)
}

/// Rebuilds one run configuration from a preset.
///
/// MXU semantics: the preset's `task` array is the run order the profile author
/// intended ("start the game, then …"), so it becomes the configuration order.
/// Tasks the preset never mentions keep their place afterwards, and existing
/// instance ids are reused so per-task UI state survives applying a preset.
fn configuration_tasks_from_preset(
    project: &Project,
    preset: &ConfigurationTemplate,
    existing: &[ConfiguredTask],
) -> Vec<ConfiguredTask> {
    let instance_id = |task_name: &str| {
        existing
            .iter()
            .find(|item| item.task_name == task_name)
            .map(|item| item.instance_id.clone())
            .unwrap_or_else(|| format!("{task_name}:{}", Uuid::new_v4()))
    };

    let mut tasks: Vec<ConfiguredTask> = preset
        .tasks
        .iter()
        .filter_map(|item| {
            let task = project
                .tasks
                .iter()
                .find(|task| task.name == item.task_name)?;
            Some(ConfiguredTask {
                instance_id: instance_id(&task.name),
                task_name: task.name.clone(),
                enabled: item.enabled,
                option_values: item.option.clone(),
                custom_label: (item.label != task.name).then(|| item.label.clone()),
            })
        })
        .collect();
    for task in &project.tasks {
        if tasks.iter().any(|item| item.task_name == task.name) {
            continue;
        }
        tasks.push(ConfiguredTask {
            instance_id: instance_id(&task.name),
            task_name: task.name.clone(),
            enabled: task.default_check,
            option_values: BTreeMap::new(),
            custom_label: None,
        });
    }
    tasks
}

#[tauri::command]
fn reset_task_parameters(state: State<'_, AppState>) -> Result<UserConfiguration, AppError> {
    let mut configuration = state.configuration()?;
    let active_run = configuration
        .active_run_configuration_id
        .clone()
        .ok_or_else(|| AppError::Message("No active run configuration".to_string()))?;
    let run = configuration
        .run_configurations
        .iter_mut()
        .find(|run| run.id == active_run)
        .ok_or_else(|| AppError::Message("Active run configuration disappeared".to_string()))?;
    for task in &mut run.tasks {
        task.option_values.clear();
    }
    state.set_configuration(configuration.clone())?;
    Ok(configuration)
}

#[tauri::command]
fn resolve_current(state: State<'_, AppState>) -> Result<serde_json::Value, AppError> {
    let project = state.project()?;
    let configuration = state.configuration()?;
    serde_json::to_value(resolve_run(&project, &configuration)?)
        .map_err(|error| AppError::Message(error.to_string()))
}

#[tauri::command]
fn privileged_status() -> Result<PrivilegedStatus, AppError> {
    let (state, message) = runtime::control_state();
    let backend = PrivilegedBackend::parse(runtime::privileged_backend());
    match state {
        3 => Ok(PrivilegedStatus::Connected {
            message: "The privileged control unit is connected".to_string(),
            backend,
        }),
        2 => Ok(PrivilegedStatus::PermissionRequired {
            message,
            setup_required: privileged_setup_steps(backend, 2),
            backend,
        }),
        1 => Ok(PrivilegedStatus::NotInstalled {
            message,
            setup_required: privileged_setup_steps(backend, 1),
            backend,
        }),
        4 => Ok(PrivilegedStatus::Disconnected {
            message,
            setup_required: privileged_setup_steps(backend, 4),
            backend,
        }),
        5 => Ok(PrivilegedStatus::Error {
            message,
            setup_required: privileged_setup_steps(backend, 5),
            backend,
        }),
        _ => Ok(PrivilegedStatus::Starting {
            message,
            setup_required: privileged_setup_steps(backend, 0),
            backend,
        }),
    }
}

fn privileged_setup_steps(backend: PrivilegedBackend, state: i64) -> Vec<String> {
    if backend == PrivilegedBackend::Root {
        return vec![match state {
            0 => "Wait for the root control unit to connect".to_string(),
            4 => "Request root access again".to_string(),
            5 => "Check the root prompt and the Android service logs".to_string(),
            _ => "Grant root access in the su prompt".to_string(),
        }];
    }
    vec![match state {
        0 => "Wait for the control unit to connect".to_string(),
        1 => "Install or start Shizuku".to_string(),
        4 => "Restart Shizuku and reopen MaaTauriAndroid".to_string(),
        5 => "Check Shizuku and the Android service logs".to_string(),
        _ => "Grant MaaTauriAndroid access in Shizuku".to_string(),
    }]
}

#[tauri::command]
fn get_privileged_backend() -> Result<PrivilegedBackend, AppError> {
    Ok(PrivilegedBackend::parse(runtime::privileged_backend()))
}

#[tauri::command]
fn get_enabled_privileged_backends() -> Result<Vec<PrivilegedBackend>, AppError> {
    #[cfg(target_os = "android")]
    {
        let json = call_runtime_bridge_optional_string("getEnabledPrivilegedBackends")?
            .ok_or_else(|| {
                AppError::Message("The enabled privileged backends are unavailable".into())
            })?;
        let backends: Vec<PrivilegedBackend> =
            serde_json::from_str(&json).map_err(|error| AppError::Message(error.to_string()))?;
        if backends.is_empty() {
            return Err(AppError::Message("No privileged backend is enabled".into()));
        }
        Ok(backends)
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(vec![PrivilegedBackend::Shizuku, PrivilegedBackend::Root])
    }
}

#[tauri::command]
fn set_privileged_backend(backend: PrivilegedBackend) -> Result<(), AppError> {
    #[cfg(target_os = "android")]
    {
        if !get_enabled_privileged_backends()?.contains(&backend) {
            return Err(AppError::Message(format!(
                "The {} backend is disabled in this APK",
                backend.as_str()
            )));
        }
        if call_runtime_bridge_string_with_string("switchPrivilegedBackend", backend.as_str())? {
            runtime::set_privileged_backend(backend.as_str());
            Ok(())
        } else {
            Err(AppError::Message(match backend {
                PrivilegedBackend::Root => "Root access was denied or timed out".to_string(),
                PrivilegedBackend::Shizuku => {
                    "The Shizuku control unit could not be connected".to_string()
                }
            }))
        }
    }

    #[cfg(not(target_os = "android"))]
    {
        Err(AppError::Message(
            "The privileged backend can only be switched on Android".to_string(),
        ))
    }
}

#[tauri::command]
fn request_privileged_access() -> Result<(), AppError> {
    #[cfg(target_os = "android")]
    {
        if call_runtime_bridge_boolean("requestPrivilegedAccess")? {
            Ok(())
        } else {
            let backend = PrivilegedBackend::parse(runtime::privileged_backend());
            Err(AppError::Message(match backend {
                PrivilegedBackend::Root => "Root access was denied or timed out".to_string(),
                PrivilegedBackend::Shizuku => {
                    "The Shizuku permission request failed, was denied, or timed out".to_string()
                }
            }))
        }
    }

    #[cfg(not(target_os = "android"))]
    {
        Err(AppError::Message(
            "Privileged access can only be requested on Android".to_string(),
        ))
    }
}

#[tauri::command]
fn open_shizuku() -> Result<(), AppError> {
    #[cfg(target_os = "android")]
    {
        if call_runtime_bridge_boolean("openShizuku")? {
            Ok(())
        } else {
            Err(AppError::Message(
                "Shizuku is not installed or cannot be opened".to_string(),
            ))
        }
    }

    #[cfg(not(target_os = "android"))]
    {
        Err(AppError::Message(
            "Shizuku can only be opened on Android".to_string(),
        ))
    }
}

#[tauri::command]
fn start_virtual_display(
    width: Option<i32>,
    height: Option<i32>,
    dpi: Option<i32>,
) -> Result<VirtualDisplayStatus, AppError> {
    let width = width.unwrap_or(1280);
    let height = height.unwrap_or(720);
    let dpi = dpi.unwrap_or(160);
    if width <= 0 || height <= 0 || dpi <= 0 {
        return Err(AppError::Message(
            "Virtual display dimensions and density must be positive".to_string(),
        ));
    }

    #[cfg(target_os = "android")]
    {
        call_runtime_bridge_start_virtual_display(width, height, dpi)?;
        virtual_display_status()
    }

    #[cfg(not(target_os = "android"))]
    {
        let _ = (width, height, dpi);
        Err(AppError::Message(
            "The virtual display can only be started on Android".to_string(),
        ))
    }
}

#[tauri::command]
fn stop_virtual_display() -> Result<VirtualDisplayStatus, AppError> {
    #[cfg(target_os = "android")]
    {
        call_runtime_bridge_boolean("stopVirtualDisplay")?;
        virtual_display_status()
    }

    #[cfg(not(target_os = "android"))]
    {
        Err(AppError::Message(
            "The virtual display can only be stopped on Android".to_string(),
        ))
    }
}

#[tauri::command]
fn virtual_display_status() -> Result<VirtualDisplayStatus, AppError> {
    #[cfg(target_os = "android")]
    {
        let values = call_runtime_bridge_int_array("virtualDisplayStatus")?;
        parse_virtual_display_status(&values)
    }

    #[cfg(not(target_os = "android"))]
    {
        Ok(VirtualDisplayStatus {
            active: false,
            display_id: -1,
            width: 0,
            height: 0,
            frame_count: 0,
            capabilities: None,
        })
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn parse_virtual_display_status(values: &[i32]) -> Result<VirtualDisplayStatus, AppError> {
    if values.len() < 5 {
        return Err(AppError::Message(
            "The virtual display status is incomplete".to_string(),
        ));
    }
    let active = values[0] != 0;
    let capabilities =
        (active && values.len() >= 9 && values[5] >= 0).then(|| VirtualDisplayCapabilities {
            flag_tier: values[5],
            requested_flags: values[6],
            effective_flags: values[7],
            display_group_id: values[8],
            compatibility_mode: values[5] > 0 || (values[6] & (1 << 11) != 0 && values[8] == 0),
        });
    Ok(VirtualDisplayStatus {
        active,
        display_id: values[1],
        width: values[2],
        height: values[3],
        frame_count: i64::from(values[4]),
        capabilities,
    })
}

#[cfg(target_os = "android")]
fn cleanup_virtual_display_on_exit() {
    if let Err(error) = stop_virtual_display() {
        log::warn!("Could not stop the virtual display on exit: {error}");
    }
}

#[cfg(not(target_os = "android"))]
fn cleanup_virtual_display_on_exit() {}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn virtual_display_dimensions(portrait: bool) -> (i32, i32) {
    if portrait {
        (720, 1280)
    } else {
        (1280, 720)
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn virtual_display_matches_geometry(
    status: &VirtualDisplayStatus,
    width: i32,
    height: i32,
) -> bool {
    status.active && status.width == width && status.height == height
}

#[cfg(target_os = "android")]
fn ensure_virtual_display_for_run(width: i32, height: i32) -> Result<(), AppError> {
    let status = virtual_display_status()?;
    if virtual_display_matches_geometry(&status, width, height) {
        return Ok(());
    }
    call_runtime_bridge_start_virtual_display(width, height, 160)
}

#[tauri::command]
fn virtual_display_stream() -> Result<VirtualDisplayStream, AppError> {
    #[cfg(target_os = "android")]
    {
        Ok(VirtualDisplayStream {
            url: call_runtime_bridge_optional_string("virtualDisplayStreamUrl")?,
        })
    }

    #[cfg(not(target_os = "android"))]
    {
        Ok(VirtualDisplayStream { url: None })
    }
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VirtualDisplayPipRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VirtualDisplayPipRequest {
    #[serde(default)]
    display_id: Option<i32>,
    #[serde(default)]
    viewing: bool,
    eligible: bool,
    width: i32,
    height: i32,
    source_rect: Option<VirtualDisplayPipRect>,
}

fn validate_pip_request(request: &VirtualDisplayPipRequest) -> Result<(), AppError> {
    if request.eligible && (request.width <= 0 || request.height <= 0) {
        return Err(AppError::Message(
            "PiP requires positive display dimensions".into(),
        ));
    }
    if let Some(rect) = &request.source_rect {
        if rect.left < 0 || rect.top < 0 || rect.right <= rect.left || rect.bottom <= rect.top {
            return Err(AppError::Message("PiP source rectangle is invalid".into()));
        }
    }
    Ok(())
}

#[tauri::command]
fn update_virtual_display_pip(request: VirtualDisplayPipRequest) -> Result<(), AppError> {
    validate_pip_request(&request)?;
    #[cfg(target_os = "android")]
    {
        let json = serde_json::to_string(&request)
            .map_err(|error| AppError::Message(error.to_string()))?;
        if !call_runtime_bridge_string_with_string("updateVirtualDisplayPip", &json)? {
            return Err(AppError::Message(
                "The PiP host activity is unavailable".into(),
            ));
        }
    }
    Ok(())
}

#[tauri::command]
fn set_virtual_display_landscape(enabled: bool) -> Result<(), AppError> {
    #[cfg(target_os = "android")]
    {
        if call_runtime_bridge_boolean_with_bool("setVirtualDisplayLandscape", enabled)? {
            Ok(())
        } else {
            Err(AppError::Message(
                "The host activity is unavailable for fullscreen orientation".to_string(),
            ))
        }
    }

    #[cfg(not(target_os = "android"))]
    {
        let _ = enabled;
        Ok(())
    }
}

#[tauri::command]
fn virtual_display_touch(
    display_id: i32,
    action: i32,
    x: i32,
    y: i32,
    contact: i32,
) -> Result<VirtualDisplayTouchResult, AppError> {
    let status = virtual_display_status()?;
    validate_virtual_display_touch(&status, action, x, y, contact)?;

    #[cfg(target_os = "android")]
    {
        let code = call_runtime_bridge_touch(display_id, action, x, y, contact)?;
        if code == 0 {
            Ok(VirtualDisplayTouchResult {
                accepted: true,
                code,
                message: "Input accepted".to_string(),
            })
        } else {
            Err(AppError::Message(virtual_display_touch_rejection_message(
                code,
            )))
        }
    }

    #[cfg(not(target_os = "android"))]
    {
        let _ = (display_id, action, x, y, contact);
        Err(AppError::Message(
            "The virtual display can only be touched on Android".to_string(),
        ))
    }
}

#[tauri::command]
fn virtual_display_back() -> Result<(), AppError> {
    let status = virtual_display_status()?;
    validate_virtual_display_back(&status)?;

    #[cfg(target_os = "android")]
    {
        const KEYCODE_BACK: i32 = 4;
        const METHOD_KEY_DOWN: i32 = 9;
        const METHOD_KEY_UP: i32 = 10;
        for method in [METHOD_KEY_DOWN, METHOD_KEY_UP] {
            let code = call_runtime_bridge_key(status.display_id, KEYCODE_BACK, method)?;
            if code != 0 {
                return Err(AppError::Message(virtual_display_key_rejection_message(
                    code,
                )));
            }
        }
        return Ok(());
    }

    #[cfg(not(target_os = "android"))]
    Err(AppError::Message(
        "The virtual display can only be controlled on Android".to_string(),
    ))
}

fn validate_virtual_display_back(status: &VirtualDisplayStatus) -> Result<(), AppError> {
    if !status.active {
        return Err(AppError::Message(
            "The virtual display is not active".to_string(),
        ));
    }
    Ok(())
}

fn validate_virtual_display_touch(
    status: &VirtualDisplayStatus,
    action: i32,
    x: i32,
    y: i32,
    contact: i32,
) -> Result<(), AppError> {
    if !status.active {
        return Err(AppError::Message(
            "The virtual display is not active".to_string(),
        ));
    }
    if !matches!(action, 6 | 7 | 8) {
        return Err(AppError::Message(
            "Only virtual display touch down, move, and up are supported".to_string(),
        ));
    }
    if !(0..=15).contains(&contact) {
        return Err(AppError::Message(
            "The virtual display touch contact must be between 0 and 15".to_string(),
        ));
    }
    if x < 0 || y < 0 || x >= status.width || y >= status.height {
        return Err(AppError::Message(
            "The virtual display touch coordinates are outside the display".to_string(),
        ));
    }
    Ok(())
}

#[tauri::command]
fn set_virtual_display_touch_markers(
    enabled: bool,
) -> Result<Vec<VirtualDisplayTouchMarker>, AppError> {
    #[cfg(target_os = "android")]
    {
        let values =
            call_runtime_bridge_method_with_boolean("setVirtualDisplayTouchMarkers", enabled)?;
        return parse_virtual_display_touch_markers(&values);
    }

    #[cfg(not(target_os = "android"))]
    {
        let _ = enabled;
        Ok(Vec::new())
    }
}

fn parse_virtual_display_touch_markers(
    values: &[i32],
) -> Result<Vec<VirtualDisplayTouchMarker>, AppError> {
    if values.len() % 5 != 0 {
        return Err(AppError::Message(
            "The virtual display touch marker data is incomplete".to_string(),
        ));
    }

    Ok(values
        .chunks_exact(5)
        .map(|marker| VirtualDisplayTouchMarker {
            id: marker[0],
            x: marker[1],
            y: marker[2],
            action: marker[3],
            contact: marker[4],
        })
        .collect())
}

#[cfg(target_os = "android")]
fn call_runtime_bridge_method_with_boolean(
    method: &'static str,
    enabled: bool,
) -> Result<Vec<i32>, AppError> {
    let bridge_class = crate::runtime::runtime_bridge_class()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let vm = crate::runtime::java_vm().ok_or_else(|| {
        AppError::Message("the Java runtime has not been initialized".to_string())
    })?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let _ = env.exception_clear();
    let result = env
        .call_static_method(
            bridge_class,
            method,
            "(Z)[I",
            &[jni::objects::JValue::Bool(enabled as u8)],
        )
        .map_err(|error| AppError::Message(error.to_string()))?;
    let object = result
        .l()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let array: &jni::objects::JIntArray = (&object).into();
    let length = env
        .get_array_length(array)
        .map_err(|error| AppError::Message(error.to_string()))?;
    let mut values = vec![0_i32; length as usize];
    env.get_int_array_region(array, 0, &mut values)
        .map_err(|error| AppError::Message(error.to_string()))?;
    Ok(values)
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn virtual_display_key_rejection_message(code: i32) -> String {
    match code {
        -4 => "Android rejected the virtual display back-key injection".to_string(),
        -7 => "The privileged control service is unavailable for the virtual display back key"
            .to_string(),
        _ => format!("The virtual display back-key command failed with result {code}"),
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn virtual_display_touch_rejection_message(code: i32) -> String {
    match code {
        -1 => "The virtual display touch contact is invalid".to_string(),
        -2 => "The virtual display touch contact is not part of the active gesture".to_string(),
        -3 => "The virtual display touch gesture has no active contacts".to_string(),
        -4 => "Android rejected the virtual display touch injection".to_string(),
        -5 => "The virtual display touch method is not supported".to_string(),
        -6 => "The privileged shell command for the virtual display touch failed".to_string(),
        -7 => "The privileged control service is unavailable for virtual display touch".to_string(),
        _ => format!("The virtual display touch command failed with result {code}"),
    }
}

#[cfg(target_os = "android")]
fn call_runtime_bridge_boolean(method: &'static str) -> Result<bool, AppError> {
    let bridge_class = crate::runtime::runtime_bridge_class()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let vm = crate::runtime::java_vm().ok_or_else(|| {
        AppError::Message("the Java runtime has not been initialized".to_string())
    })?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let _ = env.exception_clear();
    let result = env
        .call_static_method(bridge_class, method, "()Z", &[])
        .map_err(|error| {
            // Best-effort calls such as NCNN pinning may continue using JNI on this thread.
            let _ = env.exception_clear();
            AppError::Message(error.to_string())
        })?;
    result
        .z()
        .map_err(|error| AppError::Message(error.to_string()))
}

#[cfg(target_os = "android")]
pub(crate) fn call_runtime_bridge_float(method: &'static str) -> Result<f32, AppError> {
    let bridge_class = crate::runtime::runtime_bridge_class()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let vm = crate::runtime::java_vm().ok_or_else(|| {
        AppError::Message("the Java runtime has not been initialized".to_string())
    })?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let _ = env.exception_clear();
    let result = env
        .call_static_method(bridge_class, method, "()F", &[])
        .map_err(|error| AppError::Message(error.to_string()))?;
    result
        .f()
        .map_err(|error| AppError::Message(error.to_string()))
}

#[cfg(target_os = "android")]
fn call_runtime_bridge_string_with_string(
    method: &'static str,
    value: &str,
) -> Result<bool, AppError> {
    let bridge_class = crate::runtime::runtime_bridge_class()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let vm = crate::runtime::java_vm().ok_or_else(|| {
        AppError::Message("the Java runtime has not been initialized".to_string())
    })?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let _ = env.exception_clear();
    let java_value = env
        .new_string(value)
        .map_err(|error| AppError::Message(error.to_string()))?;
    let result = env
        .call_static_method(
            bridge_class,
            method,
            "(Ljava/lang/String;)Z",
            &[jni::objects::JValue::Object(&java_value)],
        )
        .map_err(|error| AppError::Message(error.to_string()))?;
    result
        .z()
        .map_err(|error| AppError::Message(error.to_string()))
}

fn stop_run_foreground_service() {
    #[cfg(target_os = "android")]
    {
        let _ = call_runtime_bridge_boolean("stopRunForegroundService");
    }
}

/// Posts a system notification for a scheduled run that did not start. Only
/// failures are announced: a run skipped because the rule was disabled, a
/// duplicate, or a busy device is the normal case and would only train the
/// user to ignore the channel. Best-effort — Android silently drops it while
/// POST_NOTIFICATIONS is missing, and the trigger log still has the record.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn notify_schedule_not_started(app: &AppHandle, detail: &str) {
    system_notification::post(app, "Scheduled run did not start", detail);
}

/// Attaches the system log a replacement privileged process captured for its
/// predecessor's death. The killer (lmkd, AMS, a vendor daemon) only writes to
/// logcat, and the dead process cannot read its own: the replacement fetches the
/// window and hands it back here, where it lands in the run log, the app log and
/// a telemetry attachment on the death.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn report_service_death_forensics(reason: &str, log_dump: &str) {
    log::warn!("privileged service death forensics ({reason}):\n{log_dump}");
    let summary = format!(
        "The privileged control service died ({reason}); the replacement process captured the system log"
    );
    let attachment = write_service_death_forensics(reason, log_dump);
    if let Some(app) = android_app_handle() {
        let state = app.state::<AppState>();
        if let Ok(logger) = state.latest_log() {
            let _ = logger.append(
                run_log::RunEventKind::Warning,
                runtime::RunState::Idle,
                summary.clone(),
                None,
                None,
            );
        }
    }
    telemetry::run_event("service_death_forensics", &summary, attachment.as_deref());
}

/// Fails the live run as soon as its privileged control service disconnects.
/// This must not wait for the next health probe: a replacement can reconnect
/// before that probe and make the backend look healthy again while the work
/// that depended on the old process is no longer safe to continue.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn report_control_service_lost() {
    let Some(app) = android_app_handle() else {
        return;
    };
    let state = app.state::<AppState>();
    let Some((execution_id, run_state)) = state.maa.live_execution() else {
        return;
    };

    let message =
        "The privileged control service disconnected during the run; stopping the run".to_string();
    log::warn!("{message}");
    let logger = state
        .latest_log()
        .ok()
        .filter(|logger| logger.execution_id() == execution_id.as_str());
    if let Some(logger) = logger.as_ref() {
        if let Ok(event) = logger.append(
            run_log::RunEventKind::Failure,
            run_state,
            message.clone(),
            None,
            Some(serde_json::json!({ "diagnostic": "controlServiceLost" })),
        ) {
            let _ = app.emit("run-event", &event);
        }
    }

    let logger_for_stopping = logger;
    let app_for_stopping = app.clone();
    let stopped =
        state
            .maa
            .request_stop_with_origin(Some(&execution_id), runtime::StopOrigin::Fatal, || {
                if let Some(logger) = logger_for_stopping.as_ref() {
                    if let Ok(event) = logger.append(
                        run_log::RunEventKind::Stopping,
                        runtime::RunState::Stopping,
                        "The privileged control service was lost; stopping the run",
                        None,
                        None,
                    ) {
                        let _ = app_for_stopping.emit("run-event", &event);
                    }
                }
                runtime::set_execution_result(
                    Some(execution_id.as_str()),
                    runtime::RunState::Stopping,
                    runtime::RunResultSeverity::Info,
                    "The run is stopping".to_string(),
                );
            });
    if !matches!(stopped, Ok(true)) {
        log::warn!("could not stop run {execution_id} after the control service disconnected");
    }
}

/// Writes the captured dump next to the run data so the exported diagnostics
/// include it, and returns its path for the telemetry attachment.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn write_service_death_forensics(reason: &str, log_dump: &str) -> Option<String> {
    let app = android_app_handle()?;
    let directory = app.path().app_data_dir().ok()?.join("forensics");
    std::fs::create_dir_all(&directory).ok()?;
    let path = directory.join(format!(
        "service-death-{}.txt",
        chrono::Local::now().timestamp_millis()
    ));
    std::fs::write(&path, format!("# reason: {reason}\n{log_dump}")).ok()?;
    Some(path.to_string_lossy().into_owned())
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn sync_schedule_alarms() -> Result<(), AppError> {
    #[cfg(target_os = "android")]
    {
        if call_runtime_bridge_boolean("syncScheduleAlarms")? {
            Ok(())
        } else {
            Err(AppError::Message(
                "The Android alarm service rejected the schedule update".to_string(),
            ))
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(())
    }
}

#[tauri::command]
fn list_schedule_rules(
    state: State<'_, AppState>,
) -> Result<Vec<schedule::ScheduleRuleStatus>, AppError> {
    state.schedule_store()?.list().map_err(AppError::from)
}

#[tauri::command]
fn save_schedule_rule(
    state: State<'_, AppState>,
    rule: schedule::ScheduleRule,
) -> Result<schedule::ScheduleRule, AppError> {
    let saved = state.schedule_store()?.save(rule).map_err(AppError::from)?;
    sync_schedule_alarms()?;
    Ok(saved)
}

#[tauri::command]
fn delete_schedule_rule(state: State<'_, AppState>, id: String) -> Result<(), AppError> {
    state
        .schedule_store()?
        .delete(&id)
        .map_err(AppError::from)?;
    sync_schedule_alarms()
}

#[tauri::command]
fn set_schedule_rule_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<schedule::ScheduleRule, AppError> {
    let saved = state
        .schedule_store()?
        .set_enabled(&id, enabled)
        .map_err(AppError::from)?;
    sync_schedule_alarms()?;
    Ok(saved)
}

#[tauri::command]
fn get_schedule_status(state: State<'_, AppState>) -> Result<schedule::ScheduleSummary, AppError> {
    state.schedule_store()?.summary().map_err(AppError::from)
}

/// Prerequisites a scheduled run depends on. The schedule page renders these as
/// a health card: a backend that is not running and one that is running without
/// a grant read as the same "backend" problem otherwise, but only one of them is
/// fixed by authorizing.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleHealth {
    backend: PrivilegedBackend,
    backend_available: bool,
    backend_granted: bool,
    battery_whitelisted: bool,
    exact_alarm_allowed: bool,
    notifications_allowed: bool,
    overlay_allowed: bool,
    /// Optional OEM/app-details guide target. This is not a failing health
    /// check: OEMs do not expose whether the user actually enabled auto-start.
    autostart_guide: Option<String>,
}

#[tauri::command]
fn schedule_health() -> Result<ScheduleHealth, AppError> {
    #[cfg(target_os = "android")]
    {
        let (state, _) = runtime::control_state();
        let backend = PrivilegedBackend::parse(runtime::privileged_backend());
        Ok(ScheduleHealth {
            backend,
            backend_available: state != 1,
            backend_granted: state == 3,
            battery_whitelisted: call_runtime_bridge_boolean("isBatteryOptimizationIgnored")?,
            exact_alarm_allowed: call_runtime_bridge_boolean("canScheduleExactAlarmsNow")?,
            notifications_allowed: call_runtime_bridge_boolean("scheduleNotificationsAllowed")?,
            overlay_allowed: call_runtime_bridge_boolean("hasOverlayPermission")?,
            autostart_guide: call_runtime_bridge_optional_string("autostartGuideTarget")?,
        })
    }

    #[cfg(not(target_os = "android"))]
    {
        Err(AppError::Message(
            "Schedule health is only available on Android".to_string(),
        ))
    }
}

/// Opens the resolved OEM auto-start page, falling back to app details on known
/// restrictive manufacturers when the vendor page is unavailable.
#[tauri::command]
fn open_autostart_settings() -> Result<(), AppError> {
    #[cfg(target_os = "android")]
    {
        call_runtime_bridge_boolean("openAutostartSettings").map(|_| ())
    }

    #[cfg(not(target_os = "android"))]
    {
        Ok(())
    }
}

/// Opens the battery-optimization exemption screen so a background trigger is
/// not delayed or dropped by the system.
#[tauri::command]
fn request_battery_optimization_exemption() -> Result<(), AppError> {
    #[cfg(target_os = "android")]
    {
        call_runtime_bridge_boolean("requestBatteryOptimizationExemption").map(|_| ())
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(())
    }
}

/// Opens the exact-alarm authorization screen (API 31+).
#[tauri::command]
fn request_exact_alarm_permission() -> Result<(), AppError> {
    #[cfg(target_os = "android")]
    {
        call_runtime_bridge_boolean("requestExactAlarmPermission").map(|_| ())
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(())
    }
}

/// Requests POST_NOTIFICATIONS so the schedule warning and result notifications
/// are visible (API 33+).
#[tauri::command]
fn request_schedule_notification_permission() -> Result<(), AppError> {
    #[cfg(target_os = "android")]
    {
        call_runtime_bridge_boolean("ensureNotificationPermission").map(|_| ())
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(())
    }
}

#[cfg(target_os = "android")]
fn preempt_running_run(state: &AppState) -> Result<bool, AppError> {
    if state.maa.status() == runtime::RunState::Idle {
        return Ok(true);
    }
    state.maa.request_stop(None).map_err(AppError::from)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if state.maa.status() == runtime::RunState::Idle {
            return Ok(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Ok(false)
}

#[cfg(target_os = "android")]
fn call_runtime_bridge_boolean_with_bool(
    method: &'static str,
    value: bool,
) -> Result<bool, AppError> {
    let bridge_class = crate::runtime::runtime_bridge_class()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let vm = crate::runtime::java_vm().ok_or_else(|| {
        AppError::Message("the Java runtime has not been initialized".to_string())
    })?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let _ = env.exception_clear();
    let result = env
        .call_static_method(
            bridge_class,
            method,
            "(Z)Z",
            &[jni::objects::JValue::Bool(u8::from(value))],
        )
        .map_err(|error| AppError::Message(error.to_string()))?;
    result
        .z()
        .map_err(|error| AppError::Message(error.to_string()))
}

#[cfg(target_os = "android")]
fn call_runtime_bridge_touch(
    display_id: i32,
    action: i32,
    x: i32,
    y: i32,
    contact: i32,
) -> Result<i32, AppError> {
    let bridge_class = crate::runtime::runtime_bridge_class()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let vm = crate::runtime::java_vm().ok_or_else(|| {
        AppError::Message("the Java runtime has not been initialized".to_string())
    })?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let _ = env.exception_clear();
    let result = env
        .call_static_method(
            bridge_class,
            "dispatchVirtualDisplayTouch",
            "(IIIII)I",
            &[
                jni::objects::JValue::Int(display_id),
                jni::objects::JValue::Int(action),
                jni::objects::JValue::Int(x),
                jni::objects::JValue::Int(y),
                jni::objects::JValue::Int(contact),
            ],
        )
        .map_err(|error| AppError::Message(error.to_string()))?;
    result
        .i()
        .map_err(|error| AppError::Message(error.to_string()))
}

#[cfg(target_os = "android")]
fn call_runtime_bridge_key(display_id: i32, key_code: i32, method: i32) -> Result<i32, AppError> {
    let bridge_class = crate::runtime::runtime_bridge_class()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let vm = crate::runtime::java_vm().ok_or_else(|| {
        AppError::Message("the Java runtime has not been initialized".to_string())
    })?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let _ = env.exception_clear();
    let result = env
        .call_static_method(
            bridge_class,
            "dispatchVirtualDisplayKey",
            "(III)I",
            &[
                jni::objects::JValue::Int(display_id),
                jni::objects::JValue::Int(key_code),
                jni::objects::JValue::Int(method),
            ],
        )
        .map_err(|error| AppError::Message(error.to_string()))?;
    result
        .i()
        .map_err(|error| AppError::Message(error.to_string()))
}

#[cfg(target_os = "android")]
fn call_runtime_bridge_start_virtual_display(
    width: i32,
    height: i32,
    dpi: i32,
) -> Result<(), AppError> {
    let bridge_class = crate::runtime::runtime_bridge_class()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let vm = crate::runtime::java_vm().ok_or_else(|| {
        AppError::Message("the Java runtime has not been initialized".to_string())
    })?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let _ = env.exception_clear();
    let result = env
        .call_static_method(
            bridge_class,
            "startVirtualDisplay",
            "(III)Z",
            &[
                jni::objects::JValue::Int(width),
                jni::objects::JValue::Int(height),
                jni::objects::JValue::Int(dpi),
            ],
        )
        .map_err(|error| AppError::Message(error.to_string()))?;
    let started = result
        .z()
        .map_err(|error| AppError::Message(error.to_string()))?;
    if started {
        Ok(())
    } else {
        if let Ok(Some(failure)) = call_runtime_bridge_optional_string("takeControlCallFailure") {
            return Err(AppError::Message(failure));
        }
        // The bridge only reports a boolean, so the live control service
        // state is the closest cause: while Shizuku is unavailable or has
        // not granted permission yet, that missing precondition is the
        // whole reason the display could not start.
        let (state, status) = runtime::control_state();
        let backend = PrivilegedBackend::parse(runtime::privileged_backend());
        Err(AppError::Message(virtual_display_rejection_message(
            state, &status, backend,
        )))
    }
}

/// Maps a failed virtual display start to the most actionable message. The
/// JNI bridge returns a bare boolean, so the reported control service state
/// is the only available explanation; a connected service keeps the generic
/// rejection wording.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn virtual_display_rejection_message(
    state: i64,
    status: &str,
    backend: PrivilegedBackend,
) -> String {
    if backend == PrivilegedBackend::Root {
        return match state {
            // The service is connected, so the refusal happened on its side.
            3 => "The privileged control service rejected the virtual display".to_string(),
            4 => "The root control service disconnected; request root access again, then try again"
                .to_string(),
            5 => format!("{status}; check the root prompt and the app logs, then try again"),
            _ => format!("{status}; try again shortly"),
        };
    }

    match state {
        1 => "Shizuku is unavailable; install or start Shizuku, then try again".to_string(),
        2 => "Shizuku permission has not been granted; grant MaaTauriAndroid access in Shizuku, then try again"
            .to_string(),
        // The service is connected, so the refusal happened on its side.
        3 => "The privileged control service rejected the virtual display".to_string(),
        4 => "The privileged control service disconnected; restart Shizuku and reopen the app, then try again"
            .to_string(),
        5 => format!("{status}; check Shizuku and the app logs, then try again"),
        _ => format!("{status}; try again shortly"),
    }
}

/// Why the privileged control service cannot be used right now, phrased for
/// the user; `None` when it is connected. The wording is the same one a failed
/// virtual display start would produce, so the frontend's start-retry still
/// recognises a missing grant and a control unit that is coming up. The
/// scheduled path owns no UI, so a start it cannot complete has to be refused
/// here with the real cause instead of surfacing as a lock-screen or launch
/// failure later.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn privileged_backend_blocker() -> Option<String> {
    let (state, status) = runtime::control_state();
    if state == 3 {
        return None;
    }
    let backend = PrivilegedBackend::parse(runtime::privileged_backend());
    Some(virtual_display_rejection_message(state, &status, backend))
}

/// Control states where the backend is reachable but has not granted this app
/// access yet. Only a request resolves them: the other states are either
/// transient (starting) or need the user to act outside the app (Shizuku
/// missing, disconnected, or failed), where a prompt would do nothing.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn privileged_backend_needs_grant(state: i64) -> bool {
    backend_needs_grant(
        PrivilegedBackend::parse(runtime::privileged_backend()),
        state,
    )
}

/// Pure form of [`privileged_backend_needs_grant`], so it can be tested without
/// the process-wide backend selection.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn backend_needs_grant(backend: PrivilegedBackend, state: i64) -> bool {
    match backend {
        // Shizuku is running but has not granted this app access.
        PrivilegedBackend::Shizuku => state == 2,
        // Root is selected but the control unit is not connected: a cold start
        // reports "disconnected" from a snapshot taken before its asynchronous
        // request (and the su prompt) has finished, which would otherwise be
        // misreported as a missing grant.
        PrivilegedBackend::Root => state == 0 || state == 4,
    }
}

/// [`privileged_backend_blocker`] with a grant request first when the backend
/// is reachable but not authorized. A cold start (Root especially) snapshots
/// "not granted" before its asynchronous request lands, so refusing there would
/// reject a start that a single request would let through. Blocking: the
/// request can wait on a Shizuku or su prompt, so callers on the async runtime
/// go through `spawn_blocking`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn privileged_backend_blocker_for_start() -> Option<String> {
    let blocker = privileged_backend_blocker()?;
    if !privileged_backend_needs_grant(runtime::control_state().0) {
        return Some(blocker);
    }
    #[cfg(target_os = "android")]
    {
        let _ = call_runtime_bridge_boolean("requestPrivilegedAccess");
    }
    privileged_backend_blocker()
}

#[cfg(target_os = "android")]
pub(crate) fn call_runtime_bridge_int_array(method: &'static str) -> Result<Vec<i32>, AppError> {
    let bridge_class = crate::runtime::runtime_bridge_class()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let vm = crate::runtime::java_vm().ok_or_else(|| {
        AppError::Message("the Java runtime has not been initialized".to_string())
    })?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let _ = env.exception_clear();
    let result = env
        .call_static_method(bridge_class, method, "()[I", &[])
        .map_err(|error| AppError::Message(error.to_string()))?;
    let object = result
        .l()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let array: &jni::objects::JIntArray = (&object).into();
    let length = env
        .get_array_length(array)
        .map_err(|error| AppError::Message(error.to_string()))?;
    let mut values = vec![0_i32; length as usize];
    env.get_int_array_region(array, 0, &mut values)
        .map_err(|error| AppError::Message(error.to_string()))?;
    Ok(values)
}

#[cfg(target_os = "android")]
fn call_runtime_bridge_optional_string(method: &'static str) -> Result<Option<String>, AppError> {
    let bridge_class = crate::runtime::runtime_bridge_class()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let vm = crate::runtime::java_vm().ok_or_else(|| {
        AppError::Message("the Java runtime has not been initialized".to_string())
    })?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let _ = env.exception_clear();
    let result = env
        .call_static_method(bridge_class, method, "()Ljava/lang/String;", &[])
        .map_err(|error| AppError::Message(error.to_string()))?;
    let object = result
        .l()
        .map_err(|error| AppError::Message(error.to_string()))?;
    if object.is_null() {
        return Ok(None);
    }
    let value = jni::objects::JString::from(object);
    let value = env
        .get_string(&value)
        .map_err(|error| AppError::Message(error.to_string()))?;
    Ok(Some(value.to_string_lossy().into_owned()))
}

#[cfg(target_os = "android")]
async fn reinstall_project_interface(app: &AppHandle) -> Result<AppStateSnapshot, AppError> {
    let state: State<'_, AppState> = app.state();
    if state.maa.status() != runtime::RunState::Idle {
        return Err(AppError::Message(
            "a run is active; stop it before reinstalling resources".to_string(),
        ));
    }
    let _storage_guard = state.run_storage.lock().await;
    let _preparation_guard = state.preparation_task.lock().await;
    set_preparation_stage("reinstallingResources");
    let root =
        call_runtime_bridge_optional_string("reinstallProjectInterface")?.ok_or_else(|| {
            AppError::Message(
                "the packaged Project Interface resources are unavailable".to_string(),
            )
        })?;
    let result = reload_project(&root, "zh_cn", app).await;
    match result {
        Ok(snapshot) => {
            mark_preparation_ui_ready().map_err(AppError::Message)?;
            Ok(snapshot)
        }
        Err(error) => {
            mark_preparation_failed(error.to_string());
            Err(error)
        }
    }
}

#[cfg(target_os = "android")]
async fn reload_project(
    root: &str,
    language: &str,
    app: &AppHandle,
) -> Result<AppStateSnapshot, AppError> {
    let state: State<'_, AppState> = app.state();
    let config_path = app
        .path()
        .app_data_dir()
        .map_err(|error| AppError::Path(error.to_string()))?
        .join("configuration.json");
    let mut project =
        ProjectLoader::default().load(PathBuf::from(root).join("interface.json"), language)?;
    welcome::defer_remote_announcements(&mut project.metadata);
    runtime::validate_ocr_models(&project.root, &project.resources, &project.controllers)?;
    let loaded = UserConfigurationStore::new(config_path.clone()).load(&project)?;
    let LoadedConfiguration {
        configuration: stored,
        recovery,
    } = loaded;
    let configuration = state.install(config_path, None, project, stored)?;
    let welcome_revision = state.current_welcome_revision();
    spawn_welcome_resolution(app.clone(), welcome_revision);
    runtime::apply_debug_mode(configuration.debug_mode);
    Ok(AppStateSnapshot {
        versions: version::VersionInfo::new(version::environment()),
        project: state.project().ok(),
        configuration,
        project_path: Some(root.to_string()),
        welcome_revision,
        configuration_recovery: recovery,
    })
}

#[cfg(not(target_os = "android"))]
async fn reinstall_project_interface(_app: &AppHandle) -> Result<AppStateSnapshot, AppError> {
    Err(AppError::Message(
        "resource reinstall is only available on Android".to_string(),
    ))
}

#[tauri::command]
async fn reinstall_resources(app: AppHandle) -> Result<AppStateSnapshot, AppError> {
    reinstall_project_interface(&app).await
}

#[cfg(target_os = "android")]
fn call_runtime_bridge_optional_string_with_int(
    method: &'static str,
    value: i32,
) -> Result<Option<String>, AppError> {
    let bridge_class = crate::runtime::runtime_bridge_class()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let vm = crate::runtime::java_vm().ok_or_else(|| {
        AppError::Message("the Java runtime has not been initialized".to_string())
    })?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let _ = env.exception_clear();
    let result = env
        .call_static_method(
            bridge_class,
            method,
            "(I)Ljava/lang/String;",
            &[jni::objects::JValue::Int(value)],
        )
        .map_err(|error| AppError::Message(error.to_string()))?;
    let object = result
        .l()
        .map_err(|error| AppError::Message(error.to_string()))?;
    if object.is_null() {
        return Ok(None);
    }
    let value = jni::objects::JString::from(object);
    let value = env
        .get_string(&value)
        .map_err(|error| AppError::Message(error.to_string()))?;
    Ok(Some(value.to_string_lossy().into_owned()))
}

/// One display-state snapshot for run diagnostics, or `None` when the
/// privileged service cannot be asked (a binder failure) — the diagnosis then
/// stays silent.
#[cfg(target_os = "android")]
pub(crate) fn probe_target_app_state() -> Option<run_diagnosis::TargetAppState> {
    let raw = call_runtime_bridge_optional_string_with_int(
        "targetAppState",
        runtime::active_display_id() as i32,
    )
    .ok()
    .flatten()?;
    serde_json::from_str(&raw).ok()
}

#[cfg(not(target_os = "android"))]
pub(crate) fn probe_target_app_state() -> Option<run_diagnosis::TargetAppState> {
    None
}

/// Terminates a run that is still inside `begin_preparing`: appends the
/// terminal Failure event, resets the execution result to Idle, and reports
/// telemetry. Must be called from within `MaaSessions::finish_with` so the
/// preparing lease returns to Idle; otherwise every later start and stop
/// stays wedged on the preparing lease and the run controls never recover.
fn abort_preparing_run(app: &AppHandle, logger: &run_log::RunLogger, message: String, stage: &str) {
    stop_run_foreground_service();
    run_progress::finish_run_overlay();
    let diagnostic = directory_access::extract(&message).map(|failure| {
        serde_json::json!({
            "diagnostic": "directoryAccess", "directoryAccess": failure,
        })
    });
    if let Ok(event) = logger.append(
        run_log::RunEventKind::Failure,
        runtime::RunState::Idle,
        message.clone(),
        None,
        diagnostic,
    ) {
        let _ = app.emit("run-event", &event);
    }
    runtime::set_execution_result(
        Some(logger.execution_id()),
        runtime::RunState::Idle,
        runtime::RunResultSeverity::Error,
        message.clone(),
    );
    let project = app
        .state::<AppState>()
        .project()
        .map(|project| project.name)
        .unwrap_or_default();
    telemetry::run_failure(
        &telemetry::preparation_failure(&project, stage, &message),
        None,
    );
    telemetry::run_finished("failed");
}

#[tauri::command]
async fn start_run_core(
    app: AppHandle,
    state: &AppState,
    run_configuration_id: Option<String>,
    scheduled_trigger: Option<(String, i64)>,
    task_selection: Option<TaskRunSelection>,
) -> Result<StartRunStatus, AppError> {
    #[cfg(target_os = "android")]
    {
        let preparation = preparation_state();
        if !preparation.ui_ready || !preparation.engine_ready {
            return Err(AppError::Message(
                "The app engine is still preparing; try again when preparation finishes"
                    .to_string(),
            ));
        }
        if EXIT_APP_PENDING.load(std::sync::atomic::Ordering::SeqCst) {
            if let Some((rule_id, scheduled_epoch_ms)) = scheduled_trigger.as_ref() {
                if let Ok(store) = state.schedule_store() {
                    let _ = store.record_trigger(schedule::ScheduleTriggerLogEntry {
                        rule_id: rule_id.clone(),
                        scheduled_epoch_ms: *scheduled_epoch_ms,
                        actual_epoch_ms: chrono::Local::now().timestamp_millis(),
                        result: schedule::ScheduleTriggerResult::RejectedActive,
                        detail: Some(
                            "The app exit requested by the previous run is pending".to_string(),
                        ),
                    });
                }
            }
            return Err(AppError::Message(
                "The app is exiting after the previous run".to_string(),
            ));
        }
    }
    if let Some((rule_id, scheduled_epoch_ms)) = scheduled_trigger.clone() {
        if state.maa.status() != runtime::RunState::Idle {
            state
                .schedule_store()?
                .record_trigger(schedule::ScheduleTriggerLogEntry {
                    rule_id,
                    scheduled_epoch_ms,
                    actual_epoch_ms: chrono::Local::now().timestamp_millis(),
                    result: schedule::ScheduleTriggerResult::RejectedActive,
                    detail: Some("Another run is active or finishing".to_string()),
                })?;
            return Err(AppError::Message("Another run is active".to_string()));
        }
    }
    let project = state.project()?;
    let mut configuration = state.configuration()?;
    let run_configuration_id = task_selection
        .as_ref()
        .map(|selection| selection.run_configuration_id.clone())
        .or(run_configuration_id);
    if let Some(requested_id) = run_configuration_id.as_deref() {
        if !configuration
            .run_configurations
            .iter()
            .any(|run| run.id == requested_id)
        {
            return Err(AppError::Message(
                "The scheduled run configuration no longer exists".to_string(),
            ));
        }
        configuration.active_run_configuration_id = Some(requested_id.to_string());
    }
    let resolved = resolve_run(&project, &configuration)?;
    let tasks = startup_tasks(&resolved.tasks, task_selection.as_ref())?;
    // The run narrative — the history event's task list and the floating
    // panel's task page — is the same ordered label list.
    let task_labels: Vec<String> = tasks
        .iter()
        .map(|task| run_progress::task_progress_label(task).to_string())
        .collect();
    let task_count = tasks.len();
    if task_count == 0 {
        if let Some((rule_id, scheduled_epoch_ms)) = scheduled_trigger {
            state
                .schedule_store()?
                .record_trigger(schedule::ScheduleTriggerLogEntry {
                    rule_id,
                    scheduled_epoch_ms,
                    actual_epoch_ms: chrono::Local::now().timestamp_millis(),
                    result: schedule::ScheduleTriggerResult::FailedValidation,
                    detail: Some("There are no enabled tasks to run".to_string()),
                })?;
            notify_schedule_not_started(&app, "There are no enabled tasks to run");
        }
        return Ok(StartRunStatus {
            execution_id: String::new(),
            message: "There are no enabled tasks to run".to_string(),
            task_count,
        });
    }

    let execution_id = Uuid::new_v4().to_string();
    let runs_dir = state.runs_dir()?;
    let _lifecycle_guard = state.run_storage.lock().await;
    let logger = Arc::new(run_log::RunLogger::create(
        &runs_dir,
        &execution_id,
        task_count,
    )?);
    let initial_event = logger.append(
        run_log::RunEventKind::Preparing,
        runtime::RunState::Preparing,
        "The run is being prepared",
        None,
        None,
    )?;
    app.emit("run-event", &initial_event)
        .map_err(|error| AppError::Message(error.to_string()))?;
    runtime::set_execution_result(
        Some(&execution_id),
        runtime::RunState::Preparing,
        runtime::RunResultSeverity::Info,
        "The run is being prepared".to_string(),
    );
    let ui_app = app.clone();
    logger.set_ui_sink(Arc::new(move |event| {
        let _ = ui_app.emit("run-event", event);
    }));
    let stopped_before_start = state.maa.begin_preparing(&execution_id)?;
    state.set_latest_log(logger.clone());
    run_log::set_latest_global(logger.clone());
    telemetry::run_started(&execution_id);
    if stopped_before_start {
        state.maa.finish_with(&execution_id, || {
            if let Ok(event) = logger.append(
                run_log::RunEventKind::Cancelled,
                runtime::RunState::Idle,
                "The run was cancelled before Maa started",
                None,
                None,
            ) {
                let _ = app.emit("run-event", &event);
            }
            runtime::set_execution_result(
                Some(&execution_id),
                runtime::RunState::Idle,
                runtime::RunResultSeverity::Info,
                "The run was cancelled".to_string(),
            );
            telemetry::run_event("stopped", "The run was cancelled before Maa started", None);
            telemetry::run_finished("stopped");
        });
        return Ok(StartRunStatus {
            execution_id,
            message: "The run was cancelled".to_string(),
            task_count,
        });
    }

    // Any failure after `begin_preparing` must finish the lease before this
    // command returns, or every later start and stop stays wedged on the
    // preparing lease and the run controls never return to Idle.
    let fail_preparing = |message: String, stage: &str| -> AppError {
        if let Some((rule_id, scheduled_epoch_ms)) = scheduled_trigger.as_ref() {
            if let Ok(store) = state.schedule_store() {
                let _ = store.record_trigger(schedule::ScheduleTriggerLogEntry {
                    rule_id: rule_id.clone(),
                    scheduled_epoch_ms: *scheduled_epoch_ms,
                    actual_epoch_ms: chrono::Local::now().timestamp_millis(),
                    result: schedule::ScheduleTriggerResult::FailedServiceStart,
                    detail: Some(message.clone()),
                });
            }
            // Failures are announced; a scheduled run that never came up is
            // invisible otherwise (the app is not in the foreground).
            notify_schedule_not_started(&app, &message);
        }
        state.maa.finish_with(&execution_id, || {
            abort_preparing_run(&app, &logger, message.clone(), stage);
        });
        AppError::Message(message)
    };

    // MaaFramework caches the display ID on its controller, so the virtual
    // display must exist before session creation and before any StartApp task.
    #[cfg(target_os = "android")]
    {
        // Checked before the resource load and session creation below: while
        // the backend is unavailable or unauthorized those steps can only fail,
        // and the failure would be reported as a resource problem instead of
        // the missing grant the user has to act on. A reachable but ungranted
        // backend is asked first (off the async worker, since the request can
        // wait on a prompt), so a cold start is not misjudged as unauthorized.
        let backend_blocker =
            match tokio::task::spawn_blocking(privileged_backend_blocker_for_start).await {
                Ok(blocker) => blocker,
                Err(_) => privileged_backend_blocker(),
            };
        if let Some(blocker) = backend_blocker {
            return Err(fail_preparing(blocker, "controlService"));
        }
        let display_hazards = runtime::display_hazards();
        if display_hazards
            .as_ref()
            .is_some_and(|hazards| hazards.adb_input_restricted)
        {
            if let Ok(event) = logger.append(
                run_log::RunEventKind::Warning,
                runtime::RunState::Preparing,
                "USB debugging (Security settings) is disabled; shell input injection may be rejected.",
                None,
                Some(serde_json::json!({ "diagnostic": "adbInputRestricted" })),
            ) { let _ = app.emit("run-event", &event); }
        }
        if should_warn_smart_resolution(configuration.foreground_mode, display_hazards.as_ref()) {
            if let Ok(event) = logger.append(
                run_log::RunEventKind::Warning,
                runtime::RunState::Preparing,
                "System \"Smart resolution\" is enabled; it can break image recognition in background mode. Turn it off in the system display settings.",
                None,
                Some(serde_json::json!({ "diagnostic": "smartResolution" })),
            ) {
                let _ = app.emit("run-event", &event);
            }
        }
        telemetry::clear_virtual_display_tag();
        if configuration.foreground_mode {
            // The bridge resets the native control context and screen metrics to
            // the physical primary display, so display 0 becomes a valid target.
            if let Err(error) = call_runtime_bridge_boolean("stopVirtualDisplay") {
                return Err(fail_preparing(error.to_string(), "displayStop"));
            }
        } else {
            let portrait = match call_runtime_bridge_boolean("isVirtualDisplayPortrait") {
                Ok(portrait) => portrait,
                Err(error) => return Err(fail_preparing(error.to_string(), "displayOrientation")),
            };
            let (width, height) = virtual_display_dimensions(portrait);
            if let Err(error) = ensure_virtual_display_for_run(width, height) {
                return Err(fail_preparing(error.to_string(), "displayStart"));
            }
            if let Ok(status) = virtual_display_status() {
                if let Some(capabilities) = status.capabilities {
                    telemetry::tag_virtual_display(capabilities.flag_tier);
                    if capabilities.compatibility_mode {
                        if let Ok(event) = logger.append(
                            run_log::RunEventKind::Warning,
                            runtime::RunState::Preparing,
                            "The virtual display has reduced isolation: screen off or lock may pause tasks, and input may take focus from the main screen.",
                            None,
                            Some(serde_json::json!({"diagnostic": "virtualDisplayCompatibility", "capabilities": capabilities})),
                        ) { let _ = app.emit("run-event", &event); }
                    }
                }
            }
        }
        if !call_runtime_bridge_boolean("startRunForegroundService")? {
            if let Some((rule_id, scheduled_epoch_ms)) = scheduled_trigger.as_ref() {
                if let Ok(store) = state.schedule_store() {
                    let _ = store.record_trigger(schedule::ScheduleTriggerLogEntry {
                        rule_id: rule_id.clone(),
                        scheduled_epoch_ms: *scheduled_epoch_ms,
                        actual_epoch_ms: chrono::Local::now().timestamp_millis(),
                        result: schedule::ScheduleTriggerResult::ForegroundServiceDenied,
                        detail: Some("Android rejected the run foreground service".to_string()),
                    });
                }
                notify_schedule_not_started(&app, "Android rejected the run foreground service");
            }
            let _ = logger.append(
                run_log::RunEventKind::Warning,
                runtime::RunState::Preparing,
                "The run foreground service could not be started".to_string(),
                None,
                None,
            );
        }
        // Best-effort: without POST_NOTIFICATIONS the FGS still runs, the
        // progress notification just stays hidden until the user grants it.
        let _ = call_runtime_bridge_boolean("ensureNotificationPermission");
        if !configuration.foreground_mode && configuration.show_virtual_display_touches {
            let _ = set_virtual_display_touch_markers(true);
        }
        let _ = app.emit("virtual-display-changed", ());
    }

    // Mirrors the run into the Android floating control panel, which is the
    // only way to stop a foreground run without leaving the target app. The
    // panel needs both switches: foreground mode to have a physical screen to
    // draw over, and the overlay preference for the user to have opted in.
    let overlay_enabled = configuration.foreground_mode && configuration.foreground_overlay;
    run_progress::begin_run_overlay(overlay_enabled, task_labels.clone());
    // Feeds the panel's log page. Off for a background run, which has no panel
    // to draw on and would only pay for the mirror on every event.
    logger.set_overlay_mirror(overlay_enabled);

    let sessions = state.maa.clone();
    let run_execution_id = execution_id.clone();
    let logger_for_run = logger.clone();
    let project_root = project.root.clone();
    let telemetry_project = project.name.clone();
    let client_language = agent::resolved_locale(configuration.ui_language, &project.language);
    let project_version = project.version.clone();
    let attachment_rate = project
        .metadata
        .telemetry
        .as_ref()
        .map(|item| item.failure_attachments_sample_rate)
        .unwrap_or(1.0);
    let focus_translations = project.metadata.translations.clone();
    let agent_count = project.agents.len();
    let creation_execution_id = run_execution_id.clone();
    let uses_android_native_display = matches!(
        resolved.controller.spec,
        domain::types::ControllerSpec::AndroidNative
    );
    let controller_display_id = runtime::active_display_id();
    if uses_android_native_display && controller_display_id == 0 && !configuration.foreground_mode {
        return Err(fail_preparing(
            "The virtual display is not active".to_string(),
            "displayMissing",
        ));
    }
    if uses_android_native_display {
        if let Err(error) = logger.append(
            run_log::RunEventKind::Preparing,
            runtime::RunState::Preparing,
            format!("Controller bound to display {controller_display_id}"),
            None,
            None,
        ) {
            return Err(fail_preparing(error.to_string(), "runLog"));
        }
    }
    let resolved_for_run = resolved.clone();
    let base_pipeline = resolved.base_pipeline.clone();
    let selected_instance_ids: BTreeSet<String> = tasks
        .iter()
        .filter_map(|task| {
            task.configured
                .as_ref()
                .map(|item| item.instance_id.clone())
        })
        .collect();
    let task_snapshot = diagnostics::build_run_task_snapshot(
        &project,
        &resolved.tasks,
        &selected_instance_ids,
        run_configuration_id.clone(),
    );
    let force_stop_target_app = configuration.force_stop_target_app;
    let close_target_app_after_run = configuration.close_target_app_after_run;
    let exit_app_after_run = cfg!(target_os = "android") && configuration.exit_app_after_run;
    let max_run_duration = run_supervisor::configured_limit(configuration.max_run_duration_seconds);
    let pretask_commands = domain::pretask::resolve_pretasks(&project, &configuration)
        .map_err(|error| fail_preparing(error.to_string(), "pretaskOptions"))?;
    #[cfg(target_os = "android")]
    let user_data_dir = call_runtime_bridge_optional_string("sharedUserDataDirectory")
        .ok()
        .flatten()
        .map(PathBuf::from);
    #[cfg(not(target_os = "android"))]
    let user_data_dir = app.path().app_data_dir().ok();
    let pi_env = if agent_count > 0 || !pretask_commands.is_empty() {
        Some(agent::pi_environment(
            &resolved,
            &client_language,
            project_version.as_deref(),
            &focus_translations,
            user_data_dir.as_deref(),
        ))
    } else {
        None
    };
    drop(_lifecycle_guard);
    tokio::spawn(async move {
        let preparation_started = std::time::Instant::now();
        let fail = abort_preparing_run;
        let empty_environment = BTreeMap::new();
        let pretask_future = pretask::run(
            Path::new(&project_root),
            &pretask_commands,
            pi_env.as_ref().unwrap_or(&empty_environment),
            || sessions.preparing_stop_requested(&run_execution_id),
            |name| {
                if let Ok(event) = logger_for_run.append(
                    run_log::RunEventKind::Preparing,
                    runtime::RunState::Preparing,
                    format!("Running pre-task: {name}"),
                    None,
                    None,
                ) {
                    let _ = app.emit("run-event", &event);
                }
            },
        );
        let pretask_result = if let Some(limit) = max_run_duration {
            match tokio::time::timeout(limit, pretask_future).await {
                Ok(result) => result,
                Err(_) => {
                    sessions.finish_with(&run_execution_id, || {
                        fail(
                            &app,
                            &logger_for_run,
                            "The run exceeded its maximum duration during pre-tasks".to_string(),
                            "pretaskTimeout",
                        );
                    });
                    return;
                }
            }
        } else {
            pretask_future.await
        };
        if let Err(error) = pretask_result {
            sessions.finish_with(&run_execution_id, || {
                if matches!(error, pretask::PretaskError::Cancelled) {
                    stop_run_foreground_service();
                    run_progress::finish_run_overlay();
                    let message = sessions.stop_origin().message().to_string();
                    if let Ok(event) = logger_for_run.append(
                        run_log::RunEventKind::Cancelled,
                        runtime::RunState::Idle,
                        message.clone(),
                        None,
                        None,
                    ) {
                        let _ = app.emit("run-event", &event);
                    }
                    runtime::set_execution_result(
                        Some(&run_execution_id),
                        runtime::RunState::Idle,
                        runtime::RunResultSeverity::Info,
                        message.clone(),
                    );
                    telemetry::run_event("stopped", &message, None);
                    telemetry::run_finished("stopped");
                } else {
                    fail(&app, &logger_for_run, error.to_string(), "pretask");
                }
            });
            return;
        }
        // Pre-tasks can intentionally stop or launch the target app. Begin
        // health probing only after they finish, retaining the total time limit.
        let _supervisor = uses_android_native_display.then(|| {
            run_supervisor::SupervisorGuard::start(
                &app,
                logger_for_run.clone(),
                sessions.clone(),
                &run_execution_id,
                controller_display_id,
                max_run_duration.map(|limit| limit.saturating_sub(preparation_started.elapsed())),
            )
        });
        let creation = tokio::task::spawn_blocking(move || {
            let agent = agent::prepare_android(agent_count)
                .map_err(|error| crate::runtime::RuntimeError::Maa(error.to_string()))?;
            runtime::create_session(
                &creation_execution_id,
                &project_root,
                &resolved_for_run,
                controller_display_id,
                force_stop_target_app,
                agent.as_ref(),
                pi_env.as_ref(),
            )
        })
        .await;

        match creation {
            Ok(Ok(created)) => {
                let tasker = match sessions.begin(&run_execution_id, created.tasker, created.agent)
                {
                    Ok(tasker) => tasker,
                    Err(error) => {
                        sessions.finish_with(&run_execution_id, || {
                            fail(&app, &logger_for_run, error.to_string(), "sessionLease");
                        });
                        return;
                    }
                };
                if let Err(error) = tasker.add_context_event_sink(Box::new(focus::FocusSink::new(
                    app.clone(),
                    focus_translations.clone(),
                ))) {
                    if let Ok(event) = logger_for_run.append(
                        run_log::RunEventKind::Warning,
                        runtime::RunState::Running,
                        format!("focus notifications could not be registered: {error}"),
                        None,
                        None,
                    ) {
                        let _ = app.emit("run-event", &event);
                    }
                }
                let diagnostics = run_diagnosis::DiagSink::new(runtime::maa_debug_mode());
                if let Err(error) = tasker.add_context_event_sink(Box::new(diagnostics.clone())) {
                    if let Ok(event) = logger_for_run.append(
                        run_log::RunEventKind::Warning,
                        runtime::RunState::Running,
                        format!("run diagnosis could not be registered: {error}"),
                        None,
                        None,
                    ) {
                        let _ = app.emit("run-event", &event);
                    }
                }
                // Enabled labels keep the existing run-history UI working;
                // the full resolved-task snapshot preserves the configured
                // choices and availability state for diagnostics.
                let started_data = serde_json::json!({
                    "tasks": task_labels,
                    "taskSnapshot": task_snapshot,
                });
                if let Ok(event) = logger_for_run.append(
                    run_log::RunEventKind::Started,
                    runtime::RunState::Running,
                    "The run started".to_string(),
                    None,
                    Some(started_data),
                ) {
                    let _ = app.emit("run-event", &event);
                }
                runtime::set_execution_result(
                    Some(logger_for_run.execution_id()),
                    runtime::RunState::Running,
                    runtime::RunResultSeverity::Info,
                    String::new(),
                );
                // Foreground runs screenshot the physical display, which is
                // where the floating panel is drawn. Close the expanded panel
                // and let compositing settle before the first frame, or the
                // panel is captured as part of the game picture. The floating
                // ball keeps running: it is the only control entry point.
                #[cfg(target_os = "android")]
                if overlay_enabled {
                    let _ = call_runtime_bridge_boolean("clearRunOverlayForStart");
                }
                let run_tasker = tasker.clone();
                let task_logger = logger_for_run.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let report_progress =
                        |done: u32, total: u32, task: &crate::domain::types::ResolvedTask| {
                            run_progress::push_progress(
                                done,
                                total,
                                run_progress::task_progress_label(task),
                            );
                        };
                    runtime::run_tasks(
                        &run_tasker,
                        &tasks,
                        &base_pipeline,
                        &task_logger,
                        &diagnostics,
                        &report_progress,
                        &probe_target_app_state,
                    )
                })
                .await;
                // Whatever the outcome, the run is over: a modal dialog left
                // unconfirmed must never block the next run's queue.
                focus::clear_pending_modals();
                let outcome = match result {
                    Ok(Ok(outcome)) => outcome,
                    Ok(Err(error)) => {
                        sessions.finish_with(&run_execution_id, || {
                            fail(&app, &logger_for_run, error.to_string(), "taskExecution");
                        });
                        return;
                    }
                    Err(error) => {
                        sessions.finish_with(&run_execution_id, || {
                            fail(&app, &logger_for_run, error.to_string(), "taskWorker");
                        });
                        return;
                    }
                };
                // MaaFwApp semantics: only natural endings (completed or failed)
                // close the target app; a user stop changes nothing.
                //
                // Closing the app means tearing the display session down: the
                // target runs *on* the virtual display, so releasing the display
                // (owned by the run foreground service) is what closes it. With
                // the setting off the session — display, preview stream and target
                // app — stays alive until the user ends it from the display card.
                let should_close_target_app =
                    close_target_app_after_run && outcome.is_natural_end();
                let should_exit_app = exit_app_after_run && outcome.is_natural_end();
                let task_name = if let runtime::RunOutcome::Failed { task_name, .. } = &outcome {
                    Some(task_name.clone())
                } else {
                    None
                };
                // Why the run stopped, latched by whichever stop path fired:
                // a stop the user tapped, the duration limit, or a fatal health
                // finding. A `Stopped` outcome used to always read as a manual
                // stop even when the supervisor cut the run short.
                let stop_origin = sessions.stop_origin();
                let failure_report = match &outcome {
                    runtime::RunOutcome::Failed {
                        entry,
                        status,
                        diagnosis,
                        diagnostic_code,
                        ..
                    } => Some(telemetry::task_failure(
                        &telemetry_project,
                        entry,
                        &status.to_string(),
                        *diagnostic_code,
                        diagnosis.as_deref(),
                    )),
                    _ => None,
                };
                let (kind, state, message, data, telemetry_message, outcome_label, attachment_path) =
                    match outcome {
                        runtime::RunOutcome::Completed => {
                            let message = "The run completed".to_string();
                            (
                                run_log::RunEventKind::Completed,
                                runtime::RunState::Idle,
                                message.clone(),
                                None,
                                message,
                                "completed",
                                None,
                            )
                        }
                        runtime::RunOutcome::Stopped => {
                            let message = stop_origin.message().to_string();
                            (
                                run_log::RunEventKind::Cancelled,
                                runtime::RunState::Idle,
                                message.clone(),
                                None,
                                message,
                                stop_origin.outcome_label(),
                                None,
                            )
                        }
                        runtime::RunOutcome::Failed {
                            entry,
                            task_name: _,
                            status,
                            diagnosis,
                            diagnostic_code,
                            transitions,
                            screenshot,
                            // Already consumed by `is_natural_end()` above: a
                            // failure the user cut short is reported exactly like
                            // any other failure, only it never closes the app.
                            stopped: _,
                        } => {
                            // The screenshot was taken where the failure
                            // happened, while the picture still showed it; here
                            // it is only forwarded (sampled) to telemetry.
                            let mut attachment_path = None;
                            match screenshot {
                                Err(error) => {
                                    let _ = logger_for_run.append(
                                        run_log::RunEventKind::Failure,
                                        runtime::RunState::Running,
                                        format!(
                                            "failure screenshot could not be captured: {error}"
                                        ),
                                        None,
                                        Some(serde_json::json!({ "taskEntry": entry })),
                                    );
                                }
                                Ok(path) => {
                                    if telemetry::sample(attachment_rate) {
                                        attachment_path = Some(path);
                                    }
                                }
                            }
                            let (message, data) = runtime::task_failed_event(
                                &entry,
                                &status,
                                diagnosis.as_deref(),
                                diagnostic_code,
                                &transitions,
                            );
                            let telemetry_message = message.clone();
                            (
                                run_log::RunEventKind::Failure,
                                runtime::RunState::Idle,
                                message,
                                data,
                                telemetry_message,
                                "failed",
                                attachment_path,
                            )
                        }
                    };
                #[cfg(target_os = "android")]
                if should_exit_app {
                    EXIT_APP_PENDING.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                sessions.finish_with(&run_execution_id, || {
                    run_progress::finish_run_overlay();
                    if should_close_target_app || should_exit_app {
                        stop_run_foreground_service();
                    }
                    if let Ok(event) =
                        logger_for_run.append(kind, state, message.clone(), task_name, data)
                    {
                        let _ = app.emit("run-event", &event);
                    }
                    let attachment =
                        attachment_path.and_then(|path| path.to_str().map(str::to_string));
                    if let Some(report) = &failure_report {
                        telemetry::run_failure(report, attachment.as_deref());
                    } else {
                        telemetry::run_event(
                            outcome_label,
                            &telemetry_message,
                            attachment.as_deref(),
                        );
                    }
                    telemetry::run_finished(outcome_label);
                    let severity = if kind == run_log::RunEventKind::Failure {
                        runtime::RunResultSeverity::Error
                    } else {
                        runtime::RunResultSeverity::Info
                    };
                    runtime::set_execution_result(
                        Some(logger_for_run.execution_id()),
                        state,
                        severity,
                        message,
                    );
                    if should_exit_app {
                        if let Ok(event) = logger_for_run.append(
                            run_log::RunEventKind::Warning,
                            runtime::RunState::Idle,
                            "The app will exit after this run",
                            None,
                            Some(serde_json::json!({ "diagnostic": "appExitAfterRun" })),
                        ) {
                            let _ = app.emit("run-event", &event);
                        }
                    }
                });
                #[cfg(target_os = "android")]
                if should_exit_app {
                    tokio::spawn(async move {
                        // Keep the final run report and queued notifications
                        // useful before Kotlin tears down the process.
                        telemetry::flush(telemetry::EXIT_FLUSH_TIMEOUT);
                        if call_runtime_bridge_boolean("exitApp").is_err() {
                            log::warn!("Android did not accept the post-run app exit");
                            EXIT_APP_PENDING.store(false, std::sync::atomic::Ordering::SeqCst);
                        }
                    });
                }
            }
            Ok(Err(error)) => {
                sessions.finish_with(&run_execution_id, || {
                    fail(&app, &logger_for_run, error.to_string(), "sessionCreate");
                });
            }
            Err(error) => {
                sessions.finish_with(&run_execution_id, || {
                    fail(&app, &logger_for_run, error.to_string(), "sessionWorker");
                });
            }
        }
    });

    Ok(StartRunStatus {
        execution_id: execution_id.clone(),
        message: "The run is starting".to_string(),
        task_count,
    })
}

#[tauri::command]
async fn start_run(
    app: AppHandle,
    state: State<'_, AppState>,
    task_selection: Option<TaskRunSelection>,
) -> Result<StartRunStatus, AppError> {
    start_run_core(app, state.inner(), None, None, task_selection).await
}

#[tauri::command]
fn run_status() -> Result<runtime::RunResult, AppError> {
    Ok(runtime::run_result().unwrap_or_else(runtime::RunResult::idle))
}

/// Acknowledges one `modal` focus message from the UI, releasing the run
/// queue gate that `run_tasks` waits on.
#[tauri::command]
fn resolve_focus_modal() {
    focus::resolve_modal_ack();
}

/// Asks the active session to stop. Shared by the `stop_run` command and the
/// Android floating panel's stop button, so both go through the same lease
/// bookkeeping.
fn request_run_stop(
    app: &AppHandle,
    state: &AppState,
    execution_id: Option<String>,
) -> Result<String, AppError> {
    let requested_id = execution_id.or_else(|| {
        state
            .latest_log()
            .ok()
            .map(|logger| logger.execution_id().to_string())
    });
    if let (Some(requested), Ok(logger)) = (requested_id.as_deref(), state.latest_log()) {
        if requested != logger.execution_id() {
            return Err(AppError::Message(
                "execution id does not match the latest run".to_string(),
            ));
        }
    }
    let stopping_requested = requested_id.clone();
    if state.maa.request_stop_with(requested_id.as_deref(), || {
        if let Ok(logger) = state.latest_log() {
            if stopping_requested
                .as_deref()
                .is_none_or(|id| id == logger.execution_id())
            {
                if let Ok(event) = logger.append(
                    run_log::RunEventKind::Stopping,
                    runtime::RunState::Stopping,
                    "Stop was requested",
                    None,
                    None,
                ) {
                    let _ = app.emit("run-event", &event);
                }
            }
        }
        runtime::set_execution_result(
            stopping_requested.as_deref(),
            runtime::RunState::Stopping,
            runtime::RunResultSeverity::Info,
            "The run is stopping".to_string(),
        );
    })? {
        run_progress::set_run_overlay_phase(run_progress::RunOverlayPhase::Stopping);
        Ok("The run is stopping".to_string())
    } else {
        Ok("No run is active".to_string())
    }
}

#[tauri::command]
fn stop_run(
    app: AppHandle,
    state: State<'_, AppState>,
    execution_id: Option<String>,
) -> Result<String, AppError> {
    request_run_stop(&app, state.inner(), execution_id)
}

#[tauri::command]
async fn export_diagnostics(
    app: AppHandle,
    state: State<'_, AppState>,
    execution_id: Option<String>,
) -> Result<diagnostics::DiagnosticExport, AppError> {
    let _storage_guard = state.run_storage.lock().await;
    let logger = state.latest_log()?;
    let requested = execution_id.unwrap_or_else(|| logger.execution_id().to_string());
    if requested != logger.execution_id() {
        return Err(AppError::Message(
            "Only the latest diagnostic run can be exported in this session".to_string(),
        ));
    }
    let run_dir = logger.run_dir().to_path_buf();
    let output = run_dir.join(format!(
        "maa_tauri_android-diagnostics-{}.zip",
        run_log::sanitize(&requested)
    ));
    let source = diagnostics::platform_source();
    let collector_run_dir = run_dir.clone();
    let collection_gaps = tokio::task::spawn_blocking(move || {
        diagnostics::collect_artifacts(&source, &collector_run_dir)
    })
    .await
    .map_err(|error| AppError::Message(error.to_string()))??;
    let export = diagnostics::export_bundle(&run_dir, output, &requested, collection_gaps)?;
    if let Ok(event) = logger.append(
        run_log::RunEventKind::Completed,
        runtime::run_result()
            .map(|result| result.state)
            .unwrap_or(runtime::RunState::Idle),
        format!("Diagnostic export written: {}", export.path),
        None,
        Some(serde_json::json!({
            "status": export.manifest.status,
            "path": export.path,
            "partialReasons": export.manifest.partial_reasons,
        })),
    ) {
        let _ = app.emit("run-event", &event);
    }
    Ok(export)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LogExport {
    path: String,
    /// Display name of the copy the Android shell saved into the Downloads
    /// folder; absent when only a local archive path is available (desktop).
    #[serde(skip_serializing_if = "Option::is_none")]
    file_name: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigurationExport {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_name: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigurationImportResult {
    imported: bool,
    snapshot: Option<AppStateSnapshot>,
}

#[tauri::command]
async fn export_configuration(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<ConfigurationExport, AppError> {
    let (project, configuration) = state.project_and_configuration()?;
    let schedules = state.schedule_store()?.list()?;
    let rules = schedules
        .into_iter()
        .map(|status| status.rule)
        .collect::<Vec<_>>();
    let cache_dir = app
        .path()
        .cache_dir()
        .map_err(|error| AppError::Path(error.to_string()))?;
    let exports_dir = cache_dir.join("configuration-exports");
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
    let file_name = format!("maa_tauri_android-configuration-{stamp}.json");
    let output = exports_dir.join(&file_name);
    let output_path = output.to_string_lossy().into_owned();
    let export = tokio::task::spawn_blocking(move || -> Result<ConfigurationExport, AppError> {
        std::fs::create_dir_all(&exports_dir)?;
        let backup = configuration_backup::export_configuration(&project, &configuration, &rules);
        let bytes = configuration_backup::serialize_configuration(&backup)?;
        crate::atomic_io::write_atomic(&output, &bytes)?;
        Ok(ConfigurationExport {
            path: output_path,
            file_name: None,
        })
    })
    .await
    .map_err(|error| AppError::Message(error.to_string()))??;

    #[cfg(target_os = "android")]
    let export = {
        let mut export = export;
        let bridge_path = export.path.clone();
        export.file_name = Some(
            tokio::task::spawn_blocking(move || {
                export_configuration_via_bridge(&bridge_path, "application/json")
            })
            .await
            .map_err(|error| AppError::Message(error.to_string()))??,
        );
        export
    };
    Ok(export)
}

#[tauri::command]
async fn import_configuration(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<ConfigurationImportResult, AppError> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = (app, state);
        return Err(AppError::Message(
            "configuration import is only available on Android".to_string(),
        ));
    }

    #[cfg(target_os = "android")]
    {
        if state.maa.status() != runtime::RunState::Idle {
            return Err(AppError::Message(
                "a run is active; stop it before importing a configuration".to_string(),
            ));
        }
        let _storage_guard = state.run_storage.lock().await;
        if state.maa.status() != runtime::RunState::Idle {
            return Err(AppError::Message(
                "a run is active; stop it before importing a configuration".to_string(),
            ));
        }
        let selected = tokio::task::spawn_blocking(pick_configuration_file_via_bridge)
            .await
            .map_err(|error| AppError::Message(error.to_string()))?;
        let Some(selected) = selected? else {
            return Ok(ConfigurationImportResult {
                imported: false,
                snapshot: None,
            });
        };

        let (project, _) = state.project_and_configuration()?;
        let local_background_image = state.configuration()?.background_image;
        let parse = tokio::task::spawn_blocking(move || {
            let result = (|| {
                let metadata = std::fs::metadata(&selected)?;
                if metadata.len() > configuration_backup::MAX_IMPORT_BYTES as u64 {
                    return Err(configuration_backup::ConfigurationBackupError::TooLarge.into());
                }
                let bytes = std::fs::read(&selected)?;
                let mut backup =
                    configuration_backup::parse_import_configuration(&bytes, &project)?;
                // The image body never travels in a backup; adopting another
                // device's generated file name would create a dead reference.
                backup.configuration.background_image = local_background_image;
                normalize_configuration(&project, &mut backup.configuration);
                backup.configuration =
                    configuration_backup::remove_password_values(&project, backup.configuration);
                configuration_backup::validate_import(
                    &project,
                    &backup.configuration,
                    &backup.schedule_rules,
                )?;
                Ok::<_, AppError>((backup.configuration, backup.schedule_rules))
            })();
            let _ = std::fs::remove_file(&selected);
            result
        })
        .await
        .map_err(|error| AppError::Message(error.to_string()))?;
        let (configuration, schedule_rules) = parse?;

        state.replace_configuration_and_schedules(configuration, schedule_rules)?;
        let project = state.project()?;
        let configuration = state.configuration()?;
        sync_schedule_alarms()?;
        configure_telemetry(&project, &configuration);
        runtime::apply_debug_mode(configuration.debug_mode);
        set_virtual_display_touch_markers(configuration.show_virtual_display_touches)?;
        Ok(ConfigurationImportResult {
            imported: true,
            snapshot: Some(current_snapshot(&state)),
        })
    }
}

/// Resolves a SAF selection to a native shared-storage path for Agent use; preserves directories.
#[tauri::command]
async fn pick_option_path(kind: option_path::OptionPathKind) -> Result<Option<String>, AppError> {
    #[cfg(target_os = "android")]
    {
        let raw = tokio::task::spawn_blocking(move || pick_file_via_bridge(kind.bridge_method()))
            .await
            .map_err(|error| AppError::Message(error.to_string()))??;
        option_path::parse_picker_result(raw.as_deref()).map_err(AppError::Message)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = kind.bridge_method();
        Err(AppError::Message(
            "option path selection is only available on Android; enter a native path manually"
                .into(),
        ))
    }
}

#[tauri::command]
async fn import_background_image(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<UserConfiguration, AppError> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = (app, state);
        return Err(AppError::Message(
            "background image import is only available on Android".to_string(),
        ));
    }

    #[cfg(target_os = "android")]
    {
        if state.maa.status() != runtime::RunState::Idle {
            return Err(AppError::Message(
                "a run is active; stop it before changing the background".to_string(),
            ));
        }
        let _storage_guard = state.run_storage.lock().await;
        if state.maa.status() != runtime::RunState::Idle {
            return Err(AppError::Message(
                "a run is active; stop it before changing the background".to_string(),
            ));
        }

        let selected = tokio::task::spawn_blocking(pick_background_image_via_bridge)
            .await
            .map_err(|error| AppError::Message(error.to_string()))?;
        let Some(selected) = selected? else {
            return state.configuration();
        };

        let (project, configuration) = state.project_and_configuration()?;
        let data_root = app
            .path()
            .app_data_dir()
            .map_err(|error| AppError::Path(error.to_string()))?;
        let save_root = data_root.clone();
        let imported = tokio::task::spawn_blocking(move || {
            let result = (|| {
                if std::fs::metadata(&selected)?.len() > background_image::MAX_IMAGE_BYTES as u64 {
                    return Err(AppError::BackgroundImage(
                        background_image::BackgroundImageError::TooLarge,
                    ));
                }
                let bytes = std::fs::read(&selected)?;
                let saved = background_image::save(
                    &save_root,
                    configuration
                        .background_image
                        .as_ref()
                        .map(|image| image.revision)
                        .unwrap_or_default(),
                    &bytes,
                )?;
                let mut configuration = configuration;
                let file_name = saved.image.file_name.clone();
                configuration.background_image = Some(saved.image);
                Ok::<_, AppError>((configuration, file_name))
            })();
            let _ = std::fs::remove_file(&selected);
            result
        })
        .await
        .map_err(|error| AppError::Message(error.to_string()))?;
        let (configuration, file_name) = imported?;

        state.set_configuration(configuration.clone())?;
        tokio::task::spawn_blocking(move || {
            background_image::remove_stale_files(&data_root, Some(&file_name));
        })
        .await
        .map_err(|error| AppError::Message(error.to_string()))?;
        Ok(configuration)
    }
}

#[tauri::command]
async fn remove_background_image(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<UserConfiguration, AppError> {
    let mut configuration = state.configuration()?;
    let had_image = configuration.background_image.take().is_some();
    state.set_configuration(configuration.clone())?;

    let data_root = app
        .path()
        .app_data_dir()
        .map_err(|error| AppError::Path(error.to_string()))?;
    if had_image {
        tokio::task::spawn_blocking(move || background_image::remove(&data_root))
            .await
            .map_err(|error| AppError::Message(error.to_string()))?;
    }
    Ok(configuration)
}

#[tauri::command]
async fn read_background_image(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<tauri::ipc::Response, AppError> {
    let configuration = state.configuration()?;
    let image = configuration
        .background_image
        .ok_or_else(|| AppError::Message("No background image is configured".to_string()))?;
    let data_root = app
        .path()
        .app_data_dir()
        .map_err(|error| AppError::Path(error.to_string()))?;
    let bytes = tokio::task::spawn_blocking(move || background_image::read(&data_root, &image))
        .await
        .map_err(|error| AppError::Message(error.to_string()))??;
    Ok(tauri::ipc::Response::new(bytes))
}

#[cfg(target_os = "android")]
fn export_configuration_via_bridge(path: &str, mime: &str) -> Result<String, AppError> {
    export_file_via_bridge(path, mime)
}

#[cfg(target_os = "android")]
fn export_file_via_bridge(path: &str, mime: &str) -> Result<String, AppError> {
    let bridge_class =
        runtime::runtime_bridge_class().map_err(|error| AppError::Message(error.to_string()))?;
    let vm = runtime::java_vm()
        .ok_or_else(|| AppError::Message("Java runtime is not initialized".to_string()))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let java_path = env
        .new_string(path)
        .map_err(|error| AppError::Message(error.to_string()))?;
    let java_mime = env
        .new_string(mime)
        .map_err(|error| AppError::Message(error.to_string()))?;
    let name = env
        .call_static_method(
            bridge_class,
            "exportFile",
            "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
            &[
                jni::objects::JValue::Object(&java_path),
                jni::objects::JValue::Object(&java_mime),
            ],
        )
        .map_err(|error| {
            let _ = env.exception_clear();
            AppError::Message(error.to_string())
        })?
        .l()
        .map_err(|error| AppError::Message(error.to_string()))?;
    if name.is_null() {
        return Err(AppError::Message(
            "could not export the configuration on this device".to_string(),
        ));
    }
    let name = jni::objects::JString::from(name);
    let name = env
        .get_string(&name)
        .map_err(|error| AppError::Message(error.to_string()))?
        .to_string_lossy()
        .into_owned();
    Ok(name)
}

#[cfg(target_os = "android")]
fn pick_configuration_file_via_bridge() -> Result<Option<String>, AppError> {
    let raw = pick_file_via_bridge("pickConfigurationFile")?;
    configuration_backup::parse_picker_result(raw.as_deref()).map_err(AppError::from)
}

#[cfg(target_os = "android")]
fn pick_background_image_via_bridge() -> Result<Option<String>, AppError> {
    pick_file_via_bridge("pickImageFile")
}

#[cfg(target_os = "android")]
fn pick_file_via_bridge(method: &'static str) -> Result<Option<String>, AppError> {
    let bridge_class =
        runtime::runtime_bridge_class().map_err(|error| AppError::Message(error.to_string()))?;
    let vm = runtime::java_vm()
        .ok_or_else(|| AppError::Message("Java runtime is not initialized".to_string()))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let object = env
        .call_static_method(bridge_class, method, "()Ljava/lang/String;", &[])
        .map_err(|error| {
            let _ = env.exception_clear();
            AppError::Message(error.to_string())
        })?
        .l()
        .map_err(|error| AppError::Message(error.to_string()))?;
    if object.is_null() {
        return Ok(None);
    }
    let value = jni::objects::JString::from(object);
    let value = env
        .get_string(&value)
        .map_err(|error| AppError::Message(error.to_string()))?
        .to_string_lossy()
        .into_owned();
    Ok(Some(value))
}

/// The Android shell copies the archive into the system Downloads collection
/// (no storage permission needed on API 29+) and opens the system share sheet,
/// mirroring the MaaFwApp log export: save locally or share, one tap each.
#[cfg(target_os = "android")]
fn export_log_archive_via_bridge(path: &str) -> Result<String, AppError> {
    let bridge_class =
        runtime::runtime_bridge_class().map_err(|error| AppError::Message(error.to_string()))?;
    let vm = runtime::java_vm()
        .ok_or_else(|| AppError::Message("Java runtime is not initialized".to_string()))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| AppError::Message(error.to_string()))?;
    let java_path = env
        .new_string(path)
        .map_err(|error| AppError::Message(error.to_string()))?;
    let java_object: jni::objects::JObject = java_path.into();
    let name = env
        .call_static_method(
            bridge_class,
            "exportLogs",
            "(Ljava/lang/String;)Ljava/lang/String;",
            &[jni::objects::JValue::Object(&java_object)],
        )
        .map_err(|error| {
            let _ = env.exception_clear();
            AppError::Message(error.to_string())
        })?
        .l()
        .map_err(|error| AppError::Message(error.to_string()))?;
    if name.is_null() {
        return Err(AppError::Message(
            "could not export the log archive on this device".to_string(),
        ));
    }
    let name = jni::objects::JString::from(name);
    let name = env
        .get_string(&name)
        .map_err(|error| AppError::Message(error.to_string()))?
        .to_string_lossy()
        .into_owned();
    Ok(name)
}

/// Packs every log source into one staged archive. Shared by the WebView
/// command and the floating panel's export button, so both produce the same
/// archive.
async fn build_log_archive(app: &AppHandle, state: &AppState) -> Result<PathBuf, AppError> {
    // The export can stay pending across WebView route changes; serialize
    // archive creation so two callers cannot race on the same staging path if
    // an embedder, an automation, or the floating panel issues a second
    // request.
    let _export_guard = state.log_export.lock().await;
    let cache_dir = app
        .path()
        .cache_dir()
        .map_err(|error| AppError::Path(error.to_string()))?;
    let exports_dir = cache_dir.join("log-exports");
    let app_log_dir = app
        .path()
        .app_log_dir()
        .map_err(|error| AppError::Path(error.to_string()))?;
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| AppError::Path(error.to_string()))?;
    let roots = vec![
        diagnostics::LogExportRoot {
            entry: "logs/app".to_string(),
            path: app_log_dir,
        },
        diagnostics::LogExportRoot {
            entry: "logs/maa".to_string(),
            path: data_dir.join("maa-logs"),
        },
    ];
    let snapshots = match state.project_and_configuration() {
        Ok((project, configuration)) => Some(diagnostics::LogExportSnapshots {
            project,
            configuration,
        }),
        Err(_) => None,
    };
    let runs_dir = state.runs_dir().ok();
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    let output = exports_dir.join(log_export_file_name(timestamp, Uuid::new_v4()));
    let archive = tokio::task::spawn_blocking(move || {
        let source = diagnostics::log_export_source();
        diagnostics::export_log_archive(&source, &roots, snapshots, runs_dir.as_deref(), output)
    })
    .await
    .map_err(|error| AppError::Message(error.to_string()))??;
    Ok(archive)
}

/// Copies a staged archive into the system Downloads collection and opens the
/// share sheet, off the calling thread. Returns the display name of the saved
/// copy.
#[cfg(target_os = "android")]
async fn export_archive_to_downloads(path: String) -> Result<String, AppError> {
    tokio::task::spawn_blocking(move || export_log_archive_via_bridge(&path))
        .await
        .map_err(|error| AppError::Message(error.to_string()))?
}

#[tauri::command]
async fn export_logs(app: AppHandle, state: State<'_, AppState>) -> Result<LogExport, AppError> {
    let archive = build_log_archive(&app, state.inner()).await?;
    let path = archive.to_string_lossy().into_owned();
    #[cfg(target_os = "android")]
    let file_name = Some(export_archive_to_downloads(path.clone()).await?);
    #[cfg(not(target_os = "android"))]
    let file_name: Option<String> = None;
    Ok(LogExport { path, file_name })
}

fn log_export_file_name(timestamp: u128, export_id: Uuid) -> String {
    format!("maa_tauri_android-logs-{timestamp}-{export_id}.zip")
}

#[tauri::command]
async fn capture_manual_screenshot(
    app: AppHandle,
    state: State<'_, AppState>,
    execution_id: Option<String>,
) -> Result<ManualScreenshot, AppError> {
    let _storage_guard = state.run_storage.lock().await;
    let logger = state.latest_log()?;
    let requested = execution_id.unwrap_or_else(|| logger.execution_id().to_string());
    if requested != logger.execution_id() {
        return Err(AppError::Message(
            "Only the latest run can be captured in this session".to_string(),
        ));
    }
    let run_dir = logger.run_dir().to_path_buf();
    let display_id = runtime::active_display_id();
    let path = tokio::task::spawn_blocking(move || {
        let source = diagnostics::platform_source();
        diagnostics::capture_manual_screenshot(&source, display_id, &run_dir)
    })
    .await
    .map_err(|error| AppError::Message(error.to_string()))??;
    if let Ok(event) = logger.append(
        run_log::RunEventKind::Screenshot,
        runtime::run_result()
            .map(|result| result.state)
            .unwrap_or(runtime::RunState::Idle),
        format!("Manual screenshot saved: {}", path.display()),
        None,
        Some(serde_json::json!({ "path": path.to_string_lossy() })),
    ) {
        let _ = app.emit("run-event", &event);
    }
    Ok(ManualScreenshot {
        execution_id: logger.execution_id().to_string(),
        path: path.to_string_lossy().into_owned(),
    })
}

#[tauri::command]
fn restart_app(app: AppHandle) -> Result<(), AppError> {
    // Tauri's `restart` only respawns the current binary, which works on
    // desktop; on Android the relaunch must go through the Kotlin bridge.
    #[cfg(target_os = "android")]
    {
        let _ = &app;
        runtime::restart_app()?;
        Ok(())
    }
    #[cfg(not(target_os = "android"))]
    {
        app.restart();
    }
}

#[tauri::command]
fn release_startup_splash() -> Result<(), AppError> {
    #[cfg(target_os = "android")]
    {
        runtime::release_startup_splash()?;
    }

    #[cfg(not(target_os = "android"))]
    {}
    Ok(())
}

#[tauri::command]
async fn clear_diagnostic_data(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<ClearedDiagnostics, AppError> {
    let _storage_guard = state.run_storage.lock().await;
    if state.maa.status() != runtime::RunState::Idle {
        return Err(AppError::Message(
            "Diagnostics cannot be cleared while a run is active".to_string(),
        ));
    }
    let runs_dir = state.runs_dir()?;
    let cleanup_runs_dir = runs_dir.clone();
    let deleted_run_count =
        tokio::task::spawn_blocking(move || diagnostics::clear_run_directories(&cleanup_runs_dir))
            .await
            .map_err(|error| AppError::Message(error.to_string()))??;
    if let Some(maa_log_dir) = runtime::maa_log_dir().map(Path::to_path_buf) {
        let cleanup_maa_log_dir = maa_log_dir;
        tokio::task::spawn_blocking(move || diagnostics::clear_dir_contents(&cleanup_maa_log_dir))
            .await
            .map_err(|error| AppError::Message(error.to_string()))??;
        // MaaFramework keeps a stream open on the deleted log file; setting
        // the log directory again makes it recreate a fresh `maafw.log`.
        runtime::reconfigure_maa_logging();
    }
    let app_log_dir = app
        .path()
        .app_log_dir()
        .map_err(|error| AppError::Path(error.to_string()))?;
    let cleanup_app_log_dir = app_log_dir;
    tokio::task::spawn_blocking(move || diagnostics::clear_dir_contents(&cleanup_app_log_dir))
        .await
        .map_err(|error| AppError::Message(error.to_string()))??;
    // The log plugin keeps the active file handle open and only reopens on
    // rotation (~1 MiB) or restart, so a bounded amount of logs written after
    // this point may be lost until then; an app restart fully resolves it.
    state.clear_latest_log();
    runtime::clear_run_result();
    Ok(ClearedDiagnostics {
        deleted_run_count,
        runs_dir: runs_dir.to_string_lossy().into_owned(),
    })
}

#[tauri::command]
fn list_run_history(
    state: State<'_, AppState>,
) -> Result<Vec<run_history::RunHistoryEntry>, AppError> {
    Ok(run_history::list(&state.runs_dir()?))
}

#[tauri::command]
fn read_run_history(
    state: State<'_, AppState>,
    execution_id: String,
) -> Result<Vec<run_log::RunEvent>, AppError> {
    Ok(run_history::read(&state.runs_dir()?, &execution_id)?)
}

#[tauri::command]
async fn delete_run_history(
    state: State<'_, AppState>,
    execution_id: String,
) -> Result<bool, AppError> {
    let runs_dir = state.runs_dir()?;
    // Holding the storage lock closes the race against a starting run:
    // `start_run_core` sets `latest_log` while still holding this lock, so a
    // run that is about to write history is always seen as active here.
    let _storage_guard = state.run_storage.lock().await;
    let latest = state.latest_log().ok();
    if run_history::is_active_run(
        latest.as_deref().map(|logger| logger.execution_id()),
        state.maa.status(),
        &execution_id,
    ) {
        return Err(AppError::Message(
            "cannot delete the running record".to_string(),
        ));
    }
    Ok(run_history::delete(&runs_dir, &execution_id)?)
}

#[tauri::command]
async fn cleanup_run_history(
    state: State<'_, AppState>,
    keep_days: Option<u32>,
) -> Result<usize, AppError> {
    let runs_dir = state.runs_dir()?;
    let latest = state.latest_log().ok();
    let latest_execution_id = latest
        .as_deref()
        .map(|logger| logger.execution_id().to_string());
    let status = state.maa.status();
    let _storage_guard = state.run_storage.lock().await;
    Ok(run_history::cleanup(
        &runs_dir,
        keep_days.unwrap_or(run_history::DEFAULT_KEEP_DAYS),
        |execution_id| {
            run_history::is_active_run(latest_execution_id.as_deref(), status, execution_id)
        },
    )?)
}

#[derive(Debug, thiserror::Error)]
enum AppError {
    #[error("project has not been loaded")]
    NoProject,
    #[error("{0}")]
    Message(String),
    #[error("{0}")]
    ProjectLoad(#[from] serde_json::Error),
    #[error("{0}")]
    Project(#[from] domain::loader::ProjectError),
    #[error("{0}")]
    Resolver(#[from] ResolverError),
    #[error("{0}")]
    Persistence(#[from] PersistenceError),
    #[error("{0}")]
    Path(String),
    #[error("{0}")]
    Runtime(#[from] runtime::RuntimeError),
    #[error("{0}")]
    RunLog(#[from] run_log::RunLogError),
    #[error("{0}")]
    RunHistory(#[from] run_history::RunHistoryError),
    #[error("{0}")]
    Diagnostic(#[from] diagnostics::DiagnosticError),
    #[error("{0}")]
    Schedule(#[from] schedule::ScheduleError),
    #[error("{0}")]
    BackgroundImage(#[from] background_image::BackgroundImageError),
    #[error("{0}")]
    Backup(#[from] configuration_backup::ConfigurationBackupError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl serde::Serialize for AppError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::types::{
        ControllerDefinition, ProjectMetadata, ResourceDefinition, TaskDefinition,
    };

    #[test]
    fn smart_resolution_warning_only_applies_to_background_runs() {
        let hazards = runtime::DisplayHazards {
            smart_resolution: true,
            adb_input_restricted: false,
            eye_protection_source: None,
        };

        assert!(should_warn_smart_resolution(false, Some(&hazards)));
        assert!(!should_warn_smart_resolution(true, Some(&hazards)));
        assert!(!should_warn_smart_resolution(false, None));
    }

    #[test]
    fn snapshot_serializes_configuration_recovery_for_the_frontend() {
        let snapshot = AppStateSnapshot {
            project: None,
            configuration: UserConfiguration::default(),
            project_path: None,
            welcome_revision: 0,
            versions: version::VersionInfo::new(version::environment()),
            configuration_recovery: Some(ConfigurationRecovery {
                kind: persistence::ConfigurationRecoveryKind::ResetToDefault,
                reason: persistence::ConfigurationRecoveryReason::Secret,
            }),
        };

        let value = serde_json::to_value(snapshot).expect("snapshot should serialize");
        assert_eq!(
            value.get("configurationRecovery"),
            Some(&serde_json::json!({
                "kind": "resetToDefault",
                "reason": "secret",
            }))
        );
    }

    fn resolved_task(
        instance_id: &str,
        enabled: bool,
        unavailable_reason: Option<&str>,
    ) -> crate::domain::types::ResolvedTask {
        crate::domain::types::ResolvedTask {
            task: crate::domain::types::TaskDefinition {
                name: instance_id.to_string(),
                label: instance_id.to_string(),
                entry: instance_id.to_string(),
                description: None,
                groups: Vec::new(),
                controllers: Vec::new(),
                resources: Vec::new(),
                options: Vec::new(),
                pipeline_override: serde_json::Value::Null,
                default_check: true,
                icon: None,
            },
            configured: Some(ConfiguredTask {
                instance_id: instance_id.to_string(),
                task_name: instance_id.to_string(),
                enabled,
                option_values: BTreeMap::new(),
                custom_label: None,
            }),
            enabled,
            unavailable_reason: unavailable_reason.map(str::to_string),
            pipeline_override: serde_json::Value::Null,
        }
    }

    fn selection(instance_id: &str, mode: TaskRunSelectionMode) -> TaskRunSelection {
        TaskRunSelection {
            run_configuration_id: "default".to_string(),
            instance_id: instance_id.to_string(),
            mode,
        }
    }

    #[test]
    fn log_export_names_include_a_unique_suffix() {
        let first = log_export_file_name(1791621977044, Uuid::new_v4());
        let second = log_export_file_name(1791621977044, Uuid::new_v4());

        assert!(first.starts_with("maa_tauri_android-logs-1791621977044-"));
        assert!(first.ends_with(".zip"));
        assert_ne!(first, second);
    }

    fn selected_ids(tasks: &[crate::domain::types::ResolvedTask]) -> Vec<&str> {
        tasks
            .iter()
            .map(|task| task.configured.as_ref().unwrap().instance_id.as_str())
            .collect()
    }

    fn project() -> Project {
        Project {
            root: "/fixtures".to_string(),
            interface_version: 2,
            name: "fixture".to_string(),
            label: "Fixture".to_string(),
            version: None,
            language: "zh_cn".to_string(),
            languages: Vec::new(),
            controllers: Vec::new(),
            resources: Vec::new(),
            groups: Vec::new(),
            setting_sections: Vec::new(),
            tasks: Vec::new(),
            options: BTreeMap::new(),
            pretasks: Vec::new(),
            global_options: Vec::new(),
            presets: Vec::new(),
            agents: Vec::new(),
            metadata: ProjectMetadata::default(),
        }
    }

    fn task(name: &str, groups: &[&str], default_check: bool) -> TaskDefinition {
        TaskDefinition {
            name: name.to_string(),
            label: name.to_string(),
            entry: name.to_string(),
            description: None,
            groups: groups.iter().map(|group| group.to_string()).collect(),
            controllers: Vec::new(),
            resources: Vec::new(),
            options: Vec::new(),
            pipeline_override: serde_json::Value::Null,
            default_check,
            icon: None,
        }
    }

    fn configured(task_name: &str, enabled: bool) -> ConfiguredTask {
        ConfiguredTask {
            instance_id: format!("{task_name}:configured"),
            task_name: task_name.to_string(),
            enabled,
            option_values: BTreeMap::new(),
            custom_label: None,
        }
    }

    fn update_project() -> Project {
        let mut project = project();
        project.controllers = vec![ControllerDefinition {
            name: "Android".to_string(),
            label: "Android".to_string(),
            controller_type: "adb".to_string(),
            spec: Default::default(),
            raw: serde_json::Value::Null,
        }];
        project.resources = vec![ResourceDefinition {
            name: "Global".to_string(),
            label: "Global".to_string(),
            description: None,
            paths: Vec::new(),
            controllers: Vec::new(),
            options: Vec::new(),
            hash: None,
            raw: serde_json::Value::Null,
        }];
        project
    }

    fn initialized_configuration(tasks: Vec<ConfiguredTask>) -> UserConfiguration {
        let mut configuration = UserConfiguration::default();
        configuration.initialized = true;
        configuration.active_resource = Some("Global".to_string());
        configuration.active_run_configuration_id = Some("run".to_string());
        configuration.run_configurations = vec![RunConfiguration {
            id: "run".to_string(),
            name: "Default".to_string(),
            tasks,
        }];
        configuration
    }

    fn configured_task_names(configuration: &UserConfiguration) -> Vec<&str> {
        configuration.run_configurations[0]
            .tasks
            .iter()
            .map(|task| task.task_name.as_str())
            .collect()
    }

    #[test]
    fn normalization_initializes_pretasks_and_preserves_disabled_options() {
        let mut project = project();
        project.pretasks.push(domain::types::PretaskDefinition {
            name: "prepare".into(),
            explicit_name: Some("prepare".into()),
            label: "Prepare".into(),
            exec: "tool".into(),
            args: vec![],
            description: None,
            icon: None,
            controllers: vec![],
            resources: vec![],
            options: vec![],
        });
        let mut configuration = UserConfiguration::default();
        normalize_configuration(&project, &mut configuration);
        assert!(configuration.pretask_values["prepare"].enabled);
        configuration
            .pretask_values
            .get_mut("prepare")
            .unwrap()
            .enabled = false;
        configuration
            .pretask_values
            .insert("removed".into(), Default::default());
        normalize_configuration(&project, &mut configuration);
        assert!(!configuration.pretask_values["prepare"].enabled);
        assert!(!configuration.pretask_values.contains_key("removed"));
    }

    #[test]
    fn applying_a_preset_keeps_the_preset_order_instead_of_the_import_order() {
        let mut project = project();
        project.tasks = ["AndroidOpenGame", "SellProduct", "DailyRewards"]
            .iter()
            .map(|name| crate::domain::types::TaskDefinition {
                name: name.to_string(),
                label: name.to_string(),
                entry: name.to_string(),
                description: None,
                groups: Vec::new(),
                controllers: Vec::new(),
                resources: Vec::new(),
                options: Vec::new(),
                pipeline_override: serde_json::Value::Null,
                default_check: false,
                icon: None,
            })
            .collect();
        let preset = ConfigurationTemplate {
            pretasks: None,
            name: "DailyFull".to_string(),
            label: "Daily".to_string(),
            description: None,
            icon: None,
            tasks: vec![
                crate::domain::types::TemplateTask {
                    task_name: "DailyRewards".to_string(),
                    enabled: true,
                    option: BTreeMap::new(),
                    label: "DailyRewards".to_string(),
                },
                crate::domain::types::TemplateTask {
                    task_name: "AndroidOpenGame".to_string(),
                    enabled: true,
                    option: BTreeMap::new(),
                    label: "Start the game".to_string(),
                },
            ],
        };
        let existing = vec![ConfiguredTask {
            instance_id: "kept-instance".to_string(),
            task_name: "AndroidOpenGame".to_string(),
            enabled: true,
            option_values: BTreeMap::new(),
            custom_label: None,
        }];

        let tasks = configuration_tasks_from_preset(&project, &preset, &existing);

        let names: Vec<&str> = tasks.iter().map(|task| task.task_name.as_str()).collect();
        // Preset order first, then the tasks the preset never mentions.
        assert_eq!(
            names,
            vec!["DailyRewards", "AndroidOpenGame", "SellProduct"]
        );
        // A reused instance id keeps the per-task UI state attached.
        let game = tasks
            .iter()
            .find(|task| task.task_name == "AndroidOpenGame")
            .expect("the game task should survive");
        assert_eq!(game.instance_id, "kept-instance");
        assert_eq!(game.custom_label.as_deref(), Some("Start the game"));
        // Tasks left out of the preset fall back to their own default check.
        assert!(!tasks[2].enabled);
    }

    #[test]
    fn resource_update_adds_new_tasks_that_share_a_configured_group() {
        let mut project = update_project();
        project.tasks = vec![
            task("Daily", &["Daily"], true),
            task("Other", &["Other"], true),
        ];
        let mut configuration = initialized_configuration(vec![configured("Daily", true)]);

        normalize_configuration(&project, &mut configuration);

        let mut updated_project = project;
        updated_project
            .tasks
            .insert(1, task("NewDaily", &["Daily"], true));
        normalize_configuration(&updated_project, &mut configuration);
        assert_eq!(configured_task_names(&configuration), ["Daily", "NewDaily"]);
        assert!(configuration.run_configurations[0].tasks[1].enabled);

        normalize_configuration(&updated_project, &mut configuration);
        assert_eq!(configured_task_names(&configuration), ["Daily", "NewDaily"]);
    }

    #[test]
    fn renamed_tasks_inherit_the_missing_task_group_position() {
        let mut project = update_project();
        project.tasks = vec![
            task("LegacyDaily", &["Daily"], true),
            task("Other", &["Other"], true),
        ];
        let mut configuration = initialized_configuration(vec![configured("LegacyDaily", true)]);
        normalize_configuration(&project, &mut configuration);

        project.tasks = vec![task("CurrentDaily", &["Daily"], true)];
        normalize_configuration(&project, &mut configuration);

        assert_eq!(
            configured_task_names(&configuration),
            ["CurrentDaily", "LegacyDaily"]
        );
        assert!(configuration.run_configurations[0].tasks[0].enabled);
    }

    #[test]
    fn group_adoption_respects_interface_defaults_and_availability() {
        let mut project = update_project();
        project.tasks = vec![
            task("Daily", &["Daily"], false),
            task("Limited", &["Limited"], false),
        ];
        let mut configuration = initialized_configuration(vec![
            configured("Daily", false),
            configured("Limited", true),
        ]);
        normalize_configuration(&project, &mut configuration);

        let mut unavailable = task("UnavailableDaily", &["Limited"], true);
        unavailable.resources = vec!["Desktop".to_string()];
        project.tasks = vec![
            project.tasks[0].clone(),
            task("ExtraDaily", &["Daily"], true),
            project.tasks[1].clone(),
            unavailable,
        ];
        normalize_configuration(&project, &mut configuration);

        let tasks = &configuration.run_configurations[0].tasks;
        assert_eq!(
            configured_task_names(&configuration),
            ["Daily", "ExtraDaily", "Limited"]
        );
        assert!(!tasks[1].enabled);
        assert!(!tasks
            .iter()
            .any(|task| task.task_name == "UnavailableDaily"));
        assert!(configuration.task_groups.contains_key("UnavailableDaily"));
    }

    #[test]
    fn existing_configurations_get_a_one_time_same_group_upgrade() {
        let mut project = update_project();
        project.tasks = vec![
            task("Daily", &["Daily"], true),
            task("NewDaily", &["Daily"], true),
            task("Other", &["Other"], true),
        ];
        let mut configuration = initialized_configuration(vec![configured("Daily", true)]);

        normalize_configuration(&project, &mut configuration);

        assert_eq!(configured_task_names(&configuration), ["Daily", "NewDaily"]);
    }

    #[test]
    fn set_configuration_publishes_after_a_successful_save() {
        let root = std::env::temp_dir().join(format!("mta-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let state = AppState::default();
        state.set_project(None, project());
        let path = root.join("configuration.json");
        *state.store.write().expect("store lock poisoned") =
            Some(UserConfigurationStore::new(path.clone()));

        let configuration = UserConfiguration::default();
        state.set_configuration(configuration.clone()).unwrap();

        assert_eq!(state.configuration().unwrap(), configuration);
        assert!(path.is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn set_configuration_failure_keeps_the_previous_configuration() {
        let root = std::env::temp_dir().join(format!("mta-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let state = AppState::default();
        state.set_project(None, project());
        let path = root.join("configuration.json");
        *state.store.write().expect("store lock poisoned") =
            Some(UserConfigurationStore::new(path.clone()));
        let configuration = UserConfiguration::default();
        state.set_configuration(configuration.clone()).unwrap();

        let blocker = root.join("not-a-directory");
        std::fs::write(&blocker, b"blocked").unwrap();
        *state.store.write().expect("store lock poisoned") = Some(UserConfigurationStore::new(
            blocker.join("configuration.json"),
        ));

        let error = state
            .set_configuration(UserConfiguration::default())
            .unwrap_err();
        assert!(matches!(error, PersistenceError::CreateDirectory { .. }));
        assert_eq!(state.configuration().unwrap(), configuration);
        assert!(path.is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_schedule_replacement_rolls_configuration_back() {
        let root = std::env::temp_dir().join(format!("mta-config-backup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let state = AppState::default();
        let mut project = project();
        use crate::domain::types::{
            InputFieldDefinition, InputType, OptionApplicability, OptionDefinition, PipelineType,
        };
        project.options.insert(
            "local-secret".into(),
            OptionDefinition::Input {
                name: "local-secret".into(),
                label: "Local secret".into(),
                description: None,
                inputs: vec![InputFieldDefinition {
                    name: "password".into(),
                    label: "Password".into(),
                    description: None,
                    placeholder: None,
                    default: None,
                    pipeline_type: PipelineType::String,
                    verify: None,
                    pattern_message: None,
                    password: true,
                    input_type: InputType::Text,
                }],
                pipeline_override: serde_json::Value::Null,
                icon: None,
                applicability: OptionApplicability {
                    controllers: Vec::new(),
                    resources: Vec::new(),
                },
            },
        );
        state.set_project(None, project.clone());
        let path = root.join("configuration.json");
        *state.store.write().expect("store lock poisoned") =
            Some(UserConfigurationStore::new(path.clone()));
        state.set_schedule_data_dir(root.clone());

        let original_rule = crate::schedule::ScheduleRule {
            id: "original".to_string(),
            name: "Original".to_string(),
            enabled: true,
            auto_start: false,
            run_configuration_id: "original-run".to_string(),
            force_start: false,
            trigger: crate::schedule::ScheduleTrigger::FixedTime {
                days: vec![1, 2],
                times: vec!["09:00".to_string()],
            },
        };
        state
            .schedule_store()
            .unwrap()
            .save(original_rule.clone())
            .unwrap();
        let mut original = UserConfiguration {
            initialized: true,
            close_target_app_after_run: false,
            ..UserConfiguration::default()
        };
        original.global_option_values.insert(
            "local-secret".into(),
            crate::domain::types::OptionValue::Inputs {
                values: std::collections::BTreeMap::from([(
                    "password".into(),
                    "test-only-original".into(),
                )]),
            },
        );
        state.set_configuration(original.clone()).unwrap();

        let imported = UserConfiguration {
            initialized: true,
            close_target_app_after_run: true,
            ..UserConfiguration::default()
        };
        let imported_rule = crate::schedule::ScheduleRule {
            id: "imported".to_string(),
            name: "Imported".to_string(),
            enabled: false,
            auto_start: false,
            run_configuration_id: "imported-run".to_string(),
            force_start: false,
            trigger: crate::schedule::ScheduleTrigger::FixedTime {
                days: vec![3],
                times: vec!["10:30".to_string()],
            },
        };

        let blocker = root.join("blocked-schedules");
        std::fs::write(&blocker, b"blocked").unwrap();
        state.set_schedule_data_dir(blocker.join("data"));

        let error = state
            .replace_configuration_and_schedules(imported, vec![imported_rule])
            .unwrap_err();
        assert!(matches!(error, AppError::Schedule(_)));

        assert_eq!(state.configuration().unwrap(), original);
        let restored = UserConfigurationStore::new(path)
            .load(&project)
            .unwrap()
            .configuration;
        assert_eq!(restored, original);
        state.set_schedule_data_dir(root.clone());
        let rules: Vec<_> = state
            .schedule_store()
            .unwrap()
            .list()
            .unwrap()
            .into_iter()
            .map(|status| status.rule)
            .collect();
        assert_eq!(rules, vec![original_rule]);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn project_asset_path_allows_images_inside_the_project() {
        let root = std::env::temp_dir().join(format!("mta-asset-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("images")).unwrap();
        std::fs::write(root.join("images/example.png"), b"png").unwrap();

        let asset = project_asset_path(&root, "images/example.png").unwrap();
        assert!(asset.ends_with("images/example.png"));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn startup_tasks_without_selection_keeps_only_runnable_tasks() {
        let tasks = vec![
            resolved_task("first", true, None),
            resolved_task("disabled", false, None),
            resolved_task("unavailable", true, Some("wrong resource")),
            resolved_task("last", true, None),
        ];

        let selected = startup_tasks(&tasks, None).unwrap();

        assert_eq!(selected_ids(&selected), ["first", "last"]);
    }

    #[test]
    fn startup_tasks_can_run_only_the_selected_instance() {
        let tasks = vec![
            resolved_task("first", true, None),
            resolved_task("selected", true, None),
            resolved_task("last", true, None),
        ];

        let selected = startup_tasks(
            &tasks,
            Some(&selection("selected", TaskRunSelectionMode::Current)),
        )
        .unwrap();

        assert_eq!(selected_ids(&selected), ["selected"]);
    }

    #[test]
    fn startup_tasks_can_run_the_selected_instance_and_later_runnable_tasks() {
        let tasks = vec![
            resolved_task("first", true, None),
            resolved_task("selected", true, None),
            resolved_task("disabled", false, None),
            resolved_task("unavailable", true, Some("wrong resource")),
            resolved_task("last", true, None),
        ];

        let selected = startup_tasks(
            &tasks,
            Some(&selection(
                "selected",
                TaskRunSelectionMode::CurrentAndFollowing,
            )),
        )
        .unwrap();

        assert_eq!(selected_ids(&selected), ["selected", "last"]);
    }

    #[test]
    fn startup_tasks_reject_missing_or_unrunnable_selections() {
        let tasks = vec![
            resolved_task("disabled", false, None),
            resolved_task("unavailable", true, Some("wrong resource")),
        ];

        let missing = startup_tasks(
            &tasks,
            Some(&selection("missing", TaskRunSelectionMode::Current)),
        );
        let disabled = startup_tasks(
            &tasks,
            Some(&selection("disabled", TaskRunSelectionMode::Current)),
        );
        let unavailable = startup_tasks(
            &tasks,
            Some(&selection(
                "unavailable",
                TaskRunSelectionMode::CurrentAndFollowing,
            )),
        );

        assert!(missing.is_err());
        assert!(disabled.is_err());
        assert!(unavailable.is_err());
    }

    #[test]
    fn task_run_selection_parses_camel_case_ipc_payload() {
        let selection: TaskRunSelection = serde_json::from_str(
            r#"{
                "runConfigurationId": "default",
                "instanceId": "task-2",
                "mode": "currentAndFollowing"
            }"#,
        )
        .unwrap();

        assert_eq!(selection.run_configuration_id, "default");
        assert_eq!(selection.instance_id, "task-2");
        assert!(matches!(
            selection.mode,
            TaskRunSelectionMode::CurrentAndFollowing
        ));
    }

    #[test]
    fn project_asset_path_rejects_unsafe_and_non_image_paths() {
        let root = std::env::temp_dir().join(format!("mta-asset-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("images")).unwrap();
        std::fs::write(root.join("images/example.png"), b"png").unwrap();

        assert!(project_asset_path(&root, "images/example.txt").is_err());
        assert!(project_asset_path(&root, "/images/example.png").is_err());
        assert!(project_asset_path(&root, "../images/example.png").is_err());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn project_text_path_reads_only_files_inside_the_project() {
        let root = std::env::temp_dir().join(format!("mta-text-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("locale")).unwrap();
        std::fs::write(root.join("locale/interface.jsonc"), "{\"name\":\"x\"}").unwrap();

        let path = project_text_path(&root, "locale/interface.jsonc").unwrap();
        assert!(path.ends_with("locale/interface.jsonc"));
        assert!(project_text_path(&root, "./locale/interface.jsonc")
            .unwrap()
            .ends_with("locale/interface.jsonc"));
        assert!(project_text_path(&root, "locale/../locale/interface.jsonc")
            .unwrap()
            .ends_with("locale/interface.jsonc"));
        assert!(project_text_path(&root, "").is_err());
        assert!(project_text_path(&root, "/etc/passwd").is_err());
        assert!(project_text_path(&root, "../outside.json").is_err());
        assert!(project_text_path(&root, "locale/../../outside.json").is_err());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn project_text_path_rejects_symlinks_escaping_the_project() {
        let root = std::env::temp_dir().join(format!("mta-text-link-{}", uuid::Uuid::new_v4()));
        let outside =
            std::env::temp_dir().join(format!("mta-text-outside-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("interface.json")).unwrap();

        assert!(project_text_path(&root, "interface.json").is_err());

        std::fs::remove_file(root.join("interface.json")).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_file(outside).unwrap();
    }

    #[test]
    fn scoped_project_text_rejects_missing_oversized_and_non_utf8_files() {
        let root = std::env::temp_dir().join(format!("mta-text-read-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();

        assert!(read_scoped_project_text(&root, "missing.json").is_err());

        let oversized = root.join("oversized.json");
        std::fs::File::create(&oversized)
            .unwrap()
            .set_len(MAX_PROJECT_TEXT_BYTES as u64 + 1)
            .unwrap();
        assert!(read_scoped_project_text(&root, "oversized.json").is_err());
        std::fs::remove_file(&oversized).unwrap();

        std::fs::write(root.join("invalid.json"), [0xff, 0xfe]).unwrap();
        assert!(read_scoped_project_text(&root, "invalid.json").is_err());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn batched_project_text_reads_keep_per_path_results() {
        let root = std::env::temp_dir().join(format!("mta-text-batch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("interface.json"), "{\"name\":\"x\"}").unwrap();

        let results = read_scoped_project_texts(
            &root,
            &[
                "interface.json".to_string(),
                "missing.json".to_string(),
                "../outside.json".to_string(),
            ],
        );

        assert_eq!(
            results[0],
            ProjectTextRead {
                path: "interface.json".to_string(),
                text: Some("{\"name\":\"x\"}".to_string()),
                error: None,
            }
        );
        assert!(results[0].text.is_some());
        assert!(results[1].error.is_some());
        assert!(results[2].error.is_some());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn telemetry_defaults_on_for_first_install_only() {
        let project = project();
        let mut first_install = UserConfiguration::default();
        normalize_configuration(&project, &mut first_install);
        assert!(first_install.telemetry_enabled);

        let mut persisted = UserConfiguration::default();
        persisted.initialized = true;
        persisted.telemetry_enabled = false;
        normalize_configuration(&project, &mut persisted);
        assert!(!persisted.telemetry_enabled);
    }

    #[test]
    fn normalize_configuration_clears_invalid_background_references() {
        let project = project();
        let mut configuration = UserConfiguration::default();
        configuration.background_image = Some(crate::domain::types::BackgroundImage {
            file_name: "../background.png".to_string(),
            revision: 1,
        });

        normalize_configuration(&project, &mut configuration);

        assert_eq!(configuration.background_image, None);
    }

    #[test]
    fn normalize_configuration_switches_incompatible_resource_to_first_compatible() {
        let mut project = project();
        let active_controller = project.controllers[0].name.clone();
        let mut win_only = project.resources[0].clone();
        win_only.name = "Windows".to_string();
        win_only.controllers = vec!["Win32".to_string()];

        let mut android_res = project.resources[0].clone();
        android_res.name = "Android".to_string();
        android_res.controllers = vec![active_controller];

        project.resources = vec![win_only, android_res];

        let mut configuration = UserConfiguration::default();
        configuration.active_resource = Some("Windows".to_string());
        normalize_configuration(&project, &mut configuration);
        assert_eq!(configuration.active_resource.as_deref(), Some("Android"));

        // When no resource supports the active controller, clear the selection.
        project.resources.retain(|res| res.name == "Windows");
        normalize_configuration(&project, &mut configuration);
        assert_eq!(configuration.active_resource, None);
    }

    #[test]
    fn native_preparation_update_parses_camel_case_json() {
        let update: NativePreparationUpdate = serde_json::from_str(
            r#"{
                "status": "running",
                "stage": "installingProject",
                "projectReady": true,
                "engineReady": false,
                "projectRoot": "/data/pi",
                "progress": {
                    "phase": "extracting",
                    "copiedBytes": 100,
                    "totalArchiveBytes": 100,
                    "extractedEntries": 2,
                    "totalEntries": 4,
                    "currentFile": "interface.json"
                }
            }"#,
        )
        .unwrap();

        assert_eq!(update.stage, "installingProject");
        assert!(update.project_ready);
        assert_eq!(update.project_root.as_deref(), Some("/data/pi"));
        let progress = update.progress.unwrap();
        assert_eq!(progress.phase, "extracting");
        assert_eq!(progress.extracted_entries, 2);
        assert_eq!(progress.current_file.as_deref(), Some("interface.json"));
    }

    #[test]
    fn later_native_preparation_updates_preserve_ui_readiness() {
        let mut current = PreparationState::default();
        current.revision = 8;
        current.ui_ready = true;
        current.project_root = Some("/data/pi".to_string());
        let update = NativePreparationUpdate {
            status: "running".to_string(),
            stage: "loadingRuntimeLibraries".to_string(),
            project_ready: true,
            engine_ready: false,
            project_root: None,
            progress: None,
            error: None,
        };

        apply_native_preparation(&mut current, update);

        assert_eq!(current.revision, 9);
        assert!(current.ui_ready);
        assert!(current.project_ready);
        assert_eq!(current.project_root.as_deref(), Some("/data/pi"));
    }

    #[test]
    fn ui_ready_survives_post_project_engine_failure() {
        let mut current = PreparationState::default();
        current.project_ready = true;
        current.stage = "loadingRuntimeLibraries".to_string();
        current.error = Some("library failed".to_string());

        apply_preparation_ui_ready(&mut current).unwrap();

        assert_eq!(current.status, "failed");
        assert_eq!(current.stage, "loadingRuntimeLibraries");
        assert!(current.project_ready);
        assert!(current.ui_ready);
        assert!(!current.engine_ready);
        assert_eq!(current.error.as_deref(), Some("library failed"));
    }

    #[test]
    fn pre_project_failure_still_blocks_ui_readiness() {
        let mut current = PreparationState::default();
        current.error = Some("extract failed".to_string());

        let error = apply_preparation_ui_ready(&mut current).unwrap_err();

        assert_eq!(error, "extract failed");
        assert!(!current.project_ready);
        assert!(!current.ui_ready);
        assert_eq!(current.status, "idle");
    }

    #[test]
    fn failed_native_engine_update_preserves_project_ui() {
        let mut current = PreparationState::default();
        current.project_ready = true;
        current.ui_ready = true;
        current.project_root = Some("/data/pi".to_string());
        let update = NativePreparationUpdate {
            status: "failed".to_string(),
            stage: "loadingRuntimeLibraries".to_string(),
            project_ready: true,
            engine_ready: false,
            project_root: None,
            progress: None,
            error: Some("library failed".to_string()),
        };

        apply_native_preparation(&mut current, update);

        assert_eq!(current.status, "failed");
        assert!(current.project_ready);
        assert!(current.ui_ready);
        assert!(!current.engine_ready);
        assert_eq!(current.project_root.as_deref(), Some("/data/pi"));
        assert_eq!(current.error.as_deref(), Some("library failed"));
    }

    #[test]
    fn engine_ready_native_update_maps_to_ready_status() {
        let mut current = PreparationState::default();
        let update = NativePreparationUpdate {
            status: "running".to_string(),
            stage: "engineReady".to_string(),
            project_ready: true,
            engine_ready: true,
            project_root: Some("/data/pi".to_string()),
            progress: None,
            error: None,
        };

        apply_native_preparation(&mut current, update);

        assert_eq!(current.status, "ready");
        assert_eq!(current.stage, "engineReady");
        assert!(current.engine_ready);
    }

    #[test]
    fn retry_reset_clears_preparation_and_advances_revision() {
        let mut current = PreparationState {
            revision: 8,
            status: "failed".to_string(),
            stage: "loadingRuntimeLibraries".to_string(),
            project_ready: true,
            ui_ready: true,
            engine_ready: true,
            project_root: Some("/data/pi".to_string()),
            progress: Some(PreparationProgress {
                phase: "extracting".to_string(),
                copied_bytes: 100,
                total_archive_bytes: 100,
                extracted_entries: 2,
                total_entries: 4,
                current_file: Some("interface.json".to_string()),
            }),
            error: Some("extract failed".to_string()),
        };

        reset_preparation_for_retry(&mut current);

        assert_eq!(current.revision, 9);
        assert_eq!(current.status, "running");
        assert_eq!(current.stage, "retrying");
        assert!(!current.project_ready);
        assert!(!current.ui_ready);
        assert!(!current.engine_ready);
        assert_eq!(current.project_root, None);
        assert_eq!(current.progress, None);
        assert_eq!(current.error, None);
    }

    #[test]
    fn normalize_configuration_preserves_welcome_fingerprint() {
        let mut project = project();
        project.metadata.welcome_fingerprint = Some("project".to_string());
        let mut configuration = UserConfiguration::default();
        configuration.welcome_fingerprint = Some("acknowledged".to_string());

        normalize_configuration(&project, &mut configuration);

        assert_eq!(
            configuration.welcome_fingerprint.as_deref(),
            Some("acknowledged")
        );
    }

    #[test]
    #[cfg(not(target_os = "android"))]
    fn privileged_actions_are_unsupported_off_android() {
        assert!(matches!(
            request_privileged_access(),
            Err(AppError::Message(message)) if message.contains("only be requested on Android")
        ));
        assert!(matches!(
            open_shizuku(),
            Err(AppError::Message(message)) if message.contains("only be opened on Android")
        ));
    }

    #[test]
    fn pip_requests_validate_geometry_and_serialize_the_jni_contract() {
        let mut request = VirtualDisplayPipRequest {
            display_id: None,
            viewing: false,
            eligible: true,
            width: 1280,
            height: 720,
            source_rect: Some(VirtualDisplayPipRect {
                left: 10,
                top: 20,
                right: 110,
                bottom: 80,
            }),
        };
        assert!(validate_pip_request(&request).is_ok());
        let payload = serde_json::to_value(&request).unwrap();
        assert_eq!(payload["sourceRect"]["left"], 10);
        assert!(payload.get("unavailableLabel").is_none());
        request.width = 0;
        assert!(validate_pip_request(&request).is_err());
        request.eligible = false;
        assert!(validate_pip_request(&request).is_ok());
        request.source_rect.as_mut().unwrap().right = 10;
        assert!(validate_pip_request(&request).is_err());
        request.source_rect.as_mut().unwrap().left = -1;
        assert!(validate_pip_request(&request).is_err());
        request.source_rect = None;
        assert!(validate_pip_request(&request).is_ok());
        assert!(
            serde_json::from_value::<VirtualDisplayPipRequest>(serde_json::json!({
                "eligible": "yes", "width": 1280, "height": 720,
                "sourceRect": null
            }))
            .is_err()
        );
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn pip_updates_are_safe_on_desktop_and_reject_invalid_input() {
        assert!(update_virtual_display_pip(VirtualDisplayPipRequest {
            display_id: None,
            viewing: false,
            eligible: false,
            width: 0,
            height: 0,
            source_rect: None,
        })
        .is_ok());
        assert!(update_virtual_display_pip(VirtualDisplayPipRequest {
            display_id: None,
            viewing: false,
            eligible: true,
            width: -1,
            height: 720,
            source_rect: None,
        })
        .is_err());
    }

    #[test]
    #[cfg(not(target_os = "android"))]
    fn virtual_display_actions_are_unsupported_off_android() {
        assert!(matches!(
            start_virtual_display(None, None, None),
            Err(AppError::Message(message)) if message.contains("only be started on Android")
        ));
        assert!(matches!(
            stop_virtual_display(),
            Err(AppError::Message(message)) if message.contains("only be stopped on Android")
        ));
    }

    #[test]
    #[cfg(not(target_os = "android"))]
    fn virtual_display_status_is_inactive_off_android() {
        let status = virtual_display_status().expect("the desktop status is available");
        assert!(!status.active);
        assert_eq!(status.display_id, -1);
        assert_eq!(status.width, 0);
        assert_eq!(status.height, 0);
        assert_eq!(status.frame_count, 0);
    }

    #[test]
    #[cfg(not(target_os = "android"))]
    fn virtual_display_touch_is_unavailable_when_the_display_is_inactive() {
        let status = virtual_display_status().expect("the desktop status is available");
        assert!(matches!(
            virtual_display_touch(12, 6, 0, 0, 15),
            Err(AppError::Message(message)) if message == "The virtual display is not active"
        ));
        assert!(matches!(
            virtual_display_back(),
            Err(AppError::Message(message)) if message == "The virtual display is not active"
        ));
        assert!(validate_virtual_display_touch(&status, 6, 0, 0, 15).is_err());
    }

    #[test]
    fn virtual_display_status_parses_capabilities_without_confusing_flag_spaces() {
        assert!(parse_virtual_display_status(&[1, 2]).is_err());
        assert!(parse_virtual_display_status(&[1, 2, 720, 1280, 0])
            .unwrap()
            .capabilities
            .is_none());
        assert!(parse_virtual_display_status(&[0, -1, 0, 0, 0, 1, 0, 0, 0])
            .unwrap()
            .capabilities
            .is_none());
        assert!(
            parse_virtual_display_status(&[1, 2, 720, 1280, 0, -1, -1, -1, -1])
                .unwrap()
                .capabilities
                .is_none()
        );
        for (tier, requested, effective, group, compatible) in [
            (0, 1 << 11, 1 << 8, 2, false),
            (0, 1 << 11, 1 << 8, 0, true),
            (1, 0, 0, 0, true),
            (0, 0, 0, -1, false),
        ] {
            let status = parse_virtual_display_status(&[
                1, 2, 720, 1280, 3, tier, requested, effective, group,
            ])
            .unwrap();
            let caps = status.capabilities.unwrap();
            assert_eq!(caps.compatibility_mode, compatible);
            assert_eq!(caps.effective_flags, effective);
            assert_eq!(caps.requested_flags, requested);
        }
    }

    #[test]
    fn virtual_display_back_is_valid_before_dispatch() {
        let status = VirtualDisplayStatus {
            active: true,
            display_id: 12,
            width: 1280,
            height: 720,
            frame_count: 0,
            capabilities: None,
        };
        assert!(validate_virtual_display_back(&status).is_ok());

        let inactive = VirtualDisplayStatus {
            active: false,
            ..status
        };
        assert!(matches!(
            validate_virtual_display_back(&inactive),
            Err(AppError::Message(message)) if message == "The virtual display is not active"
        ));
    }

    #[test]
    fn virtual_display_touch_rejects_invalid_commands() {
        let status = VirtualDisplayStatus {
            active: true,
            display_id: 12,
            width: 1280,
            height: 720,
            frame_count: 0,
            capabilities: None,
        };

        assert!(validate_virtual_display_touch(&status, 9, 0, 0, 15).is_err());
        assert!(validate_virtual_display_touch(&status, 6, 0, 0, -1).is_err());
        assert!(validate_virtual_display_touch(&status, 6, 0, 0, 16).is_err());
        assert!(validate_virtual_display_touch(&status, 6, -1, 0, 15).is_err());
        assert!(validate_virtual_display_touch(&status, 6, 1280, 0, 15).is_err());
        assert!(validate_virtual_display_touch(&status, 6, 0, 720, 15).is_err());
        assert!(validate_virtual_display_touch(&status, 6, 1279, 719, 15).is_ok());
    }

    #[test]
    fn virtual_display_touch_rejections_are_actionable() {
        assert_eq!(
            virtual_display_touch_rejection_message(-4),
            "Android rejected the virtual display touch injection"
        );
        assert_eq!(
            virtual_display_touch_rejection_message(-7),
            "The privileged control service is unavailable for virtual display touch"
        );
        assert_eq!(
            virtual_display_touch_rejection_message(-99),
            "The virtual display touch command failed with result -99"
        );
    }

    #[test]
    fn virtual_display_dimensions_follow_the_configured_orientation() {
        assert_eq!(virtual_display_dimensions(false), (1280, 720));
        assert_eq!(virtual_display_dimensions(true), (720, 1280));
    }

    #[test]
    fn virtual_display_geometry_decides_whether_a_run_can_reuse_it() {
        let status = VirtualDisplayStatus {
            active: true,
            display_id: 12,
            width: 1280,
            height: 720,
            frame_count: 8,
            capabilities: None,
        };
        assert!(virtual_display_matches_geometry(&status, 1280, 720));

        let inactive = VirtualDisplayStatus {
            active: false,
            ..status
        };
        assert!(!virtual_display_matches_geometry(&inactive, 1280, 720));

        let rotated = VirtualDisplayStatus {
            width: 720,
            height: 1280,
            ..inactive
        };
        assert!(!virtual_display_matches_geometry(&rotated, 1280, 720));
    }

    #[test]
    fn virtual_display_touch_markers_are_parsed_in_field_groups() {
        let markers = parse_virtual_display_touch_markers(&[11, 24, 48, 0, 15, 12, 96, 120, 5, 0])
            .expect("complete marker data is available");

        assert_eq!(markers.len(), 2);
        assert_eq!(markers[0].id, 11);
        assert_eq!(markers[0].x, 24);
        assert_eq!(markers[0].y, 48);
        assert_eq!(markers[0].action, 0);
        assert_eq!(markers[0].contact, 15);
        assert_eq!(markers[1].action, 5);
    }

    #[test]
    fn incomplete_virtual_display_touch_markers_are_rejected() {
        assert!(matches!(
            parse_virtual_display_touch_markers(&[11, 24, 48, 0]),
            Err(AppError::Message(message))
                if message == "The virtual display touch marker data is incomplete"
        ));
    }

    #[test]
    fn virtual_display_rejection_names_the_missing_precondition() {
        assert_eq!(
            virtual_display_rejection_message(
                2,
                "Shizuku permission is required",
                PrivilegedBackend::Shizuku
            ),
            "Shizuku permission has not been granted; grant MaaTauriAndroid access in Shizuku, then try again"
        );
        assert_eq!(
            virtual_display_rejection_message(
                1,
                "Shizuku is unavailable",
                PrivilegedBackend::Shizuku
            ),
            "Shizuku is unavailable; install or start Shizuku, then try again"
        );
        assert_eq!(
            virtual_display_rejection_message(
                4,
                "The privileged control unit disconnected",
                PrivilegedBackend::Shizuku
            ),
            "The privileged control service disconnected; restart Shizuku and reopen the app, then try again"
        );
        assert_eq!(
            virtual_display_rejection_message(
                5,
                "The privileged control unit failed to start",
                PrivilegedBackend::Shizuku
            ),
            "The privileged control unit failed to start; check Shizuku and the app logs, then try again"
        );
        assert_eq!(
            virtual_display_rejection_message(
                3,
                "The privileged control unit is connected",
                PrivilegedBackend::Shizuku
            ),
            "The privileged control service rejected the virtual display"
        );

        assert_eq!(
            virtual_display_rejection_message(
                4,
                "The privileged control unit disconnected",
                PrivilegedBackend::Root
            ),
            "The root control service disconnected; request root access again, then try again"
        );
        assert_eq!(
            virtual_display_rejection_message(
                5,
                "The privileged control unit failed to start",
                PrivilegedBackend::Root
            ),
            "The privileged control unit failed to start; check the root prompt and the app logs, then try again"
        );
    }

    #[test]
    fn privileged_backend_values_are_normalized() {
        assert_eq!(
            PrivilegedBackend::parse("shizuku"),
            PrivilegedBackend::Shizuku
        );
        assert_eq!(PrivilegedBackend::parse("root"), PrivilegedBackend::Root);
        assert_eq!(
            PrivilegedBackend::parse("unknown"),
            PrivilegedBackend::Shizuku
        );
        assert_eq!(PrivilegedBackend::Root.as_str(), "root");
    }

    // A cold start reports "not granted" before its asynchronous request
    // lands; only a requestable state must ask for the grant instead of
    // refusing the start.
    #[test]
    fn only_a_reachable_ungranted_backend_is_asked_for_a_grant() {
        // Shizuku down, disconnected, or failed: a prompt cannot fix it.
        assert!(!backend_needs_grant(PrivilegedBackend::Shizuku, 1));
        assert!(!backend_needs_grant(PrivilegedBackend::Shizuku, 4));
        assert!(!backend_needs_grant(PrivilegedBackend::Shizuku, 5));
        // Still coming up: the grant may already be in flight.
        assert!(!backend_needs_grant(PrivilegedBackend::Shizuku, 0));
        // Running but not granted, and the connected case nobody asks about.
        assert!(backend_needs_grant(PrivilegedBackend::Shizuku, 2));
        assert!(!backend_needs_grant(PrivilegedBackend::Shizuku, 3));
        // Root cold start and its explicit "not connected" snapshot.
        assert!(backend_needs_grant(PrivilegedBackend::Root, 0));
        assert!(backend_needs_grant(PrivilegedBackend::Root, 4));
        // Root unavailable (su denied) or failed: asking again is pointless.
        assert!(!backend_needs_grant(PrivilegedBackend::Root, 1));
        assert!(!backend_needs_grant(PrivilegedBackend::Root, 5));
        assert!(!backend_needs_grant(PrivilegedBackend::Root, 3));
    }
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_initializeSecretBridge(
    env: *mut std::ffi::c_void,
    class: *mut std::ffi::c_void,
) -> jni::sys::jboolean {
    let Ok(mut env) = (unsafe { jni::JNIEnv::from_raw(env.cast()) }) else {
        eprintln!("Could not initialize the JNI environment for the secret bridge");
        return false.into();
    };
    let runtime_bridge_class = unsafe { jni::objects::JClass::from_raw(class.cast()) };
    if let Err(error) = runtime::initialize_secret_bridge(&mut env, &runtime_bridge_class) {
        eprintln!("Failed to initialize the secret bridge: {error}");
        return false.into();
    }
    true.into()
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_reportPreparationState(
    env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    state_json: *mut std::ffi::c_void,
) {
    let Ok(mut environment) = (unsafe { jni::JNIEnv::from_raw(env.cast()) }) else {
        return;
    };
    let raw_state = unsafe { jni::objects::JObject::from_raw(state_json.cast()) };
    let java_state = jni::objects::JString::from(raw_state);
    let Ok(state_json) = environment.get_string(&java_state) else {
        eprintln!("Failed to read the native preparation state");
        return;
    };
    let state_json = state_json.to_string_lossy().into_owned();
    match serde_json::from_str::<NativePreparationUpdate>(&state_json) {
        Ok(update) => report_native_preparation(update),
        Err(error) => eprintln!("Could not parse the native preparation state: {error}"),
    }
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_nativePinNcnnOpenMp(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) -> jni::sys::jboolean {
    match ncnn_openmp::pin_current_thread() {
        Ok(()) => {
            log::info!("Pinned NCNN OpenMP runtime on mta-app-preparation");
            true.into()
        }
        Err(error) => {
            log::warn!("Could not register the NCNN OpenMP root thread: {error}");
            false.into()
        }
    }
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_configureScreen(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    width: std::os::raw::c_int,
    height: std::os::raw::c_int,
) {
    runtime::configure_screen(width, height);
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_setActiveDisplay(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    display_id: std::os::raw::c_int,
) {
    runtime::set_active_display(display_id);
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_setControlState(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    state: std::os::raw::c_int,
) {
    let root_backend = runtime::privileged_backend() == "root";
    let message = match state {
        1 if root_backend => "The root control unit is unavailable".to_string(),
        2 if root_backend => "Root permission is required".to_string(),
        1 => "Shizuku is unavailable".to_string(),
        2 => "Shizuku permission is required".to_string(),
        3 => "The privileged control unit is connected".to_string(),
        4 => "The privileged control unit disconnected".to_string(),
        5 => "The privileged control unit failed to start".to_string(),
        _ => "The privileged control unit is starting".to_string(),
    };
    runtime::set_control_state(state as i64, message);
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_privilegedControlState(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    runtime::control_state().0 as std::os::raw::c_int
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_reportServiceDeathForensics(
    env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    reason: *mut std::ffi::c_void,
    log_dump: *mut std::ffi::c_void,
) {
    let Ok(mut environment) = (unsafe { jni::JNIEnv::from_raw(env.cast()) }) else {
        return;
    };
    let reason =
        jni::objects::JString::from(unsafe { jni::objects::JObject::from_raw(reason.cast()) });
    let Ok(reason) = environment.get_string(&reason) else {
        eprintln!("Failed to read the service death reason");
        return;
    };
    let log_dump =
        jni::objects::JString::from(unsafe { jni::objects::JObject::from_raw(log_dump.cast()) });
    let Ok(log_dump) = environment.get_string(&log_dump) else {
        eprintln!("Failed to read the service death log dump");
        return;
    };
    report_service_death_forensics(&reason.to_string_lossy(), &log_dump.to_string_lossy());
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_reportControlServiceLost(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) {
    // The callback runs on Android's main thread; stopping a tasker can block,
    // so hand the failure path to Tauri's blocking pool.
    let _ = tauri::async_runtime::spawn_blocking(report_control_service_lost);
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_setPrivilegedBackend(
    env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    backend: *mut std::ffi::c_void,
) {
    if let Ok(mut env) = unsafe { jni::JNIEnv::from_raw(env.cast()) } {
        let raw_backend = unsafe { jni::objects::JObject::from_raw(backend.cast()) };
        let backend = jni::objects::JString::from(raw_backend);
        match env.get_string(&backend) {
            Ok(backend) => {
                let backend = backend.to_string_lossy().into_owned();
                runtime::set_privileged_backend(&backend);
            }
            Err(error) => eprintln!("Failed to read the privileged backend: {error}"),
        };
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(
            tauri_plugin_log::Builder::new()
                .targets([
                    Target::new(TargetKind::Stdout),
                    Target::new(TargetKind::LogDir {
                        file_name: Some(run_log::APPLICATION_LOG_FILE_STEM.to_string()),
                    }),
                ])
                // The fern dispatch gate is fixed at build time, so it stays at
                // the loosest level; the user-facing debug switch tightens the
                // effective level at runtime via `log::set_max_level` (see
                // `runtime::apply_debug_mode`).
                .level(log::LevelFilter::Debug)
                .max_file_size(1_000_000)
                .rotation_strategy(RotationStrategy::KeepSome(3))
                .timezone_strategy(TimezoneStrategy::UseLocal)
                .build(),
        )
        .manage(AppState::default())
        .manage(update::UpdateState::default())
        .invoke_handler(tauri::generate_handler![
            bootstrap,
            prepare_app,
            get_preparation_status,
            retry_preparation,
            window_insets,
            display_hazards,
            enable_adb_input,
            open_developer_settings,
            overlay_permission_status,
            request_overlay_permission,
            load_project,
            read_project_image,
            read_project_text,
            read_project_texts,
            save_configuration,
            apply_preset,
            resolve_current,
            reset_task_parameters,
            privileged_status,
            get_privileged_backend,
            get_enabled_privileged_backends,
            set_privileged_backend,
            request_privileged_access,
            open_shizuku,
            start_virtual_display,
            stop_virtual_display,
            virtual_display_status,
            virtual_display_stream,
            set_virtual_display_landscape,
            update_virtual_display_pip,
            virtual_display_touch,
            virtual_display_back,
            set_virtual_display_touch_markers,
            start_run,
            run_status,
            stop_run,
            resolve_focus_modal,
            export_diagnostics,
            export_logs,
            capture_manual_screenshot,
            clear_diagnostic_data,
            reinstall_resources,
            restart_app,
            release_startup_splash,
            list_run_history,
            read_run_history,
            delete_run_history,
            cleanup_run_history,
            list_schedule_rules,
            save_schedule_rule,
            delete_schedule_rule,
            set_schedule_rule_enabled,
            get_schedule_status,
            schedule_health,
            open_autostart_settings,
            request_battery_optimization_exemption,
            request_exact_alarm_permission,
            request_schedule_notification_permission,
            export_configuration,
            import_configuration,
            import_background_image,
            pick_option_path,
            remove_background_image,
            read_background_image,
            update::update_get_credential_status,
            update::update_validate_credential,
            update::update_validate_github_token,
            update::update_get_release_notes,
            update::update_mark_release_notes_read,
            update::update_get_status,
            update::update_check,
            update::update_resolve,
            update::update_cancel,
            update::update_install,
            update::update_get_prefs,
            update::update_set_prefs
        ])
        .setup(|app| {
            let state = app.state::<AppState>();
            install_panic_reporter();
            let root = app
                .path()
                .app_data_dir()
                .map_err(|error| AppError::Path(error.to_string()))?;
            state.set_runs_dir(root.join("runs"));
            state.set_schedule_data_dir(root.clone());
            #[cfg(target_os = "android")]
            {
                let _ = APP_HANDLE.set(app.handle().clone());
            }
            let maa_log_dir = root.join("maa-logs");
            runtime::set_maa_log_dir(maa_log_dir);
            // The plugin registered its logger at the loosest level; info stays
            // the default until bootstrap applies the stored debug switch.
            runtime::apply_debug_mode(false);
            if let Ok(dirs) = update::resolve_dirs(app.handle()) {
                let update_state = app.state::<update::UpdateState>().inner().clone();
                tauri::async_runtime::spawn_blocking(move || {
                    update_state.load_prefs(&dirs);
                });
            }
            // Plugins are initialized before `setup` runs, so the banner below is
            // the first record both log targets receive.
            log::info!("{}", version::banner(version::environment().as_ref()));
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, event| {
            if let tauri::RunEvent::Exit = event {
                telemetry::flush(telemetry::EXIT_FLUSH_TIMEOUT);
                cleanup_virtual_display_on_exit();
            }
        });
}

/// Tauri's log plugin writes to the app log file; the default panic hook does
/// not. Keep the original hook so stdout still receives the normal panic trace.
fn install_panic_reporter() {
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(message) = info.payload().downcast_ref::<&str>() {
            (*message).to_string()
        } else if let Some(message) = info.payload().downcast_ref::<String>() {
            message.clone()
        } else {
            "unknown panic payload".to_string()
        };
        let location = info
            .location()
            .map(|location| location.to_string())
            .unwrap_or_else(|| "unknown location".to_string());
        log::error!("Rust panic at {location}: {payload}");
        previous_hook(info);
    }));
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_isAppReady(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) -> jni::sys::jboolean {
    android_app_handle().is_some().into()
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_isProjectReady(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) -> jni::sys::jboolean {
    let Some(app) = android_app_handle() else {
        return false.into();
    };
    let state = app.state::<AppState>();
    if let Err(error) =
        tauri::async_runtime::block_on(ensure_background_project(app, state.inner()))
    {
        log::error!("Could not prepare the background project: {error}");
        return false.into();
    }
    state.project().is_ok().into()
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_isEngineReady(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) -> jni::sys::jboolean {
    preparation_state().engine_ready.into()
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_isPreparationFailed(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) -> jni::sys::jboolean {
    matches!(preparation_state().status.as_str(), "failed").into()
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_scheduleRulesJson(
    env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) -> *mut std::ffi::c_void {
    let Some(app) = android_app_handle() else {
        return std::ptr::null_mut();
    };
    let rules = app.state::<AppState>().schedule_store().and_then(|store| {
        store
            .list()
            .and_then(|rules| serde_json::to_string(&rules).map_err(schedule::ScheduleError::from))
            .map_err(AppError::from)
    });
    match rules {
        Ok(rules) => match unsafe { jni::JNIEnv::from_raw(env.cast()) } {
            Ok(mut environment) => match environment.new_string(rules) {
                Ok(value) => value.into_raw().cast(),
                Err(_) => std::ptr::null_mut(),
            },
            Err(_) => std::ptr::null_mut(),
        },
        Err(_) => std::ptr::null_mut(),
    }
}

#[cfg(target_os = "android")]
async fn ensure_background_project(app: &AppHandle, state: &AppState) -> Result<(), AppError> {
    if state.project().is_ok() {
        return Ok(());
    }
    let _preparation_guard = state.preparation_task.lock().await;
    if state.project().is_ok() {
        return Ok(());
    }
    let root = wait_for_native_project(std::time::Duration::from_secs(120))?;
    match bootstrap_snapshot(app, state, Some(&root)).await {
        Ok(_) => {
            mark_preparation_ui_ready().map_err(AppError::Message)?;
            Ok(())
        }
        Err(error) => {
            mark_preparation_failed(error.to_string());
            Err(error)
        }
    }
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_requestRunStop(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    // The floating panel's stop button. Returns 1 once the session accepted
    // the request, mirroring `stop_run`; the panel shows its own "stopping"
    // state from the pushed snapshot rather than from this result.
    let Some(app) = android_app_handle() else {
        return 0;
    };
    let state = app.state::<AppState>();
    i32::from(request_run_stop(&app, state.inner(), None).is_ok())
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_nativeExportRunLogs(
    env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) -> *mut std::ffi::c_void {
    // The floating panel's export button. While a foreground run covers the
    // screen the WebView is unreachable, so the panel asks Rust to pack the
    // archive and hand it to the shell's Downloads/share path in one hop.
    // Called from the panel's worker thread, never the main one: packing is a
    // blocking zip write. Returns the saved display name, or null on failure.
    let Some(app) = android_app_handle() else {
        return std::ptr::null_mut();
    };
    let state = app.state::<AppState>();
    let exported = tauri::async_runtime::block_on(async {
        let archive = build_log_archive(&app, state.inner()).await?;
        export_archive_to_downloads(archive.to_string_lossy().into_owned()).await
    });
    let name = match exported {
        Ok(name) => name,
        Err(error) => {
            log::warn!("Could not export the run logs from the floating panel: {error}");
            return std::ptr::null_mut();
        }
    };
    match unsafe { jni::JNIEnv::from_raw(env.cast()) } {
        Ok(mut environment) => match environment.new_string(name) {
            Ok(value) => value.into_raw().cast(),
            Err(_) => std::ptr::null_mut(),
        },
        Err(_) => std::ptr::null_mut(),
    }
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_recordScheduleForegroundServiceDenied(
    env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    rule_id: *mut std::ffi::c_void,
    scheduled_time_ms: std::os::raw::c_long,
) -> std::os::raw::c_int {
    let Some(app) = android_app_handle() else {
        return 0;
    };
    let Ok(mut environment) = (unsafe { jni::JNIEnv::from_raw(env.cast()) }) else {
        return 0;
    };
    let raw_rule_id = unsafe { jni::objects::JObject::from_raw(rule_id.cast()) };
    let java_rule_id = jni::objects::JString::from(raw_rule_id);
    let Ok(rule_id) = environment.get_string(&java_rule_id) else {
        return 0;
    };
    let rule_id = rule_id.to_string_lossy().into_owned();
    let state = app.state::<AppState>();
    let recorded = state.schedule_store().and_then(|store| {
        store
            .record_trigger(schedule::ScheduleTriggerLogEntry {
                rule_id,
                scheduled_epoch_ms: scheduled_time_ms,
                actual_epoch_ms: chrono::Local::now().timestamp_millis(),
                result: schedule::ScheduleTriggerResult::ForegroundServiceDenied,
                detail: Some("Android rejected the schedule foreground service".to_string()),
            })
            .map_err(AppError::from)
    });
    if recorded.is_ok() {
        notify_schedule_not_started(&app, "Android rejected the schedule foreground service");
    }
    i32::from(recorded.is_ok())
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_recordMissedSchedule(
    env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    rule_id: *mut std::ffi::c_void,
    scheduled_at_ms: jni::sys::jlong,
    rebooted: jni::sys::jboolean,
) -> jni::sys::jint {
    let Some(app) = android_app_handle() else {
        return 0;
    };
    let Ok(mut env) = (unsafe { jni::JNIEnv::from_raw(env.cast()) }) else {
        return 0;
    };
    let id = unsafe { jni::objects::JString::from_raw(rule_id.cast()) };
    let Ok(id) = env.get_string(&id) else {
        return 0;
    };
    let id = id.to_string_lossy().into_owned();
    let state = app.state::<AppState>();
    let result = state.schedule_store().and_then(|store| {
        store
            .record_missed(&id, scheduled_at_ms, rebooted != 0)
            .map_err(AppError::from)
    });
    match result {
        Ok(true) => {
            notify_schedule_not_started(&app, &format!("Alarm for {id} at {scheduled_at_ms} was not delivered within 10 minutes; restarted after scheduled time: {}", rebooted != 0));
            1
        }
        Ok(false) => 1,
        Err(error) => {
            log::warn!("could not persist missed alarm: {error}");
            0
        }
    }
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_top_natsuu_mta_RuntimeBridge_startScheduledRun(
    env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    rule_id: *mut std::ffi::c_void,
    scheduled_time_ms: std::os::raw::c_long,
) -> std::os::raw::c_int {
    let Some(app) = android_app_handle() else {
        return 0;
    };
    let Ok(mut environment) = (unsafe { jni::JNIEnv::from_raw(env.cast()) }) else {
        return 0;
    };
    let raw_rule_id = unsafe { jni::objects::JObject::from_raw(rule_id.cast()) };
    let java_rule_id = jni::objects::JString::from(raw_rule_id);
    let Ok(rule_id) = environment.get_string(&java_rule_id) else {
        return 0;
    };
    let rule_id = rule_id.to_string_lossy().into_owned();
    let state = app.state::<AppState>();
    let Ok(store) = state.schedule_store() else {
        return 0;
    };
    let Ok(Some(rule)) = store.find(&rule_id) else {
        return 0;
    };
    if !rule.enabled {
        return 1;
    }
    match store.claim_trigger(&rule_id, scheduled_time_ms) {
        Ok(true) => {}
        Ok(false) => return 1,
        Err(error) => {
            log::warn!("could not verify schedule delivery identity: {error}");
            return 0;
        }
    }
    // Refuse before anything is stopped or launched: with the backend down the
    // preempt below would only kill the live run and then fail to start, and
    // the later failure would be reported as a lock screen or launch problem
    // instead of the missing backend. A reachable but ungranted backend is
    // asked first so a Root cold start is not misjudged as unauthorized. The
    // stored trigger entry carries the real cause for the schedule page.
    if let Some(blocker) = privileged_backend_blocker_for_start() {
        let _ = store.record_trigger(schedule::ScheduleTriggerLogEntry {
            rule_id,
            scheduled_epoch_ms: scheduled_time_ms,
            actual_epoch_ms: chrono::Local::now().timestamp_millis(),
            result: schedule::ScheduleTriggerResult::FailedServiceStart,
            detail: Some(blocker.clone()),
        });
        notify_schedule_not_started(&app, &blocker);
        return 0;
    }
    if tauri::async_runtime::block_on(ensure_background_project(&app, state.inner())).is_err() {
        return 0;
    }
    if state.maa.status() != runtime::RunState::Idle {
        if !rule.force_start {
            let _ = store.record_trigger(schedule::ScheduleTriggerLogEntry {
                rule_id,
                scheduled_epoch_ms: scheduled_time_ms,
                actual_epoch_ms: chrono::Local::now().timestamp_millis(),
                result: schedule::ScheduleTriggerResult::RejectedActive,
                detail: Some("Another run is active or finishing".to_string()),
            });
            return 1;
        }
        let preempted = match preempt_running_run(&state) {
            Ok(preempted) => preempted,
            Err(error) => {
                let _ = store.record_trigger(schedule::ScheduleTriggerLogEntry {
                    rule_id,
                    scheduled_epoch_ms: scheduled_time_ms,
                    actual_epoch_ms: chrono::Local::now().timestamp_millis(),
                    result: schedule::ScheduleTriggerResult::RejectedActive,
                    detail: Some(error.to_string()),
                });
                return 1;
            }
        };
        if !preempted {
            let _ = store.record_trigger(schedule::ScheduleTriggerLogEntry {
                rule_id,
                scheduled_epoch_ms: scheduled_time_ms,
                actual_epoch_ms: chrono::Local::now().timestamp_millis(),
                result: schedule::ScheduleTriggerResult::RejectedActive,
                detail: Some("The active run did not stop in time".to_string()),
            });
            return 1;
        }
    }
    let _ = store.record_trigger(schedule::ScheduleTriggerLogEntry {
        rule_id: rule_id.clone(),
        scheduled_epoch_ms: scheduled_time_ms,
        actual_epoch_ms: chrono::Local::now().timestamp_millis(),
        result: schedule::ScheduleTriggerResult::Started,
        detail: None,
    });
    let scheduled_app = app.clone();
    let scheduled_rule_id = rule_id.clone();
    tauri::async_runtime::block_on(async move {
        let scheduled_state = scheduled_app.state::<AppState>();
        let _ = start_run_core(
            scheduled_app.clone(),
            scheduled_state.inner(),
            Some(rule.run_configuration_id),
            Some((rule_id, scheduled_time_ms)),
            None,
        )
        .await;
        let _ = scheduled_state
            .schedule_store()
            .map_err(AppError::from)
            .and_then(|_| sync_schedule_alarms());
    });
    1
}
