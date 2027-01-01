pub mod diagnostics;
pub mod loader;
pub mod validate;
pub mod yaml;

pub use self::diagnostics::{IgnoredKey, LoadedConfig};
pub use self::loader::ConfigLoadError;
pub use self::yaml::YamlLoader;

#[cfg(any(test, feature = "with_mocks"))]
pub use self::loader::MockConfigLoader;

use std::{
    num::{NonZeroU64, NonZeroUsize},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;

use crate::{fs::FileSystem, parts::GlobalOptions};

// Off, so a deploy reports every failure in one run rather than the first. Read
// by both the resolver and the builder, so the two cannot disagree.
const STOP_ON_ERROR_DEFAULT: bool = false;

/// The settings a run uses, after the configuration file and any overrides have
/// been resolved into one. Built by [`ConfigFile::resolve`].
#[derive(Debug, Clone)]
pub struct SelfieConfig {
    // Core settings
    pub(crate) environment: String,
    pub(crate) package_directory: PathBuf,

    // Optional override for standalone dotfiles directory (YAML definitions + source files
    // for dotfiles not tied to any package; defaults to sibling of package_directory)
    dotfiles_directory: Option<PathBuf>,

    // Optional override for deploy state directory (defaults to ~/.local/state/selfie per XDG)
    state_directory: Option<PathBuf>,

    // Execution settings
    pub(crate) command_timeout: NonZeroU64,
    pub(crate) stop_on_error: bool,
    pub(crate) max_concurrency: NonZeroUsize,

    // What the run's own command line gave, which its suggested commands repeat.
    global_options: GlobalOptions,
}

/// Returns the default command timeout of 60 seconds.
fn default_command_timeout() -> NonZeroU64 {
    const { NonZeroU64::new(60).unwrap() }
}

/// Returns the default max concurrency, using available parallelism or falling back to 4.
fn default_max_concurrency() -> NonZeroUsize {
    std::thread::available_parallelism().unwrap_or(const { NonZeroUsize::new(4).unwrap() })
}

impl SelfieConfig {
    /// Get the current environment name
    #[must_use]
    pub fn environment(&self) -> &str {
        &self.environment
    }

    /// Get the package directory path.
    ///
    /// Absolute for a configuration [`ConfigFile::resolve`] built, which refuses
    /// any other, so a reader never resolves it against the current directory.
    #[must_use]
    pub fn package_directory(&self) -> &PathBuf {
        &self.package_directory
    }

    /// Get the standalone dotfiles directory path.
    ///
    /// This directory contains standalone dotfile YAML definitions and their
    /// associated source files — dotfiles that aren't tied to any package.
    ///
    /// Defaults to a sibling `dotfiles` directory next to `package_directory`.
    /// For example, if `package_directory` is `~/selfie/packages`, this returns
    /// `~/selfie/dotfiles`. Can be overridden in config.
    ///
    /// Absolute for a configuration [`ConfigFile::resolve`] built, which refuses
    /// any other, so a reader never resolves it against the current directory.
    #[must_use]
    pub fn dotfiles_directory(&self) -> PathBuf {
        self.dotfiles_directory
            .clone()
            .unwrap_or_else(|| default_dotfiles_directory(&self.package_directory))
    }

    /// The two directories that decide what is in the repository.
    #[must_use]
    pub fn repository_directories(&self) -> crate::fs::RepositoryDirectories {
        crate::fs::RepositoryDirectories {
            packages: self.package_directory.clone(),
            dotfiles: self.dotfiles_directory(),
        }
    }

    /// The configured directory that `base` names.
    #[must_use]
    pub(crate) fn directory_of(&self, base: crate::package::event::BaseKind) -> PathBuf {
        match base {
            crate::package::event::BaseKind::PackageDirectory => self.package_directory.clone(),
            crate::package::event::BaseKind::DotfilesDirectory => self.dotfiles_directory(),
        }
    }

    /// Whether a dotfiles directory that is not there is worth reporting.
    ///
    /// True when the user named the path: a configured directory that is not there
    /// is a mistake they can fix. An absent default is the ordinary state of anyone
    /// who keeps no standalone dotfiles, and saying so on every command would be
    /// noise.
    ///
    /// This answers whether an **absence** is worth a word, and nothing else. A
    /// directory selfie could not read or could not classify is refused either way,
    /// because what is behind it is unknown whether or not the user named the path.
    /// Deciding that from this rule is the confusion ADR-0005 decision 2 settles.
    #[must_use]
    pub fn dotfiles_directory_is_expected(&self) -> bool {
        self.dotfiles_directory.is_some()
    }

    /// Get the deploy state directory path.
    ///
    /// `None` means no directory was configured, and deploy state falls back to
    /// `~/.local/state/selfie`.
    #[must_use]
    pub fn state_directory(&self) -> Option<&PathBuf> {
        self.state_directory.as_ref()
    }

    /// Get the command execution timeout duration
    #[must_use]
    pub fn command_timeout(&self) -> Duration {
        Duration::from_secs(self.command_timeout.into())
    }

    /// Get the maximum concurrency for bulk operations
    #[must_use]
    pub fn max_concurrency(&self) -> NonZeroUsize {
        self.max_concurrency
    }

    /// Whether a deploy stops at its first failure: an entry or package it
    /// refused, a write that failed, or a dotfiles directory it could not read.
    /// A conflict or a warning never stops one. Off by default.
    #[must_use]
    pub fn stop_on_error(&self) -> bool {
        self.stop_on_error
    }

    /// The global options every `selfie` command suggested under this
    /// configuration repeats. None unless
    /// [`with_global_options`](Self::with_global_options) set them.
    #[must_use]
    pub fn global_options(&self) -> &GlobalOptions {
        &self.global_options
    }

    /// Set the global options that suggested commands repeat, which are the ones
    /// the run's command line gave. It changes no other setting: the values
    /// themselves are the [`Overrides`] given to [`ConfigFile::resolve`].
    #[must_use]
    pub fn with_global_options(self, global_options: GlobalOptions) -> Self {
        Self {
            global_options,
            ..self
        }
    }
}

/// The standalone dotfiles directory an unset `dotfiles_directory` takes: a
/// `dotfiles` directory beside `package_directory`.
fn default_dotfiles_directory(package_directory: &Path) -> PathBuf {
    package_directory
        .parent()
        .map(|p| p.join("dotfiles"))
        .unwrap_or_else(|| package_directory.join("dotfiles"))
}

/// What the configuration file says, before anything is filled in.
///
/// Every setting is optional here. A setting that is absent, or empty, is
/// filled from an override or a default by [`resolve`](Self::resolve), which
/// refuses a run that still lacks `environment` or `package_directory`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ConfigFile {
    environment: Option<String>,
    package_directory: Option<PathBuf>,
    dotfiles_directory: Option<PathBuf>,
    state_directory: Option<PathBuf>,
    command_timeout: Option<NonZeroU64>,
    stop_on_error: Option<bool>,
    max_concurrency: Option<NonZeroUsize>,
}

/// Settings given somewhere other than the file, such as on the command line,
/// which take precedence over the file's.
///
/// A value that is empty counts as not given, so the file's value is used.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    /// Replaces `environment`.
    pub environment: Option<String>,
    /// Replaces `package_directory`.
    pub package_directory: Option<PathBuf>,
    /// Replaces `dotfiles_directory`.
    pub dotfiles_directory: Option<PathBuf>,
    /// Replaces `state_directory`.
    pub state_directory: Option<PathBuf>,
}

/// A setting a run cannot go without, since it has no default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequiredSetting {
    /// `environment`.
    Environment,
    /// `package_directory`.
    PackageDirectory,
}

impl RequiredSetting {
    /// The setting's key in the configuration file.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Environment => "environment",
            Self::PackageDirectory => "package_directory",
        }
    }
}

/// The required settings neither the file nor the overrides supplied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Missing required settings: {}", self.keys().join(", "))]
pub struct MissingSettings {
    missing: Vec<RequiredSetting>,
}

impl MissingSettings {
    /// Every required setting that is missing, never only the first.
    #[must_use]
    pub fn missing(&self) -> &[RequiredSetting] {
        &self.missing
    }

    fn keys(&self) -> Vec<&'static str> {
        self.missing.iter().map(|setting| setting.key()).collect()
    }
}

/// A directory setting, as the configuration file names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum DirectorySetting {
    /// `package_directory`.
    PackageDirectory,
    /// `dotfiles_directory`.
    DotfilesDirectory,
    /// `state_directory`.
    StateDirectory,
}

/// A directory setting whose value is not an absolute path once its `~` is
/// expanded, so it names no directory selfie will use.
#[derive(Debug, Clone)]
pub struct NotAbsoluteDirectory {
    setting: DirectorySetting,
    path: PathBuf,
    unexpanded: Option<crate::fs::FileSystemError>,
}

impl NotAbsoluteDirectory {
    /// The setting that holds the value.
    #[must_use]
    pub fn setting(&self) -> DirectorySetting {
        self.setting
    }

    /// The value, as far as it could be expanded.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Why the value's `~` could not be expanded, when that is why it is not
    /// absolute.
    #[must_use]
    pub fn unexpanded(&self) -> Option<&crate::fs::FileSystemError> {
        self.unexpanded.as_ref()
    }
}

crate::parts::display_from_parts!(error NotAbsoluteDirectory);

impl crate::parts::Composed for NotAbsoluteDirectory {
    fn parts(&self) -> crate::parts::Parts<'_> {
        crate::fs::target::unusable_setting_parts(
            self.setting.into(),
            &self.path,
            self.unexpanded.as_ref(),
        )
    }
}

impl DirectorySetting {
    /// `path`, an expanded value of this setting, as a directory selfie will
    /// use.
    ///
    /// # Errors
    ///
    /// [`NotAbsoluteDirectory`] when `path` is not absolute.
    pub fn check(self, path: PathBuf) -> Result<PathBuf, NotAbsoluteDirectory> {
        // A relative path would be read from the current directory, which
        // nobody named.
        if path.is_absolute() {
            Ok(path)
        } else {
            Err(NotAbsoluteDirectory {
                setting: self,
                path,
                unexpanded: None,
            })
        }
    }

    // `check`, keeping why the value's `~` could not be expanded.
    fn check_expansion(
        self,
        (path, unexpanded): (PathBuf, Option<crate::fs::FileSystemError>),
    ) -> Result<PathBuf, NotAbsoluteDirectory> {
        self.check(path).map_err(|error| NotAbsoluteDirectory {
            unexpanded,
            ..error
        })
    }
}

/// Why the settings could not be resolved into a run's.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ConfigResolveError {
    /// Required settings are absent.
    #[error(transparent)]
    Missing(#[from] MissingSettings),
    /// A directory setting is not an absolute path.
    #[error(transparent)]
    NotAbsolute(#[from] NotAbsoluteDirectory),
}

/// Whether a setting's `value` holds nothing but whitespace, and so counts as
/// not given. A value that is not UTF-8 is never blank.
#[must_use]
pub fn is_blank(value: &std::ffi::OsStr) -> bool {
    value.to_str().is_some_and(|value| value.trim().is_empty())
}

/// `raw`, unless it is absent or blank. A value is used as written: the
/// whitespace around it is not trimmed.
fn setting_str(raw: Option<&str>) -> Option<&str> {
    raw.filter(|value| !is_blank(std::ffi::OsStr::new(value)))
}

/// `raw`, unless it is absent or blank.
fn setting_path(raw: Option<&Path>) -> Option<&Path> {
    raw.filter(|value| !is_blank(value.as_os_str()))
}

impl ConfigFile {
    /// The environment the file names, when it names one.
    #[must_use]
    pub fn environment(&self) -> Option<&str> {
        setting_str(self.environment.as_deref())
    }

    /// The package directory the file names, with a leading `~` expanded.
    #[must_use]
    pub fn package_directory(&self, fs: &impl FileSystem) -> Option<PathBuf> {
        setting_path(self.package_directory.as_deref()).map(|path| expanded(fs, path))
    }

    /// The standalone dotfiles directory: the one the file names, or the
    /// default beside the package directory. `None` when the file names
    /// neither.
    #[must_use]
    pub fn dotfiles_directory(&self, fs: &impl FileSystem) -> Option<PathBuf> {
        setting_path(self.dotfiles_directory.as_deref())
            .map(|path| expanded(fs, path))
            .or_else(|| {
                self.package_directory(fs)
                    .map(|package_directory| default_dotfiles_directory(&package_directory))
            })
    }

    /// The deploy state directory the file names, with a leading `~` expanded.
    /// `None` when it names none and the default applies.
    #[must_use]
    pub fn state_directory(&self, fs: &impl FileSystem) -> Option<PathBuf> {
        setting_path(self.state_directory.as_deref()).map(|path| expanded(fs, path))
    }

    /// The command timeout, or its default.
    #[must_use]
    pub fn command_timeout(&self) -> Duration {
        Duration::from_secs(
            self.command_timeout
                .unwrap_or_else(default_command_timeout)
                .get(),
        )
    }

    /// The maximum concurrency, or its default.
    #[must_use]
    pub fn max_concurrency(&self) -> NonZeroUsize {
        self.max_concurrency.unwrap_or_else(default_max_concurrency)
    }

    /// Whether a deploy stops at its first failure, or the default.
    #[must_use]
    pub fn stop_on_error(&self) -> bool {
        self.stop_on_error.unwrap_or(STOP_ON_ERROR_DEFAULT)
    }

    /// The settings a run uses: each override where one is given, the file's
    /// value otherwise, and the default where neither says anything.
    ///
    /// # Errors
    ///
    /// [`ConfigResolveError::Missing`] naming every required setting that is still
    /// absent, or else [`ConfigResolveError::NotAbsolute`] when `package_directory`, a
    /// `dotfiles_directory` that is set, or a `state_directory` override is not an
    /// absolute path once its `~` is expanded. The file's `state_directory` is
    /// refused where it is used.
    pub fn resolve(
        &self,
        fs: &impl FileSystem,
        overrides: &Overrides,
    ) -> Result<SelfieConfig, ConfigResolveError> {
        // Chosen first and expanded after, so a flag's `~` is expanded exactly as
        // the file's is.
        let chosen = |flag: Option<&PathBuf>, file: Option<&PathBuf>| {
            setting_path(flag.map(PathBuf::as_path))
                .or_else(|| setting_path(file.map(PathBuf::as_path)))
                .map(|path| expansion(fs, path))
        };
        let environment = setting_str(overrides.environment.as_deref())
            .or_else(|| self.environment())
            .map(str::to_string);
        let package_directory = chosen(
            overrides.package_directory.as_ref(),
            self.package_directory.as_ref(),
        );
        let dotfiles_directory = chosen(
            overrides.dotfiles_directory.as_ref(),
            self.dotfiles_directory.as_ref(),
        );

        let mut missing = Vec::new();
        if environment.is_none() {
            missing.push(RequiredSetting::Environment);
        }
        if package_directory.is_none() {
            missing.push(RequiredSetting::PackageDirectory);
        }
        let (Some(environment), Some(package_directory)) = (environment, package_directory) else {
            return Err(MissingSettings { missing }.into());
        };
        let package_directory =
            DirectorySetting::PackageDirectory.check_expansion(package_directory)?;
        let dotfiles_directory = dotfiles_directory
            .map(|path| DirectorySetting::DotfilesDirectory.check_expansion(path))
            .transpose()?;
        let state_directory = match chosen(overrides.state_directory.as_ref(), None) {
            Some(flag) => Some(DirectorySetting::StateDirectory.check_expansion(flag)?),
            None => chosen(None, self.state_directory.as_ref()).map(|(path, _)| path),
        };

        Ok(SelfieConfig {
            environment,
            package_directory,
            dotfiles_directory,
            state_directory,
            command_timeout: self.command_timeout.unwrap_or_else(default_command_timeout),
            stop_on_error: self.stop_on_error(),
            max_concurrency: self.max_concurrency(),
            global_options: GlobalOptions::default(),
        })
    }
}

/// `path` with a leading `~` or `~/` expanded to the home directory, and as
/// written when it has neither.
///
/// Nothing is canonicalized: a directory that does not exist yet still expands,
/// and a symlink stays as written.
///
/// # Errors
///
/// The [`FileSystemError`](crate::fs::FileSystemError) from resolving the home
/// directory, when the path needs it and it cannot be resolved.
fn expand_setting(
    fs: &impl FileSystem,
    path: &Path,
) -> Result<PathBuf, crate::fs::FileSystemError> {
    Ok(self::yaml::expand_tilde_only(fs, path)?.unwrap_or_else(|| path.to_path_buf()))
}

// A `~` that cannot be expanded is kept as written, beside the reason. The path
// is then not absolute, and every reader refuses it rather than use a directory
// nobody named.
fn expansion(fs: &impl FileSystem, path: &Path) -> (PathBuf, Option<crate::fs::FileSystemError>) {
    match expand_setting(fs, path) {
        Ok(expanded) => (expanded, None),
        Err(error) => (path.to_path_buf(), Some(error)),
    }
}

fn expanded(fs: &impl FileSystem, path: &Path) -> PathBuf {
    expansion(fs, path).0
}

/// Builder pattern for `SelfieConfig` testing
///
/// Provides a convenient way to construct `SelfieConfig` instances for testing
/// with default values that can be selectively overridden.
#[derive(Default, Debug)]
pub struct SelfieConfigBuilder {
    environment: String,
    package_directory: PathBuf,
    dotfiles_directory: Option<PathBuf>,
    state_directory: Option<PathBuf>,
    command_timeout: Option<NonZeroU64>,
    max_concurrency_opt: Option<NonZeroUsize>,
    stop_on_error: Option<bool>,
}

impl SelfieConfigBuilder {
    #[must_use]
    pub fn environment(mut self, environment: &str) -> Self {
        self.environment = environment.to_string();
        self
    }

    #[must_use]
    pub fn package_directory<D>(mut self, package_directory: D) -> Self
    where
        D: AsRef<std::ffi::OsStr>,
    {
        self.package_directory = PathBuf::from(package_directory.as_ref());
        self
    }

    #[must_use]
    pub fn dotfiles_directory(mut self, path: PathBuf) -> Self {
        self.dotfiles_directory = Some(path);
        self
    }

    /// # Panics
    ///
    /// This panics if `timeout` is zero.
    #[must_use]
    pub fn command_timeout_unchecked(mut self, timeout: u64) -> Self {
        self.command_timeout = Some(NonZeroU64::new(timeout).unwrap());
        self
    }

    /// # Panics
    ///
    /// This panics if `max` is zero.
    #[must_use]
    pub fn max_concurrency_unchecked(mut self, max: usize) -> Self {
        self.max_concurrency_opt = Some(NonZeroUsize::new(max).unwrap());
        self
    }

    #[must_use]
    pub fn stop_on_error(mut self, stop: bool) -> Self {
        self.stop_on_error = Some(stop);
        self
    }

    #[must_use]
    pub fn state_directory(mut self, path: PathBuf) -> Self {
        self.state_directory = Some(path);
        self
    }

    #[must_use]
    pub fn build(self) -> SelfieConfig {
        SelfieConfig {
            environment: self.environment,
            package_directory: self.package_directory,
            dotfiles_directory: self.dotfiles_directory,
            state_directory: self.state_directory,
            command_timeout: self.command_timeout.unwrap_or(default_command_timeout()),
            max_concurrency: self
                .max_concurrency_opt
                .unwrap_or(default_max_concurrency()),
            stop_on_error: self.stop_on_error.unwrap_or(STOP_ON_ERROR_DEFAULT),
            global_options: GlobalOptions::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::Path, time::Duration};

    #[test]
    fn test_selfie_config_builder() {
        let config = SelfieConfigBuilder::default()
            .environment("test-env")
            .package_directory("/test/path")
            .command_timeout_unchecked(120)
            .max_concurrency_unchecked(8)
            .build();

        assert_eq!(config.environment, "test-env");
        assert_eq!(config.package_directory, PathBuf::from("/test/path"));
        assert_eq!(config.command_timeout(), Duration::from_secs(120));
        assert_eq!(config.max_concurrency, NonZeroUsize::new(8).unwrap());
    }

    #[test]
    fn test_accessor_methods() {
        let config = SelfieConfigBuilder::default()
            .environment("test-env")
            .package_directory("/test/path")
            .command_timeout_unchecked(120)
            .max_concurrency_unchecked(8)
            .stop_on_error(false)
            .build();

        // Test read accessors
        assert_eq!(config.environment(), "test-env");
        assert_eq!(config.package_directory(), &PathBuf::from("/test/path"));
        assert_eq!(config.command_timeout(), Duration::from_secs(120));
        assert_eq!(config.max_concurrency().get(), 8);
        assert!(!config.stop_on_error());
    }

    #[test]
    fn test_default_values() {
        // Create config with minimal explicit values
        let config = SelfieConfigBuilder::default()
            .environment("test-env")
            .package_directory("/test/path")
            .build();

        // Verify default values
        assert_eq!(config.environment(), "test-env");
        assert_eq!(config.package_directory(), &PathBuf::from("/test/path"));
        assert_eq!(config.command_timeout().as_secs(), 60);
        assert!(config.max_concurrency().get() > 0); // Should be based on CPUs or default
        // The literal, not the constant: comparing against the constant passes
        // whatever the default is.
        assert!(!config.stop_on_error());
    }

    #[test]
    fn test_command_timeout_conversion() {
        let timeout_secs = 180u64;
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory("/test")
            .command_timeout_unchecked(timeout_secs)
            .build();

        let duration = config.command_timeout();
        assert_eq!(duration, Duration::from_secs(timeout_secs));
    }

    #[test]
    fn test_serde_deserialization() {
        let yaml = r#"
            environment: "prod"
            package_directory: "/opt/packages"
            command_timeout: 90
            stop_on_error: true
            max_concurrency: 4
        "#;

        let file: ConfigFile = crate::yaml::parse(yaml).unwrap();

        assert_eq!(file.environment(), Some("prod"));
        assert_eq!(file.command_timeout(), Duration::from_secs(90));
        assert_eq!(file.max_concurrency().get(), 4);
        assert!(file.stop_on_error());
    }

    #[test]
    fn test_serde_partial_deserialization() {
        // Every setting is optional in the file, required ones included.
        let file: ConfigFile = crate::yaml::parse("environment: \"dev\"").unwrap();

        assert_eq!(file.environment(), Some("dev"));
        assert!(file.package_directory.is_none());
        assert_eq!(file.command_timeout().as_secs(), 60);
        assert!(file.max_concurrency().get() > 0);
        assert!(!file.stop_on_error());
    }

    #[test]
    fn test_dotfiles_directory_defaults_to_sibling_of_package_directory() {
        let config = SelfieConfigBuilder::default()
            .package_directory("/home/user/selfie-packages/packages")
            .build();
        assert_eq!(
            config.dotfiles_directory(),
            Path::new("/home/user/selfie-packages/dotfiles")
        );
    }

    #[test]
    fn test_dotfiles_directory_can_be_overridden() {
        let config = SelfieConfigBuilder::default()
            .package_directory("/home/user/selfie-packages/packages")
            .dotfiles_directory(PathBuf::from("/custom/dotfiles"))
            .build();
        assert_eq!(config.dotfiles_directory(), Path::new("/custom/dotfiles"));
    }

    #[test]
    fn test_unknown_fields_are_allowed() {
        // YAML string with an unknown field `unknown_field`
        let yaml = r#"
        environment: "prod"
        package_directory: "/opt/packages"
        unknown_field: "this should be ignored"
    "#;

        // Unknown fields are ignored, not denied.
        let file: ConfigFile = crate::yaml::parse(yaml).unwrap();
        assert_eq!(file.environment(), Some("prod"));
        assert_eq!(file.package_directory, Some(PathBuf::from("/opt/packages")));
    }

    mod resolve {
        use std::path::{Path, PathBuf};

        use super::super::{
            ConfigFile, ConfigResolveError, DirectorySetting, MissingSettings,
            NotAbsoluteDirectory, Overrides, RequiredSetting,
        };
        use crate::fs::{FileSystemError, MockFileSystem};

        // A file naming both required settings, with paths the mock expands to
        // themselves.
        fn file(environment: &str, package_directory: &str) -> ConfigFile {
            ConfigFile {
                environment: Some(environment.to_string()),
                package_directory: Some(PathBuf::from(package_directory)),
                ..ConfigFile::default()
            }
        }

        fn fs() -> MockFileSystem {
            let mut fs = MockFileSystem::default();
            fs.expect_expand_path()
                .returning(|path| Ok(path.to_path_buf()));
            fs
        }

        fn overrides(environment: Option<&str>, package_directory: Option<&str>) -> Overrides {
            Overrides {
                environment: environment.map(str::to_string),
                package_directory: package_directory.map(PathBuf::from),
                ..Overrides::default()
            }
        }

        #[test]
        fn an_override_beats_the_file() {
            let config = file("file-env", "/file/packages")
                .resolve(&fs(), &overrides(Some("flag-env"), Some("/flag/packages")))
                .unwrap();

            assert_eq!(config.environment(), "flag-env");
            assert_eq!(config.package_directory(), Path::new("/flag/packages"));
        }

        #[test]
        fn a_file_value_fills_a_missing_override() {
            let partial = ConfigFile {
                environment: Some("file-env".to_string()),
                ..ConfigFile::default()
            };

            let config = partial
                .resolve(&fs(), &overrides(None, Some("/flag/packages")))
                .unwrap();

            assert_eq!(config.environment(), "file-env");
            assert_eq!(config.package_directory(), Path::new("/flag/packages"));
        }

        #[test]
        fn an_empty_override_falls_back_to_the_file() {
            let config = file("file-env", "/file/packages")
                .resolve(&fs(), &overrides(Some(" "), Some("")))
                .unwrap();

            assert_eq!(config.environment(), "file-env");
            assert_eq!(config.package_directory(), Path::new("/file/packages"));
        }

        #[test]
        fn an_empty_file_value_is_missing() {
            let error = missing(
                file("", "/file/packages")
                    .resolve(&fs(), &Overrides::default())
                    .unwrap_err(),
            );

            assert_eq!(error.missing(), [RequiredSetting::Environment]);
        }

        // A path of nothing but whitespace names no directory, so it is missing
        // too, rather than a relative directory named ` `.
        #[test]
        fn a_whitespace_path_is_missing() {
            let error = missing(
                file("env", "  ")
                    .resolve(&fs(), &Overrides::default())
                    .unwrap_err(),
            );

            assert_eq!(error.missing(), [RequiredSetting::PackageDirectory]);
        }

        #[test]
        fn both_missing_settings_are_named() {
            let error = missing(
                ConfigFile::default()
                    .resolve(&fs(), &Overrides::default())
                    .unwrap_err(),
            );

            assert_eq!(
                error.missing(),
                [
                    RequiredSetting::Environment,
                    RequiredSetting::PackageDirectory
                ]
            );
            assert_eq!(
                error.to_string(),
                "Missing required settings: environment, package_directory"
            );
        }

        fn home() -> MockFileSystem {
            let mut fs = MockFileSystem::default();
            fs.expect_expand_path()
                .withf(|path| path == Path::new("~"))
                .returning(|_| Ok(PathBuf::from("/home/me")));
            fs
        }

        // Every directory, from the file or an override, has its `~` expanded
        // the same way. An override taken as written would name `./~/state`.
        #[test]
        fn a_tilde_state_directory_is_expanded() {
            let with_state = ConfigFile {
                state_directory: Some(PathBuf::from("~/file-state")),
                ..file("env", "~/packages")
            };

            let from_file = with_state.resolve(&home(), &Overrides::default()).unwrap();
            let from_flag = with_state
                .resolve(
                    &home(),
                    &Overrides {
                        state_directory: Some(PathBuf::from("~/flag-state")),
                        dotfiles_directory: Some(PathBuf::from("~/flag-dotfiles")),
                        ..Overrides::default()
                    },
                )
                .unwrap();

            assert_eq!(
                from_file.state_directory(),
                Some(&PathBuf::from("/home/me/file-state"))
            );
            assert_eq!(
                from_file.package_directory(),
                Path::new("/home/me/packages")
            );
            assert_eq!(
                from_flag.state_directory(),
                Some(&PathBuf::from("/home/me/flag-state"))
            );
            assert_eq!(
                from_flag.dotfiles_directory(),
                PathBuf::from("/home/me/flag-dotfiles")
            );
        }

        // A home directory selfie cannot find leaves a `~` path as written. For
        // the state directory that is then refused as not absolute, which is the
        // safe outcome: the other choice is to fall back to a default nobody
        // named.
        #[test]
        fn a_home_failure_keeps_the_literal_path() {
            let mut fs = MockFileSystem::default();
            fs.expect_expand_path()
                .returning(|_| Err(FileSystemError::HomeDirNotFound));
            let with_state = ConfigFile {
                state_directory: Some(PathBuf::from("~/state")),
                ..file("env", "/file/packages")
            };

            let config = with_state.resolve(&fs, &Overrides::default()).unwrap();

            assert_eq!(config.state_directory(), Some(&PathBuf::from("~/state")));
        }

        fn missing(error: ConfigResolveError) -> MissingSettings {
            match error {
                ConfigResolveError::Missing(missing) => missing,
                ConfigResolveError::NotAbsolute(not_absolute) => {
                    panic!("expected missing, got {not_absolute}")
                }
            }
        }

        fn homeless() -> MockFileSystem {
            let mut fs = MockFileSystem::default();
            fs.expect_expand_path()
                .returning(|_| Err(FileSystemError::HomeDirNotFound));
            fs
        }

        fn not_absolute(error: ConfigResolveError) -> NotAbsoluteDirectory {
            match error {
                ConfigResolveError::NotAbsolute(not_absolute) => not_absolute,
                ConfigResolveError::Missing(missing) => panic!("expected a refusal, got {missing}"),
            }
        }

        // A directory setting that is not absolute once its `~` is expanded would
        // be read from the current directory, so the run is refused: a `~` with no
        // home to expand to, another user's `~`, a `~~` and a plain relative path,
        // from the file or a flag alike. A dotfiles directory left unset defaults
        // beside the package directory, which is absolute, so it still resolves.
        #[test]
        fn a_directory_setting_that_is_not_absolute_is_refused() {
            use DirectorySetting::{DotfilesDirectory, PackageDirectory, StateDirectory};
            let packages = |path: &str| file("env", path);
            let dotfiles = |path: &str| ConfigFile {
                dotfiles_directory: Some(PathBuf::from(path)),
                ..file("env", "/file/packages")
            };
            let dotfiles_flag = Overrides {
                dotfiles_directory: Some(PathBuf::from("~/flag-dots")),
                ..Overrides::default()
            };
            let state_flag = Overrides {
                state_directory: Some(PathBuf::from("~/flag-state")),
                ..Overrides::default()
            };
            let none = Overrides::default;
            let cases = [
                (
                    homeless(),
                    packages("~/pkgs"),
                    none(),
                    PackageDirectory,
                    "~/pkgs",
                ),
                (
                    home(),
                    packages("~user/pkgs"),
                    none(),
                    PackageDirectory,
                    "~user/pkgs",
                ),
                (
                    home(),
                    packages("~~/pkgs"),
                    none(),
                    PackageDirectory,
                    "~~/pkgs",
                ),
                (home(), packages("pkgs"), none(), PackageDirectory, "pkgs"),
                (
                    homeless(),
                    packages("/file/packages"),
                    overrides(None, Some("~/flag")),
                    PackageDirectory,
                    "~/flag",
                ),
                (
                    homeless(),
                    dotfiles("~/dots"),
                    none(),
                    DotfilesDirectory,
                    "~/dots",
                ),
                (
                    home(),
                    dotfiles("~user/dots"),
                    none(),
                    DotfilesDirectory,
                    "~user/dots",
                ),
                (home(), dotfiles("dots"), none(), DotfilesDirectory, "dots"),
                (
                    homeless(),
                    packages("/file/packages"),
                    dotfiles_flag,
                    DotfilesDirectory,
                    "~/flag-dots",
                ),
                (
                    homeless(),
                    packages("/file/packages"),
                    state_flag,
                    StateDirectory,
                    "~/flag-state",
                ),
            ];

            for (fs, file, overrides, setting, path) in cases {
                let refused = not_absolute(file.resolve(&fs, &overrides).unwrap_err());

                let key: &str = setting.into();
                assert_eq!(refused.setting(), setting);
                assert_eq!(refused.path(), Path::new(path));
                // A `~` with no home to expand to says so, rather than asking
                // for an absolute path.
                let expected = if path.starts_with("~/") {
                    format!("{key} '{path}' cannot be expanded: Home directory not found")
                } else {
                    format!(
                        "{key} '{path}' is not an absolute path. Use an absolute path; a \
                         leading `~` or `~/` is expanded, but only when the home directory \
                         can be determined, and `~user` is not"
                    )
                };
                assert_eq!(refused.to_string(), expected);
            }

            let defaulted = packages("/file/packages")
                .resolve(&homeless(), &none())
                .unwrap();
            assert_eq!(defaulted.dotfiles_directory(), Path::new("/file/dotfiles"));

            // The file's state directory is refused where it is used, not here.
            let state = ConfigFile {
                state_directory: Some(PathBuf::from("~/state")),
                ..packages("/file/packages")
            };
            let kept = state.resolve(&homeless(), &none()).unwrap();
            assert_eq!(
                kept.state_directory().map(PathBuf::as_path),
                Some(Path::new("~/state"))
            );
        }

        // The check is made on the expanded path, so a `~` the home directory
        // resolves is used, and so is an absolute path with no home at all.
        #[test]
        fn an_absolute_package_directory_resolves_with_or_without_a_home() {
            let expanded = file("env", "~/pkgs")
                .resolve(&home(), &Overrides::default())
                .unwrap();
            let absolute = file("env", "/file/packages")
                .resolve(&homeless(), &Overrides::default())
                .unwrap();

            assert_eq!(expanded.package_directory(), Path::new("/home/me/pkgs"));
            assert_eq!(absolute.package_directory(), Path::new("/file/packages"));
        }
    }
}
