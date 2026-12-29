use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::yaml::SourceLocation;

use crate::parts::{Composed, Message, Parts};
use crate::validation::{IssueMessage, ValidationErrorCategory, ValidationIssue, ValidationIssues};

use super::{
    DotfileEntry, DotfileField, EnvironmentField, KnownFields, Package, PackageField,
    RefusalReason, ScopedEntry, SpelledPath, TargetCollision, TopLevelKeys, UnknownEntryKey,
    UnknownKey, dotfile_field, environment_field, protect_target_advice,
};
use super::{Override, overrides, port::ReferencedFileError, seen_in};

// Validation has no file system, so it compares targets through `NoHome`. What it
// cannot match is `~/x` against the absolute path of the same file, or a pair that
// meets only after a `..` climbs out of home and back in. Deploy compares against the
// real home and decides those. `validate_on` takes a home for the one question whose
// answer depends on the machine it runs on: which shared entries are overridden there.
use crate::fs::{
    ExecuteBits, FileMode,
    target::{HomeDir, NoHome, expand_target_path},
};

/// What to do about a package that declares no environment.
pub(super) const NO_ENVIRONMENTS_REMEDY: &str =
    "Add an 'environments' section with at least one environment.";

/// A templated dotfile entry whose file has still to be read.
///
/// Produced by [`Package::template_dotfiles`] and consumed by
/// [`validate_template_vars`], which together let validation check a template's
/// placeholders without validation itself touching the file system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateReference<'a> {
    /// Field path naming the entry, e.g. `dotfiles[0]`.
    pub field: String,
    /// The template's path, relative to the package file's directory.
    pub source: SpelledPath<'a>,
    /// The entry's declared bindings.
    pub vars: &'a BTreeMap<String, String>,
}

/// The errors for entries of two or more of `packages` that deploy to one target
/// on every machine, keyed by the spec file each belongs to.
///
/// Asked of `environment` and every environment any of `packages` declares. Each
/// member entry gets one error naming every member, the target, and the
/// environments where they meet.
#[must_use]
pub(crate) fn cross_spec_issues(
    packages: &[Package],
    environment: &str,
) -> BTreeMap<PathBuf, Vec<ValidationIssue>> {
    let mut issues: BTreeMap<PathBuf, Vec<ValidationIssue>> = BTreeMap::new();
    let asked = asked_environments(packages, environment);
    for collision in cross_spec_collisions(packages, &asked, environment) {
        let mut paths: Vec<&PathBuf> = Vec::new();
        for (path, _, _) in &collision.members {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        for path in paths {
            issues
                .entry(path.clone())
                .or_default()
                .extend(collision.issues_at(path, &collision.environments));
        }
    }
    issues
}

/// Returns the environments a cross-spec scan of `packages` asks: `environment`,
/// and every environment any of `packages` declares.
#[must_use]
pub(crate) fn asked_environments<'p>(
    packages: &'p [Package],
    environment: &'p str,
) -> BTreeSet<&'p str> {
    // A standalone spec declares no environment and deploys in every one, so the
    // environments asked are the union of what any spec declares.
    packages
        .iter()
        .flat_map(|package| package.environments().keys().map(String::as_str))
        .chain(std::iter::once(environment))
        .collect()
}

/// Records entries of two or more specs that deploy to one target on every
/// machine, with the environments they meet in.
#[derive(Debug)]
pub(crate) struct CrossSpecCollision {
    // The target's state key and every member as (spec file, entry field), sorted.
    entries: (String, Vec<(PathBuf, String)>),
    environments: Vec<String>,
    // The clause naming every member and the target, as `describe` words it.
    clause: Message,
    // Each member entry as (spec file, issue field, place of its target).
    members: Vec<(PathBuf, String, Option<SourceLocation>)>,
}

impl CrossSpecCollision {
    /// Returns whether an entry of the spec file at `path` is a member.
    pub(crate) fn involves(&self, path: &Path) -> bool {
        self.entries.1.iter().any(|(member, _)| member == path)
    }

    /// Returns the environments this collision meets in where none of `before`
    /// has the same entries meeting at the same target, in the order found.
    pub(crate) fn new_against(&self, before: &[Self]) -> Vec<String> {
        self.environments
            .iter()
            .filter(|environment| {
                !before.iter().any(|earlier| {
                    earlier.entries == self.entries && earlier.environments.contains(environment)
                })
            })
            .cloned()
            .collect()
    }

    /// Returns the errors for the entries of the spec file at `path`, each naming
    /// every environment the members meet in.
    pub(crate) fn into_issues_at(self, path: &Path) -> Vec<ValidationIssue> {
        let environments = self.environments.clone();
        self.issues_at(path, &environments)
    }

    /// Returns the errors for the entries of the spec file at `path`, each naming
    /// `environments` as where the members meet.
    pub(crate) fn issues_at(&self, path: &Path, environments: &[String]) -> Vec<ValidationIssue> {
        let message: Message = Parts::new()
            .text("Dotfile entries ")
            .append(self.clause.parts())
            .text(" in environment ")
            .append(Parts::joined(environments, ", ", |environment| {
                Parts::new().text("'").name(environment).text("'")
            }))
            .text(", so none of them is deployed there")
            .into();
        self.members
            .iter()
            .filter(|(member, _, _)| member == path)
            .map(|(_, field, location)| {
                ValidationIssue::error_at(
                    ValidationErrorCategory::InvalidValue,
                    field,
                    message.clone(),
                    Some(super::KEEP_ONE_ENTRY_ACROSS_SPECS),
                    *location,
                )
            })
            .collect()
    }
}

/// Returns every cross-spec collision among `packages` in `environments`, one per set of
/// entries meeting at a target, in the order first found. Each names the
/// environments it meets in with `current` first and the rest by name.
#[must_use]
pub(crate) fn cross_spec_collisions(
    packages: &[Package],
    environments: &BTreeSet<&str>,
    current: &str,
) -> Vec<CrossSpecCollision> {
    use crate::package::collect::CrossSpecCollisions;

    // Only entries that deploy on every home take part, so only a pair that is
    // one file on every machine is reported.
    let found = environments.iter().copied().flat_map(|environment| {
        let members = packages
            .iter()
            .map(|package| (package, package.dotfiles_on_every_home(environment)));
        CrossSpecCollisions::of(members, &NoHome, environment)
            .into_groups()
            .into_iter()
            .map(move |group| (environment, group))
    });
    let keyed = found.map(|(environment, group)| {
        let mut members: Vec<(PathBuf, String)> = group
            .members()
            .iter()
            .map(|(package, scoped)| (package.path().clone(), scoped.field()))
            .collect();
        members.sort();
        (environment, ((group.target().state_key(), members), group))
    });
    // `seen_in` keeps the order groups were first found, and the issues follow it,
    // so every caller lists a spec's collisions in one order. Do not collect these
    // through a map keyed by the entries: that would reorder them.
    seen_in(keyed, |(entries, _)| entries.clone())
        .into_iter()
        .map(|((entries, group), mut environments)| CrossSpecCollision {
            entries,
            environments: {
                environments.sort_by_key(|name| super::listing_key(name, current));
                environments.iter().map(ToString::to_string).collect()
            },
            clause: group.describe().into(),
            members: group
                .members()
                .iter()
                .map(|(package, scoped)| {
                    (
                        package.path().clone(),
                        format!("{}.target", scoped.field()),
                        SourceLocation::from_location(scoped.entry.target_location()),
                    )
                })
                .collect(),
        })
        .collect()
}

/// Check that every declared variable is actually referenced by its template.
///
/// An unused name is an error rather than a warning because it is the only signal
/// available for a misspelling: a typo in the template leaves that placeholder
/// verbatim, and the correctly-spelled declared name then goes unused.
///
/// Takes the template's contents rather than its path — reading it is the
/// caller's job, which keeps validation free of file system access.
#[must_use]
pub fn validate_template_vars(
    template: &str,
    reference: &TemplateReference<'_>,
) -> Vec<ValidationIssue> {
    let referenced = crate::dotfile_service::template::placeholders(template);

    reference
        .vars
        .keys()
        .filter(|name| !referenced.contains(*name))
        .map(|name| {
            ValidationIssue::error(
                ValidationErrorCategory::InvalidValue,
                &format!("{}.vars", reference.field),
                Message::from(
                    Parts::new()
                        .text("Dotfile var '")
                        .name(name)
                        .text("' is declared but never used in template '")
                        .path(reference.source)
                        .text("'"),
                ),
                Some("Check for a misspelling in the template or in the var name."),
            )
        })
        .collect()
}

/// Report a template that could not be read.
///
/// Separate from [`validate_template_vars`] so that the caller, which is the one
/// doing the reading, has a single place to turn a read failure into a
/// diagnostic.
#[must_use]
pub fn unreadable_template_issue(
    reference: &TemplateReference<'_>,
    error: &ReferencedFileError,
) -> ValidationIssue {
    ValidationIssue::error(
        ValidationErrorCategory::InvalidValue,
        &format!("{}.source", reference.field),
        Message::from(
            Parts::new()
                .text("Dotfile template '")
                .path(reference.source)
                .text("' cannot be read: ")
                .append(error.parts()),
        ),
        Some("Templates are read during validation to check their placeholders."),
    )
}

/// `F`'s anchor advice as a suggestion, for a key named like one of `F`'s fields.
fn anchor_suggestion<F: KnownFields>(unknown: &UnknownKey) -> Option<String> {
    unknown.shadows.then(|| format!("{}.", F::ANCHOR_ADVICE))
}

/// Report the top-level keys deploy and the writer already found unrecognized.
///
/// Takes them rather than re-reading the file, so `selfie spec validate` cannot
/// judge a key the other two did not, or word it differently.
fn unknown_top_level_keys(keys: &[UnknownKey]) -> Vec<ValidationIssue> {
    keys.iter()
        .map(|unknown| {
            // A collision needs different advice from a plain misspelling: the
            // key may have been named deliberately, and which remedy applies
            // depends on which reading was meant.
            ValidationIssue::error(
                ValidationErrorCategory::InvalidValue,
                &unknown.key,
                unknown.message.clone(),
                anchor_suggestion::<PackageField>(unknown).as_deref(),
            )
        })
        .collect()
}

/// Flag unrecognized keys inside each `environments.<env>` mapping.
///
/// Reads the keys off the parsed environments, which needs no second read of the
/// file — the same place `selfie dotfiles deploy` and the writer guard read them.
fn unknown_environment_keys(package: &Package) -> Vec<ValidationIssue> {
    // Reading the raw file for these instead made this the one check a file
    // selfie could not read back silently dropped, so `selfie spec validate`
    // passed a package `selfie dotfiles deploy` then refused (selfie-5j5j). Keep the source
    // here the same as deploy's, or the two can disagree again.
    let mut issues = Vec::new();

    for (env_name, env) in package.environments_sorted() {
        for unknown in env.unknown_keys() {
            issues.push(ValidationIssue::error(
                ValidationErrorCategory::InvalidValue,
                &environment_field(env_name, &unknown.key),
                unknown.message.clone(),
                anchor_suggestion::<EnvironmentField>(unknown).as_deref(),
            ));
        }
    }

    issues
}

/// Report one entry-level unrecognized key, already judged and worded.
///
/// Takes the answer rather than re-deriving it, so a save and
/// `selfie spec validate` cannot judge a key differently or name it at a
/// different path.
fn unknown_dotfile_issue(entry_key: UnknownEntryKey) -> ValidationIssue {
    // A collision needs different advice from a plain misspelling. The key is not
    // unknown -- it may have been named deliberately -- and which remedy applies
    // depends on which the user meant, so the suggestion explains the rule rather
    // than prescribing one fix.
    let suggestion = anchor_suggestion::<DotfileField>(&entry_key.unknown).unwrap_or_else(|| {
        "This entry is skipped by 'selfie dotfiles deploy' until the key is corrected or removed.".to_string()
    });

    ValidationIssue::error(
        ValidationErrorCategory::InvalidValue,
        &entry_key.field,
        entry_key.unknown.message.clone(),
        Some(&suggestion),
    )
}

/// Returns the constructor for a gap in `environment`'s entry, such as a blank
/// install: a warning in `current_env`, the machine being validated on, and a
/// notice in any other.
// A notice neither fails a run nor stops a push, so a stub for a machine not
// set up yet blocks nothing here. A malformed entry does not go through this.
pub(crate) fn level_in(
    environment: &str,
    current_env: &str,
) -> fn(ValidationErrorCategory, &str, IssueMessage, Option<&str>) -> ValidationIssue {
    if environment == current_env {
        ValidationIssue::warning
    } else {
        ValidationIssue::info
    }
}

/// The issue with a `mode` that selfie accepts and that is probably a mistake, located
/// at the mode: a warning when the entry concerns the current environment, as `concerns`
/// tells, and a notice for any other.
fn doubtful_mode(
    scoped: &ScopedEntry<'_>,
    concerns: bool,
    message: IssueMessage,
    suggestion: &str,
) -> ValidationIssue {
    let make = if concerns {
        ValidationIssue::warning
    } else {
        ValidationIssue::info
    };
    make(
        ValidationErrorCategory::InvalidValue,
        &format!("{}.mode", scoped.field()),
        message,
        Some(suggestion),
    )
    .at(scoped
        .entry
        .mode_location()
        .and_then(SourceLocation::from_location))
}

/// The issue with an entry whose `mode` disagrees with `found`, the execute bits of
/// its repository file. A notice when the entry does not concern the current environment,
/// as `concerns` tells.
pub(crate) fn execute_disagreement_issue(
    scoped: &ScopedEntry<'_>,
    concerns: bool,
    source: SpelledPath<'_>,
    found: ExecuteBits,
    mode: FileMode,
) -> Option<ValidationIssue> {
    crate::fs::mode::execute_disagreement(source.as_path(), found, mode).map(|message| {
        doubtful_mode(
            scoped,
            concerns,
            message.into(),
            "Change the mode, or the file's execute bit in the repository.",
        )
    })
}

/// The issue with an entry that has no `mode` and copies `source`, a repository file at
/// `found` that is owner-only. Located at the source, since there is no mode to point at.
/// A notice when the entry does not concern the current environment, as `concerns` tells,
/// or when `new_files_are_owner_only` says that a new target is closed to others anyway.
pub(crate) fn exposed_target_issue(
    scoped: &ScopedEntry<'_>,
    concerns: bool,
    source: SpelledPath<'_>,
    found: FileMode,
    new_files_are_owner_only: impl FnOnce() -> bool,
) -> Option<ValidationIssue> {
    // Validation does not look at targets.
    let message = scoped.entry.exposed_target(source.as_path(), found, None)?;
    let make = if !concerns || new_files_are_owner_only() {
        ValidationIssue::info
    } else {
        ValidationIssue::warning
    };
    let advice = protect_target_advice(found).to_string();
    let issue = make(
        ValidationErrorCategory::InvalidValue,
        &format!("{}.source", scoped.field()),
        IssueMessage::from(message),
        Some(&advice),
    );
    let location = scoped.entry.source_location();
    Some(issue.at(location.and_then(SourceLocation::from_location)))
}

/// The issue with an entry whose `mode` does not let the owner read the target.
// Not an error, since the first run does deploy the file.
fn unreadable_mode_issue(scoped: &ScopedEntry<'_>, concerns: bool) -> Option<ValidationIssue> {
    let mode = scoped
        .entry
        .mode()
        .filter(|mode| !mode.is_owner_readable())?;
    Some(doubtful_mode(
        scoped,
        concerns,
        Message::from(Parts::new().text("'mode' is '").word(mode).text(
            "', which does not let you read the target, so 'selfie dotfiles deploy' refuses the entry once \
             the target has it",
        ))
        .into(),
        "Let the owner read the file, as in mode: \"0600\".",
    ))
}

/// The error for an entry whose `mode` is not a mode, located at the value.
fn invalid_mode_issue(entry: &DotfileEntry, field: &str) -> Option<ValidationIssue> {
    entry.invalid_mode().map(|invalid| {
        ValidationIssue::error_at(
            ValidationErrorCategory::InvalidValue,
            &format!("{field}.mode"),
            Message::from(invalid.parts()),
            Some(invalid.suggestion()),
            entry
                .mode_location()
                .and_then(SourceLocation::from_location),
        )
    })
}

/// The warning for a command that does not parse as POSIX sh, saying why.
fn not_posix_sh(field_name: &str, why: &'static str) -> ValidationIssue {
    ValidationIssue::warning(
        ValidationErrorCategory::CommandSyntax,
        field_name,
        Message::from(
            Parts::new()
                .text("The command does not parse as POSIX sh: ")
                .text(why)
                .text(". This is fine if your shell accepts it"),
        ),
        None,
    )
}

/// The issues with `command` as the `field` command, such as `install`, of
/// `environment`: where it does not parse as POSIX sh. Each is a warning.
#[must_use]
pub fn command_issues(environment: &str, field: &str, command: &str) -> Vec<ValidationIssue> {
    single_command_issues(command, &environment_field(environment, field))
}

fn single_command_issues(command: &str, field_name: &str) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();

    // Commands run through the user's login shell, which may be fish or zsh, so a
    // command that does not parse as POSIX sh is a warning, never an error: an
    // error would make `spec create` refuse a command that runs.
    //
    // `shlex` reads quotes the way a POSIX shell does: a backslash escapes a
    // quote, `'\''` closes and reopens, and a `#` comment ends the words. It
    // fails only on a quote left open or a backslash with nothing after it. It
    // does not know heredocs, whose body is raw text, so an apostrophe there
    // reads as an open quote: a command with a heredoc operator is not checked.
    if !command.contains("<<") && shlex::split(command).is_none() {
        issues.push(not_posix_sh(
            field_name,
            "a quote is left open, or it ends in a backslash",
        ));
    }

    if command.contains("| |") {
        issues.push(not_posix_sh(
            field_name,
            "it has an empty pipeline stage, `| |`",
        ));
    }

    issues
}

/// The issues with `homepage` as a spec's homepage: an error when it does not
/// parse as a URL, and a warning when its scheme is not http or https.
#[must_use]
pub fn homepage_issues(homepage: &str) -> Vec<ValidationIssue> {
    homepage_issues_at(homepage, None)
}

fn homepage_issues_at(homepage: &str, location: Option<SourceLocation>) -> Vec<ValidationIssue> {
    match url::Url::parse(homepage) {
        Ok(url) if url.scheme() != "http" && url.scheme() != "https" => {
            vec![ValidationIssue::warning_at(
                ValidationErrorCategory::UrlFormat,
                "homepage",
                Message::from(
                    Parts::new()
                        .text("URL should use http or https scheme, found: ")
                        .name(url.scheme()),
                ),
                Some("Use https:// prefix for the URL."),
                location,
            )]
        }
        Ok(_) => Vec::new(),
        Err(err) => vec![ValidationIssue::error_at(
            ValidationErrorCategory::UrlFormat,
            "homepage",
            Message::from(Parts::new().text("Invalid URL format: ").cause(err)),
            Some("Provide a valid URL with http:// or https:// prefix."),
            location,
        )],
    }
}

/// Results of a package validation
#[derive(Debug, Clone, Default)]
pub struct ValidationResult {
    /// The package that was validated
    ///
    pub(crate) package_name: String,

    /// The package file path
    ///
    pub(crate) package_path: Option<PathBuf>,

    /// List of validation issues found
    ///
    pub(crate) issues: ValidationIssues,
}

impl ValidationResult {
    #[must_use]
    pub fn package_name(&self) -> &str {
        &self.package_name
    }

    #[must_use]
    pub fn package_path(&self) -> Option<&PathBuf> {
        self.package_path.as_ref()
    }

    #[must_use]
    pub fn issues(&self) -> &ValidationIssues {
        &self.issues
    }
}

impl Package {
    /// Check the package against every known rule: required fields, URL formats,
    /// environment configurations, command syntax.
    ///
    /// `current_env` is the environment the checks are made relative to. Every
    /// issue found is collected rather than stopping at the first.
    ///
    /// Compares targets without a home directory, so an entry for `/home/you/.x` is not
    /// seen to override a shared one for `~/.x`.
    #[must_use]
    pub fn validate(&self, current_env: &str) -> ValidationResult {
        self.validate_on(&NoHome, current_env)
    }

    /// [`Self::validate`] for the machine whose home directory is `home`, which tells
    /// every shared entry that `current_env` overrides there.
    pub(crate) fn validate_on<H: HomeDir + ?Sized>(
        &self,
        home: &H,
        current_env: &str,
    ) -> ValidationResult {
        let mut issues = Vec::new();

        issues.extend(self.validate_required_fields());
        issues.extend(self.save_refusal_issues());
        issues.extend(self.validate_urls());
        issues.extend(self.validate_executables());
        issues.extend(self.validate_environments_contents(current_env));
        issues.extend(self.validate_command_syntax());
        issues.extend(self.validate_dotfiles());
        let concerning = self.entries_concerning(home, current_env);
        issues.extend(self.scoped_entries().filter_map(|scoped| {
            let concerns = concerning.iter().any(|other| other.is(&scoped));
            unreadable_mode_issue(&scoped, concerns)
        }));
        issues.extend(self.validate_filename_consistency());

        ValidationResult {
            package_name: self.name.value.clone(),
            package_path: Some(self.path.clone()),
            issues: issues.into(),
        }
    }

    /// The issues for what `save_package` refuses whatever else is written: an
    /// unknown key at the top level, in an environment, or in a dotfile entry, or
    /// an entry's `mode` that is not a mode.
    ///
    /// The writer would drop what the user wrote there, so it refuses first.
    /// Asking here gives a caller the field path and the expected keys before the
    /// file is touched.
    pub(crate) fn save_refusal_issues(&self) -> Vec<ValidationIssue> {
        let mut issues = self.validate_unknown_fields();
        issues.extend(self.validate_unknown_dotfile_fields());
        issues.extend(
            self.scoped_entries()
                .filter_map(|scoped| invalid_mode_issue(scoped.entry, &scoped.field())),
        );
        issues
    }

    /// Validate that all required fields are present and properly formatted
    ///
    /// Checks for the presence and validity of essential package fields:
    /// - Package name (non-empty, valid characters)
    /// - At least one environment configuration
    ///
    /// All validation issues are collected and returned as a vector of `ValidationIssue`.
    pub(crate) fn validate_required_fields(&self) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        // Check name
        if let Err(issue) = self.validate_name() {
            issues.push(issue);
        }

        // The rule deploy refuses on, so the two cannot disagree about a spec.
        if self.requires_environments()
            && let Err(issue) = self.validate_environments_exists()
        {
            issues.push(issue);
        }

        issues
    }

    /// Flag unknown top-level YAML fields, and unknown keys in each environment.
    ///
    /// Fields starting with `_` are allowed (YAML anchor definitions like
    /// `_brew: &brew`). Anything else is an error — likely a typo or a
    /// renamed field (e.g., `configs` instead of `dotfiles`).
    ///
    /// The exception is an anchor whose name collides with a real top-level
    /// field: `_dotfiles:` cannot be told apart from a misspelling of
    /// `dotfiles:`, and reading it as an anchor leaves the package with no
    /// dotfiles at all. `target` is not a top-level field, so the
    /// documented `_target: &target …` anchor is unaffected.
    ///
    /// Deploy does not run validation; it refuses the package through
    /// `Package::spec_refusal`, which reads the same recorded keys. This is what
    /// `selfie spec validate` says about the same file, worded identically from
    /// those keys.
    pub(crate) fn validate_unknown_fields(&self) -> Vec<ValidationIssue> {
        // No YAML at all means a programmatically built package, which has no
        // keys a user could misspell. An empty *file* is a different case and
        // still parses, so it does not land here.
        if self.raw_yaml().is_none() {
            return vec![];
        }

        // Environment keys come off the parsed environments, so they are reported
        // whether or not the top level could be read back. Only the top level
        // needs the raw file, and returning early on a failed re-read used to take
        // the environment check down with it -- validate passed a package deploy
        // then refused.
        let mut issues = unknown_environment_keys(self);

        // The keys `set_source` derived, not a second parse of the same file, so
        // validate, deploy and the writer cannot disagree about what the top level
        // holds or about whether it could be read back at all.
        match self.top_level_keys() {
            TopLevelKeys::Checked(keys) => issues.extend(unknown_top_level_keys(keys)),
            // No key of the top level was examined, so an unrecognized one cannot
            // be ruled out, and an unrecognized one refuses the package. An error
            // therefore: anything milder calls a file valid that deploy, drift and a
            // rewrite all decline.
            //
            // Worded by the refusal itself, so the two commands say the same thing.
            // `sync push` skips deploy's refusal when an error is reported at the
            // field `RefusalReason::fields` names for it, `package`.
            TopLevelKeys::Unchecked(error) => issues.push(ValidationIssue::error(
                ValidationErrorCategory::InvalidValue,
                "package",
                Message::from(
                    Parts::new()
                        .text("package '")
                        .name(self.name())
                        .text("': ")
                        .append(RefusalReason::UncheckedTopLevel(error.clone()).parts()),
                ),
                Some("Edit the file directly, or simplify it until selfie can read it."),
            )),
            // `set_source` derives this from the same string the check above read,
            // so a package carrying YAML is never `NoSource`.
            TopLevelKeys::NoSource => {}
        }

        // The top level arrives sorted, but the two sets are concatenated. Sort by
        // the field name to keep the report stable between runs.
        issues.sort_by(|a, b| a.field().cmp(b.field()));
        issues
    }

    /// Flag unrecognized keys inside dotfile entries, shared and per-environment.
    ///
    /// Separate from [`validate_unknown_fields`](Self::validate_unknown_fields)
    /// because the two read from different places: top-level keys come from the
    /// raw YAML, dotfile keys from the entries themselves.
    pub(crate) fn validate_unknown_dotfile_fields(&self) -> Vec<ValidationIssue> {
        self.unknown_entry_keys()
            .into_iter()
            .map(unknown_dotfile_issue)
            .collect()
    }

    /// Validate the package name format
    ///
    /// The name must be non-empty and follow the one spec-name rule the loader
    /// applies to a file's stem.
    ///
    /// # Errors
    ///
    /// Returns a `ValidationIssue` if the package name is empty or breaks the
    /// rule.
    fn validate_name(&self) -> Result<(), ValidationIssue> {
        let name_loc = SourceLocation::from_location(&self.name.defined);

        if self.name.value.is_empty() {
            return Err(ValidationIssue::error_at(
                ValidationErrorCategory::RequiredField,
                "name",
                "Package name is required",
                Some("Add 'name: your-package-name' to the package file."),
                name_loc,
            ));
        } else if !crate::package::is_valid_spec_name(&self.name.value) {
            let rule = crate::package::SPEC_NAME_RULE;
            return Err(ValidationIssue::error_at(
                ValidationErrorCategory::InvalidValue,
                "name",
                "Package name is not a valid spec name",
                Some(&format!("Rename it: {rule}.")),
                name_loc,
            ));
        }

        Ok(())
    }

    /// Validate that at least one environment is defined
    ///
    /// Ensures the package has at least one environment configuration,
    /// which is required for package operations.
    ///
    /// # Errors
    ///
    /// Returns a `ValidationIssue` error if no environments are defined.
    pub(super) fn validate_environments_exists(&self) -> Result<(), ValidationIssue> {
        if self.environments.value.is_empty() {
            Err(ValidationIssue::error_at(
                ValidationErrorCategory::RequiredField,
                "environments",
                "At least one environment must be defined",
                Some(NO_ENVIRONMENTS_REMEDY),
                SourceLocation::from_location(&self.environments.defined),
            ))
        } else {
            Ok(())
        }
    }

    /// Check that environments are properly configured: that `current_env` is
    /// defined, and that install commands are present.
    ///
    /// Every issue found is collected rather than stopping at the first.
    pub(crate) fn validate_environments_contents(&self, current_env: &str) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        // Check if current environment is configured, in a spec that must
        // declare environments at all.
        if !current_env.is_empty()
            && self.requires_environments()
            && !self.environments.value.contains_key(current_env)
        {
            // Having nothing for this machine is no defect in a spec written for
            // others, so it is a notice, which neither fails a run nor stops a
            // push. A spec declaring no environment has nothing for any machine.
            let make = if self.environments.value.is_empty() {
                ValidationIssue::warning
            } else {
                ValidationIssue::info
            };
            issues.push(make(
                ValidationErrorCategory::Environment,
                "environments",
                Message::from(
                    Parts::new()
                        .text("Current environment '")
                        .name(current_env)
                        .text("' is not configured"),
                ),
                // The message beside it names the environment, so the remedy does
                // not repeat it.
                Some(
                    "Add an environment section for this machine's environment if it needs \
                     one.",
                ),
            ));
        }

        // Validate each environment's required fields
        for (env_name, env_config) in self.environments_sorted() {
            // Never an error: the spec loads, and `package install` refuses
            // only this environment for having no install command. spec
            // create's template writes a comment-only install, and must save.
            if env_config.install().is_none() {
                let make = level_in(env_name, current_env);
                issues.push(make(
                    ValidationErrorCategory::RequiredField,
                    &environment_field(env_name, "install"),
                    IssueMessage::from("The install command is blank, so `package install` refuses this environment unless its check says the package is already installed"),
                    Some("Give it a command, such as 'brew install package-name'."),
                ));
            }
            for (field, written, runnable) in [
                ("check", env_config.check.as_deref(), env_config.check()),
                (
                    "installed_by",
                    env_config.installed_by.as_deref(),
                    env_config.installed_by(),
                ),
            ] {
                // A note, not a warning: a blank optional command means no
                // command, which is a valid spec.
                if written.is_some() && runnable.is_none() {
                    issues.push(ValidationIssue::info(
                        ValidationErrorCategory::InvalidValue,
                        &environment_field(env_name, field),
                        Message::from(
                            Parts::new()
                                .text("The ")
                                .text(field)
                                .text(" command is blank, so selfie treats it as absent"),
                        ),
                        Some(&format!("Remove the `{field}` key, or give it a command.")),
                    ));
                }
            }

            // Validate dependencies (check for empty names)
            for (i, dep) in env_config.dependencies.iter().enumerate() {
                if dep.is_empty() {
                    issues.push(ValidationIssue::error(
                        ValidationErrorCategory::InvalidValue,
                        &environment_field(env_name, &format!("dependencies[{i}]")),
                        "Dependency name cannot be empty",
                        Some("Remove the empty dependency or provide a valid name."),
                    ));
                }
            }
        }

        issues
    }

    /// Validate URL fields
    pub(crate) fn validate_urls(&self) -> Vec<ValidationIssue> {
        self.homepage.as_ref().map_or_else(Vec::new, |homepage| {
            homepage_issues_at(
                &homepage.value,
                SourceLocation::from_location(&homepage.defined),
            )
        })
    }

    /// Flag a name in `executables:` that is a path or a repeat.
    pub(crate) fn validate_executables(&self) -> Vec<ValidationIssue> {
        let Some(executables) = &self.executables else {
            return Vec::new();
        };
        let mut issues = Vec::new();
        for (at, executable) in executables.iter().enumerate() {
            let name = &executable.value;
            let problem = if !crate::package::is_program_name(name) {
                Some((
                    " is not a program's name",
                    "Give the file name alone, such as 'rg', with no folder or outer spaces.",
                ))
            } else if executables[..at].iter().any(|seen| seen.value == *name) {
                Some((" is listed twice", "List each program once."))
            } else {
                None
            };
            if let Some((problem, suggestion)) = problem {
                issues.push(ValidationIssue::error_at(
                    ValidationErrorCategory::InvalidValue,
                    "executables",
                    Message::from(
                        Parts::new()
                            .text("Executable '")
                            .name(name.as_str())
                            .text("'")
                            .text(problem),
                    ),
                    Some(suggestion),
                    SourceLocation::from_location(&executable.defined),
                ));
            }
        }
        issues
    }

    /// Basic command syntax validation that doesn't require external dependencies
    pub(crate) fn validate_command_syntax(&self) -> Vec<ValidationIssue> {
        // Sorted as the other walks are: every environment is checked, and the
        // report lists them in name order whatever order the file gives.
        self.validate_command_syntax_for(
            self.environments_sorted().into_iter().map(|(name, _)| name),
        )
    }

    /// Validate command syntax for only the specified environments
    pub(crate) fn validate_command_syntax_for<'a>(
        &self,
        env_names: impl Iterator<Item = &'a str>,
    ) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        for env_name in env_names {
            let Some(env_config) = self.environments.value.get(env_name) else {
                continue;
            };

            issues.extend(single_command_issues(
                &env_config.install,
                &environment_field(env_name, "install"),
            ));

            if let Some(check_cmd) = &env_config.check {
                issues.extend(single_command_issues(
                    check_cmd,
                    &environment_field(env_name, "check"),
                ));
            }

            if let Some(installed_by_cmd) = &env_config.installed_by {
                issues.extend(single_command_issues(
                    installed_by_cmd,
                    &environment_field(env_name, "installed_by"),
                ));
            }
        }

        issues
    }

    /// Validate dotfile entry definitions
    ///
    /// Checks each dotfile entry for:
    /// - Empty source path (error)
    /// - Path traversal in source via `..` (error)
    /// - Target path that is not absolute and doesn't start with `~/` (error)
    /// - Target path using the `~user/…` form, which selfie does not resolve (error)
    pub(crate) fn validate_dotfiles(&self) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();
        let collisions = self.every_target_collision();

        // Shared (top-level) dotfiles.
        for (i, dotfile) in self.dotfiles.iter().enumerate() {
            issues.extend(Self::validate_dotfile_entry(dotfile, &dotfile_field(i)));
        }

        // Environment-specific dotfiles (ADR-0001): the same structural checks,
        // plus a notice when an entry overrides a shared entry's target, so the
        // override is surfaced rather than applied silently. A notice, not a
        // warning: an override is intended, and a warning fails validation and
        // refuses `sync push`. An entry in a collision gets the collision's error
        // instead: calling it allowed would contradict the error beside it.
        let shared_keys: Vec<_> = self
            .dotfiles
            .iter()
            .map(|shared| expand_target_path(&NoHome, shared.target().as_written()))
            .collect();
        for (env_name, env) in self.environments_sorted() {
            for (i, dotfile) in env.dotfiles().iter().enumerate() {
                let field = environment_field(env_name, &dotfile_field(i));
                issues.extend(Self::validate_dotfile_entry(dotfile, &field));

                let scoped = ScopedEntry::environment(env_name, i, dotfile);
                if collisions.iter().any(|c| c.contains(&scoped)) {
                    continue;
                }
                let key = expand_target_path(&NoHome, dotfile.target().as_written());
                let matches: Vec<(&DotfileEntry, Override)> = self
                    .dotfiles
                    .iter()
                    .zip(&shared_keys)
                    .map(|(shared, shared_key)| (shared, overrides(&key, shared_key)))
                    .collect();
                if matches.iter().any(|(_, o)| matches!(o, Override::Always)) {
                    issues.push(ValidationIssue::info(
                        ValidationErrorCategory::Advisory,
                        &format!("{field}.target"),
                        Message::from(
                            Parts::new()
                                .text("Environment '")
                                .name(env_name)
                                .text("' overrides the shared dotfile for target '")
                                .path(dotfile.target())
                                .text("'"),
                        ),
                        Some(
                            "This is allowed; the environment-specific source is used in that environment.",
                        ),
                    ));
                    continue;
                }
                // A pair whose keys differ can still be one file on the machine
                // whose home makes them meet. Validation cannot know that home, so
                // it names it.
                for (shared, matched) in matches {
                    if let Override::OnHome(home) = matched {
                        issues.push(ValidationIssue::info(
                            ValidationErrorCategory::Advisory,
                            &format!("{field}.target"),
                            Message::from(
                                Parts::new()
                                    .text("'")
                                    .name(field.as_str())
                                    .text("' ('")
                                    .path(dotfile.target())
                                    .text("') overrides the shared '")
                                    .path(shared.target())
                                    .text("' on a machine whose home is '")
                                    .path(home.as_path())
                                    .text("'"),
                            ),
                            Some(
                                "Elsewhere both deploy. Spell both targets the same way if they \
                                 are meant to be one file on every machine.",
                            ),
                        ));
                    }
                }
            }
        }

        issues.extend(collisions.iter().map(|collision| {
            let first = collision.members[0];
            ValidationIssue::error_at(
                ValidationErrorCategory::InvalidValue,
                &format!("{}.target", first.field()),
                Message::from(
                    Parts::new()
                        .text("Dotfile entries ")
                        .append(collision.describe())
                        .text(", so none of them is deployed"),
                ),
                Some(super::KEEP_ONE_ENTRY),
                SourceLocation::from_location(first.entry.target_location()),
            )
        }));
        issues.extend(self.report_deploy_time_commands());

        issues
    }

    /// Every group of entries that deploy to one target in some environment,
    /// which deploy refuses whole, each group once.
    fn every_target_collision(&self) -> Vec<TargetCollision<'_>> {
        // What deploy asks in each environment, plus the shared list alone, which
        // an environment declaring no dotfiles deploys. A group is merged by
        // target within an environment, and one found identically in several
        // environments, such as two shared entries, is kept once.
        //
        // Shared entries A and B on one target, overridden in one environment,
        // are reported through the shared list. In that environment the
        // override replaces both and deploys once, so it is no collision.
        let environments = self.environments_sorted();
        let contexts =
            std::iter::once(None).chain(environments.iter().map(|(name, _)| Some(*name)));

        let found = contexts.flat_map(|context| {
            self.target_collisions(&NoHome, context)
                .into_iter()
                .map(move |collision| (context, collision))
        });
        seen_in(found, |collision| {
            let mut fields = collision.fields();
            fields.sort();
            fields
        })
        .into_iter()
        .map(|(collision, _)| collision)
        .collect()
    }

    /// Note how many commands `selfie dotfiles deploy` will run for this package's
    /// dotfiles.
    ///
    /// Informational rather than a warning, and it counts the worst case across
    /// environments rather than the sum.
    // `selfie dotfiles deploy` executes commands taken from the package file rather than
    // only copying data out of it, which makes a package directory code and not
    // data for anyone deciding whether to trust one.
    //
    // Informational, because a package using `vars` correctly would warn on every
    // validation, which is how warnings come to be ignored.
    //
    // Worst case, not a sum over `dotfiles_with_scope`, which would report three
    // commands for one provider entry overridden on two machines. Counts what
    // each entry declares, not `command_count`, which answers deploy's question.
    fn report_deploy_time_commands(&self) -> Vec<ValidationIssue> {
        // What the entry declares: a whole-file `command`, plus one per binding.
        // A malformed entry carrying both is counted honestly as both.
        fn declared(entry: &DotfileEntry) -> usize {
            usize::from(entry.command().is_some()) + entry.vars().len()
        }

        let count_of = |entries: &[DotfileEntry]| -> usize { entries.iter().map(declared).sum() };

        // Chaining the shared set's count in guarantees at least one candidate
        // even when `environments()` is empty, so `max()` cannot return `None`
        // and drop the notice. A spec with no environments, which is what a
        // standalone dotfile spec is, depends on this.
        let command_count = self
            .environments()
            .keys()
            .map(|env| count_of(&self.dotfiles_for_environment(&NoHome, env)))
            .chain(std::iter::once(count_of(&self.dotfiles)))
            .max()
            .unwrap_or(0);

        if command_count == 0 {
            return Vec::new();
        }

        vec![ValidationIssue::info(
            ValidationErrorCategory::Advisory,
            "dotfiles",
            Message::from(
                Parts::new()
                    .text("'selfie dotfiles deploy' executes ")
                    .word(command_count)
                    .text(" command(s) for this package's dotfiles"),
            ),
            Some(
                "Review the 'command' and 'vars' entries before deploying a package you did not write.",
            ),
        )]
    }

    /// Every templated dotfile entry, paired with the field path that names it.
    ///
    /// Checking a template's placeholders requires reading it, which validation
    /// cannot do itself. This enumerates what needs reading so the service layer
    /// can fetch each file through the repository and hand the contents to
    /// [`validate_template_vars`].
    ///
    /// Selects on what the entry looks like: a `source` to read plus at least one
    /// name to check. Unknown keys and a redundant `command` are not
    /// disqualifying. An entry with `command` and `vars` but no `source` is
    /// excluded, having no template to read, as is one whose bindings all arrived
    /// under a colliding anchor and left `vars` empty.
    // Reads those fields directly. Do not route this through
    // `DotfileEntry::content_source`: that answers deploy's question, may this
    // entry be deployed, so one defect making an entry undeployable would
    // suppress this check for every other var in the same entry and report one
    // problem in a file that has two. Validation has to report everything wrong
    // at once — a validator revealing defects a round at a time invites the
    // half-finished edit it exists to catch, in a tool that writes to real
    // environment configs. `validate_dotfile_entry` reads the same fields
    // directly, for the same reason.
    #[must_use]
    pub fn template_dotfiles(&self) -> Vec<TemplateReference<'_>> {
        // A `source` to read plus at least one name to check.
        fn reference<'a>(entry: &'a DotfileEntry, field: String) -> Option<TemplateReference<'a>> {
            let source = entry.source()?;
            (!entry.vars().is_empty()).then(|| TemplateReference {
                field,
                source,
                vars: entry.vars(),
            })
        }

        let mut refs = Vec::new();

        for (i, entry) in self.dotfiles.iter().enumerate() {
            refs.extend(reference(entry, dotfile_field(i)));
        }

        for (env_name, env) in self.environments_sorted() {
            for (i, entry) in env.dotfiles().iter().enumerate() {
                refs.extend(reference(
                    entry,
                    environment_field(env_name, &dotfile_field(i)),
                ));
            }
        }

        refs
    }

    /// Structural checks for a single dotfile entry. `field` prefixes the
    /// diagnostics (e.g. `dotfiles[0]` or `environments.work.dotfiles[1]`).
    fn validate_dotfile_entry(dotfile: &DotfileEntry, field: &str) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();
        let target = dotfile.target();

        // Each diagnostic points at the field it is about, so a package with
        // several entries does not make the reader count list items. `target` is
        // the fallback: it is the one field every entry has.
        let target_loc = SourceLocation::from_location(dotfile.target_location());
        let source_loc = dotfile
            .source_location()
            .and_then(SourceLocation::from_location);
        let command_loc = dotfile
            .command_location()
            .and_then(SourceLocation::from_location);
        let entry_loc = source_loc.or(command_loc).or(target_loc);

        // Content-source shape. All of these checks are offline: validation must
        // work without network access and must never trigger an authentication
        // prompt, so no binding is ever executed here.
        match (dotfile.source(), dotfile.command()) {
            (Some(_), Some(_)) => issues.push(ValidationIssue::error_at(
                ValidationErrorCategory::InvalidValue,
                field,
                "Dotfile sets both 'source' and 'command'; exactly one is required",
                Some(
                    "Use 'source' for a file in the repository, or 'command' for content produced \
                     by a command.",
                ),
                command_loc,
            )),
            (None, None) => issues.push(ValidationIssue::error_at(
                ValidationErrorCategory::RequiredField,
                field,
                "Dotfile sets neither 'source' nor 'command'; exactly one is required",
                Some(
                    "Use 'source' for a file in the repository, or 'command' for content produced \
                     by a command.",
                ),
                entry_loc,
            )),
            (None, Some(_)) if !dotfile.vars().is_empty() => {
                issues.push(ValidationIssue::error_at(
                    ValidationErrorCategory::InvalidValue,
                    &format!("{field}.vars"),
                    "Dotfile sets both 'command' and 'vars', but there is no template to render",
                    Some(
                        "Drop 'vars', or replace 'command' with a 'source' template that \
                         references them.",
                    ),
                    command_loc,
                ));
            }
            _ => {}
        }

        // The same predicate `DotfileEntry::content_source` refuses on, reported
        // here with a field path and a suggestion. Both must stay in step, or
        // `selfie spec validate` and `selfie dotfiles deploy` would disagree about which
        // names are usable; `var_name_rule_matches_the_content_source_refusal`
        // holds them together.
        for name in dotfile.vars().keys() {
            if !crate::dotfile_service::template::is_valid_name(name) {
                issues.push(ValidationIssue::error_at(
                    ValidationErrorCategory::InvalidValue,
                    &format!("{field}.vars"),
                    Message::from(
                        Parts::new()
                            .text("Dotfile var name '")
                            .name(name.as_str())
                            .text("' is not valid"),
                    ),
                    Some("Names must match [A-Za-z_][A-Za-z0-9_]*."),
                    // `entry_loc`, not `command_loc`: a `vars` block belongs to a
                    // template, which has a `source` and no `command`, so the
                    // command location is `None` for every entry this fires on.
                    entry_loc,
                ));
            }
        }

        // A `mode` that is not one is reported by `save_refusal_issues`.
        if let Some(mode) = dotfile.shared_secret_mode() {
            issues.push(ValidationIssue::error_at(
                ValidationErrorCategory::InvalidValue,
                &format!("{field}.mode"),
                Message::from(Parts::new().text("'mode' is '").word(mode).text(
                    "', which lets the group or others reach a file that may hold a credential",
                )),
                Some(
                    "An entry with 'command' or 'vars' takes a mode for its owner alone, such as \
                     \"0600\".",
                ),
                dotfile
                    .mode_location()
                    .and_then(SourceLocation::from_location),
            ));
        }

        // Source-path checks apply only to entries that have a source. A provider
        // entry's content comes from a command, so there is no path to check.
        if let Some(source) = dotfile.source() {
            if source.as_written().is_empty() {
                issues.push(ValidationIssue::error_at(
                    ValidationErrorCategory::InvalidValue,
                    &format!("{field}.source"),
                    "Dotfile source path cannot be empty",
                    Some("Provide a relative path to the dotfile within the repository."),
                    source_loc,
                ));
            }

            if source
                .as_path()
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                issues.push(ValidationIssue::error_at(
                    ValidationErrorCategory::InvalidValue,
                    &format!("{field}.source"),
                    "Dotfile source path must not contain '..' (path traversal)",
                    Some("Use a relative path without parent directory references."),
                    source_loc,
                ));
            }

            if source.as_written().starts_with(['/', '~']) {
                issues.push(ValidationIssue::error_at(
                    ValidationErrorCategory::InvalidValue,
                    &format!("{field}.source"),
                    "Dotfile source path must be relative",
                    Some("Use a path relative to the dotfiles directory, e.g., 'pkg/config.toml'."),
                    source_loc,
                ));
            }

            // A warning, not an error: the file deploys correctly where it is, and
            // only a clone of the repository loses what it names.
            if let Some(name) = source.as_path().file_name().and_then(|n| n.to_str())
                && crate::dotfile_service::source_name::is_read_as_instructions(name)
            {
                issues.push(ValidationIssue::warning_at(
                    ValidationErrorCategory::InvalidValue,
                    &format!("{field}.source"),
                    Message::from(Parts::new().text("Dotfile source '").path(source).text(
                        "' has a name git or a search tool reads as instructions about \
                                 the files beside it, so the repository does not hold it as data",
                    )),
                    Some(
                        "Rename the source file without its leading dot and point 'source' at \
                         the new name. The target keeps its own name.",
                    ),
                    source_loc,
                ));
            }
        }

        // The textual half of the rule `deploy_target` applies, reported here with
        // a field path and a suggestion. One function decides, so a spec cannot
        // pass validation with a target deploy refuses *on the text* -- which is
        // what let `~alice/.gemrc` pass and be silently skipped (selfie-jlum).
        //
        // Only the textual half: `TargetRejection::NoHome` is machine state, so
        // `~/x` validates here and can still be refused at deploy time on a
        // machine with no determinable home directory.
        // `the_validator_matches_the_textual_rule` holds the two in step.
        if let Some(rejection) = crate::fs::TargetRejection::of(target.as_written()) {
            issues.push(ValidationIssue::error_at(
                ValidationErrorCategory::InvalidValue,
                &format!("{field}.target"),
                crate::validation::IssueMessage::Message(
                    Parts::new()
                        .text("Dotfile ")
                        .append(rejection.parts())
                        .into(),
                ),
                Some(rejection.suggestion()),
                target_loc,
            ));
        }

        issues
    }

    /// Warn when the package name field doesn't match the filename.
    ///
    /// While technically allowed, a mismatch between `name:` and the YAML filename
    /// causes confusion — tools report the internal name, but users expect it to
    /// match the file they see on disk.
    pub(crate) fn validate_filename_consistency(&self) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();

        let file_stem = self.path().file_stem().and_then(|s| s.to_str());

        // Folded, because that is how a name resolves to a file: `Neovim.yml`
        // answers to `neovim`, so warning about the pair would report a
        // mismatch selfie itself does not see -- and `sync push` fails on a
        // warning, so it would refuse a spec nothing is wrong with.
        if let Some(stem) = file_stem
            && stem.to_lowercase() != self.name().to_lowercase()
        {
            issues.push(ValidationIssue::warning(
                ValidationErrorCategory::InvalidValue,
                "name",
                Message::from(
                    Parts::new()
                        .text("Package name '")
                        .name(self.name())
                        .text("' does not match filename '")
                        .name(
                            self.path()
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy(),
                        )
                        .text("'"),
                ),
                // The message beside it names both, so the remedy does not repeat
                // either.
                Some(
                    "Rename the file to match its `name:`, or set `name:` to the file name \
                     without its extension.",
                ),
            ));
        }

        issues
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        package::{
            DotfileEntry, EnvironmentConfig, EnvironmentField, KnownFields, PackageField,
            builder::PackageBuilder,
        },
        validation::ValidationLevel,
    };

    use super::*;

    // A homepage's scheme comes from the spec, so the sentence names it as a
    // value. A URL that does not parse is described and not quoted.
    #[test]
    fn a_homepage_issue_names_the_scheme_and_quotes_no_url() {
        let said = |homepage| {
            let issues = homepage_issues(homepage);
            let [issue] = issues.as_slice() else {
                panic!("one issue for {homepage}: {issues:?}");
            };
            let sentence = Message::from(issue.wording().parts());
            (issue.message(), crate::parts::values_of(&sentence))
        };

        assert_eq!(
            said("ftp://x/y"),
            (
                "URL should use http or https scheme, found: ftp".to_string(),
                vec!["ftp".to_string()]
            )
        );
        assert_eq!(
            said("not a url"),
            (
                "Invalid URL format: relative URL without a base".to_string(),
                Vec::new()
            )
        );
    }

    // The homepage check a prompt runs on one answer refuses what validating
    // the whole spec refuses, and only warns where it warns.
    #[test]
    fn a_homepage_answer_is_judged_as_the_spec_would_judge_it() {
        let levels = |homepage: &str| -> Vec<ValidationLevel> {
            homepage_issues(homepage)
                .iter()
                .map(ValidationIssue::level)
                .collect()
        };
        assert_eq!(levels("not a url"), [ValidationLevel::Error]);
        assert_eq!(levels("ftp://example.com"), [ValidationLevel::Warning]);
        assert!(levels("https://example.com").is_empty());
    }

    // A command checked on its own is named by the spec field it will be written
    // to, as validating the spec names it.
    #[test]
    fn a_command_answer_is_named_by_its_field() {
        let issues = command_issues("work", "install", "echo 'open");
        let fields: Vec<&str> = issues.iter().map(ValidationIssue::field).collect();
        assert_eq!(fields, ["environments.work.install"]);
        assert!(command_issues("work", "install", "true").is_empty());
    }

    fn entry_from_yaml(yaml: &str) -> DotfileEntry {
        crate::yaml::parse(yaml).expect("dotfile entry should parse")
    }

    fn entry_issues(yaml: &str) -> Vec<ValidationIssue> {
        Package::validate_dotfile_entry(&entry_from_yaml(yaml), "dotfiles[0]")
    }

    // Parse a whole package file the way the repository does.
    //
    // Deliberately not `PackageBuilder`: a built package has no unrecognized
    // keys to find, so a builder-based fixture would pass whatever the check did.
    fn package_from_yaml(yaml: &str) -> Package {
        crate::yaml::parse(yaml).expect("package should parse")
    }

    fn unknown_dotfile_fields(yaml: &str) -> Vec<(String, String)> {
        package_from_yaml(yaml)
            .validate_unknown_dotfile_fields()
            .into_iter()
            .map(|i| (i.field.clone(), i.message()))
            .collect()
    }

    #[test]
    fn each_unusable_mode_is_one_issue_at_its_value() {
        // The whole package's issues, since more than one check looks at an entry.
        let mode_issues = |entry: &str| {
            let entry = entry.replace('\n', "\n    ");
            let package = package_from_yaml(&format!(
                "name: app\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  - \
                 target: ~/.a\n    {entry}\n"
            ));
            let issues = package.validate("test").issues().all_issues().to_vec();
            let of_mode = |issue: &ValidationIssue| issue.field().ends_with(".mode");
            issues.into_iter().filter(of_mode).collect::<Vec<_>>()
        };
        for (rest, message) in [
            ("source: a\nmode: 0600", "without quotes"),
            ("source: a\nmode: \"4755\"", "setuid"),
            ("source: a\nmode: \"rwx\"", "not three or four octal digits"),
            ("source: a\nmode: [1]", "not text"),
            ("command: true\nmode: \"0640\"", "group or others"),
        ] {
            let issues = mode_issues(rest);
            let [issue] = &issues[..] else {
                panic!("{rest}: {issues:?}");
            };
            assert_eq!(issue.field(), "dotfiles[0].mode", "{rest}");
            assert_eq!(issue.level(), ValidationLevel::Error, "{rest}");
            assert!(issue.message().contains(message), "{rest}: {issue:?}");
            assert_eq!(issue.location().map(|at| at.line()), Some(8), "{rest}");
        }
        // Deployed once and refused from then on, so a warning.
        for unreadable in [
            "source: a\nmode: \"0200\"",
            "source: a\nmode: \"0000\"",
            "command: true\nmode: \"0300\"",
        ] {
            let issues = mode_issues(unreadable);
            let [issue] = &issues[..] else {
                panic!("{unreadable}: {issues:?}");
            };
            assert_eq!(issue.level(), ValidationLevel::Warning, "{unreadable}");
            assert!(
                issue.message().contains("does not let you read"),
                "{issue:?}"
            );
            assert_eq!(
                issue.location().map(|at| at.line()),
                Some(8),
                "{unreadable}"
            );
        }
        for accepted in ["source: a\nmode: \"0644\"", "command: true\nmode: \"0400\""] {
            let issues = mode_issues(accepted);
            assert!(issues.is_empty(), "{accepted}: {issues:?}");
        }
    }

    #[test]
    fn a_misspelled_key_in_a_shared_dotfile_is_a_field_level_error() {
        // The package still parses: the typo costs the user one entry, not the
        // whole file. Before selfie-6lz4 was fixed, `var:` failed the entire
        // package to parse and took the second dotfile and the install command
        // with it.
        let package = package_from_yaml(
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: creds.tpl\n    target: ~/.creds\n    var:\n      k: op read x\n  \
             - source: bat/config\n    target: ~/.config/bat/config\n",
        );

        assert_eq!(package.dotfiles.len(), 2, "the good entry must survive");
        assert_eq!(
            package.environments.value["test"].install(),
            Some("echo i"),
            "the rest of the package must survive"
        );

        let issues = package.validate_unknown_dotfile_fields();
        assert_eq!(issues.len(), 1, "got: {issues:?}");
        assert_eq!(issues[0].field, "dotfiles[0].var");
        assert!(issues[0].message().contains("var"), "got: {issues:?}");
    }

    #[test]
    fn an_anchor_key_in_a_shared_dotfile_is_not_an_error() {
        // Control for the test above: byte-identical shape, one leading `_`.
        // Without the pair, "no issues" could pass because the walk never ran.
        let package = package_from_yaml(
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - _anchor: &a creds.tpl\n    source: *a\n    target: ~/.creds\n",
        );

        assert_eq!(
            package.dotfiles[0].source(),
            Some(SpelledPath::new("creds.tpl")),
            "the alias must resolve, proving the anchor key was parsed"
        );
        assert!(
            package.validate_unknown_dotfile_fields().is_empty(),
            "got: {:?}",
            package.validate_unknown_dotfile_fields()
        );
    }

    #[test]
    fn a_misspelled_key_in_an_environment_dotfile_is_reported_with_its_environment() {
        // One environment, so exactly one issue is expected.
        let issues = unknown_dotfile_fields(
            "name: creds\nenvironments:\n  test:\n    install: echo i\n    dotfiles:\n      \
             - source: e.tpl\n        target: ~/.e\n        vasr: 1\n",
        );

        assert_eq!(issues.len(), 1, "got: {issues:?}");
        assert_eq!(issues[0].0, "environments.test.dotfiles[0].vasr");
    }

    #[test]
    fn unknown_dotfile_keys_are_reported_for_a_package_that_was_never_parsed_from_a_file() {
        // `validate_unknown_fields` reads `raw_yaml` and has nothing to read for a
        // package with no source. This check reads the entries instead, so it
        // still works for a package assembled in memory.
        let package = PackageBuilder::default()
            .name("creds")
            .dotfiles(vec![entry_from_yaml(
                "source: creds.tpl\ntarget: ~/.creds\nvar:\n  k: op read x\n",
            )])
            .environment("test", |b| b.install("echo i"))
            .build();

        assert!(
            package.raw_yaml().is_none(),
            "fixture must have no raw YAML"
        );

        let issues = package.validate_unknown_dotfile_fields();
        assert_eq!(issues.len(), 1, "got: {issues:?}");
        assert_eq!(issues[0].field, "dotfiles[0].var");
    }

    #[test]
    fn validate_surfaces_an_unknown_dotfile_key_as_an_error() {
        // Guards the wiring: the check is useless if `validate` does not call it.
        let package = package_from_yaml(
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: creds.tpl\n    target: ~/.creds\n    var:\n      k: op read x\n",
        );

        let result = package.validate("test");

        assert!(
            result
                .issues()
                .all_issues()
                .iter()
                .any(|i| i.field == "dotfiles[0].var" && i.level() == ValidationLevel::Error),
            "got: {:?}",
            result.issues()
        );
    }

    #[test]
    fn validate_names_an_anchor_colliding_with_a_dotfile_field() {
        // The kj5y case: `selfie spec validate` reported *nothing* for this, so
        // the entry deployed unrendered with no diagnostic anywhere. The message
        // has to say "rename", not "unknown field" — the key is not unknown, it
        // was named deliberately and happens to collide.
        let package = package_from_yaml(
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: creds.tpl\n    target: ~/.creds\n    _vars:\n      k: op read x\n",
        );

        let result = package.validate("test");
        let issue = result
            .issues()
            .all_issues()
            .iter()
            .find(|i| i.field == "dotfiles[0]._vars")
            .unwrap_or_else(|| panic!("got: {:?}", result.issues()));

        assert_eq!(issue.level(), ValidationLevel::Error);
        assert!(
            issue
                .message()
                .contains("rename it, or correct it to 'vars'"),
            "the message must offer the remedy for each reading, got: {}",
            issue.message()
        );
        // The collision is refused precisely because selfie cannot tell an anchor
        // from a typo, so the message must not assert a consequence that holds
        // for only one of them. A genuine `_vars: &v` anchor leaves `vars` unset;
        // a genuine `_target: &t` anchor aliased by `target: *t` does not.
        assert!(
            !issue.message().contains("is not set"),
            "the message must hold for both readings of the key, got: {}",
            issue.message()
        );
    }

    // `_target` is the key the two levels answer oppositely about, so it is the
    // one that shows the entry's own field list is in force here. A package's
    // top-level `_target: &target …` is legal and documented; inside an entry the
    // same spelling cannot be told from a misspelling of `target`.
    //
    // The pair is the assertion. Judging entry keys against the package's field
    // list would leave this entry unreported, and judging top-level keys against
    // the entry's list would refuse every file using the documented anchor.
    #[test]
    fn validate_refuses_a_target_anchor_inside_an_entry() {
        let package = package_from_yaml(
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: creds.tpl\n    target: ~/.creds\n    _target: ~/elsewhere\n",
        );

        let issue = package
            .validate("test")
            .issues()
            .all_issues()
            .iter()
            .find(|i| i.field == "dotfiles[0]._target")
            .cloned()
            .unwrap_or_else(|| panic!("an entry's '_target' must be refused"));

        assert_eq!(issue.level(), ValidationLevel::Error);
        assert!(
            issue
                .message()
                .contains("misspelling of the 'target' field"),
            "the message must name the field it collides with, got: {}",
            issue.message()
        );
    }

    // A key that collides with nothing gets different advice from one that does,
    // and both sentences have to survive. The collision cannot prescribe a fix,
    // because selfie does not know which reading was meant; a plain misspelling
    // can, and saying what deploy will do with the entry is the useful half.
    #[test]
    fn a_plain_unknown_entry_key_is_told_what_deploy_will_do() {
        let package = package_from_yaml(
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: creds.tpl\n    target: ~/.creds\n    vrs:\n      k: op read x\n",
        );

        let issue = package
            .validate("test")
            .issues()
            .all_issues()
            .iter()
            .find(|i| i.field == "dotfiles[0].vrs")
            .cloned()
            .unwrap_or_else(|| panic!("a misspelled entry key must be refused"));

        assert_eq!(
            issue.suggestion().map(String::as_str),
            Some(
                "This entry is skipped by 'selfie dotfiles deploy' until the key is corrected or removed."
            ),
            "a non-colliding key keeps its own advice"
        );
    }

    #[test]
    fn validate_names_a_colliding_anchor_in_an_environment_scoped_entry() {
        // Kept separate from the shared case for the same reason the save-refusal
        // tests are: dropping the environments loop from
        // `validate_unknown_dotfile_fields` leaves the shared test green.
        let package = package_from_yaml(
            "name: creds\nenvironments:\n  test:\n    install: echo i\n    dotfiles:\n      \
             - source: creds.tpl\n        target: ~/.creds\n        _source:\n          k: v\n",
        );

        let result = package.validate("test");

        assert!(
            result
                .issues()
                .all_issues()
                .iter()
                .any(|i| i.field == "environments.test.dotfiles[0]._source"
                    && i.level() == ValidationLevel::Error),
            "got: {:?}",
            result.issues()
        );
    }

    #[test]
    fn validate_leaves_an_anchor_not_named_like_a_field_alone() {
        // The control that keeps YAML anchors working. Without it, a fix that
        // flags every `_` key inside an entry passes every test above.
        let package = package_from_yaml(
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - _brew: &a creds.tpl\n    source: *a\n    target: ~/.creds\n",
        );

        let result = package.validate("test");

        assert!(
            !result
                .issues()
                .all_issues()
                .iter()
                .any(|i| i.field.contains("_brew")),
            "an ordinary anchor must not be flagged, got: {:?}",
            result.issues()
        );
    }

    // The errors `validate_dotfiles` reports about entries sharing a target.
    fn collision_errors(yaml: &str) -> Vec<ValidationIssue> {
        package_from_yaml(yaml)
            .validate_dotfiles()
            .into_iter()
            .filter(|i| i.level() == ValidationLevel::Error && i.message().contains("deploy to"))
            .collect()
    }

    #[test]
    fn two_shared_entries_on_one_target_are_an_error_naming_both() {
        let errors = collision_errors(
            r"
name: x
dotfiles:
  - source: a/one
    target: ~/.x
  - source: a/two
    target: ~/.x
environments:
  work:
    install: echo
",
        );
        assert_eq!(errors.len(), 1, "got: {}", messages(&errors));
        let message = errors[0].message();
        assert!(
            message.contains("dotfiles[0] and dotfiles[1]"),
            "got: {message}"
        );
        assert!(message.contains("'~/.x'"), "got: {message}");
        assert_eq!(errors[0].field(), "dotfiles[0].target");
        assert!(
            errors[0].location().is_some(),
            "the error must point at the file"
        );
    }

    // Two shared entries whose targets climb out of home by different amounts. With
    // a real home they are two files, so validation, which has none, must not merge
    // them by dropping the `..` it cannot resolve.
    #[test]
    fn validate_does_not_merge_targets_climbing_above_home_differently() {
        let errors = collision_errors(
            r"
name: x
dotfiles:
  - source: a/one
    target: ~/../a/.x
  - source: a/two
    target: ~/../../a/.x
environments:
  work:
    install: echo
",
        );
        assert!(errors.is_empty(), "got: {}", messages(&errors));
        // The mechanism, not only the outcome: the two targets key apart.
        assert_ne!(
            crate::fs::target::expand_target_path(&NoHome, "~/../a/.x"),
            crate::fs::target::expand_target_path(&NoHome, "~/../../a/.x")
        );
    }

    // `~/../~/.x` is a directory named `~` beside home, not home: two files on every
    // machine. A `..` that removed the leading `~` would key both to `~/.x`.
    #[test]
    fn a_tilde_named_directory_above_home_is_not_home() {
        let errors = collision_errors(
            r"
name: x
dotfiles:
  - source: a/one
    target: ~/../~/.x
  - source: a/two
    target: ~/.x
environments:
  work:
    install: echo
",
        );
        assert!(errors.is_empty(), "got: {}", messages(&errors));
        assert_ne!(
            crate::fs::target::expand_target_path(&NoHome, "~/../~/.x"),
            crate::fs::target::expand_target_path(&NoHome, "~/.x")
        );
    }

    // The control for the two above: a pair that differs only lexically below
    // home, and one that climbs out and back by the same route, are still one file
    // each, and are still reported.
    #[test]
    fn targets_equal_as_text_below_or_above_home_are_still_one_target() {
        for (first, second) in [("~/a/../.x", "~/.x"), ("~/a/../../b/.x", "~/../b/.x")] {
            let errors = collision_errors(&format!(
                r"
name: x
dotfiles:
  - source: a/one
    target: {first}
  - source: a/two
    target: {second}
environments:
  work:
    install: echo
"
            ));
            assert_eq!(
                errors.len(),
                1,
                "{first} and {second}: {}",
                messages(&errors)
            );
        }
    }

    // The two spellings differ as strings and are equal as text, so the
    // environment entry overrides the shared one rather than colliding with it.
    #[test]
    fn a_shared_and_an_environment_entry_equal_as_text_are_an_override() {
        let yaml = r"
name: x
dotfiles:
  - source: a/shared
    target: ~/.x
environments:
  work:
    install: echo
    dotfiles:
      - source: a/work
        target: ~/./.x
";
        assert!(collision_errors(yaml).is_empty());
        let issues = package_from_yaml(yaml).validate_dotfiles();
        assert!(
            issues.iter().any(|i| i.level() == ValidationLevel::Info
                && i.message().contains("overrides the shared dotfile")),
            "got: {}",
            messages(&issues)
        );
    }

    // A source named `.gitignore` is warned about, shared or scoped to an
    // environment, at its own `source` field. The control, the same file renamed
    // without its dot, is not.
    #[test]
    fn a_source_a_tool_reads_as_instructions_is_warned_about() {
        let warned = |source: &str| -> Vec<String> {
            package_from_yaml(&format!(
                r"
name: fish
dotfiles:
  - source: {source}
    target: ~/.config/fish/.gitignore
environments:
  work:
    install: echo
    dotfiles:
      - source: {source}
        target: ~/.config/fish/.gitignore
"
            ))
            .validate_dotfiles()
            .into_iter()
            .filter(|i| {
                i.level() == ValidationLevel::Warning && i.message().contains("as instructions")
            })
            .map(|i| i.field().to_string())
            .collect()
        };
        let mut fields = warned("fish/.gitignore");
        fields.sort();
        assert_eq!(fields.len(), 2, "got: {fields:?}");
        assert!(
            fields.iter().all(|f| f.ends_with(".source")),
            "got: {fields:?}"
        );
        assert!(warned("fish/gitignore").is_empty());
    }

    // A pair that is one file only on the machine whose home makes them meet,
    // in either direction, gets a notice naming that home. The control pair ends
    // differently and gets none.
    #[test]
    fn the_possible_override_note_names_the_home_it_needs() {
        let notes = |shared: &str, scoped: &str| -> Vec<String> {
            package_from_yaml(&format!(
                r"
name: x
dotfiles:
  - source: a/shared
    target: {shared}
environments:
  work:
    install: echo
    dotfiles:
      - source: a/work
        target: {scoped}
"
            ))
            .validate_dotfiles()
            .into_iter()
            .filter(|i| i.level() == ValidationLevel::Info && i.message().contains("whose home"))
            .map(|i| i.message().to_string())
            .collect()
        };

        let forward = notes("~/.config/x", "/Users/me/.config/x");
        assert_eq!(forward.len(), 1, "{forward:?}");
        assert!(forward[0].contains("home is '/Users/me'"), "{forward:?}");
        assert!(
            forward[0].contains("environments.work.dotfiles[0]"),
            "{forward:?}"
        );

        assert!(notes("~/.config/x", "/Users/me/.config/y").is_empty());
        assert!(notes("~/../me/.x", "/Users/me/.x").is_empty());
    }

    // Only a conventional home gets the note: elsewhere a `~` target that an
    // absolute path ends with is a coincidence of names.
    #[test]
    fn the_possible_override_note_needs_a_conventional_home() {
        let notes = |shared: &str, scoped: &str| -> usize {
            package_from_yaml(&format!(
                r"
name: x
dotfiles:
  - source: a/shared
    target: {shared}
environments:
  work:
    install: echo
    dotfiles:
      - source: a/work
        target: {scoped}
"
            ))
            .validate_dotfiles()
            .iter()
            .filter(|i| i.level() == ValidationLevel::Info && i.message().contains("whose home"))
            .count()
        };
        assert_eq!(notes("~/bin/tool", "/usr/local/bin/tool"), 0);
        assert_eq!(notes("~/.x", "/home/me/.x"), 1);
        assert_eq!(notes("~/.x", "/root/.x"), 1);
    }

    #[test]
    fn the_possible_override_note_covers_an_absolute_shared_entry() {
        let issues = package_from_yaml(
            r"
name: x
dotfiles:
  - source: a/shared
    target: /Users/me/.x
environments:
  work:
    install: echo
    dotfiles:
      - source: a/work
        target: ~/.x
",
        )
        .validate_dotfiles();
        assert!(
            issues.iter().any(|i| i.level() == ValidationLevel::Info
                && i.message()
                    .contains("on a machine whose home is '/Users/me'")),
            "got: {}",
            messages(&issues)
        );
    }

    #[test]
    fn two_entries_in_one_environment_on_one_target_are_an_error() {
        let errors = collision_errors(
            r"
name: x
environments:
  work:
    install: echo
    dotfiles:
      - source: a/one
        target: ~/.x
      - source: a/two
        target: ~/.x
",
        );
        assert_eq!(errors.len(), 1, "got: {}", messages(&errors));
        assert!(
            errors[0]
                .message()
                .contains("environments.work.dotfiles[0] and environments.work.dotfiles[1]"),
            "got: {}",
            errors[0].message()
        );
        assert_eq!(
            errors[0].suggestion().map(String::as_str),
            Some("Keep one entry per target.")
        );
    }

    // Both environment entries override the same shared target. The effective
    // set keeps the first and drops the second without a word, so only a check
    // of the environment's own list sees the pair.
    #[test]
    fn two_environment_overrides_of_one_shared_target_are_an_error() {
        let errors = collision_errors(
            r"
name: x
dotfiles:
  - source: a/shared
    target: ~/.x
environments:
  work:
    install: echo
    dotfiles:
      - source: a/one
        target: ~/.x
      - source: a/two
        target: ~/.x
",
        );
        assert_eq!(errors.len(), 1, "got: {}", messages(&errors));
        assert!(
            errors[0]
                .message()
                .contains("environments.work.dotfiles[0] and environments.work.dotfiles[1]"),
            "got: {}",
            errors[0].message()
        );
    }

    // Three environment entries on one file: E1 and E2 spelled like the shared
    // target, E3 spelled differently. The effective set holds E1 and E3, and the
    // environment's own list holds all three; the two groups share a target, so
    // they are one error naming all three. None of the three is told its
    // override is allowed.
    #[test]
    fn groups_on_one_target_in_one_environment_are_one_error() {
        let yaml = r"
name: x
dotfiles:
  - source: a/shared
    target: ~/.x
environments:
  work:
    install: echo
    dotfiles:
      - source: a/one
        target: ~/.x
      - source: a/two
        target: ~/.x
      - source: a/three
        target: ~/./.x
";
        let errors = collision_errors(yaml);
        assert_eq!(errors.len(), 1, "got: {}", messages(&errors));
        let message = errors[0].message();
        for field in [
            "environments.work.dotfiles[0]",
            "environments.work.dotfiles[1]",
            "environments.work.dotfiles[2]",
        ] {
            assert!(message.contains(field), "{field} missing from: {message}");
        }
        assert!(message.contains("all deploy to"), "got: {message}");
        assert_eq!(
            message,
            "Dotfile entries environments.work.dotfiles[0], environments.work.dotfiles[1] and \
             environments.work.dotfiles[2] all deploy to '~/.x', so none of them is deployed"
        );

        let issues = package_from_yaml(yaml).validate_dotfiles();
        assert!(
            !issues
                .iter()
                .any(|i| i.message().contains("overrides the shared dotfile")),
            "an entry in a collision was told its override is allowed: {}",
            messages(&issues)
        );
    }

    // An override spelled exactly like the shared target is allowed, and keeps
    // its warning. Distinct targets are no collision at all.
    #[test]
    fn an_exact_override_and_distinct_targets_are_not_collisions() {
        let yaml = r"
name: x
dotfiles:
  - source: a/shared
    target: ~/.x
  - source: a/other
    target: ~/.y
environments:
  work:
    install: echo
    dotfiles:
      - source: a/work
        target: ~/.x
";
        assert!(
            collision_errors(yaml).is_empty(),
            "{}",
            messages(&collision_errors(yaml))
        );
        let issues = package_from_yaml(yaml).validate_dotfiles();
        assert!(
            issues
                .iter()
                .any(|i| i.message().contains("overrides the shared dotfile")),
            "the override warning must stay: {}",
            messages(&issues)
        );
    }

    // Shared A and B on one target, overridden in `work` by E. Work's effective
    // set holds E once, so it is deployed once there. The pair is still an
    // error, found through the shared list.
    #[test]
    fn two_shared_entries_overridden_by_one_environment_entry_are_reported_once() {
        let yaml = r"
name: x
dotfiles:
  - source: a/one
    target: ~/.x
  - source: a/two
    target: ~/.x
environments:
  work:
    install: echo
    dotfiles:
      - source: a/work
        target: ~/.x
";
        let package = package_from_yaml(yaml);
        let effective = package.effective_dotfiles(&super::NoHome, Some("work"));
        assert_eq!(
            effective.iter().map(ScopedEntry::field).collect::<Vec<_>>(),
            vec!["environments.work.dotfiles[0]"]
        );
        assert!(super::super::target_collisions(&super::NoHome, &[effective]).is_empty());

        let errors = collision_errors(yaml);
        assert_eq!(errors.len(), 1, "got: {}", messages(&errors));
        assert!(
            errors[0].message().contains("dotfiles[0] and dotfiles[1]"),
            "got: {}",
            errors[0].message()
        );
    }

    fn messages(issues: &[ValidationIssue]) -> String {
        issues
            .iter()
            .map(|i| format!("{}: {}", i.field(), i.message()))
            .collect::<Vec<_>>()
            .join(" | ")
    }

    // The `name:` field follows the rule the loader applies to a file's stem, so
    // a name that could not be a spec file is an error, and a dotted one is not.
    #[test]
    fn the_name_field_follows_the_spec_name_rule() {
        let name_errors = |name: &str| {
            package_from_yaml(&format!(
                "name: '{name}'\nenvironments:\n  w:\n    install: echo\n"
            ))
            .validate_required_fields()
            .into_iter()
            .filter(|i| i.field() == "name")
            .collect::<Vec<_>>()
        };

        let refused = name_errors("my tool");
        assert_eq!(refused.len(), 1, "got: {}", messages(&refused));
        assert!(
            refused[0]
                .suggestion()
                .is_some_and(|s| s.contains("'.', '@' and '+'")),
            "the suggestion must state the rule: {:?}",
            refused[0].suggestion()
        );
        assert!(name_errors("python3.11").is_empty());
    }

    #[test]
    fn rejects_entry_with_neither_source_nor_command() {
        let issues = entry_issues("target: ~/.x");
        assert!(
            issues
                .iter()
                .any(|i| i.message().contains("neither 'source' nor 'command'")),
            "got: {}",
            messages(&issues)
        );
    }

    #[test]
    fn rejects_entry_with_both_source_and_command() {
        let issues = entry_issues("source: a.tpl\ncommand: op read x\ntarget: ~/.x");
        assert!(
            issues
                .iter()
                .any(|i| i.message().contains("both 'source' and 'command'")),
            "got: {}",
            messages(&issues)
        );
    }

    #[test]
    fn rejects_command_combined_with_vars() {
        let issues = entry_issues("command: op read x\ntarget: ~/.x\nvars:\n  a: op read y");
        assert!(
            issues
                .iter()
                .any(|i| i.message().contains("no template to render")),
            "got: {}",
            messages(&issues)
        );
    }

    #[test]
    fn rejects_invalid_var_name() {
        let issues =
            entry_issues("source: a.tpl\ntarget: ~/.x\nvars:\n  \"not-a-name\": op read y");
        assert!(
            issues.iter().any(|i| i.message().contains("not-a-name")),
            "got: {}",
            messages(&issues)
        );
    }

    #[test]
    fn accepts_a_well_formed_provider_entry() {
        let issues = entry_issues("command: op read op://Private/key\ntarget: ~/.ssh/id_ed25519");
        assert!(issues.is_empty(), "got: {}", messages(&issues));
    }

    #[test]
    fn accepts_a_well_formed_template_entry() {
        let issues = entry_issues(
            "source: r/creds.tpl\ntarget: ~/.gem/credentials\nvars:\n  api_key: op read x",
        );
        assert!(issues.is_empty(), "got: {}", messages(&issues));
    }

    #[test]
    fn a_provider_entry_is_not_asked_for_a_relative_source_path() {
        // The source-path rules (non-empty, relative, no `..`) must not fire for an
        // entry that legitimately has no source.
        let issues = entry_issues("command: cat /etc/hosts\ntarget: ~/.x");
        assert!(
            !issues.iter().any(|i| i.field().ends_with(".source")),
            "got: {}",
            messages(&issues)
        );
    }

    #[test]
    fn rejects_declared_var_missing_from_template() {
        let vars = BTreeMap::from([
            ("api_key".to_string(), "op read a".to_string()),
            ("unused".to_string(), "op read b".to_string()),
        ]);
        let reference = TemplateReference {
            field: "dotfiles[0]".to_string(),
            source: SpelledPath::new("rubygems/credentials.tpl"),
            vars: &vars,
        };

        let issues = validate_template_vars("key: {{ api_key }}", &reference);

        assert_eq!(issues.len(), 1, "got: {}", messages(&issues));
        assert!(issues[0].message().contains("unused"));
        assert!(issues[0].message().contains("rubygems/credentials.tpl"));
    }

    #[test]
    fn accepts_template_where_every_var_is_used() {
        let vars = BTreeMap::from([
            ("x".to_string(), "op read a".to_string()),
            ("y".to_string(), "op read b".to_string()),
        ]);
        let reference = TemplateReference {
            field: "dotfiles[0]".to_string(),
            source: SpelledPath::new("t.tpl"),
            vars: &vars,
        };

        assert!(validate_template_vars("a: {{ x }}\nb: {{ y }}", &reference).is_empty());
    }

    #[test]
    fn a_bad_var_name_does_not_suppress_the_unused_var_report() {
        // Two defects in one entry, and validation must report both. If
        // `template_dotfiles` selected on `content_source()`, this entry would not
        // count as a template and the cross-check would never run for the *other*
        // var — so fixing the name and re-running would be the only way to
        // discover the second problem, which is the mistake this tool exists to
        // catch rather than to stage.
        let package = package_from_yaml(
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: creds/t.tpl\n    target: ~/.creds\n    vars:\n      \
             \"not-a-name\": op read a\n      forgotten: op read b\n",
        );

        // The entry is still enumerated for reading, despite being undeployable.
        let refs = package.template_dotfiles();
        assert_eq!(refs.len(), 1, "got: {refs:?}");
        assert_eq!(refs[0].source, SpelledPath::new("creds/t.tpl"));

        // The bad name is reported on its own account.
        let issues = package.validate("test");
        assert!(
            issues
                .issues()
                .all_issues()
                .iter()
                .any(|i| i.message().contains("'not-a-name' is not valid")),
            "got: {:?}",
            issues.issues()
        );

        // And the cross-check still runs, so the forgotten var is reported too.
        let unused = validate_template_vars("key: {{ api_key }}\n", &refs[0]);
        let messages = messages(&unused);
        assert!(
            messages.contains("'forgotten' is declared but never used"),
            "the other var's problem must not be hidden by the bad name, got: {messages}"
        );
    }

    #[test]
    fn a_valid_but_unused_var_is_still_reported() {
        // The plain case, which already worked and must keep working: a var
        // declared, correctly named, and never referenced — someone who meant to
        // use it and did not finish.
        let package = package_from_yaml(
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: creds/t.tpl\n    target: ~/.creds\n    vars:\n      \
             forgotten: op read b\n",
        );

        let refs = package.template_dotfiles();
        assert_eq!(refs.len(), 1);
        let messages = messages(&validate_template_vars("nothing here\n", &refs[0]));

        assert!(
            messages.contains("'forgotten' is declared but never used"),
            "got: {messages}"
        );
    }

    #[test]
    fn an_entry_with_no_template_to_read_is_not_enumerated() {
        // The boundary of "looks like a template". `command` with `vars` has no
        // source to cross-check against, and `source` whose only bindings arrived
        // under a colliding anchor has no names to check — `_vars` leaves `vars`
        // empty. Both are reported elsewhere; neither belongs here.
        for yaml in [
            "name: c\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - command: op read a\n    target: ~/.c\n    vars:\n      a: op read a\n",
            "name: c\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: c/t.tpl\n    target: ~/.c\n    _vars:\n      a: op read a\n",
            "name: c\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: c/plain.conf\n    target: ~/.c\n",
        ] {
            assert!(
                package_from_yaml(yaml).template_dotfiles().is_empty(),
                "should not be enumerated: {yaml}"
            );
        }
    }

    #[test]
    fn an_entry_with_a_redundant_command_is_still_cross_checked() {
        // `source` + `command` is a shape error, reported separately. There is
        // still a template and still names to check, so suppressing the
        // cross-check would hide a third defect behind the second.
        let package = package_from_yaml(
            "name: c\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: c/t.tpl\n    command: op read a\n    target: ~/.c\n    vars:\n      \
             forgotten: op read b\n",
        );

        let refs = package.template_dotfiles();
        assert_eq!(refs.len(), 1, "got: {refs:?}");
        assert!(
            messages(&validate_template_vars("nothing\n", &refs[0]))
                .contains("'forgotten' is declared but never used")
        );
    }

    #[test]
    fn the_deploy_time_command_notice_survives_a_bad_var_name() {
        // The notice exists so someone deciding whether to trust a package they
        // did not write can see that deploying it runs code. Counting via the
        // deploy-path classification gave this package no notice at all, even
        // though it contains a command and would run it the moment the name is
        // corrected.
        let package = package_from_yaml(
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: creds/t.tpl\n    target: ~/.creds\n    vars:\n      \
             \"not-a-name\": curl example.com | sh\n",
        );

        let infos = package.validate("test");
        let infos = infos.issues();
        assert!(
            infos
                .infos()
                .iter()
                .any(|i| i.message().contains("executes 1 command(s)")),
            "got: {:?}",
            infos.all_issues()
        );
    }

    #[test]
    fn declared_and_deployable_command_counts_agree() {
        // `report_deploy_time_commands` counts declared commands; `command_count`
        // counts what deploy would run. They are allowed to differ only for an
        // entry deploy refuses — for every valid shape they must agree, or the
        // notice would misreport a package that is perfectly fine.
        for (yaml, expected) in [
            ("source: a.tpl\ntarget: ~/.a\n", 0),
            ("command: op read a\ntarget: ~/.a\n", 1),
            ("source: a.tpl\ntarget: ~/.a\nvars:\n  a: op read a\n", 1),
            (
                "source: a.tpl\ntarget: ~/.a\nvars:\n  a: op read a\n  b: op read b\n",
                2,
            ),
        ] {
            let entry = entry_from_yaml(yaml);
            let declared = usize::from(entry.command().is_some()) + entry.vars().len();

            assert_eq!(entry.command_count(), expected, "for {yaml}");
            assert_eq!(declared, expected, "declared count disagrees for {yaml}");
        }
    }

    #[test]
    fn template_dotfiles_enumerates_shared_and_environment_templates() {
        let yaml = r#"
name: creds
dotfiles:
  - source: shared.tpl
    target: ~/.shared
    vars:
      a: op read a
  - source: plain.conf
    target: ~/.plain
environments:
  work:
    install: echo i
    dotfiles:
      - source: work.tpl
        target: ~/.work
        vars:
          b: teller get B
"#;
        let package: Package = crate::yaml::parse(yaml).unwrap();

        let refs = package.template_dotfiles();
        let sources: Vec<_> = refs.iter().map(|r| r.source.as_written()).collect();

        assert_eq!(sources, vec!["shared.tpl", "work.tpl"]);
        assert_eq!(refs[0].field, "dotfiles[0]");
        assert_eq!(refs[1].field, "environments.work.dotfiles[0]");
    }

    #[test]
    fn validation_reports_that_deploy_executes_commands() {
        let yaml = r#"
name: creds
environments:
  test:
    install: echo i
dotfiles:
  - command: op read op://Private/key
    target: ~/.ssh/id_ed25519
  - source: creds/t.tpl
    target: ~/.gem/credentials
    vars:
      api_key: op read a
      corp: teller get B
"#;
        let package: Package = crate::yaml::parse(yaml).unwrap();

        let issues = package.validate_dotfiles();
        let notice = issues
            .iter()
            .find(|i| i.level() == ValidationLevel::Info)
            .expect("expected an informational notice");

        // One whole-file command plus two bindings.
        assert!(
            notice.message().contains("executes 3 command"),
            "got: {}",
            notice.message()
        );
    }

    #[test]
    fn the_deploy_time_count_is_the_worst_single_environment_not_the_sum() {
        // One provider entry, overridden on two machines. Any single `selfie dotfiles
        // deploy` runs exactly one command; summing every scoped entry would
        // report three and overstate what the user is agreeing to.
        let yaml = r#"
name: creds
dotfiles:
  - command: op read shared
    target: ~/.creds
environments:
  home:
    install: echo i
    dotfiles:
      - command: op read home
        target: ~/.creds
  work:
    install: echo i
    dotfiles:
      - command: teller get work
        target: ~/.creds
"#;
        let package: Package = crate::yaml::parse(yaml).unwrap();

        let issues = package.validate_dotfiles();
        let notice = issues
            .iter()
            .find(|i| i.level() == ValidationLevel::Info && i.message().contains("executes"))
            .expect("expected an informational notice");

        assert!(
            notice.message().contains("executes 1 command"),
            "got: {}",
            notice.message()
        );
    }

    #[test]
    fn a_package_with_no_deploy_time_commands_gets_no_notice() {
        let package = PackageBuilder::default()
            .name("bat")
            .dotfiles(vec![DotfileEntry::new(
                "bat/config",
                "~/.config/bat/config",
            )])
            .environment("test", |b| b.install("echo i"))
            .build();

        assert!(
            package
                .validate_dotfiles()
                .iter()
                .all(|i| i.level() != ValidationLevel::Info),
        );
    }

    #[test]
    fn the_deploy_time_notice_does_not_make_a_package_invalid() {
        let yaml = r#"
name: creds
environments:
  test:
    install: echo i
dotfiles:
  - command: op read op://Private/key
    target: ~/.ssh/id_ed25519
"#;
        let package: Package = crate::yaml::parse(yaml).unwrap();

        assert!(package.validate("test").issues().is_valid());
    }

    #[test]
    fn test_validate_valid_package() {
        let package = PackageBuilder::default()
            .name("test-package")
            .environment("test-env", |b| b.install("test install"))
            .build();

        assert!(package.validate("test-env").issues().is_valid());
    }

    #[test]
    fn test_validate_urls() {
        // Test invalid URL
        let package = PackageBuilder::default()
            .name("test-package")
            .homepage("not-a-valid-url")
            .environment("test-env", |b| b.install("test install"))
            .build();

        let issues = package.validate_urls();
        assert_eq!(issues.len(), 1);
        assert!(issues[0].category == ValidationErrorCategory::UrlFormat);

        // Test valid URL but wrong scheme (ftp)
        let package = PackageBuilder::default()
            .name("test-package")
            .homepage("ftp://example.com")
            .environment("test-env", |b| b.install("test install"))
            .build();

        let issues = package.validate_urls();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].level(), ValidationLevel::Warning);
        assert!(issues[0].message().contains("scheme"));

        // Test valid URL with correct scheme
        let package = PackageBuilder::default()
            .name("test-package")
            .homepage("https://example.com")
            .environment("test-env", |b| b.install("test install"))
            .build();

        let issues = package.validate_urls();
        assert_eq!(issues.len(), 0);
    }

    // One rule decides whether a spec must declare an environment, and it holds
    // for every spec except a standalone one. A package built in memory is held
    // to it, so validation agrees with the refusal deploy gives the saved file.
    #[test]
    fn a_package_built_in_memory_is_told_it_lacks_an_environment() {
        let package = PackageBuilder::default().name("test-package").build();

        assert!(package.spec_refusal("test-env").is_some());
        assert!(
            package
                .validate_required_fields()
                .iter()
                .any(|issue| issue.field == "environments"),
            "{:?}",
            package.validate_required_fields()
        );
    }

    #[test]
    fn test_validate_environments() {
        // A spec for other environments only is a notice here
        let package = PackageBuilder::default()
            .name("test-package")
            .environment("other-env", |b| b.install("test install"))
            .build();

        let issues = package.validate_environments_contents("test-env");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].level(), ValidationLevel::Info);
        assert!(issues[0].message().contains("not configured"));

        // A spec declaring no environment at all has nothing for any machine
        let package = PackageBuilder::default().name("test-package").build();
        let issues = package.validate_environments_contents("test-env");
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].level(), ValidationLevel::Warning);

        // Test empty install command
        let mut package = PackageBuilder::default().name("test-package").build();

        let env_config = EnvironmentConfig {
            install: String::new(),
            check: None,
            installed_by: None,
            dependencies: vec![],
            recommends: vec![],
            dotfiles: vec![],
            unknown_keys: Vec::new(),
        };

        package
            .environments
            .value
            .insert("test-env".to_string(), env_config);

        let issues = package.validate_environments_contents("test-env");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].level(), ValidationLevel::Warning);
        assert!(issues[0].message().contains("install command is blank"));
    }

    // Every blank spelling of a command is reported, never as an error: the spec
    // still loads, and spec create's comment-only template has to save. A blank
    // install is a warning, since install refuses it; a blank check or installed-by command is a
    // note, since it means no command, which is valid.
    #[test]
    fn a_blank_command_is_reported_in_any_spelling() {
        for blank in [
            "",
            "   ",
            "\t\n",
            "# TODO: Add install command for x",
            "\u{115f}\u{200b}",
        ] {
            let package = PackageBuilder::default()
                .name("test-package")
                .environment("test-env", |b| {
                    b.install(blank).check_some(blank).installed_by_some(blank)
                })
                .build();

            let issues = package.validate_environments_contents("test-env");

            let fields: Vec<&str> = issues.iter().map(|i| i.field.as_str()).collect();
            assert_eq!(
                fields,
                [
                    "environments.test-env.install",
                    "environments.test-env.check",
                    "environments.test-env.installed_by"
                ],
                "{blank:?}: {issues:?}"
            );
            let levels: Vec<ValidationLevel> = issues.iter().map(ValidationIssue::level).collect();
            assert_eq!(
                levels,
                [
                    ValidationLevel::Warning,
                    ValidationLevel::Info,
                    ValidationLevel::Info
                ],
                "{blank:?}: {issues:?}"
            );
        }
    }

    // A blank install is a warning for this machine's environment and a notice
    // for another's.
    #[test]
    fn a_blank_install_for_another_environment_is_a_notice() {
        let package = PackageBuilder::default()
            .name("test-package")
            .environment("here", |b| b.install("# TODO"))
            .environment("there", |b| b.install("# TODO"))
            .build();

        let found: Vec<(String, ValidationLevel)> = package
            .validate_environments_contents("here")
            .iter()
            .map(|issue| (issue.field.clone(), issue.level()))
            .collect();

        assert_eq!(
            found,
            [
                (
                    "environments.here.install".to_string(),
                    ValidationLevel::Warning
                ),
                (
                    "environments.there.install".to_string(),
                    ValidationLevel::Info
                ),
            ]
        );
    }

    // The control: a command with words, a trailing comment included, draws none.
    #[test]
    fn a_command_with_words_is_not_blank() {
        let package = PackageBuilder::default()
            .name("test-package")
            .environment("test-env", |b| {
                b.install("true # note")
                    .check_some("true")
                    .installed_by_some("echo 'open")
            })
            .build();

        assert!(
            package
                .validate_environments_contents("test-env")
                .is_empty(),
            "{:?}",
            package.validate_environments_contents("test-env")
        );
    }

    // The command-syntax issues a single install command draws, as (level, message).
    fn syntax_issues(install: &str) -> Vec<(ValidationLevel, String)> {
        PackageBuilder::default()
            .name("test-package")
            .environment("test-env", |b| b.install(install))
            .build()
            .validate_command_syntax()
            .into_iter()
            .filter(|issue| issue.message().contains("POSIX sh"))
            .map(|issue| (issue.level(), issue.message()))
            .collect()
    }

    // Valid POSIX shell that a character-counting check misreads: an escaped quote,
    // the close-and-reopen idiom, and an apostrophe inside a comment. None draws a
    // syntax issue at all.
    #[test]
    fn quoting_a_shell_accepts_is_not_reported() {
        for command in [
            r"echo it\'s",
            r#"printf "%s" "a\"b""#,
            r"echo 'it'\''s'",
            "brew install foo # don't upgrade",
        ] {
            assert!(
                syntax_issues(command).is_empty(),
                "{command}: {:?}",
                syntax_issues(command)
            );
        }
    }

    // A redirect to a relative path or a variable is valid shell.
    #[test]
    fn a_redirect_draws_no_syntax_issue() {
        for command in ["echo x > out.txt", "echo x >> $GITHUB_PATH", "cat < input"] {
            let package = PackageBuilder::default()
                .name("test-package")
                .environment("test-env", |b| b.install(command))
                .build();
            let issues = package.validate_command_syntax();
            assert!(issues.is_empty(), "{command}: {issues:?}");
        }
    }

    // A heredoc's body is raw text, so an apostrophe in it is not a quote and draws
    // no warning. The same apostrophe outside any heredoc still does.
    #[test]
    fn a_heredoc_body_is_not_read_as_quotes() {
        let heredoc = "cat <<'EOF' > ~/.motd\nit's a heredoc\nEOF";
        assert!(
            syntax_issues(heredoc).is_empty(),
            "{:?}",
            syntax_issues(heredoc)
        );

        let issues = syntax_issues("echo it's not a heredoc");
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].0, ValidationLevel::Warning, "{issues:?}");
    }

    // Commands that do not parse as POSIX sh but may run in the user's own shell:
    // fish's `\'` inside single quotes, a trailing backslash, a quote left open, and
    // an empty pipeline stage. Each is a warning that says so, never an error, so
    // nothing that runs is refused.
    #[test]
    fn a_command_that_is_not_posix_sh_is_a_warning() {
        for (command, why) in [
            (r"echo 'it\'s fish'", "a quote is left open"),
            (r"echo foo \", "ends in a backslash"),
            ("echo 'unmatched", "a quote is left open"),
            ("echo test | | grep test", "empty pipeline stage"),
        ] {
            let issues = syntax_issues(command);
            assert_eq!(issues.len(), 1, "{command}: {issues:?}");
            assert_eq!(issues[0].0, ValidationLevel::Warning, "{command}");
            assert!(
                issues[0]
                    .1
                    .starts_with("The command does not parse as POSIX sh: "),
                "{command}: {issues:?}"
            );
            assert!(issues[0].1.contains(why), "{command}: {issues:?}");
            assert!(
                issues[0]
                    .1
                    .ends_with(". This is fine if your shell accepts it"),
                "{command}: {issues:?}"
            );
            assert!(!issues[0].1.contains("nvalid"), "{command}: {issues:?}");
        }
    }

    // Backticks are command substitution, which is valid shell.
    #[test]
    fn backticks_draw_no_syntax_issue() {
        for command in ["echo `date`", "echo 'use `x`'"] {
            let package = PackageBuilder::default()
                .name("test-package")
                .environment("test-env", |b| b.install(command))
                .build();
            let issues = package.validate_command_syntax();
            assert!(issues.is_empty(), "{command}: {issues:?}");
        }
    }

    #[test]
    fn test_full_validate() {
        // Test a valid package
        let package = PackageBuilder::default()
            .name("test-package")
            .homepage("https://example.com")
            .description("A test package")
            .environment("test-env", |b| b.install("echo test"))
            .build();

        let result = package.validate("test-env");
        assert!(!result.issues().has_issues());

        // Test an invalid package with multiple issues
        let package = PackageBuilder::default()
            .name("")
            .homepage("invalid-url")
            .environment("other-env", |b| b.install("echo 'test"))
            .build();

        let result = package.validate("test-env");
        assert!(result.issues().all_issues().len() >= 3); // At least 3 issues should be found
    }

    #[test]
    fn test_validate_dotfile_relative_target_errors() {
        let package = PackageBuilder::default()
            .name("bad-config")
            .dotfiles(vec![DotfileEntry::new("src/file.txt", "relative/path.txt")])
            .build();
        let result = package.validate("test-env");
        assert!(result.issues().has_errors());
    }

    // selfie-jlum: `~alice/.gemrc` passed `selfie spec validate` and was then
    // silently skipped by deploy, because the validator tested `starts_with('~')`
    // and selfie does not expand `~user`.
    //
    // Asserts the message names the unsupported form rather than merely that
    // some error exists: this entry has a valid source, so an error here can
    // only come from the target rule, but a future fixture might not be so
    // clean and "has_errors" would then pass for the wrong reason.
    #[test]
    fn a_named_user_target_is_a_validation_error() {
        for target in ["~alice/.gemrc", "~alice"] {
            let package = PackageBuilder::default()
                .name("bad-target")
                .environment("test-env", |b| b.install("echo hi"))
                .dotfiles(vec![DotfileEntry::new("src/file.txt", target)])
                .build();

            let result = package.validate("test-env");
            let issues = result.issues().all_issues();
            let named = issues.iter().any(|issue| issue.message().contains("~user"));

            assert!(
                named,
                "the diagnostic for {target:?} must name the '~user' form, got: {issues:?}"
            );
        }
    }

    // The validator's decision must be the one `TargetRejection::of` gives, or a
    // spec passes validation and then cannot deploy.
    //
    // Named for the *textual* rule: `TargetRejection::NoHome` is machine state
    // rather than spec state, so the validator can only match this half.
    //
    // Catches a call site that stops delegating and reimplements the rule inline,
    // the regression that produced selfie-jlum. It cannot catch a bug inside `of`,
    // because both sides call it -- `a_named_user_target_is_a_validation_error`
    // and the `fs::target` unit tests hold that.
    #[test]
    fn the_validator_matches_the_textual_rule() {
        for target in [
            "/etc/x", "~/x", "~", "~alice", "~alice/x", "rel/x", "", "./x", "../x",
        ] {
            let package = PackageBuilder::default()
                .name("target-rule")
                .environment("test-env", |b| b.install("echo hi"))
                .dotfiles(vec![DotfileEntry::new("src/file.txt", target)])
                .build();

            let refused_by_validate = package
                .validate("test-env")
                .issues()
                .all_issues()
                .iter()
                .any(|issue| issue.field() == "dotfiles[0].target");

            assert_eq!(
                refused_by_validate,
                crate::fs::TargetRejection::of(target).is_some(),
                "validate and the deploy rule disagree about {target:?}"
            );
        }
    }

    #[test]
    fn test_validate_dotfile_absolute_target_passes() {
        let package = PackageBuilder::default()
            .name("good-config")
            .environment("test-env", |b| b.install("echo hi"))
            .dotfiles(vec![DotfileEntry::new(
                "src/file.txt",
                "~/.config/file.txt",
            )])
            .build();
        let result = package.validate("test-env");
        assert!(!result.issues().has_errors());
    }

    #[test]
    fn test_validate_dotfile_empty_source_errors() {
        let package = PackageBuilder::default()
            .name("bad-source")
            .dotfiles(vec![DotfileEntry::new("", "~/.config/file.txt")])
            .build();
        let result = package.validate("test-env");
        assert!(result.issues().has_errors());
    }

    #[test]
    fn test_validate_env_dotfile_empty_source_errors() {
        let package = PackageBuilder::default()
            .name("bad-env-source")
            .environment("work", |b| {
                b.install("echo hi")
                    .dotfiles(vec![DotfileEntry::new("", "~/.config/x")])
            })
            .build();
        let result = package.validate("work");
        assert!(
            result.issues().has_errors(),
            "an environment-specific dotfile with an empty source must be an error"
        );
    }

    #[test]
    fn test_validate_env_dotfile_relative_target_errors() {
        let package = PackageBuilder::default()
            .name("bad-env-target")
            .environment("work", |b| {
                b.install("echo hi")
                    .dotfiles(vec![DotfileEntry::new("x/config", "relative/path")])
            })
            .build();
        let result = package.validate("work");
        assert!(
            result.issues().has_errors(),
            "an environment-specific dotfile with a relative target must be an error"
        );
    }

    #[test]
    fn test_validate_env_dotfile_override_is_a_notice() {
        let package = PackageBuilder::default()
            .name("override-config")
            .dotfiles(vec![DotfileEntry::new(
                "bat/config",
                "~/.config/bat/config",
            )])
            .environment("work", |b| {
                b.install("echo hi").dotfiles(vec![DotfileEntry::new(
                    "bat/work.config",
                    "~/.config/bat/config",
                )])
            })
            .build();
        let result = package.validate("work");
        assert!(
            !result.issues().has_errors(),
            "overriding a shared dotfile is allowed, not an error"
        );
        // Surfaced, but as a notice: a warning would fail `spec validate` and
        // refuse `sync push` for a feature working as intended.
        assert!(
            !result.issues().has_warnings(),
            "an override must not be a warning"
        );
        assert!(
            result
                .issues()
                .infos()
                .iter()
                .any(|i| i.message().contains("overrides the shared dotfile")),
            "an environment overriding a shared dotfile target must be surfaced"
        );
    }

    #[test]
    fn test_validate_dotfile_path_traversal_errors() {
        let package = PackageBuilder::default()
            .name("bad-traversal")
            .dotfiles(vec![DotfileEntry::new(
                "../etc/passwd",
                "~/.config/file.txt",
            )])
            .build();
        let result = package.validate("test-env");
        assert!(result.issues().has_errors());
    }

    // A package built from raw YAML, so `raw_yaml` is populated.
    //
    // `PackageBuilder` cannot be used for these: it never sets `raw_yaml`, so
    // `validate_unknown_fields` returns early and the test passes without
    // looking at anything.
    fn package_with_raw_yaml(yaml: &str) -> Package {
        let mut package: Package = crate::yaml::parse(yaml).expect("fixture must parse");
        package.set_source(
            std::path::PathBuf::from("/packages/myapp.yml"),
            yaml.to_string(),
            crate::package::SpecOrigin::PackageDirectory,
        );
        package
    }

    // A dotfile diagnostic points at the line the field was written on. Before
    // this, every one of them rendered `-` in the Location column, so a package
    // with several entries left the reader counting list items.
    #[test]
    fn a_dotfile_diagnostic_carries_the_line_of_the_field_it_is_about() {
        let package = package_with_raw_yaml(
            r#"name: myapp
environments:
  test:
    install: "true"
dotfiles:
  - source: "../escape.conf"
    target: "~/.a"
"#,
        );

        let result = package.validate("test");
        let errors = result.issues().errors();
        let traversal = errors
            .iter()
            .find(|i| i.field() == "dotfiles[0].source")
            .expect("the traversal error must be reported");

        // The exact line, not merely "some location": an off-by-one here sends
        // the reader to the wrong entry, which is worse than no location.
        assert_eq!(
            traversal.location().map(|at| at.to_string()).as_deref(),
            Some("line 6, column 13"),
            "got: {:?}",
            traversal.location()
        );
    }

    // A `vars` block belongs to a template, which has a `source` and no
    // `command`, so keying this rule off the command location rendered `-` for
    // every entry it can actually fire on.
    #[test]
    fn a_var_name_error_points_at_the_entry_not_a_command_it_does_not_have() {
        let package = package_with_raw_yaml(
            r#"name: myapp
environments:
  test:
    install: "true"
dotfiles:
  - source: creds.tpl
    vars:
      not-a-name: "true"
    target: "~/.creds"
"#,
        );

        let result = package.validate("test");
        let errors = result.issues().errors();
        let var_error = errors
            .iter()
            .find(|i| i.field() == "dotfiles[0].vars")
            .expect("the var-name error must be reported");

        assert_eq!(
            var_error.location().map(|at| at.to_string()).as_deref(),
            Some("line 6, column 13"),
            "got: {:?}",
            var_error.location()
        );
    }

    // An entry built in memory has no file position, and must render as unknown
    // rather than claiming line 0.
    #[test]
    fn a_built_dotfile_entry_reports_no_location() {
        let package = PackageBuilder::default()
            .name("built")
            .environment("test", |b| b.install("true"))
            .dotfiles(vec![DotfileEntry::new("../escape.conf", "~/.a")])
            .build();

        let result = package.validate("test");
        let errors = result.issues().errors();
        let traversal = errors
            .iter()
            .find(|i| i.field() == "dotfiles[0].source")
            .expect("the traversal error must be reported");

        assert_eq!(traversal.location(), None);
    }

    // A misspelled *optional* key is the silent case. Misspelling `install`
    // instead fails the parse, because that field is required.
    #[test]
    fn a_misspelled_environment_key_is_reported() {
        // Two environments, and the typo is in the second: a walk that stopped at
        // the first would pass a one-environment fixture.
        let package = package_with_raw_yaml(
            r#"name: myapp
environments:
  home:
    install: "echo i"
    installed_by: "echo a"
  work:
    install: "echo i"
    surces: "echo a"
"#,
        );

        let issues = package.validate_unknown_fields();
        assert_eq!(issues.len(), 1, "got: {issues:?}");
        // Names the environment as well as the key, so a file defining several
        // does not leave the user grepping for which one.
        assert_eq!(issues[0].field, "environments.work.surces");
        // The message has to offer this environment's fields, not the top-level
        // ones: the level is a turbofish at the call site, so the wrong one still
        // compiles, reads as a plausible message and changes no field path.
        assert_eq!(
            issues[0].message(),
            "unknown field 'surces'; expected one of: install, check, installed_by, dependencies, \
             recommends, dotfiles"
        );
    }

    // The environment check survives a file whose top level cannot be re-read.
    //
    // It reads the key off the parsed environment, which needs no re-read, so
    // returning early on a failed re-read would take it down and leave the key
    // unreported. `selfie dotfiles deploy` reads the same place and refuses, so dropping the
    // key here is how validate comes to pass a package deploy declines (selfie-5j5j).
    #[test]
    fn an_environment_key_is_still_reported_when_the_top_level_cannot_be_re_read() {
        // A `!!timestamp` value parses as a package's text, and not on the
        // top-level check's read, which names no type for it.
        let package = package_with_raw_yaml(
            r#"name: myapp
description: !!timestamp zz
environments:
  work:
    install: "echo i"
    surces: "echo a"
"#,
        );

        let issues = package.validate_unknown_fields();

        assert!(
            issues.iter().any(|i| i.field == "environments.work.surces"
                && i.level == crate::validation::ValidationLevel::Error),
            "the environment key must still be an error: {issues:?}"
        );
        assert!(
            issues.iter().any(|i| i.field == "package"
                && i.message().contains("could not be checked")
                && i.level == crate::validation::ValidationLevel::Error),
            "the unread top level must still be reported: {issues:?}"
        );
        // The refusal says what was skipped, and the environment keys are not part
        // of it. Claiming otherwise reads as a second, invented gap.
        assert!(
            !issues.iter().any(|i| i
                .suggestion
                .as_deref()
                .is_some_and(|s| s.contains("environment"))),
            "the refusal must not claim the environment keys went unchecked: {issues:?}"
        );
    }

    // An anchor under an environment stays legal, and only a name that collides
    // with a real field is refused -- the rule the top level already applies.
    #[test]
    fn an_environment_anchor_is_allowed_unless_it_shadows_a_field() {
        // `_target` is the case that separates the three field lists: legal here
        // and at the top level, refused inside a dotfile entry.
        let package = package_with_raw_yaml(
            r#"name: myapp
environments:
  work:
    install: "echo i"
    _shared: "anything"
    _target: "~/.config/myapp"
    _check: "echo c"
"#,
        );

        let issues = package.validate_unknown_fields();
        assert_eq!(issues.len(), 1, "got: {issues:?}");
        assert_eq!(issues[0].field, "environments.work._check");
        // Both readings, and the remedy for each. Saying the field is unset would
        // be false of a genuine anchor aliased by `check: *c`.
        assert_eq!(
            issues[0].message(),
            "'_check' cannot be told apart from a misspelling of the 'check' field; rename it, \
             or correct it to 'check'"
        );
    }

    // A package with no file behind it has no keys to misspell, so the check is
    // silent rather than complaining about a package it cannot read.
    #[test]
    fn a_package_with_no_source_reports_nothing() {
        let package = PackageBuilder::default()
            .name("built")
            .environment("work", |b| b.install("echo i"))
            .build();

        assert!(package.raw_yaml().is_none());
        assert!(package.validate_unknown_fields().is_empty());
    }

    // The check must say when it could not run. Silence here reported a file as
    // clean while nothing had looked at it.
    #[test]
    fn a_package_whose_yaml_cannot_be_re_read_says_so() {
        // A real file, not a hand-set field: `Package` reads the tagged value as text, and
        // the second read refuses it for want of a type. `package_with_raw_yaml`
        // parses first, so this fixture proves the two views can disagree.
        let package = package_with_raw_yaml(
            r#"name: myapp
description: !!timestamp zz
environments:
  work:
    install: "echo i"
"#,
        );

        let issues = package.validate_unknown_fields();
        assert_eq!(issues.len(), 1, "got: {issues:?}");
        // An error, not a notice: no key of the top level was examined, so an
        // unrecognized one cannot be ruled out, and an unrecognized one refuses
        // the package. A milder level calls the file valid while deploy, drift and
        // a rewrite all decline it.
        assert_eq!(issues[0].level, ValidationLevel::Error);
        // Deploy's own clause, not a second wording. `sync push` deduplicates by
        // testing whether an issue's message contains the refusal's text, so the
        // clause has to survive the subject verbatim.
        let TopLevelKeys::Unchecked(error) = package.top_level_keys() else {
            panic!("the fixture's top level must be the unreadable kind");
        };
        let clause = RefusalReason::UncheckedTopLevel(error.clone()).to_string();
        assert!(
            issues[0].message().contains(&clause),
            "the validator must carry the refusal's clause verbatim, got: {}",
            issues[0].message
        );
        // A clause opens with "its", so a table row carrying it alone has a pronoun
        // and no antecedent. The subject comes first, as deploy's warning does.
        assert!(
            issues[0].message().starts_with("package 'myapp':"),
            "the message must name what it is about, got: {}",
            issues[0].message
        );
    }

    // Every walk over `environments()` reports in name order, not in the order the
    // file gives: the fixture lists `charlie` before `alpha`, so a walk that
    // followed the file would report them the other way round.
    #[test]
    fn environment_diagnostics_are_reported_in_name_order() {
        let package = package_from_yaml(
            r#"name: myapp
environments:
  charlie:
    install: "echo i"
    dotfiles:
      - source: c.tpl
        target: relative/c
        vars:
          k: echo c
        var:
          k: echo c
  alpha:
    install: "echo i"
    dotfiles:
      - source: a.tpl
        target: relative/a
        vars:
          k: echo a
        var:
          k: echo a
  bravo:
    install: "echo i"
    dotfiles:
      - source: b.tpl
        target: relative/b
        vars:
          k: echo b
        var:
          k: echo b
"#,
        );

        let unknown: Vec<String> = package
            .validate_unknown_dotfile_fields()
            .iter()
            .map(|i| i.field.clone())
            .collect();
        assert_eq!(
            unknown,
            [
                "environments.alpha.dotfiles[0].var",
                "environments.bravo.dotfiles[0].var",
                "environments.charlie.dotfiles[0].var",
            ]
        );

        let templates: Vec<String> = package
            .template_dotfiles()
            .iter()
            .map(|r| r.field.clone())
            .collect();
        assert_eq!(
            templates,
            [
                "environments.alpha.dotfiles[0]",
                "environments.bravo.dotfiles[0]",
                "environments.charlie.dotfiles[0]",
            ]
        );

        // `validate_dotfiles` walks the same map a third time.
        let entries: Vec<String> = package
            .validate_dotfiles()
            .iter()
            .map(|i| i.field.clone())
            .filter(|f| f.starts_with("environments."))
            .collect();
        assert!(
            entries.windows(2).all(|w| w[0] <= w[1]),
            "expected name-sorted fields, got: {entries:?}"
        );
        assert_eq!(entries.len(), 3, "got: {entries:?}");
    }

    // `_dotfiles:` is reported, and the message says what to do about it.
    #[test]
    fn a_top_level_key_shadowing_a_field_is_reported() {
        let package = package_with_raw_yaml(
            r#"name: myapp
_dotfiles:
  - source: "a"
    target: "~/a"
environments:
  test:
    install: "echo hi"
"#,
        );

        let issues = package.validate_unknown_fields();
        assert_eq!(issues.len(), 1, "got: {issues:?}");
        assert_eq!(issues[0].field(), "_dotfiles");
        assert!(
            issues[0]
                .message()
                .contains("cannot be told apart from a misspelling of the 'dotfiles' field"),
            "got: {}",
            issues[0].message()
        );
        assert!(
            issues[0]
                .suggestion()
                .is_some_and(|s| s.contains("Anchors are legal here")),
            "a collision needs the anchors-are-legal advice: {:?}",
            issues[0].suggestion()
        );
    }

    // The documented top-level anchor stays silent.
    //
    // This is the control for the test above: a check that flagged every
    // `_`-prefixed top-level key would satisfy that one and fail this.
    #[test]
    fn a_top_level_anchor_that_shadows_nothing_is_left_alone() {
        let package = package_with_raw_yaml(
            r#"_brew: &brew "brew install ripgrep"
_target: &target "~/.config/bat/config"
name: myapp
environments:
  test:
    install: *brew
dotfiles:
  - source: "bat/config"
    target: *target
"#,
        );

        let issues = package.validate_unknown_fields();
        assert!(
            issues.is_empty(),
            "the documented `_target: &target` anchor must stay legal: {issues:?}"
        );
    }

    // A plain unknown key is still reported, described against the top-level
    // field list rather than a dotfile entry's.
    #[test]
    fn a_plain_unknown_top_level_key_is_still_reported() {
        let package = package_with_raw_yaml(
            r#"name: myapp
configs:
  - a
environments:
  test:
    install: "echo hi"
"#,
        );

        let issues = package.validate_unknown_fields();
        assert_eq!(issues.len(), 1, "got: {issues:?}");
        assert_eq!(issues[0].field(), "configs");
        assert!(
            issues[0].message().contains("post_install_note"),
            "the expected list must be the top-level one: {}",
            issues[0].message()
        );
        assert!(
            issues[0].suggestion().is_none(),
            "a plain misspelling gets no anchor advice"
        );
    }

    // Ensures `PackageField` stays in sync with the `Package` struct.
    //
    // Serializes a fully populated Package to YAML, re-parses as a raw map,
    // and asserts every key has a variant. If this test fails, a field was added
    // to Package without a matching `PackageField` variant.
    // Each name is a bare file name, listed once. An empty list is allowed: it
    // says that the package installs no program.
    #[test]
    fn executables_are_bare_names_listed_once() {
        let messages = |names: &[&str]| -> Vec<String> {
            PackageBuilder::default()
                .name("p")
                .executables(names)
                .build()
                .validate_executables()
                .iter()
                .map(|issue| {
                    assert_eq!(issue.field(), "executables");
                    assert_eq!(issue.level(), ValidationLevel::Error);
                    issue.message().to_string()
                })
                .collect()
        };

        assert!(messages(&["node", "npm", "g++", "[", "x.y"]).is_empty());
        assert!(messages(&[]).is_empty());
        for bad in ["", " ", ".", "..", "/usr/bin/rg", "bin/rg", "rg/", " rg"] {
            assert_eq!(
                messages(&[bad]),
                [format!("Executable '{bad}' is not a program's name")]
            );
        }
        assert_eq!(
            messages(&["rg", "fd", "rg"]),
            ["Executable 'rg' is listed twice"]
        );
    }

    #[test]
    fn test_known_fields_matches_package_struct() {
        // Every optional field populated. Most are `skip_serializing_if`, so a
        // field left unset here is a field the reverse direction below cannot
        // see, and a stale entry in the list would survive.
        let full = PackageBuilder::default()
            .name("sync-test")
            .homepage("https://example.com")
            .description("A test")
            .post_install_note("note")
            .executables(&["sync"])
            .dotfiles(vec![DotfileEntry::new("src", "~/.target")])
            .environment("test-env", |b| b.install("echo hi"))
            .build();

        let yaml = crate::yaml::serialize(&full).unwrap();
        let emitted: std::collections::BTreeSet<String> =
            crate::yaml::parse::<std::collections::HashMap<String, serde_json::Value>>(&yaml)
                .unwrap()
                .into_keys()
                .collect();

        // Both directions. Serialized-but-unknown loses detection for that key;
        // known-but-never-serialized leaves a stale entry that quietly excuses a
        // misspelling forever.
        for key in &emitted {
            assert!(
                PackageField::accepts(key),
                "Package serialized '{key}', which is not in PackageField — add the variant"
            );
        }
        for known in PackageField::NAMES {
            assert!(
                emitted.contains(*known),
                "PackageField has '{known}', which no fixture serializes — remove the variant, or widen a fixture to emit it"
            );
        }
    }

    #[test]
    fn known_environment_fields_matches_the_struct() {
        // `check`, `installed_by`, `recommends` and `dotfiles` are all
        // `skip_serializing_if`, so every one has to be populated or the reverse
        // direction below cannot see it. Built literally rather than through
        // `new`, which forces `dotfiles` empty and so could not emit that key.
        let full = EnvironmentConfig {
            install: "echo install".to_string(),
            check: Some("echo check".to_string()),
            installed_by: Some("echo installed-by".to_string()),
            dependencies: vec!["dep".to_string()],
            recommends: vec!["rec".to_string()],
            dotfiles: vec![DotfileEntry::new("src", "~/.t")],
            unknown_keys: Vec::new(),
        };

        let yaml = crate::yaml::serialize(&full).unwrap();
        let emitted: std::collections::BTreeSet<String> =
            crate::yaml::parse::<std::collections::HashMap<String, serde_json::Value>>(&yaml)
                .unwrap()
                .into_keys()
                .collect();

        for key in &emitted {
            assert!(
                EnvironmentField::accepts(key),
                "EnvironmentConfig serialized '{key}', which is not in EnvironmentField"
            );
        }
        for known in EnvironmentField::NAMES {
            assert!(
                emitted.contains(*known),
                "EnvironmentField has '{known}', which no fixture serializes"
            );
        }
    }

    #[test]
    fn test_validate_filename_consistency_matching() {
        let package = PackageBuilder::default()
            .name("ripgrep")
            .environment("test-env", |b| b.install("brew install ripgrep"))
            .path(PathBuf::from("/packages/ripgrep.yml"))
            .build();

        let issues = package.validate_filename_consistency();
        assert!(issues.is_empty());
    }

    #[test]
    fn test_validate_filename_consistency_mismatch() {
        let package = PackageBuilder::default()
            .name("fisher")
            .environment("test-env", |b| b.install("fish -c 'fisher install'"))
            .path(PathBuf::from("/packages/fish-fisher.yml"))
            .build();

        let issues = package.validate_filename_consistency();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].level(), ValidationLevel::Warning);
        assert!(issues[0].message().contains("fisher"));
        assert!(issues[0].message().contains("fish-fisher.yml"));
    }

    // `Neovim.yml` resolves to the name `neovim`, so the two agree and there is
    // nothing for a user to fix. A warning here is not merely noise: `sync
    // push` refuses on any warning, so it would block every push of a spec
    // whose file is capitalized.
    #[test]
    fn a_stem_differing_only_by_case_is_not_a_mismatch() {
        let package = PackageBuilder::default()
            .name("neovim")
            .environment("test-env", |b| b.install("brew install neovim"))
            .path(PathBuf::from("/packages/Neovim.yml"))
            .build();

        let issues = package.validate_filename_consistency();
        assert!(issues.is_empty(), "got: {issues:?}");
    }

    // The hostile-value fixtures for the messages that name a value: a package
    // under `p<U+200B>k` with `name: n<U+200B>m`, environments `w<U+200B>k` and
    // `t`, a shared entry and an environment entry each overriding it, another
    // overriding it under one home, two entries colliding, and a bad var name.
    fn hostile_package() -> Package {
        let mut package = package_from_yaml(
            "name: \"n\\u200Bm\"\ndotfiles:\n  - source: a\n    target: \"~/s\\u200Bx\"\n\
             environments:\n  \"w\\u200Bk\":\n    install: \"true\"\n    dotfiles:\n\
             \x20     - source: b\n        target: \"~/s\\u200Bx\"\n\
             \x20     - source: c\n        target: \"/Users/h\\u200Bm/s\\u200Bx\"\n\
             \x20     - source: d\n        target: \"~/c\\u200Bx\"\n\
             \x20     - source: e\n        target: \"~/c\\u200Bx\"\n\
             \x20     - source: f\n        target: \"~/v\"\n        vars:\n          \"b\\u200Bad\": x\n",
        );
        package.set_source(
            PathBuf::from("/p\u{200B}k/n.yml"),
            String::new(),
            crate::package::SpecOrigin::PackageDirectory,
        );
        package
    }

    // Every issue whose message names a value, from the hostile fixtures, in
    // the order the checks report them, leaving out the commands notice.
    fn value_naming_issues() -> Vec<ValidationIssue> {
        let package = hostile_package();
        let mut issues = package.validate_environments_contents("e\u{200B}x");
        issues.extend(package.validate_dotfiles());
        issues.extend(package.validate_filename_consistency());
        let vars = BTreeMap::from([("u\u{200B}v".to_string(), "x".to_string())]);
        let reference = TemplateReference {
            field: "dotfiles[0]".to_string(),
            source: SpelledPath::new("t\u{200B}pl"),
            vars: &vars,
        };
        issues.extend(validate_template_vars("{{ other }}", &reference));
        issues.push(unreadable_template_issue(
            &reference,
            &ReferencedFileError::Unreadable(crate::fs::FileSystemError::CannotCreateIn {
                path: "/p\u{200B}k".into(),
                cause: std::sync::Arc::new(std::io::Error::other("the cause")),
            }),
        ));
        let spec = |name: &str| {
            let mut spec = package_from_yaml(&format!(
                "name: {name}\nenvironments:\n  \"w\\u200Bk\":\n    install: \"true\"\n    \
                 dotfiles:\n      - source: a\n        target: \"~/t\\u200Bx\"\n"
            ));
            spec.set_source(
                PathBuf::from(format!("/p\u{200B}k/{name}.yml")),
                String::new(),
                crate::package::SpecOrigin::PackageDirectory,
            );
            spec
        };
        let specs = [spec("a"), spec("s")];
        let environments = BTreeSet::from(["w\u{200B}k"]);
        for collision in cross_spec_collisions(&specs, &environments, "") {
            issues.extend(collision.into_issues_at(Path::new("/p\u{200B}k/a.yml")));
        }
        issues
            .into_iter()
            .filter(|issue| {
                !(issue.category() == ValidationErrorCategory::Advisory
                    && issue.field() == "dotfiles")
            })
            .collect()
    }

    // The validation messages and suggestions that name a value, whole, so a
    // change to how they are built cannot change their words.
    #[test]
    fn the_messages_naming_a_value_are_worded_whole() {
        let issues = value_naming_issues();
        let worded: Vec<(String, Option<String>)> = issues
            .iter()
            .map(|issue| (issue.message(), issue.suggestion().cloned()))
            .collect();
        let pinned = [
            (
                "Current environment 'e\u{200B}x' is not configured",
                Some(
                    "Add an environment section for this machine's environment if it needs \
                     one.",
                ),
            ),
            (
                "Environment 'w\u{200B}k' overrides the shared dotfile for target '~/s\u{200B}x'",
                Some(
                    "This is allowed; the environment-specific source is used in that environment.",
                ),
            ),
            (
                "'environments.w\u{200B}k.dotfiles[1]' ('/Users/h\u{200B}m/s\u{200B}x') overrides \
                 the shared '~/s\u{200B}x' on a machine whose home is '/Users/h\u{200B}m'",
                Some(
                    "Elsewhere both deploy. Spell both targets the same way if they are meant to \
                     be one file on every machine.",
                ),
            ),
            (
                "Dotfile var name 'b\u{200B}ad' is not valid",
                Some("Names must match [A-Za-z_][A-Za-z0-9_]*."),
            ),
            (
                "Dotfile entries environments.w\u{200B}k.dotfiles[2] and \
                 environments.w\u{200B}k.dotfiles[3] both deploy to '~/c\u{200B}x', so none of \
                 them is deployed",
                Some("Keep one entry per target."),
            ),
            (
                "Package name 'n\u{200B}m' does not match filename 'n.yml'",
                Some(
                    "Rename the file to match its `name:`, or set `name:` to the file name \
                     without its extension.",
                ),
            ),
            (
                "Dotfile var 'u\u{200B}v' is declared but never used in template 't\u{200B}pl'",
                Some("Check for a misspelling in the template or in the var name."),
            ),
            (
                "Dotfile template 't\u{200B}pl' cannot be read: /p\u{200B}k: the cause",
                Some("Templates are read during validation to check their placeholders."),
            ),
            (
                "Dotfile entries package 'a' (environments.w\u{200B}k.dotfiles[0]) and package \
                 's' (environments.w\u{200B}k.dotfiles[0]) both deploy to '~/t\u{200B}x' in \
                 environment 'w\u{200B}k', so none of them is deployed there",
                Some("Keep one entry for this target, in one spec."),
            ),
        ];
        let pinned: Vec<(String, Option<String>)> = pinned
            .into_iter()
            .map(|(message, suggestion)| (message.to_string(), suggestion.map(str::to_string)))
            .collect();
        assert_eq!(worded, pinned);
    }

    // Every value those messages name is a part of the kind the CLI escapes it
    // as: an environment, a var, a spec or a file name as a name, and a target,
    // a template or a directory as a path. `values_of` panics on a value written
    // as text, and the kinds tell a name from a path, which it cannot.
    #[test]
    fn the_messages_naming_a_value_name_each_as_its_kind() {
        use crate::parts::{Part, values_of};

        let name = |value: &str| ("name", value.to_string());
        let path = |value: &str| ("path", value.to_string());
        let expected = [
            vec![name("e\u{200B}x")],
            vec![name("w\u{200B}k"), path("~/s\u{200B}x")],
            vec![
                name("environments.w\u{200B}k.dotfiles[1]"),
                path("/Users/h\u{200B}m/s\u{200B}x"),
                path("~/s\u{200B}x"),
                path("/Users/h\u{200B}m"),
            ],
            vec![name("b\u{200B}ad")],
            vec![name("w\u{200B}k"), name("w\u{200B}k"), path("~/c\u{200B}x")],
            vec![name("n\u{200B}m"), name("n.yml")],
            vec![name("u\u{200B}v"), path("t\u{200B}pl")],
            vec![path("t\u{200B}pl"), path("/p\u{200B}k")],
            vec![
                name("a"),
                name("w\u{200B}k"),
                name("s"),
                name("w\u{200B}k"),
                path("~/t\u{200B}x"),
                name("w\u{200B}k"),
            ],
        ];
        let issues = value_naming_issues();
        assert_eq!(issues.len(), expected.len());
        for (issue, expected) in issues.iter().zip(expected) {
            let message = issue.wording();
            let parts = message.parts();
            let kinds: Vec<(&str, String)> = parts
                .into_iter()
                .filter_map(|part| match part {
                    Part::Name(value) => Some(("name", value.to_string())),
                    Part::Path(value) => Some(("path", value.display().to_string())),
                    Part::Foreign(value) => Some(("foreign", value.to_string())),
                    Part::Output(value) => Some(("output", value.to_string())),
                    Part::SpecCommand(value) => Some(("spec command", value.as_str().to_string())),
                    Part::Text(_) | Part::Command(_) => None,
                })
                .collect();
            assert_eq!(kinds, expected, "{}", issue.message());
            let values: Vec<String> = expected.into_iter().map(|(_, value)| value).collect();
            assert_eq!(values_of(&message.parts().into()), values);
        }
    }
}
