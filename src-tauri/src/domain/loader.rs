use super::types::*;
use jsonc_parser::{errors::ParseError, parse_to_serde_value, ParseOptions};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, thiserror::Error)]
pub enum ProjectError {
    #[error("could not read {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("could not parse {path}: {source}")]
    Json { path: PathBuf, source: ParseError },
    #[error("unsupported Project Interface version: {0}")]
    UnsupportedVersion(i64),
    #[error("missing required field: {0}")]
    MissingField(&'static str),
    #[error("duplicate task name: {0}")]
    DuplicateTask(String),
    #[error("invalid preset pretask definition: {0}")]
    PresetPretask(String),
    #[error("invalid pretask definition: {0}")]
    Pretask(String),
    #[error("unknown option reference: {0}")]
    UnknownOption(String),
    #[error("could not parse input definition for {option}: {source}")]
    InputDefinition {
        option: String,
        source: serde_json::Error,
    },
    #[error("unsupported controller for Android: {0}")]
    UnsupportedController(String),
}

#[derive(Default)]
pub struct ProjectLoader;

impl ProjectLoader {
    pub fn load(
        &self,
        path: impl AsRef<Path>,
        preferred_language: &str,
    ) -> Result<Project, ProjectError> {
        let path = path.as_ref();
        let root = read_json(path)?;
        self.load_value(
            path.parent().unwrap_or(Path::new("/")),
            root,
            preferred_language,
        )
    }

    pub fn load_embedded(
        &self,
        document: Value,
        translations: BTreeMap<String, String>,
        preferred_language: &str,
    ) -> Result<Project, ProjectError> {
        self.load_document(
            Path::new("embedded"),
            document,
            Some(translations),
            preferred_language,
        )
    }

    pub fn load_value(
        &self,
        root: impl AsRef<Path>,
        document: Value,
        preferred_language: &str,
    ) -> Result<Project, ProjectError> {
        self.load_document(root.as_ref(), document, None, preferred_language)
    }

    fn load_document(
        &self,
        root: &Path,
        mut document: Value,
        embedded_translations: Option<BTreeMap<String, String>>,
        preferred_language: &str,
    ) -> Result<Project, ProjectError> {
        document = merge_imports(root, document)?;
        let version = document
            .get("interface_version")
            .and_then(Value::as_i64)
            .ok_or(ProjectError::MissingField("interface_version"))?;
        if version != 2 {
            return Err(ProjectError::UnsupportedVersion(version));
        }

        let languages: Vec<String> = document
            .get("languages")
            .and_then(Value::as_object)
            .map(|values| values.keys().cloned().collect())
            .unwrap_or_default();
        let language = if languages.iter().any(|item| item == preferred_language) {
            preferred_language.to_string()
        } else {
            languages
                .iter()
                .find(|item| item.as_str() == "zh_cn")
                .cloned()
                .or_else(|| languages.first().cloned())
                .unwrap_or_else(|| "zh_cn".to_string())
        };
        let translations = match embedded_translations {
            Some(translations) => translations,
            None => load_translations(root, &document, &language)?,
        };
        let text = |value: Option<&Value>| -> Option<String> {
            localize(value.and_then(Value::as_str), &translations)
        };

        let name = document
            .get("name")
            .and_then(Value::as_str)
            .ok_or(ProjectError::MissingField("name"))?
            .to_string();
        let label = text(document.get("label")).unwrap_or_else(|| name.clone());
        // Android drives exactly one controller: the native control unit reached
        // through the privileged service. interface.json still describes it as an
        // "Adb" entry, and every `controller` reference in the project (task /
        // resource / option applicability) spells out *that* entry's name, so the
        // name is kept as the identity key while the rest of the entry is ignored
        // — what actually runs is never adb. Everything the interface says about
        // the controller (label, type, transport options) is dropped, because the
        // user never gets to pick one.
        let controllers = vec![android_controller(&document)];

        let resources = array(&document, "resource")
            .into_iter()
            .map(|item| {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or(ProjectError::MissingField("resource.name"))?
                    .to_string();
                Ok(ResourceDefinition {
                    label: text(item.get("label")).unwrap_or_else(|| name.clone()),
                    description: text(item.get("description")),
                    paths: strings(item.get("path"))
                        .ok_or(ProjectError::MissingField("resource.path"))?,
                    controllers: strings(item.get("controller")).unwrap_or_default(),
                    options: strings(item.get("option")).unwrap_or_default(),
                    hash: item.get("hash").and_then(Value::as_str).map(str::to_string),
                    name,
                    raw: item.clone(),
                })
            })
            .collect::<Result<Vec<_>, ProjectError>>()?;

        let groups = array(&document, "group")
            .into_iter()
            .filter_map(|item| {
                let name = item.get("name")?.as_str()?.to_string();
                Some(GroupDefinition {
                    label: text(item.get("label")).unwrap_or_else(|| name.clone()),
                    description: text(item.get("description")),
                    default_expand: item
                        .get("default_expand")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    name,
                })
            })
            .collect::<Vec<_>>();

        let setting_sections = array(&document, "setting")
            .into_iter()
            .filter_map(|item| {
                let name = item.get("name")?.as_str()?.to_string();
                Some(SettingSectionDefinition {
                    label: text(item.get("label")).unwrap_or_else(|| name.clone()),
                    description: text(item.get("description")),
                    icon: text(item.get("icon")),
                    default_expand: item
                        .get("default_expand")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    options: strings(item.get("option")).unwrap_or_default(),
                    name,
                })
            })
            .collect::<Vec<_>>();

        let mut tasks = Vec::new();
        for item in array(&document, "task") {
            let task_name = item
                .get("name")
                .and_then(Value::as_str)
                .ok_or(ProjectError::MissingField("task.name"))?
                .to_string();
            if tasks
                .iter()
                .any(|task: &TaskDefinition| task.name == task_name)
            {
                return Err(ProjectError::DuplicateTask(task_name));
            }
            tasks.push(TaskDefinition {
                label: text(item.get("label")).unwrap_or_else(|| task_name.clone()),
                description: text(item.get("description")),
                entry: item
                    .get("entry")
                    .and_then(Value::as_str)
                    .unwrap_or(&task_name)
                    .to_string(),
                groups: strings(item.get("group")).unwrap_or_default(),
                controllers: strings(item.get("controller")).unwrap_or_default(),
                resources: strings(item.get("resource")).unwrap_or_default(),
                options: strings(item.get("option")).unwrap_or_default(),
                pipeline_override: item
                    .get("pipeline_override")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
                default_check: item
                    .get("default_check")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                icon: text(item.get("icon")),
                name: task_name,
            });
        }

        let pretask_items = match document.get("pretask") {
            None => Vec::new(),
            Some(Value::Object(_)) => vec![&document["pretask"]],
            Some(Value::Array(items)) => items.iter().collect(),
            Some(_) => return Err(ProjectError::Pretask("expected object or array".into())),
        };
        let mut pretasks = Vec::<PretaskDefinition>::new();
        let mut pretask_names = std::collections::BTreeSet::new();
        for item in &pretask_items {
            if let Some(name) = item.get("name").and_then(Value::as_str) {
                if !pretask_names.insert(name.to_string()) {
                    return Err(ProjectError::Pretask(format!("duplicate name: {name}")));
                }
            }
        }
        for (index, item) in pretask_items.into_iter().enumerate() {
            let exec = item
                .get("exec")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .ok_or(ProjectError::MissingField("pretask.exec"))?
                .to_string();
            let explicit_name = match item.get("name") {
                None => None,
                Some(Value::String(name)) if !name.trim().is_empty() => Some(name.clone()),
                _ => {
                    return Err(ProjectError::Pretask(
                        "name must be a non-empty string".into(),
                    ))
                }
            };
            let name = explicit_name.clone().unwrap_or_else(|| {
                let mut key = format!("{exec}#{index}");
                while pretask_names.contains(&key) {
                    key.push('#');
                }
                pretask_names.insert(key.clone());
                key
            });
            let args = match item.get("args") {
                None => Vec::new(),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|value| {
                        value.as_str().map(str::to_string).ok_or_else(|| {
                            ProjectError::Pretask(format!("args for {name} must contain strings"))
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                Some(_) => {
                    return Err(ProjectError::Pretask(format!(
                        "args for {name} must be an array"
                    )))
                }
            };
            pretasks.push(PretaskDefinition {
                label: text(item.get("label"))
                    .unwrap_or_else(|| explicit_name.clone().unwrap_or_else(|| exec.clone())),
                description: text(item.get("description")),
                icon: text(item.get("icon")),
                options: strings(item.get("option")).unwrap_or_default(),
                controllers: strings(item.get("controller")).unwrap_or_default(),
                resources: strings(item.get("resource")).unwrap_or_default(),
                name,
                explicit_name,
                exec,
                args,
            });
        }

        let mut options = BTreeMap::new();
        if let Some(raw) = document.get("option").and_then(Value::as_object) {
            for (name, item) in raw {
                options.insert(name.clone(), parse_option(name, item, &text)?);
            }
        }
        for pretask in &pretasks {
            for name in &pretask.options {
                if !options.contains_key(name) {
                    return Err(ProjectError::UnknownOption(name.clone()));
                }
            }
        }
        let references = ["global_option"];
        for reference in references {
            for name in strings(document.get(reference)).unwrap_or_default() {
                if !options.contains_key(&name) {
                    return Err(ProjectError::UnknownOption(name));
                }
            }
        }
        for task in &tasks {
            for name in &task.options {
                if !options.contains_key(name) {
                    return Err(ProjectError::UnknownOption(name.clone()));
                }
            }
        }

        let mut presets = Vec::new();
        for item in array(&document, "preset") {
            let allowed = strings(item.get("controller")).unwrap_or_default();
            if !allowed.is_empty() && !allowed.contains(&controllers[0].name) {
                continue;
            }
            let Some(name) = item.get("name").and_then(Value::as_str) else {
                continue;
            };
            let name = name.to_string();
            let tasks = item
                .get("task")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|task| {
                            let task_name = task.get("name")?.as_str()?.to_string();
                            let mut option = task
                                .get("option")
                                .and_then(Value::as_object)
                                .map(parse_option_values)
                                .unwrap_or_default();
                            super::preset::remove_password_values(&options, &mut option);
                            Some(TemplateTask {
                                label: text(task.get("label")).unwrap_or_else(|| task_name.clone()),
                                enabled: task
                                    .get("enabled")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true),
                                option,
                                task_name,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            presets.push(ConfigurationTemplate {
                label: text(item.get("label")).unwrap_or_else(|| name.clone()),
                description: text(item.get("description")),
                icon: text(item.get("icon")),
                tasks,
                pretasks: parse_template_pretasks(item.get("pretask"), &pretasks, &options)?,
                name,
            });
        }

        let agents = match document.get("agent") {
            Some(Value::Array(items)) => items.iter().filter_map(parse_agent).collect::<Vec<_>>(),
            Some(item) => parse_agent(item).into_iter().collect(),
            None => Vec::new(),
        };

        let (welcome, welcome_declarations, welcome_errors) =
            parse_welcome(document.get("welcome"), root, &translations);

        Ok(Project {
            root: root.to_string_lossy().into_owned(),
            interface_version: 2,
            name,
            label,
            version: document
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_string),
            language,
            languages,
            controllers,
            resources,
            groups,
            setting_sections,
            pretasks,
            tasks,
            options,
            global_options: strings(document.get("global_option")).unwrap_or_default(),
            presets,
            agents,
            metadata: ProjectMetadata {
                title: text(document.get("title")),
                icon: text(document.get("icon")),
                contact: description_body(root, document.get("contact"), &translations),
                license: description_body(root, document.get("license"), &translations),
                github: document
                    .get("github")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                welcome,
                welcome_declarations,
                welcome_fingerprint: None,
                welcome_pending: false,
                welcome_errors,
                mirrorchyan_rid: document
                    .get("mirrorchyan_rid")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                mirrorchyan_multiplatform: document
                    .get("mirrorchyan_multiplatform")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                telemetry: parse_telemetry(document.get("telemetry")),
                translations: translations.clone(),
            },
        })
    }
}

/// Anonymous telemetry the resource owner can opt into (`telemetry.sentry`).
fn parse_telemetry(value: Option<&Value>) -> Option<crate::domain::types::TelemetryConfig> {
    let sentry = value?.as_object()?.get("sentry")?.as_object()?;
    let telemetry = crate::domain::types::TelemetryConfig {
        dsn: sentry
            .get("dsn")
            .and_then(Value::as_str)
            .map(str::to_string),
        tracing: sentry
            .get("tracing")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        traces_sample_rate: sentry
            .get("traces_sample_rate")
            .and_then(Value::as_f64)
            .unwrap_or(1.0),
        failure_attachments_sample_rate: sentry
            .get("failure_attachments_sample_rate")
            .and_then(Value::as_f64)
            .unwrap_or(1.0),
        environment: sentry
            .get("environment")
            .and_then(Value::as_str)
            .map(str::to_string),
    };
    Some(telemetry)
}

/// Label of the controller the app always runs. Shown as-is (it is a proper noun),
/// and reused as the identity when a project declares no Adb controller at all.
const ANDROID_CONTROLLER: &str = "Android";

/// The `type` literal interface.json uses for the Android transport.
const ADB_CONTROLLER_TYPE: &str = "Adb";

/// The only controller Android can run, described the way the app actually uses it.
///
/// The declared name is preserved because it is the key the project's own
/// applicability lists are written against (`task`/`resource`/`option` all use
/// `"controller": [...]`); renaming it would silently mark every such entry
/// unavailable. Projects that declare no Adb controller get the synthetic
/// fallback instead of an empty list, so the rest of the pipeline still resolves.
fn android_controller(document: &Value) -> ControllerDefinition {
    let declared = document
        .get("controller")
        .and_then(Value::as_array)
        .and_then(|items| {
            items.iter().find(|item| {
                item.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|value| value.eq_ignore_ascii_case(ADB_CONTROLLER_TYPE))
            })
        });
    ControllerDefinition {
        name: declared
            .and_then(|item| item.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(ANDROID_CONTROLLER)
            .to_string(),
        label: ANDROID_CONTROLLER.to_string(),
        controller_type: "AndroidNative".to_string(),
        spec: ControllerSpec::AndroidNative,
        raw: declared.cloned().unwrap_or(Value::Null),
    }
}

/// Extension seam for MaaFramework v6.0 PI `type: "Custom"` controllers.
#[cfg_attr(not(test), allow(dead_code))]
fn parse_custom_controller(
    item: &Value,
    translations: &BTreeMap<String, String>,
) -> Option<ControllerDefinition> {
    let controller_type = item.get("type").and_then(Value::as_str)?;
    if !controller_type.eq_ignore_ascii_case("Custom") {
        return None;
    }
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?
        .to_string();
    let custom = item.get("custom")?.as_object()?;
    let library = custom
        .get("library")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?
        .to_string();
    let config = custom
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let label = localize(item.get("label").and_then(Value::as_str), translations)
        .unwrap_or_else(|| name.clone());
    Some(ControllerDefinition {
        name,
        label,
        controller_type: "Custom".to_string(),
        spec: ControllerSpec::Custom { library, config },
        raw: item.clone(),
    })
}

fn parse_welcome(
    value: Option<&Value>,
    root: &Path,
    translations: &BTreeMap<String, String>,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut raw_values = Vec::new();
    let mut errors = Vec::new();
    match value {
        Some(Value::String(value)) => raw_values.push(value.clone()),
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(value) = item.as_str() {
                    raw_values.push(value.to_string());
                } else {
                    errors.push(format!("welcome entry is not a string: {item}"));
                }
            }
        }
        None => {}
        Some(other) => errors.push(format!("welcome is not a string or array: {other}")),
    }
    raw_values.retain(|value| !value.trim().is_empty());
    let mut welcome = Vec::with_capacity(raw_values.len());
    let mut declarations = Vec::with_capacity(raw_values.len());
    for declaration in &raw_values {
        let value = localize(Some(declaration), translations).unwrap_or_else(|| {
            declaration
                .strip_prefix('$')
                .unwrap_or(declaration)
                .to_string()
        });
        if value.starts_with("https://") || value.starts_with("http://") {
            declarations.push(value.clone());
            welcome.push(value);
        } else if is_project_file_candidate(&value) {
            declarations.push(declaration.clone());
            let relative = value.strip_prefix("./").unwrap_or(&value);
            welcome.push(
                read_project_text(root, relative)
                    .map(|body| rewrite_root_relative_targets(relative, &body))
                    .unwrap_or(value),
            );
        } else {
            declarations.push(declaration.clone());
            welcome.push(value);
        }
    }
    errors.sort();
    (welcome, declarations, errors)
}

fn parse_agent(item: &Value) -> Option<AgentDefinition> {
    Some(AgentDefinition {
        child_exec: item.get("child_exec")?.as_str()?.to_string(),
        child_args: strings(item.get("child_args")).unwrap_or_default(),
        identifier: item
            .get("identifier")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn parse_option(
    name: &str,
    item: &Value,
    text: &dyn Fn(Option<&Value>) -> Option<String>,
) -> Result<OptionDefinition, ProjectError> {
    let label = text(item.get("label")).unwrap_or_else(|| name.to_string());
    let description = text(item.get("description"));
    let icon = text(item.get("icon"));
    let applicability = OptionApplicability {
        controllers: strings(item.get("controller")).unwrap_or_default(),
        resources: strings(item.get("resource")).unwrap_or_default(),
    };
    let kind = item
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("select")
        .to_ascii_lowercase();
    let cases = item
        .get("cases")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|case| OptionCase {
                    label: text(case.get("label")).unwrap_or_else(|| {
                        case.get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string()
                    }),
                    description: text(case.get("description")),
                    icon: text(case.get("icon")),
                    options: strings(case.get("option")).unwrap_or_default(),
                    pipeline_override: case
                        .get("pipeline_override")
                        .cloned()
                        .unwrap_or_else(|| json!({})),
                    name: case
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    let default_case = item.get("default_case").cloned();

    let option = match kind.as_str() {
        "select" => OptionDefinition::Select {
            name: name.to_string(),
            label,
            description,
            cases,
            default_case: default_case.and_then(default_string),
            icon,
            applicability,
        },
        "switch" => OptionDefinition::Switch {
            name: name.to_string(),
            label,
            description,
            cases,
            default_case: default_case.and_then(default_string),
            icon,
            applicability,
        },
        "checkbox" => OptionDefinition::Checkbox {
            name: name.to_string(),
            label,
            description,
            cases,
            default_cases: default_case
                .map(|value| match value {
                    Value::Array(items) => items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect(),
                    Value::String(value) => vec![value],
                    _ => Vec::new(),
                })
                .unwrap_or_default(),
            min_count: item
                .get("min_count")
                .and_then(Value::as_u64)
                .map(|value| value as u32),
            max_count: item
                .get("max_count")
                .and_then(Value::as_u64)
                .map(|value| value as u32),
            icon,
            applicability,
        },
        "input" | "hotkey" => {
            let fields = item.get(if kind == "input" { "inputs" } else { "hotkeys" });
            if kind == "input" {
                let mut inputs = match fields {
                    Some(fields) => {
                        serde_json::from_value::<Vec<InputFieldDefinition>>(fields.clone())
                            .map_err(|source| ProjectError::InputDefinition {
                                option: name.to_string(),
                                source,
                            })?
                    }
                    None => Vec::new(),
                };
                if let Some(raw_inputs) = fields.and_then(Value::as_array) {
                    for (input, raw_input) in inputs.iter_mut().zip(raw_inputs) {
                        input.label =
                            text(raw_input.get("label")).unwrap_or_else(|| input.name.clone());
                        input.description = text(raw_input.get("description"));
                        input.placeholder = text(raw_input.get("placeholder"));
                    }
                }
                OptionDefinition::Input {
                    name: name.to_string(),
                    label,
                    description,
                    inputs,
                    pipeline_override: item
                        .get("pipeline_override")
                        .cloned()
                        .unwrap_or_else(|| json!({})),
                    icon,
                    applicability,
                }
            } else {
                let mut hotkeys = fields
                    .map(|fields| {
                        serde_json::from_value::<Vec<HotkeyFieldDefinition>>(fields.clone())
                            .map_err(|source| ProjectError::InputDefinition {
                                option: name.to_string(),
                                source,
                            })
                    })
                    .transpose()?
                    .unwrap_or_default();
                if let Some(raw_hotkeys) = fields.and_then(Value::as_array) {
                    for (hotkey, raw_hotkey) in hotkeys.iter_mut().zip(raw_hotkeys) {
                        hotkey.label =
                            text(raw_hotkey.get("label")).unwrap_or_else(|| hotkey.name.clone());
                        hotkey.description = text(raw_hotkey.get("description"));
                    }
                }
                OptionDefinition::Hotkey {
                    name: name.to_string(),
                    label,
                    description,
                    hotkeys,
                    pipeline_override: item
                        .get("pipeline_override")
                        .cloned()
                        .unwrap_or_else(|| json!({})),
                    icon,
                    applicability,
                }
            }
        }
        other => return Err(ProjectError::UnsupportedController(other.to_string())),
    };
    Ok(option)
}

fn default_string(value: Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value),
        Value::Array(items) => items.first().and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

fn parse_template_pretasks(
    value: Option<&Value>,
    pretasks: &[PretaskDefinition],
    options: &BTreeMap<String, OptionDefinition>,
) -> Result<Option<Vec<TemplatePretask>>, ProjectError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .ok_or_else(|| ProjectError::PresetPretask("expected an array".into()))?;
    let mut result = Vec::new();
    for item in items {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| ProjectError::PresetPretask("name is required".into()))?;
        if !pretasks
            .iter()
            .any(|task| task.explicit_name.as_deref() == Some(name))
        {
            continue;
        }
        let enabled = match item.get("enabled") {
            None => true,
            Some(Value::Bool(enabled)) => *enabled,
            _ => {
                return Err(ProjectError::PresetPretask(
                    "enabled must be boolean".into(),
                ))
            }
        };
        let mut option = item
            .get("option")
            .and_then(Value::as_object)
            .map(parse_option_values)
            .unwrap_or_default();
        super::preset::remove_password_values(options, &mut option);
        result.push(TemplatePretask {
            name: name.to_string(),
            enabled,
            option,
        });
    }
    Ok(Some(result))
}

fn parse_option_values(values: &Map<String, Value>) -> BTreeMap<String, OptionValue> {
    values
        .iter()
        .filter_map(|(name, value)| {
            let parsed = match value {
                Value::String(case) => OptionValue::Single { case: case.clone() },
                Value::Array(cases) => OptionValue::Multiple {
                    cases: cases
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect(),
                },
                Value::Object(values) => OptionValue::Inputs {
                    values: values
                        .iter()
                        .filter_map(|(key, value)| {
                            value.as_str().map(|value| (key.clone(), value.to_string()))
                        })
                        .collect(),
                },
                _ => return None,
            };
            Some((name.clone(), parsed))
        })
        .collect()
}

fn merge_imports(root: &Path, document: Value) -> Result<Value, ProjectError> {
    merge_document(root, document, &mut Vec::new())
}

fn merge_document(
    root: &Path,
    document: Value,
    stack: &mut Vec<PathBuf>,
) -> Result<Value, ProjectError> {
    let imports = strings(document.get("import")).unwrap_or_default();
    let mut merged = document.clone();
    for import in imports {
        let child_path = normalize_path(root, &import);
        if stack.contains(&child_path) {
            continue;
        }
        let child = read_json(&child_path)?;
        let child = merge_child(root, child, child_path, stack)?;
        merged = merge_fragment(merged, child);
    }
    Ok(merged)
}

fn merge_child(
    root: &Path,
    child: Value,
    child_path: PathBuf,
    stack: &mut Vec<PathBuf>,
) -> Result<Value, ProjectError> {
    stack.push(child_path);
    let imports = strings(child.get("import")).unwrap_or_default();
    let mut result = child;
    for import in imports {
        let import_path = normalize_path(root, &import);
        if stack.contains(&import_path) {
            continue;
        }
        let imported = read_json(&import_path)?;
        let imported = merge_child(root, imported, import_path, stack)?;
        result = merge_fragment(result, imported);
    }
    stack.pop();
    Ok(result)
}

fn merge_fragment(mut base: Value, imported: Value) -> Value {
    if let Some(incoming) = imported.get("pretask") {
        let mut tasks = match base.get("pretask") {
            Some(Value::Array(items)) => items.clone(),
            Some(Value::Object(_)) => vec![base["pretask"].clone()],
            _ => Vec::new(),
        };
        match incoming {
            Value::Array(items) => tasks.extend(items.clone()),
            Value::Object(_) => tasks.push(incoming.clone()),
            _ => {}
        }
        if let Some(object) = base.as_object_mut() {
            object.insert("pretask".to_string(), Value::Array(tasks));
        }
    }
    const MERGE_ARRAYS: [&str; 5] = ["task", "preset", "group", "setting", "global_option"];
    for key in MERGE_ARRAYS {
        if let (Some(existing), Some(incoming)) = (
            base.get_mut(key).and_then(Value::as_array_mut),
            imported.get(key).and_then(Value::as_array),
        ) {
            existing.extend(incoming.clone());
        } else if let Some(incoming) = imported.get(key) {
            if let Some(object) = base.as_object_mut() {
                object.insert(key.to_string(), incoming.clone());
            }
        }
    }
    // PI import semantics keep the first declaration, including across nested
    // imports. Other ordered arrays (tasks, presets, settings) remain appended.
    for key in ["group", "global_option"] {
        if let Some(items) = base.get_mut(key).and_then(Value::as_array_mut) {
            let mut seen = std::collections::BTreeSet::new();
            items.retain(|item| {
                let identity = if key == "group" {
                    item.get("name")
                } else {
                    Some(item)
                };
                identity
                    .and_then(Value::as_str)
                    .is_none_or(|name| seen.insert(name.to_string()))
            });
        }
    }
    if let Some(incoming) = imported.get("option").and_then(Value::as_object) {
        if let Some(existing) = base.get_mut("option").and_then(Value::as_object_mut) {
            for (key, value) in incoming {
                existing.insert(key.clone(), value.clone());
            }
        } else if let Some(object) = base.as_object_mut() {
            object.insert("option".to_string(), Value::Object(incoming.clone()));
        }
    }
    base
}

fn read_json(path: &Path) -> Result<Value, ProjectError> {
    let contents = fs::read_to_string(path).map_err(|source| ProjectError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let options = ParseOptions {
        allow_comments: true,
        allow_trailing_commas: true,
        allow_loose_object_property_names: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
        allow_bare_decimal_point_numbers: false,
        allow_non_finite_numbers: false,
        allow_extended_string_escapes: false,
    };
    parse_to_serde_value(&contents, &options).map_err(|source| ProjectError::Json {
        path: path.to_path_buf(),
        source,
    })
}

fn load_translations(
    root: &Path,
    document: &Value,
    language: &str,
) -> Result<BTreeMap<String, String>, ProjectError> {
    let path = document
        .get("languages")
        .and_then(|languages| languages.get(language))
        .and_then(Value::as_str)
        .map(|relative| normalize_path(root, relative));
    let Some(path) = path else {
        return Ok(BTreeMap::new());
    };
    let value = read_json(&path)?;
    Ok(value
        .as_object()
        .map(|values| {
            values
                .iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default())
}

fn localize(value: Option<&str>, translations: &BTreeMap<String, String>) -> Option<String> {
    let value = value?;
    if let Some(key) = value.strip_prefix('$') {
        translations.get(key).cloned()
    } else {
        Some(value.to_string())
    }
}

/// MaaFwApp's project-file detection: a single-line value carrying path
/// features (`./`/`../` prefixes, document extensions, path separators, or
/// ALL-CAPS simple names such as `LICENSE`) is a candidate that gets read from
/// the project root; whether it really is a file is decided by the read, and a
/// failure falls back to the literal text.
///
/// Candidates may hold non-ASCII characters (`announcement/1.简介.md`) and
/// spaces: M9A declares its announcements as `$Welcome.N` keys resolving to
/// bare Chinese file names, so an ASCII-only guard would show the file name
/// instead of the announcement body. Remote URLs, multi-line text and HTML
/// stay literal.
fn is_project_file_candidate(content: &str) -> bool {
    if content.starts_with("https://") || content.starts_with("http://") {
        return false;
    }
    if content.contains('\r') || content.contains('\n') || content.contains('\0') {
        return false;
    }
    if content.starts_with("./")
        || content.starts_with("../")
        || content.starts_with(".\\")
        || content.starts_with("..\\")
    {
        return true;
    }
    if content.contains('<') || content.contains('>') {
        return false;
    }
    let lower = content.to_ascii_lowercase();
    if [".md", ".txt", ".json", ".html", ".htm"]
        .iter()
        .any(|extension| lower.ends_with(extension))
    {
        return true;
    }
    let mut chars = content.chars();
    if chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return true;
    }
    content.contains('/') || content.contains('\\')
}

/// Contact/license bodies follow MaaFwApp's `description` semantics: the
/// `$i18n` lookup runs first, then a file-path-shaped value is read from the
/// project root. A missing or unreadable file falls back to the literal text
/// so a bad reference never fails the project load.
fn description_body(
    root: &Path,
    value: Option<&Value>,
    translations: &BTreeMap<String, String>,
) -> Option<String> {
    let resolved = localize(value.and_then(Value::as_str), translations)?;
    if !is_project_file_candidate(&resolved) {
        return Some(resolved);
    }
    let relative = resolved.strip_prefix("./").unwrap_or(&resolved);
    Some(read_project_text(root, relative).unwrap_or(resolved))
}

/// Reads a UTF-8 file inside the project root. Absolute paths and `..` climbs
/// that would leave the root yield `None` instead of escaping it. Backslashes
/// are separators on the desktop clients but plain filename characters on
/// Android, so normalize them before resolving.
fn read_project_text(root: &Path, relative: &str) -> Option<String> {
    let relative = relative.replace('\\', "/");
    let path = Path::new(&relative);
    let mut depth = 0usize;
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => depth = depth.checked_sub(1)?,
            std::path::Component::Normal(_) => depth += 1,
            std::path::Component::CurDir => {}
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return None,
        }
    }
    fs::read_to_string(root.join(path)).ok()
}

/// Some resource projects write announcement assets with root-relative Markdown
/// paths while the body itself lives beside the assets. Resolve those targets
/// against the body's directory before the source path is lost in the body text.
fn rewrite_root_relative_targets(source: &str, body: &str) -> String {
    static MARKDOWN_TARGET: OnceLock<Regex> = OnceLock::new();
    let pattern = MARKDOWN_TARGET.get_or_init(|| {
        Regex::new(r#"(!?\[[^\]]*\]\(\s*)([^)\s]+)"#).expect("Markdown target regex must compile")
    });

    pattern
        .replace_all(body, |captures: &regex::Captures| {
            let target = captures[2].trim();
            let replacement =
                resolve_body_target(source, target).unwrap_or_else(|| target.to_string());
            format!("{}{}", &captures[1], replacement)
        })
        .into_owned()
}

fn resolve_body_target(source: &str, target: &str) -> Option<String> {
    // Query and fragment suffixes never name a project file; the renderer strips
    // them again before requesting an image.
    let target = target.split(['?', '#']).next()?;
    if !target.starts_with('/') || target.starts_with("//") {
        return None;
    }

    let source = source.replace('\\', "/");
    let source_directory = Path::new(&source).parent()?;
    let mut segments = Vec::new();
    for component in source_directory.components() {
        match component {
            std::path::Component::Normal(part) => {
                segments.push(part.to_string_lossy().into_owned())
            }
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    for component in Path::new(target.strip_prefix('/')?).components() {
        match component {
            std::path::Component::Normal(part) => {
                segments.push(part.to_string_lossy().into_owned())
            }
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }

    (!segments.is_empty()).then(|| segments.join("/"))
}

fn normalize_path(root: &Path, relative: &str) -> PathBuf {
    let path = Path::new(relative);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn array<'a>(value: &'a Value, key: &str) -> Vec<&'a Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| items.iter().collect())
        .unwrap_or_default()
}

pub(crate) fn strings(value: Option<&Value>) -> Option<Vec<String>> {
    value.and_then(Value::as_array).map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_anonymous_pretasks_and_optional_field_labels() {
        let project = ProjectLoader::default().load_embedded(serde_json::json!({
            "interface_version": 2, "name": "test", "pretask": [
                {"exec": "python"}, {"exec": "python"},
                {"name": "python#0", "exec": "explicit", "label": "$label", "description": "$description", "icon": "$icon"}
            ], "option": {
                "text": {"type": "input", "inputs": [{"name": "token"}]},
                "key": {"type": "hotkey", "hotkeys": [{"name": "attack"}]}
            }
        }), BTreeMap::from([("label".into(), "Localized".into()), ("description".into(), "Help".into()), ("icon".into(), "icon.png".into())]), "en_us").unwrap();
        assert_eq!(project.pretasks[0].name, "python#0#");
        assert_eq!(project.pretasks[1].name, "python#1");
        assert_eq!(project.pretasks[0].label, "python");
        assert!(project.pretasks[0].explicit_name.is_none());
        assert_eq!(
            project.pretasks[2].explicit_name.as_deref(),
            Some("python#0")
        );
        assert_eq!(project.pretasks[2].label, "Localized");
        assert_eq!(project.pretasks[2].description.as_deref(), Some("Help"));
        assert_eq!(project.pretasks[2].icon.as_deref(), Some("icon.png"));
        let OptionDefinition::Input { inputs, .. } = &project.options["text"] else {
            panic!()
        };
        assert_eq!(inputs[0].label, "token");
        let OptionDefinition::Hotkey { hotkeys, .. } = &project.options["key"] else {
            panic!()
        };
        assert_eq!(hotkeys[0].label, "attack");
    }

    #[test]
    fn rejects_malformed_pretasks_and_duplicate_explicit_names() {
        for pretask in [
            serde_json::json!({}),
            serde_json::json!({"exec": ""}),
            serde_json::json!({"exec": "python", "args": [1]}),
            serde_json::json!({"exec": "python", "args": "bad"}),
            serde_json::json!({"exec": "python", "name": ""}),
            serde_json::json!({"exec": "python", "option": ["missing"]}),
            serde_json::json!([{"name": "same", "exec": "a"}, {"name": "same", "exec": "b"}]),
            serde_json::json!(1),
        ] {
            assert!(ProjectLoader::default()
                .load_value(
                    ".",
                    serde_json::json!({
                        "interface_version": 2, "name": "test", "pretask": pretask
                    }),
                    "en_us"
                )
                .is_err());
        }
    }

    #[test]
    fn imported_groups_and_global_options_keep_the_first_occurrence() {
        let main = json!({
            "group": [{"name": "daily", "label": "Main"}],
            "global_option": ["Mode"],
            "task": [{"name": "Main"}]
        });
        let first = merge_fragment(
            json!({
                "group": [{"name": "daily", "label": "Imported"}, {"name": "extra", "label": "First"}],
                "global_option": ["Mode", "Extra"]
            }),
            json!({
                "group": [{"name": "extra", "label": "Nested"}],
                "global_option": ["Extra", "Nested"]
            }),
        );
        let merged = merge_fragment(
            merge_fragment(main, first),
            json!({
                "group": [{"name": "daily", "label": "Second"}],
                "global_option": ["Nested", "Last"],
                "task": [{"name": "Main"}]
            }),
        );
        assert_eq!(
            merged["group"],
            json!([
                {"name": "daily", "label": "Main"}, {"name": "extra", "label": "First"}
            ])
        );
        assert_eq!(
            merged["global_option"],
            json!(["Mode", "Extra", "Nested", "Last"])
        );
        assert_eq!(merged["task"], json!([{"name": "Main"}, {"name": "Main"}]));
    }

    #[test]
    fn merges_single_and_array_pretasks_in_order() {
        let main = serde_json::json!({ "pretask": { "exec": "main" } });
        let first = serde_json::json!({ "pretask": [{ "exec": "first" }] });
        let second = serde_json::json!({ "pretask": { "exec": "second" } });
        let result = super::merge_fragment(super::merge_fragment(main, first), second);
        assert_eq!(
            result["pretask"],
            serde_json::json!([
                { "exec": "main" }, { "exec": "first" }, { "exec": "second" }
            ])
        );
    }
    use super::*;

    #[test]
    fn loads_interface_and_locale_from_a_filesystem_project_root() {
        let root = std::env::temp_dir().join(format!(
            "maa_tauri_android-project-loader-{}-filesystem",
            std::process::id()
        ));
        fs::create_dir_all(root.join("locale")).expect("temp project locale should be created");
        fs::write(
            root.join("interface.json"),
            r#"{
                "interface_version": 2,
                "name": "profiled",
                "label": "$profiled",
                "languages": {"zh_cn": "locale/zh_cn.json"},
                "resource": [{"name": "base", "path": ["resource/base"]}],
                "task": [{
                    "name": "Start",
                    "entry": "Start",
                    "pipeline_override": {"Start": {"next": ["Login"]}}
                }]
            }"#,
        )
        .expect("interface should be written");
        fs::write(
            root.join("locale/zh_cn.json"),
            r#"{"profiled": "配置项目"}"#,
        )
        .expect("locale should be written");

        let result = ProjectLoader::default().load(root.join("interface.json"), "zh_cn");
        let project = result.expect("filesystem interface should load");

        assert_eq!(project.root, root.to_string_lossy());
        assert_eq!(project.label, "配置项目");
        assert_eq!(project.resources[0].paths, vec!["resource/base"]);
        assert_eq!(
            project.tasks[0].pipeline_override,
            json!({"Start": {"next": ["Login"]}})
        );

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn loads_interface_and_locale_with_jsonc_syntax() {
        let root = std::env::temp_dir().join(format!(
            "maa_tauri_android-project-loader-{}-jsonc",
            std::process::id()
        ));
        fs::create_dir_all(root.join("locale")).expect("temp project locale should be created");
        fs::write(
            root.join("interface.json"),
            r#"{
                // Desktop Project Interface files commonly carry comments.
                "interface_version": 2,
                "name": "profiled",
                "label": "$profiled",
                "languages": {"zh_cn": "locale/zh_cn.jsonc"},
                "resource": [{
                    "name": "base",
                    "path": ["resource/base"],
                }],
                "task": [{
                    "name": "Start",
                    "entry": "Start",
                }],
            }"#,
        )
        .expect("interface should be written");
        fs::write(
            root.join("locale/zh_cn.jsonc"),
            r#"{
                /* Locale files use the same reader. */
                "profiled": "配置项目",
            }"#,
        )
        .expect("locale should be written");

        let project = ProjectLoader::default()
            .load(root.join("interface.json"), "zh_cn")
            .expect("JSONC interface should load");

        assert_eq!(project.label, "配置项目");
        assert_eq!(
            project
                .tasks
                .iter()
                .map(|task| task.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Start"]
        );

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rejects_malformed_jsonc() {
        let root = std::env::temp_dir().join(format!(
            "maa_tauri_android-project-loader-{}-malformed-jsonc",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("temp project should be created");
        fs::write(root.join("interface.json"), r#"{ "name": "#)
            .expect("interface should be written");

        let result = ProjectLoader::default().load(root.join("interface.json"), "zh_cn");

        assert!(matches!(result, Err(ProjectError::Json { .. })));

        fs::remove_dir_all(&root).ok();
    }

    /// The interface's own controller list is never surfaced: Android always runs
    /// the native controller, and the declared Adb entry is only kept for its name.
    #[test]
    fn exposes_a_single_android_controller_whatever_the_interface_declares() {
        let project = ProjectLoader::default()
            .load_value(
                "/tmp",
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "controller": [
                        {"name": "PC", "type": "Win32"},
                        {"name": "ADB", "label": "$Controller.Adb", "type": "Adb"},
                        {"name": "PlayCover", "type": "PlayCover"}
                    ],
                    "resource": [{
                        "name": "base",
                        "path": ["resource/base"],
                        "controller": ["ADB"]
                    }],
                    "task": [{
                        "name": "Start",
                        "entry": "Start",
                        "controller": ["ADB"]
                    }]
                }),
                "en_us",
            )
            .expect("an interface with an Adb controller should load");

        assert_eq!(project.controllers.len(), 1);
        let controller = &project.controllers[0];
        assert_eq!(controller.name, "ADB");
        assert_eq!(controller.label, "Android");
        assert_eq!(controller.controller_type, "AndroidNative");
    }

    #[test]
    fn localizes_setting_sections_and_defaults_them_to_expanded() {
        let project = ProjectLoader::default()
            .load_embedded(
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "controller": [{"name": "ADB", "type": "Adb"}],
                    "resource": [{"name": "base", "path": ["resource/base"]}],
                    "setting": [
                        {
                            "name": "advanced",
                            "label": "$setting.advanced",
                            "description": "$setting.advancedDescription",
                            "icon": "assets/advanced.png",
                            "default_expand": false,
                            "option": ["Retry", "Ghost"]
                        },
                        {"name": "basic", "option": ["Username"]}
                    ]
                }),
                BTreeMap::from([
                    ("setting.advanced".to_string(), "Advanced".to_string()),
                    (
                        "setting.advancedDescription".to_string(),
                        "Advanced settings".to_string(),
                    ),
                ]),
                "en_us",
            )
            .expect("a project with setting sections should load");

        assert_eq!(project.setting_sections.len(), 2);
        let advanced = &project.setting_sections[0];
        assert_eq!(advanced.name, "advanced");
        assert_eq!(advanced.label, "Advanced");
        assert_eq!(advanced.description.as_deref(), Some("Advanced settings"));
        assert_eq!(advanced.icon.as_deref(), Some("assets/advanced.png"));
        assert!(!advanced.default_expand);
        assert_eq!(advanced.options, vec!["Retry", "Ghost"]);
        assert_eq!(project.setting_sections[1].label, "basic");
        assert!(project.setting_sections[1].default_expand);
    }

    #[test]
    fn merges_setting_sections_from_imported_fragments() {
        let root = std::env::temp_dir().join(format!(
            "maa_tauri_android-project-loader-{}-setting",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("temp project should be created");
        fs::write(
            root.join("interface.json"),
            r#"{
                "interface_version": 2,
                "name": "profiled",
                "import": ["settings.json"],
                "controller": [{"name": "ADB", "type": "Adb"}],
                "resource": [{"name": "base", "path": ["resource/base"]}],
                "setting": [{"name": "main", "option": ["Retry"]}]
            }"#,
        )
        .expect("interface should be written");
        fs::write(
            root.join("settings.json"),
            r#"{"setting": [{"name": "imported", "default_expand": false}]}"#,
        )
        .expect("import should be written");

        let project = ProjectLoader::default()
            .load(root.join("interface.json"), "en_us")
            .expect("imported setting sections should load");

        assert_eq!(
            project
                .setting_sections
                .iter()
                .map(|section| section.name.as_str())
                .collect::<Vec<_>>(),
            vec!["main", "imported"]
        );
        assert!(!project.setting_sections[1].default_expand);

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn falls_back_to_a_synthetic_controller_without_an_adb_entry() {
        let project = ProjectLoader::default()
            .load_value(
                "/tmp",
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "controller": [{"name": "PC", "type": "Win32"}],
                    "resource": [{"name": "base", "path": ["resource/base"]}]
                }),
                "en_us",
            )
            .expect("an interface without an Adb controller should still load");

        assert_eq!(project.controllers.len(), 1);
        assert_eq!(project.controllers[0].name, "Android");
        assert_eq!(project.controllers[0].controller_type, "AndroidNative");
    }

    #[test]
    fn loads_imported_options_from_pinned_m9a_project() {
        let interface = Path::new("../resource/m9a/interface.json");
        if !interface.is_file() {
            return;
        }

        let project = ProjectLoader::default()
            .load(interface, "zh_cn")
            .expect("pinned M9A project should load");

        assert_eq!(project.name, "m9a");
        assert!(project
            .resources
            .iter()
            .any(|resource| resource.name == "官服"));
        assert!(project.tasks.iter().any(|task| task.name == "收取荒原"));
        assert!(project.options.contains_key("好梦井"));
    }

    #[test]
    fn preserves_controller_attach_resource_path() {
        let project = ProjectLoader::default()
            .load_value(
                "/tmp",
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "controller": [{
                        "name": "ADB",
                        "type": "Adb",
                        "attach_resource_path": ["resource/extra"]
                    }],
                    "resource": [{"name": "base", "path": ["resource/base"]}]
                }),
                "en_us",
            )
            .expect("an interface with attached resources should load");

        let controller = &project.controllers[0];
        assert_eq!(
            controller.raw["attach_resource_path"],
            json!(["resource/extra"])
        );
    }

    #[test]
    fn parses_telemetry_with_protocol_defaults() {
        let project = ProjectLoader::default()
            .load_value(
                "/tmp",
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "telemetry": {
                        "sentry": { "dsn": "https://key@sentry.test/1" }
                    },
                    "controller": [{"name": "ADB", "type": "Adb"}],
                    "resource": [{"name": "base", "path": ["resource/base"]}]
                }),
                "en_us",
            )
            .expect("an interface with telemetry should load");

        let telemetry = project
            .metadata
            .telemetry
            .expect("telemetry should be parsed");
        assert_eq!(telemetry.dsn.as_deref(), Some("https://key@sentry.test/1"));
        assert!(telemetry.tracing);
        assert_eq!(telemetry.traces_sample_rate, 1.0);
        assert_eq!(telemetry.failure_attachments_sample_rate, 1.0);
        assert!(telemetry.environment.is_none());
    }

    /// The interface's `pipeline_type` is optional; absent fields are strings.
    #[test]
    fn defaults_input_pipeline_type_to_string() {
        let project = ProjectLoader::default()
            .load_value(
                "/tmp",
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "controller": [{"name": "ADB", "type": "Adb"}],
                    "resource": [{"name": "base", "path": ["resource/base"]}],
                    "option": {
                        "Consent": {
                            "type": "input",
                            "inputs": [{
                                "name": "consent_text",
                                "label": "必须输入“我同意”",
                                "default": "",
                                "verify": "^我同意$",
                                "pattern_msg": "必须输入“我同意”"
                            }],
                            "pipeline_override": {}
                        }
                    }
                }),
                "zh_cn",
            )
            .expect("an input without pipeline_type should load");

        let OptionDefinition::Input { inputs, .. } =
            project.options.get("Consent").expect("option should load")
        else {
            panic!("Consent should be an input option");
        };
        assert_eq!(inputs[0].pipeline_type, PipelineType::String);
    }

    #[test]
    fn localizes_optional_input_placeholders() {
        let project = ProjectLoader::default()
            .load_embedded(
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "controller": [{"name": "ADB", "type": "Adb"}],
                    "resource": [{"name": "base", "path": ["resource/base"]}],
                    "option": {
                        "Consent": {
                            "type": "input",
                            "inputs": [
                                {
                                    "name": "consent_text",
                                    "label": "Consent text",
                                    "placeholder": "$Consent.Placeholder"
                                },
                                {"name": "nickname", "label": "Nickname"}
                            ],
                            "pipeline_override": {}
                        }
                    }
                }),
                BTreeMap::from([(
                    "Consent.Placeholder".to_string(),
                    "Enter I agree".to_string(),
                )]),
                "en_us",
            )
            .expect("an input with placeholders should load");

        let OptionDefinition::Input { inputs, .. } =
            project.options.get("Consent").expect("option should load")
        else {
            panic!("Consent should be an input option");
        };
        assert_eq!(inputs[0].placeholder.as_deref(), Some("Enter I agree"));
        assert_eq!(inputs[1].placeholder, None);
    }

    #[test]
    fn localizes_input_and_hotkey_fields() {
        let project = ProjectLoader::default()
            .load_embedded(
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "controller": [{"name": "ADB", "type": "Adb"}],
                    "resource": [{"name": "base", "path": ["resource/base"]}],
                    "option": {
                        "Consent": {
                            "type": "input",
                            "inputs": [{
                                "name": "consent_text",
                                "label": "$Consent.Label",
                                "description": "$Consent.Description"
                            }]
                        },
                        "Controls": {
                            "type": "hotkey",
                            "label": "$Controls.Label",
                            "hotkeys": [{
                                "name": "attack",
                                "label": "$Controls.Attack.Label",
                                "description": "$Controls.Attack.Description",
                                "default": "A"
                            }]
                        }
                    }
                }),
                BTreeMap::from([
                    ("Consent.Label".to_string(), "Consent text".to_string()),
                    (
                        "Consent.Description".to_string(),
                        "Enter I agree".to_string(),
                    ),
                    ("Controls.Label".to_string(), "Controls".to_string()),
                    ("Controls.Attack.Label".to_string(), "Attack".to_string()),
                    (
                        "Controls.Attack.Description".to_string(),
                        "Attack the target".to_string(),
                    ),
                ]),
                "en_us",
            )
            .expect("input and hotkey fields should load");

        let OptionDefinition::Input { inputs, .. } =
            project.options.get("Consent").expect("option should load")
        else {
            panic!("Consent should be an input option");
        };
        assert_eq!(inputs[0].label, "Consent text");
        assert_eq!(inputs[0].description.as_deref(), Some("Enter I agree"));

        let OptionDefinition::Hotkey { label, hotkeys, .. } =
            project.options.get("Controls").expect("option should load")
        else {
            panic!("Controls should be a hotkey option");
        };
        assert_eq!(label, "Controls");
        assert_eq!(hotkeys[0].label, "Attack");
        assert_eq!(hotkeys[0].description.as_deref(), Some("Attack the target"));
    }

    #[test]
    fn filters_presets_by_android_controller() {
        let project = ProjectLoader::default()
            .load_embedded(
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "controller": [{"name": "ADB", "type": "Adb"}],
                    "resource": [{"name": "base", "path": ["resource/base"]}],
                    "preset": [
                        {"name": "all"},
                        {"name": "android", "controller": ["ADB"]},
                        {"name": "desktop", "controller": ["PC"]}
                    ]
                }),
                BTreeMap::new(),
                "en_us",
            )
            .expect("project should load");
        assert_eq!(
            project
                .presets
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            vec!["all", "android"]
        );
    }

    #[test]
    fn parses_mxu_input_control_types() {
        let project = ProjectLoader::default()
            .load_embedded(
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "controller": [{"name": "ADB", "type": "Adb"}],
                    "resource": [{"name": "base", "path": ["resource/base"]}],
                    "option": {
                        "Schedule": {
                            "type": "input",
                            "inputs": [
                                {
                                    "name": "start_time",
                                    "label": "Start time",
                                    "default": "08:00",
                                    "input_type": "time"
                                },
                                {
                                    "name": "config",
                                    "label": "Config",
                                    "input_type": "file"
                                },
                                {
                                    "name": "directory",
                                    "label": "Directory",
                                    "input_type": "directory"
                                }
                            ],
                            "pipeline_override": {}
                        }
                    }
                }),
                BTreeMap::new(),
                "en_us",
            )
            .expect("MXU input control types should load");

        let OptionDefinition::Input { inputs, .. } =
            project.options.get("Schedule").expect("option should load")
        else {
            panic!("Schedule should be an input option");
        };
        assert_eq!(inputs[0].input_type, InputType::Time);
        assert_eq!(inputs[1].input_type, InputType::File);
        assert_eq!(inputs[2].input_type, InputType::Directory);
    }

    #[test]
    fn rejects_unknown_input_control_type() {
        let error = ProjectLoader::default()
            .load_embedded(
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "controller": [{"name": "ADB", "type": "Adb"}],
                    "resource": [{"name": "base", "path": ["resource/base"]}],
                    "option": {
                        "Schedule": {
                            "type": "input",
                            "inputs": [{
                                "name": "start_time",
                                "label": "Start time",
                                "input_type": "clock"
                            }],
                            "pipeline_override": {}
                        }
                    }
                }),
                BTreeMap::new(),
                "en_us",
            )
            .expect_err("an unknown input control type should fail");

        assert!(error.to_string().contains("unknown variant"));
    }

    /// M9A-style interfaces reference contact/license as project files
    /// (`"contact": "CONTACT"`); the loader materializes their contents.
    #[test]
    fn materializes_contact_and_license_file_references_from_the_project_root() {
        let root = std::env::temp_dir().join(format!(
            "maa_tauri_android-project-loader-{}-about-files",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("temp project root should be created");
        fs::write(root.join("CONTACT"), "QQ group: 123456\n")
            .expect("contact file should be written");
        fs::write(root.join("LICENSE"), "# License\n\nGPL-3.0.")
            .expect("license file should be written");
        fs::write(
            root.join("interface.json"),
            r#"{
                "interface_version": 2,
                "name": "profiled",
                "contact": "CONTACT",
                "license": "./LICENSE",
                "resource": [{"name": "base", "path": ["resource/base"]}]
            }"#,
        )
        .expect("interface should be written");

        let project = ProjectLoader::default()
            .load(root.join("interface.json"), "zh_cn")
            .expect("interface with about files should load");

        assert_eq!(
            project.metadata.contact.as_deref(),
            Some("QQ group: 123456\n")
        );
        assert_eq!(
            project.metadata.license.as_deref(),
            Some("# License\n\nGPL-3.0.")
        );

        fs::remove_dir_all(&root).ok();
    }

    /// Plain text stays as-is, and a file-shaped value whose file is missing
    /// falls back to the literal string instead of failing the load.
    #[test]
    fn keeps_literal_contact_and_license_text_without_a_backing_file() {
        let root = std::env::temp_dir().join(format!(
            "maa_tauri_android-project-loader-{}-about-empty",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("temp project root should be created");
        let project = ProjectLoader::default()
            .load_value(
                &root,
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "contact": "QQ群: 669689256",
                    "license": "MIT",
                    "github": "https://github.com/owner/repo",
                    "resource": [{"name": "base", "path": ["resource/base"]}]
                }),
                "en_us",
            )
            .expect("an interface with literal about text should load");

        assert_eq!(project.metadata.contact.as_deref(), Some("QQ群: 669689256"));
        assert_eq!(project.metadata.license.as_deref(), Some("MIT"));

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn materializes_welcome_text_local_files_and_i18n_in_declaration_order() {
        let root = std::env::temp_dir().join(format!(
            "maa_tauri_android-project-loader-{}-welcome",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("temp project root should be created");
        fs::create_dir_all(root.join("locale")).expect("temp locale should be created");
        fs::write(root.join("LOCAL.md"), "# Local announcement\n")
            .expect("welcome file should be written");
        fs::write(
            root.join("interface.json"),
            r#"{
                "interface_version": 2,
                "name": "profiled",
                "languages": {"en_us": "locale/en_us.json"},
                "welcome": ["direct", "$welcome", "./LOCAL.md", "https://example.test/anno.md"],
                "resource": [{"name": "base", "path": ["resource/base"]}]
            }"#,
        )
        .expect("interface should be written");
        fs::write(
            root.join("locale/en_us.json"),
            r#"{"welcome": "translated announcement"}"#,
        )
        .expect("locale should be written");
        let project = ProjectLoader::default()
            .load(root.join("interface.json"), "en_us")
            .expect("a project with mixed welcome entries should load");

        assert_eq!(
            project.metadata.welcome,
            vec![
                "direct".to_string(),
                "translated announcement".to_string(),
                "# Local announcement\n".to_string(),
                "https://example.test/anno.md".to_string()
            ]
        );
        assert_eq!(
            project.metadata.welcome_declarations,
            vec![
                "direct".to_string(),
                "$welcome".to_string(),
                "./LOCAL.md".to_string(),
                "https://example.test/anno.md".to_string()
            ]
        );
        assert_eq!(project.metadata.welcome_fingerprint, None);
        fs::remove_dir_all(&root).ok();
    }

    /// M9A declares its announcements as `$Welcome.N` keys that resolve to bare
    /// relative paths with Chinese file names (`announcement/1.简介.md`); the
    /// path heuristic must accept them, so the modal shows the body rather than
    /// the file name, and must follow a language switch to that language's file.
    #[test]
    fn materializes_localized_welcome_files_with_non_ascii_names() {
        let root = std::env::temp_dir().join(format!(
            "maa_tauri_android-project-loader-{}-welcome-localized",
            std::process::id()
        ));
        fs::create_dir_all(root.join("locale")).expect("temp locale should be created");
        fs::create_dir_all(root.join("announcement/en_us"))
            .expect("announcement directory should be created");
        fs::write(root.join("announcement/1.简介.md"), "# M9A 长期公告\n")
            .expect("the localized announcement should be written");
        fs::write(
            root.join("announcement/en_us/1.introduction.md"),
            "# M9A announcement\n",
        )
        .expect("the translated announcement should be written");
        fs::write(
            root.join("interface.json"),
            r#"{
                "interface_version": 2,
                "name": "m9a",
                "languages": {
                    "zh_cn": "locale/zh_cn.json",
                    "en_us": "locale/en_us.json"
                },
                "welcome": ["$Welcome.1"],
                "resource": [{"name": "base", "path": ["resource/base"]}]
            }"#,
        )
        .expect("interface should be written");
        fs::write(
            root.join("locale/zh_cn.json"),
            r#"{"Welcome.1": "announcement/1.简介.md"}"#,
        )
        .expect("the zh locale should be written");
        fs::write(
            root.join("locale/en_us.json"),
            r#"{"Welcome.1": "announcement/en_us/1.introduction.md"}"#,
        )
        .expect("the en locale should be written");

        let chinese = ProjectLoader::default()
            .load(root.join("interface.json"), "zh_cn")
            .expect("a project with a localized welcome should load");
        let english = ProjectLoader::default()
            .load(root.join("interface.json"), "en_us")
            .expect("a project with a localized welcome should load");

        assert_eq!(
            chinese.metadata.welcome,
            vec!["# M9A 长期公告\n".to_string()]
        );
        assert_eq!(
            english.metadata.welcome,
            vec!["# M9A announcement\n".to_string()]
        );
        assert_eq!(
            chinese.metadata.welcome_declarations,
            vec!["$Welcome.1".to_string()]
        );
        fs::remove_dir_all(&root).ok();
    }

    /// NarutoMobile keeps announcement images beside its Markdown but writes
    /// them as `/images/...`; the body's source directory must supply the
    /// missing project prefix before the body becomes a detached string.
    #[test]
    fn resolves_root_relative_markdown_targets_against_welcome_files() {
        let root = std::env::temp_dir().join(format!(
            "maa_tauri_android-project-loader-{}-welcome-root-images",
            std::process::id()
        ));
        fs::create_dir_all(root.join("announcement/images"))
            .expect("announcement image directory should be created");
        fs::write(root.join("announcement/images/logo.png"), "png")
            .expect("the announcement image should be written");
        fs::write(
            root.join("announcement/intro.md"),
            "![LOGO](/images/logo.png)",
        )
        .expect("the announcement body should be written");

        let project = ProjectLoader::default()
            .load_value(
                &root,
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "welcome": ["announcement/intro.md"],
                    "resource": [{"name": "base", "path": ["resource/base"]}]
                }),
                "zh_cn",
            )
            .expect("a project with a root-relative announcement image should load");

        assert_eq!(
            project.metadata.welcome,
            vec!["![LOGO](announcement/images/logo.png)".to_string()]
        );

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn keeps_remote_and_unsafe_root_relative_targets_in_welcome_bodies() {
        let body = "![remote](https://example.test/logo.png) \
            ![protocol relative](//example.test/logo.png) \
            ![escape](/../secret.png)";

        assert_eq!(
            rewrite_root_relative_targets("announcement/intro.md", body),
            body
        );
    }

    #[test]
    fn keeps_welcome_declarations_before_i18n_resolution() {
        let root = std::env::temp_dir().join(format!(
            "maa_tauri_android-project-loader-{}-welcome-i18n-url",
            std::process::id()
        ));
        fs::create_dir_all(root.join("locale")).expect("temp locale should be created");
        fs::write(
            root.join("locale/en_us.json"),
            r#"{"notice": "https://example.test/notice.md"}"#,
        )
        .expect("locale should be written");
        let project = ProjectLoader::default()
            .load_value(
                &root,
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "languages": {"en_us": "locale/en_us.json"},
                    "welcome": ["$notice", "$missing"],
                    "resource": [{"name": "base", "path": ["resource/base"]}]
                }),
                "en_us",
            )
            .expect("an interface with localized welcome entries should load");

        assert_eq!(
            project.metadata.welcome,
            vec![
                "https://example.test/notice.md".to_string(),
                "missing".to_string()
            ]
        );
        assert_eq!(
            project.metadata.welcome_declarations,
            vec![
                "https://example.test/notice.md".to_string(),
                "$missing".to_string()
            ]
        );

        fs::remove_dir_all(&root).ok();
    }

    /// References pointing outside the project root are never read; the body
    /// falls back to the literal text.
    #[test]
    fn ignores_file_references_escaping_the_project_root() {
        let root = std::env::temp_dir().join(format!(
            "maa_tauri_android-project-loader-{}-about-escape",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("temp project root should be created");
        let project = ProjectLoader::default()
            .load_value(
                &root,
                json!({
                    "interface_version": 2,
                    "name": "profiled",
                    "contact": "../outside.md",
                    "license": "/etc/LICENSE.md",
                    "resource": [{"name": "base", "path": ["resource/base"]}]
                }),
                "en_us",
            )
            .expect("an interface with escaping about references should load");

        assert_eq!(project.metadata.contact.as_deref(), Some("../outside.md"));
        assert_eq!(project.metadata.license.as_deref(), Some("/etc/LICENSE.md"));

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn parses_custom_controller_library_and_config() {
        let translations = BTreeMap::from([("Custom.Label".to_string(), "自定义设备".to_string())]);
        let parsed = parse_custom_controller(
            &json!({
                "name": "DeviceCustom",
                "label": "$Custom.Label",
                "type": "Custom",
                "custom": {
                    "library": "controllers/libcustom.so",
                    "config": { "port": 5555 }
                }
            }),
            &translations,
        )
        .expect("valid custom controller should parse");

        assert_eq!(parsed.name, "DeviceCustom");
        assert_eq!(parsed.label, "自定义设备");
        assert_eq!(parsed.controller_type, "Custom");
        assert_eq!(
            parsed.spec,
            ControllerSpec::Custom {
                library: "controllers/libcustom.so".to_string(),
                config: serde_json::Map::from_iter([("port".to_string(), json!(5555))]),
            }
        );

        assert!(parse_custom_controller(
            &json!({ "name": "MissingLib", "type": "Custom", "custom": {} }),
            &translations,
        )
        .is_none());
        assert!(parse_custom_controller(
            &json!({ "name": "NotCustom", "type": "Adb" }),
            &translations,
        )
        .is_none());
    }
}
