//! Command-line parsing and invocation mode selection for the Blush executable.

use std::{io::IsTerminal, path::PathBuf};
use winnow_args::Args as _;

#[derive(Clone, Copy, Default, winnow_args::ValueEnum)]
#[arg(rename_all = "lowercase")]
pub enum Backend {
    Reedline,
    Vt,
    Basic,
    #[default]
    Minimal,
}

#[derive(winnow_args::Args)]
#[arg(
    name = "blush",
    about = "A Lua-configurable shell based on Brush",
    usage = "blush [OPTIONS] [SCRIPT [ARGS]...]\nblush [OPTIONS] -c COMMAND [NAME [ARGS]...]\nblush --task help  (Linux)",
    plus_options,
    disable_help_short,
    disable_version_flag,
    disable_help_subcommand
)]
pub struct Args {
    /// Use this Lua configuration file.
    #[arg(long, value_name = "FILE", conflicts = "--no-config")]
    pub config: Option<PathBuf>,
    /// Skip loading the Lua configuration.
    #[arg(long)]
    pub no_config: bool,
    /// Print the Blush version.
    #[arg(long)]
    pub version: bool,
    /// Execute the first operand as a shell command.
    #[arg(short = 'c')]
    pub command: bool,
    /// Read commands from standard input.
    #[arg(short = 's')]
    pub stdin: bool,
    /// Force interactive mode.
    #[arg(short = 'i')]
    pub interactive: bool,
    /// Start a login shell.
    #[arg(short = 'l', long)]
    pub login: bool,
    /// Use POSIX mode.
    #[arg(long)]
    pub posix: bool,
    /// Use sh mode.
    #[arg(long = "sh")]
    pub sh_mode: bool,
    /// Skip login profile files.
    #[arg(long = "noprofile")]
    pub no_profile: bool,
    /// Skip interactive startup files.
    #[arg(long = "norc")]
    pub no_rc: bool,
    /// Use this interactive startup file.
    #[arg(long = "rcfile", alias = "init-file", value_name = "FILE")]
    pub rc_file: Option<PathBuf>,
    /// Skip interactive line editing.
    #[arg(long = "noediting")]
    pub no_editing: bool,
    /// Choose the input backend.
    #[arg(long = "input-backend")]
    pub backend: Option<Backend>,
    /// Open the interactive command workspace (Linux).
    #[arg(long)]
    pub workspace: bool,
    /// Enable syntax highlighting.
    #[arg(long)]
    pub enable_highlighting: bool,
    /// Disable colored input.
    #[arg(long)]
    pub disable_color: bool,
    /// Disable bracketed paste.
    #[arg(long)]
    pub disable_bracketed_paste: bool,
    /// Enable zsh-style hooks.
    #[arg(long)]
    pub enable_zsh_hooks: bool,
    /// Enable terminal shell integration.
    #[arg(long)]
    pub enable_terminal_integration: bool,
    /// Exit on a failed command where errexit applies.
    #[arg(short = 'e')]
    pub errexit: bool,
    /// Report unset variables as errors.
    #[arg(short = 'u')]
    pub nounset: bool,
    /// Disable pathname expansion.
    #[arg(short = 'f')]
    pub noglob: bool,
    /// Check shell syntax without executing commands.
    #[arg(short = 'n')]
    pub noexec: bool,
    /// Trace commands after expansion.
    #[arg(short = 'x')]
    pub xtrace: bool,
    /// Display input as it is read.
    #[arg(short = 'v')]
    pub verbose: bool,
    /// Prevent redirection from overwriting existing regular files.
    #[arg(short = 'C')]
    pub noclobber: bool,
    /// Exit after one command.
    #[arg(short = 't')]
    pub one_command: bool,
    /// Enable a shell option.
    #[arg(short = 'o', value_name = "OPTION")]
    pub enabled_options: Vec<String>,
    /// Disable a shell option.
    #[arg(plus = 'o', value_name = "OPTION")]
    pub disabled_options: Vec<String>,
    /// Enable a shopt option.
    #[arg(short = 'O', value_name = "OPTION")]
    pub enabled_shopt: Vec<String>,
    /// Disable a shopt option.
    #[arg(plus = 'O', value_name = "OPTION")]
    pub disabled_shopt: Vec<String>,
    /// Script, command, and positional arguments.
    // Once a script or command starts, preserve option-looking arguments verbatim.
    #[arg(positional, stop_flags)]
    pub operands: Vec<String>,
}

impl Args {
    pub fn parse(words: &[String]) -> Result<Self, winnow_args::Error> {
        Self::parse_words(&winnow_args::words(words))
    }

    pub fn reads_stdin(&self) -> bool {
        !self.command && (self.stdin || self.operands.is_empty())
    }

    pub fn reads_terminal(&self) -> bool {
        self.reads_stdin() && has_terminal()
    }

    pub fn is_interactive(&self) -> bool {
        self.interactive || self.reads_terminal()
    }

    pub fn backend(&self) -> Backend {
        self.backend.unwrap_or_else(|| {
            if self.reads_terminal() && !self.no_editing {
                Backend::Reedline
            } else {
                Backend::Minimal
            }
        })
    }
}

pub fn has_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}
