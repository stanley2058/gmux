//! Options and positionals of a command whose arguments passed `preflight`.

use super::spec::OptionSpec;

pub(super) struct Args {
    options: Vec<(&'static OptionSpec, String)>,
    pub(super) positionals: Vec<String>,
}

impl Args {
    pub(super) fn parse(specs: &'static [OptionSpec], args: &[String]) -> Self {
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
