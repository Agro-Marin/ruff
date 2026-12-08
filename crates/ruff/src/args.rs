use std::cmp::Ordering;
use std::fmt::{Formatter, Write as _};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use crate::commands::completions::config::{OptionString, OptionStringParser};
use anyhow::bail;
use clap::builder::Styles;
use clap::builder::styling::{AnsiColor, Effects};
use clap::builder::{TypedValueParser, ValueParserFactory};
use clap::{Parser, Subcommand};
use colored::Colorize;
use itertools::Itertools;
use path_absolutize::path_dedot;
use regex::Regex;
use ruff_command_line::TerminalColor;
use ruff_graph::Direction;
use ruff_linter::line_width::LineLength;
use ruff_linter::logging::LogLevel;
use ruff_linter::registry::Rule;
use ruff_linter::settings::types::{
    ExtensionPair, FilePattern, OutputFormat, PatternPrefixPair, PerFileIgnore, PreviewMode,
    PythonVersion, UnsafeFixes,
};
use ruff_linter::{RuleParser, UnresolvedRuleSelector, UnresolvedRuleSelectorParser};
use ruff_options_metadata::{OptionEntry, OptionsMetadata};
use ruff_python_ast as ast;
use ruff_ranged_value::{ValueSource, ValueSourceGuard};
use ruff_source_file::{LineIndex, OneIndexed, PositionEncoding};
use ruff_text_size::TextRange;
use ruff_workspace::configuration::{Configuration, RuleSelection};
use ruff_workspace::options::{Options, PycodestyleOptions};
use ruff_workspace::resolver::ConfigurationTransformer;
use rustc_hash::FxHashMap;
use toml;

#[doc = " All configuration options that can be passed \"globally\","]
#[doc = " i.e., can be passed to all subcommands"]
#[derive(Debug, Default, Clone, clap::Args)]
pub struct GlobalConfigArgs {
    #[clap(flatten)]
    log_level_args: LogLevelArgs,
    #[doc = " Either a path to a TOML configuration file (`pyproject.toml` or `ruff.toml`),"]
    #[doc = " or a TOML `<KEY> = <VALUE>` pair"]
    #[doc = " (such as you might find in a `ruff.toml` configuration file)"]
    #[doc = " overriding a specific configuration option"]
    #[doc = " (e.g., `--config \"line-length = 100\"` or `--config \"format.quote-style = 'single'\"`)."]
    #[doc = " Overrides of individual settings using this option always take precedence"]
    #[doc = " over all configuration files, including configuration files that were also"]
    #[doc = " specified using `--config`."]
    #[arg(
        long,
        action = clap::ArgAction::Append,
        value_name = "CONFIG_OPTION",
        value_parser = ConfigArgumentParser,
        global = true,
        help_heading = "Global options",
    )]
    config: Vec<SingleConfigArgument>,
    #[doc = " Ignore all configuration files."]
    #[arg(long, help_heading = "Global options", global = true)]
    isolated: bool,

    #[doc = " Control when colored output is used."]
    #[arg(
        long,
        value_name = "WHEN",
        help_heading = "Global options",
        global = true
    )]
    pub(crate) color: Option<TerminalColor>,
}

impl GlobalConfigArgs {
    pub fn log_level(&self) -> LogLevel {
        LogLevel::from(&self.log_level_args)
    }

    #[must_use]
    fn partition(self) -> (LogLevel, Vec<SingleConfigArgument>, bool) {
        (self.log_level(), self.config, self.isolated)
    }
}

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .usage(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .literal(AnsiColor::Cyan.on_default().effects(Effects::BOLD))
    .placeholder(AnsiColor::Cyan.on_default());

#[derive(Debug, Parser)]
#[command(
    author,
    name = "ruff",
    about = "Ruff: An extremely fast Python linter and code formatter.",
    after_help = "For help with a specific command, see: `ruff help <command>`."
)]
#[command(version)]
#[command(styles = STYLES)]
pub struct Args {
    #[command(subcommand)]
    pub(crate) command: Command,
    #[clap(flatten)]
    pub(crate) global_options: GlobalConfigArgs,
}

#[expect(clippy::large_enum_variant)]
#[derive(Debug, clap::Subcommand)]
pub enum Command {
    #[doc = " Run Ruff on the given files or directories."]
    Check(CheckCommand),
    #[doc = " Explain a rule (or all rules)."]
    #[command(group = clap::ArgGroup::new("selector").multiple(false).required(true))]
    Rule {
        #[doc = " Rule to explain"]
        #[arg(value_parser=RuleParser, group = "selector", hide_possible_values = true)]
        rule: Option<Rule>,

        #[doc = " Explain all rules"]
        #[arg(long, conflicts_with = "rule", group = "selector")]
        all: bool,

        #[doc = " Output format"]
        #[arg(long, value_enum, default_value = "text")]
        output_format: HelpFormat,
    },
    #[doc = " List or describe the available configuration options."]
    Config {
        #[doc = " Config key to show"]
        #[arg(
            value_parser = OptionStringParser,
            hide_possible_values = true
        )]
        option: Option<OptionString>,
        #[doc = " Output format"]
        #[arg(long, value_enum, default_value = "text")]
        output_format: HelpFormat,
    },
    #[doc = " List all supported upstream linters."]
    Linter {
        #[doc = " Output format"]
        #[arg(long, value_enum, default_value = "text")]
        output_format: HelpFormat,
    },
    #[doc = " Clear any caches in the current directory and any subdirectories."]
    Clean,
    #[doc = " Generate shell completion."]
    #[clap(hide = true)]
    GenerateShellCompletion { shell: clap_complete_command::Shell },
    #[doc = " Run the Ruff formatter on the given files or directories."]
    Format(FormatCommand),
    #[doc = " Run the language server."]
    Server(ServerCommand),
    #[doc = " Run analysis over Python source code."]
    #[clap(subcommand)]
    Analyze(AnalyzeCommand),
    #[doc = " Display Ruff's version"]
    Version {
        #[arg(long, value_enum, default_value = "text")]
        output_format: HelpFormat,
    },
}

#[derive(Debug, Subcommand)]
pub enum AnalyzeCommand {
    #[doc = " Generate a map of Python file dependencies or dependents."]
    Graph(AnalyzeGraphCommand),
}

#[derive(Clone, Debug, clap::Parser)]
#[expect(clippy::struct_excessive_bools)]
pub struct AnalyzeGraphCommand {
    #[doc = " List of files or directories to include."]
    #[clap(help = "List of files or directories to include [default: .]")]
    files: Vec<PathBuf>,
    #[doc = " The direction of the import map. By default, generates a dependency map, i.e., a map from"]
    #[doc = " file to files that it depends on. Use `--direction dependents` to generate a map from file"]
    #[doc = " to files that depend on it."]
    #[clap(long, value_enum, default_value_t)]
    direction: Direction,
    #[doc = " Attempt to detect imports from string literals."]
    #[clap(long)]
    detect_string_imports: bool,
    #[doc = " The minimum number of dots in a string import to consider it a valid import."]
    #[clap(long)]
    min_dots: Option<usize>,
    #[doc = " Enable preview mode. Use `--no-preview` to disable."]
    #[arg(long, overrides_with("no_preview"))]
    preview: bool,
    #[clap(long, overrides_with("preview"), hide = true)]
    no_preview: bool,
    #[doc = " The minimum Python version that should be supported."]
    #[arg(long, value_enum)]
    target_version: Option<PythonVersion>,
    #[doc = " Path to a virtual environment to use for resolving additional dependencies"]
    #[arg(long)]
    python: Option<PathBuf>,
    #[doc = " Include imports that are only used for type checking (i.e., imports within `if TYPE_CHECKING:` blocks)."]
    #[doc = " Use `--no-type-checking-imports` to exclude imports that are only used for type checking."]
    #[arg(long, overrides_with("no_type_checking_imports"))]
    type_checking_imports: bool,
    #[arg(long, overrides_with("type_checking_imports"), hide = true)]
    no_type_checking_imports: bool,
}

#[derive(Clone, Debug, clap::Parser)]
#[expect(clippy::struct_excessive_bools)]
pub struct CheckCommand {
    #[doc = " List of files or directories to check."]
    #[clap(help = "List of files or directories to check, or `-` to read from stdin [default: .]")]
    files: Vec<PathBuf>,
    #[doc = " Apply fixes to resolve lint violations."]
    #[doc = " Use `--no-fix` to disable or `--unsafe-fixes` to include unsafe fixes."]
    #[arg(long, overrides_with("no_fix"))]
    fix: bool,
    #[clap(long, overrides_with("fix"), hide = true)]
    no_fix: bool,
    #[doc = " Include fixes that may not retain the original intent of the code."]
    #[doc = " Use `--no-unsafe-fixes` to disable."]
    #[arg(long, overrides_with("no_unsafe_fixes"))]
    unsafe_fixes: bool,
    #[arg(long, overrides_with("unsafe_fixes"), hide = true)]
    no_unsafe_fixes: bool,
    #[doc = " Show an enumeration of all fixed lint violations."]
    #[doc = " Use `--no-show-fixes` to disable."]
    #[arg(long, overrides_with("no_show_fixes"))]
    show_fixes: bool,
    #[clap(long, overrides_with("show_fixes"), hide = true)]
    no_show_fixes: bool,
    #[doc = " Avoid writing any fixed files back; instead, output a diff for each changed file to stdout, and exit 0 if there are no diffs."]
    #[doc = " Implies `--fix-only`."]
    #[arg(long, conflicts_with = "show_fixes")]
    diff: bool,
    #[doc = " Run in watch mode by re-running whenever files change."]
    #[arg(short, long)]
    watch: bool,
    #[doc = " Apply fixes to resolve lint violations, but don't report on, or exit non-zero for, leftover violations. Implies `--fix`."]
    #[doc = " Use `--no-fix-only` to disable or `--unsafe-fixes` to include unsafe fixes."]
    #[arg(long, overrides_with("no_fix_only"))]
    fix_only: bool,
    #[clap(long, overrides_with("fix_only"), hide = true)]
    no_fix_only: bool,
    #[doc = " Ignore any `# noqa` comments."]
    #[arg(long)]
    ignore_noqa: bool,

    #[doc = " Output serialization format for violations."]
    #[doc = " The default serialization format is \"full\"."]
    #[arg(long, value_enum, env = "RUFF_OUTPUT_FORMAT")]
    output_format: Option<OutputFormat>,

    #[doc = " Specify file to write the linter output to (default: stdout)."]
    #[arg(short, long, env = "RUFF_OUTPUT_FILE")]
    output_file: Option<PathBuf>,
    #[doc = " The minimum Python version that should be supported."]
    #[arg(long, value_enum)]
    target_version: Option<PythonVersion>,
    #[doc = " Enable preview mode; checks will include unstable rules and fixes."]
    #[doc = " Use `--no-preview` to disable."]
    #[arg(long, overrides_with("no_preview"))]
    preview: bool,
    #[clap(long, overrides_with("preview"), hide = true)]
    no_preview: bool,
    #[doc = " Comma-separated list of rule codes to enable (or ALL, to enable all rules)."]
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "RULE_CODE",
        value_parser = UnresolvedRuleSelectorParser,
        help_heading = "Rule selection",
        hide_possible_values = true
    )]
    select: Option<Vec<UnresolvedRuleSelector>>,
    #[doc = " Comma-separated list of rule codes to disable."]
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "RULE_CODE",
        value_parser = UnresolvedRuleSelectorParser,
        help_heading = "Rule selection",
        hide_possible_values = true
    )]
    ignore: Option<Vec<UnresolvedRuleSelector>>,
    #[doc = " Like --select, but adds additional rule codes on top of those already specified."]
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "RULE_CODE",
        value_parser = UnresolvedRuleSelectorParser,
        help_heading = "Rule selection",
        hide_possible_values = true
    )]
    extend_select: Option<Vec<UnresolvedRuleSelector>>,
    #[doc = " Like --ignore. (Deprecated: You can just use --ignore instead.)"]
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "RULE_CODE",
        value_parser = UnresolvedRuleSelectorParser,
        help_heading = "Rule selection",
        hide = true
    )]
    extend_ignore: Option<Vec<UnresolvedRuleSelector>>,
    #[doc = " List of mappings from file pattern to code to exclude."]
    #[arg(long, value_delimiter = ',', help_heading = "Rule selection")]
    per_file_ignores: Option<Vec<PatternPrefixPair>>,
    #[doc = " Like `--per-file-ignores`, but adds additional ignores on top of those already specified."]
    #[arg(long, value_delimiter = ',', help_heading = "Rule selection")]
    extend_per_file_ignores: Option<Vec<PatternPrefixPair>>,
    #[doc = " List of paths, used to omit files and/or directories from analysis."]
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "FILE_PATTERN",
        help_heading = "File selection"
    )]
    exclude: Option<Vec<FilePattern>>,
    #[doc = " Like --exclude, but adds additional files and directories on top of those already excluded."]
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "FILE_PATTERN",
        help_heading = "File selection"
    )]
    extend_exclude: Option<Vec<FilePattern>>,
    #[doc = " List of rule codes to treat as eligible for fix. Only applicable when fix itself is enabled (e.g., via `--fix`)."]
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "RULE_CODE",
        value_parser = UnresolvedRuleSelectorParser,
        help_heading = "Rule selection",
        hide_possible_values = true
    )]
    fixable: Option<Vec<UnresolvedRuleSelector>>,
    #[doc = " List of rule codes to treat as ineligible for fix. Only applicable when fix itself is enabled (e.g., via `--fix`)."]
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "RULE_CODE",
        value_parser = UnresolvedRuleSelectorParser,
        help_heading = "Rule selection",
        hide_possible_values = true
    )]
    unfixable: Option<Vec<UnresolvedRuleSelector>>,
    #[doc = " Like --fixable, but adds additional rule codes on top of those already specified."]
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "RULE_CODE",
        value_parser = UnresolvedRuleSelectorParser,
        help_heading = "Rule selection",
        hide_possible_values = true
    )]
    extend_fixable: Option<Vec<UnresolvedRuleSelector>>,
    #[doc = " Like --unfixable. (Deprecated: You can just use --unfixable instead.)"]
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "RULE_CODE",
        value_parser = UnresolvedRuleSelectorParser,
        help_heading = "Rule selection",
        hide = true
    )]
    extend_unfixable: Option<Vec<UnresolvedRuleSelector>>,
    #[doc = " Respect file exclusions via `.gitignore` and other standard ignore files."]
    #[doc = " Use `--no-respect-gitignore` to disable."]
    #[arg(
        long,
        overrides_with("no_respect_gitignore"),
        help_heading = "File selection"
    )]
    respect_gitignore: bool,
    #[clap(long, overrides_with("respect_gitignore"), hide = true)]
    no_respect_gitignore: bool,
    #[doc = " Enforce exclusions, even for paths passed to Ruff directly on the command-line."]
    #[doc = " Use `--no-force-exclude` to disable."]
    #[arg(
        long,
        overrides_with("no_force_exclude"),
        help_heading = "File selection"
    )]
    force_exclude: bool,
    #[clap(long, overrides_with("force_exclude"), hide = true)]
    no_force_exclude: bool,
    #[doc = " Set the line-length for length-associated rules and automatic formatting."]
    #[arg(long, help_heading = "Rule configuration", hide = true)]
    line_length: Option<LineLength>,
    #[doc = " Regular expression matching the name of dummy variables."]
    #[arg(long, help_heading = "Rule configuration", hide = true)]
    dummy_variable_rgx: Option<Regex>,
    #[doc = " Disable cache reads."]
    #[arg(short, long, env = "RUFF_NO_CACHE", help_heading = "Miscellaneous")]
    no_cache: bool,
    #[doc = " Path to the cache directory."]
    #[arg(long, env = "RUFF_CACHE_DIR", help_heading = "Miscellaneous")]
    cache_dir: Option<PathBuf>,
    #[doc = " The name of the file when passing it through stdin."]
    #[arg(long, help_heading = "Miscellaneous")]
    stdin_filename: Option<PathBuf>,
    #[doc = " List of mappings from file extension to language (one of `python`, `ipynb`, `pyi`). For"]
    #[doc = " example, to treat `.ipy` files as IPython notebooks, use `--extension ipy:ipynb`."]
    #[arg(long, value_delimiter = ',')]
    extension: Option<Vec<ExtensionPair>>,
    #[doc = " Exit with status code \"0\", even upon detecting lint violations."]
    #[arg(
        short,
        long,
        help_heading = "Miscellaneous",
        conflicts_with = "exit_non_zero_on_fix"
    )]
    exit_zero: bool,
    #[doc = " Exit with a non-zero status code if any files were modified via fix, even if no lint violations remain."]
    #[arg(long, help_heading = "Miscellaneous", conflicts_with = "exit_zero")]
    exit_non_zero_on_fix: bool,
    #[doc = " Show counts for every rule with at least one violation."]
    #[arg(
        long,
        conflicts_with = "diff",
        conflicts_with = "watch",
    )]
    statistics: bool,
    #[doc = " Enable automatic additions of `noqa` directives to failing lines."]
    #[doc = " Optionally provide a reason to append after the codes."]
    #[arg(
        long,
        value_name = "REASON",
        default_missing_value = "",
        num_args = 0..=1,
        require_equals = true,
        conflicts_with = "add_ignore",
        conflicts_with = "show_files",
        conflicts_with = "show_settings",
        conflicts_with = "ignore_noqa",
        conflicts_with = "statistics",
        conflicts_with = "stdin_filename",
        conflicts_with = "watch",
        conflicts_with = "fix",
        conflicts_with = "diff",
    )]
    add_noqa: Option<String>,
    #[doc = " Enable automatic additions of `ruff: ignore` comments to failing lines."]
    #[doc = " Optionally provide a reason to append after the codes."]
    #[doc = " In preview, add suppression comments with rule names instead."]
    #[arg(
        long,
        value_name = "REASON",
        default_missing_value = "",
        num_args = 0..=1,
        require_equals = true,
        conflicts_with = "add_noqa",
        conflicts_with = "show_files",
        conflicts_with = "show_settings",
        conflicts_with = "ignore_noqa",
        conflicts_with = "statistics",
        conflicts_with = "stdin_filename",
        conflicts_with = "watch",
        conflicts_with = "fix",
        conflicts_with = "diff",
    )]
    add_ignore: Option<String>,
    #[doc = " See the files Ruff will be run against with the current settings."]
    #[arg(
        long,
        conflicts_with = "add_noqa",
        conflicts_with = "show_settings",
        conflicts_with = "ignore_noqa",
        conflicts_with = "statistics",
        conflicts_with = "stdin_filename",
        conflicts_with = "watch",
    )]
    show_files: bool,
    #[doc = " See the settings Ruff will use to lint a given Python file."]
    #[arg(
        long,
        conflicts_with = "add_noqa",
        conflicts_with = "show_files",
        conflicts_with = "ignore_noqa",
        conflicts_with = "statistics",
        conflicts_with = "stdin_filename",
        conflicts_with = "watch",
    )]
    show_settings: bool,
}

#[derive(Clone, Debug, clap::Parser)]
#[expect(clippy::struct_excessive_bools)]
pub struct FormatCommand {
    #[doc = " List of files or directories to format."]
    #[clap(
        help = "List of files or directories to format, or `-` to read from stdin [default: .]"
    )]
    files: Vec<PathBuf>,
    #[doc = " Avoid writing any formatted files back; instead, exit with a non-zero status code if any"]
    #[doc = " files would have been modified, and zero otherwise."]
    #[arg(long)]
    check: bool,
    #[doc = " Avoid writing any formatted files back; instead, exit with a non-zero status code and the"]
    #[doc = " difference between the current file and how the formatted file would look like."]
    #[arg(long)]
    diff: bool,

    #[doc = " Disable cache reads."]
    #[arg(short, long, env = "RUFF_NO_CACHE", help_heading = "Miscellaneous")]
    no_cache: bool,
    #[doc = " Path to the cache directory."]
    #[arg(long, env = "RUFF_CACHE_DIR", help_heading = "Miscellaneous")]
    cache_dir: Option<PathBuf>,

    #[doc = " Respect file exclusions via `.gitignore` and other standard ignore files."]
    #[doc = " Use `--no-respect-gitignore` to disable."]
    #[arg(
        long,
        overrides_with("no_respect_gitignore"),
        help_heading = "File selection"
    )]
    respect_gitignore: bool,
    #[clap(long, overrides_with("respect_gitignore"), hide = true)]
    no_respect_gitignore: bool,
    #[doc = " List of paths, used to omit files and/or directories from analysis."]
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "FILE_PATTERN",
        help_heading = "File selection"
    )]
    exclude: Option<Vec<FilePattern>>,
    #[doc = " Like --exclude, but adds additional files and directories on top of those already excluded."]
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "FILE_PATTERN",
        help_heading = "File selection"
    )]
    pub extend_exclude: Option<Vec<FilePattern>>,

    #[doc = " Enforce exclusions, even for paths passed to Ruff directly on the command-line."]
    #[doc = " Use `--no-force-exclude` to disable."]
    #[arg(
        long,
        overrides_with("no_force_exclude"),
        help_heading = "File selection"
    )]
    force_exclude: bool,
    #[clap(long, overrides_with("force_exclude"), hide = true)]
    no_force_exclude: bool,
    #[doc = " Set the line-length."]
    #[arg(long, help_heading = "Format configuration")]
    line_length: Option<LineLength>,
    #[doc = " The name of the file when passing it through stdin."]
    #[arg(long, help_heading = "Miscellaneous")]
    stdin_filename: Option<PathBuf>,
    #[doc = " List of mappings from file extension to language (one of `python`, `ipynb`, `pyi`). For"]
    #[doc = " example, to treat `.ipy` files as IPython notebooks, use `--extension ipy:ipynb`."]
    #[arg(long, value_delimiter = ',')]
    extension: Option<Vec<ExtensionPair>>,
    #[doc = " The minimum Python version that should be supported."]
    #[arg(long, value_enum)]
    target_version: Option<PythonVersion>,
    #[doc = " Enable preview mode; enables unstable formatting."]
    #[doc = " Use `--no-preview` to disable."]
    #[arg(long, overrides_with("no_preview"))]
    preview: bool,
    #[clap(long, overrides_with("preview"), hide = true)]
    no_preview: bool,

    #[doc = " When specified, Ruff will try to only format the code in the given range."]
    #[doc = " It might be necessary to extend the start backwards or the end forwards, to fully enclose a logical line."]
    #[doc = " The `<RANGE>` uses the format `<start_line>:<start_column>-<end_line>:<end_column>`."]
    #[doc = ""]
    #[doc = " - The line and column numbers are 1 based."]
    #[doc = " - The column specifies the nth-unicode codepoint on that line."]
    #[doc = " - The end offset is exclusive."]
    #[doc = " - The column numbers are optional. You can write `--range=1-2` instead of `--range=1:1-2:1`."]
    #[doc = " - The end position is optional. You can write `--range=2` to format the entire document starting from the second line."]
    #[doc = " - The start position is optional. You can write `--range=-3` to format the first three lines of the document."]
    #[doc = ""]
    #[doc = " The option can only be used when formatting a single file. Range formatting of notebooks is unsupported."]
    #[clap(long, help_heading = "Editor options", verbatim_doc_comment)]
    range: Option<FormatRange>,

    #[doc = " Exit with a non-zero status code if any files were modified via format, even if all files were formatted successfully."]
    #[arg(long, help_heading = "Miscellaneous", alias = "exit-non-zero-on-fix")]
    exit_non_zero_on_format: bool,

    #[doc = " Output serialization format for violations, when used with `--check`."]
    #[doc = " The default serialization format is \"full\"."]
    #[arg(long, value_enum, env = "RUFF_OUTPUT_FORMAT")]
    output_format: Option<OutputFormat>,
}

#[derive(Copy, Clone, Debug, clap::Parser)]
pub struct ServerCommand {
    #[doc = " Treat all workspaces as untrusted, disabling the uv formatter backend."]
    #[arg(long)]
    untrusted_workspace: bool,

    #[doc = " Enable preview mode. Use `--no-preview` to disable."]
    #[doc = ""]
    #[doc = " This enables unstable server features and turns on the preview mode for the linter"]
    #[doc = " and the formatter."]
    #[arg(long, overrides_with("no_preview"))]
    preview: bool,
    #[clap(long, overrides_with("preview"), hide = true)]
    no_preview: bool,
}

impl ServerCommand {
    pub(crate) fn resolve_workspace_trust(self) -> ruff_server::WorkspaceTrust {
        if self.untrusted_workspace {
            ruff_server::WorkspaceTrust::Untrusted
        } else {
            ruff_server::WorkspaceTrust::Trusted
        }
    }

    pub(crate) fn resolve_preview(self) -> Option<bool> {
        resolve_bool_arg(self.preview, self.no_preview)
    }
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum HelpFormat {
    Text,
    Json,
}

#[expect(clippy::module_name_repetitions)]
#[derive(Debug, Default, Clone, clap::Args)]
pub struct LogLevelArgs {
    #[doc = " Enable verbose logging."]
    #[arg(
        short,
        long,
        global = true,
        group = "verbosity",
        help_heading = "Log levels"
    )]
    verbose: bool,
    #[doc = " Print diagnostics, but nothing else."]
    #[arg(
        short,
        long,
        global = true,
        group = "verbosity",
        help_heading = "Log levels"
    )]
    quiet: bool,
    #[doc = " Disable all logging (but still exit with status code \"1\" upon detecting diagnostics)."]
    #[arg(
        short,
        long,
        global = true,
        group = "verbosity",
        help_heading = "Log levels"
    )]
    silent: bool,
}

impl From<&LogLevelArgs> for LogLevel {
    fn from(args: &LogLevelArgs) -> Self {
        if args.silent {
            Self::Silent
        } else if args.quiet {
            Self::Quiet
        } else if args.verbose {
            Self::Verbose
        } else {
            Self::Default
        }
    }
}

#[derive(Default)]
pub struct ConfigArguments {
    pub(crate) isolated: bool,
    pub(crate) log_level: LogLevel,
    config_file: Option<PathBuf>,
    overrides: Configuration,
    per_flag_overrides: ExplicitConfigOverrides,
}

impl ConfigArguments {
    pub(crate) fn config_file(&self) -> Option<&Path> {
        self.config_file.as_deref()
    }

    fn from_cli_arguments(
        global_options: GlobalConfigArgs,
        per_flag_overrides: ExplicitConfigOverrides,
    ) -> anyhow::Result<Self> {
        let (log_level, config_options, isolated) = global_options.partition();
        let mut config_file: Option<PathBuf> = None;
        let mut overrides = Configuration::default();

        for option in config_options {
            match option {
                SingleConfigArgument::SettingsOverride(overridden_option) => {
                    let overridden_option = Arc::try_unwrap(overridden_option)
                        .unwrap_or_else(|option| option.deref().clone());
                    overrides = overrides.combine(Configuration::from_options(
                        overridden_option,
                        None,
                        &path_dedot::CWD,
                    )?);
                }
                SingleConfigArgument::FilePath(path) => {
                    if isolated {
                        bail!(
                            "\
The argument `--config={}` cannot be used with `--isolated`

  tip: You cannot specify a configuration file and also specify `--isolated`,
       as `--isolated` causes ruff to ignore all configuration files.
       For more information, try `--help`.
",
                            path.display()
                        );
                    }
                    if let Some(ref config_file) = config_file {
                        let (first, second) = (config_file.display(), path.display());
                        bail!(
                            "\
You cannot specify more than one configuration file on the command line.

  tip: remove either `--config={first}` or `--config={second}`.
       For more information, try `--help`.
"
                        );
                    }
                    config_file = Some(path);
                }
            }
        }
        Ok(Self {
            isolated,
            log_level,
            config_file,
            overrides,
            per_flag_overrides,
        })
    }
}

impl ConfigurationTransformer for ConfigArguments {
    fn transform(&self, config: Configuration) -> Configuration {
        let with_config_overrides = self.overrides.clone().combine(config);
        self.per_flag_overrides.transform(with_config_overrides)
    }
}

impl CheckCommand {
    pub(crate) fn partition(
        self,
        global_options: GlobalConfigArgs,
    ) -> anyhow::Result<(CheckArguments, ConfigArguments)> {
        let check_arguments = CheckArguments {
            add_noqa: self.add_noqa,
            add_ignore: self.add_ignore,
            diff: self.diff,
            exit_non_zero_on_fix: self.exit_non_zero_on_fix,
            exit_zero: self.exit_zero,
            files: self.files,
            ignore_noqa: self.ignore_noqa,
            no_cache: self.no_cache,
            output_file: self.output_file,
            show_files: self.show_files,
            show_settings: self.show_settings,
            statistics: self.statistics,
            stdin_filename: self.stdin_filename,
            watch: self.watch,
        };

        let cli_overrides = ExplicitConfigOverrides {
            dummy_variable_rgx: self.dummy_variable_rgx,
            exclude: self.exclude,
            extend_exclude: self.extend_exclude,
            extend_fixable: self.extend_fixable,
            extend_ignore: self.extend_ignore,
            extend_per_file_ignores: self.extend_per_file_ignores,
            extend_select: self.extend_select,
            extend_unfixable: self.extend_unfixable,
            fixable: self.fixable,
            ignore: self.ignore,
            line_length: self.line_length,
            per_file_ignores: self.per_file_ignores,
            preview: resolve_bool_arg(self.preview, self.no_preview).map(PreviewMode::from),
            respect_gitignore: resolve_bool_arg(self.respect_gitignore, self.no_respect_gitignore),
            select: self.select,
            target_version: self.target_version.map(ast::PythonVersion::from),
            unfixable: self.unfixable,
            cache_dir: self.cache_dir,
            fix: resolve_bool_arg(self.fix, self.no_fix),
            fix_only: resolve_bool_arg(self.fix_only, self.no_fix_only),
            unsafe_fixes: resolve_bool_arg(self.unsafe_fixes, self.no_unsafe_fixes)
                .map(UnsafeFixes::from),
            force_exclude: resolve_bool_arg(self.force_exclude, self.no_force_exclude),
            output_format: self.output_format,
            show_fixes: resolve_bool_arg(self.show_fixes, self.no_show_fixes),
            extension: self.extension,
            ..ExplicitConfigOverrides::default()
        };

        let config_args = ConfigArguments::from_cli_arguments(global_options, cli_overrides)?;
        Ok((check_arguments, config_args))
    }
}

impl FormatCommand {
    pub fn partition(
        self,
        global_options: GlobalConfigArgs,
    ) -> anyhow::Result<(FormatArguments, ConfigArguments)> {
        let format_arguments = FormatArguments {
            check: self.check,
            diff: self.diff,
            files: self.files,
            no_cache: self.no_cache,
            stdin_filename: self.stdin_filename,
            range: self.range,
            exit_non_zero_on_format: self.exit_non_zero_on_format,
        };

        let cli_overrides = ExplicitConfigOverrides {
            line_length: self.line_length,
            respect_gitignore: resolve_bool_arg(self.respect_gitignore, self.no_respect_gitignore),
            exclude: self.exclude,
            extend_exclude: self.extend_exclude,
            preview: resolve_bool_arg(self.preview, self.no_preview).map(PreviewMode::from),
            force_exclude: resolve_bool_arg(self.force_exclude, self.no_force_exclude),
            target_version: self.target_version.map(ast::PythonVersion::from),
            cache_dir: self.cache_dir,
            extension: self.extension,
            output_format: self.output_format,
            ..ExplicitConfigOverrides::default()
        };

        let config_args = ConfigArguments::from_cli_arguments(global_options, cli_overrides)?;
        Ok((format_arguments, config_args))
    }
}

impl AnalyzeGraphCommand {
    pub(crate) fn partition(
        self,
        global_options: GlobalConfigArgs,
    ) -> anyhow::Result<(AnalyzeGraphArgs, ConfigArguments)> {
        let format_arguments = AnalyzeGraphArgs {
            files: self.files,
            direction: self.direction,
            python: self.python,
        };

        let cli_overrides = ExplicitConfigOverrides {
            detect_string_imports: if self.detect_string_imports {
                Some(true)
            } else {
                None
            },
            string_imports_min_dots: self.min_dots,
            preview: resolve_bool_arg(self.preview, self.no_preview).map(PreviewMode::from),
            target_version: self.target_version.map(ast::PythonVersion::from),
            type_checking_imports: resolve_bool_arg(
                self.type_checking_imports,
                self.no_type_checking_imports,
            ),
            ..ExplicitConfigOverrides::default()
        };

        let config_args = ConfigArguments::from_cli_arguments(global_options, cli_overrides)?;
        Ok((format_arguments, config_args))
    }
}

fn resolve_bool_arg(yes: bool, no: bool) -> Option<bool> {
    match (yes, no) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        (false, false) => None,
        (..) => unreachable!("Clap should make this impossible"),
    }
}

#[derive(Debug)]
enum InvalidConfigFlagReason {
    InvalidToml(toml::de::Error),
    ValidTomlButInvalidRuffSchema(toml::de::Error),
    ExtendPassedViaConfigFlag,
}

impl InvalidConfigFlagReason {
    const fn description(&self) -> &'static str {
        match self {
            Self::InvalidToml(_) => "The supplied argument is not valid TOML",
            Self::ValidTomlButInvalidRuffSchema(_) => {
                "Could not parse the supplied argument as a `ruff.toml` configuration option"
            }
            Self::ExtendPassedViaConfigFlag => "Cannot include `extend` in a --config flag value",
        }
    }
}

#[derive(Clone, Debug)]
pub enum SingleConfigArgument {
    FilePath(PathBuf),
    SettingsOverride(Arc<Options>),
}

#[derive(Clone)]
pub struct ConfigArgumentParser;

impl ValueParserFactory for SingleConfigArgument {
    type Parser = ConfigArgumentParser;

    fn value_parser() -> Self::Parser {
        ConfigArgumentParser
    }
}

impl TypedValueParser for ConfigArgumentParser {
    type Value = SingleConfigArgument;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<Self::Value, clap::Error> {
        let Some(value) = value.to_str() else {
            let path_to_config_file = PathBuf::from(value);
            if path_to_config_file.is_file() {
                return Ok(SingleConfigArgument::FilePath(path_to_config_file));
            }
            return Err(clap::Error::new(clap::error::ErrorKind::InvalidUtf8));
        };

        if let Ok(path_to_config_file) =
            shellexpand::full(value).map(|config| PathBuf::from(&*config))
        {
            if path_to_config_file.is_file() {
                return Ok(SingleConfigArgument::FilePath(path_to_config_file));
            }
        }

        let _guard = ValueSourceGuard::new(ValueSource::Cli, false);

        let config_parse_error = match toml::Table::from_str(value) {
            Ok(table) => match Options::from_toml_table(table) {
                Ok(option) => {
                    if option.extend.is_none() {
                        return Ok(SingleConfigArgument::SettingsOverride(Arc::new(option)));
                    }
                    InvalidConfigFlagReason::ExtendPassedViaConfigFlag
                }
                Err(underlying_error) => {
                    InvalidConfigFlagReason::ValidTomlButInvalidRuffSchema(underlying_error)
                }
            },
            Err(underlying_error) => InvalidConfigFlagReason::InvalidToml(underlying_error),
        };

        let mut new_error = clap::Error::new(clap::error::ErrorKind::ValueValidation).with_cmd(cmd);
        if let Some(arg) = arg {
            new_error.insert(
                clap::error::ContextKind::InvalidArg,
                clap::error::ContextValue::String(arg.to_string()),
            );
        }
        new_error.insert(
            clap::error::ContextKind::InvalidValue,
            clap::error::ContextValue::String(value.to_string()),
        );

        let underlying_error = match &config_parse_error {
            InvalidConfigFlagReason::ExtendPassedViaConfigFlag => {
                let tip = config_parse_error.description().into();
                new_error.insert(
                    clap::error::ContextKind::Suggested,
                    clap::error::ContextValue::StyledStrs(vec![tip]),
                );
                return Err(new_error);
            }
            InvalidConfigFlagReason::InvalidToml(underlying_error)
            | InvalidConfigFlagReason::ValidTomlButInvalidRuffSchema(underlying_error) => {
                underlying_error
            }
        };

        let tip_indent = " ".repeat("  tip: ".len());

        let mut tip = format!(
            "\
A `--config` flag must either be a path to a `.toml` configuration file
{tip_indent}or a TOML `<KEY> = <VALUE>` pair overriding a specific configuration
{tip_indent}option"
        );

        if Path::new(value)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
        {
            if !value.contains('=') {
                let _ = write!(
                    &mut tip,
                    "

It looks like you were trying to pass a path to a configuration file.
The path `{value}` does not point to a configuration file"
                );
            }
        } else if let Some((key, value)) = value.split_once('=') {
            let key = key.trim_ascii();
            let value = value.trim_ascii_start();

            match Options::metadata().find(key) {
                Some(OptionEntry::Set(set)) if !value.starts_with('{') => {
                    let prefixed_subfields = set
                        .collect_fields()
                        .iter()
                        .map(|(name, _)| format!("- `{key}.{name}`"))
                        .join("\n");

                    let _ = write!(
                        &mut tip,
                        "

`{key}` is a table of configuration options.
Did you want to override one of the table's subkeys?

Possible choices:

{prefixed_subfields}"
                    );
                }
                _ => {
                    let _ = write!(
                        &mut tip,
                        "\n\n{}:\n\n{underlying_error}",
                        config_parse_error.description()
                    );
                }
            }
        }
        let tip = tip.trim_end().to_owned().into();

        new_error.insert(
            clap::error::ContextKind::Suggested,
            clap::error::ContextValue::StyledStrs(vec![tip]),
        );

        Err(new_error)
    }
}

#[expect(clippy::struct_excessive_bools)]
pub(crate) struct CheckArguments {
    pub(crate) add_noqa: Option<String>,
    pub(crate) add_ignore: Option<String>,
    pub(crate) diff: bool,
    pub(crate) exit_non_zero_on_fix: bool,
    pub(crate) exit_zero: bool,
    pub(crate) files: Vec<PathBuf>,
    pub(crate) ignore_noqa: bool,
    pub(crate) no_cache: bool,
    pub(crate) output_file: Option<PathBuf>,
    pub(crate) show_files: bool,
    pub(crate) show_settings: bool,
    pub(crate) statistics: bool,
    pub(crate) stdin_filename: Option<PathBuf>,
    pub(crate) watch: bool,
}

#[expect(clippy::struct_excessive_bools)]
pub struct FormatArguments {
    pub check: bool,
    pub no_cache: bool,
    pub diff: bool,
    pub files: Vec<PathBuf>,
    pub stdin_filename: Option<PathBuf>,
    pub range: Option<FormatRange>,
    pub exit_non_zero_on_format: bool,
}

#[derive(Copy, Clone, Debug)]
pub struct FormatRange {
    start: LineColumn,
    end: LineColumn,
}

impl FormatRange {
    pub(super) fn to_text_range(self, source: &str, line_index: &LineIndex) -> TextRange {
        let start_byte_offset =
            line_index.offset(self.start.into(), source, PositionEncoding::Utf32);
        let end_byte_offset = line_index.offset(self.end.into(), source, PositionEncoding::Utf32);

        TextRange::new(start_byte_offset, end_byte_offset)
    }
}

impl FromStr for FormatRange {
    type Err = FormatRangeParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (start, end) = value.split_once('-').unwrap_or((value, ""));

        let start = if start.is_empty() {
            LineColumn::default()
        } else {
            start.parse().map_err(FormatRangeParseError::InvalidStart)?
        };

        let end = if end.is_empty() {
            LineColumn {
                line: OneIndexed::MAX,
                column: OneIndexed::MAX,
            }
        } else {
            end.parse().map_err(FormatRangeParseError::InvalidEnd)?
        };

        if start > end {
            return Err(FormatRangeParseError::StartGreaterThanEnd(start, end));
        }

        Ok(FormatRange { start, end })
    }
}

#[derive(Clone, Debug)]
pub enum FormatRangeParseError {
    InvalidStart(LineColumnParseError),
    InvalidEnd(LineColumnParseError),

    StartGreaterThanEnd(LineColumn, LineColumn),
}

impl std::fmt::Display for FormatRangeParseError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let tip = "  tip:".bold().green();
        match self {
            FormatRangeParseError::StartGreaterThanEnd(start, end) => {
                write!(
                    f,
                    "the start position '{start_invalid}' is greater than the end position '{end_invalid}'.\n  {tip} Try switching start and end: '{end}-{start}'",
                    start_invalid = start.to_string().bold().yellow(),
                    end_invalid = end.to_string().bold().yellow(),
                    start = start.to_string().green().bold(),
                    end = end.to_string().green().bold()
                )
            }
            FormatRangeParseError::InvalidStart(inner) => inner.write(f, true),
            FormatRangeParseError::InvalidEnd(inner) => inner.write(f, false),
        }
    }
}

impl std::error::Error for FormatRangeParseError {}

#[derive(Copy, Clone, Debug)]
pub struct LineColumn {
    line: OneIndexed,
    column: OneIndexed,
}

impl From<LineColumn> for ruff_source_file::SourceLocation {
    fn from(value: LineColumn) -> Self {
        Self {
            line: value.line,
            character_offset: value.column,
        }
    }
}

impl std::fmt::Display for LineColumn {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{line}:{column}", line = self.line, column = self.column)
    }
}

impl Default for LineColumn {
    fn default() -> Self {
        LineColumn {
            line: OneIndexed::MIN,
            column: OneIndexed::MIN,
        }
    }
}

impl PartialOrd for LineColumn {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for LineColumn {
    fn cmp(&self, other: &Self) -> Ordering {
        self.line
            .cmp(&other.line)
            .then(self.column.cmp(&other.column))
    }
}

impl PartialEq for LineColumn {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for LineColumn {}

impl FromStr for LineColumn {
    type Err = LineColumnParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (line, column) = value.split_once(':').unwrap_or((value, "1"));

        let line: usize = line.parse().map_err(LineColumnParseError::LineParseError)?;
        let column: usize = column
            .parse()
            .map_err(LineColumnParseError::ColumnParseError)?;

        match (OneIndexed::new(line), OneIndexed::new(column)) {
            (Some(line), Some(column)) => Ok(LineColumn { line, column }),
            (Some(line), None) => Err(LineColumnParseError::ZeroColumnIndex { line }),
            (None, Some(column)) => Err(LineColumnParseError::ZeroLineIndex { column }),
            (None, None) => Err(LineColumnParseError::ZeroLineAndColumnIndex),
        }
    }
}

#[derive(Clone, Debug)]
pub enum LineColumnParseError {
    ZeroLineIndex { column: OneIndexed },
    ZeroColumnIndex { line: OneIndexed },
    ZeroLineAndColumnIndex,
    LineParseError(std::num::ParseIntError),
    ColumnParseError(std::num::ParseIntError),
}

impl LineColumnParseError {
    fn write(&self, f: &mut std::fmt::Formatter, start_range: bool) -> std::fmt::Result {
        let tip = "tip:".bold().green();

        let range = if start_range { "start" } else { "end" };

        match self {
            LineColumnParseError::ColumnParseError(inner) => {
                write!(
                    f,
                    "the {range}s column is not a valid number ({inner})'\n  {tip} The format is 'line:column'."
                )
            }
            LineColumnParseError::LineParseError(inner) => {
                write!(
                    f,
                    "the {range} line is not a valid number ({inner})\n  {tip} The format is 'line:column'."
                )
            }
            LineColumnParseError::ZeroColumnIndex { line } => {
                write!(
                    f,
                    "the {range} column is 0, but it should be 1 or greater.\n  {tip} The column numbers start at 1.\n  {tip} Try {suggestion} instead.",
                    suggestion = format!("{line}:1").green().bold()
                )
            }
            LineColumnParseError::ZeroLineIndex { column } => {
                write!(
                    f,
                    "the {range} line is 0, but it should be 1 or greater.\n  {tip} The line numbers start at 1.\n  {tip} Try {suggestion} instead.",
                    suggestion = format!("1:{column}").green().bold()
                )
            }
            LineColumnParseError::ZeroLineAndColumnIndex => {
                write!(
                    f,
                    "the {range} line and column are both 0, but they should be 1 or greater.\n  {tip} The line and column numbers start at 1.\n  {tip} Try {suggestion} instead.",
                    suggestion = "1:1".to_string().green().bold()
                )
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct AnalyzeGraphArgs {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) direction: Direction,
    pub(crate) python: Option<PathBuf>,
}

#[derive(Clone, Default)]
struct ExplicitConfigOverrides {
    dummy_variable_rgx: Option<Regex>,
    exclude: Option<Vec<FilePattern>>,
    extend_exclude: Option<Vec<FilePattern>>,
    extend_fixable: Option<Vec<UnresolvedRuleSelector>>,
    extend_ignore: Option<Vec<UnresolvedRuleSelector>>,
    extend_select: Option<Vec<UnresolvedRuleSelector>>,
    extend_unfixable: Option<Vec<UnresolvedRuleSelector>>,
    fixable: Option<Vec<UnresolvedRuleSelector>>,
    ignore: Option<Vec<UnresolvedRuleSelector>>,
    line_length: Option<LineLength>,
    per_file_ignores: Option<Vec<PatternPrefixPair>>,
    extend_per_file_ignores: Option<Vec<PatternPrefixPair>>,
    preview: Option<PreviewMode>,
    respect_gitignore: Option<bool>,
    select: Option<Vec<UnresolvedRuleSelector>>,
    target_version: Option<ast::PythonVersion>,
    unfixable: Option<Vec<UnresolvedRuleSelector>>,
    cache_dir: Option<PathBuf>,
    fix: Option<bool>,
    fix_only: Option<bool>,
    unsafe_fixes: Option<UnsafeFixes>,
    force_exclude: Option<bool>,
    output_format: Option<OutputFormat>,
    show_fixes: Option<bool>,
    extension: Option<Vec<ExtensionPair>>,
    detect_string_imports: Option<bool>,
    string_imports_min_dots: Option<usize>,
    type_checking_imports: Option<bool>,
}

impl ConfigurationTransformer for ExplicitConfigOverrides {
    fn transform(&self, mut config: Configuration) -> Configuration {
        if let Some(cache_dir) = &self.cache_dir {
            config.cache_dir = Some(cache_dir.clone());
        }
        if let Some(dummy_variable_rgx) = &self.dummy_variable_rgx {
            config.lint.dummy_variable_rgx = Some(dummy_variable_rgx.clone());
        }
        if let Some(exclude) = &self.exclude {
            config.exclude = Some(exclude.clone());
        }
        if let Some(extend_exclude) = &self.extend_exclude {
            config.extend_exclude.extend(extend_exclude.clone());
        }
        if let Some(extend_per_file_ignores) = &self.extend_per_file_ignores {
            config
                .lint
                .extend_per_file_ignores
                .extend(collect_per_file_ignores(extend_per_file_ignores.clone()));
        }
        if let Some(fix) = &self.fix {
            config.fix = Some(*fix);
        }
        if let Some(fix_only) = &self.fix_only {
            config.fix_only = Some(*fix_only);
        }
        if self.unsafe_fixes.is_some() {
            config.unsafe_fixes = self.unsafe_fixes;
        }
        config.lint.rule_selections.push(RuleSelection {
            select: self.select.clone(),
            ignore: self
                .ignore
                .iter()
                .cloned()
                .chain(self.extend_ignore.iter().cloned())
                .flatten()
                .collect(),
            extend_select: self.extend_select.clone().unwrap_or_default(),
            fixable: self.fixable.clone(),
            unfixable: self
                .unfixable
                .iter()
                .cloned()
                .chain(self.extend_unfixable.iter().cloned())
                .flatten()
                .collect(),
            extend_fixable: self.extend_fixable.clone().unwrap_or_default(),
        });
        if let Some(output_format) = &self.output_format {
            config.output_format = Some(*output_format);
        }
        if let Some(force_exclude) = &self.force_exclude {
            config.force_exclude = Some(*force_exclude);
        }
        if let Some(line_length) = self.line_length {
            config.line_length = Some(line_length);
            config.lint.pycodestyle = Some(PycodestyleOptions {
                max_line_length: Some(line_length),
                ..config.lint.pycodestyle.unwrap_or_default()
            });
        }
        if let Some(preview) = &self.preview {
            config.preview = Some(*preview);
            config.lint.preview = Some(*preview);
            config.format.preview = Some(*preview);
        }
        if let Some(per_file_ignores) = &self.per_file_ignores {
            config.lint.per_file_ignores = Some(collect_per_file_ignores(per_file_ignores.clone()));
        }
        if let Some(respect_gitignore) = &self.respect_gitignore {
            config.respect_gitignore = Some(*respect_gitignore);
        }
        if let Some(show_fixes) = &self.show_fixes {
            config.show_fixes = Some(*show_fixes);
        }
        if let Some(target_version) = &self.target_version {
            config.target_version = Some(*target_version);
        }
        if let Some(extension) = &self.extension {
            config.extension = Some(extension.iter().cloned().collect());
        }
        if let Some(detect_string_imports) = &self.detect_string_imports {
            config.analyze.detect_string_imports = Some(*detect_string_imports);
        }
        if let Some(string_imports_min_dots) = &self.string_imports_min_dots {
            config.analyze.string_imports_min_dots = Some(*string_imports_min_dots);
        }
        if let Some(type_checking_imports) = &self.type_checking_imports {
            config.analyze.type_checking_imports = Some(*type_checking_imports);
        }

        config
    }
}

fn collect_per_file_ignores(pairs: Vec<PatternPrefixPair>) -> Vec<PerFileIgnore> {
    let mut per_file_ignores: FxHashMap<String, Vec<UnresolvedRuleSelector>> = FxHashMap::default();
    for pair in pairs {
        per_file_ignores
            .entry(pair.pattern)
            .or_default()
            .push(pair.prefix);
    }
    per_file_ignores
        .into_iter()
        .map(|(pattern, prefixes)| PerFileIgnore::new(pattern, prefixes, None))
        .collect()
}
