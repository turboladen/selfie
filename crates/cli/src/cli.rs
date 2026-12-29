//! The clap definitions for selfie's command line.
//!
//! Doc comments in this file are user-visible: clap renders a field's first line
//! as its `-h` help and the whole comment as its `--help` long help. Edit them as
//! CLI output, not as source documentation.

use std::path::PathBuf;

use clap::{Args, ColorChoice, CommandFactory, FromArgMatches, Parser, Subcommand};
use clap_complete::engine::ArgValueCompleter;
use selfie::{dotfile_service::port::TrackMode, fs::FileMode};

use crate::completers::{complete_dotfile_spec_names, complete_package_names};
use crate::display_manager::{Channel, colors_on};

/// Selfie - A personal package manager
#[derive(Parser, Debug)]
#[clap(name = "selfie", author, version, about, long_about = None)]
pub struct ClapCli {
    /// Override the target environment from configuration file
    ///
    /// Example: --environment=macos, --environment=linux
    #[clap(long, short = 'e', global = true)]
    pub(crate) environment: Option<String>,

    /// Override the package directory from configuration file
    ///
    /// Specifies the directory where package definition files are located.
    ///
    /// A leading `~` is expanded, and a relative path is taken from the current
    /// directory.
    ///
    /// Example: --package-directory=/path/to/packages
    #[clap(long, short = 'p', global = true)]
    pub(crate) package_directory: Option<PathBuf>,

    /// Override the dotfiles directory from configuration file
    ///
    /// Specifies the directory for dotfile source files used by `selfie dotfiles deploy`.
    ///
    /// A leading `~` is expanded, and a relative path is taken from the current
    /// directory.
    ///
    /// Example: --dotfiles-directory=/path/to/dotfiles
    #[clap(long, global = true)]
    pub(crate) dotfiles_directory: Option<PathBuf>,

    /// Override the state directory from configuration file
    ///
    /// Specifies the directory for deploy state tracking: checksums, drift detection.
    ///
    /// A leading `~` is expanded, and a relative path is taken from the current
    /// directory.
    ///
    /// Example: --state-directory=/path/to/state
    #[clap(long, global = true)]
    pub(crate) state_directory: Option<PathBuf>,

    /// Enable verbose output for debugging and detailed information
    ///
    /// Shows each command's operation header, every step, each file
    /// `dotfiles deploy` found up to date, the output of the commands selfie runs, and
    /// debug logs, all on stderr. Setting `verbose: true` under `cli:` in the
    /// config file does the same.
    #[clap(long, short = 'v', global = true, default_value_t = false)]
    pub(crate) verbose: bool,

    /// Disable colored output in terminal
    ///
    /// Forces plain text output without ANSI color codes. Useful for
    /// scripts, CI environments, or terminals that don't support colors.
    #[clap(long, global = true, default_value_t = false)]
    pub(crate) no_color: bool,

    /// Run commands that write even when invoked under sudo
    ///
    /// Without this, every command that writes refuses to run under sudo: the
    /// whole run would be written by whoever sudo switched to, including the
    /// entries under your home directory, and `~` may not even resolve to your
    /// home directory once sudo has had its way with `$HOME`.
    ///
    /// `sudo -u alice` is refused on the same grounds — the damage is the same,
    /// only the owner differs.
    ///
    /// Deliberately has no configuration-file equivalent — a setting that
    /// disabled this permanently would defeat it.
    #[clap(long, global = true, default_value_t = false)]
    pub(crate) allow_sudo: bool,

    /// The main command to execute
    #[clap(subcommand)]
    pub(crate) command: ClapCommands,
}

impl ClapCli {
    /// Parses the process's command line, exiting with clap's help, version or
    /// usage error when it asks for one.
    ///
    /// That output is colored as selfie's own is on the stream it goes to, and
    /// `--no-color` anywhere before a `--` turns it off. The configuration file
    /// cannot, since it is read after this returns.
    pub(crate) fn parse_args() -> Self {
        let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
        let flag = Self::command()
            .get_arguments()
            .find(|arg| arg.get_id() == "no_color")
            .and_then(|arg| arg.get_long())
            .map(|long| format!("--{long}"))
            .expect("the CLI defines a long --no-color flag");
        let no_color = asks_for_no_color(&args, &flag);
        Self::command()
            .try_get_matches_from(&args)
            .and_then(|matches| Self::from_arg_matches(&matches))
            .unwrap_or_else(|error| {
                // clap's own Auto follows anstream, whose reading of NO_COLOR
                // and CLICOLOR_FORCE differs from console's, so the choice is
                // the display's, for the stream clap writes to.
                let channel = if error.use_stderr() {
                    Channel::Stderr
                } else {
                    Channel::Stdout
                };
                let choice = if colors_on(!no_color, channel) {
                    ColorChoice::Always
                } else {
                    ColorChoice::Never
                };
                error.format(&mut Self::command().color(choice)).exit()
            })
    }
}

// clap writes help and usage errors before selfie reads its flags, so `flag`
// is looked for in the raw arguments. An argument after `--` is an operand.
fn asks_for_no_color(args: &[std::ffi::OsString], flag: &str) -> bool {
    args.iter()
        .skip(1)
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == flag)
}

/// Top-level commands available in the selfie CLI
#[derive(Subcommand, Debug, Clone)]
pub(crate) enum ClapCommands {
    /// Spec (definition) operations — create, edit, remove, validate, info
    ///
    /// Commands for managing package definition files (specs). These operate
    /// on the YAML files that describe packages, without running any commands.
    Spec(SpecCommands),

    /// Package (runtime) operations — install, check, installed-by, list, status
    ///
    /// Commands for installing, checking, listing, and querying runtime status
    /// of packages. These execute configured commands on the system.
    Package(PackageCommands),

    /// Dotfile operations — deploy, drift, list, track
    ///
    /// Commands for deploying config files to their target locations, inspecting
    /// drift, listing tracked files, and tracking new ones.
    Dotfiles(DotfilesCommands),

    /// Git sync operations — status, push, pull
    ///
    /// Generates per-package conventional commits automatically.
    Sync(SyncCommands),

    /// Configuration management operations
    ///
    /// Commands for validating and managing the selfie configuration file.
    /// These operations work with the application settings and validation.
    Config(ConfigCommands),

    /// Print a shell completion script
    ///
    /// Redirect the output to the file your shell loads completions from, for
    /// example `selfie completion fish > ~/.config/fish/completions/selfie.fish`.
    Completion {
        /// The shell to generate completions for
        #[clap(value_enum)]
        shell: clap_complete::Shell,
    },
}

/// Spec command group container
///
/// This structure holds the spec-related subcommands for managing
/// package definition files (YAML specs).
#[derive(Args, Debug, Clone)]
pub(crate) struct SpecCommands {
    /// The specific spec operation to perform
    #[clap(subcommand)]
    pub(crate) command: SpecSubcommands,
}

/// Spec (definition) management operations
///
/// These subcommands manage the YAML package definition files without
/// executing any system commands.
#[derive(Subcommand, Debug, Clone)]
pub(crate) enum SpecSubcommands {
    /// Create a new package definition file
    ///
    /// Creates a new package definition file with a basic template structure
    /// in the package directory. This provides a starting point for defining
    /// custom packages.
    ///
    /// Example: `selfie spec create my-tool`
    Create {
        /// Name of the new package to create
        ///
        /// This will be used as the filename for the package definition.
        /// The package name should be unique within the package directory.
        package_name: String,

        /// Enable interactive mode for package creation
        ///
        /// Asks for the package's details, such as its description, environment,
        /// install command and dependencies.
        #[arg(short, long)]
        interactive: bool,
    },

    /// Edit a package definition file
    ///
    /// Opens an existing package definition file for editing, or creates a new one
    /// if it doesn't exist. Uses the editor named by the EDITOR environment
    /// variable, and fails when that is not set.
    ///
    /// Example: `selfie spec edit my-tool`
    Edit {
        /// Name of the package to edit or create
        ///
        /// If the package exists, it will be opened for editing.
        /// If it doesn't exist, a new template will be created and opened.
        #[arg(add = ArgValueCompleter::new(complete_package_names))]
        package_name: String,
    },

    /// Remove a package definition file
    ///
    /// Permanently removes a package definition file from the package directory.
    /// This operation requires confirmation and will warn if the package is a
    /// dependency of other packages.
    ///
    /// Example: `selfie spec remove my-tool`
    Remove {
        /// Name of the package to remove
        ///
        /// The package definition file will be permanently deleted from the
        /// package directory. This operation cannot be undone.
        #[arg(add = ArgValueCompleter::new(complete_package_names))]
        package_name: String,

        /// Skip confirmation prompt (non-interactive mode)
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// Validate spec file(s)
    ///
    /// Validates a single spec, or every spec file with --all.
    /// Performs comprehensive validation including schema validation,
    /// environment configuration checks, and command syntax verification.
    ///
    /// Example: `selfie spec validate node`
    /// Example: `selfie spec validate --all`
    Validate {
        /// Name of the package to validate (required unless --all is used)
        #[arg(conflicts_with = "all", required_unless_present = "all", add = ArgValueCompleter::new(complete_package_names))]
        package_name: Option<String>,

        /// Validate every spec file, whatever environments it declares, in place
        /// of one named
        #[arg(long)]
        all: bool,
    },

    /// List specs without checking runtime status
    ///
    /// Displays spec names, descriptions, environments, and git status.
    /// No commands are executed — this is a fast file-only operation.
    ///
    /// Example: `selfie spec list`
    /// Example: `selfie spec list --all-environments`
    List {
        /// List specs for all environments, not only the current one
        #[arg(long)]
        all_environments: bool,
    },

    /// Search specs by keyword
    ///
    /// Searches package names and descriptions for a case-insensitive
    /// substring match. Results span all environments by default.
    ///
    /// Example: `selfie spec search node`
    /// Example: `selfie spec search "search tool"`
    Search {
        /// Search pattern (matches against name and description)
        pattern: String,
    },

    /// Show detailed information about a package definition
    ///
    /// Displays what the package's spec says: its description, homepage,
    /// environments and dotfiles, and the spec's git status. Runs no commands, so
    /// it does not say whether the package is installed; `selfie package status`
    /// does.
    ///
    /// Example: `selfie spec info node`
    Info {
        /// Name of the package to get information about
        ///
        /// Must correspond to a package definition file in the package directory.
        #[arg(add = ArgValueCompleter::new(complete_package_names))]
        package_name: String,
    },
}

/// Package command group container
///
/// This structure holds the package-related subcommands for runtime
/// package operations that execute system commands.
#[derive(Args, Debug, Clone)]
pub(crate) struct PackageCommands {
    /// The specific package operation to perform
    #[clap(subcommand)]
    pub(crate) command: PackageSubcommands,
}

/// Package (runtime) management operations
///
/// These subcommands execute configured commands on the system to install or
/// check packages, report what installed them, list them, or query their status.
#[derive(Subcommand, Debug, Clone)]
pub(crate) enum PackageSubcommands {
    /// Install a package using its configured installation method
    ///
    /// Executes the package's installation command for the current environment.
    /// If the package's check command says it is already installed, the install
    /// command is not run.
    ///
    /// With --all, installs every package in the current environment whose
    /// check command says it is not installed, and goes on past a failure.
    ///
    /// Example: `selfie package install node`
    /// With --deploy-dotfiles, goes on to deploy the dotfiles of every package
    /// that ends the run installed.
    ///
    /// Example: `selfie package install --all --dry-run`
    /// Example: `selfie package install node --deploy-dotfiles`
    Install {
        /// Name of the package to install (required unless --all is used)
        ///
        /// Must correspond to a package definition file in the package directory.
        /// The package name should match the filename (without extension).
        #[arg(conflicts_with = "all", required_unless_present = "all", add = ArgValueCompleter::new(complete_package_names))]
        package_name: Option<String>,

        /// Install every package that is not installed, in place of one named
        ///
        /// A package with no check command is left out, since selfie cannot
        /// tell whether it is installed. Each package is tried once, so one
        /// that needs a failed package is not tried. A recommended package is
        /// installed only when it is itself not installed.
        #[arg(long)]
        all: bool,

        /// Show what --all would install, and install nothing
        ///
        /// Runs the check commands, and no install command.
        // `requires` alone lets a name through: clap drops a requirement on an
        // argument that conflicts with one given, and the package installs.
        #[arg(long, requires = "all", conflicts_with = "package_name")]
        dry_run: bool,

        /// Skip installing recommended (soft) dependencies
        ///
        /// By default, selfie installs a package's recommended dependencies after
        /// the main install succeeds. Use this flag to skip them. --all never
        /// follows recommendations, so the two cannot be combined.
        #[arg(long, conflicts_with = "all")]
        no_recommends: bool,

        /// Also deploy the dotfiles of every package that ends the run installed
        ///
        /// That is each package this run installed or found already installed:
        /// the one named, its dependencies and its recommended packages, or with
        /// --all every package its check says is installed. When an install
        /// fails, the packages that did install still get their files, and the
        /// others that have dotfiles here are named.
        ///
        /// Each target is handled as `selfie dotfiles deploy` handles it without
        /// --yes: one with content selfie did not write, or edited since, is
        /// asked about, and is left as it is when there is no terminal to ask
        /// on. With --dry-run, shows what would be deployed too. Refused under
        /// sudo before anything installs.
        #[arg(long)]
        deploy_dotfiles: bool,
    },

    /// Check if a package is already installed
    ///
    /// Runs the package's configured check command to determine if it's
    /// already installed in the current environment. This is useful for
    /// verification and before attempting installation.
    ///
    /// Example: `selfie package check node`
    Check {
        /// Name of the package to check for installation
        ///
        /// Must correspond to a package definition file in the package directory.
        #[arg(add = ArgValueCompleter::new(complete_package_names))]
        package_name: String,
    },

    /// Report where a package was installed from and flag conflicting installers
    ///
    /// Runs the package's configured installed-by command to detect how it's installed
    /// and whether there are conflicting installations via multiple package managers.
    ///
    /// Example: `selfie package installed-by prettier`
    /// Example: `selfie package installed-by --all`
    InstalledBy {
        /// Name of the package to check (required unless --all is used)
        #[arg(conflicts_with = "all", required_unless_present = "all", add = ArgValueCompleter::new(complete_package_names))]
        package_name: Option<String>,

        /// Check every package for the current environment, in place of one
        /// named
        #[arg(long)]
        all: bool,
    },

    /// List packages relevant to the current environment
    ///
    /// By default, displays only packages that support the current environment,
    /// showing name and installation status. Use --all-environments to see the
    /// packages for all environments.
    ///
    /// Example: `selfie package list`
    /// Example: `selfie package list --not-installed`
    /// Example: `selfie package list --all-environments`
    List {
        /// List packages for all environments, not only the current one
        ///
        /// Adds a column naming the environments each package supports.
        #[arg(long)]
        all_environments: bool,

        /// List only the packages that are not installed
        ///
        /// Also lists each package selfie could not answer for, such as one whose
        /// check timed out. A package with no check command is left out, and the
        /// summary counts it.
        #[arg(long, conflicts_with = "all_environments")]
        not_installed: bool,

        /// List only the packages with conflicting installers
        ///
        /// A package conflicts when a program it installs has copies from two
        /// installers, or came from an installer its install command does not
        /// name. Also lists each package whose installer selfie could not look
        /// up.
        #[arg(long, conflicts_with_all = ["all_environments", "not_installed"])]
        conflicts: bool,
    },

    /// Show runtime status for a package in the current environment
    ///
    /// Checks whether a package is installed and displays its environment
    /// configuration and installation status.
    ///
    /// Example: `selfie package status node`
    Status {
        /// Name of the package to check status for
        ///
        /// Must correspond to a package definition file in the package directory.
        #[arg(add = ArgValueCompleter::new(complete_package_names))]
        package_name: String,
    },
}

/// Dotfiles command group container
///
/// This structure holds the dotfile-related subcommands for inspecting
/// and managing dotfiles tracked by selfie packages.
#[derive(Args, Debug, Clone)]
pub(crate) struct DotfilesCommands {
    /// The specific dotfiles operation to perform
    #[clap(subcommand)]
    pub(crate) command: DotfilesSubcommands,
}

/// Dotfile management operations
///
/// These subcommands inspect and manage dotfiles defined in package YAML
/// files and the standalone dotfiles directory.
#[derive(Subcommand, Debug, Clone)]
pub(crate) enum DotfilesSubcommands {
    /// Deploy config files from packages to target locations
    ///
    /// Detects conflicts and drift for each file before writing it.
    ///
    /// Example: `selfie dotfiles deploy`
    Deploy(DeployArgs),

    /// Check for drift between deployed dotfiles and repo sources
    ///
    /// Compares deployed dotfiles against their source files and the last-known
    /// checksums to detect changes. Reports which files have drifted and how
    /// (repo changed, target changed, or both). A secret-bearing entry (a
    /// `command`, or a `source` with `vars`) is reported separately as
    /// unverified rather than compared, since checking it would run its
    /// resolving command.
    ///
    /// With a name, checks the dotfiles of that one package or standalone spec.
    ///
    /// Example: `selfie dotfiles drift`
    ///
    /// Example: `selfie dotfiles drift neovim`
    Drift {
        /// Package or standalone dotfile spec to check (checks all if omitted)
        #[arg(add = ArgValueCompleter::new(complete_dotfile_spec_names))]
        name: Option<String>,
    },

    /// List all dotfiles defined across packages
    ///
    /// Shows all dotfile mappings (source → target) from both the packages
    /// directory and the standalone dotfiles directory. A secret-bearing
    /// entry's content is never resolved here: only its var names or command
    /// string are shown, never a value. An entry with a `mode` shows it.
    ///
    /// With a name, lists the dotfiles of that one package or standalone spec.
    ///
    /// Example: `selfie dotfiles list`
    ///
    /// Example: `selfie dotfiles list neovim`
    List {
        /// Package or standalone dotfile spec to list (lists all if omitted)
        #[arg(add = ArgValueCompleter::new(complete_dotfile_spec_names))]
        name: Option<String>,
    },

    /// Start tracking a config file
    ///
    /// Copies the file next to the specs, adds a dotfiles entry for it, and
    /// records initial deploy state. The file remains at its original location.
    ///
    /// --package adds the entry to an existing package, and --name creates a
    /// standalone dotfile spec for it. With neither, asks which to do, which
    /// needs a terminal.
    ///
    /// Example: `selfie dotfiles track ~/.config/starship.toml --name starship`
    Track {
        /// Path to the file to track (the deploy target)
        file: String,

        /// Add the file to this existing package
        #[arg(
            long,
            value_name = "NAME",
            conflicts_with = "name",
            add = ArgValueCompleter::new(complete_package_names)
        )]
        package: Option<String>,

        /// Create a standalone dotfile spec with this name
        #[arg(long)]
        name: Option<String>,

        #[command(flatten)]
        mode: TrackModeArgs,
    },
}

/// The `mode` a tracked file's entry gets, in place of the one selfie detects.
#[derive(Args, Debug, Clone)]
pub(crate) struct TrackModeArgs {
    /// Give the entry this mode, such as 0600, whatever the file's is
    ///
    /// Without this or --no-mode, the entry gets the file's own mode when only you
    /// can access the file, or when your umask would give a new file another mode.
    #[arg(long, value_name = "OCTAL", conflicts_with = "no_mode")]
    mode: Option<FileMode>,

    /// Give the entry no mode, whatever the file's is
    ///
    /// An entry without a mode is private only while just you can access the file.
    /// To have conflicts show the content of such a file, use --mode 0644.
    #[arg(long)]
    no_mode: bool,
}

impl From<&TrackModeArgs> for TrackMode {
    fn from(args: &TrackModeArgs) -> Self {
        match args.mode {
            Some(mode) => Self::Set(mode),
            None if args.no_mode => Self::Omit,
            None => Self::Detect,
        }
    }
}

/// Sync command group container
#[derive(Args, Debug, Clone)]
pub(crate) struct SyncCommands {
    /// The specific sync operation to perform
    #[clap(subcommand)]
    pub(crate) command: SyncSubcommands,
}

/// Sync management operations
///
/// These subcommands sync package specs and dotfiles via git.
#[derive(Subcommand, Debug, Clone)]
pub(crate) enum SyncSubcommands {
    /// Show git repository status and dotfile drift summary
    ///
    /// Displays uncommitted changes, remote tracking state, and
    /// whether any deployed dotfiles have drifted from their sources.
    ///
    /// Example: `selfie sync status`
    Status,

    /// Commit and push changes to the remote
    ///
    /// Groups changed files by package and generates conventional commit
    /// messages automatically. Prompts to confirm each message before
    /// committing. Use `--yes` to accept all generated messages.
    ///
    /// Example: `selfie sync push`
    /// Example: `selfie sync push --batch --message "update all specs"`
    /// Example: `selfie sync push --batch --message "nightly" --yes --push-waiting`
    Push {
        /// Create a single commit for all packages instead of one for each
        #[arg(long)]
        batch: bool,

        /// Override commit message (only valid with --batch)
        #[arg(long, short, requires = "batch")]
        message: Option<String>,

        /// Accept all generated messages without prompting
        #[arg(long, short)]
        yes: bool,

        /// Also commit changed files that no package owns
        ///
        /// They go in a housekeeping commit, or with `--batch` in its one commit.
        /// Without this flag they are left out, and a warning says so.
        #[arg(long)]
        include_ungrouped: bool,

        /// Push commits already waiting even if --message goes unused
        ///
        /// Without this, `--message` with nothing to commit is refused while
        /// earlier commits wait to be pushed, as they do after a push that
        /// failed. With it, those commits are pushed and a warning says the
        /// message was not used. Use it for a scheduled push.
        #[arg(long)]
        push_waiting: bool,
    },

    /// Fetch and fast-forward merge from the remote
    ///
    /// Refuses if any changes are staged. Unstaged changes are allowed, and git
    /// refuses the merge if it would overwrite one. After pulling, shows which
    /// packages were updated, added, or removed.
    ///
    /// Example: `selfie sync pull`
    Pull,
}

/// Configuration command group container
///
/// This structure holds the configuration-related subcommands. It serves as
/// an organizational container for all configuration management operations.
#[derive(Args, Debug, Clone)]
pub(crate) struct ConfigCommands {
    /// The specific configuration operation to perform
    #[clap(subcommand)]
    pub(crate) command: ConfigSubcommands,
}

/// Configuration management operations
///
/// These subcommands provide functionality for managing and validating
/// the selfie application configuration.
#[derive(Subcommand, Debug, Clone)]
pub(crate) enum ConfigSubcommands {
    /// Validate the selfie configuration file
    ///
    /// Performs comprehensive validation of the configuration file including
    /// schema validation, path verification, and environment setting checks.
    /// This helps ensure the configuration is valid before using it for
    /// package operations.
    ///
    /// Example: `selfie config validate`
    Validate,
}

/// Arguments for the deploy command
///
/// Controls how config file deployment behaves, including dry-run mode
/// for previewing changes and auto-accept for non-interactive use.
#[derive(Args, Debug, Clone)]
pub(crate) struct DeployArgs {
    /// Specific package name (deploys all if omitted)
    #[arg(add = ArgValueCompleter::new(complete_dotfile_spec_names))]
    pub(crate) name: Option<String>,

    /// Show what would change without writing. Does not resolve secret-bearing
    /// entries, so it cannot say whether one would change.
    #[arg(long)]
    pub(crate) dry_run: bool,

    /// Auto-accept overwrite for conflicts (non-interactive mode). Does not
    /// apply to private entries, which are secret-bearing ones, those whose
    /// `mode` is owner-only, and those with no `mode` whose target or repository
    /// file only you can access: their conflicts are still asked about, and skipped when no
    /// terminal is attached.
    #[arg(long, short)]
    pub(crate) yes: bool,

    /// Show the conflict diffs of private entries
    ///
    /// An entry whose `mode` is owner-only, "0600" for example, or that has no
    /// `mode` while only you can access its target or its repository file, may hold a credential, so its
    /// conflict shows how many lines each side has instead. The diff then stays in
    /// your terminal's scrollback, and in the log of a run that is captured. Has no
    /// effect on secret-bearing entries, whose values are shown only on request at
    /// the prompt.
    #[arg(long)]
    pub(crate) show_private_diffs: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    // `--no-color` turns clap's colors off wherever it sits among the
    // arguments, and not as an operand after `--` or as the program's name.
    #[test]
    fn no_color_in_the_arguments_turns_clap_colors_off() {
        let asks = |args: &[&str]| {
            let args: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
            asks_for_no_color(&args, "--no-color")
        };

        assert!(!asks(&["selfie", "package", "--help"]));
        assert!(asks(&["selfie", "--no-color", "package", "--help"]));
        assert!(asks(&["selfie", "package", "bogus", "--no-color"]));
        assert!(!asks(&["selfie", "package", "--", "--no-color"]));
        assert!(!asks(&["--no-color", "package"]));
    }
}
