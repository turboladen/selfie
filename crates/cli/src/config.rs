//! CLI configuration types and loading logic
//!
//! This module defines CLI-specific configuration that wraps the library's
//! `SelfieConfig` with presentation settings like verbosity and color output.
//!
//! # Configuration Precedence
//!
//! The configuration system follows a standard precedence order:
//! 1. Command-line arguments (highest priority)
//! 2. Configuration file settings
//! 3. Default values (lowest priority)

use crate::terminal_text::{DisplayPath, Literal, Name, Shown, lit, shown};
use std::{collections::HashMap, path::PathBuf};

use selfie::{
    config::{
        ConfigFile, ConfigResolveError, DirectorySetting, IgnoredKey, LoadedConfig,
        NotAbsoluteDirectory, Overrides, RequiredSetting, SelfieConfig,
    },
    fs::FileSystem,
    parts::GlobalOptions,
};
use serde::{Deserialize, de::IgnoredAny};

use crate::{cli::ClapCli, display_manager::DisplayManager};

/// CLI-specific settings from the `cli:` section of the config file.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CliSection {
    #[serde(default)]
    pub(crate) verbose: bool,

    #[serde(default = "default_use_colors")]
    pub(crate) use_colors: bool,
}

fn default_use_colors() -> bool {
    true
}

impl Default for CliSection {
    fn default() -> Self {
        Self {
            verbose: false,
            use_colors: true,
        }
    }
}

/// Something in the configuration file selfie read and did not use.
///
/// Rendered once, before the command runs. Carries both halves so the CLI
/// renders library diagnostics and its own the same way.
#[derive(Debug)]
pub(crate) struct ConfigNotice {
    message: Shown,
    suggestion: Shown,
}

impl ConfigNotice {
    fn from_ignored_key(ignored: &IgnoredKey) -> Self {
        Self {
            message: crate::received::composed(&ignored.message()),
            suggestion: crate::received::message(ignored.suggestion()).into(),
        }
    }

    /// A key inside `cli:` that the CLI does not read.
    ///
    /// Its own wording rather than the library's: the library cannot know what
    /// this section accepts, and each frontend reports only its own keys.
    fn unknown_cli_key(key: &str) -> Self {
        Self {
            message: shown!(
                "`cli.{}` is not a recognized CLI setting. Selfie ignored it.",
                Name::new(key)
            ),
            suggestion: shown!(
                "Remove `{}` from the `cli:` section, or check it against the configuration guide.",
                Name::new(key)
            ),
        }
    }

    /// A `cli:` section that is present but cannot be read, for `fault`.
    ///
    /// Not fatal: the library loaded the file, so the run is usable with default
    /// CLI settings.
    fn unreadable_cli_section(
        error: &impl crate::sentence::Sentence,
        fault: &CliSectionFault,
    ) -> Self {
        let suggestion = match fault {
            CliSectionFault::NotAMapping => lit!(
                "Make `cli:` a mapping, for example `cli:` followed by an indented `verbose: true`."
            )
            .into(),
            CliSectionFault::Mistyped(first, rest) => {
                let names = rest.iter().fold(shown!("`{}`", first), |names, name| {
                    shown!("{} and `{}`", names, name)
                });
                shown!("Set {} to `true` or `false`.", names)
            }
            CliSectionFault::Other => {
                lit!("Check the `cli:` section against the configuration guide.").into()
            }
        };
        Self {
            message: shown!(
                "The `cli:` section could not be read ({}). Selfie used the default CLI settings.",
                crate::received::sentence(error)
            ),
            suggestion,
        }
    }
}

/// The `cli:` section, plus anything in the file the CLI did not use.
#[derive(Debug, Default)]
pub(crate) struct CliSectionLoad {
    pub(crate) section: CliSection,
    pub(crate) notices: Vec<ConfigNotice>,
}

/// Render the library's ignored keys as notices this crate can print.
pub(crate) fn library_config_notices(ignored: &[IgnoredKey]) -> Vec<ConfigNotice> {
    ignored.iter().map(ConfigNotice::from_ignored_key).collect()
}

/// Print every notice once, before the command runs.
// One warning, so the notice and its remedy print as one line, on stderr.
pub(crate) fn report_config_notices(notices: &[ConfigNotice], display: &DisplayManager) {
    for notice in notices {
        display.print_warning(shown!("{} {}", notice.message, notice.suggestion));
    }
}

/// Print every notice as part of `config validate`'s answer (stdout), where the
/// notices are what the command was asked to find.
pub(crate) fn print_config_notices(notices: &[ConfigNotice], display: &DisplayManager) {
    for notice in notices {
        display.print_result(
            selfie::package::event::Outcome::Found,
            shown!("{} {}", notice.message, notice.suggestion),
        );
    }
}

/// The `cli:` section, parsed from the text the library already read.
///
/// Returns the defaults and a notice when the section is present but cannot be
/// read.
pub(crate) fn cli_section(loaded: &LoadedConfig) -> CliSectionLoad {
    match loaded.cli_section::<CliSection>() {
        Ok(Some(section)) => CliSectionLoad {
            notices: section
                .ignored_keys()
                .iter()
                .map(|ignored| ConfigNotice::unknown_cli_key(ignored.key()))
                .collect(),
            section: section.value(),
        },
        Ok(None) => CliSectionLoad::default(),
        Err(error) => CliSectionLoad {
            section: CliSection::default(),
            notices: vec![ConfigNotice::unreadable_cli_section(
                &error,
                &cli_section_fault(loaded),
            )],
        },
    }
}

/// Why a `cli:` section cannot be read.
enum CliSectionFault {
    /// The section is a list or a single value.
    NotAMapping,
    /// These settings are not `true` or `false`.
    Mistyped(Literal, Vec<Literal>),
    /// The section is a mapping with something else wrong, such as a key that is
    /// not text.
    Other,
}

/// Why the `cli:` section of `loaded`, which could not be read, cannot be.
fn cli_section_fault(loaded: &LoadedConfig) -> CliSectionFault {
    // The parse failure gives a location and a type but no key, and stops at the
    // first bad value. Each setting is therefore read on its own, by the same
    // reader, so this cannot blame a value the section's own read accepts.
    #[derive(Deserialize)]
    struct Verbose {
        #[serde(default, rename = "verbose")]
        _value: bool,
    }
    #[derive(Deserialize)]
    struct UseColors {
        #[serde(default, rename = "use_colors")]
        _value: bool,
    }

    // Asked as what the section is, because a mapping whose key is not text
    // does not read as a mapping of anything.
    if loaded.cli_section::<Vec<IgnoredAny>>().is_ok() || loaded.cli_section::<String>().is_ok() {
        return CliSectionFault::NotAMapping;
    }
    // Such a key stops every read below, whatever the settings hold.
    if loaded.cli_section::<HashMap<String, IgnoredAny>>().is_err() {
        return CliSectionFault::Other;
    }

    // Names every field, so a setting added to the section does not compile
    // until it is named here, and is an unused variable until it is listed.
    let CliSection {
        verbose,
        use_colors,
    } = CliSection::default();
    let mut found = [
        mistyped::<Verbose>(loaded, lit!("verbose"), verbose),
        mistyped::<UseColors>(loaded, lit!("use_colors"), use_colors),
    ]
    .into_iter()
    .flatten();
    match found.next() {
        Some(first) => CliSectionFault::Mistyped(first, found.collect()),
        None => CliSectionFault::Other,
    }
}

// `setting`, when the `cli:` section does not read as `Only`, which holds that
// setting alone. `_default` is there for its type: the advice for a mistyped
// setting is `true` or `false`, which fits only a `bool`.
fn mistyped<Only: serde::de::DeserializeOwned>(
    loaded: &LoadedConfig,
    setting: Literal,
    _default: bool,
) -> Option<Literal> {
    loaded.cli_section::<Only>().is_err().then_some(setting)
}

/// Complete CLI configuration: library config + CLI-specific settings.
///
/// All CLI command handlers should accept `&CliConfig`. It delegates
/// core getters to `SelfieConfig` so callers don't need to reach through.
#[derive(Debug, Clone)]
pub(crate) struct CliConfig {
    selfie: SelfieConfig,
    cli: CliSection,
    /// Whether `--allow-sudo` was passed.
    ///
    /// Sits here rather than in [`CliSection`], which is what gets deserialized
    /// from the config file. A `cli: { allow_sudo: true }` would permanently
    /// disable a guard whose whole value is that it fires on the run someone did
    /// not think through; keeping the field out of that struct makes writing one
    /// impossible rather than merely discouraged.
    allow_sudo: bool,
    /// The one notice every runner in the process shares, so a replaced
    /// `SHELL` is warned about once per run.
    shell_fallback_notice: Option<selfie::commands::FallbackNotice>,
}

impl CliConfig {
    /// Create a new `CliConfig` from its components.
    pub(crate) fn new(selfie: SelfieConfig, cli: CliSection) -> Self {
        Self {
            selfie,
            cli,
            allow_sudo: false,
            shell_fallback_notice: None,
        }
    }

    /// Get the underlying library config for passing to service calls.
    pub(crate) fn selfie_config(&self) -> &SelfieConfig {
        &self.selfie
    }

    // --- CLI-specific getters ---

    pub(crate) fn verbose(&self) -> bool {
        self.cli.verbose
    }

    pub(crate) fn use_colors(&self) -> bool {
        self.cli.use_colors
    }

    pub(crate) fn allow_sudo(&self) -> bool {
        self.allow_sudo
    }

    /// Returns this config with `notice`, which is told when selfie replaces
    /// `SHELL`.
    pub(crate) fn with_shell_fallback_notice(
        mut self,
        notice: selfie::commands::FallbackNotice,
    ) -> Self {
        self.shell_fallback_notice = Some(notice);
        self
    }

    pub(crate) fn shell_fallback_notice(&self) -> Option<&selfie::commands::FallbackNotice> {
        self.shell_fallback_notice.as_ref()
    }

    // --- Delegated core getters ---

    pub(crate) fn environment(&self) -> &str {
        self.selfie.environment()
    }

    pub(crate) fn package_directory(&self) -> &PathBuf {
        self.selfie.package_directory()
    }

    pub(crate) fn command_timeout(&self) -> std::time::Duration {
        self.selfie.command_timeout()
    }
}

#[cfg(test)]
impl CliConfig {
    /// Wrap a `SelfieConfig` with default CLI settings (colors disabled) for testing.
    pub(crate) fn wrap_for_test(selfie: SelfieConfig) -> Self {
        Self::new(
            selfie,
            CliSection {
                verbose: false,
                use_colors: false,
            },
        )
    }
}

/// Where the settings a run lacked were looked for.
#[derive(Debug)]
pub(crate) enum SettingsSource {
    /// No configuration file was found in `searched`, so only the flags were read.
    NoFile { searched: PathBuf },
    /// The file at `path` was read, and the flags on top of it.
    File { path: PathBuf },
}

/// The error returned when neither the configuration file nor the command-line
/// flags supplied every required setting.
///
/// `environment` and `package_directory` have no default and no fallback, so a
/// run that supplies neither has nothing to work from.
#[derive(Debug)]
pub(crate) struct MissingRequiredSettings {
    source: SettingsSource,
    missing: Vec<RequiredSetting>,
}

fn flag(setting: RequiredSetting) -> &'static str {
    match setting {
        RequiredSetting::Environment => "--environment",
        RequiredSetting::PackageDirectory => "--package-directory",
    }
}

impl std::fmt::Display for MissingRequiredSettings {
    // Names **every** missing setting, not the first one. Reporting them one per
    // run turns a fresh-machine bootstrap into a guessing game.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.source {
            SettingsSource::NoFile { searched } => write!(
                f,
                "No configuration file found in {}, and not every required setting was supplied on the command line.\nMissing: {}\nSupply the missing flags, or create {}/config.yaml with `environment:` and `package_directory:`.",
                DisplayPath::of(searched),
                self.missing
                    .iter()
                    .map(|setting| flag(*setting))
                    .collect::<Vec<_>>()
                    .join(", "),
                DisplayPath::of(searched),
            ),
            SettingsSource::File { path } => write!(
                f,
                "The configuration file {} does not set every required setting, and the command line did not supply the rest.\nMissing: {}\nAdd them to the file, or pass the flags.",
                DisplayPath::of(path),
                self.missing
                    .iter()
                    .map(|setting| format!("`{}:` ({})", setting.key(), flag(*setting)))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        }
    }
}

impl std::error::Error for MissingRequiredSettings {}

/// A directory setting the library refused as not absolute, with where its
/// value came from: a flag, or the configuration file.
#[derive(Debug)]
pub(crate) struct NotAbsoluteSetting {
    origin: SettingOrigin,
    error: NotAbsoluteDirectory,
}

#[derive(Debug)]
enum SettingOrigin {
    Flag,
    File(PathBuf),
}

impl NotAbsoluteSetting {
    /// The refusal as the terminal shows it, each path escaped as a path.
    pub(crate) fn shown(&self) -> Shown {
        let refusal = crate::received::composed(&self.error);
        let flag = match self.error.setting() {
            DirectorySetting::PackageDirectory => lit!("--package-directory"),
            DirectorySetting::DotfilesDirectory => lit!("--dotfiles-directory"),
            DirectorySetting::StateDirectory => lit!("--state-directory"),
        };
        match &self.origin {
            SettingOrigin::Flag => shown!("The {} flag cannot be used: {}", flag, refusal),
            SettingOrigin::File(path) => shown!(
                "The configuration file {} cannot be used: {}",
                DisplayPath::of(path),
                refusal
            ),
        }
    }
}

impl std::fmt::Display for NotAbsoluteSetting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.shown().fmt(f)
    }
}

impl std::error::Error for NotAbsoluteSetting {}

// A blank value is dropped first, by the library's own rule: it counts as not
// given, as it does in the file, and `std::path::absolute` would turn one into
// `./ `. A value starting with `~` is left for the library to expand, so
// `~user/x` stays as written, exactly as the same value in the file does,
// instead of becoming `./~user/x`.
fn flag_path(path: Option<&PathBuf>) -> Option<PathBuf> {
    let path = path.filter(|path| !selfie::config::is_blank(path.as_os_str()))?;
    let names_home = path.as_os_str().as_encoded_bytes().first() == Some(&b'~');
    if path.is_absolute() || names_home {
        return Some(path.clone());
    }
    Some(std::path::absolute(path).unwrap_or_else(|_| path.clone()))
}

impl ClapCli {
    /// The settings given on the command line, which take precedence over the
    /// configuration file's.
    ///
    /// A relative path is taken from the working directory, as a path argument
    /// to any command is.
    pub(crate) fn overrides(&self) -> Overrides {
        Overrides {
            environment: self.environment.clone(),
            package_directory: flag_path(self.package_directory.as_ref()),
            dotfiles_directory: flag_path(self.dotfiles_directory.as_ref()),
            state_directory: flag_path(self.state_directory.as_ref()),
        }
    }

    /// The options of this command line that a suggested command repeats, each
    /// value as it was typed.
    fn global_options(&self) -> GlobalOptions {
        // Not `overrides`, which makes a relative path absolute: a command reads
        // back as the user's own. Of the flags left out, `--verbose` and
        // `--no-color` change only what is printed, and `--allow-sudo` accepts a
        // risk for one run, so no advice may offer it.
        GlobalOptions::repeating(&Overrides {
            environment: self.environment.clone(),
            package_directory: self.package_directory.clone(),
            dotfiles_directory: self.dotfiles_directory.clone(),
            state_directory: self.state_directory.clone(),
        })
        .expect("a command-line argument holds no NUL")
    }

    /// Resolve the configuration `file` read from `source` under this command
    /// line's flags.
    ///
    /// # Errors
    ///
    /// [`MissingRequiredSettings`] naming every required setting neither
    /// supplied, or else [`NotAbsoluteSetting`] for a package directory, a
    /// dotfiles directory that is set, or a `--state-directory`, that is not an
    /// absolute path.
    pub(crate) fn resolve_config(
        &self,
        fs: &impl FileSystem,
        file: &ConfigFile,
        source: SettingsSource,
    ) -> anyhow::Result<SelfieConfig> {
        let overrides = self.overrides();
        let resolved = file.resolve(fs, &overrides).map_err(|error| match error {
            ConfigResolveError::Missing(missing) => MissingRequiredSettings {
                source,
                missing: missing.missing().to_vec(),
            }
            .into(),
            ConfigResolveError::NotAbsolute(error) => {
                let given = match error.setting() {
                    DirectorySetting::PackageDirectory => &overrides.package_directory,
                    DirectorySetting::DotfilesDirectory => &overrides.dotfiles_directory,
                    DirectorySetting::StateDirectory => &overrides.state_directory,
                };
                // Without a file, every directory came from a flag.
                let origin = match source {
                    SettingsSource::File { path } if given.is_none() => SettingOrigin::File(path),
                    _ => SettingOrigin::Flag,
                };
                NotAbsoluteSetting { origin, error }.into()
            }
        });
        resolved.map(|config: SelfieConfig| config.with_global_options(self.global_options()))
    }

    /// Apply the CLI's own flags to build a `CliConfig`.
    pub(crate) fn build_cli_config(
        &self,
        selfie_config: SelfieConfig,
        mut cli_section: CliSection,
    ) -> CliConfig {
        if self.verbose {
            cli_section.verbose = true;
        }
        if self.no_color {
            cli_section.use_colors = false;
        }

        let mut config = CliConfig::new(selfie_config, cli_section);
        config.allow_sudo = self.allow_sudo;
        config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use selfie::config::SelfieConfigBuilder;

    struct FakeArgs {
        environment: Option<&'static str>,
        package_directory: Option<&'static str>,
        dotfiles_directory: Option<&'static str>,
        state_directory: Option<&'static str>,
        verbose: bool,
        no_color: bool,
    }

    impl FakeArgs {
        fn into_cli(self) -> ClapCli {
            let mut args = vec!["selfie"];
            if let Some(env) = self.environment {
                args.push("--environment");
                args.push(env);
            }
            if let Some(dir) = self.package_directory {
                args.push("--package-directory");
                args.push(dir);
            }
            if let Some(dir) = self.dotfiles_directory {
                args.push("--dotfiles-directory");
                args.push(dir);
            }
            if let Some(dir) = self.state_directory {
                args.push("--state-directory");
                args.push(dir);
            }
            if self.verbose {
                args.push("--verbose");
            }
            if self.no_color {
                args.push("--no-color");
            }
            args.push("config");
            args.push("validate");
            ClapCli::parse_from(args)
        }
    }

    // The file `default_selfie_config` would have been read from.
    const FILE: &str = "environment: original-env\npackage_directory: /original/path\n";

    // `args` resolved over the file `yaml`, then given the CLI's own flags. The
    // paths name nothing on disk, so they are kept as written.
    fn resolved_with(args: &ClapCli, yaml: &str) -> CliConfig {
        let file: ConfigFile = selfie::yaml::parse(yaml).unwrap();
        let selfie = args
            .resolve_config(
                &selfie::fs::RealFileSystem,
                &file,
                SettingsSource::File {
                    path: PathBuf::from("/config.yaml"),
                },
            )
            .unwrap();
        args.build_cli_config(selfie, CliSection::default())
    }

    fn default_selfie_config() -> SelfieConfig {
        SelfieConfigBuilder::default()
            .environment("original-env")
            .package_directory("/original/path")
            .build()
    }

    #[test]
    fn test_cli_config_delegates_core_getters() {
        let config = CliConfig::new(default_selfie_config(), CliSection::default());
        assert_eq!(config.environment(), "original-env");
        assert_eq!(config.package_directory(), &PathBuf::from("/original/path"));
        assert!(!config.verbose());
        assert!(config.use_colors());
    }

    #[test]
    fn test_resolve_config_environment_override() {
        let args = FakeArgs {
            environment: Some("cli-env"),
            package_directory: None,
            dotfiles_directory: None,
            state_directory: None,
            verbose: false,
            no_color: false,
        }
        .into_cli();

        let config = resolved_with(&args, FILE);
        assert_eq!(config.environment(), "cli-env");
        assert_eq!(config.package_directory(), &PathBuf::from("/original/path"));
        assert!(!config.verbose());
        assert!(config.use_colors());
    }

    #[test]
    fn test_resolve_config_package_dir_override() {
        let args = FakeArgs {
            environment: None,
            package_directory: Some("/cli/path"),
            dotfiles_directory: None,
            state_directory: None,
            verbose: false,
            no_color: false,
        }
        .into_cli();

        let config = resolved_with(&args, FILE);
        assert_eq!(config.environment(), "original-env");
        assert_eq!(config.package_directory(), &PathBuf::from("/cli/path"));
    }

    #[test]
    fn test_build_cli_config_ui_settings() {
        let args = FakeArgs {
            environment: None,
            package_directory: None,
            dotfiles_directory: None,
            state_directory: None,
            verbose: true,
            no_color: true,
        }
        .into_cli();

        let config = args.build_cli_config(default_selfie_config(), CliSection::default());
        assert!(config.verbose());
        assert!(!config.use_colors());
    }

    #[test]
    fn test_resolve_config_multiple_overrides() {
        let args = FakeArgs {
            environment: Some("cli-env"),
            package_directory: Some("/cli/path"),
            dotfiles_directory: None,
            state_directory: None,
            verbose: true,
            no_color: true,
        }
        .into_cli();

        let config = resolved_with(&args, FILE);
        assert_eq!(config.environment(), "cli-env");
        assert_eq!(config.package_directory(), &PathBuf::from("/cli/path"));
        assert!(config.verbose());
        assert!(!config.use_colors());
    }

    #[test]
    fn test_resolve_config_no_overrides() {
        let args = FakeArgs {
            environment: None,
            package_directory: None,
            dotfiles_directory: None,
            state_directory: None,
            verbose: false,
            no_color: false,
        }
        .into_cli();

        let config = resolved_with(&args, FILE);
        assert_eq!(config.environment(), "original-env");
        assert_eq!(config.package_directory(), &PathBuf::from("/original/path"));
        assert!(!config.verbose());
        assert!(config.use_colors());
    }

    #[test]
    fn test_resolve_config_preserves_execution_settings() {
        let args = FakeArgs {
            environment: Some("cli-env"),
            package_directory: None,
            dotfiles_directory: None,
            state_directory: None,
            verbose: true,
            no_color: false,
        }
        .into_cli();

        let config = resolved_with(
            &args,
            &format!("{FILE}command_timeout: 120\nstop_on_error: false\nmax_concurrency: 8\n"),
        );
        assert_eq!(config.command_timeout().as_secs(), 120);
        assert!(!config.selfie_config().stop_on_error());
        assert_eq!(config.selfie_config().max_concurrency().get(), 8);
    }

    #[test]
    fn test_cli_section_deserialization() {
        let yaml = "verbose: true\nuse_colors: false\n";
        let cli: CliSection = selfie::yaml::parse(yaml).unwrap();
        assert!(cli.verbose);
        assert!(!cli.use_colors);
    }

    #[test]
    fn test_cli_section_deserialization_defaults() {
        // An empty section: every field takes its own default, and `use_colors`
        // stays true rather than falling to `bool::default()`.
        let cli: CliSection = selfie::yaml::parse("{}").unwrap();
        assert!(!cli.verbose);
        assert!(cli.use_colors);
    }

    // Parsed directly rather than through `FakeArgs`: the flag is global, so the
    // subcommand it precedes is irrelevant, and this keeps the fixture from
    // growing a field every unrelated test would have to set.
    #[test]
    fn allow_sudo_reaches_the_config() {
        let args = ClapCli::parse_from(["selfie", "--allow-sudo", "dotfiles", "deploy"]);
        let config = args.build_cli_config(default_selfie_config(), CliSection::default());
        assert!(config.allow_sudo());
    }

    #[test]
    fn allow_sudo_is_off_without_the_flag() {
        let args = ClapCli::parse_from(["selfie", "dotfiles", "deploy"]);
        let config = args.build_cli_config(default_selfie_config(), CliSection::default());
        assert!(!config.allow_sudo());
    }

    // The guard's value is that it fires on the run someone did not think
    // through, so a config file must not be able to turn it off for good. That
    // holds because `allow_sudo` is not a `CliSection` field — this asserts the
    // consequence, so moving it into that struct fails here rather than silently
    // opening the route.
    #[test]
    fn a_config_file_cannot_turn_the_sudo_guard_off() {
        let cli: CliSection = selfie::yaml::parse("allow_sudo: true\n").unwrap();

        let args = ClapCli::parse_from(["selfie", "dotfiles", "deploy"]);
        let config = args.build_cli_config(default_selfie_config(), cli);

        assert!(!config.allow_sudo());
    }

    #[test]
    fn test_selfie_config_accessor() {
        let selfie = default_selfie_config();
        let config = CliConfig::new(selfie.clone(), CliSection::default());
        assert_eq!(config.selfie_config().environment(), selfie.environment());
    }

    #[test]
    fn test_resolve_config_dotfiles_dir_override() {
        let args = FakeArgs {
            environment: None,
            package_directory: None,
            dotfiles_directory: Some("/cli/configs"),
            state_directory: None,
            verbose: false,
            no_color: false,
        }
        .into_cli();

        let config = resolved_with(&args, FILE);
        assert_eq!(
            config.selfie_config().dotfiles_directory(),
            PathBuf::from("/cli/configs")
        );
    }

    #[test]
    fn test_resolve_config_state_dir_override() {
        let args = FakeArgs {
            environment: None,
            package_directory: None,
            dotfiles_directory: None,
            state_directory: Some("/cli/state"),
            verbose: false,
            no_color: false,
        }
        .into_cli();

        let config = resolved_with(&args, FILE);
        assert_eq!(
            config.selfie_config().state_directory(),
            Some(&PathBuf::from("/cli/state"))
        );
    }

    #[test]
    fn test_resolve_config_all_directory_overrides() {
        let args = FakeArgs {
            environment: None,
            package_directory: Some("/cli/packages"),
            dotfiles_directory: Some("/cli/configs"),
            state_directory: Some("/cli/state"),
            verbose: false,
            no_color: false,
        }
        .into_cli();

        let config = resolved_with(&args, FILE);
        assert_eq!(config.package_directory(), &PathBuf::from("/cli/packages"));
        assert_eq!(
            config.selfie_config().dotfiles_directory(),
            PathBuf::from("/cli/configs")
        );
        assert_eq!(
            config.selfie_config().state_directory(),
            Some(&PathBuf::from("/cli/state"))
        );
    }

    // An empty flag counts as not given, so the file's value stands. Without the
    // file's value to fall back to, it would build a run whose environment
    // matches no package.
    #[test]
    fn an_empty_flag_keeps_the_files_value() {
        // Only `--environment`: the parser refuses an empty path flag itself.
        let args = ClapCli::parse_from(["selfie", "--environment", "", "config", "validate"]);

        let config = resolved_with(&args, FILE);

        assert_eq!(config.environment(), "original-env");
        assert_eq!(config.package_directory(), &PathBuf::from("/original/path"));
    }

    // A file that exists but leaves a setting out names the file, the key and the
    // flag, since either one fills it.
    #[test]
    fn a_partial_file_names_the_key_and_the_flag() {
        let args = ClapCli::parse_from(["selfie", "config", "validate"]);
        let file: ConfigFile = selfie::yaml::parse("cli:\n  verbose: true\n").unwrap();

        let message = args
            .resolve_config(
                &selfie::fs::RealFileSystem,
                &file,
                SettingsSource::File {
                    path: PathBuf::from("/home/me/.config/selfie/config.yaml"),
                },
            )
            .unwrap_err()
            .to_string();

        assert!(
            message.contains("/home/me/.config/selfie/config.yaml"),
            "{message}"
        );
        assert!(
            message.contains("`environment:` (--environment)"),
            "{message}"
        );
        assert!(
            message.contains("`package_directory:` (--package-directory)"),
            "{message}"
        );
        assert!(
            !message.contains("No configuration file found"),
            "{message}"
        );
    }
}
