use crate::owner::OwnerAction;
use crate::response_language::ResponseLanguage;
use crate::session::SessionRuntime;
use codepursuit_core::{ContextLimitSource, ModelContextLimits, ProviderModelIdentity};
use codepursuit_providers::AvailableModel;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingChoice {
    pub(crate) value: String,
    pub(crate) label: String,
}

pub(crate) enum ModelCommand<M> {
    Show(String),
    Select(OwnerAction<M>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiscoveryMenu {
    Effort,
    Thinking,
}

const EFFORT_DEFAULT: &str = "default";
const THINKING_DEFAULT: &str = "default";

pub(crate) fn account_profile_label(account: &codepursuit_core::AccountProfileIdentity) -> String {
    match account {
        codepursuit_core::AccountProfileIdentity::Anonymous => "anonymous".to_owned(),
        codepursuit_core::AccountProfileIdentity::Profile(profile) => {
            format!("profile: {}", profile.as_str())
        }
    }
}

pub(crate) fn effort_selection_display(effort: Option<&str>) -> &str {
    effort.unwrap_or("default (native; omitted)")
}

pub(crate) fn anthropic_thinking_selection_display(
    selection: Option<&codepursuit_storage::AnthropicThinkingSelection>,
) -> String {
    match selection {
        None => "default (native; omitted)".to_owned(),
        Some(selection) => match selection.budget_tokens() {
            Some(budget) => format!("{} {budget}", selection.mode()),
            None => selection.mode().to_owned(),
        },
    }
}

pub(crate) fn gemini_thinking_selection_display(
    selection: Option<&codepursuit_storage::GeminiThinkingSelection>,
) -> String {
    match selection {
        None => "default (native; omitted)".to_owned(),
        Some(selection) => selection.level_value().map_or_else(
            || {
                format!(
                    "budget {}",
                    selection.budget_tokens().expect("budget selection")
                )
            },
            |level| format!("level {level}"),
        ),
    }
}

pub(crate) fn response_language_display(language: ResponseLanguage) -> String {
    format!("{} ({})", language.label(), language.as_str())
}

pub(crate) fn reported_model_limits(model: &AvailableModel) -> String {
    if model.context_tokens.is_none()
        && model.input_tokens.is_none()
        && model.output_tokens.is_none()
    {
        return "unknown".to_owned();
    }
    format!(
        "context={} input={} output={} tokens",
        token_limit_text(model.context_tokens),
        token_limit_text(model.input_tokens),
        token_limit_text(model.output_tokens),
    )
}

pub(crate) fn reported_model_limit_lines(model: &AvailableModel) -> Vec<String> {
    if model.context_tokens.is_none()
        && model.input_tokens.is_none()
        && model.output_tokens.is_none()
    {
        return vec!["limits (tokens): unknown".to_owned()];
    }
    vec![
        "limits (tokens):".to_owned(),
        format!("context: {}", token_limit_text(model.context_tokens)),
        format!("input: {}", token_limit_text(model.input_tokens)),
        format!("output: {}", token_limit_text(model.output_tokens)),
    ]
}

pub(crate) fn anthropic_messages_target(target: &codepursuit_core::ProviderTargetV1) -> bool {
    target.provider_kind().as_str() == "anthropic" && target.api_surface().name() == "messages"
}

pub(crate) fn anthropic_image_input_support(runtime: &SessionRuntime) -> Option<bool> {
    let target = runtime.current_descriptor().provider_target();
    if !anthropic_messages_target(target) {
        return None;
    }
    runtime
        .model_directory_model(target.model())
        .and_then(|model| model.anthropic_image_input_supported)
}

pub(crate) fn image_input_support_label(supported: Option<bool>) -> &'static str {
    match supported {
        Some(true) => "reported supported",
        Some(false) => "reported unsupported",
        None => "unknown",
    }
}

fn image_input_support_advice(supported: Option<bool>) -> Option<&'static str> {
    match supported {
        Some(true) => None,
        Some(false) => Some("/model to refresh or change model"),
        None => Some("/model to refresh"),
    }
}

pub(crate) fn image_input_support_display(supported: Option<bool>) -> String {
    match image_input_support_advice(supported) {
        Some(advice) => format!("{}; {advice}", image_input_support_label(supported)),
        None => image_input_support_label(supported).to_owned(),
    }
}

pub(crate) fn model_images_status(supported: Option<bool>) -> String {
    format!("Model images: {}", image_input_support_display(supported))
}

pub(crate) fn model_limits(model: &AvailableModel) -> Result<Option<ModelContextLimits>, String> {
    match (
        model.context_tokens,
        model.input_tokens,
        model.output_tokens,
    ) {
        (None, None, None) => Ok(None),
        values => ModelContextLimits::new(
            values.0,
            values.1,
            values.2,
            ContextLimitSource::DirectoryObservation,
        )
        .map(Some)
        .map_err(|error| error.to_string()),
    }
}

fn token_limit_text(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".to_owned(), |value| value.to_string())
}

pub(crate) fn confirmed_effort_levels(
    runtime: &SessionRuntime,
    target: &codepursuit_core::ProviderTargetV1,
) -> Vec<String> {
    if target.provider_kind().as_str() == "anthropic" && target.api_surface().name() == "messages" {
        return runtime
            .model_directory_model(target.model())
            .map(|model| model.effort_tokens.clone())
            .unwrap_or_default();
    }
    codepursuit_providers::NativeReasoningEffort::known_levels_for(target)
        .iter()
        .map(|level| (*level).to_owned())
        .collect()
}

pub(crate) fn anthropic_directory_needs_discovery(runtime: &SessionRuntime) -> bool {
    let target = runtime.current_descriptor().provider_target();
    target.provider_kind().as_str() == "anthropic"
        && target.api_surface().name() == "messages"
        && !runtime.model_directory_observed()
}

pub(crate) fn anthropic_thinking_support_for_target(
    runtime: &SessionRuntime,
    target: &codepursuit_core::ProviderTargetV1,
    mode: &str,
) -> Option<bool> {
    if target.provider_kind().as_str() != "anthropic"
        || target.api_surface().name() != "messages"
        || !target.same_connection(runtime.current_descriptor().provider_target())
    {
        return None;
    }
    let model = runtime.model_directory_model(target.model())?;
    match mode {
        "adaptive" => model.anthropic_thinking_adaptive,
        "enabled" => model.anthropic_thinking_enabled,
        _ => None,
    }
}

fn anthropic_thinking_support(runtime: &SessionRuntime, mode: &str) -> Option<bool> {
    anthropic_thinking_support_for_target(
        runtime,
        runtime.current_descriptor().provider_target(),
        mode,
    )
}

fn support_text(supported: Option<bool>) -> &'static str {
    match supported {
        Some(true) => "reported supported",
        Some(false) => "reported not supported",
        None => "unknown",
    }
}

pub(crate) fn anthropic_thinking_support_text(runtime: &SessionRuntime) -> String {
    format!(
        "adaptive: {}; enabled: {}",
        support_text(anthropic_thinking_support(runtime, "adaptive")),
        support_text(anthropic_thinking_support(runtime, "enabled")),
    )
}

pub(crate) fn anthropic_thinking_display(runtime: &SessionRuntime) -> String {
    let selection = runtime.current_descriptor().anthropic_thinking();
    match selection {
        None => format!(
            "default (native; omitted; {})",
            anthropic_thinking_support_text(runtime)
        ),
        Some(selection) if selection.mode() == "adaptive" => {
            thinking_selection_display("adaptive", anthropic_thinking_support(runtime, "adaptive"))
        }
        Some(selection) if selection.mode() == "enabled" => selection.budget_tokens().map_or_else(
            || "enabled (invalid stored budget)".to_owned(),
            |budget| {
                thinking_selection_display(
                    &format!("enabled {budget}"),
                    anthropic_thinking_support(runtime, "enabled"),
                )
            },
        ),
        Some(_) => "unsupported stored mode".to_owned(),
    }
}

fn thinking_selection_display(value: &str, supported: Option<bool>) -> String {
    let mut display = format!("{value} ({})", support_text(supported));
    if supported == Some(false) {
        display.push_str("; use /thinking default, /model to refresh, or choose another model");
    }
    display
}

pub(crate) fn effort_confirmed_for_target(
    runtime: &SessionRuntime,
    target: &codepursuit_core::ProviderTargetV1,
    effort: &codepursuit_providers::NativeReasoningEffort,
) -> bool {
    confirmed_effort_levels(runtime, target)
        .iter()
        .any(|level| level == effort.as_str())
}

pub(crate) fn effort_choices(
    runtime: &SessionRuntime,
) -> Result<(Vec<SettingChoice>, String), String> {
    let target = runtime.current_descriptor().provider_target();
    if !codepursuit_providers::NativeReasoningEffort::is_supported_surface(target) {
        return Err(
            "Native reasoning-effort control is not connected in CodePursuit for this Provider."
                .to_owned(),
        );
    }
    let levels = confirmed_effort_levels(runtime, target);
    if levels.is_empty() {
        return Err(
            "No native reasoning-effort levels are confirmed for this model. Use /effort EXACT to try a Provider token, or /effort default to omit the parameter."
                .to_owned(),
        );
    }
    let current = runtime
        .reasoning_effort()
        .map_err(|error| error.to_string())?;
    let mut choices = vec![SettingChoice {
        value: EFFORT_DEFAULT.to_owned(),
        label: "default (native)".to_owned(),
    }];
    if let Some(effort) = current.as_ref()
        && !levels.iter().any(|level| level == effort.as_str())
    {
        choices.push(SettingChoice {
            value: effort.as_str().to_owned(),
            label: "configured (support unconfirmed)".to_owned(),
        });
    }
    choices.extend(levels.iter().map(|effort| SettingChoice {
        value: effort.clone(),
        label: effort.clone(),
    }));
    let current = current.map_or_else(
        || EFFORT_DEFAULT.to_owned(),
        |effort| effort.as_str().to_owned(),
    );
    Ok((choices, current))
}

pub(crate) fn language_choices(
    runtime: &SessionRuntime,
) -> Result<(Vec<SettingChoice>, ResponseLanguage), String> {
    let current = runtime
        .response_language()
        .map_err(|error| error.to_string())?;
    let choices = ResponseLanguage::ALL
        .iter()
        .map(|language| SettingChoice {
            value: language.as_str().to_owned(),
            label: language.label().to_owned(),
        })
        .collect();
    Ok((choices, current))
}

fn choices_text(title: &str, choices: &[SettingChoice], current: &str, note: &str) -> String {
    let current_choice = choices
        .iter()
        .find(|choice| choice.value == current)
        .map(|choice| {
            if choice.label == choice.value {
                choice.label.clone()
            } else {
                format!("{} ({})", choice.label, choice.value)
            }
        })
        .unwrap_or_else(|| current.to_owned());
    let mut text = format!("{title}: {current_choice}\nAvailable choices:");
    for choice in choices {
        let display = if choice.label == choice.value {
            choice.label.clone()
        } else {
            format!("{} ({})", choice.label, choice.value)
        };
        text.push_str(&format!(
            "\n  {} {}",
            if choice.value == current { "*" } else { " " },
            display
        ));
    }
    text.push('\n');
    text.push_str(note);
    text.push_str("\nSaved with this conversation; finish or interrupt the active turn first.");
    text
}

pub(crate) fn effort_menu(runtime: &SessionRuntime) -> String {
    match effort_choices(runtime) {
        Ok((choices, current)) => choices_text(
            "Reasoning effort",
            &choices,
            &current,
            "Known native levels and the current configured value are listed; unconfirmed values remain marked. Default omits the Provider effort parameter.",
        ),
        Err(error) => format!(
            "{}\nSaved with this conversation; finish or interrupt the active turn first.",
            error
        ),
    }
}

pub(crate) fn thinking_choices(
    runtime: &SessionRuntime,
) -> Result<(Vec<SettingChoice>, String), String> {
    if runtime
        .current_descriptor()
        .provider_target()
        .provider_kind()
        .as_str()
        != "anthropic"
    {
        return Err(
            "Anthropic thinking control is not connected in CodePursuit for this Provider."
                .to_owned(),
        );
    }
    let current = runtime.current_descriptor().anthropic_thinking();
    let mut choices = vec![
        SettingChoice {
            value: THINKING_DEFAULT.to_owned(),
            label: "default (native)".to_owned(),
        },
        SettingChoice {
            value: "adaptive".to_owned(),
            label: "adaptive".to_owned(),
        },
    ];
    let current_value = match current {
        None => THINKING_DEFAULT.to_owned(),
        Some(selection) if selection.mode() == "adaptive" => "adaptive".to_owned(),
        Some(selection) if selection.mode() == "enabled" => {
            let budget = selection
                .budget_tokens()
                .ok_or_else(|| "enabled Anthropic thinking has no budget".to_owned())?;
            let value = format!("enabled {budget}");
            choices.push(SettingChoice {
                value: value.clone(),
                label: "enabled (configured budget)".to_owned(),
            });
            value
        }
        Some(_) => return Err("stored Anthropic thinking mode is unsupported".to_owned()),
    };
    Ok((choices, current_value))
}

pub(crate) fn thinking_menu(runtime: &SessionRuntime) -> String {
    let target = runtime.current_descriptor().provider_target();
    if target.provider_kind().as_str() == "gemini"
        && target.api_surface().name() == "generate_content"
    {
        let current = runtime.current_descriptor().gemini_thinking().map_or_else(
            || "default (native; omitted; support unknown)".to_owned(),
            |selection| {
                selection.level_value().map_or_else(
                    || {
                        format!(
                            "budget {} (support unconfirmed)",
                            selection.budget_tokens().expect("budget selection")
                        )
                    },
                    |level| format!("level {level} (support unconfirmed)"),
                )
            },
        );
        return format!(
            "Gemini thinking: {current}\nUsage: /thinking default, /thinking level EXACT, or /thinking budget INTEGER.\nDefault omits thinkingConfig; exact level tokens and signed budgets >= -1 are sent unchanged. Service/model support is unconfirmed.\nSaved with this conversation; finish or interrupt the active turn first."
        );
    }
    match thinking_choices(runtime) {
        Ok((choices, current)) => format!(
            "{}\nReported model support: {}\nDefault omits the thinking parameter. Use `/thinking enabled N` to choose an explicit budget; no budget is selected automatically. A reported unsupported mode remains an explicit user choice.",
            choices_text(
                "Anthropic thinking",
                &choices,
                &current,
                "Adaptive or an explicit budget delegates block binding to Anthropic.",
            ),
            anthropic_thinking_support_text(runtime),
        ),
        Err(error) => format!(
            "{}\nSaved with this conversation; finish or interrupt the active turn first.",
            error
        ),
    }
}

fn language_menu(runtime: &SessionRuntime) -> Result<String, String> {
    let (choices, current) = language_choices(runtime)?;
    Ok(choices_text(
        "Reply language",
        &choices,
        current.as_str(),
        "Use /language zh or /language 中文. Only replies change. 界面语言不变。",
    ))
}

pub(crate) fn summary(runtime: &SessionRuntime) -> String {
    let descriptor = runtime.current_descriptor();
    let target = descriptor.provider_target();
    let levels = confirmed_effort_levels(runtime, target);
    let effort = match descriptor.reasoning_effort() {
        Some(value) if levels.is_empty() || !levels.iter().any(|level| level == value) => {
            format!("configured {value} (support unconfirmed)")
        }
        Some(value) => value.to_owned(),
        None if levels.is_empty() => "default (native; capability unknown)".to_owned(),
        None => "default (native)".to_owned(),
    };
    let summary = format!(
        "{}/{} · effort: {effort}",
        target.provider_kind().as_str(),
        target.model().as_str()
    );
    let summary = if target.provider_kind().as_str() == "anthropic"
        || (target.provider_kind().as_str() == "gemini"
            && target.api_surface().name() == "generate_content")
    {
        let thinking = if target.provider_kind().as_str() == "gemini" {
            descriptor.gemini_thinking().map_or_else(
                || "default (native; omitted; support unknown)".to_owned(),
                |selection| {
                    selection.level_value().map_or_else(
                        || {
                            format!(
                                "budget {} (support unconfirmed)",
                                selection.budget_tokens().expect("budget selection")
                            )
                        },
                        |level| format!("level {level} (support unconfirmed)"),
                    )
                },
            )
        } else {
            anthropic_thinking_display(runtime)
        };
        format!("{summary} · thinking: {thinking}")
    } else {
        summary
    };
    let reset = match (
        descriptor.reasoning_effort().is_some(),
        descriptor.anthropic_thinking().is_some() || descriptor.gemini_thinking().is_some(),
    ) {
        (true, true) => "/effort default and /thinking default",
        (true, false) => "/effort default",
        (false, true) => "/thinking default",
        (false, false) => return summary,
    };
    format!(
        "{summary} · Requests include saved reasoning settings. They may increase costs. Reset with {reset}."
    )
}

pub(crate) fn command<M>(
    input: &str,
    runtime: &SessionRuntime,
) -> Option<Result<ModelCommand<M>, String>> {
    if let Some(argument) = input.strip_prefix("/language")
        && (argument.is_empty() || argument.starts_with(char::is_whitespace))
    {
        let value = argument.trim();
        if value.is_empty() {
            return Some(language_menu(runtime).map(ModelCommand::Show));
        }
        // Accept the names displayed in the menu. Configuration and storage use codes.
        let language = ResponseLanguage::ALL.iter().copied().find(|language| {
            language.as_str().eq_ignore_ascii_case(value)
                || language.label().eq_ignore_ascii_case(value)
        });
        return Some(match language {
            Some(language) => Ok(ModelCommand::Select(OwnerAction::SelectLanguage {
                language,
            })),
            None => Err(
                "Unknown reply language · 未知回复语言。/language zh 中文 · /language en English"
                    .to_owned(),
            ),
        });
    }
    let (name, argument) = input.split_once(' ').unwrap_or((input, ""));
    if !matches!(name, "/model" | "/effort" | "/thinking") {
        return None;
    }
    let argument = argument.trim();
    if name == "/model" && argument.is_empty() {
        return Some(Ok(ModelCommand::Select(OwnerAction::ListModels)));
    }
    if argument.is_empty() {
        return Some(match name {
            "/effort" => Ok(ModelCommand::Show(format!(
                "{}\n{}",
                summary(runtime),
                effort_menu(runtime)
            ))),
            "/thinking" => Ok(ModelCommand::Show(format!(
                "{}\n{}",
                summary(runtime),
                thinking_menu(runtime)
            ))),
            _ => unreachable!("/model without an argument returns above"),
        });
    }
    let descriptor = runtime.current_descriptor();
    let parsed = (|| {
        let (model, effort, anthropic_thinking, gemini_thinking) = if name == "/model" {
            let (id, public_history) = match argument.split_once(' ') {
                Some(("--public-history", id)) => (id.trim(), true),
                Some(("--", id)) => (id.trim(), false),
                _ if matches!(argument, "--public-history" | "--") => {
                    return Err("Specify the exact model ID after the option.".to_owned());
                }
                _ => (argument, false),
            };
            let model = ProviderModelIdentity::new(id).map_err(|error| error.to_string())?;
            if &model != descriptor.provider_target().model() {
                let next = descriptor.provider_target().with_model(model.clone());
                // A fork before an old request can restore entries covered by a summary.
                for continuation in runtime.assistant_continuations_since(0) {
                    if !codepursuit_providers::permits_native_replay(&next, continuation)
                        .map_err(|error| error.to_string())?
                        && !public_history
                    {
                        return Err(format!(
                            "Model unchanged. To keep visible messages and Tool results without other models' private state, enter /model --public-history {id}"
                        ));
                    }
                }
            }
            (
                model.clone(),
                {
                    let current = runtime
                        .reasoning_effort()
                        .map_err(|error| error.to_string())?;
                    if model == descriptor.provider_target().model().clone() {
                        current
                    } else {
                        current.filter(|effort| {
                            effort_confirmed_for_target(
                                runtime,
                                &descriptor.provider_target().with_model(model.clone()),
                                effort,
                            )
                        })
                    }
                },
                if model == descriptor.provider_target().model().clone() {
                    runtime
                        .anthropic_thinking()
                        .map_err(|error| error.to_string())?
                } else {
                    None
                },
                if model == descriptor.provider_target().model().clone() {
                    runtime
                        .gemini_thinking()
                        .map_err(|error| error.to_string())?
                } else {
                    None
                },
            )
        } else if name == "/thinking" {
            let is_gemini = descriptor.provider_target().provider_kind().as_str() == "gemini"
                && descriptor.provider_target().api_surface().name() == "generate_content";
            let (anthropic, gemini) = if is_gemini {
                let gemini = if argument == THINKING_DEFAULT {
                    None
                } else if let Some(level) = argument.strip_prefix("level ") {
                    Some(
                        codepursuit_providers::GeminiThinking::level(level)
                            .map_err(|error| error.to_string())?,
                    )
                } else if let Some(budget) = argument.strip_prefix("budget ") {
                    let budget = budget.parse::<i32>().map_err(|_| {
                        "Gemini thinking budget must be a signed 32-bit integer".to_owned()
                    })?;
                    Some(
                        codepursuit_providers::GeminiThinking::budget(budget)
                            .map_err(|error| error.to_string())?,
                    )
                } else {
                    return Err(
                        "Use /thinking default, /thinking level EXACT, or /thinking budget INTEGER"
                            .to_owned(),
                    );
                };
                (
                    runtime
                        .anthropic_thinking()
                        .map_err(|error| error.to_string())?,
                    gemini,
                )
            } else {
                let thinking = if argument == THINKING_DEFAULT {
                    None
                } else if argument == "adaptive" {
                    if descriptor.provider_target().provider_kind().as_str() != "anthropic" {
                        return Err(
                            "Anthropic thinking control is not connected in CodePursuit for this Provider"
                                .to_owned(),
                        );
                    }
                    Some(codepursuit_providers::AnthropicThinking::Adaptive)
                } else if let Some(budget) = argument.strip_prefix("enabled ") {
                    if descriptor.provider_target().provider_kind().as_str() != "anthropic" {
                        return Err(
                            "Anthropic thinking control is not connected in CodePursuit for this Provider"
                                .to_owned(),
                        );
                    }
                    let budget = budget
                        .parse::<u32>()
                        .map_err(|_| "Anthropic thinking budget must be an integer".to_owned())?;
                    Some(
                        codepursuit_providers::AnthropicThinking::enabled(budget)
                            .map_err(|error| error.to_string())?,
                    )
                } else {
                    return Err(
                        "Use /thinking default, /thinking adaptive, or /thinking enabled N"
                            .to_owned(),
                    );
                };
                (
                    thinking,
                    runtime
                        .gemini_thinking()
                        .map_err(|error| error.to_string())?,
                )
            };
            (
                descriptor.provider_target().model().clone(),
                runtime
                    .reasoning_effort()
                    .map_err(|error| error.to_string())?,
                anthropic,
                gemini,
            )
        } else {
            // `/language` is handled above, so this branch is the direct
            // `/effort` command.
            if argument != EFFORT_DEFAULT
                && !codepursuit_providers::NativeReasoningEffort::is_supported_surface(
                    descriptor.provider_target(),
                )
            {
                return Err(
                    "Native reasoning-effort control is not connected in CodePursuit for this Provider"
                        .to_owned(),
                );
            }
            let effort = if argument == EFFORT_DEFAULT {
                None
            } else {
                Some(
                    codepursuit_providers::NativeReasoningEffort::new(argument)
                        .map_err(|error| error.to_string())?,
                )
            };
            (
                descriptor.provider_target().model().clone(),
                effort,
                runtime
                    .anthropic_thinking()
                    .map_err(|error| error.to_string())?,
                runtime
                    .gemini_thinking()
                    .map_err(|error| error.to_string())?,
            )
        };
        Ok(ModelCommand::Select(OwnerAction::SelectModel {
            model,
            effort,
            anthropic_thinking,
            gemini_thinking,
            limits: None,
            limits_observed: false,
        }))
    })();
    Some(parsed)
}
