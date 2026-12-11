//! The command line words of one `javelin core` command: positionals, flags with a value,
//! and switches. Anything else is `invalid_input` before the command runs.

use std::{collections::BTreeMap, ffi::OsString};

use crate::contract::Failure;

/// Flags that take a value. Everything else starting with `--` is a switch.
const VALUED: [&str; 11] = [
    "root", "repo", "layer", "node", "limit", "scope", "now", "agent", "after", "wait", "session",
];

#[derive(Clone, Debug, Default)]
pub struct Args {
    pub words: Vec<String>,
    /// The command runs unclean-start recovery before it touches the machine (set by
    /// dispatch: every command but `version`, `help`, `setup`, `status` and `doctor`).
    pub recover: bool,
    values: BTreeMap<String, Vec<String>>,
    switches: Vec<String>,
}

impl Args {
    pub fn parse(argv: Vec<OsString>) -> Result<Self, Failure> {
        let mut out = Self::default();
        let mut iter = argv.into_iter();
        let mut rest = false;
        while let Some(arg) = iter.next() {
            let arg = arg
                .into_string()
                .map_err(|_| Failure::invalid("an argument is not valid UTF-8"))?;
            if rest || !arg.starts_with("--") || arg == "-" {
                out.words.push(arg);
                continue;
            }
            if arg == "--" {
                rest = true;
                continue;
            }
            let body = &arg[2..];
            let (name, inline) = match body.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
                None => (body.to_owned(), None),
            };
            if VALUED.contains(&name.as_str()) {
                let value = match inline {
                    Some(value) => value,
                    None => iter
                        .next()
                        .and_then(|value| value.into_string().ok())
                        .ok_or_else(|| Failure::invalid(format!("--{name} needs a value")))?,
                };
                out.values.entry(name).or_default().push(value);
            } else if inline.is_some() {
                return Err(Failure::invalid(format!("--{name} takes no value")));
            } else {
                out.switches.push(name);
            }
        }
        Ok(out)
    }

    /// Takes the next positional word (the command's name, one level at a time).
    pub fn next_word(&mut self) -> Option<String> {
        (!self.words.is_empty()).then(|| self.words.remove(0))
    }

    pub fn switch(&self, name: &str) -> bool {
        self.switches.iter().any(|s| s == name)
    }

    pub fn value(&self, name: &str) -> Option<&str> {
        self.values
            .get(name)
            .and_then(|v| v.last())
            .map(String::as_str)
    }

    pub fn values(&self, name: &str) -> &[String] {
        self.values.get(name).map_or(&[], Vec::as_slice)
    }

    pub fn number(&self, name: &str) -> Result<Option<u64>, Failure> {
        self.value(name)
            .map(|value| {
                value.parse().map_err(|_| {
                    Failure::invalid(format!("--{name} must be a number, not {value:?}"))
                })
            })
            .transpose()
    }

    /// Refuses flags this command does not take. `json` and the location flags are always
    /// allowed: the contract and the Layer lookup are the same for every command.
    pub fn only(&self, allowed: &[&str]) -> Result<(), Failure> {
        const ALWAYS: [&str; 4] = ["json", "root", "repo", "layer"];
        for name in self.values.keys().chain(&self.switches) {
            if !ALWAYS.contains(&name.as_str()) && !allowed.contains(&name.as_str()) {
                return Err(Failure::invalid(format!("unknown flag --{name}")));
            }
        }
        Ok(())
    }

    /// Refuses positional words this command does not take.
    pub fn no_words(&self) -> Result<(), Failure> {
        match self.words.first() {
            None => Ok(()),
            Some(word) => Err(Failure::invalid(format!("unexpected argument {word:?}"))),
        }
    }
}
