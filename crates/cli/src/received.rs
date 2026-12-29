//! What the CLI shows of the values it receives from the library, each field
//! as the kind it is.
//!
//! The library hands the CLI plain strings. Each view here maps the fields a
//! command shows to their kinds, so a handler reads a [`Name`], a [`Prose`] or
//! a [`DisplayPath`](crate::terminal_text::DisplayPath) and never formats the
//! raw field. A library value's own sentence, its `Display`, is [`sentence`].
//! An event's fields follow the same rules where the event is handled: a name
//! is a `Name`, a path a `DisplayPath`, and a sentence [`sentence`].

use std::fmt::Display;

use selfie::config::ConfigLoadError;
use selfie::fs::FileMode;
use selfie::package::event::{
    CheckResult, CheckResultData, DependencyStatus, DriftType, EnvironmentStatus,
    EnvironmentStatusData, InstalledByResult, InstalledByResultData, ModeDifference, OperationInfo,
    PackageInfoData, PendingUntil, RefusedSpec, SkipReason, SpecListItem, SpecUse, Uncreatable,
    ValidationIssueData, ValidationResultData,
};
use selfie::package::event::{OperationFailure, OperationSuccess, UncheckedSource, UnknownStatus};
use selfie::package::port::{PackageParseError, PackageParseKind};
use selfie::parts::without_final_line_breaks;
use selfie::sync_service::port::PackageValidationIssue;
use selfie::validation::{ValidationIssue, ValidationLevel};
use selfie::yaml::SourceLocation;

use crate::display_manager::Suggestion;
use crate::terminal_text::{Command, DisplayPath, Name, Output, Prose, Shown, lit, shown};

pub(crate) use crate::sentence::{composed, deploy_command, message, sentence, suggested};

/// `first`, or `second` when `first` is blank, as a tool's output; `None` when
/// both are blank.
fn first_output(first: &str, second: &str) -> Option<Output> {
    [first, second]
        .into_iter()
        .find(|text| !text.trim().is_empty())
        .map(Output::new)
}

/// Where in a file an issue is, as a table cell shows it.
pub(crate) fn location(at: Option<SourceLocation>) -> Option<Name> {
    at.map(|at| Name::new(&at.to_string()))
}

// Shows a command a spec runs as its author wrote it, less the line breaks a
// YAML block scalar leaves at its end, which would show as empty lines under
// it. The blank lines inside it stay, since a heredoc may need them. The breaks
// are removed from the raw text, since the escape shows a `\r` as text and a
// `\r\n` then no longer reads as a line break.
fn command(text: Option<&str>) -> Option<Command> {
    text.map(|text| Command::written(without_final_line_breaks(text)))
}

/// An operation, as a run's header and its error summary name it.
pub(crate) struct Operation {
    pub(crate) package: Name,
    pub(crate) environment: Name,
    /// What it is, such as "package install".
    pub(crate) kind: Prose,
}

impl From<&OperationInfo> for Operation {
    fn from(data: &OperationInfo) -> Self {
        Self {
            package: Name::new(&data.package_name),
            environment: Name::new(&data.environment),
            kind: sentence(data.operation_type),
        }
    }
}

/// A check's result, as a command shows it.
pub(crate) struct Check {
    pub(crate) package: Name,
    pub(crate) environment: Name,
    pub(crate) command: Option<Command>,
    pub(crate) answer: CheckAnswer,
}

/// What a check answered.
pub(crate) enum CheckAnswer {
    /// Installed, with what the check printed: stdout, or stderr when stdout
    /// is blank.
    Installed { output: Option<Output> },
    /// Not installed, with what the check printed: stderr, or stdout when
    /// stderr is blank; and its exit code.
    NotInstalled {
        output: Option<Output>,
        exit_code: Option<i32>,
    },
    /// No answer: no check command, or the check could not run.
    None,
}

impl From<&CheckResultData> for Check {
    fn from(data: &CheckResultData) -> Self {
        let answer = match &data.result {
            CheckResult::Success { stdout, stderr } => CheckAnswer::Installed {
                output: first_output(stdout.as_str(), stderr.as_str()),
            },
            CheckResult::Failed {
                stdout,
                stderr,
                exit_code,
            } => CheckAnswer::NotInstalled {
                output: first_output(stderr.as_str(), stdout.as_str()),
                exit_code: *exit_code,
            },
            CheckResult::NoCheckCommand | CheckResult::CouldNotRun(_) => CheckAnswer::None,
        };
        Self {
            package: Name::new(&data.package_name),
            environment: Name::new(&data.environment),
            command: command(data.check_command.as_deref()),
            answer,
        }
    }
}

/// An installed-by check's result, as a command shows it.
pub(crate) struct InstalledBy {
    pub(crate) package: Name,
    pub(crate) environment: Name,
    pub(crate) command: Option<Command>,
    pub(crate) finding: InstalledByFinding,
}

/// What an installed-by check found.
pub(crate) enum InstalledByFinding {
    Clean {
        installed_by: Vec<Name>,
    },
    Conflicts {
        installed_by: Vec<Name>,
        expected: Vec<Name>,
        /// The installers the spec does not expect.
        unexpected: Vec<Name>,
    },
    NotInstalled,
    NoInstalledByCommand,
    /// The installed-by command failed, with what it printed, or could not run, with why.
    Error(Shown),
}

fn names(texts: &[impl AsRef<str>]) -> Vec<Name> {
    texts.iter().map(|text| Name::new(text.as_ref())).collect()
}

impl From<&InstalledByResultData> for InstalledBy {
    fn from(data: &InstalledByResultData) -> Self {
        let finding = match &data.result {
            InstalledByResult::Clean { installed_by } => InstalledByFinding::Clean {
                installed_by: names(installed_by),
            },
            InstalledByResult::Conflicts {
                installed_by,
                expected,
            } => InstalledByFinding::Conflicts {
                installed_by: names(installed_by),
                expected: names(expected),
                unexpected: installed_by
                    .iter()
                    .map(AsRef::as_ref)
                    .filter(|installer| {
                        !InstalledByResult::is_expected_installer(installer, expected)
                    })
                    .map(Name::new)
                    .collect(),
            },
            InstalledByResult::NotInstalled => InstalledByFinding::NotInstalled,
            InstalledByResult::NoInstalledByCommand => InstalledByFinding::NoInstalledByCommand,
            InstalledByResult::Error(error) => InstalledByFinding::Error(composed(error)),
            InstalledByResult::Unconfigured(message) => {
                InstalledByFinding::Error(composed(message))
            }
            // selfie's sentence naming the command, so prose: a carriage return
            // or an escape sequence in the command shows as an escape, where a
            // tool's output would keep only what follows the last return.
            InstalledByResult::CouldNotRun(failure) => InstalledByFinding::Error(composed(failure)),
        };
        Self {
            package: Name::new(&data.package_name),
            environment: Name::new(&data.environment),
            command: command(data.installed_by_command.as_deref()),
            finding,
        }
    }
}

/// A spec's validation result, as a command shows it.
pub(crate) struct Validation {
    /// The spec's name, with its file for one selfie does not use: the package
    /// spec that keeps it out of use has the same name.
    pub(crate) package: Shown,
    pub(crate) environment: Name,
}

impl From<&ValidationResultData> for Validation {
    fn from(data: &ValidationResultData) -> Self {
        Self {
            package: match data.spec_use {
                SpecUse::Used => Name::new(&data.package_name).into(),
                SpecUse::SetAside => shown!(
                    "{} ({})",
                    Name::new(&data.package_name),
                    DisplayPath::of(&data.path)
                ),
            },
            environment: Name::new(&data.environment),
        }
    }
}

/// One validation issue, as a command shows it.
pub(crate) struct Issue {
    pub(crate) level: ValidationLevel,
    /// The issue's category, worded for a person.
    pub(crate) category: Shown,
    pub(crate) field: Shown,
    pub(crate) message: Shown,
    /// How to fix it, when the issue says.
    pub(crate) suggestion: Option<Shown>,
    pub(crate) location: Option<Name>,
}

impl Issue {
    // The one mapping for the library's three issue types, which carry the
    // same fields.
    fn of(
        level: ValidationLevel,
        category: impl Display,
        field: &str,
        message: Shown,
        suggestion: Option<Shown>,
        at: Option<SourceLocation>,
    ) -> Self {
        Self {
            level,
            category: Name::new(&category.to_string()).into(),
            field: Name::new(field).into(),
            message,
            suggestion,
            location: location(at),
        }
    }
}

impl From<&ValidationIssueData> for Issue {
    fn from(data: &ValidationIssueData) -> Self {
        Self::of(
            data.level,
            data.category,
            &data.field,
            composed(&data.message),
            data.suggestion
                .as_deref()
                .map(|suggestion| message(suggestion).into()),
            data.location,
        )
    }
}

impl From<&PackageValidationIssue> for Issue {
    fn from(data: &PackageValidationIssue) -> Self {
        Self::of(
            data.level,
            data.category,
            &data.field,
            composed(&data.message),
            data.suggestion
                .as_deref()
                .map(|suggestion| message(suggestion).into()),
            data.location,
        )
    }
}

impl From<&ValidationIssue> for Issue {
    fn from(data: &ValidationIssue) -> Self {
        // A deploy-state issue names its paths as paths, as a run does.
        Self::of(
            data.level(),
            data.category(),
            data.field(),
            composed(data.wording()),
            data.suggestion()
                .map(|suggestion| message(suggestion).into()),
            data.location(),
        )
    }
}

/// Why a spec file did not load, without where in it.
pub(crate) fn parse_reason(error: &PackageParseError) -> Shown {
    match error.kind() {
        PackageParseKind::Yaml { .. } => message(error.reason()).into(),
        other => composed(other),
    }
}

/// Why a dependency's status is unknown, with a lookup's error from its parts.
pub(crate) fn unknown_status(status: &UnknownStatus) -> Shown {
    composed(status)
}

/// An operation's failure, as the error line and the error summary both show
/// it.
pub(crate) fn failure(failure: &OperationFailure) -> Shown {
    composed(failure)
}

/// An operation's success, as its summary line shows it, with each name and
/// path in it escaped as the header and the table escape them.
pub(crate) fn success(success: &OperationSuccess) -> Shown {
    composed(success)
}

/// The warning for a run that could not check its targets against `sources`,
/// with each spec file shown as a path.
pub(crate) fn collisions_unchecked(sources: &[UncheckedSource]) -> Shown {
    composed(&selfie::package::service::collisions_unchecked_warning(
        sources,
    ))
}

/// The warning for a spec file a run skips because it does not parse.
pub(crate) fn skipped_spec(error: &PackageParseError) -> Shown {
    composed(&selfie::package::service::skipped_spec_warning(error))
}

/// The warning for a spec file a listing leaves out because several files
/// claim its name.
pub(crate) fn ambiguous_spec(row: &RefusedSpec) -> Shown {
    composed(&selfie::package::service::ambiguous_spec_warning(row))
}

/// Why `spec create` will not create `package_name`.
pub(crate) fn uncreatable(package_name: &str, reason: &Uncreatable) -> Shown {
    composed(&reason.refusal(package_name))
}

/// The refusal for `name` when it breaks the spec-name rule, or `None` when it
/// follows it.
pub(crate) fn invalid_name_refusal(name: &str) -> Option<Shown> {
    selfie::package::spec_name_refusal(name).map(|reason| uncreatable(name, &reason))
}

/// `name` as a prompt for a spec name suggests it: unkeepable, or nothing at
/// all when it shows as written and the spec-name rule refuses it.
// Unkeepable: the rule refuses every character a name's escape changes, so a
// name the prompt can only show escaped is never a valid answer. A plain name
// the rule refuses is not suggested: pre-filled, Enter would only send it back
// to be refused.
pub(crate) fn spec_name_suggestion(name: &str) -> Suggestion {
    if Name::is_plain(name) && selfie::package::spec_name_refusal(name).is_some() {
        Suggestion::Nothing
    } else {
        Suggestion::Unkeepable(name.to_string())
    }
}

/// `error`'s sentence, each path in it a
/// [`DisplayPath`](crate::terminal_text::DisplayPath).
pub(crate) fn config_load_error(error: &ConfigLoadError) -> Shown {
    composed(error)
}

/// Returns why an entry was skipped, as an entry row's detail shows it, or
/// `None` when the row's label already says it. A secret dry run names the link
/// it would replace as a path.
pub(crate) fn skip_detail(reason: &SkipReason) -> Option<Shown> {
    match reason {
        SkipReason::UpToDate | SkipReason::InSync | SkipReason::ModeOnly | SkipReason::DryRun => {
            None
        }
        SkipReason::PermissionsTightened
        | SkipReason::SecretDryRun { .. }
        | SkipReason::Unverifiable => Some(composed(reason)),
    }
}

/// How an entry's target has drifted, as an entry row's detail shows it.
pub(crate) fn drift(content: Option<&DriftType>, mode: Option<ModeDifference>) -> Shown {
    let content = content.map(|content| Shown::from(Name::new(&content.to_string())));
    let mode = mode.map(|ModeDifference { found, wanted }| {
        shown!(
            "mode is {}, not {}",
            Name::new(&found.to_string()),
            Name::new(&wanted.to_string())
        )
    });
    match (content, mode) {
        (Some(content), Some(mode)) => shown!("{}, {}", content, mode),
        (Some(one), None) | (None, Some(one)) => one,
        (None, None) => Shown::default(),
    }
}

/// The mode a deploy gave `target`, or with `dry_run` would give it.
pub(crate) fn mode_set(target: &str, difference: ModeDifference, dry_run: bool) -> Shown {
    shown!(
        "{} mode of {} from {} to {}",
        if dry_run {
            lit!("would change")
        } else {
            lit!("changed")
        },
        crate::display_manager::shorten_path(target),
        Name::new(&difference.found.to_string()),
        Name::new(&difference.wanted.to_string())
    )
}

/// The mode of `target` that waits for `until`.
// True of a dry run too, which follows the line saying what it would change.
pub(crate) fn mode_pending(target: &str, difference: ModeDifference, until: PendingUntil) -> Shown {
    shown!(
        "mode of {} stays at {} until {}, then becomes {}",
        crate::display_manager::shorten_path(target),
        Name::new(&difference.found.to_string()),
        match until {
            PendingUntil::ConflictResolved => lit!("the conflict is resolved"),
            PendingUntil::ContentSettled => lit!("its content is settled"),
        },
        Name::new(&difference.wanted.to_string())
    )
}

/// What answering the conflict at `target` does to its mode.
pub(crate) fn mode_at_prompt(target: &str, difference: ModeDifference) -> Shown {
    let target = crate::display_manager::shorten_path(target);
    let name = |mode: FileMode| Name::new(&mode.to_string());
    let (found, wanted) = (name(difference.found), name(difference.wanted));
    let steps = difference.steps();
    match (steps.removal, steps.addition) {
        (Some(removal), Some(_)) => shown!(
            "either choice changes the mode of {} from {} to {}, and accepting makes it {}",
            target,
            found,
            name(removal.wanted),
            wanted
        ),
        (Some(_), None) => shown!(
            "either choice changes the mode of {} from {} to {}",
            target,
            found,
            wanted
        ),
        (None, _) => shown!(
            "accepting also changes the mode of {} from {} to {}",
            target,
            found,
            wanted
        ),
    }
}

/// A spec's information, as `spec info` shows it.
pub(crate) struct Info {
    pub(crate) name: Name,
    pub(crate) description: Option<Prose>,
    pub(crate) homepage: Option<Name>,
    /// Why deploy would refuse the spec here.
    pub(crate) refusal: Option<Shown>,
    /// Why deploy would refuse the spec in another environment.
    pub(crate) refusal_elsewhere: Option<Shown>,
    pub(crate) current_environment: Name,
}

impl From<&PackageInfoData> for Info {
    fn from(data: &PackageInfoData) -> Self {
        Self {
            name: Name::new(&data.name),
            description: data.description.as_deref().map(Prose::new),
            homepage: data.homepage.as_deref().map(Name::new),
            refusal: data.refusal.as_ref().map(composed),
            refusal_elsewhere: data.refusal_elsewhere.as_ref().map(composed),
            current_environment: Name::new(&data.current_environment),
        }
    }
}

/// One environment of a spec, as `spec info` and `package status` show it.
pub(crate) struct Environment {
    pub(crate) name: Name,
    /// The install and check commands, each keeping a block-scalar
    /// command's line breaks but those at its end.
    pub(crate) install_command: Option<Command>,
    pub(crate) check_command: Option<Command>,
    pub(crate) dependencies: Vec<Name>,
    pub(crate) recommends: Vec<Name>,
    /// Each checked dependency's name, with its status.
    pub(crate) dependency_statuses: Vec<(Name, EnvironmentStatus)>,
    pub(crate) recommend_statuses: Vec<(Name, EnvironmentStatus)>,
}

fn statuses(statuses: &[DependencyStatus]) -> Vec<(Name, EnvironmentStatus)> {
    statuses
        .iter()
        .map(|dependency| (Name::new(&dependency.name), dependency.status.clone()))
        .collect()
}

impl From<&EnvironmentStatusData> for Environment {
    fn from(data: &EnvironmentStatusData) -> Self {
        Self {
            name: Name::new(&data.environment_name),
            install_command: command(data.install_command.as_deref()),
            check_command: command(data.check_command.as_deref()),
            dependencies: names(&data.dependencies),
            recommends: names(&data.recommends),
            dependency_statuses: statuses(&data.dependency_statuses),
            recommend_statuses: statuses(&data.recommend_statuses),
        }
    }
}

/// One spec in `spec list`.
pub(crate) struct SpecItem {
    pub(crate) name: Name,
    pub(crate) description: Prose,
}

impl From<&SpecListItem> for SpecItem {
    fn from(data: &SpecListItem) -> Self {
        Self {
            name: Name::new(&data.name),
            description: Prose::new(data.description.as_deref().unwrap_or_default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_text::{DisplayPath, shown};
    use selfie::package::event::{LinkAtTarget, RefusalKind, UnknownStatus};
    use selfie::package::port::{PackageError, PackageRepoError};
    use selfie::validation::IssueMessage;

    // A name that shows as written is pre-filled; one the prompt can only show
    // escaped is unkeepable, so it is noted but never returned; a plain name
    // the spec-name rule refuses is not suggested.
    #[test]
    fn a_spec_name_is_suggested_as_the_rule_and_the_escape_allow() {
        let unkeepable = |name: &str| Suggestion::Unkeepable(name.to_string());

        for (name, suggested) in [
            ("batrc", unkeepable("batrc")),
            ("bat\u{1b}[2Jrc", unkeepable("bat\u{1b}[2Jrc")),
            ("bat\u{202E}rc", unkeepable("bat\u{202E}rc")),
            ("bat\u{A0}rc", unkeepable("bat\u{A0}rc")),
            ("bat\u{2800}rc", unkeepable("bat\u{2800}rc")),
            ("bat rc", Suggestion::Nothing),
            ("bat#rc", Suggestion::Nothing),
            ("", Suggestion::Nothing),
        ] {
            assert_eq!(spec_name_suggestion(name), suggested, "{name:?}");
        }
    }

    // Every name the spec-name rule accepts shows as it is written, so a prompt
    // can pre-fill any valid name, and a suggestion that would show escaped can
    // never be a valid one. Every character is tried, not a sample, at the
    // start, in the middle and at the end of a name. One buffer is reused, and
    // the escape check, which allocates nothing for a plain name, runs first.
    #[test]
    fn every_name_the_rule_accepts_shows_as_written() {
        let mut name = String::new();
        let mut shown_escaped = Vec::new();
        for c in '\0'..=char::MAX {
            for (before, after) in [("", "ab"), ("a", "b"), ("ab", "")] {
                name.clear();
                name.push_str(before);
                name.push(c);
                name.push_str(after);
                if !crate::terminal_text::Name::is_plain(&name)
                    && selfie::package::spec_name_refusal(&name).is_none()
                {
                    shown_escaped.push(name.clone());
                }
            }
        }

        assert_eq!(shown_escaped, Vec::<String>::new());
    }

    // A command loses every line break at its end, which a YAML block scalar
    // leaves there, `\n` or `\r\n`, one or several as `|+` keeps them. The
    // blank lines inside it stay, since a heredoc may need them, and so does a
    // carriage return that ends no line.
    #[test]
    fn a_command_loses_its_final_line_breaks() {
        let shown = |install: &str| {
            let data = EnvironmentStatusData {
                install_command: Some(install.to_string()),
                ..environment(&[])
            };
            Environment::from(&data)
                .install_command
                .expect("an install command")
                .to_string()
        };

        assert_eq!(shown("true"), "true");
        assert_eq!(shown("true\n"), "true");
        assert_eq!(shown("true\r\n"), "true");
        assert_eq!(shown("true\n\n"), "true");
        assert_eq!(shown("true\r\n\r\n"), "true");
        assert_eq!(shown("echo a\n\necho b\n\n"), "echo a\n\necho b");
        // A carriage return no line feed follows is part of what runs, so it
        // stays, shown as its escape.
        assert_eq!(shown("true\r"), r"true\r");
        assert_eq!(shown("true\r\r\n"), r"true\r");
    }

    fn environment(dependencies: &[&str]) -> EnvironmentStatusData {
        EnvironmentStatusData {
            installed_by: selfie::package::installer::InstalledBy::NothingFound,
            environment_name: "env".to_string(),
            is_current: true,
            install_command: None,
            check_command: None,
            dependencies: dependencies.iter().map(ToString::to_string).collect(),
            dependency_statuses: Vec::new(),
            recommends: Vec::new(),
            recommend_statuses: Vec::new(),
            status: EnvironmentStatus::Unknown(UnknownStatus::NoCheckCommand),
        }
    }

    fn info(description: &str) -> PackageInfoData {
        PackageInfoData {
            name: "tool".to_string(),
            description: Some(description.to_string()),
            homepage: None,
            environments: Vec::new(),
            current_environment: "env".to_string(),
            git_status: None,
            refusal: None,
            refusal_elsewhere: None,
            dotfiles: Vec::new(),
            deploy_commands: 0,
        }
    }

    // A secret dry run names the link it would replace as a path, so an
    // invisible character or a line break in the destination shows as an
    // escape and the row stays one line.
    #[test]
    fn a_secret_dry_run_names_the_link_destination_as_a_path() {
        let reason = SkipReason::SecretDryRun {
            commands: 1,
            link: LinkAtTarget::To("/x/de\u{200B}st\nz".into()),
        };

        assert_eq!(
            skip_detail(&reason).unwrap().as_str(),
            r"dry run: would run 1 command(s), then replace the symlink to '/x/de\u{200b}st\nz' with a regular file readable only by you"
        );
    }

    // Each configuration load error reads as the library words it for a plain
    // path, so composing it changes only how the path is escaped.
    #[test]
    fn a_config_load_error_matches_the_library_wording_for_plain_paths() {
        let failure = selfie::yaml::parse::<selfie::package::Package>("name: [\n")
            .expect_err("the fixture must not parse");
        for error in [
            ConfigLoadError::Parse {
                path: "/c/config.yaml".into(),
                failure,
            },
            ConfigLoadError::IrregularFile {
                path: "/c/config.yaml".into(),
                kind: selfie::fs::IrregularKind::Fifo,
            },
            ConfigLoadError::UnresolvableFile {
                path: "/c/config.yaml".into(),
            },
            ConfigLoadError::NotFound {
                searched: "/c".into(),
            },
            ConfigLoadError::MultipleFound(vec!["/c/a.yaml".into(), "/c/b.yaml".into()]),
            ConfigLoadError::FileSystemError(FileSystemError::IoError(selfie::fs::IoFailure::at(
                std::path::Path::new("/c/config.yaml"),
                std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            ))),
        ] {
            assert_eq!(config_load_error(&error).as_str(), error.to_string());
        }
    }

    // A filesystem error loading the configuration names its path as a path,
    // as every other configuration error does.
    #[test]
    fn a_config_filesystem_error_names_its_path_escaped() {
        let error =
            ConfigLoadError::FileSystemError(FileSystemError::IoError(selfie::fs::IoFailure::at(
                std::path::Path::new("/c/con\u{200B}fig\n.yaml"),
                std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            )));

        assert_eq!(
            config_load_error(&error).as_str(),
            r"IO error: /c/con\u{200b}fig\n.yaml: permission denied"
        );
    }

    // Each package error and refusal the CLI composes reads as
    // the library words it for plain values, so composing it changes only how
    // a name or a path in it is escaped.
    #[test]
    fn a_composed_package_sentence_matches_the_library_wording_for_plain_values() {
        let invalid = || {
            PackageParseError::new(
                "/p/a b.yml",
                PackageParseKind::InvalidName {
                    name: "a b".to_string(),
                },
            )
        };
        let source = selfie::yaml::parse::<selfie::package::Package>("name: [\n")
            .expect_err("the fixture must not parse");
        let errors = [
            PackageError::UnusableName {
                name: "a b".to_string(),
                packages_path: "/p".into(),
                failed_file: "/p/a b.yml".into(),
                cause: invalid(),
            },
            PackageError::UnreadableFile {
                name: "a b".to_string(),
                packages_path: "/p".into(),
                failed_file: "/p/a b.yml".into(),
                cause: invalid(),
            },
            PackageError::ParseError {
                name: "tool".to_string(),
                packages_path: "/p".into(),
                failed_file: "/p/tool.yml".into(),
                cause: PackageParseError::new(
                    "/p/tool.yml",
                    PackageParseKind::Yaml { cause: source },
                ),
            },
            PackageError::MultiplePackagesFound {
                name: "tool".to_string(),
                packages_path: "/p".into(),
                conflicting_paths: vec!["/p/tool.yml".into(), "/p/Tool.yaml".into()],
                files_examined: 2,
                search_patterns: Vec::new(),
            },
            not_found(Vec::new()),
            not_found(vec![selfie::package::port::NameDeclaration {
                path: "/p/other.yml".into(),
                name: "Tool".to_string(),
            }]),
        ];
        for error in &errors {
            assert_eq!(composed(error).as_str(), error.to_string());
        }

        let sources = [
            UncheckedSource::SpecFile {
                base: selfie::package::event::BaseKind::PackageDirectory,
                file: "a b.yaml".to_string(),
            },
            UncheckedSource::DotfilesDirectory,
        ];
        assert_eq!(
            collisions_unchecked(&sources).as_str(),
            selfie::package::service::collisions_unchecked_warning(&sources).to_string()
        );
    }

    // Each of `values`, a library value built from plain parts, renders as
    // its own Display less the line breaks at its end, so the CLI and the MCP
    // server say the same thing. Every Composed type's fixtures go through
    // here.
    fn assert_renders_as_its_display<T: selfie::parts::Composed + std::fmt::Debug>(values: &[T]) {
        for value in values {
            assert_eq!(
                composed(value).as_str(),
                value.to_string().trim_end_matches(['\r', '\n']),
                "{value:?}"
            );
        }
    }

    // A success summary of plain values reads as the library words it.
    #[test]
    fn a_success_summary_of_plain_values_reads_as_the_library_words_it() {
        assert_renders_as_its_display(&test_common::every_success("env", "tool", "/p/tool.yml"));
    }

    // Every name and path in a success summary shows escaped, as the header
    // and the table show it: no U+00A0, U+200B or line break reaches the
    // line raw, and each value shows escaped once for each time the library
    // names it.
    #[test]
    fn a_success_summary_names_each_value_escaped() {
        let (environment, package, path) = ("a\u{A0}b", "p\u{200B}q", "/d/x\ny");
        let escaped = [
            (environment, r"a\u{a0}b"),
            (package, r"p\u{200b}q"),
            (path, r"/d/x\ny"),
        ];
        let mut named = [0; 3];
        for line in test_common::every_success(environment, package, path) {
            let shown = success(&line).into_string();
            let library = line.to_string();

            assert!(!shown.contains(['\u{A0}', '\u{200B}', '\n']), "{shown:?}");
            for ((raw, spelled), count) in escaped.into_iter().zip(&mut named) {
                assert_eq!(
                    shown.matches(spelled).count(),
                    library.matches(raw).count(),
                    "{spelled} in {shown:?} from {library:?}"
                );
                *count += library.matches(raw).count();
            }
        }
        // Each value is named somewhere, so the counts above compare
        // something.
        assert!(named.iter().all(|count| *count > 0), "{named:?}");
    }

    fn not_found(declared_by: Vec<selfie::package::port::NameDeclaration>) -> PackageError {
        PackageError::PackageNotFound {
            name: "tool".to_string(),
            packages_path: "/p".into(),
            files_examined: 0,
            search_patterns: Vec::new(),
            declared_by,
        }
    }

    // A spec file a run could not check for collisions is named as a path, so
    // a line break in its name does not split the warning.
    #[test]
    fn an_unchecked_spec_file_is_named_escaped() {
        let sources = [UncheckedSource::SpecFile {
            base: selfie::package::event::BaseKind::PackageDirectory,
            file: "l\nf\u{200B}.yaml".to_string(),
        }];

        assert_eq!(
            collisions_unchecked(&sources).as_str(),
            r"Collisions with these were not checked, since selfie could not use them: packages/l\nf\u{200b}.yaml"
        );
    }

    // A dependency no spec answers to is named as a name in its status.
    #[test]
    fn a_missing_dependency_is_named_escaped() {
        let status = UnknownStatus::LookupFailed(
            PackageRepoError::from(PackageError::PackageNotFound {
                name: "dep\u{200B}x".to_string(),
                packages_path: "/p".into(),
                files_examined: 0,
                search_patterns: Vec::new(),
                declared_by: Vec::new(),
            })
            .into_lookup_failure()
            .expect("a lookup returns this error"),
        );

        assert_eq!(
            unknown_status(&status).as_str(),
            r"Package `dep\u{200b}x` not found in path /p"
        );
    }

    // The note tells two pairs of commands apart in a table row, a one-line
    // listing and an error sentence. One pair is a heredoc indented with tabs,
    // which `<<-` strips, and one indented with the spaces a tab is drawn as. The
    // other is a real line break and a spelled-out `\n`. Only the note differs
    // where `above` compares them.
    #[test]
    fn a_note_tells_a_tab_from_spaces_and_a_line_break_from_a_spelled_out_one() {
        let row = |command: &str| {
            let mut table = crate::tables::SafeTable::new().with_width(100);
            table.add_command_row(lit!("Install"), Command::written(command));
            console::strip_ansi_codes(&table.to_string()).into_owned()
        };
        let listing = |command: &str| {
            crate::source_paths::command_source(command)
                .with_note()
                .into_string()
        };
        let sentence = |command: &str| {
            failure(&OperationFailure::NotInstalledAfterInstall {
                package_name: "pk".to_string(),
                check_command: command.to_string(),
                exit_code: Some(1),
                required_by: None,
                stdout: selfie::commands::BoundedText::bound(b""),
                stderr: selfie::commands::BoundedText::bound(b""),
            })
            .into_string()
        };
        // The lines above the note, without the table's borders.
        let above = |shown: &str| -> Vec<String> {
            shown
                .lines()
                .filter(|line| !line.starts_with(['╭', '╰']))
                .take_while(|line| !line.contains("Escaped"))
                .map(|line| line.trim_end_matches([' ', '│']).to_string())
                .collect()
        };

        let tabs = "cat <<-EOF\n\thi\n\tEOF\necho done";
        let spaces = "cat <<-EOF\n      hi\n      EOF\necho done";
        let (real, spelled) = ("true #\necho done", r"true #\necho done");
        assert_eq!(above(&row(tabs)), above(&row(spaces)));
        assert_eq!(above(&listing(real)), above(&listing(spelled)));
        assert_eq!(above(&sentence(real)), above(&sentence(spelled)));

        for (one, other) in [(tabs, spaces), (real, spelled)] {
            assert_ne!(row(one), row(other));
            assert_ne!(listing(one), listing(other));
            assert_ne!(sentence(one), sentence(other));
        }
        for noted in [row(tabs), listing(real), sentence(real)] {
            assert!(noted.contains("Escaped"), "{noted}");
        }
        for plain in [row(spaces), listing(spelled), sentence(spelled)] {
            assert!(!plain.contains("Escaped"), "{plain}");
        }
    }

    // This is a known limit: a table pads each line with spaces and the note
    // leaves a space as it is, so a space at the end of a line in a multi-line
    // command does not show. `\` before a line break continues the line, `\` before
    // a space does not, and `EOF ` does not end a heredoc.
    #[test]
    fn a_space_at_the_end_of_a_line_does_not_show_in_a_table_row() {
        let row = |command: &str| {
            let mut table = crate::tables::SafeTable::new().with_width(100);
            table.add_command_row(lit!("Install"), Command::written(command));
            table.to_string()
        };
        for (without, with) in [
            ("echo \\\necho done", "echo \\ \necho done"),
            (
                "cat <<EOF\nhi there\nEOF\necho done",
                "cat <<EOF\nhi there\nEOF \necho done",
            ),
        ] {
            assert_eq!(row(without), row(with));
            assert!(!row(with).contains("Escaped"), "{}", row(with));
        }
    }

    // This is a known limit: a table indents a command's lines after the first,
    // and the note does not count that indent. A heredoc copied from the row has
    // an indented `EOF`, which does not end it.
    #[test]
    fn a_table_rows_own_indent_gives_no_note() {
        let mut table = crate::tables::SafeTable::new().with_width(100);
        table.add_command_row(lit!("Install"), Command::written("cat <<EOF\nhello\nEOF"));

        let rendered = console::strip_ansi_codes(&table.to_string()).into_owned();

        let cells: Vec<&str> = rendered
            .lines()
            .filter_map(|line| line.split_once("┆ "))
            .map(|(_, cell)| cell.trim_end_matches([' ', '│']))
            .collect();
        assert_eq!(cells, ["cat <<EOF", "  hello", "  EOF"], "{rendered}");
    }

    // This is a known limit: a backslash is never escaped, so on one line a
    // command holding a tab and a spelled-out `\n` reads like one holding a
    // spelled-out `\t` and a line break. Both have the same note.
    #[test]
    fn a_note_does_not_say_which_escape_the_command_spells_out() {
        let listing = |command: &str| {
            crate::source_paths::command_source(command)
                .with_note()
                .into_string()
        };

        let shown = listing("echo 'a\tb\\nc'");

        assert_eq!(shown, listing("echo 'a\\tb\nc'"));
        assert_eq!(
            shown,
            "command: echo 'a\\tb\\nc'\nEscaped: echo 'a\\tb\\nc'"
        );
    }

    // An install whose check still says no names the package, the package that
    // needs it and the check command, each escaped, and a refused spec write
    // names its spec escaped.
    #[test]
    fn a_failure_naming_a_package_or_a_command_shows_each_escaped() {
        let installed = OperationFailure::NotInstalledAfterInstall {
            package_name: "p\u{200B}k".to_string(),
            check_command: "ch\u{200B}eck\nnext".to_string(),
            exit_code: Some(1),
            required_by: Some("ap\u{200B}p".to_string()),
            stdout: selfie::commands::BoundedText::bound(b""),
            stderr: selfie::commands::BoundedText::bound(b""),
        };
        let invalid = OperationFailure::InvalidSpec {
            action: selfie::package::event::SpecWrite::Update,
            package_name: "p\u{200B}k".to_string(),
            issues: Vec::new(),
        };

        assert_eq!(
            failure(&installed).as_str(),
            "The install command for 'p\\u{200b}k', which `ap\\u{200b}p` requires, succeeded, \
             but its check command `ch\u{200B}eck\\nnext` still says it is not installed (exit \
             code 1)\nEscaped: ch\\u{200b}eck\\nnext"
        );
        assert_eq!(
            failure(&invalid).as_str(),
            r"Refusing to update 'p\u{200b}k': the updated spec would not pass validation (0 errors), so nothing was written"
        );
    }

    // A spec write refused as unplaced names the spec and its path, each escaped.
    #[test]
    fn an_unplaced_spec_write_names_its_spec_and_path_escaped() {
        let refused = OperationFailure::UnplacedSpec(selfie::package::event::UnplacedWrite {
            action: selfie::package::event::SpecWrite::Create,
            package_name: "my\u{200B}app".to_string(),
            path: "/p\u{200B}k/my\u{200B}app.yml".into(),
        });

        assert_eq!(
            failure(&refused).as_str(),
            r"Refusing to create 'my\u{200b}app': selfie could not tell which spec directory /p\u{200b}k/my\u{200b}app.yml belongs in, so it could not compare it with the other specs, and nothing was written"
        );
    }

    // An ambiguity names the spec and each file that claims it as names, so an
    // invisible character in either shows as an escape. The reason is the
    // library's own ambiguity sentence, as a refused row carries it.
    #[test]
    fn an_ambiguity_names_the_spec_and_its_files_escaped() {
        let claimants: Vec<std::path::PathBuf> =
            vec!["/p/t\u{200B}ool.yml".into(), "/p/T\u{200B}ool.yaml".into()];
        let reason = selfie::parts::Message::of(&PackageError::MultiplePackagesFound {
            name: "t\u{200B}ool".to_string(),
            packages_path: "/p".into(),
            conflicting_paths: claimants.clone(),
            files_examined: 2,
            search_patterns: Vec::new(),
        });
        let row = RefusedSpec {
            package_name: "t\u{200B}ool".to_string(),
            path: "/p/t\u{200B}ool.yml".into(),
            kind: RefusalKind::AmbiguousName,
            reason,
            claimants,
        };

        let shown = ambiguous_spec(&row);

        assert!(
            shown.as_str().starts_with(r"Skipping package file /p/t\u{200b}ool.yml: Multiple packages found with name `t\u{200b}ool` in path /p: t\u{200b}ool.yml, T\u{200b}ool.yaml."),
            "{shown}"
        );
    }

    // A dry run with no link, or one whose destination is unknown, reads as
    // the library words it.
    #[test]
    fn a_secret_dry_run_without_a_destination_reads_as_the_library_words_it() {
        for link in [LinkAtTarget::NoLink, LinkAtTarget::DestinationUnknown] {
            let reason = SkipReason::SecretDryRun { commands: 2, link };
            assert_eq!(skip_detail(&reason).unwrap().as_str(), reason.to_string());
        }
    }

    // A refusal to create a spec names the spec as a name and its paths as
    // paths.
    #[test]
    fn an_uncreatable_path_names_it_as_a_path() {
        let shown = uncreatable(
            "a\u{200B}b",
            &Uncreatable::OutsidePackageDirectory {
                path: "/p/x\u{200B}y.yml".into(),
                directory: "/p\nq".into(),
            },
        );

        assert_eq!(
            shown.as_str(),
            r"Refusing to create 'a\u{200b}b': /p/x\u{200b}y.yml is not directly in the package directory /p\nq, where every spec has to be."
        );
    }

    // Each composed sentence reads as the library words it for a plain value,
    // so composing it in the CLI changes only how a value in it is escaped.
    #[test]
    fn a_composed_sentence_matches_the_library_wording_for_plain_values() {
        for reason in [
            Uncreatable::InvalidName,
            Uncreatable::OutsidePackageDirectory {
                path: "/p/x.yml".into(),
                directory: "/p".into(),
            },
            Uncreatable::UnloadableFileName {
                path: "/p/x.yml".into(),
            },
        ] {
            assert_eq!(
                uncreatable("tool", &reason).as_str(),
                reason.refusal("tool").to_string()
            );
        }
        let invalid = PackageParseError::new(
            "/p/a b.yml",
            PackageParseKind::InvalidName {
                name: "a b".to_string(),
            },
        );
        assert_eq!(composed(&invalid).as_str(), invalid.to_string());
        assert_eq!(
            skipped_spec(&invalid).as_str(),
            selfie::package::service::skipped_spec_warning(&invalid).to_string()
        );
        let ambiguous = RefusedSpec {
            package_name: "tool".to_string(),
            path: "/p/tool.yml".into(),
            kind: selfie::package::event::RefusalKind::UnknownTopLevelKeys,
            reason: test_common::message("several files claim it"),
            claimants: Vec::new(),
        };
        assert_eq!(
            ambiguous_spec(&ambiguous).as_str(),
            selfie::package::service::ambiguous_spec_warning(&ambiguous).to_string()
        );
        let link = SkipReason::SecretDryRun {
            commands: 3,
            link: LinkAtTarget::To("/etc/real".into()),
        };
        assert_eq!(skip_detail(&link).unwrap().as_str(), link.to_string());
    }

    // An issue's own text is a sentence, so a line break in it stays a line
    // break, which a name would show as an escape.
    #[test]
    fn an_issues_own_text_keeps_its_line_break() {
        let text = IssueMessage::from("The spec is wrong:\nline 2 says why");
        assert_eq!(composed(&text).as_str(), text.to_string());
    }

    use selfie::dotfile_service::{
        DeployStateFailure, DeployStateWarning, Recorded, StateLoadFailure, StateSaveError,
    };
    use selfie::fs::target::StatePathError;
    use selfie::fs::{AbsentReason, FileSystemError};
    use test_common::{StateValue, every_state_value};

    // A deploy-state value, as the CLI renders its parts.
    fn rendered_state(value: &StateValue) -> Shown {
        match value {
            StateValue::Load(failure) => composed(failure),
            StateValue::Warning(warning) => composed(warning),
            StateValue::Failure(failure) => composed(failure),
        }
    }

    // The values the deploy state's sentences hold whole, each with every
    // path under `root`.
    fn nested_values(root: &str) -> (Vec<FileSystemError>, Vec<StatePathError>, Vec<AbsentReason>) {
        let at = |leaf: &str| std::path::PathBuf::from(format!("{root}/{leaf}"));
        (
            test_common::every_cause(&at),
            test_common::every_state_path_error(&at),
            vec![
                AbsentReason::Empty,
                AbsentReason::DanglingSymlink {
                    points_to: Some(at("gone")),
                },
                AbsentReason::DanglingSymlink { points_to: None },
                AbsentReason::ParentNotADirectory { parent: at("file") },
            ],
        )
    }

    // Rendered from its parts, each deploy-state sentence and each value it
    // holds whole reads as its own Display for a plain path.
    #[test]
    fn a_deploy_state_sentence_renders_as_the_library_words_it() {
        for value in &every_state_value("/s") {
            assert_eq!(rendered_state(value).as_str(), value.library(), "{value:?}");
        }
        let (causes, state_paths, absences) = nested_values("/s");
        assert_renders_as_its_display(&causes);
        assert_renders_as_its_display(&state_paths);
        assert_renders_as_its_display(&absences);
        // A command part, so the CLI's `selfie dotfiles deploy` and its quoting of a
        // name, a dash-led one included, read as the library's.
        let tracks: Vec<DeployStateFailure> = ["tool", "my app", "-x"]
            .into_iter()
            .map(|name| DeployStateFailure::TrackUnrecorded {
                error: StateSaveError::Serialize(selfie::yaml::SerializeFailure::Value),
                name: name.to_string(),
                target: "~/.apprc".to_string(),
                spec_path: "/p/app.yml".into(),
                copy: "/d/apprc".into(),
            })
            .collect();
        assert_renders_as_its_display(&tracks);
    }

    // Git's text is not selfie's words, so a character in it that shows as
    // nothing, or as a plain space, shows as an escape, on each of its lines.
    #[test]
    fn gits_words_in_a_filesystem_error_are_escaped_on_each_line() {
        let error = FileSystemError::Git {
            path: "/s/repo".into(),
            error: selfie::commands::BoundedText::of(&"no\u{200B}pe:\n  at\u{A0}/x"),
        };
        assert_eq!(
            composed(&error).as_str(),
            "IO error: /s/repo: no\\u{200b}pe:\n  at\\u{a0}/x"
        );
    }

    // Every path in a deploy-state sentence is a path: a line break and U+200B
    // in it show as escapes, each path the library names is named once escaped,
    // and the sentence stays one line.
    #[test]
    fn a_deploy_state_sentence_names_each_path_escaped() {
        let root = "/s/st\u{200B}a\nte";
        for value in every_state_value(root) {
            let composed = rendered_state(&value).into_string();
            let library = value.library();

            assert!(
                !composed.contains(['\u{200B}', '\n']),
                "{composed:?} from {library:?}"
            );
            assert_eq!(
                composed.matches(r"/s/st\u{200b}a\nte").count(),
                library.matches(root).count(),
                "{composed:?} from {library:?}"
            );
        }
    }

    // A filesystem error a real write returns names the path it failed on as a
    // path, right after "IO error: ", on every route that reports a failed
    // state write.
    #[test]
    fn a_real_write_failure_names_its_path_escaped() {
        use selfie::fs::FileSystem as _;
        use selfie::fs::{IfPresent, RealFileSystem, expand_target_path};

        let temp = tempfile::TempDir::new().unwrap();
        let dir = temp.path().join("st\u{200B}a\nte");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("file"), "x").unwrap();
        std::fs::create_dir(dir.join("occupied")).unwrap();
        let write = |path: &std::path::Path| {
            RealFileSystem
                .write_file_private(
                    &expand_target_path(&RealFileSystem, path.to_str().unwrap()),
                    b"x",
                    IfPresent::Replace,
                )
                .unwrap_err()
        };
        // Each entry holds a failed write and the path its error names.
        let mut failures = vec![
            (write(&dir.join("file/sub/state.yml")), dir.join("file")),
            (write(&dir.join("occupied")), dir.join("occupied")),
        ];
        let locked = test_common::LockedDir::create(&dir.join("locked"), 0o500);
        if locked.refuses_new_files() {
            failures.push((
                write(&dir.join("locked/state.yml")),
                dir.join("locked/state.yml"),
            ));
            failures.push((
                write(&dir.join("locked/sub/state.yml")),
                dir.join("locked/sub"),
            ));
        } else {
            eprintln!("SKIP the 0o500 cases: this user can write into a 0o500 directory");
        }
        drop(locked);

        for (cause, named) in failures {
            let write = || StateSaveError::Write {
                path: dir.join("state.yml"),
                cause: cause.clone(),
            };
            let routes = [
                composed(&StateLoadFailure::StateNotWritable(write())),
                composed(&DeployStateWarning::NotRecorded {
                    recorded: Recorded::Deployed,
                    target: dir.join("target"),
                    error: write(),
                }),
                composed(&DeployStateWarning::Untidied(write())),
                composed(&DeployStateFailure::TrackUnrecorded {
                    error: write(),
                    name: "tool".to_string(),
                    target: "~/.toolrc".to_string(),
                    spec_path: dir.join("tool.yml"),
                    copy: dir.join("copy"),
                }),
            ];
            let at = format!("IO error: {}: ", DisplayPath::of(&named));
            for composed in routes {
                let composed = composed.into_string();
                assert!(!composed.contains(['\u{200B}', '\n']), "{composed:?}");
                assert_eq!(composed.matches(&at).count(), 1, "{at:?} in {composed:?}");
            }
        }
    }

    // Track's unrecorded failure names `selfie dotfiles deploy` as a command, its name
    // quoted as one shell word, and reads as the library words it whatever the
    // name, so the CLI and MCP offer the same command or none.
    #[test]
    fn a_track_that_could_not_record_quotes_the_name_it_names() {
        let failure = |name: &str| DeployStateFailure::TrackUnrecorded {
            error: StateSaveError::Serialize(selfie::yaml::SerializeFailure::Value),
            name: name.to_string(),
            target: "~/.apprc".to_string(),
            spec_path: "/p/my app.yml".into(),
            copy: "/d/apprc".into(),
        };

        assert!(
            composed(&failure("my app"))
                .as_str()
                .ends_with("record the deployment with: selfie dotfiles deploy 'my app'"),
            "{}",
            composed(&failure("my app")).as_str()
        );
        for name in ["my app", "-x", "tool", "a\0b"] {
            assert_eq!(
                composed(&failure(name)).as_str(),
                failure(name).to_string(),
                "{name:?}"
            );
        }
    }

    // A suggested command reads as the library writes it, so the CLI and the
    // MCP server offer the same command. A line break or a tab in its operand
    // shows as an escape, and an invisible character stays, for the note under
    // the command to show.
    #[test]
    fn a_suggested_command_reads_as_the_library_writes_it() {
        use selfie::parts::SuggestedCommand;
        use std::path::Path;

        let mut commands: Vec<SuggestedCommand> = ["/a", "/a b", "~/x y", "-foo"]
            .into_iter()
            .filter_map(|path| SuggestedCommand::make_directory(Path::new(path)))
            .collect();
        commands.extend(
            ["tool", "my app", "-x", "~t"]
                .into_iter()
                .filter_map(SuggestedCommand::deploy),
        );
        commands.extend(
            [("bat", "~/.batrc"), ("my app", "/a b"), ("-x", "/y")]
                .into_iter()
                .filter_map(|(spec, target)| SuggestedCommand::track_for_package(spec, target)),
        );
        commands.extend(SuggestedCommand::push_upstream("origin", "a b"));
        commands.extend(SuggestedCommand::track_upstream("origin", "a b"));
        commands.extend(SuggestedCommand::fetch_branch("origin", "a b"));
        commands.extend(SuggestedCommand::remove_tracking_ref("origin/a b"));
        let mut install = test_common::create_test_operation_info("package_install", "-x", "test");
        install.context.install.skip_recommends = true;
        commands.extend(SuggestedCommand::for_operation(&install));
        assert_eq!(commands.len(), 16);
        for command in &commands {
            assert_eq!(suggested(command).to_string(), command.to_string());
        }
        let mkdir = |path: &str| {
            suggested(&SuggestedCommand::make_directory(Path::new(path)).expect("no NUL"))
                .to_string()
        };
        assert_eq!(mkdir("/a\nb\tc"), r"mkdir -p -- '/a\nb\tc'");
        assert_eq!(mkdir("/a\u{200B}b"), "mkdir -p -- '/a\u{200B}b'");
    }

    // A command's note goes under the line that holds it: before a line break
    // in a clause after the command, or at the end of the sentence when none
    // follows.
    #[test]
    fn a_command_note_goes_under_the_line_that_holds_it() {
        use selfie::parts::{Part, Parts, SuggestedCommand};

        let deploy = SuggestedCommand::deploy("a\u{200B}b").expect("no NUL");
        let note = r"Escaped: selfie dotfiles deploy 'a\u{200b}b'";
        let broken: Parts = [
            Part::Text("Run `".into()),
            Part::Command(deploy.clone()),
            Part::Text("` now.\nThen check it.\n".into()),
        ]
        .into_iter()
        .collect();
        let whole: Parts = [Part::Text("Run ".into()), Part::Command(deploy)]
            .into_iter()
            .collect();

        assert_eq!(
            crate::sentence::rendered(&broken)
                .as_str()
                .lines()
                .collect::<Vec<_>>(),
            [
                "Run `selfie dotfiles deploy 'a\u{200B}b'` now.",
                note,
                "Then check it."
            ]
        );
        assert_eq!(
            crate::sentence::rendered(&whole)
                .as_str()
                .lines()
                .collect::<Vec<_>>(),
            ["Run selfie dotfiles deploy 'a\u{200B}b'", note]
        );
    }

    // A command whose operand holds a line feed or a tab shows it escaped, so
    // the line as shown does not run as written, and the note under it says
    // so. A plain operand takes no note.
    #[test]
    fn a_command_showing_a_control_character_escaped_is_noted() {
        use selfie::parts::SuggestedCommand;

        let shown = |path: &str| {
            let mkdir =
                SuggestedCommand::make_directory(std::path::Path::new(path)).expect("no NUL");
            let shown = suggested(&mkdir);
            crate::terminal_text::noted(shown!("Create it with: {}", shown), &shown).into_string()
        };

        for (path, escaped) in [("/d/a\nb", r"/d/a\nb"), ("/d/a\tb", r"/d/a\tb")] {
            let lines: Vec<String> = shown(path).lines().map(str::to_string).collect();
            assert_eq!(
                lines,
                [
                    format!("Create it with: mkdir -p -- '{escaped}'"),
                    format!("Escaped: mkdir -p -- '{escaped}'"),
                ]
            );
        }
        assert_eq!(shown("/d/ab"), "Create it with: mkdir -p -- /d/ab");
    }

    // This gives one stop of each kind that deploy makes under `stop_on_error`,
    // naming `target`, `name` and paths under `root` wherever its kind names one.
    fn every_stop(
        target: &str,
        name: &str,
        root: &str,
    ) -> Vec<selfie::dotfile_service::DeployStop> {
        use selfie::dotfile_service::DeployStop;
        use selfie::package::event::{BaseKind, CollectionRefusal, UnreadableDotfilesDirectory};
        use selfie::package::port::{PackageListError, PackageParseError, PackageParseKind};

        let stops = vec![
            DeployStop::Entry {
                target: target.into(),
            },
            DeployStop::Package {
                name: name.to_string(),
            },
            DeployStop::Collection(CollectionRefusal::UnreadableDotfilesDirectory(
                UnreadableDotfilesDirectory::Unlistable(PackageListError::new(
                    format!("{root}/dots").into(),
                    selfie::fs::DirectoryState::Unlistable(test_common::permission_denied()),
                )),
            )),
            DeployStop::Collection(CollectionRefusal::AmbiguousName {
                name: name.to_string(),
                paths: vec![
                    format!("{root}/a.yml").into(),
                    format!("{root}/a.yaml").into(),
                ],
                base: BaseKind::PackageDirectory,
            }),
            DeployStop::Collection(CollectionRefusal::UnloadableSpec {
                error: PackageParseError::new(
                    format!("{root}/bad.yml"),
                    PackageParseKind::Unreadable(
                        selfie::package::port::UnreadableSpecFile::CannotCreateIn {
                            directory: "/packages".into(),
                            cause: std::sync::Arc::new(std::io::Error::from(
                                std::io::ErrorKind::PermissionDenied,
                            )),
                        },
                    ),
                ),
                base: BaseKind::PackageDirectory,
            }),
        ];
        // No catch-all, so a stop the library adds fails to compile here until it
        // has a fixture.
        for stop in &stops {
            match stop {
                DeployStop::Entry { .. }
                | DeployStop::Package { .. }
                | DeployStop::Collection(
                    CollectionRefusal::UnreadableDotfilesDirectory(_)
                    | CollectionRefusal::AmbiguousName { .. }
                    | CollectionRefusal::UnloadableSpec { .. },
                ) => {}
            }
        }
        stops
    }

    // A stop reads as the library words it.
    #[test]
    fn a_stop_reads_as_the_library_words_it() {
        assert_renders_as_its_display(&every_stop("~/.toolrc", "tool", "/p"));
    }

    // A stop names its target and its spec as paths and its package as a
    // name, as the run's failure line shows it.
    #[test]
    fn a_stop_names_its_values_by_kind() {
        let stops = every_stop("~/t\u{200B}x\ny", "a\u{A0}b", "/p/g\u{200B}one");
        let shown: Vec<String> = stops
            .into_iter()
            .map(|stop| failure(&OperationFailure::Stopped(stop)).into_string())
            .collect();

        for shown in &shown {
            assert!(!shown.contains(['\u{200B}', '\n', '\u{A0}']), "{shown:?}");
        }
        assert!(
            shown[0].contains(r"dotfile '~/t\u{200b}x\ny'"),
            "{}",
            shown[0]
        );
        assert!(shown[1].contains(r"package 'a\u{a0}b'"), "{}", shown[1]);
        // The unreadable directory's stop names no value, so nothing of its
        // directory's path may reach it.
        assert_eq!(
            shown[2],
            "Stopped before deploying anything: the standalone dotfiles directory could not be \
             read (stop_on_error is enabled)"
        );
        assert!(shown[3].contains(r"the name 'a\u{a0}b'"), "{}", shown[3]);
        assert!(
            shown[4].contains(r"spec '/p/g\u{200b}one/bad.yml'"),
            "{}",
            shown[4]
        );
    }

    // A listing error and the name check's refusal over one read as the
    // library words them, in every state.
    #[test]
    fn a_listing_error_reads_as_the_library_words_it() {
        use selfie::namespace::NamespaceValidationError as Invalid;

        let errors = test_common::every_listing_error("/d");
        assert_renders_as_its_display(&errors);
        let refusals: Vec<Invalid> = errors
            .iter()
            .flat_map(|error| {
                [
                    Invalid::PackageDirectoryUnreadable(error.clone()),
                    Invalid::DotfilesDirectoryUnreadable(error.clone()),
                ]
            })
            .collect();
        assert_renders_as_its_display(&refusals);
    }

    // Each sentence about a dotfiles directory a command could not use, and
    // each directory issue, for the listing error of every state.
    fn directory_sentences(
        root: &str,
    ) -> (
        Vec<selfie::package::event::DotfilesDirectoryWarning>,
        Vec<selfie::package::event::TrackDirectoryRefusal>,
        Vec<selfie::validation::DirectoryIssue>,
    ) {
        use selfie::fs::DirectoryState;
        use selfie::package::event::{
            DotfilesDirectoryWarning as Warning, TrackDirectoryRefusal,
            UnreadableDotfilesDirectory as Unreadable,
        };
        use selfie::validation::DirectoryIssue;

        let errors = test_common::every_listing_error(root);
        let warnings: Vec<Warning> = errors
            .iter()
            .filter_map(|error| match error.state() {
                DirectoryState::Absent(reason) => Some(Warning::Absent {
                    path: error.path().to_path_buf(),
                    reason: reason.clone(),
                }),
                DirectoryState::Unlistable(_) => {
                    Some(Warning::Unreadable(Unreadable::Unlistable(error.clone())))
                }
                DirectoryState::Unknown(_) => {
                    Some(Warning::Unreadable(Unreadable::Uncheckable(error.clone())))
                }
                DirectoryState::Directory => None,
            })
            .collect();
        let refusals = errors
            .iter()
            .cloned()
            .map(TrackDirectoryRefusal::Unreadable)
            .chain([TrackDirectoryRefusal::SharedWithPackages(
                format!("{root}/dots").into(),
            )])
            .collect();
        let issues = errors
            .iter()
            .map(|error| DirectoryIssue::Listing {
                setting: "dotfiles_directory",
                error: error.clone(),
            })
            .chain(warnings.iter().cloned().map(DirectoryIssue::Dotfiles))
            .collect();
        (warnings, refusals, issues)
    }

    // A dotfiles directory's warning, a track's refusal over one and a
    // directory issue read as the library words them, in every state.
    #[test]
    fn a_directory_sentence_reads_as_the_library_words_it() {
        let (warnings, refusals, issues) = directory_sentences("/d");
        assert_eq!(warnings.len(), 7);
        assert_renders_as_its_display(&warnings);
        assert_renders_as_its_display(&refusals);
        assert_renders_as_its_display(&issues);
    }

    // Each of them names the directory as a path once, and a path inside the
    // reason, such as a link's destination, as a path too. A raw U+200B or
    // line feed never shows, outside the note that follows a command.
    #[test]
    fn a_directory_sentence_names_its_paths_as_paths() {
        let root = "/d/g\u{200B}one\nx";
        let escaped = r"/d/g\u{200b}one\nx";
        let (warnings, refusals, issues) = directory_sentences(root);
        let mut shown: Vec<String> = warnings
            .iter()
            .map(|warning| composed(warning).into_string())
            .collect();
        shown.extend(
            refusals
                .iter()
                .map(|refusal| composed(refusal).into_string()),
        );
        shown.extend(
            refusals
                .iter()
                .cloned()
                .map(|refusal| failure(&OperationFailure::UnusableDotfilesDirectory(refusal)))
                .map(Shown::into_string),
        );
        shown.extend(issues.iter().map(|issue| composed(issue).into_string()));
        // Only an empty path is offered `mkdir -p`. Its command keeps the
        // invisible character, so that it creates the path as written, and a
        // note under it spells the command out. Every other sentence shows
        // none raw.
        let (offering, plain): (Vec<&String>, Vec<&String>) = shown
            .iter()
            .partition(|shown| shown.contains("Create it with: "));
        assert_eq!(offering.len(), 5, "{offering:#?}");
        for shown in &offering {
            let lines: Vec<&str> = shown.lines().collect();
            assert_eq!(lines.len(), 2, "{shown:?}");
            let words = lines[0].split("Create it with: ").next().expect("a part");
            assert!(!words.contains('\u{200B}'), "{shown:?}");
            assert_eq!(
                lines[1],
                format!("Escaped: mkdir -p -- '{escaped}/dots'"),
                "{shown:?}"
            );
        }
        for shown in &plain {
            assert!(!shown.contains(['\u{200B}', '\n']), "{shown:?}");
        }
        for shown in &shown {
            let sentence = shown.lines().next().expect("a line");
            let named = sentence.matches(&format!("{escaped}/dots")).count();
            assert_eq!(named, 1, "{shown:?}");
        }
    }

    // A listing error names its directory as a path, once, on every route the
    // CLI shows it by: on its own, as an operation's failure, as a
    // repository's error and inside the name check's refusal.
    #[test]
    fn a_listing_error_names_its_directory_once_as_a_path() {
        use selfie::namespace::NamespaceValidationError as Invalid;
        use selfie::package::port::PackageRepoError;

        let directory = "/d/g\u{200B}one\nx";
        for state in test_common::every_directory_state("/d") {
            let error = selfie::package::port::PackageListError::new(directory.into(), state);
            let routes = [
                composed(&error),
                failure(&OperationFailure::PackageList(error.clone())),
                composed(&PackageRepoError::PackageListError(error.clone())),
                composed(&Invalid::DotfilesDirectoryUnreadable(error.clone())),
            ];
            for shown in routes {
                let shown = shown.into_string();
                assert!(!shown.contains(['\u{200B}', '\n']), "{shown:?}");
                assert_eq!(shown.matches(r"/d/g\u{200b}one\nx").count(), 1, "{shown:?}");
            }
        }
    }

    // A command in a composed sentence holding a character that reads as
    // another is followed by a line showing it escaped, as a command the CLI
    // composes is, and one holding none is not. The note stays under the line
    // when the sentence ends a longer one.
    #[test]
    fn a_composed_command_carries_its_escaped_note() {
        let failure = |name: &str| DeployStateFailure::TrackUnrecorded {
            error: StateSaveError::Serialize(selfie::yaml::SerializeFailure::Value),
            name: name.to_string(),
            target: "~/.apprc".to_string(),
            spec_path: "/p/app.yml".into(),
            copy: "/d/apprc".into(),
        };

        let plain = composed(&failure("app")).into_string();
        assert!(!plain.contains('\n'), "{plain:?}");
        let hidden = shown!("Error: {}", composed(&failure("a\u{200B}b"))).into_string();
        let lines: Vec<&str> = hidden.lines().collect();
        assert_eq!(lines.len(), 2, "{hidden:?}");
        assert!(
            lines[0].starts_with("Error: ")
                && lines[0].contains("selfie dotfiles deploy 'a\u{200B}b'"),
            "{hidden:?}"
        );
        assert_eq!(lines[1], r"Escaped: selfie dotfiles deploy 'a\u{200b}b'");
    }

    // A name in a composed sentence escapes a blank other than a space, as it
    // does in a listing.
    #[test]
    fn a_composed_sentence_escapes_a_visible_blank() {
        assert_eq!(
            uncreatable("a\u{A0}b", &Uncreatable::InvalidName)
                .as_str()
                .split(':')
                .next(),
            Some(r"Refusing to create 'a\u{a0}b'")
        );
    }

    // A description is prose: its line breaks are kept and a joiner renders.
    #[test]
    fn a_description_keeps_its_line_breaks() {
        let shown = Info::from(&info("one\ntwo\u{200D}x\u{1b}[2J"))
            .description
            .expect("a description");

        assert_eq!(shown.to_string(), "one\ntwo\u{200D}x\\u{1b}[2J");
    }

    // A dependency is a name: a line break in it is escaped, so the list stays
    // on one line, and so is an invisible character.
    #[test]
    fn a_dependency_name_escapes_a_line_break() {
        let names: Vec<String> = Environment::from(&environment(&["a\nb", "z\u{200B}w"]))
            .dependencies
            .iter()
            .map(ToString::to_string)
            .collect();

        assert_eq!(names, [r"a\nb", r"z\u{200b}w"]);
    }

    // A message an event carries reads as the library words it, line breaks
    // inside kept and at the end dropped.
    #[test]
    fn a_message_of_plain_values_reads_as_the_library_words_it() {
        assert_renders_as_its_display(&test_common::every_message("/d/p"));
    }

    // Every name and path in a message shows escaped, once for each time the
    // library names it, so no line break or U+200B in one reaches the line raw.
    // selfie's own text keeps its line breaks. A command shows its operand as it
    // runs, and the note under it shows that operand escaped.
    #[test]
    fn a_message_names_each_value_escaped() {
        use selfie::parts::{Composed as _, Part};
        let value = "/d/t\u{200B}x\ny";
        let mut named = 0;
        for message in test_common::every_message(value) {
            let shown = composed(&message).into_string();
            let library = message.to_string();
            if message
                .parts()
                .into_iter()
                .any(|part| matches!(part, Part::Command(_)))
            {
                assert!(
                    shown.ends_with(r"Escaped: mkdir -p -- '/d/t\u{200b}x\ny'"),
                    "{shown:?}"
                );
                continue;
            }
            // A spec's command shows on one line, its line break escaped and
            // its U+200B kept so it still pastes, with a note spelling it out.
            if message
                .parts()
                .into_iter()
                .any(|part| matches!(part, Part::SpecCommand(_)))
            {
                assert_eq!(
                    shown, "Run /d/t\u{200B}x\\ny\nEscaped: /d/t\\u{200b}x\\ny",
                    "{shown:?}"
                );
                continue;
            }
            // Another program's text keeps its own line breaks, and escapes the
            // rest of each line as a name.
            if message
                .parts()
                .into_iter()
                .any(|part| matches!(part, Part::Foreign(_)))
            {
                assert_eq!(shown, "git says: /d/t\\u{200b}x\ny", "{shown:?}");
                continue;
            }

            assert!(!shown.contains('\u{200B}'), "{shown:?}");
            assert_eq!(
                shown.matches(r"/d/t\u{200b}x\ny").count(),
                library.matches(value).count(),
                "{shown:?} from {library:?}"
            );
            named += library.matches(value).count();
        }
        assert!(named > 0, "no message names the value");
    }

    // Foreign text's own line breaks stay, a CRLF one included, and so does a
    // blank line inside it.
    #[test]
    fn foreign_text_keeps_crlf_and_interior_blank_lines() {
        use selfie::parts::{ForeignText, Message, Part, Parts};

        let message: Message = [
            Part::Text("git: ".into()),
            Part::Foreign(ForeignText::for_tests("a\r\nb\n\nc")),
        ]
        .into_iter()
        .collect::<Parts>()
        .into();

        assert_eq!(composed(&message).as_str(), "git: a\nb\n\nc");
    }

    // Another program's text shows each line as a name: an invisible character,
    // a bidi control and a tab escaped, its line breaks kept, and none of the
    // blank lines at its end, so the words after it stay on its last line.
    #[test]
    fn foreign_text_shows_each_line_escaped() {
        use selfie::parts::{ForeignText, Message, Part, Parts};

        let message: Message = [
            Part::Text("git: ".into()),
            Part::Foreign(ForeignText::for_tests("a\u{200B}b\u{202E}\tc\nd\n\n")),
            Part::Text(". Then more.".into()),
        ]
        .into_iter()
        .collect::<Parts>()
        .into();

        assert_eq!(
            composed(&message).as_str(),
            "git: a\\u{200b}b\\u{202e}\\tc\nd. Then more."
        );
    }

    // What a command printed, quoted in a sentence, shows as its output does on
    // its own: its indents and the characters that shape an emoji stay. A redrawn
    // line keeps each of its states.
    #[test]
    fn output_in_a_sentence_shows_as_a_commands_output() {
        use selfie::commands::BoundedText;
        use selfie::parts::{Message, Part, Parts, SpecCommandText};

        let sentence = |command: &str, output: &str| {
            let message: Message = [
                Part::Text("'".into()),
                Part::SpecCommand(SpecCommandText::for_tests(command)),
                Part::Text("' failed: ".into()),
                Part::Output(std::borrow::Cow::Owned(BoundedText::bound(
                    output.as_bytes(),
                ))),
                Part::Text(". Then more.".into()),
            ]
            .into_iter()
            .collect::<Parts>()
            .into();
            composed(&message).into_string()
        };

        for (output, shown) in [
            ("one\r\n\n  two\r\n\n", "one\n\n  two"),
            ("10%\rdone\ta\u{202E}b", "10% | done a\\u{202e}b"),
            (
                "\u{26A0}\u{FE0F} erreur\u{A0}: x",
                "\u{26A0}\u{FE0F} erreur\u{A0}: x",
            ),
            ("", ""),
        ] {
            assert_eq!(
                sentence("run", output),
                format!("'run' failed: {shown}. Then more.")
            );
        }
        // A command's note goes under the line that holds it, ahead of the
        // rest of what the command printed.
        assert_eq!(
            sentence("r\u{200B}n", "one\n  two"),
            "'r\u{200B}n' failed: one\nEscaped: r\\u{200b}n\n  two. Then more."
        );
    }

    // Two package errors that no command renders itself are shown with their
    // environment and file escaped, one through `failure` and one as a
    // repository error.
    #[test]
    fn a_package_error_is_shown_with_its_values_escaped() {
        let environment = PackageError::EnvironmentNotFound {
            package_name: "a".to_string(),
            environment: "w\u{200B}k".to_string(),
            available_environments: Vec::new(),
            package_file: "/p/a.yml".into(),
            required_by: None,
        };
        let occupied = PackageError::PackagePathOccupied {
            name: "a".to_string(),
            file_path: "/p\u{200B}k/a.yml".into(),
        };

        let shown = failure(&OperationFailure::Package(environment)).into_string();
        assert_eq!(shown, r"Environment `w\u{200b}k` not found in package `a`");
        let shown = composed(&PackageRepoError::from(occupied)).into_string();
        assert_eq!(
            shown,
            r"Cannot create `a`: /p\u{200b}k/a.yml is already taken by something selfie did not find under that name; selfie will not write over it."
        );
    }

    // A repository failure shows its file and a symlink's destination escaped.
    #[test]
    fn a_repository_failure_is_shown_with_its_values_escaped() {
        use selfie::package::port::{SymlinkReason, UnwritableReason};

        let error = PackageRepoError::UnwritablePath {
            path: "/p\u{200B}k/a.yml".into(),
            reason: UnwritableReason::Symlink(SymlinkReason {
                to: Some("/else\u{200B}where".into()),
            }),
        };

        let shown = failure(&OperationFailure::from(error)).into_string();
        assert_eq!(
            shown,
            r"refusing to write /p\u{200b}k/a.yml: it is a symlink to '/else\u{200b}where'. Remove what is at that path, or choose another name."
        );
    }

    // A dependency failure shown as a failure says "Dependency error: " once.
    #[test]
    fn a_dependency_failure_is_shown_with_its_frame_once() {
        use selfie::package::event::DependencyFailure;

        let shown = failure(&OperationFailure::DependencyError(
            DependencyFailure::MissingDependency {
                package_name: "a".to_string(),
                dependency_name: "b".to_string(),
            },
        ))
        .into_string();

        assert_eq!(shown.matches("Dependency error: ").count(), 1, "{shown}");
    }
}
