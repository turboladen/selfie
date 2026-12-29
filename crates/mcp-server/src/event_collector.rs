use futures::StreamExt;
use selfie::git::{PushTarget, Upstream, Waiting};
use selfie::install_deploy::InstallThenDeploy;
use selfie::package::PrivateBecause;
use selfie::package::SpecOrigin;
use selfie::package::event::{
    BulkOutcome, CheckFailure, CollectionRefusal, CommandFailure, ConflictReport, Coverage,
    DotfileSource, EnvironmentStatus, EventStream, Gap, InstalledByResult, LeftOut, LinkAtTarget,
    NoSuchPackageReason, OperationFailure, OperationInfo, OperationResult, OperationSuccess,
    OperationType, Outcome, PackageEvent, RefusalKind, SkipReason,
};
use selfie::package::installer::{InstalledBy, InstalledFrom};
use selfie::parts::SuggestedCommand;
use selfie::validation::{ValidationErrorCategory, ValidationLevel};
use serde_json::Value;

pub struct EventCollectorResult {
    pub success: bool,
    pub data: Value,
}

/// What a conflict row carries instead of a diff: how many lines each side
/// holds, `reason`, a label for why no content is shown, and `message`, which says
/// who can accept the conflict. `package` is the one the run is deploying, when it
/// is known, and the command in `message` then deploys that package alone.
fn hidden_content(
    reason: &str,
    resolved_lines: usize,
    current_lines: usize,
    package: Option<&str>,
) -> Value {
    let command = match package {
        None => Some("selfie dotfiles deploy".to_string()),
        Some(name) => SuggestedCommand::deploy(name).map(|command| command.to_string()),
    };
    // A name no shell word can carry has no command. One without the name would
    // deploy packages the run never covered.
    let how = command.map_or_else(String::new, |command| {
        format!(", by running `{command}` in a terminal")
    });
    serde_json::json!({
        "reason": reason,
        "message": format!(
            "auto_accept has no effect on this conflict. Only the user can accept it{how}."
        ),
        "resolved_lines": resolved_lines,
        "current_lines": current_lines,
    })
}

/// The result payload for a failed operation.
fn failure_json(failure: &OperationFailure, operation: Option<&OperationInfo>) -> Value {
    let mut payload = serde_json::json!({ "status": "failure", "error": format!("{failure}") });
    // A command that asked for input, such as a password, cannot be answered
    // here, so the assistant is told what the user runs where they can type.
    if let OperationFailure::Check(check @ CheckFailure::InputRequired { .. }) = failure {
        payload["kind"] = check.kind().into();
        if let Some(command) = operation.and_then(SuggestedCommand::for_operation) {
            payload["run_in_terminal"] = command.to_string().into();
        }
    }
    if let OperationFailure::CommandError(command) = failure {
        payload = with_fields(payload, command_failure_fields(command));
    }
    // Each issue as a validation result carries it, so an assistant fixes the field
    // without parsing the sentence in `error`.
    if let OperationFailure::InvalidSpec { issues, .. } = failure {
        payload["issues"] = issues.iter().map(issue_json).collect::<Vec<_>>().into();
    }
    // A sync step that failed names the step and git's error as labels, so an
    // assistant can offer a pull after a rejected push without parsing `error`.
    if let OperationFailure::Git(git) = failure {
        payload["kind"] = git.error().kind().into();
        payload["step"] = git.step().label().into();
    }
    // A repository refusal names its error as a label, so an assistant can tell a
    // spec changed since selfie read it, which a rerun settles, from the rest.
    if let OperationFailure::Repository(repository) = failure {
        payload["kind"] = repository.error().kind().into();
    }
    // Which file selfie wrote, beside every file claiming its name, so an assistant
    // neither takes the write for refused nor removes the wrong file.
    if let OperationFailure::NameShared { shared, .. } = failure {
        payload["kind"] = failure.kind().into();
        payload["spec_path"] = shared.written.display().to_string().into();
        payload["conflicting_paths"] = paths_json(&shared.conflicting_paths);
    }
    // A refused create carries its reason as a label.
    if let OperationFailure::Uncreatable { reason, .. } = failure {
        payload["kind"] = reason.kind().into();
    }
    // A label, the package and what needs it, so an assistant can tell this
    // from an install command that failed without parsing `error`.
    // The install's own pipes ride along too, bounded, since its output is why
    // the check may still say no and an MCP client was shown none of it.
    if let OperationFailure::NotInstalledAfterInstall {
        package_name,
        required_by,
        stdout,
        stderr,
        ..
    } = failure
    {
        payload["kind"] = failure.kind().into();
        payload["package"] = package_name.clone().into();
        payload["required_by"] = required_by.clone().into();
        payload["stdout"] = stdout.as_str().into();
        payload["stderr"] = stderr.as_str().into();
    }
    // A field, so an assistant can tell a typo from a spec that failed to load
    // without matching the sentence in `error`.
    if let OperationFailure::NoSuchPackage { reason, .. } = failure {
        // The files to rename or remove, so an assistant need not parse them out of
        // `error`.
        if let NoSuchPackageReason::Ambiguous { conflicting_paths } = reason {
            payload["conflicting_paths"] = paths_json(conflicting_paths);
        }
        payload["reason"] = Value::from(match reason {
            NoSuchPackageReason::NotFound => "not_found",
            NoSuchPackageReason::MaybeInUnlistableDirectory => "maybe_in_unlistable_directory",
            NoSuchPackageReason::MaybeInUncheckableDirectory => "maybe_in_uncheckable_directory",
            NoSuchPackageReason::NotLoaded => "not_loaded",
            NoSuchPackageReason::Ambiguous { .. } => "ambiguous",
        });
    }
    payload
}

/// A failed command's `kind`, its `command` as the failure's sentence bounds
/// it, and the fields of that kind:
/// - `"execution_failed"`: `exit_code`, and `stdout` and `stderr`, each
///   bounded to its first and last 1000 bytes;
/// - `"timed_out"`: `timeout_seconds`, and `limit`, `"total"` or `"silence"`;
///   for an install command, also `stdout` and `stderr`, what it had printed
///   when it was stopped, each bounded to its first and last 1000 bytes;
/// - `"working_directory_unusable"`: `working_directory`, as the sentence
///   bounds it.
// The pipes ride an install's failure and its timeout because an MCP client was
// shown none of the command's output while it ran. The command and the
// directory are the bounded forms the sentence shows, so the JSON carries no
// more of either than `error` does.
fn command_failure_fields(failure: &CommandFailure) -> serde_json::Map<String, Value> {
    let mut fields = serde_json::Map::new();
    fields.insert("kind".to_string(), failure.kind().into());
    let command = failure.command_bounded();
    fields.insert("command".to_string(), command.as_str().into());
    if let Some((stdout, stderr)) = failure.install_pipes() {
        fields.insert("stdout".to_string(), stdout.as_str().into());
        fields.insert("stderr".to_string(), stderr.as_str().into());
    }
    match failure {
        CommandFailure::ExecutionFailed { exit_code, .. } => {
            fields.insert("exit_code".to_string(), (*exit_code).into());
        }
        CommandFailure::TimedOut(timed_out) | CommandFailure::InstallTimedOut { timed_out, .. } => {
            fields.extend(timed_out_fields(Some(timed_out)));
        }
        CommandFailure::WorkingDirectoryUnusable(unusable) => {
            let directory = unusable.working_directory_bounded();
            fields.insert("working_directory".to_string(), directory.into());
        }
    }
    fields
}

/// `timeout_seconds` and `limit` for a timeout, each null without one.
fn timed_out_fields(
    timed_out: Option<&selfie::commands::runner::TimedOut>,
) -> serde_json::Map<String, Value> {
    let mut fields = serde_json::Map::new();
    fields.insert(
        "timeout_seconds".to_string(),
        Value::from(timed_out.map(|t| t.timeout().as_secs())),
    );
    fields.insert(
        "limit".to_string(),
        timed_out.map_or(Value::Null, |t| label(t.limit())),
    );
    fields
}

/// `row` with the fields naming where a dotfile's content comes from:
/// - `kind`: "file", "template", "command" or "recorded";
/// - `source`: the file's full path with any var names, or the command; null for
///   a source recorded before records named their base;
/// - `base`: "packages" or "dotfiles", the directory the file was read from, or
///   null;
/// - `relative_path`: the file relative to `base`, or null;
/// - `vars`: a template's var names, empty otherwise;
/// - `recorded_source`: for an old record, the source as its spec spelled it.
fn with_source(mut row: Value, source: &DotfileSource) -> Value {
    let map = row.as_object_mut().expect("constructed as an object");
    let vars: &[String] = match source {
        DotfileSource::Template { vars, .. } => vars,
        DotfileSource::File(_) | DotfileSource::Command(_) | DotfileSource::Recorded(_) => &[],
    };
    let base = source.base();
    let relative_path = base
        .and(source.repo_path())
        .map(|file| file.path.display().to_string());
    let base = base.map(|base| base.kind.directory_name());
    let kind = label(source);
    let full = match source {
        DotfileSource::Recorded(_) => Value::Null,
        _ => source.to_string().into(),
    };
    map.insert("kind".into(), kind);
    map.insert("source".into(), full);
    map.insert("base".into(), base.into());
    map.insert("relative_path".into(), relative_path.into());
    map.insert("vars".into(), vars.into());
    if let DotfileSource::Recorded(spelling) = source {
        map.insert("recorded_source".into(), spelling.clone().into());
    }
    row
}

/// The whole payload for a call that failed before it ran an operation, shaped as
/// a failed operation's is.
pub(crate) fn failure_payload(failure: &OperationFailure) -> Value {
    let mut result = failure_json(failure, None);
    result["outcome"] = label(Outcome::Failed);
    serde_json::json!({ "result": result, "data": [] })
}

/// One package selfie did not answer for: its name, the reason's label (null
/// for an error no lookup is expected to return), and the reason as prose.
fn gap_json(gap: &Gap) -> Value {
    serde_json::json!({
        "package": gap.package_name(),
        "kind": gap.reason().kind(),
        "reason": gap.reason().to_string(),
    })
}

/// The `validation_result` entries in a collected result's `data`.
pub(crate) fn validation_result_rows(collected: &Value) -> Vec<&Value> {
    rows_of_type(collected, &["validation_result"])
}

/// Returns the `warning` and `spec_skipped` entries in a collected result's
/// `data`, in order.
pub(crate) fn warning_rows(collected: &Value) -> Vec<&Value> {
    rows_of_type(collected, &["warning", "spec_skipped"])
}

// The entries in a collected result's `data` whose `type` is one of `types`.
fn rows_of_type<'v>(collected: &'v Value, types: &[&str]) -> Vec<&'v Value> {
    collected["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| types.iter().any(|t| entry["type"] == *t))
        .collect()
}

/// Whether an operation that ended with `result` did what it was asked, and the
/// result's payload.
fn completed_json(result: &OperationResult, operation: Option<&OperationInfo>) -> (bool, Value) {
    // The envelope follows the library's verdict: a Failed outcome is an error
    // result, and a finding is a successful call whose `status` says what it
    // found. The payload's `status` moves in step with the envelope, so a caller
    // never reads `"status": "success"` inside a result flagged as an error.
    let (success, mut result_data) = match result {
        // Its own status, so a deploy that had no package to cover is never read as
        // one that deployed.
        OperationResult::Success(s @ OperationSuccess::NoPackageToDeploy { .. }) => (
            true,
            serde_json::json!({ "status": "nothing_deployed", "message": format!("{s}") }),
        ),
        OperationResult::Success(s) => match s.outcome() {
            Outcome::Clean => (
                true,
                serde_json::json!({ "status": "success", "message": format!("{s}") }),
            ),
            Outcome::Found => (
                true,
                serde_json::json!({ "status": "found", "message": format!("{s}") }),
            ),
            // `refused` is its own field, not just a number inside `message`: the
            // tool description promises a count, and an assistant should not have
            // to parse one out of prose.
            Outcome::Failed if s.had_refusals() => (
                false,
                serde_json::json!({
                    "status": "refused",
                    "refused": s.refused_count(),
                    "message": format!("{s}"),
                }),
            ),
            // A result that ran and could not answer, such as an installed-by check whose
            // command failed.
            Outcome::Failed => (
                false,
                serde_json::json!({ "status": "failed", "message": format!("{s}") }),
            ),
        },
        OperationResult::Failure(f) => (false, failure_json(f, operation)),
    };
    result_data["outcome"] = label(result.outcome());
    // A deploy result that completed carries both counts whatever its status, so a
    // caller never reads a missing field as zero. A run that stopped or was
    // canceled has no counts to give. `refused` wins the status when both are set:
    // a refusal names a condition the user can act on.
    if let OperationResult::Success(s) = result
        && let (Some(refused), Some(failed)) = (s.refused_count(), s.failed_count())
    {
        result_data["refused"] = refused.into();
        result_data["failed"] = failed.into();
    }
    // A structured field for the same reason `refused` is one: an assistant should
    // not have to parse a count out of `message`. Informational, so it leaves
    // `status` alone.
    if let OperationResult::Success(s) = result
        && let Some(count) = s.unverified_count()
    {
        result_data["unverified_count"] = count.into();
    }
    if let OperationResult::Success(s) = result
        && let Some(count) = s.orphan_count()
    {
        result_data["orphan_count"] = count.into();
    }
    // Each package the operation covers that selfie did not answer for, as
    // fields, so an assistant need not parse them out of `message`.
    if let OperationResult::Success(s) = result
        && let Some(gaps) = s.gaps()
    {
        let rows = |coverage| {
            Gap::with_coverage(gaps, coverage)
                .map(gap_json)
                .collect::<Vec<_>>()
        };
        result_data["unanswered"] = rows(Coverage::Unanswered).into();
        result_data["errors"] = rows(Coverage::Error).into();
    }
    if let OperationResult::Success(
        selfie::package::event::OperationSuccess::AllPackagesInstalled {
            dry_run,
            counts,
            installed,
            dependencies,
            failed,
            not_tried,
            no_check,
            ..
        },
    ) = result
    {
        result_data["dry_run"] = (*dry_run).into();
        result_data["not_installed_count"] = counts.not_installed.into();
        result_data["installed"] = serde_json::json!(installed);
        result_data["dependencies"] = serde_json::json!(dependencies);
        result_data["failed"] = serde_json::json!(failed);
        result_data["not_tried"] = serde_json::json!(not_tried);
        result_data["no_check"] = serde_json::json!(no_check);
    }
    // What made a drift check with no drift and no orphan a finding.
    if let OperationResult::Success(
        selfie::package::event::OperationSuccess::DotfileDriftChecked { unjudged_count, .. },
    ) = result
    {
        result_data["unjudged_count"] = (*unjudged_count).into();
    }
    if let OperationResult::Success(selfie::package::event::OperationSuccess::DotfileTracked {
        mode,
        ..
    }) = result
    {
        result_data["mode"] = serde_json::json!(mode);
    }
    // The step count is a field because no message carries one. A failure has
    // no count to give.
    if let OperationResult::Success(s) = result
        && let Some(steps) = s.steps_completed()
    {
        result_data["steps"] = serde_json::json!({
            "completed": steps.completed,
            "total": steps.total,
        });
    }

    (success, result_data)
}

/// Collect the events of one operation into its result and rows.
pub async fn collect_events(stream: EventStream) -> EventCollectorResult {
    let Collected {
        success,
        result,
        rows,
        ..
    } = collect(stream).await;
    EventCollectorResult {
        success,
        data: serde_json::json!({ "result": result, "data": rows }),
    }
}

/// Collect an install and then the deploy that follows it into one result, which
/// holds the result of each as that operation gives it by itself, and the rows of
/// both.
///
/// No conflict is asked about: each is left as it is and reported.
pub async fn collect_install_and_deploy(run: InstallThenDeploy) -> EventCollectorResult {
    let install = collect(run.install).await;
    let deploy = match run.deploy.start(None) {
        Some(stream) => Some(collect(stream).await),
        None => None,
    };

    let worse = deploy
        .iter()
        .map(|deploy| deploy.ending)
        .fold(install.ending, Ending::max);
    let mut rows = install.rows;
    let (dotfiles, left_out) = match deploy {
        Some(deploy) => {
            rows.extend(deploy.rows);
            (deploy.result, deploy.left_out)
        }
        None => (Value::Null, Vec::new()),
    };
    let (status, outcome) = match worse {
        Ending::Completed(outcome) => (
            match outcome {
                Outcome::Clean => "success".into(),
                Outcome::Found | Outcome::Failed => label(outcome),
            },
            label(outcome),
        ),
        Ending::Canceled => ("canceled".into(), "canceled".into()),
    };
    EventCollectorResult {
        success: worse < Ending::Completed(Outcome::Failed),
        data: serde_json::json!({
            "result": {
                "status": status,
                "outcome": outcome,
                "install": install.result,
                "dotfiles": dotfiles,
                "dotfiles_not_deployed": left_out,
            },
            "data": rows,
        }),
    }
}

/// How an operation ended, from best to worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Ending {
    Completed(Outcome),
    Canceled,
}

/// One operation's events, collected.
struct Collected {
    success: bool,
    ending: Ending,
    result: Value,
    rows: Vec<Value>,
    /// The packages a deploy after an install left out, which the result lists
    /// rather than a row.
    left_out: Vec<Value>,
}

async fn collect(stream: EventStream) -> Collected {
    let mut final_result = None;
    let mut operation = None;
    let mut canceled = None;
    let mut rows: Vec<Value> = Vec::new();
    let mut left_out = Vec::new();
    // The package whose dotfiles an install is deploying.
    let mut package = None;

    tokio::pin!(stream);

    while let Some(event) = stream.next().await {
        match &event {
            PackageEvent::Completed {
                result,
                operation_info,
            } => {
                final_result = Some(result.clone());
                operation = Some(operation_info.clone());
            }
            PackageEvent::Canceled { reason, .. } => canceled = Some(*reason),
            PackageEvent::DotfilesOfPackage { package_name, .. } => {
                package = Some(package_name.clone());
            }
            PackageEvent::DotfilesLeftOut { packages, .. } => {
                left_out = packages.iter().map(left_out_json).collect();
            }
            _ => {}
        }

        rows.extend(event_to_json(&event, package.as_deref()));
    }

    let (ending, (success, result)) = match &final_result {
        Some(result) => (
            Ending::Completed(result.outcome()),
            completed_json(result, operation.as_ref()),
        ),
        None => match canceled {
            Some(reason) => (
                Ending::Canceled,
                (
                    false,
                    serde_json::json!({ "status": "canceled", "reason": reason.to_string(), "outcome": "canceled" }),
                ),
            ),
            // An operation that reported nothing did not do what was asked.
            None => (
                Ending::Completed(Outcome::Failed),
                (
                    false,
                    serde_json::json!({
                        "status": "unknown",
                        "error": "No completion event received",
                        "outcome": label(Outcome::Failed),
                    }),
                ),
            ),
        },
    };

    Collected {
        success,
        ending,
        result,
        rows,
        left_out,
    }
}

fn left_out_json(left: &LeftOut) -> Value {
    serde_json::json!({
        "package": left.package_name,
        "reason": label(left.reason),
        "deploy_command": left.command.as_ref().map(ToString::to_string),
    })
}

/// The `origin` value a dotfile row carries, derived from the package rather
/// than chosen by the caller.
///
/// The two strings are the ones this tool has always emitted; what changes is
/// where they come from. A call site pairing the dotfiles repository with
/// "packages" used to mislabel every row it produced, with nothing to catch it.
// No catch-all: an origin added later has to state which label it carries here
// rather than inherit one that was written before it existed.
pub(crate) fn origin_label(origin: SpecOrigin) -> &'static str {
    match origin {
        SpecOrigin::PackageDirectory => "packages",
        SpecOrigin::DotfilesDirectory => "dotfiles",
        SpecOrigin::Memory => "memory",
    }
}

/// Render one dotfile entry as JSON, with where its content comes from.
///
/// Reports where content comes from without producing any of it: var names and
/// the command string come from the package file and are references, not values.
/// Nothing here runs a command or renders a template, so rendering an entry cannot
/// leak a secret or trigger an authentication prompt.
pub(crate) fn dotfile_entry_json(
    package: &str,
    scope: Option<&str>,
    entry: &selfie::package::DotfileEntry,
) -> serde_json::Value {
    use selfie::package::ContentSource;

    let mut value = serde_json::json!({
        "package": package,
        "environment": scope,
        "target": entry.target().as_written(),
        "mode": entry.mode().map(|mode| mode.to_string()),
    });
    let map = value.as_object_mut().expect("constructed as an object");

    match entry.content_source() {
        Ok(ContentSource::RepoFile(source)) => {
            map.insert("kind".into(), "file".into());
            map.insert("source".into(), source.as_written().into());
        }
        Ok(ContentSource::Template { source, vars }) => {
            map.insert("kind".into(), "template".into());
            map.insert("source".into(), source.as_written().into());
            map.insert(
                "vars".into(),
                vars.keys().map(String::as_str).collect::<Vec<_>>().into(),
            );
        }
        Ok(ContentSource::Provider(command)) => {
            map.insert("kind".into(), "command".into());
            map.insert("command".into(), command.into());
        }
        // The reason, not a generic string: an assistant reading this is the
        // caller least able to guess which of the possible defects applies, and
        // naming the key or the var is what lets it propose the actual fix.
        Err(invalid) => {
            map.insert("kind".into(), "invalid".into());
            map.insert("error".into(), invalid.to_string().into());
        }
    }

    value
}

/// Specs selfie parsed and will not read, as fields.
// Shared by every listing that reports them. A refused spec is not a spec with
// nothing in it, and a caller reading a total cannot tell the two apart unless
// the refusals are their own field.
fn refused_json(refused: &[selfie::package::event::RefusedSpec]) -> Vec<Value> {
    refused
        .iter()
        .map(|r| {
            serde_json::json!({
                "package": &r.package_name,
                "path": r.path.display().to_string(),
                "kind": label(r.kind),
                "reason": r.reason.to_string(),
            })
        })
        .collect()
}

/// The label the library gives `value`, as a JSON string.
fn label(value: impl Into<&'static str>) -> Value {
    Value::from(value.into())
}

/// `row` with a skip's `reason` label, and for a secret-bearing dry run the
/// `commands` it would run and the `link` at its target, null otherwise.
fn skip_reason_fields(mut row: Value, reason: &SkipReason) -> Value {
    let (commands, link) = match reason {
        SkipReason::SecretDryRun { commands, link } => (
            Value::from(*commands),
            match link {
                LinkAtTarget::NoLink => serde_json::json!({ "kind": "none", "destination": null }),
                LinkAtTarget::To(path) => serde_json::json!({
                    "kind": "symlink",
                    "destination": path.display().to_string(),
                }),
                LinkAtTarget::DestinationUnknown => {
                    serde_json::json!({ "kind": "symlink", "destination": null })
                }
            },
        ),
        SkipReason::UpToDate
        | SkipReason::InSync
        | SkipReason::PermissionsTightened
        | SkipReason::ModeOnly
        | SkipReason::DryRun
        | SkipReason::Unverifiable => (Value::Null, Value::Null),
    };
    let map = row.as_object_mut().expect("constructed as an object");
    map.insert("reason".into(), label(reason));
    map.insert("commands".into(), commands);
    map.insert("link".into(), link);
    row
}

/// Returns `paths` as a JSON array of their display strings, in order.
pub(crate) fn paths_json(paths: &[std::path::PathBuf]) -> Value {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .into()
}

/// Where a package was installed from: null when none of its programs was found,
/// and otherwise an object whose `state` says which other fields it has.
fn installed_by_json(installed_by: &InstalledBy) -> Value {
    let place = |from: &InstalledFrom| match from {
        InstalledFrom::Installer(installer) => serde_json::json!({
            "installer": installer.label(),
        }),
        InstalledFrom::Elsewhere(folder) => serde_json::json!({
            "installer": null,
            "folder": folder.display().to_string(),
        }),
    };
    match installed_by {
        InstalledBy::NothingFound => Value::Null,
        InstalledBy::Unknown(failure) => with_fields(
            serde_json::json!({ "state": "unknown" }),
            failure_fields(Some(failure)),
        ),
        InstalledBy::Found(installation) => serde_json::json!({
            "state": if installation.is_conflict() { "conflict" } else { "clean" },
            "programs": installation
                .programs()
                .iter()
                .map(|program| serde_json::json!({
                    "name": &program.name,
                    "from": program.from.iter().map(place).collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>(),
            "expected": installation
                .expected()
                .iter()
                .map(|installer| installer.label())
                .collect::<Vec<_>>(),
        }),
    }
}

/// Builds one package's row of a package listing.
fn package_list_item_json(item: &selfie::package::event::PackageListItem) -> Value {
    with_fields(
        serde_json::json!({
            "type": "package_list_item",
            "name": &item.name,
            "environments": &item.environments,
            "command": &item.check_command,
            "status": check_status_label(&item.status),
            "installed_by": installed_by_json(&item.installed_by),
        }),
        check_failure_fields(&item.status),
    )
}

/// One parse failure as fields, shared by every surface that reports one.
///
/// `kind` is what a caller branches on; `reason` is prose to display. `line` and
/// `column` are null for the kinds that carry no location — absent because there
/// is none, not because nothing was wired.
fn parse_failure_json(error: &selfie::package::port::PackageParseError) -> Value {
    let at = error.location();
    serde_json::json!({
        "path": error.package_path().display().to_string(),
        "kind": error.kind().label(),
        "reason": error.reason(),
        "line": at.map(|at| at.line()),
        "column": at.map(|at| at.column()),
    })
}

/// The row for a spec file that could not be loaded.
fn skipped_json(level: ValidationLevel, error: &selfie::package::port::PackageParseError) -> Value {
    let mut row = parse_failure_json(error);
    let map = row.as_object_mut().expect("constructed as an object");
    map.insert("type".into(), "spec_skipped".into());
    map.insert("level".into(), label(level));
    row
}

/// The row for the package `name`, refused whole for `reason`.
fn refused_package_json(
    name: &str,
    paths: &[std::path::PathBuf],
    kind: RefusalKind,
    reason: &impl std::fmt::Display,
) -> Value {
    serde_json::json!({
        "type": "package_refused",
        "package": name,
        "paths": paths_json(paths),
        "kind": label(kind),
        "reason": reason.to_string(),
    })
}

/// The name `operation` was asked to deploy, or `None` for a deploy of everything
/// and for any other operation.
fn name_deployed(operation: &OperationInfo) -> Option<&str> {
    let name = operation.package_name.as_str();
    let deploys = matches!(operation.operation_type, OperationType::DotfileDeploy);
    (deploys && !name.is_empty()).then_some(name)
}

/// The JSON rows one event contributes: none for an event a tool caller does
/// not act on, one for most, and one per package for a group of refusals, so a
/// caller reads each refused package's row as it would any other.
/// `package` is the one an install is deploying the dotfiles of, if any.
fn event_to_json(event: &PackageEvent, package: Option<&str>) -> Vec<Value> {
    let row = match event {
        PackageEvent::PackagesRefused {
            kind,
            reason,
            packages,
            ..
        } => {
            return packages
                .iter()
                .map(|package| refused_package_json(&package.name, &package.paths, *kind, reason))
                .collect();
        }
        // The row any other tool gives the same refusal.
        PackageEvent::Unvalidated { refusal, .. } => Some(match refusal {
            CollectionRefusal::UnloadableSpec { error, .. } => {
                skipped_json(ValidationLevel::Error, error)
            }
            CollectionRefusal::AmbiguousName { name, paths, .. } => {
                refused_package_json(name, paths, RefusalKind::AmbiguousName, refusal)
            }
            CollectionRefusal::UnreadableDotfilesDirectory(_) => serde_json::json!({
                "type": "warning",
                "message": refusal.to_string(),
            }),
        }),
        PackageEvent::CheckResultCompleted { check_result, .. } => {
            let status = EnvironmentStatus::from(&check_result.result);
            Some(with_fields(
                serde_json::json!({
                    "type": "check_result",
                    "package": &check_result.package_name,
                    "environment": &check_result.environment,
                    "command": &check_result.check_command,
                    "status": check_status_label(&status),
                }),
                check_failure_fields(&status),
            ))
        }
        PackageEvent::InstalledByResultCompleted {
            installed_by_result,
            ..
        } => Some(with_fields(
            serde_json::json!({
                "type": "installed_by_result",
                "package": &installed_by_result.package_name,
                "environment": &installed_by_result.environment,
                "command": &installed_by_result.installed_by_command,
                "status": installed_by_result.result.label(),
                "details": installed_by_details(&installed_by_result.result),
            }),
            failure_fields(match &installed_by_result.result {
                InstalledByResult::CouldNotRun(failure) => Some(failure),
                _ => None,
            }),
        )),
        PackageEvent::PackageInfoLoaded { package_info, .. } => {
            let dotfiles: Vec<Value> = package_info
                .dotfiles
                .iter()
                .map(|dotfile| {
                    let mut row = dotfile_entry_json(
                        &package_info.name,
                        dotfile.environment.as_deref(),
                        &dotfile.entry,
                    );
                    row["refused"] = dotfile.refused.into();
                    row
                })
                .collect();
            Some(serde_json::json!({
                "type": "package_info",
                "name": &package_info.name,
                "description": &package_info.description,
                "homepage": &package_info.homepage,
                "environments": &package_info.environments,
                "current_environment": &package_info.current_environment,
                "git_status": package_info.git_status.as_ref().map(label),
                "refusal": package_info.refusal.as_ref().map(ToString::to_string),
                "refusal_elsewhere": package_info.refusal_elsewhere.as_ref().map(ToString::to_string),
                "dotfiles": dotfiles,
                "deploy_commands": package_info.deploy_commands,
            }))
        }
        PackageEvent::EnvironmentStatusChecked {
            environment_status, ..
        } => {
            let dep_statuses = dep_statuses_to_json(&environment_status.dependency_statuses);
            let rec_statuses = dep_statuses_to_json(&environment_status.recommend_statuses);

            Some(with_fields(
                serde_json::json!({
                    "type": "environment_status",
                    "environment": &environment_status.environment_name,
                    "is_current": environment_status.is_current,
                    "install_command": &environment_status.install_command,
                    "check_command": &environment_status.check_command,
                    "dependencies": &environment_status.dependencies,
                    "dependency_statuses": dep_statuses,
                    "recommends": &environment_status.recommends,
                    "recommend_statuses": rec_statuses,
                    "installed_by": installed_by_json(&environment_status.installed_by),
                }),
                status_fields(&environment_status.status),
            ))
        }
        PackageEvent::PackageListReady { .. } => None, // CLI-specific event for spinner setup
        // Checks finish in any order, so an item's row comes from the listing
        // that follows the last item, in the listing's order. `handle_list` sends
        // that listing after every item it sends, cancellation included.
        PackageEvent::PackageListItemCompleted { .. } => None,
        PackageEvent::ValidationResultCompleted {
            validation_result, ..
        } => {
            let issues: Vec<Value> = validation_result.issues.iter().map(issue_json).collect();
            Some(
                serde_json::json!({ "type": "validation_result", "package": &validation_result.package_name, "path": validation_result.path.display().to_string(), "outcome": label(validation_result.outcome), "issues": issues }),
            )
        }
        PackageEvent::RemovalDependencyInfo {
            dependent_packages,
            package_name,
            ..
        } => Some(
            serde_json::json!({ "type": "removal_dependency_info", "package": package_name, "dependent_packages": dependent_packages }),
        ),
        PackageEvent::DotfileCleanupInfo {
            package_name,
            dotfile_targets,
            ..
        } => Some(serde_json::json!({
            "type": "dotfile_cleanup_info",
            "package_name": package_name,
            "dotfile_targets": dotfile_targets,
        })),
        PackageEvent::SpecListItemCompleted { spec_item, .. } => Some(serde_json::json!({
            "type": "spec_list_item",
            "name": &spec_item.name,
            "description": &spec_item.description,
            "environments": &spec_item.environments,
            "git_status": spec_item.git_status.as_ref().map(label),
        })),
        PackageEvent::SpecListLoaded { spec_list, .. } => {
            let invalid: Vec<Value> = spec_list
                .invalid_packages
                .iter()
                .map(parse_failure_json)
                .collect();
            Some(serde_json::json!({
                "type": "spec_list_summary",
                "environment": &spec_list.current_environment,
                "package_directory": &spec_list.package_directory,
                "total_specs": spec_list.specs.len(),
                "invalid_packages": invalid,
                "refused": refused_json(&spec_list.refused),
            }))
        }
        PackageEvent::DotfileListLoaded { dotfile_list, .. } => {
            // One row per ENTRY, not per package: a caller asking what is
            // deployed where is asking about entries, and a package carrying
            // three of them is three answers.
            let entries: Vec<Value> = dotfile_list
                .packages
                .iter()
                .flat_map(|pkg| {
                    let origin = origin_label(pkg.origin());
                    let label = pkg.label();
                    pkg.dotfiles_for_listing(&dotfile_list.current_environment)
                        .into_iter()
                        .map(move |(scope, entry)| {
                            let mut row = dotfile_entry_json(&label, scope, entry);
                            row["origin"] = origin.into();
                            row
                        })
                })
                .collect();

            // A refused package is not a package with no dotfiles, and an
            // assistant reading `total` cannot tell those apart unless the
            // refusals are their own field.
            let refused = refused_json(&dotfile_list.refused);

            Some(serde_json::json!({
                "type": "dotfile_list",
                "package_directory": &dotfile_list.package_directory,
                "dotfiles_directory": &dotfile_list.dotfiles_directory,
                "total": entries.len(),
                "entries": entries,
                "refused": refused,
            }))
        }
        PackageEvent::PackageListLoaded { package_list, .. } => {
            let invalid: Vec<Value> = package_list
                .invalid_packages
                .iter()
                .map(parse_failure_json)
                .collect();
            let summary = serde_json::json!({
                "type": "package_list_summary",
                "environment": &package_list.current_environment,
                "package_directory": &package_list.package_directory,
                "total_packages": package_list.counts.listed,
                "not_installed_count": package_list.counts.not_installed,
                "no_check_count": package_list.counts.no_check,
                "conflicts_count": package_list.counts.conflicts,
                "invalid_packages": invalid,
                "refused": refused_json(&package_list.refused),
            });
            return package_list
                .valid_packages
                .iter()
                .map(package_list_item_json)
                .chain([summary])
                .collect();
        }
        PackageEvent::RecommendStarted { recommend_name, .. } => Some(serde_json::json!({
            "type": "recommend_started",
            "package": recommend_name,
        })),
        PackageEvent::RecommendSucceeded { recommend_name, .. } => Some(serde_json::json!({
            "type": "recommend_succeeded",
            "package": recommend_name,
        })),
        PackageEvent::RecommendFailed {
            operation_info,
            recommend_name,
            error,
        } => {
            // The row carries the failure's own fields, `package` included when the
            // failure names one, and the recommend under a key of its own, since a
            // dependency of the recommend can be what failed. A command to run in
            // a terminal installs the recommend, not its parent, and leaves out the
            // recommend's own recommends as the install did.
            let mut recommend = OperationInfo {
                package_name: recommend_name.clone(),
                ..operation_info.clone()
            };
            recommend.context.install.skip_recommends = true;
            let mut row = failure_json(error, Some(&recommend));
            if let Value::Object(map) = &mut row {
                map.remove("status");
            }
            row["type"] = "recommend_failed".into();
            row["recommend"] = recommend_name.as_str().into();
            Some(row)
        }
        PackageEvent::SettledEarlier {
            package_name,
            recommend_name,
            settled,
            ..
        } => Some(serde_json::json!({
            "type": "settled_earlier",
            "package": package_name,
            "recommend": recommend_name,
            "settled": label(*settled),
        })),
        PackageEvent::BulkInstallOutcome {
            operation_info,
            package_name,
            outcome,
        } => Some(match outcome {
            BulkOutcome::Settled(settled) => serde_json::json!({
                "type": "install_settled",
                "package": package_name,
                "settled": label(*settled),
            }),
            BulkOutcome::Failed(failure) => {
                // The operation names no package, and a command to run in a
                // terminal installs this one.
                let package = OperationInfo {
                    package_name: package_name.clone(),
                    ..operation_info.clone()
                };
                let mut row = failure_json(failure, Some(&package));
                if let Value::Object(map) = &mut row {
                    map.remove("status");
                }
                row["type"] = "install_failed".into();
                row["package"] = package_name.as_str().into();
                row
            }
            BulkOutcome::NotTried { needs } => serde_json::json!({
                "type": "install_not_tried",
                "package": package_name,
                "needs": needs,
            }),
        }),
        // The result lists these, beside the results of the install and the deploy.
        PackageEvent::DotfilesLeftOut { .. } => None,
        PackageEvent::DotfilesOfPackage { package_name, .. } => Some(serde_json::json!({
            "type": "dotfiles_of_package",
            "package": package_name,
        })),
        PackageEvent::InstallPlanned {
            package_name,
            required_by,
            ..
        } => Some(serde_json::json!({
            "type": "install_planned",
            "package": package_name,
            "required_by": required_by,
        })),
        // Only a canceled install sends it, and this server never cancels one;
        // rendered so that a server that can will report it.
        PackageEvent::RecommendsUntried { names, .. } => Some(serde_json::json!({
            "type": "recommends_untried",
            "packages": names,
        })),
        PackageEvent::Warning { warning, .. } => Some(serde_json::json!({
            "type": "warning",
            "message": warning.to_string(),
        })),
        // A warning row like any other, so a caller reading warnings reads it.
        PackageEvent::CollisionsUnchecked { sources, .. } => Some(serde_json::json!({
            "type": "warning",
            "message": selfie::package::service::collisions_unchecked_warning(sources).to_string(),
        })),
        // `spec_target` and `condition` rather than `target` and `kind`, which mean
        // the expanded path and the source kind on every other dotfile row.
        PackageEvent::DotfileRefused {
            package,
            spec_target,
            refusal,
            ..
        } => Some(serde_json::json!({
            "type": "dotfile_refused",
            "package": package,
            "spec_target": spec_target,
            "condition": label(refusal.condition),
            "location": label(refusal.at),
            "message": refusal.message.to_string(),
        })),
        PackageEvent::DotfileFailed {
            package,
            spec_target,
            failure,
            ..
        } => Some(serde_json::json!({
            "type": "dotfile_failed",
            "package": package,
            "spec_target": spec_target,
            "operation": label(failure.operation),
            "error": failure.error.to_string(),
            "message": failure.message.to_string(),
        })),
        PackageEvent::DotfileDeploying { source, target, .. } => Some(with_source(
            serde_json::json!({
                "type": "dotfile_deploying",
                "target": target,
            }),
            source,
        )),
        PackageEvent::DotfileDeployed {
            source,
            target,
            backup,
            ..
        } => Some(with_source(
            serde_json::json!({
                "type": "dotfile_deployed",
                "target": target,
                // Null when nothing was kept, so an assistant can tell "no copy" from
                // a field this server forgot to send.
                "backup": backup,
            }),
            source,
        )),
        PackageEvent::DotfileSkipped {
            source,
            target,
            reason,
            ..
        } => Some(with_source(
            skip_reason_fields(
                serde_json::json!({
                    "type": "dotfile_skipped",
                    "target": target,
                }),
                reason,
            ),
            source,
        )),
        // A conflict carries its diff, or its line counts in `hidden` and why its
        // content is left out. Each is null in the other. An assistant's
        // transcript leaves this machine, so a private entry sends no content.
        PackageEvent::DotfileConflict {
            operation_info,
            source,
            target,
            detail,
            declined,
        } => {
            let package = package.or_else(|| name_deployed(operation_info));
            let (diff, hidden) = match detail {
                ConflictReport::Diff(diff) => (Value::from(diff.to_string()), Value::Null),
                ConflictReport::Private {
                    because,
                    diff: _,
                    resolved_lines,
                    current_lines,
                } => (
                    Value::Null,
                    hidden_content(because.into(), *resolved_lines, *current_lines, package),
                ),
                ConflictReport::Hidden {
                    resolved_lines,
                    current_lines,
                } => (
                    Value::Null,
                    hidden_content(
                        "secret_bearing_entry",
                        *resolved_lines,
                        *current_lines,
                        package,
                    ),
                ),
            };
            Some(with_source(
                serde_json::json!({
                    "type": "dotfile_conflict",
                    "target": target,
                    "diff": diff,
                    "hidden": hidden,
                    "declined": declined,
                }),
                source,
            ))
        }
        // `drift_type` stays the bare classification an assistant can match on.
        // Null when only the mode differs, as `mode` is when only the content does.
        PackageEvent::DotfileDriftDetected {
            target,
            drift_type,
            mode,
            ..
        } => Some(serde_json::json!({
            "type": "dotfile_drift_detected",
            "target": target,
            "drift_type": drift_type.as_ref().map(label),
            "mode": mode.map(|difference| serde_json::json!({
                "found": difference.found,
                "wanted": difference.wanted,
            })),
        })),
        PackageEvent::DotfileModeSet {
            source,
            target,
            difference,
            dry_run,
            ..
        } => Some(with_source(
            serde_json::json!({
                "type": "dotfile_mode_set",
                "target": target,
                "found": difference.found,
                "wanted": difference.wanted,
                "dry_run": dry_run,
            }),
            source,
        )),
        PackageEvent::DotfileModePending {
            source,
            target,
            difference,
            until,
            ..
        } => Some(with_source(
            serde_json::json!({
                "type": "dotfile_mode_pending",
                "target": target,
                "found": difference.found,
                "wanted": difference.wanted,
                "until": <&str>::from(until),
            }),
            source,
        )),
        PackageEvent::DotfileOrphaned {
            source,
            target,
            package,
            ..
        } => Some(with_source(
            serde_json::json!({
                "type": "dotfile_orphaned",
                "target": target,
                // Null when the record does not say, so an assistant can tell that
                // from a field this server forgot to send.
                "package": package,
            }),
            source,
        )),
        PackageEvent::PostInstallNote {
            package_name, note, ..
        } => Some(serde_json::json!({
            "type": "post_install_note",
            "package": package_name,
            "note": note,
        })),
        PackageEvent::SyncRepoStatus {
            repo_root,
            branch,
            added_count,
            modified_count,
            deleted_count,
            staged_count,
            upstream,
            pulls_from,
            push,
            private_files,
            unread_specs,
            ..
        } => {
            let mut row = serde_json::json!({
                "type": "sync_repo_status",
                "repo_root": repo_root.display().to_string(),
                "branch": branch,
                "added_count": added_count,
                "modified_count": modified_count,
                "deleted_count": deleted_count,
                "staged_count": staged_count,
                "upstream": upstream.label(),
                "private_files": private_files
                    .iter()
                    .map(|file| {
                        let reason: &str = (&file.because).into();
                        let refusal = match &file.because {
                            PrivateBecause::Refused(refusal) => Some(refusal.to_string()),
                            PrivateBecause::OwnerOnlyMode
                            | PrivateBecause::OwnerOnlyOnDisk
                            | PrivateBecause::RunsCommands => None,
                        };
                        serde_json::json!({
                            "path": file.path.display().to_string(),
                            "reason": reason,
                            "refusal": refusal,
                        })
                    })
                    .collect::<Vec<_>>(),
                "unread_specs": unread_specs.as_ref().map(|unread| serde_json::json!({
                    "paths": unread
                        .specs()
                        .iter()
                        .map(|spec| spec.display().to_string())
                        .collect::<Vec<_>>(),
                    "message": unread.sentence().to_string(),
                })),
            });
            // The counts are left out when there was nothing to count against,
            // so a missing upstream cannot be read as zero commits ahead.
            match upstream {
                Upstream::Tracked { ahead, behind } => {
                    row["ahead"] = (*ahead).into();
                    row["behind"] = (*behind).into();
                }
                Upstream::Uncounted(uncounted) => {
                    row["upstream_message"] = uncounted.to_string().into();
                }
                Upstream::Missing(missing) => {
                    row["upstream_message"] = missing.to_string().into();
                }
            }
            if let Some(message) = push.refspecs_message() {
                row["push_refspecs_message"] = message.to_string().into();
            }
            // `ahead` is what waits to be pushed, so with a push that goes
            // elsewhere the upstream's count of it is not an answer.
            if let Some(label) = push.label() {
                let fields = row.as_object_mut().expect("constructed as an object");
                fields.remove("ahead");
                fields.insert("push".to_string(), label.into());
                if let Some(message) = push.uncounted_message() {
                    fields.insert("push_message".to_string(), message.to_string().into());
                }
                if let PushTarget::Other { to, waiting, .. } = &push.target {
                    fields.insert("push_remote".to_string(), to.remote.clone().into());
                    fields.insert("push_branch".to_string(), to.branch.clone().into());
                    if let Waiting::Counted(ahead) = waiting {
                        fields.insert("ahead".to_string(), (*ahead).into());
                    }
                }
                if let Some(from) = pulls_from {
                    fields.insert("upstream_remote".to_string(), from.remote.clone().into());
                    fields.insert("upstream_branch".to_string(), from.branch.clone().into());
                }
            }
            Some(row)
        }
        PackageEvent::SyncDriftSummary {
            new_targets,
            drifted_targets,
            matches_not_recorded_count,
            total_deployed,
            refused_count,
            warned,
            unverified_count,
            orphan_count,
            unjudged_count,
            drift_outcome,
            ..
        } => Some(serde_json::json!({
            "type": "sync_drift_summary",
            "new_count": new_targets.len(),
            "new_targets": new_targets,
            "drifted_targets": drifted_targets
                .iter()
                .map(|drifted| drifted.target.as_str())
                .collect::<Vec<_>>(),
            "matches_not_recorded_count": matches_not_recorded_count,
            "total_deployed": total_deployed,
            "refused_count": refused_count,
            "warned": warned,
            "unverified_count": unverified_count,
            "orphan_count": orphan_count,
            "unjudged_count": unjudged_count,
            "drift_outcome": label(*drift_outcome),
        })),
        PackageEvent::SyncCommitCreated {
            package_name,
            message,
            files,
            ..
        } => Some(serde_json::json!({
            "type": "sync_commit_created",
            "package": package_name,
            "message": message,
            "files": files
                .iter()
                .map(|file| serde_json::json!({
                    "path": file.path.display().to_string(),
                    "change": label(file.kind),
                }))
                .collect::<Vec<_>>(),
        })),

        // The reason, the kind and the location as separate fields. A caller
        // branches on `kind` rather than reading the sentence: `reason` is prose to
        // display, and matching on it is what this whole area was rewritten to stop
        // callers having to do.
        //
        // `line` and `column` are null for the four kinds that have no location.
        // Absent because there is none, not because nobody wired it.
        //
        // `level` tells a file selfie would have used from a dotfiles spec a
        // package spec shadows, with the labels a validation issue's `level` has.
        PackageEvent::SpecSkipped { level, error, .. } => Some(skipped_json(*level, error)),

        // Listed rather than matched with `_`, so a variant added later is a
        // compile error here instead of vanishing from every tool's output.
        //
        // `Completed` is read by `collect_events` for the operation's result
        // rather than emitted as a data event, and the lifecycle and log variants
        // carry nothing a tool caller acts on.
        // A step's end is lifecycle too: a failed step's cause arrives as its own
        // warning or failure. So is the list of entries a run is about to walk,
        // which only lays out what a terminal shows next.
        PackageEvent::Started { .. }
        | PackageEvent::Progress { .. }
        | PackageEvent::StepEnded { .. }
        | PackageEvent::Completed { .. }
        | PackageEvent::Canceled { .. }
        | PackageEvent::Trace { .. }
        | PackageEvent::Debug { .. }
        | PackageEvent::DotfileEntriesPlanned { .. } => None,
        // A command's streamed output is never sent to an MCP client, whose
        // transcript an AI reads and keeps. A failed install carries both of its
        // pipes, bounded, in the failure instead.
        PackageEvent::Info { .. } => None,
    };
    row.into_iter().collect()
}

/// One validation issue as JSON, for a validation result and for a spec refused
/// as invalid alike.
fn issue_json(issue: &selfie::package::event::ValidationIssueData) -> Value {
    issue_row(&IssueRow {
        level: issue.level,
        category: validation_category_label(issue.category),
        field: &issue.field,
        message: &issue.message.to_string(),
        suggestion: issue.suggestion.as_deref(),
        location: issue.location,
    })
}

/// The fields of one validation issue, named so that two text fields cannot be
/// passed in each other's place.
struct IssueRow<'a> {
    level: selfie::validation::ValidationLevel,
    category: &'static str,
    field: &'a str,
    message: &'a str,
    suggestion: Option<&'a str>,
    location: Option<selfie::yaml::SourceLocation>,
}

/// Renders one validation issue as `level`, `category`, `field`, `message`,
/// `suggestion`, and `line` and `column`, which are null when the issue has no
/// place in the file.
fn issue_row(issue: &IssueRow<'_>) -> Value {
    serde_json::json!({
        // Without the level, an assistant cannot tell an error, a warning and a
        // notice apart, and the notice, which never makes a package invalid, reads
        // as a defect beside a clean `outcome`.
        "level": label(issue.level),
        "category": issue.category,
        "field": issue.field,
        "message": issue.message,
        "suggestion": issue.suggestion,
        "line": issue.location.map(|at| at.line()),
        "column": issue.location.map(|at| at.column()),
    })
}

/// Renders each changed spec `sync push` refused as its `path` and its
/// `issues`, each issue with the fields [`issue_row`] gives it.
pub(crate) fn push_failures_json(
    failures: &[selfie::sync_service::PackageValidationFailure],
) -> Vec<Value> {
    failures
        .iter()
        .map(|failure| {
            let issues: Vec<Value> = failure
                .issues
                .iter()
                .map(|issue| {
                    issue_row(&IssueRow {
                        level: issue.level,
                        category: push_category_label(issue.category),
                        field: &issue.field,
                        message: &issue.message.to_string(),
                        suggestion: issue.suggestion.as_deref(),
                        location: issue.location,
                    })
                })
                .collect();
            // `display`, not serde: a path that is not UTF-8 fails to serialize.
            serde_json::json!({ "path": failure.path.display().to_string(), "issues": issues })
        })
        .collect()
}

/// Labels the category of an issue `selfie sync push` reports.
pub(crate) fn push_category_label(
    category: selfie::sync_service::PushIssueCategory,
) -> &'static str {
    use selfie::sync_service::PushIssueCategory;

    match category {
        PushIssueCategory::Validation(category) => validation_category_label(category),
        PushIssueCategory::NameCollision => "name_collision",
        PushIssueCategory::FileError => "file_error",
        PushIssueCategory::ParseError => "parse_error",
        PushIssueCategory::DeployRefusal => "deploy_refusal",
    }
}

/// Labels the category of an issue `selfie spec validate` reports.
// Hand-written rather than derived: the enum's strum `to_string` is its wording
// for a person, and `IntoStaticStr` would take that wording instead of the
// snake_case label.
pub(crate) fn validation_category_label(category: ValidationErrorCategory) -> &'static str {
    match category {
        ValidationErrorCategory::RequiredField => "required_field",
        ValidationErrorCategory::InvalidValue => "invalid_value",
        ValidationErrorCategory::Environment => "environment",
        ValidationErrorCategory::CommandSyntax => "command_syntax",
        ValidationErrorCategory::UrlFormat => "url_format",
        ValidationErrorCategory::PathFormat => "path_format",
        ValidationErrorCategory::Dependency => "dependency",
        ValidationErrorCategory::Advisory => "advisory",
    }
}

/// Labels a check or listing row's status, or `None` for a package with no
/// entry in this environment.
fn check_status_label(status: &EnvironmentStatus) -> Option<&'static str> {
    use selfie::package::event::{CheckFailure, UnknownStatus};

    Some(match status {
        EnvironmentStatus::Installed => "installed",
        EnvironmentStatus::NotInstalled { .. } => "not installed",
        EnvironmentStatus::Unknown(UnknownStatus::NotInEnvironment) => return None,
        EnvironmentStatus::Unknown(UnknownStatus::NoCheckCommand) => "no check command defined",
        EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(CheckFailure::TimedOut(_))) => {
            "timed out"
        }
        EnvironmentStatus::Unknown(_) => "error",
    })
}

/// Adds `fields` to the JSON object `row`.
fn with_fields(mut row: Value, fields: serde_json::Map<String, Value>) -> Value {
    if let Value::Object(map) = &mut row {
        map.extend(fields);
    }
    row
}

/// Renders a check row's `exit_code`, plus the fields [`failure_fields`] gives
/// for why a check gave no answer. Each field is null where it does not apply.
fn check_failure_fields(status: &EnvironmentStatus) -> serde_json::Map<String, Value> {
    let mut fields = failure_fields(match status {
        EnvironmentStatus::Unknown(selfie::package::event::UnknownStatus::CheckFailed(failure)) => {
            Some(failure)
        }
        _ => None,
    });
    fields.insert("exit_code".to_string(), exit_code_json(status));
    fields
}

/// The exit code of a check that said not installed, or null for any other
/// status and for a check that ended on a signal.
fn exit_code_json(status: &EnvironmentStatus) -> Value {
    match status {
        EnvironmentStatus::NotInstalled { exit_code } => Value::from(*exit_code),
        EnvironmentStatus::Installed | EnvironmentStatus::Unknown(_) => Value::Null,
    }
}

/// Renders why a check or installed-by command gave no answer as `kind`, `reason`,
/// `working_directory`, and for a timeout `timeout_seconds` and `limit`, each
/// null where it does not apply.
fn failure_fields(
    failure: Option<&selfie::package::event::CheckFailure>,
) -> serde_json::Map<String, Value> {
    use selfie::package::event::CheckFailure;

    let working_directory = match failure {
        Some(CheckFailure::WorkingDirectoryUnusable(unusable)) => {
            Some(unusable.working_directory_bounded())
        }
        _ => None,
    };
    let mut fields = serde_json::Map::new();
    fields.insert(
        "kind".to_string(),
        Value::from(failure.map(CheckFailure::kind)),
    );
    fields.insert(
        "reason".to_string(),
        Value::from(failure.map(ToString::to_string)),
    );
    fields.insert(
        "working_directory".to_string(),
        Value::from(working_directory),
    );
    fields.extend(timed_out_fields(match failure {
        Some(CheckFailure::TimedOut(timed_out)) => Some(timed_out),
        _ => None,
    }));
    fields
}

/// Renders each dependency or recommendation as its `name` and the fields
/// [`status_fields`] gives its status.
fn dep_statuses_to_json(statuses: &[selfie::package::event::DependencyStatus]) -> Vec<Value> {
    statuses
        .iter()
        .map(|dep| {
            let mut row = status_fields(&dep.status);
            row.insert("name".to_string(), Value::from(dep.name.as_str()));
            Value::Object(row)
        })
        .collect()
}

/// Renders a package's status as fields, each null where it does not apply.
///
/// `status` is always set. `exit_code` is the code of a check that said not
/// installed. An unknown status adds `kind`, the label to branch on, and
/// `reason`, its prose. A spec that could not be parsed or read adds `failure`,
/// a name several files claim adds `conflicting_paths`, and a refused spec adds
/// `refusal` as `{kind, reason}`. A check that gave no answer adds the
/// `working_directory`, `timeout_seconds` and `limit` that [`failure_fields`]
/// gives a check row.
// One function renders the package's own status and every dependency and
// recommendation row, so the two shapes cannot disagree.
fn status_fields(status: &EnvironmentStatus) -> serde_json::Map<String, Value> {
    use selfie::package::{event::UnknownStatus, port::LookupFailure};

    let mut fields = serde_json::Map::new();
    let status_label = match status {
        EnvironmentStatus::Installed => "installed",
        EnvironmentStatus::NotInstalled { .. } => "not installed",
        EnvironmentStatus::Unknown(_) => "unknown",
    };
    fields.insert("status".to_string(), Value::from(status_label));
    fields.insert("exit_code".to_string(), exit_code_json(status));
    let unknown = match status {
        EnvironmentStatus::Unknown(unknown) => Some(unknown),
        _ => None,
    };
    fields.insert(
        "kind".to_string(),
        Value::from(unknown.and_then(UnknownStatus::kind)),
    );
    fields.insert(
        "reason".to_string(),
        Value::from(unknown.map(ToString::to_string)),
    );
    let failure = match unknown {
        Some(UnknownStatus::LookupFailed(LookupFailure::Unloadable(spec))) => {
            parse_failure_json(spec.failure())
        }
        _ => Value::Null,
    };
    fields.insert("failure".to_string(), failure);
    let paths = match unknown {
        Some(UnknownStatus::LookupFailed(LookupFailure::AmbiguousName(name))) => {
            paths_json(name.conflicting_paths())
        }
        _ => Value::Null,
    };
    fields.insert("conflicting_paths".to_string(), paths);
    let refusal = match unknown {
        Some(UnknownStatus::Refused { kind, reason }) => serde_json::json!({
            "kind": label(*kind),
            "reason": reason.to_string(),
        }),
        _ => Value::Null,
    };
    fields.insert("refusal".to_string(), refusal);
    let check = match unknown {
        Some(UnknownStatus::CheckFailed(check) | UnknownStatus::InstallerUnknown(check)) => {
            Some(check)
        }
        _ => None,
    };
    let working_directory = match check {
        Some(CheckFailure::WorkingDirectoryUnusable(unusable)) => {
            Some(unusable.working_directory_bounded())
        }
        _ => None,
    };
    fields.insert(
        "working_directory".to_string(),
        Value::from(working_directory),
    );
    fields.extend(timed_out_fields(match check {
        Some(CheckFailure::TimedOut(timed_out)) => Some(timed_out),
        _ => None,
    }));
    fields
}

fn installed_by_details(result: &InstalledByResult) -> Value {
    match result {
        InstalledByResult::Clean { installed_by } => {
            serde_json::json!({ "installed_by": installed_by })
        }
        InstalledByResult::Conflicts {
            installed_by,
            expected,
        } => {
            serde_json::json!({ "installed_by": installed_by, "expected": expected })
        }
        InstalledByResult::NotInstalled | InstalledByResult::NoInstalledByCommand => Value::Null,
        InstalledByResult::Error(error) => serde_json::json!({ "error": error.to_string() }),
        InstalledByResult::CouldNotRun(failure) => {
            serde_json::json!({ "error": failure.to_string() })
        }
        InstalledByResult::Unconfigured(message) => {
            serde_json::json!({ "error": message.to_string() })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_samples::{ambiguous, directory_unreadable, not_found, unloadable};
    use futures::stream;
    use selfie::package::event::{
        CheckResult, CheckResultData, DriftType, InstalledByResultData, OperationContext,
        OperationFailure, OperationInfo, OperationSuccess, RefusalKind, RepoPath, StepCount,
        metadata::OperationType,
    };
    use selfie::package::event::{ConflictDiff, PrivateDiff};
    use std::time::Instant;
    use uuid::Uuid;

    // A file under the package directory `/home/u/packages`.
    fn package_file(path: &str) -> DotfileSource {
        DotfileSource::File(RepoPath {
            base: Some(selfie::package::event::SourceBase {
                kind: selfie::package::event::BaseKind::PackageDirectory,
                directory: "/home/u/packages".into(),
            }),
            path: path.into(),
        })
    }

    // A dotfile row gives the source in full, so an assistant needs no config to
    // find the file, and the base it is relative to, so it can show it as the
    // CLI does.
    #[tokio::test]
    async fn a_dotfile_row_names_its_source_in_full_and_by_base() {
        let events = vec![PackageEvent::DotfileSkipped {
            operation_info: test_op_info(),
            source: package_file("bat/config"),
            target: "/home/u/.config/bat/config".to_string(),
            reason: SkipReason::DryRun,
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;
        let row = &result.data["data"][0];

        assert_eq!(row["source"], "/home/u/packages/bat/config");
        assert_eq!(row["base"], "packages");
        assert_eq!(row["relative_path"], "bat/config");
    }

    // An install and the deploy after it score as the worse of the two, and each
    // keeps the payload it has by itself.
    #[tokio::test]
    async fn an_install_and_its_deploy_score_as_the_worse_of_the_two() {
        use selfie::install_deploy::DeployStep;
        use selfie::package::event::Cancellation;

        let ended = |result| PackageEvent::Completed {
            operation_info: test_op_info(),
            result,
        };
        let clean = || ended(OperationResult::Success(test_common::plain_success()));
        let failed = || {
            ended(OperationResult::Failure(test_common::worded_failure(
                "broke",
            )))
        };
        let canceled = || PackageEvent::Canceled {
            operation_info: test_op_info(),
            reason: Cancellation::Deploy,
        };
        let stream = |event| -> EventStream { Box::pin(stream::iter([event])) };
        let run = async |install, deploy: Option<PackageEvent>| {
            collect_install_and_deploy(InstallThenDeploy {
                install: stream(install),
                deploy: DeployStep::new(move |_| deploy.map(stream)),
            })
            .await
        };

        let alone = run(clean(), None).await;
        assert!(alone.success);
        assert_eq!(alone.data["result"]["status"], "success");
        assert_eq!(alone.data["result"]["dotfiles"], Value::Null);

        for (install, deploy, status) in [
            (clean(), failed(), "failed"),
            (failed(), clean(), "failed"),
            (clean(), canceled(), "canceled"),
            (failed(), canceled(), "canceled"),
        ] {
            let plain = [install.clone(), deploy.clone()]
                .map(|event| async { collect_events(stream(event)).await.data["result"].clone() });
            let result = run(install, Some(deploy)).await;

            assert!(!result.success);
            let fields = &result.data["result"];
            assert_eq!(fields["status"], status, "{fields}");
            assert_eq!(fields["outcome"], status, "{fields}");
            let [install, deploy] = plain;
            assert_eq!(fields["install"], install.await);
            assert_eq!(fields["dotfiles"], deploy.await);
        }
    }

    // A deploy that had no package to cover is not reported as one that succeeded.
    #[tokio::test]
    async fn a_deploy_of_no_package_has_a_status_of_its_own() {
        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(OperationSuccess::NoPackageToDeploy {
                dry_run: false,
            }),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(result.success);
        assert_eq!(result.data["result"]["status"], "nothing_deployed");
        assert_eq!(result.data["result"]["outcome"], "clean");
    }

    // A path holding an escape sequence reaches the assistant as JSON, which
    // writes ESC as `\u001b`, so the serialized row carries no raw ESC for a
    // client to echo to a terminal.
    #[tokio::test]
    async fn a_row_naming_an_escape_sequence_serializes_without_a_raw_esc() {
        let events = vec![PackageEvent::DotfileSkipped {
            operation_info: test_op_info(),
            source: package_file("a\u{1b}[2Jb"),
            target: "/home/u/.a\u{1b}]0;t\u{7}".to_string(),
            reason: SkipReason::DryRun,
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;
        let json = serde_json::to_string(&result.data).unwrap();

        assert!(!json.contains('\u{1b}'), "{json}");
        assert!(json.contains("a\\u001b[2Jb"), "{json}");
    }

    // A record that names no base gives its spelling, never a path it cannot know
    // is full.
    #[tokio::test]
    async fn an_old_record_gives_its_spelling_and_no_full_path() {
        let events = vec![PackageEvent::DotfileOrphaned {
            operation_info: test_op_info(),
            source: DotfileSource::Recorded("vim/vimrc".to_string()),
            target: "/home/u/.vimrc".to_string(),
            package: Some("vim".to_string()),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;
        let row = &result.data["data"][0];

        assert!(row["source"].is_null(), "{row}");
        assert_eq!(row["recorded_source"], "vim/vimrc");
    }

    fn test_op_info() -> OperationInfo {
        OperationInfo {
            id: Uuid::new_v4(),
            operation_type: OperationType::PackageCheck,
            package_name: "test-pkg".to_string(),
            environment: "test".to_string(),
            context: OperationContext::default(),
            timestamp: Instant::now(),
        }
    }

    // The step count is a field of the result and no part of its message. Two
    // different numbers, so a swap of completed and total shows.
    #[tokio::test]
    async fn a_success_reports_its_steps_as_fields() {
        use selfie::package::event::{OperationSuccess, StepCount};

        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(OperationSuccess::DotfilesDeployed {
                deployed_count: 1,
                up_to_date_count: 0,
                dry_run: None,
                conflict_count: 0,
                refused_count: 0,
                failed_count: 0,
                orphan_count: 0,
                environment: "test".to_string(),
                steps_completed: StepCount::new(2, 3),
            }),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert_eq!(
            result.data["result"]["steps"],
            serde_json::json!({ "completed": 2, "total": 3 })
        );
        let message = result.data["result"]["message"].as_str().unwrap();
        assert!(!message.contains("steps"), "{message}");
    }

    // A result with no step count has no `steps` field, rather than a made-up one.
    #[tokio::test]
    async fn a_success_without_a_step_count_has_no_steps_field() {
        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(test_common::plain_success()),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(
            result.data["result"].get("steps").is_none(),
            "{}",
            result.data
        );
    }

    // An assistant that reports a deploy has to be able to tell the user how to
    // get their old file back, and has to be able to say "nothing was kept" when
    // that is the truth rather than when the field went missing. Hence a
    // key that is always present and null when nothing was copied.
    #[tokio::test]
    async fn a_deployment_carries_the_copy_it_kept_or_null() {
        let deployed = |backup: Option<&str>| PackageEvent::DotfileDeployed {
            operation_info: test_op_info(),
            source: package_file("myapp/config.toml"),
            target: "/home/u/.config/app.toml".to_string(),
            backup: backup.map(str::to_string),
        };

        let result = collect_events(Box::pin(stream::iter(vec![
            deployed(Some(
                "/home/u/.local/state/selfie/backups/app.toml-abc/stamp",
            )),
            deployed(None),
        ])))
        .await;

        let rows = result.data["data"].as_array().expect("two rows");
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(
            rows[0]["backup"],
            "/home/u/.local/state/selfie/backups/app.toml-abc/stamp"
        );
        assert!(
            rows[1]["backup"].is_null(),
            "a deploy that kept nothing says so rather than omitting the key: {:?}",
            rows[1]
        );
    }

    // A deployment row has exactly these keys.
    #[tokio::test]
    async fn a_deployment_row_keeps_its_published_keys() {
        let result = collect_events(Box::pin(stream::iter(vec![
            PackageEvent::DotfileDeployed {
                operation_info: test_op_info(),
                source: package_file("myapp/config.toml"),
                target: "/home/u/.config/app.toml".to_string(),
                backup: None,
            },
        ])))
        .await;

        let row = &result.data["data"][0];
        let keys: std::collections::BTreeSet<&str> = row
            .as_object()
            .expect("a row is an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from([
                "backup",
                "base",
                "kind",
                "relative_path",
                "source",
                "target",
                "type",
                "vars",
            ]),
            "row: {row}"
        );
    }

    // A deploy that refused an entry comes back as an error result, and the
    // payload agrees with the envelope.
    //
    // `tool_result` turns `success: false` into `CallToolResult::error`, so an
    // assistant is told the call did not do what was asked. The payload's
    // `status` has to move with it: `"status": "success"` inside a result
    // flagged as an error is the same two-meanings-in-one-field defect as the
    // counter this distinguishes.
    #[tokio::test]
    async fn a_deploy_that_refused_an_entry_is_an_error_result() {
        use selfie::package::event::{OperationSuccess, StepCount};

        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(OperationSuccess::DotfilesDeployed {
                deployed_count: 0,
                up_to_date_count: 0,
                dry_run: None,
                conflict_count: 0,
                refused_count: 1,
                failed_count: 0,
                orphan_count: 0,
                environment: "test".to_string(),
                steps_completed: StepCount::new(1, 1),
            }),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(!result.success);
        assert_eq!(result.data["result"]["status"], "refused");
        // The count is a field, because the tool description promises one. An
        // assistant looking for `refused` must not have to read `message`.
        assert_eq!(result.data["result"]["refused"], 1);
        assert!(
            result.data["result"]["message"]
                .as_str()
                .unwrap()
                .contains("1 refused"),
            "the count belongs in the message an assistant reads: {:?}",
            result.data["result"]["message"]
        );
    }

    // Every completed deploy result carries both counts, whatever its status, so an assistant
    // never reads a missing field as zero. `refused` wins the status when both are
    // set; a run that only failed is "failed".
    #[tokio::test]
    async fn a_deploy_result_carries_both_counts_and_its_status() {
        use selfie::package::event::{OperationSuccess, StepCount};

        let deployed = |refused_count, failed_count| PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(OperationSuccess::DotfilesDeployed {
                deployed_count: 1,
                up_to_date_count: 0,
                dry_run: None,
                conflict_count: 0,
                refused_count,
                failed_count,
                orphan_count: 0,
                environment: "test".to_string(),
                steps_completed: StepCount::new(3, 3),
            }),
        };
        for (refused, failed, status, success) in [
            (0, 0, "success", true),
            (1, 0, "refused", false),
            (0, 1, "failed", false),
            (1, 1, "refused", false),
        ] {
            let result =
                collect_events(Box::pin(stream::iter(vec![deployed(refused, failed)]))).await;
            let row = &result.data["result"];

            assert_eq!(row["status"], status, "{row}");
            assert_eq!(result.success, success, "{row}");
            assert_eq!(row["refused"], refused, "{row}");
            assert_eq!(row["failed"], failed, "{row}");
        }
    }

    // A failed entry is its own row, with the operation as a label and the error
    // and sentence as prose. Every operation is run, and `pinned` has no wildcard:
    // a new variant does not compile until it names its label.
    #[tokio::test]
    async fn a_failed_entry_carries_its_operation_as_a_label() {
        use selfie::package::event::{EntryOperation, Failure};
        use strum::IntoEnumIterator as _;

        let pinned = |operation: EntryOperation| match operation {
            EntryOperation::Resolve => "resolve",
            EntryOperation::Backup => "backup",
            EntryOperation::Write => "write",
            EntryOperation::PermissionFix => "permission_fix",
        };
        for operation in EntryOperation::iter() {
            let label = pinned(operation);
            let events = vec![PackageEvent::DotfileFailed {
                operation_info: test_op_info(),
                package: "bat".to_string(),
                spec_target: "~/.batrc".to_string(),
                failure: Failure {
                    operation,
                    error: test_common::message("Permission denied"),
                    message: test_common::message(
                        "'bat' dotfile '~/.batrc': Failed to write: Permission denied",
                    ),
                },
            }];

            let result = collect_events(Box::pin(stream::iter(events))).await;

            assert_eq!(
                result.data["data"][0],
                serde_json::json!({
                    "type": "dotfile_failed",
                    "package": "bat",
                    "spec_target": "~/.batrc",
                    "operation": label,
                    "error": "Permission denied",
                    "message": "'bat' dotfile '~/.batrc': Failed to write: Permission denied",
                })
            );
        }
    }

    // A drift that refused a target it could not examine -- a symlink, a fifo --
    // is an error result too. The mapping runs through `had_refusals` for both
    // variants, so each is pinned; drift is the tool whose success most reads as
    // "every file is clean".
    #[tokio::test]
    async fn a_drift_that_refused_a_target_is_an_error_result() {
        use selfie::package::event::{OperationSuccess, StepCount};

        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                new_count: 0,
                matches_not_recorded_count: 0,
                drift_count: 0,
                total_count: 0,
                refused_count: 1,
                unverified_count: 0,
                orphan_count: 0,
                unjudged_count: 0,
                environment: "test".to_string(),
                steps_completed: StepCount::new(0, 0),
            }),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(!result.success);
        assert_eq!(result.data["result"]["status"], "refused");
        assert_eq!(result.data["result"]["refused"], 1);
    }

    // The entries a run announces lay out a terminal's table and nothing else,
    // so a stream carrying them reads exactly as one without them.
    #[tokio::test]
    async fn the_entry_announcement_adds_nothing() {
        use selfie::package::event::{DotfileSource, PlannedEntry};

        let completed = || PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(test_common::plain_success()),
        };
        let announced = PackageEvent::DotfileEntriesPlanned {
            operation_info: test_op_info(),
            entries: vec![PlannedEntry {
                source: DotfileSource::Command("echo x".to_string()),
                target: "/home/u/.x".to_string(),
            }],
        };

        let with = collect_events(Box::pin(stream::iter(vec![announced, completed()]))).await;
        let without = collect_events(Box::pin(stream::iter(vec![completed()]))).await;

        assert_eq!(with.data, without.data);
    }

    // A drift row is the target and its bare classification, and nothing else an
    // assistant might read as an explanation.
    #[tokio::test]
    async fn a_drift_row_carries_the_target_its_type_and_its_mode_only() {
        let events = vec![
            PackageEvent::DotfileDriftDetected {
                operation_info: test_op_info(),
                source: selfie::package::event::DotfileSource::File(
                    selfie::package::event::RepoPath {
                        base: Some(selfie::package::event::SourceBase {
                            kind: selfie::package::event::BaseKind::PackageDirectory,
                            directory: "/r/packages".into(),
                        }),
                        path: "git/gitconfig".into(),
                    },
                ),
                target: "/home/u/.gitconfig".to_string(),
                drift_type: Some(DriftType::RepoChanged),
                mode: None,
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Success(test_common::plain_success()),
            },
        ];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let row = &result.data["data"][0];
        assert_eq!(row["drift_type"], "repo_changed");
        // A set, so the assertion holds whatever order the map keeps its keys in.
        let keys: std::collections::BTreeSet<&str> = row
            .as_object()
            .expect("a row is an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from(["drift_type", "mode", "target", "type"]),
            "row: {row}"
        );
    }

    // Each skip reason reaches an assistant as its own label, with the command
    // count and the link only for a secret-bearing dry run. The labels differ
    // from the sentences the terminal prints, so a row carrying the sentence
    // fails here. The labels come from the enum, so a rename of a variant is a
    // contract change this test pins. `pinned` has no wildcard: a new variant does
    // not compile until it names its label.
    #[tokio::test]
    async fn a_skip_row_carries_its_reason_as_a_label() {
        use selfie::package::event::SkipReasonDiscriminants;
        use strum::IntoEnumIterator as _;

        let pinned = |reason: &SkipReason| match reason {
            SkipReason::UpToDate => "up_to_date",
            SkipReason::InSync => "in_sync",
            SkipReason::PermissionsTightened => "permissions_tightened",
            SkipReason::ModeOnly => "mode_only",
            SkipReason::DryRun => "dry_run",
            SkipReason::SecretDryRun { .. } => "secret_dry_run",
            SkipReason::Unverifiable => "unverifiable",
        };
        // Every variant, not only those listed below: one value of each kind.
        for kind in SkipReasonDiscriminants::iter() {
            let reason = match kind {
                SkipReasonDiscriminants::UpToDate => SkipReason::UpToDate,
                SkipReasonDiscriminants::InSync => SkipReason::InSync,
                SkipReasonDiscriminants::PermissionsTightened => SkipReason::PermissionsTightened,
                SkipReasonDiscriminants::ModeOnly => SkipReason::ModeOnly,
                SkipReasonDiscriminants::DryRun => SkipReason::DryRun,
                SkipReasonDiscriminants::SecretDryRun => SkipReason::SecretDryRun {
                    commands: 1,
                    link: LinkAtTarget::NoLink,
                },
                SkipReasonDiscriminants::Unverifiable => SkipReason::Unverifiable,
            };
            assert_eq!(label(&reason), pinned(&reason), "{reason:?}");
        }
        let cases = [
            (SkipReason::UpToDate, "up_to_date", Value::Null, Value::Null),
            (SkipReason::InSync, "in_sync", Value::Null, Value::Null),
            (SkipReason::ModeOnly, "mode_only", Value::Null, Value::Null),
            (
                SkipReason::PermissionsTightened,
                "permissions_tightened",
                Value::Null,
                Value::Null,
            ),
            (SkipReason::DryRun, "dry_run", Value::Null, Value::Null),
            (
                SkipReason::SecretDryRun {
                    commands: 2,
                    link: LinkAtTarget::To("/etc/real".into()),
                },
                "secret_dry_run",
                Value::from(2),
                serde_json::json!({ "kind": "symlink", "destination": "/etc/real" }),
            ),
            (
                SkipReason::SecretDryRun {
                    commands: 1,
                    link: LinkAtTarget::NoLink,
                },
                "secret_dry_run",
                Value::from(1),
                serde_json::json!({ "kind": "none", "destination": null }),
            ),
            (
                SkipReason::SecretDryRun {
                    commands: 1,
                    link: LinkAtTarget::DestinationUnknown,
                },
                "secret_dry_run",
                Value::from(1),
                serde_json::json!({ "kind": "symlink", "destination": null }),
            ),
            (
                SkipReason::Unverifiable,
                "unverifiable",
                Value::Null,
                Value::Null,
            ),
        ];
        for (reason, label, commands, link) in cases {
            let events = vec![PackageEvent::DotfileSkipped {
                operation_info: test_op_info(),
                source: package_file("bat/config"),
                target: "/home/u/.batrc".to_string(),
                reason: reason.clone(),
            }];

            let result = collect_events(Box::pin(stream::iter(events))).await;

            let row = &result.data["data"][0];
            assert_eq!(label, pinned(&reason), "{reason:?}");
            assert_eq!(row["reason"], label, "{reason:?}");
            assert_eq!(row["commands"], commands, "{reason:?}");
            assert_eq!(row["link"], link, "{reason:?}");
        }
    }

    // Each drift type reaches an assistant as a label it can match on. Every
    // variant is run, and `pinned` has no wildcard: a new variant does not compile
    // until it names its label.
    #[tokio::test]
    async fn a_drift_row_carries_its_type_as_a_label() {
        use strum::IntoEnumIterator as _;

        let pinned = |drift: &DriftType| match drift {
            DriftType::RepoChanged => "repo_changed",
            DriftType::TargetChanged => "target_changed",
            DriftType::BothChanged => "both_changed",
            DriftType::NotTracked => "not_tracked",
            DriftType::MatchesNotRecorded => "matches_not_recorded",
            DriftType::New => "new",
        };
        for drift in DriftType::iter() {
            let label = pinned(&drift);
            let events = vec![PackageEvent::DotfileDriftDetected {
                operation_info: test_op_info(),
                source: selfie::package::event::DotfileSource::File(
                    selfie::package::event::RepoPath {
                        base: Some(selfie::package::event::SourceBase {
                            kind: selfie::package::event::BaseKind::PackageDirectory,
                            directory: "/r/packages".into(),
                        }),
                        path: "git/gitconfig".into(),
                    },
                ),
                target: "/home/u/.batrc".to_string(),
                drift_type: Some(drift.clone()),
                mode: None,
            }];

            let result = collect_events(Box::pin(stream::iter(events))).await;

            assert_eq!(result.data["data"][0]["drift_type"], label, "{drift:?}");
        }
    }

    // The modes are text, as a spec spells them. A drift row for content alone has a
    // null `mode`, and one for the mode alone a null `drift_type`.
    #[tokio::test]
    async fn a_mode_reaches_an_assistant_as_the_spec_spells_it() {
        let difference = selfie::package::event::ModeDifference {
            found: "0644".parse().unwrap(),
            wanted: "0600".parse().unwrap(),
        };
        let drifted = |drift_type, mode| PackageEvent::DotfileDriftDetected {
            operation_info: test_op_info(),
            source: package_file("bat/config"),
            target: "/home/u/.batrc".to_string(),
            drift_type,
            mode,
        };
        let set = |dry_run| PackageEvent::DotfileModeSet {
            operation_info: test_op_info(),
            source: package_file("bat/config"),
            target: "/home/u/.batrc".to_string(),
            difference,
            dry_run,
        };
        let events = vec![
            drifted(None, Some(difference)),
            drifted(Some(DriftType::TargetChanged), None),
            set(false),
            set(true),
            PackageEvent::DotfileModePending {
                operation_info: test_op_info(),
                source: package_file("bat/config"),
                target: "/home/u/.batrc".to_string(),
                difference,
                until: selfie::package::event::PendingUntil::ContentSettled,
            },
        ];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let rows = &result.data["data"];
        assert_eq!(
            rows[0],
            serde_json::json!({
                "type": "dotfile_drift_detected",
                "target": "/home/u/.batrc",
                "drift_type": null,
                "mode": { "found": "0644", "wanted": "0600" },
            })
        );
        assert_eq!(rows[1]["mode"], Value::Null);
        assert_eq!(rows[1]["drift_type"], "target_changed");
        for (row, dry_run) in [(&rows[2], false), (&rows[3], true)] {
            assert_eq!(row["type"], "dotfile_mode_set");
            assert_eq!(row["target"], "/home/u/.batrc");
            assert_eq!(
                (&row["found"], &row["wanted"]),
                (&"0644".into(), &"0600".into())
            );
            assert_eq!(row["dry_run"], dry_run);
            assert_eq!(row["kind"], "file");
        }
        assert_eq!(rows[4]["type"], "dotfile_mode_pending");
        assert_eq!(rows[4]["until"], "content_settled");
        assert_eq!(
            (&rows[4]["target"], &rows[4]["found"], &rows[4]["wanted"]),
            (&"/home/u/.batrc".into(), &"0644".into(), &"0600".into())
        );
        assert_eq!(rows[4]["kind"], "file");
    }

    // Every dotfile row says what kind of source it names, as the library
    // states it, with the labels `selfie_dotfiles_list` uses. `pinned` has no
    // wildcard: a new variant does not compile until it names its label.
    #[tokio::test]
    async fn a_dotfile_row_names_its_kind_of_source() {
        use selfie::package::event::DotfileSourceDiscriminants;
        use strum::IntoEnumIterator as _;

        let pinned = |source: &DotfileSource| match source {
            DotfileSource::File(_) => "file",
            DotfileSource::Template { .. } => "template",
            DotfileSource::Command(_) => "command",
            DotfileSource::Recorded(_) => "recorded",
        };
        // Every variant, not only those listed below: one value of each kind.
        for kind in DotfileSourceDiscriminants::iter() {
            let source = match kind {
                DotfileSourceDiscriminants::File => DotfileSource::File(RepoPath {
                    base: None,
                    path: "f".into(),
                }),
                DotfileSourceDiscriminants::Template => DotfileSource::Template {
                    file: RepoPath {
                        base: None,
                        path: "t".into(),
                    },
                    vars: Vec::new(),
                },
                DotfileSourceDiscriminants::Command => DotfileSource::Command("c".to_string()),
                DotfileSourceDiscriminants::Recorded => DotfileSource::Recorded("r".to_string()),
            };
            assert_eq!(label(&source), pinned(&source), "{source:?}");
        }
        let base = || {
            Some(selfie::package::event::SourceBase {
                kind: selfie::package::event::BaseKind::PackageDirectory,
                directory: "/home/u/packages".into(),
            })
        };
        for (source, kind) in [
            (
                DotfileSource::File(RepoPath {
                    base: base(),
                    path: "bat/config".into(),
                }),
                "file",
            ),
            (
                DotfileSource::Template {
                    file: RepoPath {
                        base: base(),
                        path: "git/config.tmpl".into(),
                    },
                    vars: vec!["email".to_string()],
                },
                "template",
            ),
            (DotfileSource::Command("op read x".to_string()), "command"),
            (
                DotfileSource::Recorded("bat/config".to_string()),
                "recorded",
            ),
        ] {
            assert_eq!(kind, pinned(&source), "{source:?}");
            let events = vec![PackageEvent::DotfileDeploying {
                operation_info: test_op_info(),
                source,
                target: "/home/u/.batrc".to_string(),
            }];

            let result = collect_events(Box::pin(stream::iter(events))).await;

            assert_eq!(result.data["data"][0]["kind"], kind);
        }
    }

    // A refused entry is its own row, with the condition and location as labels and
    // the sentence as prose. The condition set and the location set are pinned
    // here, since a rename is a change to what an assistant matches on. Every
    // variant is run, and the matches have no wildcard: a new variant does not
    // compile until it names its label.
    #[tokio::test]
    async fn a_refused_entry_carries_its_condition_and_location_as_labels() {
        use selfie::package::event::{Condition, Location, Refusal};
        use strum::IntoEnumIterator as _;

        let condition_label = |condition: Condition| match condition {
            Condition::Collision => "collision",
            Condition::InvalidEntry => "invalid_entry",
            Condition::TargetRule => "target_rule",
            Condition::Escapes => "escapes",
            Condition::InRepository => "in_repository",
            Condition::Symlink => "symlink",
            Condition::Irregular => "irregular",
            Condition::Directory => "directory",
            Condition::NotADirectory => "not_a_directory",
            Condition::Absent => "absent",
            Condition::Unreadable => "unreadable",
            Condition::Undetermined => "undetermined",
            Condition::EarlierProgramFailed => "earlier_program_failed",
        };
        let location_label = |at: Location| match at {
            Location::Entry => "entry",
            Location::Source => "source",
            Location::Template => "template",
            Location::Target => "target",
            Location::AboveTarget => "above_target",
        };
        let conditions = Condition::iter().map(|c| (c, condition_label(c)));
        let locations: Vec<_> = Location::iter()
            .map(|at| (at, location_label(at)))
            .collect();
        for ((condition, condition_label), (at, location_label)) in
            conditions.zip(locations.into_iter().cycle())
        {
            let events = vec![PackageEvent::DotfileRefused {
                operation_info: test_op_info(),
                package: "bat".to_string(),
                spec_target: "~/.batrc".to_string(),
                refusal: Refusal {
                    condition,
                    at,
                    message: test_common::message("Skipping 'bat/config': a sentence"),
                },
            }];

            let result = collect_events(Box::pin(stream::iter(events))).await;

            assert_eq!(
                result.data["data"][0],
                serde_json::json!({
                    "type": "dotfile_refused",
                    "package": "bat",
                    "spec_target": "~/.batrc",
                    "condition": condition_label,
                    "location": location_label,
                    "message": "Skipping 'bat/config': a sentence",
                })
            );
        }
    }

    // The conflict of an entry that runs commands, and of any other private one,
    // carry line counts and the reason, and no diff; any other repository file's
    // carries its diff and no counts.
    #[tokio::test]
    async fn a_conflict_row_carries_a_diff_or_hidden_counts() {
        let conflict = |detail: ConflictReport| PackageEvent::DotfileConflict {
            operation_info: test_op_info(),
            source: package_file("bat/config"),
            target: "/home/u/.batrc".to_string(),
            detail,
            declined: false,
        };
        let events = vec![
            conflict(ConflictReport::Diff(ConflictDiff::new(
                "-old\n+new\n".to_string(),
            ))),
            conflict(ConflictReport::Hidden {
                resolved_lines: 1,
                current_lines: 12,
            }),
            conflict(ConflictReport::Private {
                because: PrivateBecause::OwnerOnlyMode,
                diff: PrivateDiff::new("-token\n".to_string()),
                resolved_lines: 3,
                current_lines: 4,
            }),
        ];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let rows = &result.data["data"];
        assert_eq!(rows[0]["diff"], "-old\n+new\n");
        assert_eq!(rows[0]["hidden"], Value::Null);
        assert_eq!(rows[1]["diff"], Value::Null);
        assert_eq!(
            rows[1]["hidden"],
            serde_json::json!({
                "reason": "secret_bearing_entry",
                "message": "auto_accept has no effect on this conflict. Only the user can accept it, by \
                    running `selfie dotfiles deploy` in a terminal.",
                "resolved_lines": 1,
                "current_lines": 12
            })
        );
        assert_eq!(rows[2]["diff"], Value::Null);
        assert_eq!(
            rows[2]["hidden"],
            serde_json::json!({
                "reason": "private_entry",
                "message": "auto_accept has no effect on this conflict. Only the user can accept it, by \
                    running `selfie dotfiles deploy` in a terminal.",
                "resolved_lines": 3,
                "current_lines": 4
            })
        );
    }

    // A conflict an install skips names the command that settles it for the package
    // it belongs to, which can be any package of the run.
    #[tokio::test]
    async fn a_hidden_conflict_of_an_install_names_its_package() {
        let of_package = |name: &str| PackageEvent::DotfilesOfPackage {
            operation_info: test_op_info(),
            package_name: name.to_string(),
        };
        let conflict = || PackageEvent::DotfileConflict {
            operation_info: test_op_info(),
            source: package_file("bat/config"),
            target: "/home/u/.batrc".to_string(),
            detail: ConflictReport::Hidden {
                resolved_lines: 1,
                current_lines: 12,
            },
            declined: false,
        };
        let events = ["lib", "-app", "my app", "a\0b"]
            .into_iter()
            .flat_map(move |name| [of_package(name), conflict()]);

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let messages: Vec<&str> = result.data["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["hidden"]["message"].as_str())
            .map(|message| message.split_once("Only the user can accept it").unwrap().1)
            .collect();
        assert_eq!(
            messages,
            [
                ", by running `selfie dotfiles deploy lib` in a terminal.",
                ", by running `selfie dotfiles deploy -- -app` in a terminal.",
                ", by running `selfie dotfiles deploy 'my app'` in a terminal.",
                ".",
            ]
        );
    }

    // A deploy by name offers the command for that name alone, and a deploy of
    // everything the command without one. An install's own package, which its
    // conflicts can differ from, is never taken for the one being deployed.
    #[tokio::test]
    async fn a_hidden_conflict_of_a_deploy_names_what_was_asked_for() {
        for (operation_type, asked_for, command) in [
            (OperationType::DotfileDeploy, "lib", "deploy lib"),
            (OperationType::DotfileDeploy, "-lib", "deploy -- -lib"),
            (OperationType::DotfileDeploy, "", "deploy"),
            (OperationType::PackageInstall, "app", "deploy"),
        ] {
            let conflict = PackageEvent::DotfileConflict {
                operation_info: OperationInfo {
                    operation_type,
                    package_name: asked_for.to_string(),
                    ..test_op_info()
                },
                source: package_file("bat/config"),
                target: "/home/u/.batrc".to_string(),
                detail: ConflictReport::Hidden {
                    resolved_lines: 1,
                    current_lines: 12,
                },
                declined: false,
            };

            let result = collect_events(Box::pin(stream::iter([conflict]))).await;

            assert_eq!(
                result.data["data"][0]["hidden"]["message"],
                format!(
                    "auto_accept has no effect on this conflict. Only the user can accept it, \
                     by running `selfie dotfiles {command}` in a terminal."
                ),
                "{asked_for:?}"
            );
        }
    }

    // A diff an assistant is sent is cut to a bound, and a URL's credential is
    // masked before the cut, which would otherwise leave part of one behind where
    // it falls inside a URL. The padding sweeps the cut across the whole URL.
    #[tokio::test]
    async fn a_conflict_rows_diff_is_redacted_and_then_bounded() {
        use test_common::secrets::{FIXTURE_TOKEN, assert_secret_free};

        let url = format!("https://user:{FIXTURE_TOKEN}@host.example/r");
        for before in 900..=1000 {
            let diff = format!(
                "@@ -1 +1 @@\n {}\n-{url}\n {}END",
                "a".repeat(before),
                "b".repeat(9000)
            );
            let event = PackageEvent::DotfileConflict {
                operation_info: test_op_info(),
                source: package_file("bat/config"),
                target: "/home/u/.batrc".to_string(),
                detail: ConflictReport::Diff(ConflictDiff::new(diff)),
                declined: false,
            };

            let result = collect_events(Box::pin(stream::iter([event]))).await;

            let shown = result.data["data"][0]["diff"].as_str().unwrap();
            assert!(shown.starts_with("@@ -1 +1 @@\n a"), "{shown}");
            assert!(shown.ends_with("END"), "{shown}");
            assert!(shown.len() < 2200, "{} bytes", shown.len());
            assert_secret_free(shown, FIXTURE_TOKEN, "the diff");
        }
    }

    // An issue's location reaches an assistant as two numbers, as a skipped
    // spec's does, and as nulls when the issue has none.
    #[tokio::test]
    async fn a_validation_issue_carries_its_location_as_numbers() {
        let issue = |location| selfie::package::event::ValidationIssueData {
            category: ValidationErrorCategory::RequiredField,
            field: "name".to_string(),
            message: "m".into(),
            level: selfie::validation::ValidationLevel::Error,
            suggestion: None,
            location,
        };
        let events = vec![PackageEvent::ValidationResultCompleted {
            operation_info: test_op_info(),
            validation_result: selfie::package::event::ValidationResultData {
                package_name: "bat".to_string(),
                path: "/p/bat.yml".into(),
                spec_use: selfie::package::event::SpecUse::Used,
                environment: "test".to_string(),
                outcome: Outcome::Failed,
                issues: vec![issue(selfie::yaml::SourceLocation::new(5, 15)), issue(None)],
            },
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let issues = &result.data["data"][0]["issues"];
        assert_eq!(issues[0]["line"], 5);
        assert_eq!(issues[0]["column"], 15);
        assert_eq!(issues[1]["line"], Value::Null);
        assert_eq!(issues[1]["column"], Value::Null);
        assert!(issues[0].get("location").is_none(), "{issues}");
    }

    // A validation issue's category reaches an assistant as a label, apart from
    // the words the terminal shows.
    #[test]
    fn a_category_is_a_snake_case_label() {
        use selfie::sync_service::PushIssueCategory;

        // The label set is the MCP contract, so each label is pinned.
        let validation = [
            (ValidationErrorCategory::RequiredField, "required_field"),
            (ValidationErrorCategory::InvalidValue, "invalid_value"),
            (ValidationErrorCategory::Environment, "environment"),
            (ValidationErrorCategory::CommandSyntax, "command_syntax"),
            (ValidationErrorCategory::UrlFormat, "url_format"),
            (ValidationErrorCategory::PathFormat, "path_format"),
            (ValidationErrorCategory::Dependency, "dependency"),
            (ValidationErrorCategory::Advisory, "advisory"),
        ];
        for (category, label) in validation {
            assert_eq!(validation_category_label(category), label, "{category:?}");
            assert_eq!(
                push_category_label(PushIssueCategory::Validation(category)),
                label
            );
        }
        let push = [
            (PushIssueCategory::NameCollision, "name_collision"),
            (PushIssueCategory::FileError, "file_error"),
            (PushIssueCategory::ParseError, "parse_error"),
            (PushIssueCategory::DeployRefusal, "deploy_refusal"),
        ];
        for (category, label) in push {
            assert_eq!(push_category_label(category), label, "{category:?}");
        }
    }

    // A refused push names each file and each issue as fields.
    #[test]
    fn a_push_failure_names_its_file_and_issues() {
        use selfie::sync_service::{
            PackageValidationFailure, PackageValidationIssue, PushIssueCategory,
        };

        let failures = vec![PackageValidationFailure {
            path: "packages/bat.yml".into(),
            issues: vec![PackageValidationIssue {
                level: selfie::validation::ValidationLevel::Error,
                category: PushIssueCategory::ParseError,
                field: "-".to_string(),
                message: "unclosed bracket".into(),
                location: selfie::yaml::SourceLocation::new(2, 1),
                suggestion: None,
            }],
        }];

        let json = push_failures_json(&failures);

        assert_eq!(
            json,
            vec![serde_json::json!({
                "path": "packages/bat.yml",
                "issues": [{
                    "level": "error",
                    "category": "parse_error",
                    "field": "-",
                    "message": "unclosed bracket",
                    "suggestion": null,
                    "line": 2,
                    "column": 1,
                }],
            })]
        );
    }

    // Each spec's row carries its own verdict, so a run over several keeps a
    // per-spec answer beside the run's aggregate.
    #[tokio::test]
    async fn a_validation_row_carries_its_own_outcome() {
        let row = |name: &str, outcome| PackageEvent::ValidationResultCompleted {
            operation_info: test_op_info(),
            validation_result: selfie::package::event::ValidationResultData {
                package_name: name.to_string(),
                path: format!("/p/{name}.yml").into(),
                spec_use: selfie::package::event::SpecUse::Used,
                environment: "test".to_string(),
                outcome,
                issues: Vec::new(),
            },
        };
        let events = vec![
            row("a", Outcome::Clean),
            row("b", Outcome::Found),
            row("c", Outcome::Failed),
        ];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let rows = result.data["data"].as_array().expect("data is an array");
        let outcomes: Vec<&Value> = rows.iter().map(|r| &r["outcome"]).collect();
        assert_eq!(outcomes, ["clean", "found", "failed"]);
        assert!(rows.iter().all(|r| r.get("status").is_none()), "{rows:?}");
    }

    // An install its own check could not confirm is a finding, naming the
    // package and why.
    #[tokio::test]
    async fn an_unconfirmed_install_is_found_naming_the_package() {
        use selfie::commands::runner::TimedOut;
        use selfie::package::event::{
            CheckFailure, EnvironmentStatus, OperationSuccess, StepCount, UnknownStatus,
        };

        let gap = EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(CheckFailure::TimedOut(
            TimedOut::new(
                "check-dep",
                std::time::Duration::from_secs(1),
                selfie::commands::runner::TimeLimit::Total,
            ),
        )))
        .gap("dep")
        .expect("a check that timed out is a gap");
        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(OperationSuccess::PackageInstalled {
                package_name: "pkg".to_string(),
                environment: "test".to_string(),
                was_already_installed: false,
                executable_path: None,
                gaps: vec![gap],
                steps_completed: StepCount::new(1, 1),
            }),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(result.success);
        assert_eq!(result.data["result"]["status"], "found");
        assert_eq!(result.data["result"]["unanswered"][0]["package"], "dep");
        assert_eq!(result.data["result"]["unanswered"][0]["kind"], "timed_out");
    }

    // An install its own check says did not take is a failure with a label,
    // the package, the package that needs it, and the install's bounded pipes.
    #[test]
    fn an_install_its_check_says_did_not_take_carries_its_kind() {
        let payload = failure_json(
            &OperationFailure::NotInstalledAfterInstall {
                package_name: "dep".to_string(),
                check_command: "check-dep".to_string(),
                exit_code: Some(1),
                required_by: Some("pkg".to_string()),
                stdout: selfie::commands::BoundedText::bound(b"not on PATH"),
                stderr: selfie::commands::BoundedText::bound(b"warning: shim"),
            },
            None,
        );

        assert_eq!(payload["status"], "failure");
        assert_eq!(payload["kind"], "not_installed_after_install");
        assert_eq!(payload["package"], "dep");
        assert_eq!(payload["required_by"], "pkg");
        assert_eq!(payload["stdout"], "not on PATH");
        assert_eq!(payload["stderr"], "warning: shim");
    }

    // A rejected push names its kind and step, so an assistant can offer a pull
    // without matching the sentence in `error`.
    #[test]
    fn a_rejected_push_carries_its_kind_and_step() {
        use selfie::git::GitSyncError;
        use selfie::sync_service::port::{GitFailure, GitStep};

        let payload = failure_json(
            &OperationFailure::Git(GitFailure::at(GitStep::Push, GitSyncError::PushRejected)),
            None,
        );

        assert_eq!(payload["status"], "failure");
        assert_eq!(payload["kind"], "push_rejected");
        assert_eq!(payload["step"], "push");
        assert!(
            payload["error"]
                .as_str()
                .is_some_and(|error| error.starts_with("Push failed: ")),
            "{payload}"
        );
    }

    // A pull's refusal names its kind and the step that found it, and its
    // sentence is the refusal alone, not a step that failed.
    #[test]
    fn a_pull_refusal_carries_its_kind_and_step() {
        use selfie::git::GitSyncError;
        use selfie::sync_service::port::{GitFailure, GitStep};

        for (step, error, labels, sentence) in [
            (
                GitStep::CheckStatus,
                GitSyncError::StagedChanges,
                ("staged_changes", "check_status"),
                "Staged changes detected. Commit or unstage them before pulling.",
            ),
            (
                GitStep::FastForward,
                GitSyncError::Diverged,
                ("diverged", "fast_forward"),
                "Remote has diverged. Resolve manually with git.",
            ),
        ] {
            let payload = failure_json(&OperationFailure::Git(GitFailure::at(step, error)), None);

            assert_eq!(payload["status"], "failure");
            assert_eq!(
                (&payload["kind"], &payload["step"]),
                (&labels.0.into(), &labels.1.into())
            );
            assert_eq!(payload["error"], sentence);
        }
    }

    // A spec that changed after selfie read it names its kind, so an assistant
    // can tell a conflict a rerun settles from any other repository failure.
    #[test]
    fn a_spec_changed_since_load_carries_its_kind() {
        use selfie::package::port::{PackageRepoError, RefusedChange};

        let payload = failure_json(
            &OperationFailure::from(PackageRepoError::ChangedSinceLoad {
                path: "/p/a.yml".into(),
                refused: RefusedChange::Write,
            }),
            None,
        );

        assert_eq!(payload["status"], "failure");
        assert_eq!(payload["kind"], "changed_since_load");
        assert!(payload.get("step").is_none(), "{payload}");
    }

    // A refused spec create says why as a label.
    #[test]
    fn an_uncreatable_spec_carries_its_kind() {
        use selfie::package::event::Uncreatable;

        let payload = failure_json(
            &OperationFailure::Uncreatable {
                package_name: "../x".to_string(),
                reason: Uncreatable::InvalidName,
            },
            None,
        );

        assert_eq!(payload["kind"], "invalid_name");
    }

    // A spec saved under a name another file claims says which file selfie wrote,
    // once, and lists every claimant, for a create and for a track.
    #[test]
    fn a_saved_spec_that_shares_its_name_carries_its_path_and_every_claimant() {
        let tracked = selfie::dotfile_service::track::UnrecordedTrack {
            name: "x".to_string(),
            copy: "/d/x/rc".into(),
        };
        for track in [None, Some(tracked)] {
            let left = track.as_ref().map(ToString::to_string);
            let payload = failure_json(
                &OperationFailure::NameShared {
                    shared: selfie::package::port::SharedName {
                        name: "x".to_string(),
                        written: "/d/x.yml".into(),
                        directory: "/d".into(),
                        conflicting_paths: vec!["/d/x.yaml".into(), "/d/x.yml".into()],
                    },
                    track,
                },
                None,
            );

            assert_eq!(payload["status"], "failure");
            assert_eq!(payload["kind"], "name_shared");
            assert_eq!(payload["spec_path"], "/d/x.yml");
            assert_eq!(
                payload["conflicting_paths"],
                serde_json::json!(["/d/x.yaml", "/d/x.yml"])
            );
            let error = payload["error"].as_str().unwrap();
            assert!(
                error.starts_with("The spec was saved at /d/x.yml, "),
                "{error}"
            );
            assert_eq!(error.matches("/d/x.yml").count(), 1, "{error}");
            let unrecorded = "The deployment was not recorded. Once one file claims the \
                              name, record the deployment with: selfie dotfiles deploy x";
            assert_eq!(error.contains(unrecorded), left.is_some(), "{error}");
            assert!(error.ends_with(&left.unwrap_or_default()), "{error}");
        }
    }

    fn asked_for_input() -> OperationFailure {
        OperationFailure::from(selfie::commands::CommandError::InputRequired {
            command: "sudo -v".to_string(),
            working_directory: std::path::PathBuf::from("/p"),
            prompt: selfie::commands::BoundedText::bound(b"Password:"),
        })
    }

    fn operation(operation_type: OperationType, package: &str) -> OperationInfo {
        OperationInfo {
            operation_type,
            package_name: package.to_string(),
            ..test_op_info()
        }
    }

    // A command that wants a password cannot be answered by the server, so the
    // payload names the command the user runs where they can type it.
    #[test]
    fn an_install_that_asked_for_input_names_the_command_to_run_in_a_terminal() {
        let install = operation(OperationType::PackageInstall, "noteplan");

        let payload = failure_json(&asked_for_input(), Some(&install));

        assert_eq!(payload["kind"], "input_required");
        assert_eq!(
            payload["run_in_terminal"],
            "selfie package install noteplan"
        );
        assert!(payload["error"].as_str().unwrap().contains("Password:"));
    }

    // The command asks for what the install was asked for, so it does not install a
    // recommend the caller asked to skip. One for every package names none.
    #[test]
    fn the_command_to_run_repeats_what_the_install_was_asked_for() {
        use selfie::package::event::InstallAsked;

        for (package, skip_recommends, deploy_dotfiles, words) in [
            ("app", true, false, "--no-recommends app"),
            ("app", false, true, "--deploy-dotfiles app"),
            (
                "-app",
                true,
                true,
                "--no-recommends --deploy-dotfiles -- -app",
            ),
            ("", false, true, "--deploy-dotfiles --all"),
            ("", false, false, "--all"),
        ] {
            let mut install = operation(OperationType::PackageInstall, package);
            install.context.install = InstallAsked {
                skip_recommends,
                deploy_dotfiles,
            };

            let payload = failure_json(&asked_for_input(), Some(&install));

            assert_eq!(
                payload["run_in_terminal"],
                format!("selfie package install {words}")
            );
        }
    }

    // The command repeats the operation that asked, so a check that asked is not
    // sent to an install, which changes the machine.
    #[test]
    fn a_check_that_asked_for_input_names_a_check_and_not_an_install() {
        let check = operation(OperationType::PackageCheck, "noteplan");

        let payload = failure_json(&asked_for_input(), Some(&check));

        assert_eq!(payload["run_in_terminal"], "selfie package check noteplan");
    }

    // An operation with no command of its own for one package, and a failure
    // that came with no operation, name no command.
    #[test]
    fn an_operation_without_a_command_of_its_own_names_none() {
        let installed_by_all = operation(OperationType::PackageInstalledBy, "");

        for operation in [Some(&installed_by_all), None] {
            let payload = failure_json(&asked_for_input(), operation);

            assert_eq!(payload["kind"], "input_required");
            assert!(payload.get("run_in_terminal").is_none());
        }
    }

    // A package named like an option is passed after `--`, so the command runs
    // as shown.
    #[test]
    fn the_command_to_run_quotes_a_package_named_like_an_option() {
        let install = operation(OperationType::PackageInstall, "-odd name");

        let payload = failure_json(&asked_for_input(), Some(&install));

        assert_eq!(
            payload["run_in_terminal"],
            "selfie package install -- '-odd name'"
        );
    }

    // An orphan is a row of its own and a count in the result, and leaves the
    // result a success.
    #[tokio::test]
    async fn an_orphan_is_a_row_and_a_count_and_stays_a_success() {
        use selfie::package::event::{OperationSuccess, StepCount};

        let events = vec![
            PackageEvent::DotfileOrphaned {
                operation_info: test_op_info(),
                source: package_file("git/config"),
                target: "/home/u/.gitconfig".to_string(),
                package: Some("git".to_string()),
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Success(OperationSuccess::DotfilesDeployed {
                    deployed_count: 0,
                    up_to_date_count: 1,
                    dry_run: None,
                    conflict_count: 0,
                    refused_count: 0,
                    failed_count: 0,
                    orphan_count: 1,
                    environment: "test".to_string(),
                    steps_completed: StepCount::new(1, 1),
                }),
            },
        ];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(result.success);
        assert_eq!(result.data["result"]["status"], "success");
        assert_eq!(result.data["result"]["orphan_count"], 1);
        let row = &result.data["data"][0];
        assert_eq!(row["type"], "dotfile_orphaned");
        assert_eq!(row["source"], "/home/u/packages/git/config");
        assert_eq!(row["relative_path"], "git/config");
        assert_eq!(row["target"], "/home/u/.gitconfig");
        assert_eq!(row["package"], "git");
    }

    // A listing names, as fields, each package selfie could not answer for and
    // each it failed for, and a failure among them fails the call.
    #[tokio::test]
    async fn a_list_with_gaps_carries_unanswered_and_errors() {
        use selfie::package::event::{
            CheckFailure, CheckFault, EnvironmentStatus, OperationSuccess, StepCount, UnknownStatus,
        };

        let failed = |failure| EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(failure));
        let gaps = vec![
            failed(CheckFailure::CouldNotStart {
                message: test_common::message("no shell"),
            })
            .gap("slow")
            .expect("a check that could not start is a gap"),
            failed(CheckFailure::Internal(CheckFault::TaskPanicked))
                .gap("crashed")
                .expect("an internal failure is a gap"),
        ];
        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(OperationSuccess::PackageListGenerated {
                scope: selfie::package::ListScope::CurrentEnvironment,
                counts: selfie::package::event::ListCounts {
                    listed: 2,
                    ..Default::default()
                },
                invalid_count: 0,
                refused_specs: 0,
                gaps,
                environment: "test".to_string(),
                steps_completed: StepCount::new(1, 1),
            }),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(!result.success);
        assert_eq!(result.data["result"]["outcome"], "failed");
        let unanswered = &result.data["result"]["unanswered"];
        assert_eq!(unanswered[0]["package"], "slow");
        assert_eq!(unanswered[0]["kind"], "could_not_start");
        assert_eq!(unanswered.as_array().map(Vec::len), Some(1));
        let errors = &result.data["result"]["errors"];
        assert_eq!(errors[0]["package"], "crashed");
        assert_eq!(errors[0]["kind"], "internal");
        assert_eq!(errors.as_array().map(Vec::len), Some(1));
    }

    // A status with a gap is a finding, naming the package in `unanswered`.
    #[tokio::test]
    async fn a_status_with_a_gap_carries_unanswered() {
        use selfie::package::event::{
            EnvironmentStatus, OperationSuccess, RefusalKind, StepCount, UnknownStatus,
        };

        let gap = EnvironmentStatus::Unknown(UnknownStatus::Refused {
            kind: RefusalKind::UnknownTopLevelKeys,
            reason: test_common::message("an unknown key"),
        })
        .gap("dep")
        .expect("a refused spec is a gap");
        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(OperationSuccess::PackageStatusChecked {
                package_name: "pkg".to_string(),
                environment: "test".to_string(),
                gaps: vec![gap],
                steps_completed: StepCount::new(1, 1),
            }),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(result.success);
        assert_eq!(result.data["result"]["status"], "found");
        assert_eq!(result.data["result"]["unanswered"][0]["package"], "dep");
        assert_eq!(result.data["result"]["unanswered"][0]["kind"], "refused");
        assert_eq!(result.data["result"]["errors"], serde_json::json!([]));
    }

    // Control: a deploy with nothing refused is still a success result.
    #[tokio::test]
    async fn a_deploy_that_refused_nothing_is_a_success_result() {
        use selfie::package::event::{OperationSuccess, StepCount};

        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(OperationSuccess::DotfilesDeployed {
                deployed_count: 1,
                up_to_date_count: 0,
                dry_run: None,
                conflict_count: 0,
                refused_count: 0,
                failed_count: 0,
                orphan_count: 0,
                environment: "test".to_string(),
                steps_completed: StepCount::new(1, 1),
            }),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(result.success);
        assert_eq!(result.data["result"]["status"], "success");
    }

    // A commit's row lists every file in it, each with what the commit does to it.
    #[tokio::test]
    async fn sync_commit_created_lists_its_files_with_their_changes() {
        use selfie::git::{ChangeType, PathChange};
        let events = vec![
            PackageEvent::SyncCommitCreated {
                operation_info: test_op_info(),
                package_name: "bat".to_string(),
                message: "abc1234 chore(bat): update spec and dotfiles".to_string(),
                files: vec![
                    PathChange::new("bat.yml", ChangeType::Modified, false),
                    PathChange::new("bat/new", ChangeType::Added, false),
                    PathChange::new("bat/old", ChangeType::Deleted, true),
                ],
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Success(test_common::plain_success()),
            },
        ];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert_eq!(
            result.data["data"][0],
            serde_json::json!({
                "type": "sync_commit_created",
                "package": "bat",
                "message": "abc1234 chore(bat): update spec and dotfiles",
                "files": [
                    { "path": "bat.yml", "change": "modified" },
                    { "path": "bat/new", "change": "added" },
                    { "path": "bat/old", "change": "deleted" },
                ],
            })
        );
    }

    // The repository row counts changed paths by kind, and the staged ones
    // apart from them.
    #[tokio::test]
    async fn sync_repo_status_carries_the_counts_by_kind() {
        use selfie::sync_service::{PrivateFile, UnreadSpecs};

        let events = vec![
            PackageEvent::SyncRepoStatus {
                operation_info: test_op_info(),
                repo_root: std::path::PathBuf::from("/repo"),
                branch: Some("main".to_string()),
                added_count: 1,
                modified_count: 2,
                deleted_count: 3,
                staged_count: 4,
                upstream: Upstream::Tracked {
                    ahead: 5,
                    behind: 6,
                },
                push: selfie::git::PushDestination {
                    remote: Some("origin".to_string()),
                    target: PushTarget::Upstream,
                    ignores_refspecs: true,
                    unborn: false,
                },
                pulls_from: None,
                private_files: [
                    ("bat/netrc", PrivateBecause::OwnerOnlyMode),
                    ("bat/key", PrivateBecause::OwnerOnlyOnDisk),
                    (
                        "bat/token",
                        PrivateBecause::Refused(selfie::parts::Message::of(
                            &selfie::fs::InvalidMode::Number,
                        )),
                    ),
                ]
                .map(|(path, because)| PrivateFile {
                    path: path.into(),
                    because,
                })
                .into(),
                unread_specs: UnreadSpecs::of(vec!["fd.yml".into()]),
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Success(test_common::plain_success()),
            },
        ];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let row = &result.data["data"][0];
        assert_eq!(row["type"], "sync_repo_status");
        let why = "'mode' is a number without quotes, which YAML does not read as octal digits";
        assert_eq!(
            (
                &row["added_count"],
                &row["modified_count"],
                &row["deleted_count"],
                &row["staged_count"],
            ),
            (&1.into(), &2.into(), &3.into(), &4.into())
        );
        assert_eq!(
            row["private_files"],
            serde_json::json!([
                { "path": "bat/netrc", "reason": "private_entry", "refusal": null },
                { "path": "bat/key", "reason": "owner_only_file", "refusal": null },
                { "path": "bat/token", "reason": "refused_entry", "refusal": why },
            ]),
            "{row}"
        );
        assert_eq!(
            row["unread_specs"],
            serde_json::json!({
                "paths": ["fd.yml"],
                "message": "Could not read all of the spec 'fd.yml', so selfie cannot tell whether the \
                            changed files below its directory are private.",
            }),
            "{row}"
        );
        assert_eq!(
            (&row["upstream"], &row["ahead"], &row["behind"]),
            (&"tracked".into(), &5.into(), &6.into())
        );
        assert!(row.get("untracked_count").is_none(), "{row}");
        let refspecs = row["push_refspecs_message"].as_str().unwrap();
        assert!(refspecs.contains("remote.<name>.push"), "{row}");
    }

    // An assistant reading `sync_drift_summary` needs the count of relayed
    // warnings as a field, not only as the rows above it.
    #[tokio::test]
    async fn sync_drift_summary_carries_the_warned_count() {
        let events = vec![
            PackageEvent::SyncDriftSummary {
                operation_info: test_op_info(),
                new_targets: vec![],
                drifted_targets: vec![],
                matches_not_recorded_count: 0,
                total_deployed: 3,
                refused_count: 0,
                warned: 1,
                unverified_count: 0,
                orphan_count: 0,
                unjudged_count: 0,
                drift_outcome: Outcome::Clean,
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Success(test_common::plain_success()),
            },
        ];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert_eq!(result.data["data"][0]["warned"], 1);
    }

    // A drift check whose entries are only unverified succeeds, and says how many
    // in a field of its own.
    #[tokio::test]
    async fn a_drift_result_carries_the_unverified_count_and_stays_a_success() {
        use selfie::package::event::{OperationSuccess, StepCount};

        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                new_count: 0,
                matches_not_recorded_count: 0,
                drift_count: 0,
                total_count: 1,
                refused_count: 0,
                unverified_count: 2,
                orphan_count: 0,
                unjudged_count: 0,
                environment: "test".to_string(),
                steps_completed: StepCount::new(1, 1),
            }),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(result.success, "an unverified entry is not a failure");
        assert_eq!(result.data["result"]["status"], "success");
        assert_eq!(result.data["result"]["unverified_count"], 2);
    }

    #[tokio::test]
    async fn sync_drift_summary_carries_the_unverified_count() {
        let events = vec![
            PackageEvent::SyncDriftSummary {
                operation_info: test_op_info(),
                new_targets: vec![],
                drifted_targets: vec![],
                matches_not_recorded_count: 0,
                total_deployed: 1,
                refused_count: 0,
                warned: 0,
                unverified_count: 2,
                orphan_count: 1,
                unjudged_count: 0,
                drift_outcome: Outcome::Found,
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Success(test_common::plain_success()),
            },
        ];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert_eq!(result.data["data"][0]["unverified_count"], 2);
        assert_eq!(result.data["data"][0]["orphan_count"], 1);
        assert_eq!(result.data["data"][0]["drift_outcome"], "found");
    }

    // New entries are listed and counted in fields of their own, and
    // `drifted_targets` holds only what drifted.
    #[tokio::test]
    async fn sync_drift_summary_counts_new_entries_apart_from_drifted_ones() {
        let events = vec![PackageEvent::SyncDriftSummary {
            operation_info: test_op_info(),
            new_targets: vec!["/home/u/.a".to_string(), "/home/u/.b".to_string()],
            drifted_targets: vec![selfie::package::event::DriftedTarget {
                target: "/home/u/.c".to_string(),
                drift_type: Some(DriftType::RepoChanged),
                mode: None,
            }],
            matches_not_recorded_count: 1,
            total_deployed: 5,
            refused_count: 0,
            warned: 0,
            unverified_count: 0,
            orphan_count: 0,
            unjudged_count: 0,
            drift_outcome: Outcome::Found,
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let row = &result.data["data"][0];
        assert_eq!(row["new_count"], 2);
        assert_eq!(
            row["new_targets"],
            serde_json::json!(["/home/u/.a", "/home/u/.b"])
        );
        assert_eq!(row["drifted_targets"], serde_json::json!(["/home/u/.c"]));
        assert_eq!(row["matches_not_recorded_count"], 1);
        assert_eq!(row["total_deployed"], 5);
    }

    // A drift check that found drift answered the question, so the call succeeds
    // and `status` names the finding.
    #[tokio::test]
    async fn a_drift_finding_is_a_successful_call_with_a_found_status() {
        use selfie::package::event::{OperationSuccess, StepCount};

        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                new_count: 0,
                matches_not_recorded_count: 0,
                drift_count: 1,
                total_count: 1,
                refused_count: 0,
                unverified_count: 0,
                orphan_count: 0,
                unjudged_count: 0,
                environment: "test".to_string(),
                steps_completed: StepCount::new(1, 1),
            }),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(result.success);
        assert_eq!(result.data["result"]["status"], "found");
        assert_eq!(result.data["result"]["outcome"], "found");
    }

    // An installed-by check whose command failed, and one that could not run, are each a
    // success value that cannot answer the question and refused nothing: an
    // error result, with a status of its own.
    #[tokio::test]
    async fn an_installed_by_check_that_could_not_run_is_an_error_result_with_a_failed_status() {
        use selfie::package::event::{CheckFailure, InstalledByError, OperationSuccess, StepCount};

        for installed_by_result in [
            InstalledByResult::Error(InstalledByError::CommandFailed {
                exit_code: Some(1),
                stderr: selfie::commands::BoundedText::bound(b""),
            }),
            InstalledByResult::CouldNotRun(CheckFailure::CouldNotStart {
                message: test_common::message("spawn failed"),
            }),
        ] {
            let events = vec![PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Success(OperationSuccess::PackageInstalledByChecked {
                    package_name: "p".to_string(),
                    environment: "test".to_string(),
                    installed_by_result,
                    steps_completed: StepCount::new(1, 1),
                }),
            }];

            let result = collect_events(Box::pin(stream::iter(events))).await;

            assert!(!result.success);
            assert_eq!(result.data["result"]["status"], "failed");
            assert_eq!(result.data["result"]["outcome"], "failed");
        }
    }

    // An installed-by check that gave no answer keeps its published status and says why
    // with the fields a check row carries.
    #[tokio::test]
    async fn an_installed_by_check_that_gave_no_answer_says_why_as_a_check_does() {
        use selfie::commands::runner::{CommandError, UnusableDirectory};
        use selfie::package::event::{CheckFailure, InstalledByResultData};

        let failure = CheckFailure::from(&CommandError::WorkingDirectoryUnusable(
            UnusableDirectory::new(
                "installed-by-p",
                "/gone",
                std::sync::Arc::new(std::io::Error::other("missing")),
            ),
        ));
        let events = vec![PackageEvent::InstalledByResultCompleted {
            operation_info: test_op_info(),
            installed_by_result: InstalledByResultData {
                package_name: "p".to_string(),
                environment: "test".to_string(),
                installed_by_command: Some("installed-by-p".to_string()),
                result: InstalledByResult::CouldNotRun(failure.clone()),
            },
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let row = &result.data["data"][0];
        assert_eq!(row["status"], "with errors", "{row}");
        assert_eq!(row["kind"], "working_directory_unusable", "{row}");
        assert_eq!(row["reason"], failure.to_string(), "{row}");
        assert_eq!(row["working_directory"], "/gone", "{row}");
        assert_eq!(row["details"]["error"], failure.to_string(), "{row}");
    }

    // A check that ran and found the package missing answered the question, so
    // the call succeeds and `status` names the finding.
    #[tokio::test]
    async fn a_package_that_is_not_installed_is_a_found_check() {
        use selfie::package::event::{CheckVerdict, OperationSuccess, StepCount};

        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(OperationSuccess::package_checked(
                "p".to_string(),
                "test".to_string(),
                CheckVerdict::NotInstalled {
                    command: "false".to_string(),
                    exit_code: Some(1),
                    stderr: selfie::commands::BoundedText::bound(b""),
                },
                StepCount::new(1, 1),
            )),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(result.success);
        assert_eq!(result.data["result"]["status"], "found");
        assert_eq!(result.data["result"]["outcome"], "found");
    }

    // A drift check whose only finding is a record it could not judge for orphans
    // names that count, since drift and orphan counts are both zero.
    #[tokio::test]
    async fn a_drift_result_carries_the_unjudged_count() {
        use selfie::package::event::{OperationSuccess, StepCount};

        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                new_count: 0,
                matches_not_recorded_count: 0,
                drift_count: 0,
                total_count: 1,
                refused_count: 0,
                unverified_count: 0,
                orphan_count: 0,
                unjudged_count: 2,
                environment: "test".to_string(),
                steps_completed: StepCount::new(1, 1),
            }),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert_eq!(result.data["result"]["status"], "found");
        assert_eq!(result.data["result"]["unjudged_count"], 2);
    }

    // A canceled operation says so instead of reporting a missing completion.
    #[tokio::test]
    async fn a_canceled_operation_is_reported_as_canceled() {
        let events = vec![PackageEvent::Canceled {
            operation_info: test_op_info(),
            reason: selfie::package::event::Cancellation::Deploy,
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(!result.success);
        assert_eq!(result.data["result"]["status"], "canceled");
        assert_eq!(result.data["result"]["reason"], "Deploy canceled");
        assert_eq!(result.data["result"]["outcome"], "canceled");
    }

    // The reason is a field, so telling a typo from a spec that failed to load
    // does not require reading `error`.
    #[tokio::test]
    async fn a_named_package_that_could_not_be_found_carries_its_reason() {
        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Failure(OperationFailure::NoSuchPackage {
                name: "bat".to_string(),
                reason: NoSuchPackageReason::NotLoaded,
                declared_by: Vec::new(),
            }),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert!(!result.success);
        assert_eq!(result.data["result"]["status"], "failure");
        assert_eq!(result.data["result"]["reason"], "not_loaded");
    }

    #[tokio::test]
    async fn an_ambiguous_package_name_carries_its_reason() {
        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Failure(OperationFailure::NoSuchPackage {
                name: "bat".to_string(),
                reason: NoSuchPackageReason::Ambiguous {
                    conflicting_paths: vec!["/p/bat.yaml".into(), "/p/bat.yml".into()],
                },
                declared_by: Vec::new(),
            }),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert_eq!(result.data["result"]["reason"], "ambiguous");
        assert_eq!(
            result.data["result"]["conflicting_paths"],
            serde_json::json!(["/p/bat.yaml", "/p/bat.yml"])
        );
        assert!(
            result.data["result"]["error"]
                .as_str()
                .is_some_and(|e| e.contains("bat.yaml, bat.yml")),
            "{}",
            result.data
        );
    }

    // A command's streamed output never becomes a row, on either pipe. The
    // warning in the same stream is the control that the collector ran.
    #[tokio::test]
    async fn command_output_never_reaches_the_json() {
        use selfie::package::event::{ConsoleOutput, StepId};
        const SECRET: &str = "s3cr3t-v4lue-DO-NOT-LEAK";

        let info = |output| PackageEvent::Info {
            operation_info: test_op_info(),
            step: StepId::from_raw(1),
            output,
        };
        let events = vec![
            info(ConsoleOutput::Stdout(format!("TOKEN={SECRET}"))),
            info(ConsoleOutput::Stderr(format!("TOKEN={SECRET}"))),
            PackageEvent::Warning {
                operation_info: test_op_info(),
                warning: "still here".into(),
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Success(test_common::plain_success()),
            },
        ];

        let result = collect_events(Box::pin(stream::iter(events))).await;
        let json = serde_json::to_string(&result.data).unwrap();

        test_common::assert_secret_free(&json, SECRET, "the MCP JSON payload");
        assert!(result.success);
        assert_eq!(rows_of_type(&result.data, &["output"]).len(), 0, "{json}");
        assert_eq!(warning_rows(&result.data).len(), 1, "{json}");
    }

    // A failed command forwards each of its pipes bounded, and nothing past the
    // bound. The secret sits in the middle of each pipe, where the bound elides;
    // the last line of each, which the bound always keeps, is the control.
    #[tokio::test]
    async fn a_failed_command_forwards_only_bounded_tails() {
        const SECRET: &str = "s3cr3t-v4lue-DO-NOT-LEAK";
        let pipe = |last| test_common::secret_between_filler(SECRET, last);
        let output = selfie::commands::StreamedOutput::from_output(test_common::command_output(
            1,
            pipe("stdout-last"),
            pipe("stderr-last"),
        ));

        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Failure(OperationFailure::command_failed(
                "install-with-token".to_string(),
                &output,
            )),
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;
        let json = serde_json::to_string(&result.data).unwrap();

        test_common::assert_secret_free(&json, SECRET, "the MCP JSON payload");
        assert!(!result.success);
        let payload = &result.data["result"];
        for (pipe, last) in [("stdout", "stdout-last"), ("stderr", "stderr-last")] {
            let tail = payload[pipe].as_str().unwrap_or_default();
            assert!(tail.trim_end().ends_with(last), "{pipe}: {tail}");
            assert!(
                tail.contains("bytes elided"),
                "{pipe} was not bounded: {tail}"
            );
        }
        assert!(
            json.contains("install-with-token"),
            "the failing command must still be named:\n{json}"
        );
    }

    // Each kind of command failure names its label and its own fields, so an
    // assistant branches on `kind` rather than on `error`.
    #[tokio::test]
    async fn a_command_failure_names_its_kind_and_fields() {
        use selfie::commands::runner::{TimeLimit, TimedOut, UnusableDirectory};

        let payload = |failure| failure_json(&OperationFailure::CommandError(failure), None);
        let executed = payload(CommandFailure::ExecutionFailed {
            command: "brew install x".to_string(),
            exit_code: Some(3),
            stdout: selfie::commands::BoundedText::bound(b"out"),
            stderr: selfie::commands::BoundedText::bound(b"err"),
        });
        let timed_out = payload(CommandFailure::TimedOut(TimedOut::new(
            "brew install x",
            std::time::Duration::from_secs(7),
            TimeLimit::Silence,
        )));
        let install_timed_out = payload(CommandFailure::InstallTimedOut {
            timed_out: TimedOut::new(
                "brew install x",
                std::time::Duration::from_secs(9),
                TimeLimit::Total,
            ),
            stdout: selfie::commands::BoundedText::bound(b"waiting"),
            stderr: selfie::commands::BoundedText::bound(b"locked"),
        });
        let unusable = payload(CommandFailure::WorkingDirectoryUnusable(
            UnusableDirectory::new(
                "brew install x",
                "/gone",
                std::sync::Arc::new(std::io::Error::other("missing")),
            ),
        ));

        let fields = |payload: &Value, keys: &[&str]| -> Vec<Value> {
            keys.iter().map(|key| payload[*key].clone()).collect()
        };
        assert_eq!(
            fields(
                &executed,
                &["kind", "command", "exit_code", "stdout", "stderr"]
            ),
            [
                Value::from("execution_failed"),
                Value::from("brew install x"),
                Value::from(3),
                Value::from("out"),
                Value::from("err"),
            ]
        );
        assert_eq!(
            fields(&timed_out, &["kind", "command", "timeout_seconds", "limit"]),
            [
                Value::from("timed_out"),
                Value::from("brew install x"),
                Value::from(7),
                Value::from("silence"),
            ]
        );
        // A check's timeout shares the label and carries no pipes, so their
        // absence never reads as an install that printed nothing.
        assert!(
            timed_out.get("stdout").is_none() && timed_out.get("stderr").is_none(),
            "{timed_out}"
        );
        assert_eq!(
            fields(
                &install_timed_out,
                &[
                    "kind",
                    "command",
                    "timeout_seconds",
                    "limit",
                    "stdout",
                    "stderr"
                ]
            ),
            [
                Value::from("timed_out"),
                Value::from("brew install x"),
                Value::from(9),
                Value::from("total"),
                Value::from("waiting"),
                Value::from("locked"),
            ]
        );
        assert_eq!(
            fields(&unusable, &["kind", "command", "working_directory"]),
            [
                Value::from("working_directory_unusable"),
                Value::from("brew install x"),
                Value::from("/gone"),
            ]
        );
        // Every failure also carries `status` and `error`.
        assert_eq!(executed["status"], "failure");
        assert!(executed["error"].is_string());
    }

    // A command field, and a directory field, carry no more of a long value than
    // the failure's own sentence does, for every kind of command failure.
    #[test]
    fn a_command_failures_command_is_bounded_as_its_sentence_bounds_it() {
        use selfie::commands::runner::{TimeLimit, TimedOut, UnusableDirectory};

        let long = format!("head-{}-tail", "z".repeat(5_000));
        let failures = [
            CommandFailure::ExecutionFailed {
                command: long.clone(),
                exit_code: Some(1),
                stdout: selfie::commands::BoundedText::bound(b""),
                stderr: selfie::commands::BoundedText::bound(b""),
            },
            CommandFailure::TimedOut(TimedOut::new(
                long.clone(),
                std::time::Duration::from_secs(1),
                TimeLimit::Total,
            )),
            CommandFailure::InstallTimedOut {
                timed_out: TimedOut::new(
                    long.clone(),
                    std::time::Duration::from_secs(1),
                    TimeLimit::Silence,
                ),
                stdout: selfie::commands::BoundedText::bound(b""),
                stderr: selfie::commands::BoundedText::bound(b""),
            },
            CommandFailure::WorkingDirectoryUnusable(UnusableDirectory::new(
                long.clone(),
                format!("/head-{}-tail", "d".repeat(5_000)),
                std::sync::Arc::new(std::io::Error::other("missing")),
            )),
        ];
        let mut directories = 0;
        for failure in failures {
            let kind = failure.kind();
            let payload = failure_json(&OperationFailure::CommandError(failure), None);
            let command = payload["command"].as_str().unwrap_or_default();
            assert!(command.len() < 2_100, "{kind}: {} bytes", command.len());
            // Control: both ends survive, and the sentence carries the same cut.
            assert!(
                command.starts_with("head-") && command.ends_with("-tail"),
                "{kind}"
            );
            assert!(
                payload["error"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(command),
                "{kind}: the command field and the sentence disagree"
            );
            if let Some(directory) = payload["working_directory"].as_str() {
                directories += 1;
                assert!(directory.len() < 2_100, "{} bytes", directory.len());
                assert!(directory.starts_with("/head-") && directory.ends_with("-tail"));
                assert!(
                    payload["error"]
                        .as_str()
                        .unwrap_or_default()
                        .contains(directory),
                    "the directory field and the sentence disagree"
                );
            }
        }
        // Control: the directory case really carried one.
        assert_eq!(directories, 1);
    }

    // A check row's directory is bounded as its reason bounds it, as a failed
    // command's is.
    #[tokio::test]
    async fn a_check_rows_working_directory_is_bounded() {
        use selfie::package::event::CheckFailure;

        let directory = format!("/head-{}-tail", "d".repeat(5_000));
        let events = vec![PackageEvent::CheckResultCompleted {
            operation_info: test_op_info(),
            check_result: CheckResultData {
                package_name: "p".to_string(),
                environment: "test".to_string(),
                check_command: Some("check-p".to_string()),
                result: CheckResult::CouldNotRun(CheckFailure::WorkingDirectoryUnusable(
                    selfie::commands::runner::UnusableDirectory::new(
                        "check-p",
                        directory.as_str(),
                        std::sync::Arc::new(std::io::Error::other("missing")),
                    ),
                )),
            },
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let row = &result.data["data"][0];
        let shown = row["working_directory"].as_str().unwrap_or_default();
        assert!(shown.len() < 2_100, "{} bytes", shown.len());
        // Control: both ends survive, and the reason carries the same cut.
        assert!(
            shown.starts_with("/head-") && shown.ends_with("-tail"),
            "{shown}"
        );
        assert!(
            row["reason"].as_str().unwrap_or_default().contains(shown),
            "the directory field and the reason disagree"
        );
    }

    // A recommend whose install command failed carries the same fields as a
    // failed install does.
    #[test]
    fn a_failed_recommend_carries_its_command_fields() {
        let output = selfie::commands::StreamedOutput::from_output(test_common::command_output(
            2,
            b"rec-out".to_vec(),
            b"rec-err".to_vec(),
        ));
        let rows = event_to_json(
            &PackageEvent::RecommendFailed {
                operation_info: test_op_info(),
                recommend_name: "b".to_string(),
                error: Box::new(OperationFailure::command_failed(
                    "install-b".to_string(),
                    &output,
                )),
            },
            None,
        );

        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = &rows[0];
        assert_eq!(row["type"], "recommend_failed");
        assert_eq!(row["kind"], "execution_failed");
        assert_eq!(row["exit_code"], 2);
        assert_eq!(row["stdout"], "rec-out");
        assert_eq!(row["stderr"], "rec-err");
    }

    // A recommend whose install asked for input says so as a top-level failure
    // does, with the command that installs the recommend, not its parent nor the
    // recommend's own recommends.
    #[test]
    fn a_recommend_that_asked_for_input_says_what_to_run() {
        use selfie::package::event::CheckFailure;

        let rows = event_to_json(
            &PackageEvent::RecommendFailed {
                operation_info: operation(OperationType::PackageInstall, "app"),
                recommend_name: "rec-b".to_string(),
                error: Box::new(OperationFailure::Check(CheckFailure::InputRequired {
                    message: test_common::message("m"),
                })),
            },
            None,
        );

        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = &rows[0];
        assert_eq!(row["type"], "recommend_failed");
        assert_eq!(row["recommend"], "rec-b");
        assert_eq!(row["kind"], "input_required");
        assert_eq!(
            row["run_in_terminal"],
            "selfie package install --no-recommends rec-b"
        );
        assert!(row.get("status").is_none(), "{row}");
    }

    // A status row whose check gave no answer carries the fields a check row
    // carries for the same failure.
    #[test]
    fn a_status_rows_check_failure_carries_the_check_rows_fields() {
        use selfie::package::event::{CheckFailure, UnknownStatus};

        let timed_out = status_fields(&EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(
            CheckFailure::TimedOut(selfie::commands::runner::TimedOut::new(
                "check-p",
                std::time::Duration::from_secs(4),
                selfie::commands::runner::TimeLimit::Total,
            )),
        )));
        let directory = format!("/head-{}-tail", "d".repeat(5_000));
        let unusable = status_fields(&EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(
            CheckFailure::WorkingDirectoryUnusable(
                selfie::commands::runner::UnusableDirectory::new(
                    "check-p",
                    directory.as_str(),
                    std::sync::Arc::new(std::io::Error::other("missing")),
                ),
            ),
        )));

        assert_eq!(timed_out["timeout_seconds"], 4);
        assert_eq!(timed_out["limit"], "total");
        assert_eq!(timed_out["working_directory"], Value::Null);
        // The directory is bounded as the reason bounds it, both ends kept.
        let shown = unusable["working_directory"].as_str().unwrap_or_default();
        assert!(shown.len() < 2_100, "{} bytes", shown.len());
        assert!(
            shown.starts_with("/head-") && shown.ends_with("-tail"),
            "{shown}"
        );
        assert!(
            unusable["reason"]
                .as_str()
                .unwrap_or_default()
                .contains(shown),
            "the directory field and the reason disagree"
        );
        assert_eq!(unusable["limit"], Value::Null);
    }

    // A recommend whose own dependency installed but failed its check names the
    // dependency as the package, and the recommend under its own key.
    #[test]
    fn a_failed_recommends_dependency_keeps_its_own_name() {
        let rows = event_to_json(
            &PackageEvent::RecommendFailed {
                operation_info: test_op_info(),
                recommend_name: "rec".to_string(),
                error: Box::new(OperationFailure::NotInstalledAfterInstall {
                    package_name: "dep".to_string(),
                    check_command: "check-dep".to_string(),
                    exit_code: Some(1),
                    required_by: Some("rec".to_string()),
                    stdout: selfie::commands::BoundedText::bound(b""),
                    stderr: selfie::commands::BoundedText::bound(b""),
                }),
            },
            None,
        );

        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = &rows[0];
        assert_eq!(row["kind"], "not_installed_after_install");
        assert_eq!(row["package"], "dep", "{row}");
        assert_eq!(row["required_by"], "rec", "{row}");
        assert_eq!(row["recommend"], "rec", "{row}");
    }

    // A check that timed out says how long it had and which limit stopped it,
    // as a failed install's `timed_out` does; any other row carries null.
    #[tokio::test]
    async fn a_timed_out_check_row_names_its_limit() {
        use selfie::package::event::CheckFailure;

        let row = |result| PackageEvent::CheckResultCompleted {
            operation_info: test_op_info(),
            check_result: CheckResultData {
                package_name: "p".to_string(),
                environment: "test".to_string(),
                check_command: Some("check-p".to_string()),
                result,
            },
        };
        let events = vec![
            row(CheckResult::CouldNotRun(CheckFailure::TimedOut(
                selfie::commands::runner::TimedOut::new(
                    "check-p",
                    std::time::Duration::from_secs(4),
                    selfie::commands::runner::TimeLimit::Total,
                ),
            ))),
            row(CheckResult::CouldNotRun(CheckFailure::CouldNotStart {
                message: test_common::message("m"),
            })),
        ];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let rows = result.data["data"].as_array().expect("data is an array");
        let fields: Vec<(&Value, &Value)> = rows
            .iter()
            .map(|r| (&r["timeout_seconds"], &r["limit"]))
            .collect();
        assert_eq!(
            fields,
            [
                (&Value::from(4), &Value::from("total")),
                (&Value::Null, &Value::Null),
            ]
        );
    }

    // A check that gave no answer keeps its published `status` and says why in
    // `kind`; one that answered has no kind.
    #[tokio::test]
    async fn a_check_that_gave_no_answer_says_why_in_kind() {
        use selfie::package::event::CheckFailure;

        let row = |result| PackageEvent::CheckResultCompleted {
            operation_info: test_op_info(),
            check_result: CheckResultData {
                package_name: "p".to_string(),
                environment: "test".to_string(),
                check_command: Some("check-p".to_string()),
                result,
            },
        };
        let events = vec![
            row(CheckResult::CouldNotRun(CheckFailure::CouldNotStart {
                message: test_common::message("m"),
            })),
            row(CheckResult::CouldNotRun(CheckFailure::TimedOut(
                selfie::commands::runner::TimedOut::new(
                    "check-p",
                    std::time::Duration::from_secs(1),
                    selfie::commands::runner::TimeLimit::Total,
                ),
            ))),
            row(CheckResult::Success {
                stdout: selfie::commands::BoundedText::bound(b""),
                stderr: selfie::commands::BoundedText::bound(b""),
            }),
        ];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let rows = result.data["data"].as_array().expect("data is an array");
        let fields: Vec<(&Value, &Value)> =
            rows.iter().map(|r| (&r["status"], &r["kind"])).collect();
        assert_eq!(
            fields,
            [
                (&Value::from("error"), &Value::from("could_not_start")),
                (&Value::from("timed out"), &Value::from("timed_out")),
                (&Value::from("installed"), &Value::Null),
            ]
        );
    }

    // An item event for `item`, as a package list sends one when its check
    // finishes.
    fn item_completed(item: &selfie::package::event::PackageListItem) -> PackageEvent {
        PackageEvent::PackageListItemCompleted {
            operation_info: test_op_info(),
            package_item: item.clone(),
        }
    }

    // The listing event a package list ends with. It holds `items` in the order
    // they are passed, which stands for the library's name order.
    fn listed(items: Vec<selfie::package::event::PackageListItem>) -> PackageEvent {
        PackageEvent::PackageListLoaded {
            operation_info: test_op_info(),
            package_list: selfie::package::event::PackageListData {
                scope: selfie::package::ListScope::CurrentEnvironment,
                counts: selfie::package::event::ListCounts::of(&items),
                valid_packages: items,
                invalid_packages: vec![],
                refused: vec![],
                current_environment: "test".to_string(),
                package_directory: "/packages".to_string(),
                environment_stats: std::collections::HashMap::new(),
            },
        }
    }

    // The events a package list sends for `items`: each item as its check
    // finishes, then the listing.
    fn listing(items: Vec<selfie::package::event::PackageListItem>) -> Vec<PackageEvent> {
        let mut events: Vec<PackageEvent> = items.iter().map(item_completed).collect();
        events.push(listed(items));
        events
    }

    // Returns the `package_list_item` rows of a collected result.
    fn list_rows(result: &EventCollectorResult) -> Vec<&Value> {
        rows_of_type(&result.data, &["package_list_item"])
    }

    // Checks finish in any order, and the rows come in the listing's order
    // whatever order they finished in, each once, before the summary.
    #[tokio::test]
    async fn package_list_rows_follow_the_listing_order() {
        use selfie::package::event::PackageListItem;

        let item = |name: &str| PackageListItem {
            installed_by: selfie::package::installer::InstalledBy::NothingFound,
            check_command: None,
            name: name.to_string(),
            environments: vec!["test".to_string()],
            status: EnvironmentStatus::Installed,
        };
        let (alpha, mid, zeta) = (item("alpha"), item("mid"), item("zeta"));
        let events = vec![
            item_completed(&zeta),
            item_completed(&alpha),
            item_completed(&mid),
            listed(vec![alpha, mid, zeta]),
        ];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let names: Vec<&Value> = list_rows(&result).iter().map(|row| &row["name"]).collect();
        assert_eq!(names, ["alpha", "mid", "zeta"], "{}", result.data);
        let last = result.data["data"].as_array().and_then(|rows| rows.last());
        assert_eq!(
            last.map(|row| &row["type"]),
            Some(&Value::from("package_list_summary")),
            "{}",
            result.data
        );
    }

    // A listing canceled while its checks ran keeps its rows: the library sends
    // the listing before it reports the cancellation.
    #[tokio::test]
    async fn a_canceled_listing_keeps_its_rows() {
        use selfie::package::event::PackageListItem;

        let mut events = listing(vec![PackageListItem {
            installed_by: selfie::package::installer::InstalledBy::NothingFound,
            check_command: Some("sleep 5".to_string()),
            name: "slow".to_string(),
            environments: vec!["test".to_string()],
            status: EnvironmentStatus::Installed,
        }]);
        events.push(PackageEvent::Canceled {
            operation_info: test_op_info(),
            reason: selfie::package::event::Cancellation::Operation,
        });

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert_eq!(
            result.data["result"]["status"], "canceled",
            "{}",
            result.data
        );
        let names: Vec<&Value> = list_rows(&result).iter().map(|row| &row["name"]).collect();
        assert_eq!(names, ["slow"], "{}", result.data);
    }

    // A listing row for a package with no entry in this environment, shown
    // under `all`, has a null status and no reason, while one with no check
    // command says so.
    #[tokio::test]
    async fn a_row_not_in_this_environment_has_no_status() {
        use selfie::package::event::{PackageListItem, UnknownStatus};

        let row = |name: &str, status| PackageListItem {
            installed_by: selfie::package::installer::InstalledBy::NothingFound,
            check_command: None,
            name: name.to_string(),
            environments: vec!["other".to_string()],
            status: EnvironmentStatus::Unknown(status),
        };
        let events = listing(vec![
            row("elsewhere", UnknownStatus::NotInEnvironment),
            row("unchecked", UnknownStatus::NoCheckCommand),
        ]);

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let rows: Vec<(&Value, &Value, &Value)> = list_rows(&result)
            .into_iter()
            .map(|row| (&row["status"], &row["kind"], &row["reason"]))
            .collect();
        assert_eq!(
            rows,
            [
                (&Value::Null, &Value::Null, &Value::Null),
                (
                    &Value::from("no check command defined"),
                    &Value::Null,
                    &Value::Null
                ),
            ]
        );
    }

    // A listing row names its check command for every check that gave no
    // answer, as a check row does.
    #[tokio::test]
    async fn a_listing_row_names_its_command() {
        use selfie::package::event::{CheckFailure, PackageListItem, UnknownStatus};

        let events = listing(vec![PackageListItem {
            installed_by: selfie::package::installer::InstalledBy::NothingFound,
            check_command: Some("sleep 5".to_string()),
            name: "slow".to_string(),
            environments: vec!["test".to_string()],
            status: EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(CheckFailure::TimedOut(
                selfie::commands::runner::TimedOut::new(
                    "sleep 5",
                    std::time::Duration::from_secs(1),
                    selfie::commands::runner::TimeLimit::Total,
                ),
            ))),
        }]);

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let row = list_rows(&result)[0];
        assert_eq!(row["kind"], "timed_out");
        assert_eq!(row["command"], "sleep 5");
    }

    // A check in a directory it could not enter carries the sentence and the
    // directory, in a check row and in a listing row, and each names the
    // command.
    #[tokio::test]
    async fn an_unusable_directory_reaches_check_and_list_rows() {
        use selfie::package::event::{CheckFailure, PackageListItem};

        let failure = || {
            CheckResult::CouldNotRun(CheckFailure::from(
                &selfie::commands::runner::CommandError::WorkingDirectoryUnusable(
                    selfie::commands::runner::UnusableDirectory::new(
                        "check-p".to_string(),
                        "/gone",
                        std::sync::Arc::new(std::io::Error::other("missing")),
                    ),
                ),
            ))
        };
        let mut events = vec![PackageEvent::CheckResultCompleted {
            operation_info: test_op_info(),
            check_result: CheckResultData {
                package_name: "p".to_string(),
                environment: "test".to_string(),
                check_command: Some("check-p".to_string()),
                result: failure(),
            },
        }];
        events.extend(listing(vec![PackageListItem {
            installed_by: selfie::package::installer::InstalledBy::NothingFound,
            check_command: Some("check-p".to_string()),
            name: "p".to_string(),
            environments: vec!["test".to_string()],
            status: EnvironmentStatus::from(&failure()),
        }]));

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let rows = rows_of_type(&result.data, &["check_result", "package_list_item"]);
        for row in &rows {
            assert_eq!(row["kind"], "working_directory_unusable", "{row}");
            assert_eq!(row["reason"], "Cannot run 'check-p' in /gone: missing");
            assert_eq!(row["working_directory"], "/gone");
            assert_eq!(row["command"], "check-p");
        }
        assert_eq!(rows.len(), 2);
    }

    // A check that said not installed carries its exit code in a check row, a
    // listing row and a status row alike, as null when it ended on a signal,
    // and its status stays "not installed" whatever the code. An answered
    // check's row has a null code.
    #[tokio::test]
    async fn a_not_installed_check_carries_its_exit_code_in_every_row() {
        use selfie::package::event::PackageListItem;

        let not_installed = |exit_code| CheckResult::Failed {
            stdout: selfie::commands::BoundedText::bound(b""),
            stderr: selfie::commands::BoundedText::bound(b""),
            exit_code,
        };
        for (result, expected_code, expected_status) in [
            (not_installed(Some(127)), Value::from(127), "not installed"),
            (not_installed(Some(126)), Value::from(126), "not installed"),
            (not_installed(Some(1)), Value::from(1), "not installed"),
            (not_installed(None), Value::Null, "not installed"),
            (
                CheckResult::Success {
                    stdout: selfie::commands::BoundedText::bound(b""),
                    stderr: selfie::commands::BoundedText::bound(b""),
                },
                Value::Null,
                "installed",
            ),
        ] {
            let mut events = vec![PackageEvent::CheckResultCompleted {
                operation_info: test_op_info(),
                check_result: CheckResultData {
                    package_name: "p".to_string(),
                    environment: "test".to_string(),
                    check_command: Some("c".to_string()),
                    result: result.clone(),
                },
            }];
            events.extend(listing(vec![PackageListItem {
                installed_by: selfie::package::installer::InstalledBy::NothingFound,
                check_command: Some("c".to_string()),
                name: "p".to_string(),
                environments: vec!["test".to_string()],
                status: EnvironmentStatus::from(&result),
            }]));

            let collected = collect_events(Box::pin(stream::iter(events))).await;

            let rows = rows_of_type(&collected.data, &["check_result", "package_list_item"]);
            assert_eq!(rows.len(), 2);
            for row in &rows {
                assert_eq!(row["exit_code"], expected_code, "{row}");
                assert_eq!(row["status"], expected_status, "{row}");
                assert_eq!(row["kind"], Value::Null, "{row}");
            }
            let status = status_fields(&EnvironmentStatus::from(&result));
            assert_eq!(status["exit_code"], expected_code, "{status:?}");
            assert_eq!(status["status"], expected_status, "{status:?}");
        }
    }

    #[tokio::test]
    async fn test_collect_success_with_check_result() {
        let events = vec![
            PackageEvent::CheckResultCompleted {
                operation_info: test_op_info(),
                check_result: CheckResultData {
                    package_name: "test-pkg".to_string(),
                    environment: "test".to_string(),
                    check_command: Some("which test".to_string()),
                    result: CheckResult::Success {
                        stdout: selfie::commands::BoundedText::bound(b"found"),
                        stderr: selfie::commands::BoundedText::bound(b""),
                    },
                },
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Success(OperationSuccess::package_checked(
                    "test-pkg".to_string(),
                    "test".to_string(),
                    selfie::package::event::CheckVerdict::Installed,
                    StepCount::new(3, 3),
                )),
            },
        ];

        let stream: EventStream = Box::pin(stream::iter(events));
        let result = collect_events(stream).await;

        assert!(result.success);
        assert_eq!(result.data["result"]["status"], "success");
        assert_eq!(result.data["data"][0]["type"], "check_result");
        assert_eq!(result.data["data"][0]["package"], "test-pkg");
        assert_eq!(result.data["data"][0]["status"], "installed");
    }

    // A fixture value, never a real credential. Not path-shaped: the scan uses a
    // twelve-character window, so a path-like value matches ordinary output and
    // passes for the wrong reason.
    const SECRET: &str = "Xq7Rm2Kz9Wp4Ns6Tv8Bh3Gd5";

    // A group of refused packages reaches an assistant as one row per package,
    // each with its own files, the kind to branch on and the shared reason.
    #[tokio::test]
    async fn refused_packages_are_one_row_each() {
        let package = |name: &str, paths: &[&str]| selfie::package::event::RefusedPackage {
            name: name.to_string(),
            paths: paths.iter().map(std::path::PathBuf::from).collect(),
        };
        let events = vec![PackageEvent::PackagesRefused {
            operation_info: test_op_info(),
            kind: RefusalKind::AmbiguousName,
            reason: test_common::message("several files claim it"),
            packages: vec![
                package("a", &["/p/a.yml", "/p/a.yaml"]),
                package("b", &["/p/b.yml"]),
            ],
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let rows = result.data["data"].as_array().expect("data is an array");
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(
            rows[0],
            serde_json::json!({
                "type": "package_refused",
                "package": "a",
                "paths": ["/p/a.yml", "/p/a.yaml"],
                "kind": "ambiguous_name",
                "reason": "several files claim it",
            })
        );
        assert_eq!(rows[1]["package"], "b");
        assert_eq!(rows[1]["paths"], serde_json::json!(["/p/b.yml"]));
    }

    #[tokio::test]
    async fn untried_recommends_are_one_row_listing_them() {
        let events = vec![PackageEvent::RecommendsUntried {
            operation_info: test_op_info(),
            names: vec!["r2".to_string(), "r3".to_string()],
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        assert_eq!(
            result.data["data"],
            serde_json::json!([{ "type": "recommends_untried", "packages": ["r2", "r3"] }])
        );
    }

    // Each label is part of the MCP contract, so every variant's label is pinned
    // through the row that carries it.

    // A validation result with `outcome` and one issue at `level`.
    fn validation_row(outcome: Outcome, level: selfie::validation::ValidationLevel) -> Value {
        let event = PackageEvent::ValidationResultCompleted {
            operation_info: test_op_info(),
            validation_result: selfie::package::event::ValidationResultData {
                package_name: "p".to_string(),
                path: "/p/p.yml".into(),
                spec_use: selfie::package::event::SpecUse::Used,
                environment: "test".to_string(),
                outcome,
                issues: vec![selfie::package::event::ValidationIssueData {
                    category: ValidationErrorCategory::Advisory,
                    field: "f".to_string(),
                    message: "m".into(),
                    level,
                    suggestion: None,
                    location: None,
                }],
            },
        };
        let rows = event_to_json(&event, None);
        assert_eq!(rows.len(), 1, "{rows:?}");
        rows[0].clone()
    }

    #[test]
    fn every_outcome_has_its_label() {
        use selfie::validation::ValidationLevel;

        for (outcome, label) in [
            (Outcome::Clean, "clean"),
            (Outcome::Found, "found"),
            (Outcome::Failed, "failed"),
        ] {
            assert_eq!(
                validation_row(outcome, ValidationLevel::Info)["outcome"],
                label,
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn every_validation_level_has_its_label() {
        use selfie::validation::ValidationLevel;

        for (level, label) in [
            (ValidationLevel::Error, "error"),
            (ValidationLevel::Warning, "warning"),
            (ValidationLevel::Info, "info"),
        ] {
            assert_eq!(
                validation_row(Outcome::Clean, level)["issues"][0]["level"],
                label,
                "{level:?}"
            );
        }
    }

    #[test]
    fn every_refusal_kind_has_its_label() {
        for (kind, label) in [
            (RefusalKind::UnknownTopLevelKeys, "unknown_top_level_keys"),
            (
                RefusalKind::UnknownEnvironmentKeys,
                "unknown_environment_keys",
            ),
            (RefusalKind::UncheckedTopLevel, "unchecked_top_level"),
            (RefusalKind::NoEnvironments, "no_environments"),
            (RefusalKind::AmbiguousName, "ambiguous_name"),
        ] {
            let rows = event_to_json(
                &PackageEvent::PackagesRefused {
                    operation_info: test_op_info(),
                    kind,
                    reason: test_common::message("r"),
                    packages: vec![selfie::package::event::RefusedPackage {
                        name: "p".to_string(),
                        paths: vec![],
                    }],
                },
                None,
            );
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["kind"], label, "{kind:?}");
        }
    }

    // A spec outside a repository has no status at all, which is null.
    #[test]
    fn every_git_status_has_its_label() {
        use selfie::package::git::GitFileStatus;

        for (status, label) in [
            (Some(GitFileStatus::Clean), Value::from("clean")),
            (Some(GitFileStatus::Modified), Value::from("modified")),
            (Some(GitFileStatus::Staged), Value::from("staged")),
            (
                Some(GitFileStatus::StagedAndModified),
                Value::from("staged_and_modified"),
            ),
            (Some(GitFileStatus::Untracked), Value::from("untracked")),
            (Some(GitFileStatus::NotInRepo), Value::from("not_in_repo")),
            (None, Value::Null),
        ] {
            let rows = event_to_json(
                &PackageEvent::SpecListItemCompleted {
                    operation_info: test_op_info(),
                    spec_item: selfie::package::event::SpecListItem {
                        name: "p".to_string(),
                        description: None,
                        environments: vec![],
                        git_status: status.clone(),
                    },
                },
                None,
            );
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["git_status"], label, "{status:?}");
        }
    }

    #[tokio::test]
    async fn settled_earlier_is_one_row_naming_the_recommend() {
        use selfie::package::event::Settled;

        for (settled, label) in [
            (Settled::Installed, "installed"),
            (Settled::AlreadyInstalled, "already_installed"),
            (Settled::Unconfirmed, "unconfirmed"),
        ] {
            let events = vec![PackageEvent::SettledEarlier {
                operation_info: test_op_info(),
                package_name: "dep".to_string(),
                recommend_name: "rec".to_string(),
                settled,
            }];

            let result = collect_events(Box::pin(stream::iter(events))).await;

            assert_eq!(
                result.data["data"],
                serde_json::json!([{
                    "type": "settled_earlier",
                    "package": "dep",
                    "recommend": "rec",
                    "settled": label,
                }])
            );
        }
    }

    // A skipped spec reaches a tool caller as fields it can branch on, and the
    // kind is what it branches on: `reason` is prose to display, and matching on
    // prose is what the fields exist to spare a caller.
    #[tokio::test]
    async fn a_skipped_spec_carries_its_kind_and_location_as_fields() {
        let spec = format!(
            "name: creds\ndotfiles:\n  - command: op read op://vault/item/field\n    \
             vars:\n      token: {SECRET}\n    target: ~/.npmrc\nenvironments: {{oops\n"
        );
        let source = selfie::yaml::parse::<selfie::package::Package>(&spec)
            .expect_err("the fixture must not parse");
        let error = selfie::package::port::PackageParseError::new(
            "/packages/creds.yml",
            selfie::package::port::PackageParseKind::Yaml { cause: source },
        );

        let events = vec![PackageEvent::SpecSkipped {
            operation_info: test_op_info(),
            level: selfie::validation::ValidationLevel::Error,
            error,
        }];
        let stream: EventStream = Box::pin(stream::iter(events.clone()));
        let result = collect_events(stream).await;

        let row = &result.data["data"][0];
        assert_eq!(row["type"], "spec_skipped");
        assert_eq!(row["level"], "error");
        assert_eq!(row["path"], "/packages/creds.yml");
        assert_eq!(row["kind"], "yaml");
        assert_eq!(row["line"], 7);
        assert_eq!(row["column"], 15);
        // The location is in its own fields, so the sentence must not repeat it.
        assert_eq!(row["reason"], "unclosed bracket '{'");

        // And none of the file it was reading.
        test_common::assert_secret_free(&result.data.to_string(), SECRET, "the collected JSON");
        for event in &events {
            test_common::assert_secret_free(&format!("{event:?}"), SECRET, "an event");
        }
    }

    // What a validation of every spec could not validate has the row any other tool
    // gives it: a skipped spec that is an error, a refused package, or a warning.
    #[test]
    fn each_unvalidated_refusal_has_the_row_of_its_kind() {
        use selfie::package::event::{BaseKind, UnreadableDotfilesDirectory};
        use selfie::package::port::{
            PackageListError, PackageParseError, PackageParseKind, UnreadableSpecFile,
        };

        let row = |refusal: CollectionRefusal| {
            let rows = event_to_json(
                &PackageEvent::Unvalidated {
                    operation_info: test_op_info(),
                    refusal,
                },
                None,
            );
            assert_eq!(rows.len(), 1, "{rows:?}");
            rows.into_iter().next().unwrap()
        };

        let skipped = row(CollectionRefusal::UnloadableSpec {
            error: PackageParseError::new(
                "/p/creds.yml",
                PackageParseKind::Unreadable(UnreadableSpecFile::CannotCreateIn {
                    directory: "/p".into(),
                    cause: test_common::permission_denied(),
                }),
            ),
            base: BaseKind::PackageDirectory,
        });
        assert_eq!(skipped["type"], "spec_skipped");
        assert_eq!(skipped["level"], "error");
        assert_eq!(skipped["path"], "/p/creds.yml");

        let refused = row(CollectionRefusal::AmbiguousName {
            name: "dup".to_string(),
            paths: vec!["/p/dup.yaml".into(), "/p/dup.yml".into()],
            base: BaseKind::PackageDirectory,
        });
        assert_eq!(refused["type"], "package_refused");
        assert_eq!(refused["package"], "dup");
        assert_eq!(refused["kind"], "ambiguous_name");
        assert_eq!(
            refused["paths"],
            serde_json::json!(["/p/dup.yaml", "/p/dup.yml"])
        );
        let reason = refused["reason"].as_str().unwrap();
        assert!(reason.starts_with("Multiple packages found"), "{reason}");

        let directory = row(CollectionRefusal::UnreadableDotfilesDirectory(
            UnreadableDotfilesDirectory::Unlistable(PackageListError::new(
                "/d".into(),
                selfie::fs::DirectoryState::Unlistable(test_common::permission_denied()),
            )),
        ));
        assert_eq!(directory["type"], "warning");
        let message = directory["message"].as_str().unwrap();
        assert!(
            message.starts_with("Failed to load standalone dotfiles: /d"),
            "{message}"
        );
    }

    // The only test of this arm. Without it a regression could drop `refused`, or
    // go back to labeling every row from the loop it stands in rather than from
    // the package, and the rest of the suite would stay green -- the CLI renders
    // this event through entirely different code.
    #[tokio::test]
    async fn a_dotfile_listing_carries_both_origins_and_its_refusals() {
        use selfie::package::{DotfileEntry, PackageBuilder, SpecOrigin};

        let from_packages = PackageBuilder::default()
            .name("bat")
            .origin(SpecOrigin::PackageDirectory)
            .dotfiles(vec![DotfileEntry::new("bat.conf", "~/.config/bat/config")])
            .build();
        let from_dotfiles = PackageBuilder::default()
            .name("fish")
            .origin(SpecOrigin::DotfilesDirectory)
            .dotfiles(vec![DotfileEntry::new("config.fish", "~/.config/fish/c")])
            .build();

        let stream: EventStream = Box::pin(stream::iter(vec![PackageEvent::DotfileListLoaded {
            operation_info: test_op_info(),
            dotfile_list: selfie::package::event::DotfileListData {
                current_environment: "test".to_string(),
                packages: vec![from_packages, from_dotfiles],
                refused: vec![selfie::package::event::RefusedSpec {
                    package_name: "shadowed".to_string(),
                    path: "/packages/shadowed.yml".into(),
                    kind: RefusalKind::UnknownTopLevelKeys,
                    reason: test_common::message("unrecognized top-level key `_dotfiles`"),
                    claimants: Vec::new(),
                }],
                package_directory: "/packages".to_string(),
                dotfiles_directory: "/dotfiles".to_string(),
            },
        }]));
        let result = collect_events(stream).await;

        let row = &result.data["data"][0];
        assert_eq!(row["type"], "dotfile_list");
        assert_eq!(row["total"], 2);

        // Each row's origin comes from its own package, not from a literal.
        let origins: Vec<&str> = row["entries"]
            .as_array()
            .expect("entries is an array")
            .iter()
            .map(|e| e["origin"].as_str().expect("origin is a string"))
            .collect();
        assert_eq!(origins, vec!["packages", "dotfiles"]);

        let refused = &row["refused"][0];
        assert_eq!(refused["package"], "shadowed");
        assert_eq!(refused["path"], "/packages/shadowed.yml");
        // The reason's words whole, as its parts write them.
        assert_eq!(refused["reason"], "unrecognized top-level key `_dotfiles`");
    }

    // The listing rows carry the same shape as a skipped spec, so a caller learns
    // one contract rather than two: `reason` beside the kind and the location,
    // never one rendered sentence to match on.
    #[tokio::test]
    async fn a_spec_list_row_reports_a_parse_failure_the_same_way() {
        let source =
            selfie::yaml::parse::<selfie::package::Package>("name: x\nenvironments: {oops\n")
                .expect_err("the fixture must not parse");
        let error = selfie::package::port::PackageParseError::new(
            "/packages/creds.yml",
            selfie::package::port::PackageParseKind::Yaml { cause: source },
        );

        let stream: EventStream = Box::pin(stream::iter(vec![PackageEvent::SpecListLoaded {
            operation_info: test_op_info(),
            spec_list: selfie::package::event::SpecListData {
                specs: vec![],
                invalid_packages: vec![error],
                refused: vec![],
                current_environment: "test".to_string(),
                package_directory: "/packages".to_string(),
                environment_stats: std::collections::HashMap::new(),
                show_all: false,
            },
        }]));
        let result = collect_events(stream).await;

        let row = &result.data["data"][0]["invalid_packages"][0];
        assert_eq!(row["path"], "/packages/creds.yml");
        assert_eq!(row["kind"], "yaml");
        assert_eq!(row["reason"], "unclosed bracket '{'");
        assert_eq!(row["line"], 2);
        assert_eq!(row["column"], 15);
    }

    // The package listing answers the same question about the same directory, so
    // a caller that has to switch tools to find out what selfie could not read
    // has been told the directory holds less than it does.
    #[tokio::test]
    async fn a_package_list_summary_reports_the_spec_it_could_not_read() {
        let source =
            selfie::yaml::parse::<selfie::package::Package>("name: x\nenvironments: {oops\n")
                .expect_err("the fixture must not parse");
        let error = selfie::package::port::PackageParseError::new(
            "/packages/creds.yml",
            selfie::package::port::PackageParseKind::Yaml { cause: source },
        );

        let stream: EventStream = Box::pin(stream::iter(vec![PackageEvent::PackageListLoaded {
            operation_info: test_op_info(),
            package_list: selfie::package::event::PackageListData {
                scope: selfie::package::ListScope::CurrentEnvironment,
                counts: selfie::package::event::ListCounts::default(),
                valid_packages: vec![],
                invalid_packages: vec![error],
                refused: vec![],
                current_environment: "test".to_string(),
                package_directory: "/packages".to_string(),
                environment_stats: std::collections::HashMap::new(),
            },
        }]));
        let result = collect_events(stream).await;

        let summary = &result.data["data"][0];
        assert_eq!(summary["type"], "package_list_summary");
        assert_eq!(summary["package_directory"], "/packages");

        let row = &summary["invalid_packages"][0];
        assert_eq!(row["path"], "/packages/creds.yml");
        assert_eq!(row["kind"], "yaml");
        assert_eq!(row["reason"], "unclosed bracket '{'");
        assert_eq!(row["line"], 2);
        assert_eq!(row["column"], 15);
    }

    // A refused spec is its own field, apart from the packages it is not counted
    // among, so a caller reading the total is not told the directory holds less
    // than it does.
    #[tokio::test]
    async fn a_package_list_summary_reports_a_refused_spec_outside_the_total() {
        let stream: EventStream = Box::pin(stream::iter(vec![PackageEvent::PackageListLoaded {
            operation_info: test_op_info(),
            package_list: selfie::package::event::PackageListData {
                scope: selfie::package::ListScope::CurrentEnvironment,
                counts: selfie::package::event::ListCounts::default(),
                valid_packages: vec![],
                invalid_packages: vec![],
                refused: vec![selfie::package::event::RefusedSpec {
                    package_name: "shadowed".to_string(),
                    path: "/packages/shadowed.yml".into(),
                    kind: RefusalKind::UnknownTopLevelKeys,
                    reason: test_common::message("'_environments' is refused"),
                    claimants: Vec::new(),
                }],
                current_environment: "test".to_string(),
                package_directory: "/packages".to_string(),
                environment_stats: std::collections::HashMap::new(),
            },
        }]));
        let result = collect_events(stream).await;

        let summary = &result.data["data"][0];
        assert_eq!(summary["total_packages"], 0);
        let row = &summary["refused"][0];
        assert_eq!(row["package"], "shadowed");
        assert_eq!(row["path"], "/packages/shadowed.yml");
        assert_eq!(row["kind"], "unknown_top_level_keys");
        assert_eq!(row["reason"], "'_environments' is refused");
    }

    // Each entry is rendered by the listing's own function, so a template names
    // its vars and a command names itself, and the count travels as a number.
    #[tokio::test]
    async fn package_info_reports_each_dotfile_source_and_the_deploy_command_count() {
        let entry = |yaml: &str| -> selfie::package::DotfileEntry {
            selfie::yaml::parse(yaml).expect("fixture must parse")
        };
        let info = selfie::package::event::PackageInfoData {
            name: "sourced".to_string(),
            description: None,
            homepage: None,
            environments: vec!["test".to_string()],
            current_environment: "test".to_string(),
            git_status: None,
            refusal: None,
            refusal_elsewhere: None,
            dotfiles: vec![
                selfie::package::event::ScopedDotfile {
                    environment: None,
                    entry: entry("source: a.tpl\ntarget: ~/.a\nvars:\n  x: echo x\n"),
                    refused: false,
                },
                selfie::package::event::ScopedDotfile {
                    environment: Some("test".to_string()),
                    entry: entry("command: echo b\ntarget: ~/.b\n"),
                    refused: true,
                },
            ],
            deploy_commands: 2,
        };
        let stream: EventStream = Box::pin(stream::iter(vec![PackageEvent::PackageInfoLoaded {
            operation_info: test_op_info(),
            package_info: info,
        }]));
        let result = collect_events(stream).await;

        let data = &result.data["data"][0];
        assert_eq!(data["deploy_commands"], 2);
        assert_eq!(data["dotfiles"][0]["kind"], "template");
        assert_eq!(data["dotfiles"][0]["vars"][0], "x");
        assert_eq!(data["dotfiles"][1]["kind"], "command");
        assert_eq!(data["dotfiles"][1]["command"], "echo b");
        assert_eq!(data["dotfiles"][1]["environment"], "test");
        assert_eq!(data["dotfiles"][0]["refused"], false);
        assert_eq!(data["dotfiles"][1]["refused"], true);
    }

    // A kind with no location says so, rather than inventing one.
    #[tokio::test]
    async fn a_skipped_spec_with_no_location_reports_null() {
        let error = selfie::package::port::PackageParseError::new(
            "/packages/ghost.yml",
            selfie::package::port::PackageParseKind::IrregularFile {
                kind: selfie::fs::IrregularKind::Fifo,
            },
        );

        let stream: EventStream = Box::pin(stream::iter(vec![PackageEvent::SpecSkipped {
            operation_info: test_op_info(),
            level: selfie::validation::ValidationLevel::Error,
            error,
        }]));
        let result = collect_events(stream).await;

        let row = &result.data["data"][0];
        assert_eq!(row["kind"], "irregular_file");
        assert!(row["line"].is_null(), "got: {row}");
        assert!(row["column"].is_null(), "got: {row}");
    }

    // A spec refused for its file name is its own kind, so an assistant can tell
    // "rename the file" apart from "fix the file".
    #[tokio::test]
    async fn a_spec_refused_for_its_name_reports_its_kind() {
        let error = selfie::package::port::PackageParseError::new(
            "/packages/my tool.yml",
            selfie::package::port::PackageParseKind::InvalidName {
                name: "my tool".to_string(),
            },
        );

        let stream: EventStream = Box::pin(stream::iter(vec![PackageEvent::SpecSkipped {
            operation_info: test_op_info(),
            level: selfie::validation::ValidationLevel::Error,
            error,
        }]));
        let result = collect_events(stream).await;

        let row = &result.data["data"][0];
        assert_eq!(row["kind"], "invalid_name");
        assert_eq!(row["path"], "/packages/my tool.yml");
        let reason = row["reason"].as_str().expect("a reason");
        assert!(reason.contains("'my tool'"), "got: {reason}");
        assert!(!reason.contains("/packages/"), "got: {reason}");
        assert!(row["line"].is_null(), "got: {row}");
    }

    // The other half of the CLI's window: the terminal gets the file's text, this
    // does not. Both halves read the same failure.
    //
    // A failure that arrives on the operation's result carries the location in
    // prose rather than in fields of its own, which is what the positive
    // assertions below pin. Their other job is to prove an event was collected at
    // all -- a scan for absence passes an empty stream.
    #[tokio::test]
    async fn a_parse_failure_reaches_the_json_without_the_file_it_read() {
        let spec = format!(
            "name: creds\ndotfiles:\n  - command: op read op://vault/item/field\n    \
             vars:\n      token: {SECRET}\n    target: ~/.npmrc\nenvironments: {{oops\n"
        );
        let source = selfie::yaml::parse::<selfie::package::Package>(&spec)
            .expect_err("the fixture must not parse");

        let failure = selfie::package::port::PackageError::ParseError {
            name: "creds".to_string(),
            packages_path: std::path::PathBuf::from("/packages"),
            failed_file: std::path::PathBuf::from("/packages/creds.yml"),
            cause: selfie::package::port::PackageParseError::new(
                "/packages/creds.yml",
                selfie::package::port::PackageParseKind::Yaml { cause: source },
            ),
        };

        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Failure(OperationFailure::Package(failure)),
        }];

        let stream: EventStream = Box::pin(stream::iter(events.clone()));
        let result = collect_events(stream).await;

        // Positive control: the failure was collected and says why and where.
        // Without these the scan below passes on an empty stream.
        assert!(!result.success);
        assert_eq!(result.data["result"]["status"], "failure");
        let error = result.data["result"]["error"]
            .as_str()
            .expect("the failure must carry prose");
        assert!(error.contains("YAML parsing error"), "got: {error}");
        assert!(error.contains("at line"), "got: {error}");

        // And the file's own text is in none of it.
        test_common::assert_secret_free(&result.data.to_string(), SECRET, "the collected JSON");
        for event in &events {
            test_common::assert_secret_free(&format!("{event:?}"), SECRET, "an event");
        }
    }

    // The deploy state's warning and failure travel typed, and the JSON is the
    // one their sentences gave as a plain warning and a failure that is only its
    // sentence.
    #[tokio::test]
    async fn a_deploy_state_warning_and_failure_collect_as_their_sentences() {
        use selfie::dotfile_service::{DeployStateFailure, DeployStateWarning, StateLoadFailure};

        let failure = || StateLoadFailure::Empty {
            path: "/state/deploy-state.yml".into(),
        };
        let warning = DeployStateWarning::ReadingPast(failure());
        let stopped = DeployStateFailure::StoppedBeforeWriting(failure());
        let typed = vec![
            PackageEvent::Warning {
                operation_info: test_op_info(),
                warning: warning.clone().into(),
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Failure(OperationFailure::DeployState(stopped.clone())),
            },
        ];
        let worded = vec![
            PackageEvent::Warning {
                operation_info: test_op_info(),
                warning: test_common::message(&warning.to_string()).into(),
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Failure(test_common::worded_failure(&stopped.to_string())),
            },
        ];

        let typed = collect_events(Box::pin(stream::iter(typed))).await;
        let worded = collect_events(Box::pin(stream::iter(worded))).await;

        assert_eq!(typed.data, worded.data);
        assert_eq!(typed.success, worded.success);
        // Control: the rows are there, so the equality is not two empty payloads.
        assert_eq!(warning_rows(&typed.data).len(), 1, "{}", typed.data);
        assert!(
            typed.data["result"]["error"]
                .as_str()
                .is_some_and(|error| error.starts_with("Stopped with nothing written.")),
            "{}",
            typed.data
        );
    }

    // A dotfiles directory's warning and a track's refusal over one travel
    // typed, and their JSON is the JSON of a plain warning and a failure
    // that is only its sentence.
    #[tokio::test]
    async fn a_dotfiles_directory_warning_and_refusal_collect_as_their_sentences() {
        use selfie::fs::{AbsentReason, DirectoryState};
        use selfie::package::event::{DotfilesDirectoryWarning, TrackDirectoryRefusal};
        use selfie::package::port::PackageListError;

        let warning = DotfilesDirectoryWarning::Absent {
            path: "/d/dots".into(),
            reason: AbsentReason::Empty,
        };
        let refusal = TrackDirectoryRefusal::Unreadable(PackageListError::new(
            "/d/dots".into(),
            DirectoryState::Absent(AbsentReason::Empty),
        ));
        let typed = vec![
            PackageEvent::Warning {
                operation_info: test_op_info(),
                warning: warning.clone().into(),
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Failure(OperationFailure::UnusableDotfilesDirectory(
                    refusal.clone(),
                )),
            },
        ];
        let worded = vec![
            PackageEvent::Warning {
                operation_info: test_op_info(),
                warning: test_common::message(&warning.to_string()).into(),
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Failure(test_common::worded_failure(&refusal.to_string())),
            },
        ];

        let typed = collect_events(Box::pin(stream::iter(typed))).await;
        let worded = collect_events(Box::pin(stream::iter(worded))).await;

        assert_eq!(typed.data, worded.data);
        assert_eq!(typed.success, worded.success);
        // Control: the rows are there, so the equality is not two empty payloads.
        assert_eq!(warning_rows(&typed.data).len(), 1, "{}", typed.data);
        assert!(
            typed.data["result"]["error"]
                .as_str()
                .is_some_and(|error| error.starts_with("Cannot track a standalone dotfile:")),
            "{}",
            typed.data
        );
    }

    // A deploy's stop travels typed, and its JSON is the JSON of a failure that is
    // only its sentence.
    #[tokio::test]
    async fn a_deploy_stop_collects_as_its_sentence() {
        use selfie::dotfile_service::DeployStop;

        let stop = DeployStop::Entry {
            target: "~/.toolrc".into(),
        };
        let completed = |failure| {
            vec![PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Failure(failure),
            }]
        };

        let typed = collect_events(Box::pin(stream::iter(completed(
            OperationFailure::Stopped(stop.clone()),
        ))))
        .await;
        let worded = collect_events(Box::pin(stream::iter(completed(
            test_common::worded_failure(&stop.to_string()),
        ))))
        .await;

        assert_eq!(typed.data, worded.data);
        assert_eq!(typed.success, worded.success);
        // Control: the error is there, so the equality is not two empty payloads.
        assert_eq!(
            typed.data["result"]["error"],
            "Stopped after failing to deploy dotfile '~/.toolrc' (stop_on_error is enabled)"
        );
    }

    #[tokio::test]
    async fn test_collect_failure() {
        let events = vec![PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Failure(test_common::worded_failure("something went wrong")),
        }];

        let stream: EventStream = Box::pin(stream::iter(events));
        let result = collect_events(stream).await;

        assert!(!result.success);
        assert_eq!(result.data["result"]["status"], "failure");
        assert!(
            result.data["result"]["error"]
                .as_str()
                .unwrap()
                .contains("something went wrong")
        );
    }

    #[tokio::test]
    async fn test_collect_no_completion_event() {
        let events: Vec<PackageEvent> = vec![];
        let stream: EventStream = Box::pin(stream::iter(events));
        let result = collect_events(stream).await;

        assert!(!result.success);
        assert_eq!(result.data["result"]["status"], "unknown");
    }

    #[tokio::test]
    async fn test_collect_installed_by_result() {
        let events = vec![
            PackageEvent::InstalledByResultCompleted {
                operation_info: test_op_info(),
                installed_by_result: InstalledByResultData {
                    package_name: "prettier".to_string(),
                    environment: "macos".to_string(),
                    installed_by_command: Some("installed-by-cmd".to_string()),
                    result: InstalledByResult::Conflicts {
                        installed_by: ["bun", "npm"]
                            .map(selfie::commands::RedactedText::new)
                            .to_vec(),
                        expected: vec!["bun".to_string(), "prettier".to_string()],
                    },
                },
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Success(test_common::plain_success()),
            },
        ];

        let stream: EventStream = Box::pin(stream::iter(events));
        let result = collect_events(stream).await;

        assert!(result.success);
        assert_eq!(result.data["data"][0]["type"], "installed_by_result");
        assert_eq!(result.data["data"][0]["status"], "with conflicts");
        assert_eq!(result.data["data"][0]["details"]["installed_by"][0], "bun");
        assert_eq!(result.data["data"][0]["details"]["installed_by"][1], "npm");
        assert_eq!(result.data["data"][0]["details"]["expected"][0], "bun");
    }

    #[tokio::test]
    async fn test_collect_package_list_with_status() {
        use selfie::package::event::PackageListItem;

        let mut events = listing(vec![
            PackageListItem {
                installed_by: selfie::package::installer::InstalledBy::NothingFound,
                check_command: None,
                name: "ripgrep".to_string(),
                environments: vec!["macos".to_string()],
                status: EnvironmentStatus::Installed,
            },
            PackageListItem {
                installed_by: selfie::package::installer::InstalledBy::NothingFound,
                check_command: None,
                name: "missing-pkg".to_string(),
                environments: vec!["macos".to_string()],
                status: EnvironmentStatus::NotInstalled { exit_code: Some(1) },
            },
        ]);
        events.push(PackageEvent::Completed {
            operation_info: test_op_info(),
            result: OperationResult::Success(test_common::plain_success()),
        });

        let stream: EventStream = Box::pin(stream::iter(events));
        let result = collect_events(stream).await;

        assert!(result.success);
        let rows = list_rows(&result);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["name"], "ripgrep");
        assert_eq!(rows[0]["status"], "installed");
        assert_eq!(rows[1]["name"], "missing-pkg");
        assert_eq!(rows[1]["status"], "not installed");
    }

    #[tokio::test]
    async fn test_collect_spec_list_items() {
        use selfie::package::event::SpecListItem;

        let events = vec![
            PackageEvent::SpecListItemCompleted {
                operation_info: test_op_info(),
                spec_item: SpecListItem {
                    name: "ripgrep".to_string(),

                    description: Some("Fast search tool".to_string()),
                    environments: vec!["macos".to_string(), "ubuntu".to_string()],
                    git_status: None,
                },
            },
            PackageEvent::SpecListLoaded {
                operation_info: test_op_info(),
                spec_list: selfie::package::event::SpecListData {
                    specs: vec![],
                    invalid_packages: vec![],
                    refused: vec![],
                    current_environment: "macos".to_string(),
                    package_directory: "/tmp/packages".to_string(),
                    environment_stats: Default::default(),
                    show_all: false,
                },
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Success(OperationSuccess::spec_list_generated(
                    1,
                    0,
                    0,
                    "macos".to_string(),
                    StepCount::new(2, 2),
                )),
            },
        ];

        let stream: EventStream = Box::pin(stream::iter(events));
        let result = collect_events(stream).await;

        assert!(result.success);
        assert_eq!(result.data["data"].as_array().unwrap().len(), 2);
        assert_eq!(result.data["data"][0]["type"], "spec_list_item");
        assert_eq!(result.data["data"][0]["name"], "ripgrep");
        assert_eq!(result.data["data"][0]["description"], "Fast search tool");
        assert_eq!(result.data["data"][0]["environments"][0], "macos");
        assert_eq!(result.data["data"][1]["type"], "spec_list_summary");
        assert_eq!(result.data["data"][1]["environment"], "macos");
        assert_eq!(result.data["data"][1]["total_specs"], 0);
    }

    #[tokio::test]
    async fn test_collect_removal_dependency_info() {
        let events = vec![
            PackageEvent::RemovalDependencyInfo {
                operation_info: test_op_info(),
                package_name: "target-pkg".to_string(),
                dependent_packages: vec!["dep-a".to_string(), "dep-b".to_string()],
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Success(test_common::plain_success()),
            },
        ];

        let stream: EventStream = Box::pin(stream::iter(events));
        let result = collect_events(stream).await;

        assert!(result.success);
        assert_eq!(result.data["data"][0]["type"], "removal_dependency_info");
        assert_eq!(result.data["data"][0]["package"], "target-pkg");
        assert_eq!(result.data["data"][0]["dependent_packages"][0], "dep-a");
    }

    // The label set is the MCP contract, so each label is pinned. A check that
    // gave no answer takes its failure's label.
    #[test]
    fn every_unknown_status_has_its_label() {
        use selfie::package::event::{CheckFailure, RefusalKind, UnknownStatus};

        let cases = [
            (not_found(), "not_found"),
            (unloadable(), "unloadable"),
            (ambiguous(), "ambiguous_name"),
            (directory_unreadable(), "package_directory_unreadable"),
            (
                UnknownStatus::Refused {
                    kind: RefusalKind::NoEnvironments,
                    reason: test_common::message("r"),
                },
                "refused",
            ),
            (UnknownStatus::NotInEnvironment, "not_in_environment"),
            (UnknownStatus::NoCheckCommand, "no_check_command"),
            (
                UnknownStatus::CheckFailed(CheckFailure::Canceled {
                    message: test_common::message("m"),
                }),
                "canceled",
            ),
        ];
        for (unknown, label) in cases {
            assert_eq!(unknown.kind(), Some(label), "{unknown:?}");
        }
    }

    // A dependency row carries its status's kind and reason, and the field its
    // kind adds: the refusal's kind, or the paths claiming an ambiguous name.
    #[test]
    fn a_dependency_row_carries_what_its_kind_adds() {
        use selfie::package::event::{
            DependencyStatus, EnvironmentStatus, RefusalKind, UnknownStatus,
        };

        let rows = dep_statuses_to_json(&[
            DependencyStatus {
                name: "twice".to_string(),
                status: EnvironmentStatus::Unknown(ambiguous()),
            },
            DependencyStatus {
                name: "refused".to_string(),
                status: EnvironmentStatus::Unknown(UnknownStatus::Refused {
                    kind: RefusalKind::UnknownTopLevelKeys,
                    reason: test_common::message("unknown key"),
                }),
            },
            DependencyStatus {
                name: "ok".to_string(),
                status: EnvironmentStatus::Installed,
            },
        ]);

        assert_eq!(rows[0]["kind"], "ambiguous_name");
        assert_eq!(
            rows[0]["conflicting_paths"],
            serde_json::json!(["/packages/twice.yaml", "/packages/twice.yml"])
        );
        assert_eq!(rows[1]["kind"], "refused");
        assert_eq!(
            rows[1]["refusal"],
            serde_json::json!({"kind": "unknown_top_level_keys", "reason": "unknown key"})
        );
        assert_eq!(rows[1]["reason"], "is refused: unknown key");
        assert_eq!(rows[2]["status"], "installed");
        for field in ["kind", "reason", "failure", "conflicting_paths", "refusal"] {
            assert_eq!(rows[2][field], Value::Null, "{field}");
        }
    }

    // An unloadable dependency carries its parse failure as the fields a skipped
    // spec carries.
    #[test]
    fn an_unloadable_dependency_carries_its_parse_failure() {
        use selfie::package::event::{DependencyStatus, EnvironmentStatus};

        let rows = dep_statuses_to_json(&[DependencyStatus {
            name: "dep".to_string(),
            status: EnvironmentStatus::Unknown(unloadable()),
        }]);

        assert_eq!(rows[0]["kind"], "unloadable");
        assert_eq!(rows[0]["failure"]["kind"], "yaml");
        assert_eq!(rows[0]["failure"]["line"], 2);
    }

    // An error a lookup does not return reaches its row as itself, with no
    // label, and never as an unreadable package directory.
    #[test]
    fn an_error_no_lookup_returns_has_no_label() {
        use selfie::package::event::{DependencyStatus, EnvironmentStatus, UnknownStatus};
        use selfie::package::port::{PackageError, PackageRepoError};

        let error = PackageRepoError::from(PackageError::NoCheckCommand {
            package_name: "dep".to_string(),
            environment: "test".to_string(),
            package_file: "/packages/dep.yml".into(),
            other_envs_with_check: Vec::new(),
        });
        let sentence = error.to_string();
        let rows = dep_statuses_to_json(&[DependencyStatus {
            name: "dep".to_string(),
            status: EnvironmentStatus::Unknown(UnknownStatus::Error(error)),
        }]);

        assert_eq!(rows[0]["status"], "unknown");
        assert_eq!(rows[0]["kind"], Value::Null);
        assert_eq!(rows[0]["reason"], sentence);
    }

    // The package's own unknown status says why, as a dependency row does.
    #[tokio::test]
    async fn an_unknown_package_status_carries_its_kind_and_reason() {
        use selfie::package::event::{EnvironmentStatus, EnvironmentStatusData, UnknownStatus};

        let events = vec![PackageEvent::EnvironmentStatusChecked {
            operation_info: test_op_info(),
            environment_status: EnvironmentStatusData {
                installed_by: selfie::package::installer::InstalledBy::NothingFound,
                environment_name: "test".to_string(),
                is_current: true,
                install_command: Some("true".to_string()),
                check_command: None,
                dependencies: vec![],
                dependency_statuses: vec![],
                recommends: vec![],
                recommend_statuses: vec![],
                status: EnvironmentStatus::Unknown(UnknownStatus::NoCheckCommand),
            },
        }];

        let result = collect_events(Box::pin(stream::iter(events))).await;

        let row = &result.data["data"][0];
        assert_eq!(row["status"], "unknown");
        assert_eq!(row["kind"], "no_check_command");
        assert_eq!(row["reason"], "no check command");
    }

    #[tokio::test]
    async fn test_collect_environment_status_with_dependency_statuses() {
        use selfie::package::event::{DependencyStatus, EnvironmentStatus, EnvironmentStatusData};

        let events = vec![
            PackageEvent::EnvironmentStatusChecked {
                operation_info: test_op_info(),
                environment_status: EnvironmentStatusData {
                    installed_by: selfie::package::installer::InstalledBy::NothingFound,
                    environment_name: "macos".to_string(),
                    is_current: true,
                    install_command: Some("brew install git".to_string()),
                    check_command: Some("which git".to_string()),
                    dependencies: vec!["curl".to_string(), "wget".to_string()],
                    dependency_statuses: vec![
                        DependencyStatus {
                            name: "curl".to_string(),
                            status: EnvironmentStatus::Installed,
                        },
                        DependencyStatus {
                            name: "wget".to_string(),
                            status: EnvironmentStatus::NotInstalled { exit_code: Some(1) },
                        },
                    ],
                    recommends: vec![],
                    recommend_statuses: vec![],
                    status: EnvironmentStatus::Installed,
                },
            },
            PackageEvent::Completed {
                operation_info: test_op_info(),
                result: OperationResult::Success(test_common::plain_success()),
            },
        ];

        let stream: EventStream = Box::pin(stream::iter(events));
        let result = collect_events(stream).await;

        assert!(result.success);
        let env_data = &result.data["data"][0];
        assert_eq!(env_data["type"], "environment_status");
        assert_eq!(env_data["environment"], "macos");
        assert_eq!(env_data["status"], "installed");

        // dependencies remains a stable Vec<String>
        assert_eq!(env_data["dependencies"][0], "curl");
        assert_eq!(env_data["dependencies"][1], "wget");

        // dependency_statuses has the rich status objects
        assert_eq!(env_data["dependency_statuses"][0]["name"], "curl");
        assert_eq!(env_data["dependency_statuses"][0]["status"], "installed");
        assert!(env_data["dependency_statuses"][0]["reason"].is_null());
        assert_eq!(env_data["dependency_statuses"][1]["name"], "wget");
        assert_eq!(
            env_data["dependency_statuses"][1]["status"],
            "not installed"
        );
        assert!(env_data["dependency_statuses"][1]["reason"].is_null());
    }

    // A failed recommend's row carries the failure's `Display`, its words with
    // each value written raw. The CLI escapes those values, so the two differ
    // wherever a value holds a character it escapes.
    #[test]
    fn a_failed_recommend_carries_its_failures_sentence() {
        let failure =
            OperationFailure::from(selfie::package::port::PackageError::PackagePathOccupied {
                name: "b".to_string(),
                file_path: "/p\u{200B}k/b.yml".into(),
            });
        let sentence = failure.to_string();
        let rows = event_to_json(
            &PackageEvent::RecommendFailed {
                operation_info: test_op_info(),
                recommend_name: "b".to_string(),
                error: Box::new(failure),
            },
            None,
        );

        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["type"], "recommend_failed");
        assert_eq!(rows[0]["error"], sentence.as_str());
    }

    // A recommend refused for a spec selfie will not read carries the refusal's
    // words, naming the spec and the reason it was refused.
    #[test]
    fn a_failed_recommends_unreadable_spec_keeps_its_words() {
        let rows = event_to_json(
            &PackageEvent::RecommendFailed {
                operation_info: test_op_info(),
                recommend_name: "b".to_string(),
                error: Box::new(OperationFailure::UnreadableSpec {
                    package_name: "b".to_string(),
                    reason: test_common::message("unknown field 'bogus'"),
                }),
            },
            None,
        );

        assert_eq!(
            rows[0]["error"],
            "Cannot use package `b`: unknown field 'bogus'"
        );
    }
}
