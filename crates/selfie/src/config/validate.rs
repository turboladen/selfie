//! Configuration validation functionality
//!
//! This module provides validation capabilities for application configuration,
//! ensuring that configuration values are valid and complete before use.

use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::{
    fs::{AbsentReason, DirectoryState, FileSystem},
    package::collect::directory::{
        DotfilesDirectoryWarning, UnlistedDotfilesDirectory, UnreadableDotfilesDirectory,
    },
    package::repository::yaml::list_spec_directory,
    validation::{
        DeployStateNotice, DirectoryIssue, ValidationErrorCategory, ValidationIssue,
        ValidationIssues, ValidationLevel,
    },
};

use super::ConfigFile;

/// Maximum recommended command timeout in seconds before a warning is emitted.
const MAX_RECOMMENDED_TIMEOUT_SECS: u64 = 600;

/// Holds the issues validating a configuration found.
#[derive(Debug, Clone, Default)]
pub struct ValidationResult {
    /// List of validation issues found during validation
    pub(crate) issues: ValidationIssues,
}

impl ValidationResult {
    /// Get the validation issues found during validation
    #[must_use]
    pub fn issues(&self) -> &ValidationIssues {
        &self.issues
    }
}

impl ConfigFile {
    /// Validate every setting the file holds: environment name, package
    /// directory, the optional directories, and the command timeout. A required
    /// setting the file leaves out is an error, since a run has nothing to fill
    /// it from unless a flag supplies it.
    ///
    /// The [`ValidationResult`] separates errors, which stop the configuration
    /// being used, from warnings, which flag a potential problem. `fs` answers
    /// what is at each directory path.
    #[must_use]
    pub fn validate(&self, fs: &impl FileSystem) -> ValidationResult {
        let mut issues = Vec::new();

        if let Some(issue) = validate_environment(self.environment.as_deref()) {
            issues.push(issue);
        }

        issues.extend(validate_package_directory(
            fs,
            self.package_directory.as_deref(),
        ));

        // An unset directory setting is checked at the default the commands use,
        // since they read it there.
        match super::setting_path(self.dotfiles_directory.as_deref()) {
            Some(path) => issues.extend(
                validate_directory_path(fs, "dotfiles_directory", path, Unresolved::Tolerated)
                    .map_or_else(Some, |path| dotfiles_directory_issue(fs, &path, true)),
            ),
            None => {
                if let Some(default) = self.default_dotfiles_directory_for_validation(fs)
                    && default.is_absolute()
                {
                    issues.extend(dotfiles_directory_issue(fs, &default, false));
                }
            }
        }

        match super::setting_path(self.state_directory.as_deref()) {
            // A relative path is reported as one, and not loaded from as well.
            Some(path) => issues.extend(
                validate_directory_path(fs, "state_directory", path, Unresolved::Refused)
                    .map_or_else(Some, |path| deploy_state_issue(fs, Some(&path))),
            ),
            None => issues.extend(deploy_state_issue(fs, None)),
        }

        if let Some(issue) = validate_command_timeout(self.command_timeout) {
            issues.push(issue);
        }

        ValidationResult {
            issues: issues.into(),
        }
    }

    // The default beside the package directory. `None` when the package
    // directory is unset or its `~` cannot be resolved, which is reported on its
    // own.
    fn default_dotfiles_directory_for_validation(&self, fs: &impl FileSystem) -> Option<PathBuf> {
        let package_directory = super::setting_path(self.package_directory.as_deref())?;
        let expanded = super::expand_setting(fs, package_directory).ok()?;
        Some(super::default_dotfiles_directory(&expanded))
    }
}

impl super::diagnostics::LoadedConfig {
    /// Validate the settings **and** report anything in the file selfie ignored.
    ///
    /// Ignored keys are warnings rather than errors: the file still describes a
    /// usable configuration, but it is not valid. `fs` answers what is at each
    /// directory path.
    #[must_use]
    pub fn validate(&self, fs: &impl FileSystem) -> ValidationResult {
        let mut result = self.config().validate(fs);

        let mut issues = result.issues.all_issues().to_vec();
        issues.extend(self.ignored_keys().iter().map(|ignored| {
            // `Advisory`, not `InvalidValue`: an ignored key is not a bad value,
            // and every other category names a kind of mistake. The level stays
            // `warning` so a file carrying one is not reported as valid.
            ValidationIssue::warning(
                ValidationErrorCategory::Advisory,
                ignored.key(),
                ignored.message(),
                Some(&ignored.suggestion()),
            )
        }));

        result.issues = issues.into();
        result
    }
}

/// Errors that can occur during configuration validation
///
/// These errors represent specific validation failures that can be
/// programmatically handled or displayed to users.
#[derive(Error, Debug, PartialEq)]
pub enum ConfigValidationError {
    /// A required configuration field is empty or missing
    #[error("Empty field: {0}")]
    EmptyField(String),

    /// The package directory path is invalid or cannot be used
    #[error("Invalid package directory: {0}")]
    InvalidPackageDirectory(String),
}

/// Validate the environment field
///
/// Ensures the environment name is set and not empty, as it's required for
/// determining which package installation commands to use.
fn validate_environment(environment: Option<&str>) -> Option<ValidationIssue> {
    match environment {
        None => Some(missing_setting_issue("environment", "`environment: macos`")),
        Some(value) if value.trim().is_empty() => Some(ValidationIssue::error(
            ValidationErrorCategory::RequiredField,
            "environment",
            "The `environment` field exists, but has no value",
            Some("Set a value for `environment`. Ex. `environment: macos`"),
        )),
        Some(_) => None,
    }
}

/// The error for a required setting the file leaves out, where `example` is a
/// line that would set it.
fn missing_setting_issue(field_name: &str, example: &str) -> ValidationIssue {
    ValidationIssue::error(
        ValidationErrorCategory::RequiredField,
        field_name,
        crate::validation::IssueMessage::Text(format!("The `{field_name}` setting is missing")),
        Some(&format!("Add `{field_name}` to the file. Ex. {example}")),
    )
}

/// Validate the package directory path: it must be set, absolute after `~`
/// expansion, and a directory, as [`validate_directory_path`] reports.
fn validate_package_directory(
    fs: &impl FileSystem,
    package_directory: Option<&Path>,
) -> Vec<ValidationIssue> {
    let Some(package_directory) = package_directory else {
        return vec![missing_setting_issue(
            "package_directory",
            "`package_directory: ~/dev/selfie-packages`",
        )];
    };
    if super::setting_path(Some(package_directory)).is_none() {
        return vec![ValidationIssue::error(
            ValidationErrorCategory::RequiredField,
            "package_directory",
            "The `package_directory` field exists, but has no value",
            Some(
                "Set a value for `package_directory`. Ex. `package_directory: ~/dev/selfie-packages`",
            ),
        )];
    }

    validate_directory_path(
        fs,
        "package_directory",
        package_directory,
        Unresolved::Refused,
    )
    .map_or_else(Some, |path| package_directory_issue(fs, &path))
    .into_iter()
    .collect()
}

/// What a run does with a directory setting whose `~` it cannot resolve: it
/// keeps the path as written, which is relative.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unresolved {
    /// The reading commands refuse it.
    Refused,
    /// The reading commands carry on without what it holds.
    Tolerated,
}

/// Validate a directory path: `~` is expanded through `fs`, and the result must
/// be absolute. `unresolved` grades a `~` that cannot be resolved.
///
/// `Ok` carries the expanded path, for the caller to check what is there.
fn validate_directory_path(
    fs: &impl FileSystem,
    field_name: &str,
    path: &Path,
    unresolved: Unresolved,
) -> Result<PathBuf, ValidationIssue> {
    // The same expansion a run applies, which also says when the home directory
    // could not be found, where a run would keep the path as written.
    let expanded_path = match super::expand_setting(fs, path) {
        Ok(expanded) => expanded,
        Err(error) => {
            let message = crate::parts::Message::from(
                crate::parts::Parts::new()
                    .text(format!(
                        "The `{field_name}` path could not be checked: could not resolve ~: "
                    ))
                    .append(crate::parts::Composed::parts(&error)),
            );
            return Err(if unresolved == Unresolved::Tolerated {
                ValidationIssue::warning(
                    ValidationErrorCategory::Advisory,
                    field_name,
                    message.clone(),
                    None,
                )
            } else {
                ValidationIssue::error(
                    ValidationErrorCategory::PathFormat,
                    field_name,
                    message,
                    None,
                )
            });
        }
    };

    if !expanded_path.is_absolute() {
        return Err(ValidationIssue::error(
            ValidationErrorCategory::PathFormat,
            field_name,
            crate::validation::IssueMessage::Text(format!(
                "The `{field_name}` path is relative and cannot be resolved"
            )),
            Some("Provide an absolute path or use ~ for the home directory"),
        ));
    }

    Ok(expanded_path)
}

/// What to report about the package directory at `path`: an error whenever it
/// cannot be listed, since every command reading it fails.
fn package_directory_issue(fs: &impl FileSystem, path: &Path) -> Option<ValidationIssue> {
    // Listed the way the repository lists it, so the verdict is the one a
    // command reaches, `Unlistable` included. `spec create` alone carries on over
    // a missing directory, creating it, which is why the remedy is still offered.
    let error = list_spec_directory(fs, path).err()?;
    let suggestion = directory_suggestion(error.state());
    Some(ValidationIssue::of_directory(
        ValidationLevel::Error,
        "package_directory",
        DirectoryIssue::Listing {
            setting: "package_directory",
            error,
        },
        Some(&suggestion),
    ))
}

/// What to report about the standalone dotfiles directory at `path`, where
/// `configured` says whether the user named it: what the reading commands do
/// with it, as they decide it.
fn dotfiles_directory_issue(
    fs: &impl FileSystem,
    path: &Path,
    configured: bool,
) -> Option<ValidationIssue> {
    let error = list_spec_directory(fs, path).err()?;
    let check_it = directory_suggestion(error.state());
    let unlisted = UnlistedDotfilesDirectory::classify(error, configured);
    let refuses = unlisted.refuses_collection();
    let (issue, suggestion) = match unlisted {
        UnlistedDotfilesDirectory::OrdinarilyAbsent => return None,
        // The commands' own sentence already ends with the remedy, so only the
        // correction of a setting the user typed is suggested beside it.
        UnlistedDotfilesDirectory::Absent { path, reason } => (
            DirectoryIssue::Dotfiles(DotfilesDirectoryWarning::Absent { path, reason }),
            configured.then(|| "Correct the setting if the path is a typo".to_string()),
        ),
        UnlistedDotfilesDirectory::Unreadable(
            UnreadableDotfilesDirectory::Unlistable(error)
            | UnreadableDotfilesDirectory::Uncheckable(error),
        ) => (
            DirectoryIssue::Listing {
                setting: "dotfiles_directory",
                error,
            },
            Some(check_it),
        ),
    };
    let level = if refuses {
        ValidationLevel::Error
    } else {
        ValidationLevel::Warning
    };
    Some(ValidationIssue::of_directory(
        level,
        "dotfiles_directory",
        issue,
        suggestion.as_deref(),
    ))
}

/// What to do about a spec directory whose state is `state`.
fn directory_suggestion(state: &DirectoryState) -> String {
    match state {
        // The message offers the `mkdir -p` that creates an empty path.
        DirectoryState::Absent(AbsentReason::Empty) => {
            "Correct the setting if the path is a typo".to_string()
        }
        DirectoryState::Absent(AbsentReason::Occupied { .. }) => {
            "Provide a path to a directory, not a file".to_string()
        }
        DirectoryState::Absent(_) => "Update the path to name a directory".to_string(),
        DirectoryState::Directory | DirectoryState::Unlistable(_) | DirectoryState::Unknown(_) => {
            "Check the path and each directory above it".to_string()
        }
    }
}

/// What to report about the deploy state a run loads from `state_directory`,
/// or from the default location when that is `None`: the run's own verdict, in
/// its own words.
fn deploy_state_issue(
    fs: &impl FileSystem,
    state_directory: Option<&Path>,
) -> Option<ValidationIssue> {
    use crate::dotfile_service::state_file::{StateLoad, load_deploy_state};

    // The load a run makes, reading the file as well as classifying its
    // directory, so a mode 000 directory is caught by the read that refuses it.
    // Listing the directory instead would refuse a 0o300 one, which a run can
    // read the file from and write to.
    let failure = match load_deploy_state(fs, state_directory) {
        // The note is present only for a configured directory that is not there
        // yet, and already says when it cannot be created. A directory that cannot
        // be written into is a warning, not an error: a run that writes nothing is
        // not stopped by it, and one that writes anything stops before it does.
        StateLoad::Usable(loaded) => {
            let note = loaded
                .directory_warning()
                .map(|note| DeployStateNotice::Warning(note.clone()));
            return match loaded.creation_refusal() {
                Some(refusal) => Some(ValidationIssue::of_deploy_state(
                    ValidationLevel::Warning,
                    ValidationErrorCategory::PathFormat,
                    note.unwrap_or_else(|| DeployStateNotice::Failure(refusal.clone())),
                )),
                None => note.map(|note| {
                    ValidationIssue::of_deploy_state(
                        ValidationLevel::Info,
                        ValidationErrorCategory::Advisory,
                        note,
                    )
                }),
            };
        }
        StateLoad::Unusable(failure) => failure,
    };
    // An error, because every command that records a deploy refuses it.
    Some(ValidationIssue::of_deploy_state(
        ValidationLevel::Error,
        ValidationErrorCategory::PathFormat,
        DeployStateNotice::Failure(failure),
    ))
}

/// Validate the command timeout value
///
/// Warns if the timeout exceeds the recommended maximum.
fn validate_command_timeout(timeout: Option<NonZeroU64>) -> Option<ValidationIssue> {
    let timeout = timeout?;
    (timeout.get() > MAX_RECOMMENDED_TIMEOUT_SECS).then(|| {
        ValidationIssue::warning(
            ValidationErrorCategory::InvalidValue,
            "command_timeout",
            crate::validation::IssueMessage::Text(format!(
                "Command timeout is {} seconds, which exceeds the recommended maximum of {MAX_RECOMMENDED_TIMEOUT_SECS} seconds",
                timeout.get()
            )),
            Some(&format!(
                "Consider lowering `command_timeout` to {MAX_RECOMMENDED_TIMEOUT_SECS} or less"
            )),
        )
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::config::{ConfigFile, SelfieConfig, SelfieConfigBuilder};
    use crate::validation::ValidationErrorCategory;

    // Every directory the port calls a directory lists, empty.
    fn listable(fs: &mut crate::fs::MockFileSystem) {
        fs.expect_list_directory().returning(|_| Ok(Vec::new()));
    }

    // No deploy state has been written yet, which a run loads as an empty one,
    // in a directory that accepts the first write.
    fn no_deploy_state(fs: &mut crate::fs::MockFileSystem) {
        fs.mock_creatable_directories();
        fs.expect_irregular_target_refusal().returning(|_| None);
        fs.expect_read_file().returning(|_| {
            Err(crate::fs::FileSystemError::IoError(
                std::io::Error::from(std::io::ErrorKind::NotFound).into(),
            ))
        });
    }

    // The file that would name exactly what `config` holds, so the fixtures below
    // can keep using the builder.
    fn as_file(config: &SelfieConfig) -> ConfigFile {
        ConfigFile {
            environment: Some(config.environment.clone()),
            package_directory: Some(config.package_directory.clone()),
            dotfiles_directory: config.dotfiles_directory.clone(),
            state_directory: config.state_directory.clone(),
            command_timeout: Some(config.command_timeout),
            stop_on_error: Some(config.stop_on_error),
            max_concurrency: Some(config.max_concurrency),
        }
    }

    use super::ConfigValidationError;

    // --- validate_environment tests ---

    #[test]
    fn valid_environment_passes() {
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let env_issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "environment")
            .collect();

        assert!(env_issues.is_empty());
    }

    #[test]
    fn empty_environment_produces_error() {
        let config = SelfieConfigBuilder::default()
            .environment("")
            .package_directory("/tmp")
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let env_issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "environment")
            .collect();

        assert_eq!(env_issues.len(), 1);
        assert_eq!(
            env_issues[0].category,
            ValidationErrorCategory::RequiredField
        );
    }

    // A file may leave a required setting to a flag, but `config validate`
    // reports the file, so the gap is an error there.
    #[test]
    fn a_missing_environment_is_an_error() {
        let file = ConfigFile {
            package_directory: Some(PathBuf::from("/tmp")),
            ..ConfigFile::default()
        };

        let result = file.validate(&crate::fs::RealFileSystem);
        let env_issues: Vec<_> = result
            .issues()
            .errors()
            .into_iter()
            .filter(|i| i.field == "environment")
            .collect();

        assert_eq!(env_issues.len(), 1, "{:?}", result.issues());
        assert_eq!(
            env_issues[0].category,
            ValidationErrorCategory::RequiredField
        );
        assert!(
            env_issues[0].message().contains("is missing"),
            "{:?}",
            env_issues[0]
        );
    }

    // --- validate_package_directory tests ---

    #[test]
    fn valid_absolute_directory_passes() {
        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory("/tmp")
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let dir_issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "package_directory")
            .collect();

        assert!(dir_issues.is_empty());
    }

    #[test]
    fn empty_package_directory_produces_error() {
        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory("")
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let dir_issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "package_directory")
            .collect();

        // Empty path produces RequiredField error (and also PathFormat since "" is not absolute)
        let required: Vec<_> = dir_issues
            .iter()
            .filter(|i| i.category == ValidationErrorCategory::RequiredField)
            .collect();
        assert_eq!(required.len(), 1);
    }

    // Whitespace names no directory, so it is as empty as nothing, not relative.
    #[test]
    fn whitespace_package_directory_produces_error() {
        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory("  ")
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let dir_issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "package_directory")
            .cloned()
            .collect();

        assert_eq!(dir_issues.len(), 1, "{dir_issues:?}");
        assert_eq!(
            dir_issues[0].category,
            ValidationErrorCategory::RequiredField
        );
    }

    #[test]
    fn relative_package_directory_produces_error() {
        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory("packages")
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let path_issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| {
                i.field == "package_directory" && i.category == ValidationErrorCategory::PathFormat
            })
            .collect();

        assert_eq!(path_issues.len(), 1);
        assert!(path_issues[0].message().contains("relative"));
    }

    #[test]
    fn tilde_package_directory_passes() {
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("~/packages")
            .build();
        let mut fs = crate::fs::MockFileSystem::default();
        fs.expect_expand_path()
            .returning(|_| Ok(PathBuf::from("/home/me")));
        fs.expect_directory_state()
            .withf(|path| path == std::path::Path::new("/home/me/packages"))
            .returning(|_| crate::fs::DirectoryState::Directory);
        fs.expect_directory_state()
            .returning(|_| crate::fs::DirectoryState::Absent(crate::fs::AbsentReason::Empty));
        listable(&mut fs);
        no_deploy_state(&mut fs);

        let result = as_file(&config).validate(&fs);
        let dir_errors: Vec<_> = result
            .issues()
            .errors()
            .into_iter()
            .filter(|i| i.field == "package_directory")
            .collect();

        assert!(dir_errors.is_empty());
    }

    // Every command that reads the package directory fails without it, so a
    // missing one is an error, with the remedy offered.
    #[test]
    fn nonexistent_package_directory_produces_error() {
        let tmp = tempfile::tempdir().unwrap();
        let nonexistent = tmp.path().join("does-not-exist");

        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory(&nonexistent)
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let errors: Vec<_> = result
            .issues()
            .errors()
            .into_iter()
            .filter(|i| i.field == "package_directory")
            .collect();

        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].category, ValidationErrorCategory::PathFormat);
        // The message offers the command, as a part the CLI notes, and the
        // suggestion only the correction.
        assert!(
            errors[0]
                .message()
                .contains("does not exist. Create it with: mkdir -p --")
        );
        assert_eq!(
            errors[0].suggestion.as_deref(),
            Some("Correct the setting if the path is a typo"),
            "{:?}",
            errors[0]
        );
    }

    // A state directory below one that may not be searched is reported as a run
    // refuses it, naming the directory to fix.
    #[test]
    fn a_state_directory_below_an_unsearchable_one_names_that_one() {
        let tmp = tempfile::tempdir().unwrap();
        let packages = tmp.path().join("packages");
        std::fs::create_dir(&packages).unwrap();
        let locked = test_common::LockedDir::create(&tmp.path().join("locked"), 0o600);
        let state = locked.path().join("state");
        if !locked.refuses_search() {
            eprintln!("SKIP: this user can search a 0o600 directory");
            return;
        }
        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory(&packages)
            .state_directory(state)
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);

        let issue = result
            .issues()
            .errors()
            .into_iter()
            .find(|i| i.field == "state_directory")
            .expect("an error about the state directory");
        let message = issue.message().to_string();
        assert!(
            message.contains(&format!(
                "selfie cannot search '{}'",
                locked.path().display()
            )),
            "{message}"
        );
    }

    #[test]
    fn file_path_as_package_directory_produces_error() {
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("not-a-dir.txt");
        std::fs::write(&file_path, "").unwrap();

        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory(&file_path)
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let errors: Vec<_> = result
            .issues()
            .errors()
            .into_iter()
            .filter(|i| i.field == "package_directory")
            .collect();

        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].category, ValidationErrorCategory::PathFormat);
        assert!(errors[0].message().contains("not a directory"));
    }

    // --- validate_dotfiles_directory tests ---

    #[test]
    fn dotfiles_directory_none_produces_no_issues() {
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "dotfiles_directory")
            .collect();

        assert!(issues.is_empty());
    }

    #[test]
    fn dotfiles_directory_relative_produces_error() {
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .dotfiles_directory(PathBuf::from("relative/dotfiles"))
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let errors: Vec<_> = result
            .issues()
            .errors()
            .into_iter()
            .filter(|i| i.field == "dotfiles_directory")
            .collect();

        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].category, ValidationErrorCategory::PathFormat);
    }

    #[test]
    fn dotfiles_directory_absolute_existing_produces_no_issues() {
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .dotfiles_directory(PathBuf::from("/tmp"))
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "dotfiles_directory")
            .collect();

        assert!(issues.is_empty());
    }

    #[test]
    fn dotfiles_directory_absolute_nonexistent_produces_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let nonexistent = tmp.path().join("does-not-exist");

        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .dotfiles_directory(nonexistent)
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let warnings: Vec<_> = result
            .issues()
            .warnings()
            .into_iter()
            .filter(|i| i.field == "dotfiles_directory")
            .collect();

        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].category, ValidationErrorCategory::PathFormat);
        assert!(warnings[0].message().contains("does not exist"));
    }

    // An empty value is unset, as it is to a run, so the default is checked.
    #[test]
    fn dotfiles_directory_empty_takes_the_default() {
        // A file at the default, so checking it is visible as a row.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("packages")).unwrap();
        std::fs::write(dir.path().join("dotfiles"), "not a directory").unwrap();
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory(dir.path().join("packages"))
            .dotfiles_directory(PathBuf::from(""))
            .state_directory(dir.path().join("state"))
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "dotfiles_directory")
            .cloned()
            .collect();

        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_ne!(issues[0].category, ValidationErrorCategory::RequiredField);
        assert!(
            issues[0]
                .message()
                .contains(&dir.path().join("dotfiles").display().to_string()),
            "{issues:?}"
        );
    }

    #[test]
    fn dotfiles_directory_tilde_produces_no_error() {
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .dotfiles_directory(PathBuf::from("~/dotfiles"))
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let errors: Vec<_> = result
            .issues()
            .errors()
            .into_iter()
            .filter(|i| i.field == "dotfiles_directory")
            .collect();

        assert!(errors.is_empty());
    }

    // --- validate_state_directory tests ---

    #[test]
    fn state_directory_none_produces_no_issues() {
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "state_directory")
            .collect();

        assert!(issues.is_empty());
    }

    #[test]
    fn state_directory_relative_produces_error() {
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .state_directory(PathBuf::from("relative/state"))
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let errors: Vec<_> = result
            .issues()
            .errors()
            .into_iter()
            .filter(|i| i.field == "state_directory")
            .collect();

        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].category, ValidationErrorCategory::PathFormat);
    }

    #[test]
    fn state_directory_absolute_existing_produces_no_issues() {
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .state_directory(PathBuf::from("/tmp"))
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "state_directory")
            .collect();

        assert!(issues.is_empty());
    }

    // A missing state directory on the real file system is a note, not a
    // warning, and offers no `mkdir`, since selfie creates it on first use.
    #[test]
    fn state_directory_absolute_nonexistent_notes_that_it_is_not_there_yet() {
        let tmp = tempfile::tempdir().unwrap();
        let nonexistent = tmp.path().join("does-not-exist");

        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .state_directory(nonexistent)
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "state_directory")
            .collect();

        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].level, ValidationLevel::Info, "{issues:?}");
        assert_eq!(issues[0].category, ValidationErrorCategory::Advisory);
        assert!(issues[0].message().contains("not there yet"), "{issues:?}");
        assert!(!result.issues().has_warnings(), "{:?}", result.issues());
    }

    // An empty value is unset, as it is to a run, so the default is checked.
    #[test]
    fn state_directory_empty_takes_the_default() {
        // A file at the default under the home directory, so checking it is
        // visible as a row.
        let mut fs = crate::fs::MockFileSystem::default();
        fs.expect_expand_path()
            .withf(|path| path == std::path::Path::new("~"))
            .returning(|_| Ok(PathBuf::from("/home/me")));
        fs.expect_directory_state()
            .withf(|path| path == std::path::Path::new("/home/me/.local/state/selfie"))
            .returning(|_| {
                crate::fs::DirectoryState::Absent(crate::fs::AbsentReason::Occupied {
                    kind: "regular file",
                })
            });
        fs.expect_directory_state()
            .returning(|_| crate::fs::DirectoryState::Directory);
        fs.expect_list_directory().returning(|_| Ok(Vec::new()));
        fs.expect_irregular_target_refusal().returning(|_| None);
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/nowhere/packages")
            .state_directory(PathBuf::from(""))
            .build();

        let result = as_file(&config).validate(&fs);
        let issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "state_directory")
            .cloned()
            .collect();

        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_ne!(issues[0].category, ValidationErrorCategory::RequiredField);
        assert!(
            issues[0].message().contains("/home/me/.local/state/selfie"),
            "{issues:?}"
        );
    }

    // --- validate_command_timeout tests ---

    #[test]
    fn default_command_timeout_produces_no_issues() {
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "command_timeout")
            .collect();

        assert!(issues.is_empty());
    }

    #[test]
    fn command_timeout_at_600_produces_no_warning() {
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .command_timeout_unchecked(600)
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "command_timeout")
            .collect();

        assert!(issues.is_empty());
    }

    #[test]
    fn command_timeout_over_600_produces_warning() {
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .command_timeout_unchecked(601)
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        let warnings: Vec<_> = result
            .issues()
            .warnings()
            .into_iter()
            .filter(|i| i.field == "command_timeout")
            .collect();

        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].category, ValidationErrorCategory::InvalidValue);
    }

    // --- ConfigFile::validate() integration tests ---

    #[test]
    fn valid_config_has_no_issues() {
        // A state directory of its own, so the result does not depend on the
        // deploy state of the machine running the test.
        let state = tempfile::tempdir().unwrap();
        let config = SelfieConfigBuilder::default()
            .environment("macos")
            .package_directory("/tmp")
            .state_directory(state.path().to_path_buf())
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        assert!(!result.issues().has_issues());
        assert!(result.issues().is_valid());
    }

    #[test]
    fn invalid_config_collects_all_issues() {
        let config = SelfieConfigBuilder::default()
            .environment("")
            .package_directory("")
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        // At minimum: empty environment + empty package_directory + non-absolute path
        assert!(result.issues().has_errors());
        assert!(result.issues().all_issues().len() >= 2);

        let categories: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .map(|i| i.category)
            .collect();
        assert!(categories.contains(&ValidationErrorCategory::RequiredField));
    }

    // --- ConfigValidationError display tests ---

    #[test]
    fn error_display_formatting() {
        let empty = ConfigValidationError::EmptyField("environment".to_string());
        assert_eq!(empty.to_string(), "Empty field: environment");

        let invalid = ConfigValidationError::InvalidPackageDirectory("not absolute".to_string());
        assert_eq!(
            invalid.to_string(),
            "Invalid package directory: not absolute"
        );
    }

    // --- directory state, as the file system port reports it ---

    use crate::{
        fs::{AbsentReason, DirectoryState, MockFileSystem},
        validation::{ValidationIssue, ValidationLevel},
    };

    // The one issue `validate` reports for `field` when the port answers `state`
    // for every directory. The paths exist nowhere on disk, so a check that
    // asked the disk instead of the port would answer differently.
    fn directory_issue(field: &str, state: DirectoryState) -> Option<ValidationIssue> {
        let mut fs = MockFileSystem::default();
        fs.mock_directory_state(state);
        listable(&mut fs);
        no_deploy_state(&mut fs);
        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory("/nowhere/packages")
            .dotfiles_directory(PathBuf::from("/nowhere/dotfiles"))
            .state_directory(PathBuf::from("/nowhere/state"))
            .build();

        let result = as_file(&config).validate(&fs);
        let mut issues: Vec<_> = result
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == field)
            .cloned()
            .collect();
        assert!(issues.len() <= 1, "{issues:?}");
        issues.pop()
    }

    fn suggestion(issue: &ValidationIssue) -> &str {
        issue.suggestion.as_deref().unwrap_or_default()
    }

    fn dangling() -> DirectoryState {
        DirectoryState::Absent(AbsentReason::DanglingSymlink {
            points_to: Some(PathBuf::from("/gone")),
        })
    }

    fn unknown() -> DirectoryState {
        DirectoryState::Unknown(std::sync::Arc::new(std::io::Error::from(
            std::io::ErrorKind::PermissionDenied,
        )))
    }

    // The message of each directory issue, whole, for every state either
    // directory can be in.
    #[test]
    fn every_directory_issue_is_worded_as_pinned() {
        let states = || {
            [
                DirectoryState::Absent(AbsentReason::Empty),
                DirectoryState::Absent(AbsentReason::Occupied {
                    kind: "regular file",
                }),
                dangling(),
                DirectoryState::Absent(AbsentReason::ParentNotADirectory {
                    parent: PathBuf::from("/nowhere/file"),
                }),
                unknown(),
            ]
        };
        let mut shown = Vec::new();
        for field in ["package_directory", "dotfiles_directory"] {
            for state in states() {
                shown.push(
                    directory_issue(field, state)
                        .expect("an issue")
                        .message()
                        .into_owned(),
                );
            }
            shown.push(
                unlistable_issue(field)
                    .expect("an issue")
                    .message()
                    .into_owned(),
            );
        }

        let expected = [
            "The `package_directory` path /nowhere/packages does not exist. Create it with: mkdir -p -- /nowhere/packages",
            "The `package_directory` path /nowhere/packages is not a directory, it is a regular file",
            "The `package_directory` path /nowhere/packages is a symlink to nothing: it points at /gone",
            "The `package_directory` path /nowhere/packages is below /nowhere/file, which is not a directory",
            "The `package_directory` path /nowhere/packages could not be checked: permission denied",
            "The `package_directory` path /nowhere/packages could not be listed: IO error: permission denied",
            "Dotfiles directory /nowhere/dotfiles does not exist — standalone dotfiles will not be read. Create it with: mkdir -p -- /nowhere/dotfiles",
            "Dotfiles directory /nowhere/dotfiles is not a directory, it is a regular file — standalone dotfiles will not be read.",
            "Dotfiles directory /nowhere/dotfiles is a symlink to nothing: it points at /gone — standalone dotfiles will not be read.",
            "Dotfiles directory /nowhere/dotfiles is below /nowhere/file, which is not a directory — standalone dotfiles will not be read.",
            "The `dotfiles_directory` path /nowhere/dotfiles could not be checked: permission denied",
            "The `dotfiles_directory` path /nowhere/dotfiles could not be listed: IO error: permission denied",
        ];
        assert_eq!(shown.len(), expected.len(), "{shown:#?}");
        for (shown, expected) in shown.iter().zip(expected) {
            assert_eq!(shown, expected);
        }
    }

    #[test]
    fn a_directory_the_port_reports_is_not_an_issue() {
        assert!(directory_issue("dotfiles_directory", DirectoryState::Directory).is_none());
        assert!(directory_issue("state_directory", DirectoryState::Directory).is_none());
    }

    // No command can read specs from a file, and none can create the directory
    // over it, so the package directory's report is an error.
    #[test]
    fn a_package_directory_a_file_occupies_is_an_error() {
        let issue = directory_issue(
            "package_directory",
            DirectoryState::Absent(AbsentReason::Occupied {
                kind: "regular file",
            }),
        )
        .expect("an issue");

        assert_eq!(issue.level, ValidationLevel::Error);
        assert_eq!(issue.category, ValidationErrorCategory::PathFormat);
        assert!(
            issue.message().contains("it is a regular file"),
            "{issue:?}"
        );
    }

    // The reading commands warn about a file at the dotfiles directory and carry
    // on without standalone dotfiles, so this reports what they do.
    #[test]
    fn a_dotfiles_directory_a_file_occupies_is_a_warning() {
        let issue = directory_issue(
            "dotfiles_directory",
            DirectoryState::Absent(AbsentReason::Occupied {
                kind: "regular file",
            }),
        )
        .expect("an issue");

        assert_eq!(issue.level, ValidationLevel::Warning);
        assert!(
            issue.message().contains("it is a regular file"),
            "{issue:?}"
        );
        assert!(
            issue
                .message()
                .contains("standalone dotfiles will not be read"),
            "{issue:?}"
        );
    }

    // A dotfiles directory that is not there leaves a command without standalone
    // specs, which it warns about and carries on. Only an empty path is offered
    // `mkdir -p`, which fails against a dangling link.
    #[test]
    fn a_dangling_symlink_is_a_warning_naming_it_without_mkdir() {
        let issue = directory_issue("dotfiles_directory", dangling()).expect("an issue");

        assert_eq!(issue.level, ValidationLevel::Warning);
        assert!(issue.message().contains("symlink to nothing"), "{issue:?}");
        assert!(!suggestion(&issue).contains("mkdir"), "{issue:?}");
    }

    #[test]
    fn an_empty_path_is_a_warning_offering_the_correction_then_mkdir() {
        let issue = directory_issue(
            "dotfiles_directory",
            DirectoryState::Absent(AbsentReason::Empty),
        )
        .expect("an issue");

        assert_eq!(issue.level, ValidationLevel::Warning);
        assert_eq!(issue.category, ValidationErrorCategory::PathFormat);
        assert!(issue.message().contains("does not exist"), "{issue:?}");
        assert!(issue.message().contains("mkdir -p --"), "{issue:?}");
        // Said once, in the message: the suggestion adds only the correction.
        assert_eq!(
            suggestion(&issue),
            "Correct the setting if the path is a typo",
            "{issue:?}"
        );
    }

    // A path that could not be checked may hide standalone dotfiles, and the
    // reading commands refuse to go on without them. A loop is one such path.
    #[test]
    fn a_looping_dotfiles_directory_is_an_error() {
        let issue = directory_issue("dotfiles_directory", unknown()).expect("an issue");

        assert_eq!(issue.level, ValidationLevel::Error);
        assert!(
            issue.message().contains("could not be checked"),
            "{issue:?}"
        );
        assert_eq!(
            suggestion(&issue),
            "Check the path and each directory above it"
        );
    }

    // A directory whose entries cannot be read is found only by listing it, as
    // the commands do. The port calls it a directory.
    fn unlistable_issue(field: &str) -> Option<ValidationIssue> {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        no_deploy_state(&mut fs);
        fs.expect_list_directory().returning(|_| {
            Err(crate::fs::FileSystemError::IoError(
                std::io::Error::from(std::io::ErrorKind::PermissionDenied).into(),
            ))
        });
        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory("/nowhere/packages")
            .dotfiles_directory(PathBuf::from("/nowhere/dotfiles"))
            .state_directory(PathBuf::from("/nowhere/state"))
            .build();

        as_file(&config)
            .validate(&fs)
            .issues()
            .all_issues()
            .iter()
            .find(|i| i.field == field)
            .cloned()
    }

    #[test]
    fn an_unlistable_package_directory_is_an_error() {
        let issue = unlistable_issue("package_directory").expect("an issue");

        assert_eq!(issue.level, ValidationLevel::Error);
        assert!(issue.message().contains("could not be listed"), "{issue:?}");
    }

    #[test]
    fn an_unlistable_dotfiles_directory_is_an_error() {
        let issue = unlistable_issue("dotfiles_directory").expect("an issue");

        assert_eq!(issue.level, ValidationLevel::Error);
        assert!(issue.message().contains("could not be listed"), "{issue:?}");
    }

    // The state directory gets the verdict a run reaches over the same path. A
    // missing one is created on first use, so it is only a note that the path
    // may be a typo, in the run's own words.
    #[test]
    fn a_missing_state_directory_notes_that_it_is_not_there_yet() {
        let issue = directory_issue(
            "state_directory",
            DirectoryState::Absent(AbsentReason::Empty),
        )
        .expect("an issue");

        assert_eq!(issue.level, ValidationLevel::Info);
        assert_eq!(issue.category, ValidationErrorCategory::Advisory);
        assert!(issue.message().contains("is not there yet"), "{issue:?}");
        assert!(issue.message().contains("typo"), "{issue:?}");
        assert!(!suggestion(&issue).contains("mkdir"), "{issue:?}");
    }

    // A run refuses a state directory that anything else holds, or that it cannot
    // check, so the check of the configuration reports each as an error.
    #[test]
    fn a_state_directory_a_run_refuses_is_an_error() {
        for state in [
            dangling(),
            DirectoryState::Absent(AbsentReason::Occupied {
                kind: "regular file",
            }),
            DirectoryState::Absent(AbsentReason::ParentNotADirectory {
                parent: PathBuf::from("/nowhere"),
            }),
            unknown(),
        ] {
            let issue = directory_issue("state_directory", state).expect("an issue");

            assert_eq!(issue.level, ValidationLevel::Error, "{issue:?}");
            assert!(
                issue.message().contains("Cannot use the deploy state"),
                "{issue:?}"
            );
        }
    }

    // `~` is expanded through the port, the way the loader expands it.
    #[test]
    fn a_leading_tilde_is_expanded_through_the_port() {
        let mut fs = MockFileSystem::default();
        fs.mock_expand_path("~", "/home/me");
        fs.expect_directory_state()
            .withf(|path| path == std::path::Path::new("/home/me/dotfiles"))
            .returning(|_| DirectoryState::Directory);
        fs.expect_directory_state()
            .returning(|_| DirectoryState::Directory);
        listable(&mut fs);
        no_deploy_state(&mut fs);
        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory("/nowhere/packages")
            .dotfiles_directory(PathBuf::from("~/dotfiles"))
            .state_directory(PathBuf::from("/nowhere/state"))
            .build();

        let result = as_file(&config).validate(&fs);

        assert!(
            result
                .issues()
                .all_issues()
                .iter()
                .all(|i| i.field != "dotfiles_directory"),
            "{:?}",
            result.issues()
        );
    }

    // Only `~` and `~/` are the home directory. `~user` and `~typo` are left as
    // written, and so are relative. The mock has no expansion, so asking it would
    // fail the test.
    #[test]
    fn a_tilde_naming_a_user_or_a_typo_is_relative() {
        for setting in ["~user/dotfiles", "~typo"] {
            let mut fs = MockFileSystem::default();
            fs.mock_directories_exist();
            listable(&mut fs);
            no_deploy_state(&mut fs);
            let config = SelfieConfigBuilder::default()
                .environment("linux")
                .package_directory("/nowhere/packages")
                .dotfiles_directory(PathBuf::from(setting))
                .state_directory(PathBuf::from("/nowhere/state"))
                .build();

            let result = as_file(&config).validate(&fs);

            assert!(
                result
                    .issues()
                    .errors()
                    .iter()
                    .any(|i| i.field == "dotfiles_directory" && i.message().contains("relative")),
                "{setting}: {:?}",
                result.issues()
            );
        }
    }

    // A home directory selfie cannot resolve says nothing about the setting, so
    // it is reported as a warning rather than as a relative path.
    #[test]
    fn a_home_directory_that_cannot_be_resolved_is_a_warning() {
        let mut fs = MockFileSystem::default();
        fs.expect_expand_path()
            .returning(|_| Err(crate::fs::FileSystemError::HomeDirNotFound));
        fs.mock_directories_exist();
        listable(&mut fs);
        no_deploy_state(&mut fs);
        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory("/nowhere/packages")
            .dotfiles_directory(PathBuf::from("~/dotfiles"))
            .state_directory(PathBuf::from("/nowhere/state"))
            .build();

        let result = as_file(&config).validate(&fs);

        let issue = result
            .issues()
            .all_issues()
            .iter()
            .find(|i| i.field == "dotfiles_directory")
            .expect("an issue");
        assert_eq!(issue.level, ValidationLevel::Warning);
        assert!(issue.message().contains("could not resolve ~"), "{issue:?}");
    }

    // A run keeps a `~` it cannot resolve as written and refuses the relative
    // path that leaves, so validate reports an error there too.
    #[test]
    fn a_state_directory_whose_home_cannot_be_resolved_is_an_error() {
        let mut fs = MockFileSystem::default();
        fs.expect_expand_path()
            .returning(|_| Err(crate::fs::FileSystemError::HomeDirNotFound));
        fs.mock_directories_exist();
        listable(&mut fs);
        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory("/nowhere/packages")
            .state_directory(PathBuf::from("~/state"))
            .build();

        let result = as_file(&config).validate(&fs);

        let issue = result
            .issues()
            .all_issues()
            .iter()
            .find(|i| i.field == "state_directory")
            .expect("an issue");
        assert_eq!(issue.level, ValidationLevel::Error, "{issue:?}");
        assert!(issue.message().contains("could not resolve ~"), "{issue:?}");
    }

    #[test]
    fn a_relative_state_directory_is_an_error() {
        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory("/tmp")
            .state_directory(PathBuf::from("state"))
            .build();

        let result = as_file(&config).validate(&crate::fs::RealFileSystem);
        assert!(
            result
                .issues()
                .errors()
                .iter()
                .any(|i| i.field == "state_directory"),
            "{:?}",
            result.issues()
        );
    }

    // An unset directory setting is checked at the default the commands read,
    // so what is wrong there is reported as for a configured path. Nothing at an
    // unset default is the ordinary state and is not reported.
    fn default_directory_issues(
        dotfiles_default: DirectoryState,
        state_default: DirectoryState,
    ) -> Vec<ValidationIssue> {
        let mut fs = MockFileSystem::default();
        fs.expect_expand_path()
            .withf(|path| path == std::path::Path::new("~"))
            .returning(|_| Ok(PathBuf::from("/home/me")));
        fs.expect_directory_state()
            .withf(|path| path == std::path::Path::new("/nowhere/dotfiles"))
            .returning(move |_| dotfiles_default.clone());
        fs.expect_directory_state()
            .withf(|path| path == std::path::Path::new("/home/me/.local/state/selfie"))
            .returning(move |_| state_default.clone());
        fs.mock_directories_exist();
        listable(&mut fs);
        no_deploy_state(&mut fs);
        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory("/nowhere/packages")
            .build();

        as_file(&config)
            .validate(&fs)
            .issues()
            .all_issues()
            .iter()
            .filter(|i| i.field == "dotfiles_directory" || i.field == "state_directory")
            .cloned()
            .collect()
    }

    #[test]
    fn a_file_at_the_default_dotfiles_directory_is_reported() {
        let issues = default_directory_issues(
            DirectoryState::Absent(AbsentReason::Occupied {
                kind: "regular file",
            }),
            DirectoryState::Directory,
        );

        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].field, "dotfiles_directory");
        assert_eq!(issues[0].level, ValidationLevel::Warning);
        assert!(
            issues[0].message().contains("/nowhere/dotfiles"),
            "{issues:?}"
        );
    }

    #[test]
    fn a_dangling_link_at_the_default_state_directory_is_an_error() {
        let issues = default_directory_issues(DirectoryState::Directory, dangling());

        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].field, "state_directory");
        assert_eq!(issues[0].level, ValidationLevel::Error);
        assert!(
            issues[0].message().contains("Cannot use the deploy state"),
            "{issues:?}"
        );
    }

    #[test]
    fn missing_unset_defaults_are_not_reported() {
        let issues = default_directory_issues(
            DirectoryState::Absent(AbsentReason::Empty),
            DirectoryState::Absent(AbsentReason::Empty),
        );

        assert!(issues.is_empty(), "{issues:?}");
    }

    // A run with no home directory has nowhere to put the default state and
    // refuses, so validate reports it as an error.
    #[test]
    fn a_default_state_directory_that_cannot_be_located_is_an_error() {
        let mut fs = MockFileSystem::default();
        fs.expect_expand_path()
            .returning(|_| Err(crate::fs::FileSystemError::HomeDirNotFound));
        fs.mock_directories_exist();
        listable(&mut fs);
        let config = SelfieConfigBuilder::default()
            .environment("linux")
            .package_directory("/nowhere/packages")
            .build();

        let result = as_file(&config).validate(&fs);

        let issue = result
            .issues()
            .all_issues()
            .iter()
            .find(|i| i.field == "state_directory")
            .cloned()
            .expect("an issue");
        assert_eq!(issue.level, ValidationLevel::Error, "{issue:?}");
        assert!(issue.message().contains("Cannot locate"), "{issue:?}");
    }

    // --- the deploy state a run loads, on a real file system ---

    // The one `state_directory` issue for a file naming `state` as its state
    // directory, with a package directory that exists.
    fn state_issue(state: &std::path::Path) -> Option<ValidationIssue> {
        let packages = tempfile::tempdir().unwrap();
        let file = ConfigFile {
            environment: Some("linux".to_string()),
            package_directory: Some(packages.path().to_path_buf()),
            dotfiles_directory: Some(packages.path().to_path_buf()),
            state_directory: Some(state.to_path_buf()),
            ..ConfigFile::default()
        };
        file.validate(&crate::fs::RealFileSystem)
            .issues()
            .all_issues()
            .iter()
            .find(|i| i.field == "state_directory")
            .cloned()
    }

    fn with_mode(path: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    // A run refuses a state directory it cannot read the state file from, so
    // the check of the configuration does too. An lstat alone calls it a
    // directory in use.
    #[test]
    fn a_mode_000_state_directory_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::write(state.join("deploy-state.yml"), "deployed: {}\n").unwrap();
        with_mode(&state, 0o000);
        // Root reads through a 0o000 directory, so the case cannot be built.
        if std::fs::read_to_string(state.join("deploy-state.yml")).is_ok() {
            with_mode(&state, 0o755);
            eprintln!("SKIP: this user can read through a 0o000 directory");
            return;
        }

        let issue = state_issue(&state);
        with_mode(&state, 0o755);

        let issue = issue.expect("an issue");
        assert_eq!(issue.level, ValidationLevel::Error, "{issue:?}");
        assert!(
            issue.message().contains("Cannot read deploy state"),
            "{issue:?}"
        );
    }

    // The control: a directory selfie can write into and read the state file
    // from, but cannot list. A run uses it, so it is no issue, which a check by
    // listing would get wrong.
    #[test]
    fn a_write_only_state_directory_is_clean() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::write(state.join("deploy-state.yml"), "deployed: {}\n").unwrap();
        with_mode(&state, 0o300);
        // The premise: listing fails while the file still reads.
        let listing_fails = std::fs::read_dir(&state).is_err();
        let file_reads = std::fs::read_to_string(state.join("deploy-state.yml")).is_ok();

        let issue = state_issue(&state);
        with_mode(&state, 0o755);

        if !listing_fails {
            eprintln!("SKIP: this user can list a 0o300 directory");
            return;
        }
        assert!(
            file_reads,
            "the premise: the state file reads through 0o300"
        );
        assert!(issue.is_none(), "{issue:?}");
    }

    #[test]
    fn a_corrupt_deploy_state_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("deploy-state.yml"), "deployed: [\n").unwrap();

        let issue = state_issue(dir.path()).expect("an issue");

        assert_eq!(issue.level, ValidationLevel::Error, "{issue:?}");
        assert!(
            issue.message().contains("Cannot parse deploy state"),
            "{issue:?}"
        );
    }

    #[test]
    fn an_empty_deploy_state_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("deploy-state.yml"), "").unwrap();

        let issue = state_issue(dir.path()).expect("an issue");

        assert_eq!(issue.level, ValidationLevel::Error, "{issue:?}");
        assert!(issue.message().contains("is empty"), "{issue:?}");
    }

    // Its control: a state that loads is no issue.
    #[test]
    fn a_readable_deploy_state_is_clean() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("deploy-state.yml"), "deployed: {}\n").unwrap();

        let issue = state_issue(dir.path());
        assert!(issue.is_none(), "{issue:?}");
    }

    // apply stops before its first write over a state directory that will not
    // take a new file, and a run that writes nothing is not stopped, so validate
    // warns about it.
    #[test]
    fn a_state_directory_that_refuses_new_files_is_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::write(state.join("deploy-state.yml"), "deployed: {}\n").unwrap();
        let locked = test_common::LockedDir::create(&state, 0o500);
        if !locked.refuses_new_files() {
            eprintln!("SKIP: this user can write into a 0o500 directory");
            return;
        }

        let issue = state_issue(&state).expect("an issue");

        assert_eq!(issue.level, ValidationLevel::Warning, "{issue:?}");
        assert!(
            issue.message().contains("does not accept a new file"),
            "{issue:?}"
        );
    }

    // A state directory that is not there yet, whose parent will not take it: the
    // first write would fail, so this is a warning, and the note that selfie
    // creates the directory is not given.
    #[test]
    fn a_state_directory_that_cannot_be_created_is_a_warning_and_not_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let locked = test_common::LockedDir::create(&dir.path().join("locked"), 0o500);
        if !locked.refuses_new_files() {
            eprintln!("SKIP: this user can write into a 0o500 directory");
            return;
        }

        let issue = state_issue(&locked.path().join("state")).expect("an issue");

        assert_eq!(issue.level, ValidationLevel::Warning, "{issue:?}");
        assert!(
            issue.message().contains("cannot create it under") && issue.message().contains("typo"),
            "{issue:?}"
        );
        assert!(
            !issue.message().contains("creates it on the first write"),
            "{issue:?}"
        );
    }

    // Its control: a state directory that is not there yet, under a parent that
    // takes it, is the note and nothing more.
    #[test]
    fn a_state_directory_that_can_be_created_is_only_a_note() {
        let dir = tempfile::tempdir().unwrap();

        let issue = state_issue(&dir.path().join("state")).expect("the note");

        assert_eq!(issue.level, ValidationLevel::Info, "{issue:?}");
        assert!(
            issue.message().contains("creates it on the first write"),
            "{issue:?}"
        );
    }
}
