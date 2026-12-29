use crate::api::client::{ApiClient, ConnectionTarget};
use crate::api::schema::{EmptyParams, Method, PaneListParams, Request, TabListParams};

use super::spec::{self, OptionSpec, PublicCommandSpec, ValueKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionShell {
    Bash,
    Zsh,
    Fish,
}

#[derive(Debug, Clone)]
struct CompletionCandidate {
    value: String,
    description: String,
}

impl CompletionCandidate {
    fn new(value: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            description: description.into(),
        }
    }

    fn prefixed(&self, prefix: &str) -> Self {
        Self::new(format!("{prefix}{}", self.value), self.description.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompletionContext {
    explicit_session: Option<Option<String>>,
}

impl CompletionContext {
    fn from_words(words: &[String], current_index: usize) -> Self {
        Self {
            explicit_session: explicit_session_target(words, current_index),
        }
    }

    fn api_client(&self) -> ApiClient {
        match &self.explicit_session {
            Some(session) => ApiClient::for_target(ConnectionTarget::LocalSession(session.clone())),
            None => ApiClient::local(),
        }
    }
}

pub(super) fn run_completions_command(args: &[String]) -> std::io::Result<i32> {
    match args.first().map(String::as_str) {
        Some("__complete") => return run_complete_request(&args[1..]),
        Some("__sessions") => return print_candidates(session_candidates()),
        Some("__panes") => {
            return print_candidates(pane_candidates(&CompletionContext {
                explicit_session: None,
            }));
        }
        Some("__tabs") => {
            return print_candidates(tab_candidates(&CompletionContext {
                explicit_session: None,
            }));
        }
        Some("__terminals") => {
            return print_candidates(terminal_candidates(&CompletionContext {
                explicit_session: None,
            }));
        }
        _ => {}
    }

    let Some(shell) = args.first().map(String::as_str) else {
        print_completions_help();
        return Ok(2);
    };
    if args.len() != 1 {
        print_completions_help();
        return Ok(2);
    }

    let Some(shell) = parse_shell(shell) else {
        print_completions_help();
        return Ok(2);
    };
    print!("{}", render_completion(shell));
    Ok(0)
}

fn run_complete_request(args: &[String]) -> std::io::Result<i32> {
    let Some(shell) = args.first().and_then(|value| parse_shell(value)) else {
        return Ok(0);
    };
    let Some(separator) = args.iter().position(|arg| arg == "--") else {
        let Some(current) = args.get(1) else {
            return Ok(0);
        };
        let words = Vec::new();
        let candidates = complete_words(shell, current, words);
        return print_candidates(candidates);
    };
    let Some(current) = args.get(separator + 1) else {
        return Ok(0);
    };
    let words = args[separator + 2..].to_vec();

    let candidates = complete_words(shell, current, words);
    print_candidates(candidates)
}

fn print_candidates(candidates: Vec<CompletionCandidate>) -> std::io::Result<i32> {
    for candidate in candidates {
        println!(
            "{}\t{}",
            completion_field(&candidate.value),
            completion_field(&candidate.description)
        );
    }
    Ok(0)
}

fn completion_field(value: &str) -> String {
    value
        .chars()
        .map(|ch| match ch {
            '\t' | '\r' | '\n' => ' ',
            ch => ch,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn parse_shell(value: &str) -> Option<CompletionShell> {
    match value {
        "bash" => Some(CompletionShell::Bash),
        "zsh" => Some(CompletionShell::Zsh),
        "fish" => Some(CompletionShell::Fish),
        "help" | "--help" | "-h" => None,
        _ => None,
    }
}

fn print_completions_help() {
    super::print_usage("completions");
}

fn render_completion(shell: CompletionShell) -> &'static str {
    match shell {
        CompletionShell::Bash => BASH_COMPLETION,
        CompletionShell::Zsh => ZSH_COMPLETION,
        CompletionShell::Fish => FISH_COMPLETION,
    }
}

const BASH_COMPLETION: &str = r#"# gmux bash completion
__gmux_complete() {
    local cur value description
    local -a candidates
    COMPREPLY=()
    cur="${COMP_WORDS[COMP_CWORD]}"
    candidates=()

    while IFS=$'\t' read -r value description; do
        if [[ -n "$value" ]]; then
            candidates+=("$value")
        fi
    done < <(command gmux completions __complete bash -- "$cur" "${COMP_WORDS[@]}" 2>/dev/null)

    COMPREPLY=( $(compgen -W "${candidates[*]}" -- "$cur") )
}

complete -F __gmux_complete gmux
"#;

const ZSH_COMPLETION: &str = r#"#compdef gmux

_gmux() {
    local current value description
    local -a values descriptions
    values=()
    descriptions=()
    current="${words[CURRENT]}"

    while IFS=$'\t' read -r value description; do
        if [[ -n "$value" ]]; then
            values+=("$value")
            descriptions+=("${description:-$value}")
        fi
    done < <(command gmux completions __complete zsh -- "$current" "${words[@]}" 2>/dev/null)

    compadd -d descriptions -a values
}

_gmux "$@"
"#;

const FISH_COMPLETION: &str = r#"# gmux fish completion
function __gmux_complete
    set -l current (commandline -ct)
    command gmux completions __complete fish -- "$current" (commandline -opc) 2>/dev/null
end

complete -c gmux -f -a '(__gmux_complete)'
"#;

fn complete_words(
    _shell: CompletionShell,
    current: &str,
    mut words: Vec<String>,
) -> Vec<CompletionCandidate> {
    normalize_words(current, &mut words);
    let Some(current_index) = words.len().checked_sub(1) else {
        return filtered(current, top_level_candidates());
    };
    let context = CompletionContext::from_words(&words, current_index);

    let candidates = match command_at(&words[..current_index]) {
        Some((command_index, _)) => {
            let before = without_session_option(&words[command_index..current_index]);
            complete_command(current, &before, &context)
        }
        None => match words[..current_index].last().map(String::as_str) {
            Some(flag) if global_option_takes_value(flag) => {
                option_value_candidates(spec::GLOBAL_OPTIONS, flag, &context)
            }
            _ => complete_equals_value(current, spec::GLOBAL_OPTIONS, &context)
                .unwrap_or_else(|| top_or_global_candidates(current)),
        },
    };
    filtered(current, candidates)
}

/// Candidates for the word after `before`, which starts with a command.
fn complete_command(
    current: &str,
    before: &[String],
    context: &CompletionContext,
) -> Vec<CompletionCandidate> {
    if before.last().is_some_and(|word| word == "--session") {
        return value_kind_candidates(ValueKind::Session, context);
    }
    let Some((command, path_len)) = spec::resolve(before) else {
        return Vec::new();
    };
    let position = match position_in_command(command, &before[path_len..]) {
        Position::OptionValue(option) => {
            return option_value_candidates(command.options, option, context)
        }
        Position::Rest => {
            return command
                .rest
                .map(|kind| value_kind_candidates(kind, context))
                .unwrap_or_default()
        }
        Position::Positional(position) => position,
    };
    if let Some(candidates) = complete_equals_value(current, command.options, context)
        .or_else(|| complete_equals_value(current, spec::COMMAND_GLOBAL_OPTIONS, context))
    {
        return candidates;
    }
    if current.starts_with('-') {
        return option_and_global_candidates(command.options);
    }

    let subcommands = spec::subcommand_list(command);
    if !subcommands.is_empty() {
        let mut candidates = match position {
            0 => command_spec_candidates(subcommands),
            _ => Vec::new(),
        };
        if current.is_empty() {
            candidates.extend(option_candidates(command.options));
        }
        return candidates;
    }
    let kind = command.args.get(position).copied().or(command.rest);
    let mut candidates = kind
        .map(|kind| value_kind_candidates(kind, context))
        .unwrap_or_default();
    // Native commands need their positionals, tmux-style ones take options
    // in their place.
    if current.is_empty() && (candidates.is_empty() || command.path.len() == 1) {
        candidates.extend(option_and_global_candidates(command.options));
    }
    candidates
}

enum Position<'a> {
    OptionValue(&'a str),
    Positional(usize),
    /// In the trailing words, where options have ended.
    Rest,
}

fn position_in_command<'a>(command: &PublicCommandSpec, words: &'a [String]) -> Position<'a> {
    let mut positionals = 0;
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if word == "--" || (!word.starts_with('-') && positionals == command.args.len()) {
            return Position::Rest;
        }
        if !word.starts_with('-') {
            positionals += 1;
            continue;
        }
        let takes_value = command
            .option(word)
            .is_some_and(|option| option.value.is_some());
        if takes_value && words.next().is_none() {
            return Position::OptionValue(word);
        }
    }
    Position::Positional(positionals)
}

fn without_session_option(words: &[String]) -> Vec<String> {
    let mut kept = Vec::with_capacity(words.len());
    let mut index = 0;
    while index < words.len() {
        match words[index].as_str() {
            "--session" if index + 1 < words.len() => index += 2,
            word if word.starts_with("--session=") => index += 1,
            _ => {
                kept.push(words[index].clone());
                index += 1;
            }
        }
    }
    kept
}

fn normalize_words(current: &str, words: &mut Vec<String>) {
    if !words.is_empty() {
        words.remove(0);
    }
    if words.last().map(String::as_str) != Some(current) {
        words.push(current.to_string());
    }
}

fn explicit_session_target(words: &[String], current_index: usize) -> Option<Option<String>> {
    let mut target = None;
    let mut index = 0;
    while index < words.len() {
        if index == current_index {
            index += 1;
            continue;
        }
        let word = words[index].as_str();
        if word == "--session" {
            let value_index = index + 1;
            if value_index != current_index {
                if let Some(value) = words.get(value_index).filter(|value| !value.is_empty()) {
                    if let Ok(parsed) = crate::session::parse_target_name(value) {
                        target = Some(parsed);
                    }
                }
            }
            index += 2;
            continue;
        }
        if let Some(value) = word.strip_prefix("--session=") {
            if !value.is_empty() {
                if let Ok(parsed) = crate::session::parse_target_name(value) {
                    target = Some(parsed);
                }
            }
        }
        index += 1;
    }
    target
}

fn command_at(words: &[String]) -> Option<(usize, &str)> {
    let mut index = 0;
    while index < words.len() {
        let word = words[index].as_str();
        if word == "--" {
            return None;
        }
        if global_option_takes_value(word) {
            index += 2;
            continue;
        }
        if is_global_option(word) || global_option_with_value_prefix(word).is_some() {
            index += 1;
            continue;
        }
        if word.starts_with('-') && !word.is_empty() {
            index += 1;
            continue;
        }
        return Some((index, word));
    }
    None
}

fn global_option_takes_value(value: &str) -> bool {
    spec::GLOBAL_OPTIONS
        .iter()
        .any(|option| option.names.contains(&value) && option.value.is_some())
}

fn is_global_option(value: &str) -> bool {
    spec::GLOBAL_OPTIONS
        .iter()
        .any(|option| option.names.contains(&value))
}

fn global_option_with_value_prefix(value: &str) -> Option<&'static str> {
    spec::GLOBAL_OPTIONS
        .iter()
        .filter(|option| option.value.is_some())
        .flat_map(|option| option.names.iter())
        .find_map(|name| {
            let prefix = format!("{name}=");
            value.starts_with(&prefix).then_some(*name)
        })
}

fn complete_equals_value(
    current: &str,
    options: &'static [OptionSpec],
    context: &CompletionContext,
) -> Option<Vec<CompletionCandidate>> {
    let (flag, _) = current.split_once('=')?;
    let prefix = format!("{flag}=");
    options
        .iter()
        .any(|option| option.names.contains(&flag) && option.value.is_some())
        .then(|| {
            option_value_candidates(options, flag, context)
                .iter()
                .map(|candidate| candidate.prefixed(&prefix))
                .collect()
        })
}

fn option_value_candidates(
    options: &'static [OptionSpec],
    flag: &str,
    context: &CompletionContext,
) -> Vec<CompletionCandidate> {
    options
        .iter()
        .find(|option| option.names.contains(&flag))
        .and_then(|option| option.value)
        .map(|kind| value_kind_candidates(kind, context))
        .unwrap_or_default()
}

fn value_kind_candidates(kind: ValueKind, context: &CompletionContext) -> Vec<CompletionCandidate> {
    match kind {
        ValueKind::Session => session_candidates(),
        ValueKind::Pane => pane_candidates(context),
        ValueKind::Tab => tab_candidates(context),
        ValueKind::ReadSource => read_source_candidates(),
        ValueKind::ReadFormat => read_format_candidates(),
        ValueKind::SplitDirection => {
            static_candidates(&[("right", "Split right"), ("down", "Split down")])
        }
        ValueKind::PaneDirection => static_candidates(&[
            ("left", "Left"),
            ("right", "Right"),
            ("up", "Up"),
            ("down", "Down"),
        ]),
        ValueKind::RemoteKeybindings => remote_keybinding_candidates(),
        ValueKind::Terminal => terminal_candidates(context),
        ValueKind::Buffer => buffer_candidates(context),
        ValueKind::Shell => command_spec_candidates(spec::SHELL_COMMANDS),
        ValueKind::Key => key_candidates(),
        ValueKind::Layout => crate::layout::PresetLayout::NAMES
            .iter()
            .map(|(name, _)| CompletionCandidate::new(*name, "Preset layout"))
            .collect(),
        ValueKind::OnOff => static_candidates(&[("on", "Turn on"), ("off", "Turn off")]),
        ValueKind::Text | ValueKind::Opaque => Vec::new(),
    }
}

fn option_candidates(options: &[OptionSpec]) -> Vec<CompletionCandidate> {
    options
        .iter()
        .flat_map(|option| {
            option
                .names
                .iter()
                .map(|name| CompletionCandidate::new(*name, option.description))
        })
        .collect()
}

fn option_and_global_candidates(options: &[OptionSpec]) -> Vec<CompletionCandidate> {
    let mut candidates = option_candidates(options);
    for candidate in command_global_option_candidates() {
        if !candidates
            .iter()
            .any(|existing| existing.value == candidate.value)
        {
            candidates.push(candidate);
        }
    }
    candidates
}

fn session_candidates() -> Vec<CompletionCandidate> {
    crate::session::list_sessions()
        .map(|sessions| {
            sessions
                .into_iter()
                .map(|session| {
                    let status = if session.running {
                        "running"
                    } else {
                        "stopped"
                    };
                    let default = if session.default { ", default" } else { "" };
                    CompletionCandidate::new(session.name, format!("{status} session{default}"))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn pane_candidates(context: &CompletionContext) -> Vec<CompletionCandidate> {
    pane_list_response(context)
        .and_then(|response| response["result"]["panes"].as_array().cloned())
        .map(|panes| {
            panes
                .iter()
                .filter_map(|pane| {
                    let pane_id = pane["pane_id"].as_str()?;
                    Some(CompletionCandidate::new(pane_id, pane_description(pane)))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn tab_candidates(context: &CompletionContext) -> Vec<CompletionCandidate> {
    let Some(response) = super::send_request_to_client(
        context.api_client(),
        &Request {
            id: "cli:completion:tab:list".into(),
            method: Method::TabList(TabListParams::default()),
        },
    )
    .ok()
    .filter(|response| response.get("error").is_none()) else {
        return Vec::new();
    };

    response["result"]["tabs"]
        .as_array()
        .map(|tabs| {
            tabs.iter()
                .filter_map(|tab| {
                    let tab_id = tab["tab_id"].as_str()?;
                    let label = tab["label"].as_str().unwrap_or("untitled");
                    let number = tab["number"].as_u64().unwrap_or_default();
                    let focused = if tab["focused"].as_bool() == Some(true) {
                        ", focused"
                    } else {
                        ""
                    };
                    Some(CompletionCandidate::new(
                        tab_id,
                        format!("tab {number}: {label}{focused}"),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn terminal_candidates(context: &CompletionContext) -> Vec<CompletionCandidate> {
    pane_list_response(context)
        .and_then(|response| response["result"]["panes"].as_array().cloned())
        .map(|panes| {
            panes
                .iter()
                .filter_map(|pane| {
                    let terminal_id = pane["terminal_id"].as_str()?;
                    Some(CompletionCandidate::new(
                        terminal_id,
                        format!("terminal for {}", pane_description(pane)),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn buffer_candidates(context: &CompletionContext) -> Vec<CompletionCandidate> {
    let response = super::send_request_to_client(
        context.api_client(),
        &Request {
            id: "cli:completion:buffer:list".into(),
            method: Method::BufferList(EmptyParams::default()),
        },
    );
    response
        .ok()
        .and_then(|response| response["result"]["buffers"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|buffer| {
            Some(CompletionCandidate::new(
                buffer["name"].as_str()?,
                buffer["preview"].as_str().unwrap_or_default(),
            ))
        })
        .collect()
}

fn pane_list_response(context: &CompletionContext) -> Option<serde_json::Value> {
    super::send_request_to_client(
        context.api_client(),
        &Request {
            id: "cli:completion:pane:list".into(),
            method: Method::PaneList(PaneListParams::default()),
        },
    )
    .ok()
    .filter(|response| response.get("error").is_none())
}

fn pane_description(pane: &serde_json::Value) -> String {
    let pane_id = pane["pane_id"].as_str().unwrap_or("pane");
    let tab_id = pane["tab_id"].as_str().unwrap_or("unknown tab");
    let mut parts = Vec::new();
    if pane["focused"].as_bool() == Some(true) {
        parts.push("focused".to_string());
    }
    if let Some(label) = pane["label"].as_str().or_else(|| pane["title"].as_str()) {
        if !label.trim().is_empty() {
            parts.push(label.trim().to_string());
        }
    }
    if let Some(cwd) = pane["foreground_cwd"]
        .as_str()
        .or_else(|| pane["cwd"].as_str())
    {
        if !cwd.trim().is_empty() {
            parts.push(cwd.trim().to_string());
        }
    }
    if parts.is_empty() {
        format!("pane {pane_id} in {tab_id}")
    } else {
        format!("pane {pane_id} in {tab_id}: {}", parts.join(", "))
    }
}

fn top_or_global_candidates(current: &str) -> Vec<CompletionCandidate> {
    if current.starts_with('-') {
        global_option_candidates()
    } else {
        let mut candidates = top_level_candidates();
        candidates.extend(global_option_candidates());
        candidates
    }
}

fn top_level_candidates() -> Vec<CompletionCandidate> {
    command_spec_candidates(spec::TOP_LEVEL_COMMANDS)
}

fn global_option_candidates() -> Vec<CompletionCandidate> {
    option_candidates(spec::GLOBAL_OPTIONS)
}

fn command_global_option_candidates() -> Vec<CompletionCandidate> {
    option_candidates(spec::COMMAND_GLOBAL_OPTIONS)
}

fn read_source_candidates() -> Vec<CompletionCandidate> {
    static_candidates(&[
        ("visible", "Visible viewport"),
        ("recent", "Recent scrollback"),
        ("recent-unwrapped", "Recent scrollback, unwrap soft wraps"),
    ])
}

fn read_format_candidates() -> Vec<CompletionCandidate> {
    static_candidates(&[("text", "Plain text"), ("ansi", "ANSI output")])
}

fn remote_keybinding_candidates() -> Vec<CompletionCandidate> {
    static_candidates(&[
        ("local", "Use local keybindings"),
        ("server", "Use server keybindings"),
    ])
}

fn key_candidates() -> Vec<CompletionCandidate> {
    static_candidates(&[
        ("Enter", "Enter key"),
        ("Tab", "Tab key"),
        ("Esc", "Escape key"),
        ("Backspace", "Backspace key"),
        ("Up", "Up arrow"),
        ("Down", "Down arrow"),
        ("Left", "Left arrow"),
        ("Right", "Right arrow"),
        ("C-c", "Control-C"),
        ("ctrl+c", "Control-C"),
    ])
}

fn static_candidates(values: &[(&str, &str)]) -> Vec<CompletionCandidate> {
    values
        .iter()
        .map(|(value, description)| CompletionCandidate::new(*value, *description))
        .collect()
}

fn command_spec_candidates(commands: &[spec::CommandSpec]) -> Vec<CompletionCandidate> {
    commands
        .iter()
        .map(|command| CompletionCandidate::new(command.name, command.description))
        .collect()
}

fn filtered(current: &str, candidates: Vec<CompletionCandidate>) -> Vec<CompletionCandidate> {
    candidates
        .into_iter()
        .filter(|candidate| candidate.value.starts_with(current))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(candidates: Vec<CompletionCandidate>) -> Vec<String> {
        candidates
            .into_iter()
            .map(|candidate| candidate.value)
            .collect()
    }

    #[test]
    fn scripts_call_hidden_completion_engine() {
        assert!(render_completion(CompletionShell::Bash).contains("__complete bash"));
        assert!(render_completion(CompletionShell::Zsh).contains("compadd -d descriptions"));
        assert!(render_completion(CompletionShell::Fish).contains("__complete fish"));
    }

    #[test]
    fn top_level_completion_includes_described_commands() {
        let candidates =
            complete_words(CompletionShell::Zsh, "pa", vec!["gmux".into(), "pa".into()]);
        let values = values(candidates);
        assert!(values.contains(&"pane".to_string()));
    }

    #[test]
    fn every_public_command_completes_help() {
        for command in spec::PUBLIC_COMMANDS {
            let mut words = vec!["gmux".to_string()];
            words.extend(command.path.iter().map(|part| part.to_string()));
            words.push("--".to_string());
            let candidates = complete_words(CompletionShell::Bash, "--", words);
            let values = values(candidates);
            assert!(
                values.contains(&"--help".to_string()),
                "missing --help completion for {:?}; got {values:?}",
                command.path
            );
        }
    }

    fn complete(line: &str) -> Vec<String> {
        let words: Vec<String> = line.split(' ').map(str::to_string).collect();
        let current = words.last().cloned().unwrap_or_default();
        values(complete_words(CompletionShell::Bash, &current, words))
    }

    #[test]
    fn every_option_and_subcommand_of_the_spec_completes() {
        for command in spec::PUBLIC_COMMANDS {
            let path = command.path.join(" ");
            let offered = complete(&format!("gmux {path} -"));
            for name in command.options.iter().flat_map(|option| option.names) {
                assert!(offered.contains(&name.to_string()), "{path} {name}");
            }
            if let [group, name] = command.path {
                assert!(complete(&format!("gmux {group} ")).contains(&name.to_string()));
            }
        }
    }

    #[test]
    fn option_values_follow_the_command_they_belong_to() {
        assert_eq!(
            complete("gmux resize-pane --direction "),
            ["left", "right", "up", "down"]
        );
        assert_eq!(complete("gmux split-pane --direction "), ["right", "down"]);
        // Where `-s` names no session, none are offered.
        assert!(complete("gmux move-tab -t ").is_empty());
        assert_eq!(
            complete("gmux select-layout -t 1 even-h"),
            ["even-horizontal"]
        );
        assert_eq!(complete("gmux tab synchronize o"), ["on", "off"]);
        assert_eq!(complete("gmux completions z"), ["zsh"]);
    }

    #[test]
    fn options_end_where_a_command_line_starts() {
        assert!(complete("gmux send-keys -t p_1 Enter -").is_empty());
        assert!(complete("gmux new-tab vim -").is_empty());
        assert!(complete("gmux new-tab -n work -").contains(&"--cwd".to_string()));
    }

    #[test]
    fn completion_does_not_offer_stale_json_options() {
        let list_tabs = values(complete_words(
            CompletionShell::Bash,
            "--",
            vec!["gmux".into(), "list-tabs".into(), "--".into()],
        ));
        assert!(!list_tabs.contains(&"--json".to_string()));

        let detach = values(complete_words(
            CompletionShell::Bash,
            "--",
            vec!["gmux".into(), "detach".into(), "--".into()],
        ));
        assert!(!detach.contains(&"--json".to_string()));

        let session_attach = values(complete_words(
            CompletionShell::Bash,
            "--",
            vec![
                "gmux".into(),
                "session".into(),
                "attach".into(),
                "work".into(),
                "--".into(),
            ],
        ));
        assert!(!session_attach.contains(&"--json".to_string()));
    }

    #[test]
    fn pane_completion_includes_read_subcommand() {
        let candidates = complete_words(
            CompletionShell::Zsh,
            "r",
            vec!["gmux".into(), "pane".into(), "r".into()],
        );
        let values = values(candidates);
        assert!(values.contains(&"read".to_string()));
        assert!(values.contains(&"rename".to_string()));
        assert!(values.contains(&"run".to_string()));
    }

    #[test]
    fn pane_read_completes_source_values() {
        let candidates = complete_words(
            CompletionShell::Bash,
            "",
            vec![
                "gmux".into(),
                "pane".into(),
                "read".into(),
                "p_1".into(),
                "--source".into(),
                "".into(),
            ],
        );
        assert_eq!(
            values(candidates),
            vec!["visible", "recent", "recent-unwrapped"]
        );
    }

    #[test]
    fn pane_read_options_include_global_session() {
        let candidates = complete_words(
            CompletionShell::Zsh,
            "--",
            vec![
                "gmux".into(),
                "pane".into(),
                "read".into(),
                "p_1".into(),
                "--".into(),
            ],
        );
        let values = values(candidates);
        assert!(values.contains(&"--session".to_string()));
        assert!(values.contains(&"--format".to_string()));
    }

    #[test]
    fn completion_context_reads_session_before_target_slot() {
        let mut words = vec![
            "pane".to_string(),
            "read".to_string(),
            "--session".to_string(),
            "lilac-mono".to_string(),
            "".to_string(),
        ];
        let current_index = words.len() - 1;
        let context = CompletionContext::from_words(&words, current_index);
        assert_eq!(
            context.explicit_session,
            Some(Some("lilac-mono".to_string()))
        );

        words[2] = "--session=default".to_string();
        words.remove(3);
        let current_index = words.len() - 1;
        let context = CompletionContext::from_words(&words, current_index);
        assert_eq!(context.explicit_session, Some(None));
    }

    #[test]
    fn equals_form_completes_with_flag_prefix() {
        let candidates = complete_words(
            CompletionShell::Fish,
            "--format=a",
            vec![
                "gmux".into(),
                "pane".into(),
                "read".into(),
                "p_1".into(),
                "--format=a".into(),
            ],
        );
        assert_eq!(values(candidates), vec!["--format=ansi"]);
    }

    #[test]
    fn send_keys_completes_supported_key_names_after_target() {
        let candidates = complete_words(
            CompletionShell::Bash,
            "E",
            vec![
                "gmux".into(),
                "pane".into(),
                "send-keys".into(),
                "p_1".into(),
                "E".into(),
            ],
        );
        assert_eq!(values(candidates), vec!["Enter", "Esc"]);
    }
}
