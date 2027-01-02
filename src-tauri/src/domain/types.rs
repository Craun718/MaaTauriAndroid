use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub root: String,
    pub interface_version: u8,
    pub name: String,
    pub label: String,
    pub version: Option<String>,
    pub language: String,
    pub languages: Vec<String>,
    pub controllers: Vec<ControllerDefinition>,
    pub resources: Vec<ResourceDefinition>,
    pub groups: Vec<GroupDefinition>,
    pub setting_sections: Vec<SettingSectionDefinition>,
    pub tasks: Vec<TaskDefinition>,
    pub pretasks: Vec<PretaskDefinition>,
    pub options: BTreeMap<String, OptionDefinition>,
    pub global_options: Vec<String>,
    pub presets: Vec<ConfigurationTemplate>,
    pub agents: Vec<AgentDefinition>,
    pub metadata: ProjectMetadata,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ControllerSpec {
    #[default]
    AndroidNative,
    Custom {
        library: String,
        #[serde(default)]
        config: serde_json::Map<String, Value>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControllerDefinition {
    pub name: String,
    pub label: String,
    pub controller_type: String,
    #[serde(default)]
    pub spec: ControllerSpec,
    pub raw: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceDefinition {
    pub name: String,
    pub label: String,
    pub description: Option<String>,
    pub paths: Vec<String>,
    pub controllers: Vec<String>,
    pub options: Vec<String>,
    pub hash: Option<String>,
    pub raw: Value,
}

impl ResourceDefinition {
    pub fn supports_controller(&self, controller: &str) -> bool {
        self.controllers.is_empty() || self.controllers.iter().any(|item| item == controller)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupDefinition {
    pub name: String,
    pub label: String,
    pub description: Option<String>,
    pub default_expand: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingSectionDefinition {
    pub name: String,
    pub label: String,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub default_expand: bool,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDefinition {
    pub name: String,
    pub label: String,
    pub entry: String,
    pub description: Option<String>,
    pub groups: Vec<String>,
    pub controllers: Vec<String>,
    pub resources: Vec<String>,
    pub options: Vec<String>,
    pub pipeline_override: Value,
    pub default_check: bool,
    pub icon: Option<String>,
}

/// A program declared by PI, executed before controller startup.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PretaskDefinition {
    /// Stable configuration key; anonymous entries use exec plus declaration index.
    pub name: String,
    /// Only this identifier is eligible for a future preset reference.
    pub explicit_name: Option<String>,
    pub label: String,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub exec: String,
    pub args: Vec<String>,
    pub options: Vec<String>,
    pub controllers: Vec<String>,
    pub resources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfiguredPretask {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub option_values: BTreeMap<String, OptionValue>,
}

impl Default for ConfiguredPretask {
    fn default() -> Self {
        Self {
            enabled: true,
            option_values: BTreeMap::new(),
        }
    }
}

/// Arguments are ready for the process runner, including the final options JSON.
/// Debug redacts args and serialization is intentionally unavailable: args may contain passwords.
#[derive(Clone, PartialEq)]
pub struct ResolvedPretask {
    pub name: String,
    pub exec: String,
    pub args: Vec<String>,
}

impl std::fmt::Debug for ResolvedPretask {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ResolvedPretask")
            .field("name", &self.name)
            .field("exec", &self.exec)
            .field("args", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionApplicability {
    pub controllers: Vec<String>,
    pub resources: Vec<String>,
}

impl OptionApplicability {
    pub fn matches(&self, controller: &str, resource: Option<&str>) -> bool {
        (self.controllers.is_empty() || self.controllers.iter().any(|item| item == controller))
            && (self.resources.is_empty()
                || resource
                    .is_some_and(|current| self.resources.iter().any(|item| item == current)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
// `rename_all` renames the variants, which is what the `kind` tag carries;
// `rename_all_fields` only renames the fields inside them. Both are needed: the
// interface compares `option.kind` against "select" / "switch" / "checkbox" /
// "input" / "hotkey", the same spelling loader.rs parses out of interface.json.
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum OptionDefinition {
    Select {
        name: String,
        label: String,
        description: Option<String>,
        cases: Vec<OptionCase>,
        default_case: Option<String>,
        icon: Option<String>,
        applicability: OptionApplicability,
    },
    Switch {
        name: String,
        label: String,
        description: Option<String>,
        cases: Vec<OptionCase>,
        default_case: Option<String>,
        icon: Option<String>,
        applicability: OptionApplicability,
    },
    Checkbox {
        name: String,
        label: String,
        description: Option<String>,
        cases: Vec<OptionCase>,
        default_cases: Vec<String>,
        min_count: Option<u32>,
        max_count: Option<u32>,
        icon: Option<String>,
        applicability: OptionApplicability,
    },
    Input {
        name: String,
        label: String,
        description: Option<String>,
        inputs: Vec<InputFieldDefinition>,
        pipeline_override: Value,
        icon: Option<String>,
        applicability: OptionApplicability,
    },
    Hotkey {
        name: String,
        label: String,
        description: Option<String>,
        hotkeys: Vec<HotkeyFieldDefinition>,
        pipeline_override: Value,
        icon: Option<String>,
        applicability: OptionApplicability,
    },
}

impl OptionDefinition {
    pub fn applicability(&self) -> &OptionApplicability {
        match self {
            Self::Select { applicability, .. }
            | Self::Switch { applicability, .. }
            | Self::Checkbox { applicability, .. }
            | Self::Input { applicability, .. }
            | Self::Hotkey { applicability, .. } => applicability,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionCase {
    pub name: String,
    pub label: String,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub options: Vec<String>,
    pub pipeline_override: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputFieldDefinition {
    pub name: String,
    #[serde(default)]
    pub label: String,
    pub description: Option<String>,
    pub placeholder: Option<String>,
    pub default: Option<String>,
    #[serde(alias = "pipeline_type", default)]
    pub pipeline_type: PipelineType,
    pub verify: Option<String>,
    #[serde(alias = "pattern_msg")]
    pub pattern_message: Option<String>,
    #[serde(default)]
    pub password: bool,
    #[serde(alias = "input_type", default)]
    pub input_type: InputType,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HotkeyFieldDefinition {
    pub name: String,
    #[serde(default)]
    pub label: String,
    pub description: Option<String>,
    pub default: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PipelineType {
    #[default]
    String,
    Int,
    Bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InputType {
    #[default]
    Text,
    File,
    Directory,
    Time,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigurationTemplate {
    pub name: String,
    pub label: String,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub tasks: Vec<TemplateTask>,
    /// None preserves user settings; Some(empty) disables every pre-task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pretasks: Option<Vec<TemplatePretask>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplatePretask {
    /// An explicit top-level pretask name, never an anonymous configuration key.
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub option: BTreeMap<String, OptionValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateTask {
    pub task_name: String,
    pub enabled: bool,
    #[serde(default)]
    pub option: BTreeMap<String, OptionValue>,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDefinition {
    pub child_exec: String,
    pub child_args: Vec<String>,
    pub identifier: Option<String>,
}

/// Anonymous telemetry declared by the resource project (`telemetry.sentry`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryConfig {
    #[serde(default)]
    pub dsn: Option<String>,
    #[serde(default = "default_true")]
    pub tracing: bool,
    #[serde(default = "default_one")]
    pub traces_sample_rate: f64,
    #[serde(default = "default_one")]
    pub failure_attachments_sample_rate: f64,
    #[serde(default)]
    pub environment: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_one() -> f64 {
    1.0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMetadata {
    pub title: Option<String>,
    pub icon: Option<String>,
    pub contact: Option<String>,
    pub license: Option<String>,
    pub github: Option<String>,
    pub welcome: Vec<String>,
    /// Fingerprint inputs: non-URL declarations stay raw, while URL declarations
    /// are replaced with fetched bodies by the welcome resolver.
    #[serde(skip_serializing, default)]
    pub welcome_declarations: Vec<String>,
    pub welcome_fingerprint: Option<String>,
    #[serde(default)]
    pub welcome_pending: bool,
    pub welcome_errors: Vec<String>,
    pub mirrorchyan_rid: Option<String>,
    pub mirrorchyan_multiplatform: bool,
    pub telemetry: Option<TelemetryConfig>,
    #[serde(skip_serializing, default)]
    pub translations: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum OptionValue {
    Single {
        case: String,
    },
    Multiple {
        #[serde(default)]
        cases: Vec<String>,
    },
    Inputs {
        #[serde(default)]
        values: BTreeMap<String, String>,
    },
}

/// Language the app interface is rendered in. `System` follows the device locale,
/// which resolves to Chinese for `zh*` tags and English for everything else.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiLanguage {
    #[default]
    System,
    Zh,
    En,
}

/// Interface theme. `System` follows the OS `prefers-color-scheme`; `Light` /
/// `Dark` pin the palette explicitly via a root attribute in the WebView.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

/// Points at one generated image in the app-private background directory.
/// The image body stays on this device and is never embedded in configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundImage {
    pub file_name: String,
    pub revision: u64,
}

/// What the user configured, as opposed to what the project declared.
///
/// There is no controller field: Android can only drive its own native control
/// unit, so the controller is a property of the platform (see
/// `loader::android_controller`), not something to remember per user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserConfiguration {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub initialized: bool,
    #[serde(default)]
    pub force_stop_target_app: bool,
    #[serde(default = "default_true")]
    pub close_target_app_after_run: bool,
    /// Exit the whole Android app after a natural run end. User stops never
    /// trigger this: an explicit stop means the device is still in use.
    #[serde(default)]
    pub exit_app_after_run: bool,
    /// Stops a run once it has been going for this many seconds. `0` disables
    /// the limit.
    #[serde(default)]
    pub max_run_duration_seconds: u64,
    /// Run against the physical primary display instead of a private virtual
    /// display. This only takes effect on the next run.
    #[serde(default)]
    pub foreground_mode: bool,
    /// Foreground-mode remote control: mirror the run into a floating panel
    /// drawn over the physical screen so a run can be stopped without leaving
    /// the target app. Only the Android shell can draw it, and only with the
    /// "display over other apps" permission granted. This only takes effect on
    /// the next run.
    #[serde(default)]
    pub foreground_overlay: bool,
    #[serde(default)]
    pub telemetry_enabled: bool,
    #[serde(default = "default_true")]
    pub show_virtual_display_touches: bool,
    /// Only gates the on-screen FPS badge; low frame-rate warnings are always
    /// written to the run log regardless of this switch.
    #[serde(default = "default_true")]
    pub show_virtual_display_fps: bool,
    /// Automatically show the virtual display in PiP when returning home.
    #[serde(default = "default_true")]
    pub pip_on_home: bool,
    /// User-facing debug switch: unlocks the app's own debug logging and turns
    /// on MaaFramework's debug mode (recognition snapshots and debug draws).
    #[serde(default)]
    pub debug_mode: bool,
    #[serde(default)]
    pub ui_language: UiLanguage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<ThemeMode>,
    pub active_resource: Option<String>,
    #[serde(default)]
    pub pretask_values: BTreeMap<String, ConfiguredPretask>,
    pub global_option_values: BTreeMap<String, OptionValue>,
    pub controller_option_values: BTreeMap<String, BTreeMap<String, OptionValue>>,
    pub resource_option_values: BTreeMap<String, BTreeMap<String, OptionValue>>,
    pub run_configurations: Vec<RunConfiguration>,
    pub active_run_configuration_id: Option<String>,
    /// Groups from the most recently loaded interface, keyed by task name. The
    /// snapshot lets a resource update distinguish brand-new tasks from tasks
    /// the user deliberately left unconfigured.
    #[serde(default)]
    pub task_groups: BTreeMap<String, Vec<String>>,
    pub welcome_fingerprint: Option<String>,
    pub welcome_acknowledged_app_version: Option<String>,
    #[serde(default)]
    pub skip_welcome_announcement: bool,
    /// The latest in-app guide revision the user has seen. An absent value or
    /// a lower revision makes the frontend show its startup walkthrough again.
    #[serde(default)]
    pub guide_seen_version: Option<u32>,
    /// Set only when the selected image has been copied into this device's
    /// private background directory. Imports preserve the local image instead
    /// of adopting another device's unavailable file reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_image: Option<BackgroundImage>,
    #[serde(default = "default_background_card_opacity")]
    pub background_card_opacity: u8,
}

fn default_schema_version() -> u32 {
    1
}

fn default_background_card_opacity() -> u8 {
    100
}

impl Default for UserConfiguration {
    fn default() -> Self {
        Self {
            schema_version: 1,
            initialized: false,
            force_stop_target_app: false,
            close_target_app_after_run: true,
            exit_app_after_run: false,
            max_run_duration_seconds: 0,
            foreground_mode: false,
            foreground_overlay: false,
            telemetry_enabled: false,
            show_virtual_display_touches: true,
            show_virtual_display_fps: true,
            pip_on_home: true,
            debug_mode: false,
            ui_language: UiLanguage::System,
            theme: None,
            active_resource: None,
            pretask_values: BTreeMap::new(),
            global_option_values: BTreeMap::new(),
            controller_option_values: BTreeMap::new(),
            resource_option_values: BTreeMap::new(),
            run_configurations: Vec::new(),
            active_run_configuration_id: None,
            task_groups: BTreeMap::new(),
            welcome_fingerprint: None,
            welcome_acknowledged_app_version: None,
            skip_welcome_announcement: false,
            guide_seen_version: None,
            background_image: None,
            background_card_opacity: default_background_card_opacity(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_configuration_defaults_pretasks_and_round_trips_explicit_disabling() {
        let mut value = serde_json::to_value(UserConfiguration::default()).unwrap();
        value.as_object_mut().unwrap().remove("pretaskValues");
        let mut configuration: UserConfiguration = serde_json::from_value(value).unwrap();
        assert!(configuration.pretask_values.is_empty());
        configuration.pretask_values.insert(
            "prepare".into(),
            ConfiguredPretask {
                enabled: false,
                ..Default::default()
            },
        );
        let restored: UserConfiguration =
            serde_json::from_value(serde_json::to_value(&configuration).unwrap()).unwrap();
        assert_eq!(configuration, restored);
    }

    #[test]
    fn legacy_configuration_defaults_force_stop_to_false() {
        let current = UserConfiguration::default();
        let mut legacy = serde_json::to_value(&current).unwrap();
        legacy.as_object_mut().unwrap().remove("forceStopTargetApp");

        let parsed: UserConfiguration = serde_json::from_value(legacy).unwrap();

        assert!(!parsed.force_stop_target_app);
    }

    #[test]
    fn legacy_configuration_defaults_guide_seen_version_to_none() {
        let current = UserConfiguration::default();
        let mut legacy = serde_json::to_value(&current).unwrap();
        legacy.as_object_mut().unwrap().remove("guideSeenVersion");

        let parsed: UserConfiguration = serde_json::from_value(legacy).unwrap();

        assert_eq!(parsed.guide_seen_version, None);
    }

    #[test]
    fn legacy_configuration_defaults_close_app_after_run_to_true() {
        let current = UserConfiguration::default();
        let mut legacy = serde_json::to_value(&current).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("closeTargetAppAfterRun");

        let parsed: UserConfiguration = serde_json::from_value(legacy).unwrap();

        assert!(parsed.close_target_app_after_run);
    }

    #[test]
    fn legacy_configuration_defaults_foreground_mode_to_false() {
        let current = UserConfiguration::default();
        let mut legacy = serde_json::to_value(&current).unwrap();
        legacy.as_object_mut().unwrap().remove("foregroundMode");

        let parsed: UserConfiguration = serde_json::from_value(legacy).unwrap();

        assert!(!parsed.foreground_mode);
    }

    #[test]
    fn legacy_configuration_defaults_the_run_duration_limit_to_zero() {
        let current = UserConfiguration::default();
        let mut legacy = serde_json::to_value(&current).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("maxRunDurationSeconds");

        let parsed: UserConfiguration = serde_json::from_value(legacy).unwrap();

        assert_eq!(parsed.max_run_duration_seconds, 0);
    }

    #[test]
    fn the_run_duration_limit_round_trips() {
        let configuration = UserConfiguration {
            max_run_duration_seconds: 1_800,
            ..UserConfiguration::default()
        };

        let parsed: UserConfiguration =
            serde_json::from_value(serde_json::to_value(&configuration).unwrap()).unwrap();

        assert_eq!(parsed.max_run_duration_seconds, 1_800);
    }

    #[test]
    fn legacy_configuration_defaults_the_fps_badge_to_true() {
        let current = UserConfiguration::default();
        let mut legacy = serde_json::to_value(&current).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("showVirtualDisplayFps");

        let parsed: UserConfiguration = serde_json::from_value(legacy).unwrap();

        assert!(parsed.show_virtual_display_fps);
    }

    #[test]
    fn pip_preference_is_backward_compatible_and_round_trips() {
        let mut value = serde_json::to_value(UserConfiguration::default()).unwrap();
        value.as_object_mut().unwrap().remove("pipOnHome");
        let legacy: UserConfiguration = serde_json::from_value(value.clone()).unwrap();
        assert!(legacy.pip_on_home);
        value["pipOnHome"] = serde_json::json!(false);
        let disabled: UserConfiguration = serde_json::from_value(value.clone()).unwrap();
        assert!(!disabled.pip_on_home);
        assert_eq!(serde_json::to_value(disabled).unwrap()["pipOnHome"], false);
        value["pipOnHome"] = serde_json::json!("false");
        assert!(serde_json::from_value::<UserConfiguration>(value).is_err());
    }

    #[test]
    fn legacy_configuration_defaults_debug_mode_to_false() {
        let current = UserConfiguration::default();
        let mut legacy = serde_json::to_value(&current).unwrap();
        legacy.as_object_mut().unwrap().remove("debugMode");

        let parsed: UserConfiguration = serde_json::from_value(legacy).unwrap();

        assert!(!parsed.debug_mode);
    }

    #[test]
    fn legacy_configuration_defaults_task_groups_to_an_empty_snapshot() {
        let current = UserConfiguration::default();
        let mut legacy = serde_json::to_value(&current).unwrap();
        legacy.as_object_mut().unwrap().remove("taskGroups");

        let parsed: UserConfiguration = serde_json::from_value(legacy).unwrap();

        assert!(parsed.task_groups.is_empty());
    }

    #[test]
    fn legacy_configuration_follows_the_system_language() {
        let current = UserConfiguration::default();
        let mut legacy = serde_json::to_value(&current).unwrap();
        legacy.as_object_mut().unwrap().remove("uiLanguage");

        let parsed: UserConfiguration = serde_json::from_value(legacy).unwrap();

        assert_eq!(parsed.ui_language, UiLanguage::System);
    }

    #[test]
    fn legacy_configuration_defaults_touch_markers_to_true() {
        let current = UserConfiguration::default();
        let mut legacy = serde_json::to_value(&current).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("showVirtualDisplayTouches");

        let parsed: UserConfiguration = serde_json::from_value(legacy).unwrap();

        assert!(parsed.show_virtual_display_touches);
    }

    #[test]
    fn touch_markers_round_trip_through_the_configuration() {
        let mut configuration = UserConfiguration::default();
        configuration.show_virtual_display_touches = true;

        let encoded = serde_json::to_value(&configuration).unwrap();
        assert_eq!(
            encoded["showVirtualDisplayTouches"],
            serde_json::json!(true)
        );

        let decoded: UserConfiguration = serde_json::from_value(encoded).unwrap();
        assert!(decoded.show_virtual_display_touches);
    }

    #[test]
    fn ui_language_round_trips_through_the_configuration() {
        let mut configuration = UserConfiguration::default();
        configuration.ui_language = UiLanguage::Zh;

        let encoded = serde_json::to_value(&configuration).unwrap();
        assert_eq!(encoded["uiLanguage"], serde_json::json!("zh"));

        let decoded: UserConfiguration = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.ui_language, UiLanguage::Zh);
    }

    #[test]
    fn foreground_mode_round_trips_through_the_configuration() {
        let mut configuration = UserConfiguration::default();
        configuration.foreground_mode = true;

        let encoded = serde_json::to_value(&configuration).unwrap();
        assert_eq!(encoded["foregroundMode"], serde_json::json!(true));

        let decoded: UserConfiguration = serde_json::from_value(encoded).unwrap();
        assert!(decoded.foreground_mode);
    }

    #[test]
    fn rejects_an_invalid_foreground_mode() {
        let mut encoded = serde_json::to_value(UserConfiguration::default()).unwrap();
        encoded["foregroundMode"] = serde_json::json!("foreground");

        assert!(serde_json::from_value::<UserConfiguration>(encoded).is_err());
    }

    #[test]
    fn legacy_configuration_defaults_the_foreground_overlay_to_false() {
        let current = UserConfiguration::default();
        let mut legacy = serde_json::to_value(&current).unwrap();
        legacy.as_object_mut().unwrap().remove("foregroundOverlay");

        let parsed: UserConfiguration = serde_json::from_value(legacy).unwrap();

        assert!(!parsed.foreground_overlay);
    }

    #[test]
    fn foreground_overlay_round_trips_through_the_configuration() {
        let mut configuration = UserConfiguration::default();
        configuration.foreground_overlay = true;

        let encoded = serde_json::to_value(&configuration).unwrap();
        assert_eq!(encoded["foregroundOverlay"], serde_json::json!(true));

        let decoded: UserConfiguration = serde_json::from_value(encoded).unwrap();
        assert!(decoded.foreground_overlay);
    }

    /// The interface switches on the `kind` tag, so the variant names have to reach
    /// the webview lowercased — the same spelling `loader.rs` reads out of
    /// interface.json. Tagging with `rename_all_fields` alone left them as
    /// "Select" / "Input", every `option.kind === "…"` comparison missed, and
    /// `defaultOptionValue` fell through to `cases[0]` on an input option, which
    /// carries no `cases` at all. That threw during render and blanked the page.
    #[test]
    fn option_definition_kinds_are_tagged_in_lowercase() {
        let applicability = || OptionApplicability {
            controllers: Vec::new(),
            resources: Vec::new(),
        };
        let case = || OptionCase {
            name: "case".into(),
            label: "Case".into(),
            description: None,
            icon: None,
            options: Vec::new(),
            pipeline_override: Value::Null,
        };
        let named = |kind: &str| (kind.to_string(), kind.to_string());

        let options = [
            {
                let (name, label) = named("select");
                OptionDefinition::Select {
                    name,
                    label,
                    description: None,
                    cases: vec![case()],
                    default_case: None,
                    icon: None,
                    applicability: applicability(),
                }
            },
            {
                let (name, label) = named("switch");
                OptionDefinition::Switch {
                    name,
                    label,
                    description: None,
                    cases: vec![case()],
                    default_case: None,
                    icon: None,
                    applicability: applicability(),
                }
            },
            {
                let (name, label) = named("checkbox");
                OptionDefinition::Checkbox {
                    name,
                    label,
                    description: None,
                    cases: vec![case()],
                    default_cases: Vec::new(),
                    min_count: None,
                    max_count: None,
                    icon: None,
                    applicability: applicability(),
                }
            },
            {
                let (name, label) = named("input");
                OptionDefinition::Input {
                    name,
                    label,
                    description: None,
                    inputs: Vec::new(),
                    pipeline_override: Value::Null,
                    icon: None,
                    applicability: applicability(),
                }
            },
            {
                let (name, label) = named("hotkey");
                OptionDefinition::Hotkey {
                    name,
                    label,
                    description: None,
                    hotkeys: Vec::new(),
                    pipeline_override: Value::Null,
                    icon: None,
                    applicability: applicability(),
                }
            },
        ];

        let kinds: Vec<String> = options
            .iter()
            .map(|option| {
                let encoded = serde_json::to_value(option).unwrap();
                encoded["kind"].as_str().unwrap().to_owned()
            })
            .collect();

        assert_eq!(kinds, ["select", "switch", "checkbox", "input", "hotkey"]);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunConfiguration {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub tasks: Vec<ConfiguredTask>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfiguredTask {
    pub instance_id: String,
    pub task_name: String,
    pub enabled: bool,
    #[serde(default)]
    pub option_values: BTreeMap<String, OptionValue>,
    pub custom_label: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedTask {
    pub task: TaskDefinition,
    pub configured: Option<ConfiguredTask>,
    pub enabled: bool,
    pub unavailable_reason: Option<String>,
    pub pipeline_override: Value,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedRun {
    pub controller: ControllerDefinition,
    pub resource: ResourceDefinition,
    pub tasks: Vec<ResolvedTask>,
    pub base_pipeline: Value,
    pub pipeline_override: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunTaskSnapshot {
    pub run_configuration_id: Option<String>,
    pub tasks: Vec<RunTaskSnapshotEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunTaskSnapshotEntry {
    pub instance_id: Option<String>,
    pub task_name: String,
    pub task_label: String,
    pub custom_label: Option<String>,
    pub enabled: bool,
    pub unavailable_reason: Option<String>,
    pub selected: bool,
    pub option_values: BTreeMap<String, OptionValue>,
}

#[cfg(test)]
mod background_tests {
    use super::*;

    #[test]
    fn legacy_configuration_without_background_image_parses() {
        let mut value = serde_json::to_value(UserConfiguration::default()).unwrap();
        value.as_object_mut().unwrap().remove("backgroundImage");

        let configuration: UserConfiguration = serde_json::from_value(value).unwrap();
        assert_eq!(configuration.background_image, None);
    }

    #[test]
    fn background_image_uses_camel_case_and_stays_absent_when_unset() {
        let mut configuration = UserConfiguration::default();
        let value = serde_json::to_value(&configuration).unwrap();
        assert!(value.get("backgroundImage").is_none());

        configuration.background_image = Some(BackgroundImage {
            file_name: "background.png".to_string(),
            revision: 7,
        });
        let value = serde_json::to_value(&configuration).unwrap();
        assert_eq!(
            value["backgroundImage"],
            serde_json::json!({"fileName": "background.png", "revision": 7})
        );
    }

    #[test]
    fn background_card_opacity_defaults_to_opaque_and_uses_camel_case() {
        let mut value = serde_json::to_value(UserConfiguration::default()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("backgroundCardOpacity");

        let configuration: UserConfiguration = serde_json::from_value(value).unwrap();
        assert_eq!(configuration.background_card_opacity, 100);

        let mut configuration = UserConfiguration::default();
        configuration.background_card_opacity = 62;
        let value = serde_json::to_value(&configuration).unwrap();
        assert_eq!(value["backgroundCardOpacity"], 62);
    }
}
