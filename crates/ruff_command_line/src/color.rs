use std::env;
use std::ffi::OsStr;
use std::io::IsTerminal;

use ty_static::EnvVars;

#[doc = " When to use color in terminal output."]
#[derive(Copy, Clone, Hash, Debug, PartialEq, Eq, PartialOrd, Ord, Default, clap::ValueEnum)]
pub enum TerminalColor {
    #[doc = " Use color when writing to a terminal, unless overridden by the environment."]
    #[doc = ""]
    #[doc = " A non-empty `NO_COLOR` environment variable disables color. Otherwise, a non-empty"]
    #[doc = " `FORCE_COLOR` or `CLICOLOR_FORCE` enables color even when output is redirected."]
    #[doc = " For these three variables, `0` counts as non-empty."]
    #[doc = ""]
    #[doc = " If all three are empty or unset, color is limited to terminals. On a terminal,"]
    #[doc = " `CLICOLOR=0` disables color and any other non-empty `CLICOLOR` enables it. With"]
    #[doc = " `CLICOLOR` empty or unset, terminals use color unless `TERM=dumb`."]
    #[default]
    Auto,

    #[doc = " Always display colors."]
    Always,

    #[doc = " Never display colors."]
    Never,
}

impl TerminalColor {
    pub fn resolve(color: Option<Self>) -> Self {
        let color = color.unwrap_or_default();
        if color != Self::Auto {
            return color;
        }

        if non_empty(EnvVars::NO_COLOR) {
            return Self::Never;
        }
        if non_empty(EnvVars::FORCE_COLOR) || non_empty(EnvVars::CLICOLOR_FORCE) {
            return Self::Always;
        }

        match env::var_os(EnvVars::CLICOLOR) {
            Some(value) if value == "0" => Self::Never,
            Some(value) if !value.is_empty() => Self::Auto,
            _ if env::var_os(EnvVars::TERM).as_deref() == Some(OsStr::new("dumb")) => Self::Never,
            _ => Self::Auto,
        }
    }

    pub fn should_colorize(self, stream: &impl IsTerminal) -> bool {
        self.as_override().unwrap_or_else(|| stream.is_terminal())
    }

    pub const fn as_override(self) -> Option<bool> {
        match self {
            Self::Auto => None,
            Self::Always => Some(true),
            Self::Never => Some(false),
        }
    }
}

fn non_empty(variable: &str) -> bool {
    env::var_os(variable).is_some_and(|value| !value.is_empty())
}
