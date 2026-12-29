//! Options and positionals of a command whose arguments passed `preflight`.

use super::spec::OptionSpec;

pub(super) struct Args {
    options: Vec<(&'static OptionSpec, String)>,
    pub(super) positionals: Vec<String>,
}

impl Args {
    pub(super) fn parse(specs: &'static [OptionSpec], args: &[String]) -> Self {
        Self::parse_until(specs, args, usize::MAX)
    }

    /// For commands that end in free text, where options end at the first word.
    pub(super) fn parse_before_text(specs: &'static [OptionSpec], args: &[String]) -> Self {
        Self::parse_until(specs, args, 1)
    }

    fn parse_until(specs: &'static [OptionSpec], args: &[String], max_positionals: usize) -> Self {
        let mut parsed = Self {
            options: Vec::new(),
            positionals: Vec::new(),
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if arg == "--" {
                parsed.positionals.extend(args.cloned());
                break;
            }
            match specs
                .iter()
                .find(|option| option.names.contains(&arg.as_str()))
            {
                Some(option) => {
                    let value = option.value.and_then(|_| args.next().cloned());
                    parsed.options.push((option, value.unwrap_or_default()));
                }
                None => parsed.positionals.push(arg.clone()),
            }
            if parsed.positionals.len() == max_positionals {
                parsed.positionals.extend(args.cloned());
                break;
            }
        }
        parsed
    }

    pub(super) fn flag(&self, name: &str) -> bool {
        self.value(name).is_some()
    }

    /// The last value given for the option, under any of its names.
    pub(super) fn value(&self, name: &str) -> Option<&str> {
        self.options
            .iter()
            .rev()
            .find(|(option, _)| option.names.contains(&name))
            .map(|(_, value)| value.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::spec;

    fn words(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_string).collect()
    }

    #[test]
    fn options_are_found_by_any_name_around_positionals() {
        let args = Args::parse(spec::TAB_TARGET_OPTIONS, &words("tiled -t 1 --target 2"));
        assert_eq!(args.value("-t"), Some("2"));
        assert_eq!(args.positionals, ["tiled"]);
        assert!(!Args::parse(spec::JOIN_PANE_OPTIONS, &words("-- -h")).flag("-h"));
    }

    #[test]
    fn free_text_keeps_words_that_look_like_options() {
        let args = Args::parse_before_text(spec::BUFFER_OPTIONS, &words("-b x cut -b 1 -- a"));
        assert_eq!(args.value("--buffer"), Some("x"));
        assert_eq!(args.positionals, words("cut -b 1 -- a"));
        let args = Args::parse_before_text(spec::BUFFER_OPTIONS, &words("-- -b x"));
        assert_eq!(args.positionals, ["-b", "x"]);
    }
}
