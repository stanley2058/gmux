//! Checks shared by every command, driven by the command table in `spec`.

use super::spec::{self, PublicCommandSpec, ValueKind};

pub(super) enum Preflight {
    /// Arguments with `--name=value` split in two.
    Run(Vec<String>),
    Exit(i32),
}

/// Answer `--help` and reject options the command does not have.
pub(super) fn check(args: &[String]) -> Preflight {
    let Some((command, rest_index)) = spec::resolve(args) else {
        return Preflight::Run(args.to_vec());
    };
    if is_internal(args.get(rest_index)) {
        return Preflight::Run(args.to_vec());
    }
    match check_options(command, &args[rest_index..]) {
        Ok(rest) => Preflight::Run([&args[..rest_index], &rest].concat()),
        Err(Stop::Help) => {
            print!("{}", help(command));
            Preflight::Exit(0)
        }
        Err(Stop::Invalid(message)) => {
            eprintln!("{message}");
            if spec::subcommands(command).next().is_some() {
                eprint!("{}", group_help(command));
            } else {
                eprintln!("usage: {}", command.usage);
            }
            Preflight::Exit(2)
        }
    }
}

/// Words that gmux and its completion scripts pass to gmux itself.
fn is_internal(arg: Option<&String>) -> bool {
    arg.is_some_and(|arg| arg == "--handoff-import" || arg.starts_with("__"))
}

#[derive(Debug, PartialEq, Eq)]
enum Stop {
    Help,
    Invalid(String),
}

fn check_options(command: &PublicCommandSpec, args: &[String]) -> Result<Vec<String>, Stop> {
    if matches!(args, [word] if word == "help") {
        return Err(Stop::Help);
    }
    let is_group = spec::subcommands(command).next().is_some();
    let mut checked = Vec::with_capacity(args.len());
    let mut positionals = 0;
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        let is_option = arg.starts_with('-') && arg.len() > 1;
        let payload_starts = command.rest.is_some()
            && positionals >= command.args.len()
            && (!is_option || (positionals > 0 && command.options.is_empty()));
        if arg == "--" || payload_starts {
            break;
        }
        index += 1;
        if !is_option {
            if is_group {
                return Err(Stop::Invalid(format!("unknown subcommand: {arg}")));
            }
            if positionals == command.args.len() {
                return Err(Stop::Invalid(format!("unexpected argument: {arg}")));
            }
            positionals += 1;
            checked.push(arg.clone());
            continue;
        }

        let (name, inline_value) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        let Some(option) = command.option(name) else {
            if matches!(name, "--help" | "-h") {
                return Err(Stop::Help);
            }
            if command.rest == Some(ValueKind::Text) && positionals >= command.args.len() {
                index -= 1;
                break;
            }
            return Err(Stop::Invalid(format!("unknown option: {arg}")));
        };
        checked.push(name.to_string());
        if option.value.is_none() {
            if inline_value.is_some() {
                return Err(Stop::Invalid(format!("{name} takes no value")));
            }
            continue;
        }
        let value = inline_value.or_else(|| {
            index += 1;
            args.get(index - 1).cloned()
        });
        match value {
            Some(value) => checked.push(value),
            None => return Err(Stop::Invalid(format!("missing value for {name}"))),
        }
    }
    checked.extend_from_slice(args.get(index..).unwrap_or_default());
    Ok(checked)
}

pub(super) fn help(command: &PublicCommandSpec) -> String {
    let mut help = if spec::subcommands(command).next().is_none() {
        format!("usage: {}\n", command.usage)
    } else {
        group_help(command)
    };
    if !command.options.is_empty() {
        help.push_str("\noptions:\n");
        for option in command.options {
            let mut names = option.names.join(", ");
            if let Some(value) = option.value {
                names.push(' ');
                names.push_str(value.placeholder());
            }
            help.push_str(&format!("  {names:<28} {}\n", option.description));
        }
    }
    help
}

pub(super) fn group_help(command: &PublicCommandSpec) -> String {
    let mut help = format!("gmux {} commands:\n", command.path.join(" "));
    for subcommand in spec::subcommands(command) {
        help.push_str(&format!("  {}\n", subcommand.usage));
    }
    for note in command.notes {
        help.push_str(&format!("  {note}\n"));
    }
    help
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checked(line: &str) -> Result<String, Stop> {
        let args: Vec<String> = line.split(' ').map(str::to_string).collect();
        let (command, rest) = spec::resolve(&args).expect("known command");
        check_options(command, &args[rest..]).map(|args| args.join(" "))
    }

    fn invalid(message: &str) -> Result<String, Stop> {
        Err(Stop::Invalid(message.into()))
    }

    #[test]
    fn every_command_answers_help_and_rejects_unknown_options() {
        for command in spec::PUBLIC_COMMANDS {
            let path = command.path.join(" ");
            assert_eq!(
                checked(&format!("{path} --help")),
                Err(Stop::Help),
                "{path}"
            );
            let takes_text_first = command.args.is_empty() && command.rest == Some(ValueKind::Text);
            let expected = if takes_text_first {
                Ok("--no-such-option".into())
            } else {
                invalid("unknown option: --no-such-option")
            };
            assert_eq!(
                checked(&format!("{path} --no-such-option")),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn short_help_gives_way_to_a_horizontal_split() {
        assert_eq!(checked("split-pane -h"), Ok("-h".into()));
        assert_eq!(checked("kill-pane -h"), Err(Stop::Help));
    }

    #[test]
    fn values_can_follow_an_equals_sign() {
        assert_eq!(
            checked("pane read p_1 --source=visible --lines=-"),
            Ok("p_1 --source visible --lines -".into())
        );
        assert_eq!(checked("ls --json=1"), invalid("--json takes no value"));
        assert_eq!(
            checked("pane read p_1 --lines"),
            invalid("missing value for --lines")
        );
    }

    #[test]
    fn extra_words_are_reported() {
        assert_eq!(checked("ls foo"), invalid("unexpected argument: foo"));
        assert_eq!(checked("pane foo"), invalid("unknown subcommand: foo"));
        assert_eq!(
            checked("pane get p_1 p_2"),
            invalid("unexpected argument: p_2")
        );
    }

    #[test]
    fn payloads_are_left_alone() {
        for line in [
            "send-text -t p_1 echo --help",
            "send-text -- --help",
            "pane send-text p_1 --help me",
            "pane split p_1 --direction right ls --color=auto",
            "split-pane ls --color=auto",
        ] {
            let args = line.split(' ').map(str::to_string).collect::<Vec<_>>();
            let (_, rest) = spec::resolve(&args).unwrap();
            assert_eq!(checked(line), Ok(args[rest..].join(" ")));
        }
        assert_eq!(checked("send-text -n"), Ok("-n".into()));
        assert_eq!(checked("set-buffer -foo"), Ok("-foo".into()));
        assert_eq!(checked("buffer set -b n1 -foo"), Ok("-b n1 -foo".into()));
        assert_eq!(checked("rename-tab -t 1 -foo"), Ok("-t 1 -foo".into()));
        assert_eq!(checked("pane rename p_1 -x"), Ok("p_1 -x".into()));
        assert_eq!(checked("split-pane -x"), invalid("unknown option: -x"));
    }
}
