//!
//! Helps break down the pieces of running the `package install` command.
//!

use crate::{
    commands::runner::{CommandError, CommandRunner},
    config::SelfieConfig,
    package::{
        EnvironmentConfig,
        event::{
            CheckFailure, CheckResult, CheckResultData, Coverage, EventSender, Gap, NotDeployed,
            NotDeployedReason, OperationFailure, OperationResult, OperationSuccess, Settled,
            UnknownStatus,
        },
        port::PackageRepository,
        service::{InstallOptions, ProgressTracker},
    },
    parts::{Message, Parts},
};

use tokio_util::sync::CancellationToken;

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;

use super::{
    check,
    deps::{self, Installability},
    steps,
};

/// What the step that asks whether `name` is installed, before installing it,
/// is doing.
fn already_installed_step(name: &str) -> Parts<'_> {
    Parts::new()
        .text("Checking whether ")
        .name(name)
        .text(" is already installed")
}

/// How an install ended, and what a deploy after it covers.
pub(crate) struct InstallRun {
    pub(crate) result: OperationResult,
    /// The packages that ended the run installed, in the order the run settled
    /// them, then those it found installed and never came to settle. A package that
    /// failed is not among them, and a failed `result` can come with some.
    pub(crate) installed: Vec<String>,
    /// The packages the run covered that are not in `installed`.
    pub(crate) not_deployed: Vec<NotDeployed>,
}

/// Install one package with its dependencies and, unless `options` leaves them
/// out, its recommends.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_install<PR, CR>(
    package_name: &str,
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    token: &CancellationToken,
    options: &InstallOptions,
) -> InstallRun
where
    PR: PackageRepository + Sync,
    CR: CommandRunner,
{
    // Every package that settled in this run, which no later graph checks or
    // installs again. The root's graph runs first, so it reuses nothing.
    let mut settled = SettledPackages::new();
    let mut covered = Covered::default();
    let result = install_with_recommends(
        package_name,
        repo,
        config,
        command_runner,
        sender,
        progress,
        token,
        options,
        &mut settled,
        &mut covered,
    )
    .await;

    // Compared without case: a graph keeps the spelling of the spec that asked
    // for a dependency, so one package can be here under two.
    let mut named = HashSet::new();
    let installed = settled
        .into_keys()
        .chain(covered.found_installed)
        .filter(|name| named.insert(name.to_lowercase()))
        .collect();
    let not_deployed = covered
        .set_out
        .into_iter()
        .filter(|name| named.insert(name.to_lowercase()))
        .map(|package_name| NotDeployed {
            package_name,
            reason: NotDeployedReason::NotInstalled,
        })
        .collect();
    InstallRun {
        result,
        installed,
        not_deployed,
    }
}

/// The packages an install run covered, for the deploy that can follow it.
#[derive(Default)]
struct Covered {
    /// Each package the run set out to install.
    set_out: Vec<String>,
    /// Each package [`confirm_installable`] found installed. Its graph can end
    /// before the package's turn to settle, when another package is refused or fails.
    // Kept apart from the settled packages, which a later graph does not check
    // again and reports as reused.
    found_installed: Vec<String>,
}

/// Install `package_name` as [`handle_install`] does, recording in `settled` each
/// package that settles and in `covered` those a deploy after it needs to know of.
#[allow(clippy::too_many_arguments)]
async fn install_with_recommends<PR, CR>(
    package_name: &str,
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    token: &CancellationToken,
    options: &InstallOptions,
    settled: &mut SettledPackages,
    covered: &mut Covered,
) -> OperationResult
where
    PR: PackageRepository + Sync,
    CR: CommandRunner,
{
    // Step 1: Resolve dependencies (includes cycle detection)
    progress
        .next(sender, "Resolving package dependencies")
        .await;

    let dep_graph =
        match deps::resolve_dependencies(package_name, repo, config.environment(), sender).await {
            Ok(graph) => graph,
            Err(failure) => {
                // No graph names what the run would have covered, so the package
                // it was asked for stands alone.
                covered.set_out.push(package_name.to_string());
                return OperationResult::Failure(*failure);
            }
        };

    covered
        .set_out
        .extend(dep_graph.install_order.iter().cloned());

    // Update total steps: 1 (resolve) + 7 per package (fetch, env, check, get_cmd, execute, verify, complete)
    let num_packages = dep_graph.install_order.len();
    let total_steps = 1 + (7 * num_packages);
    progress.set_total_steps(total_steps);

    let mut confirmed = match confirm_installable(
        &dep_graph,
        config,
        command_runner,
        sender,
        progress,
        token,
        &mut covered.found_installed,
    )
    .await
    {
        Ok(confirmed) => confirmed,
        Err(refusal) => return OperationResult::Failure(*refusal.failure),
    };

    // Install each package in dependency order.
    // The last package is always the root (the one the user requested).
    let mut root = None;
    // Every package's gap, attached once to the root's result: only that result
    // reaches the caller, so a dependency's would otherwise be lost.
    let mut gaps = Vec::new();
    for pkg_name in &dep_graph.install_order {
        // Check for cancellation between packages
        if token.is_cancelled() {
            return OperationResult::Failure(OperationFailure::Canceled);
        }

        let installed = install_single_package(
            pkg_name,
            repo,
            config,
            command_runner,
            sender,
            progress,
            token,
            confirmed.remove(pkg_name),
            dep_graph.required_by.get(pkg_name).map(String::as_str),
        )
        .await;

        match installed {
            Ok(mut installed) => {
                // Read before the gap is taken, or an unconfirmed install would
                // be recorded as a confirmed one.
                settled.insert(pkg_name.clone(), Settled::from(&installed));
                gaps.extend(installed.gap.take());
                root = Some((pkg_name.as_str(), installed));
            }
            Err(failure) => return OperationResult::Failure(failure),
        }
    }

    // After the main install succeeds, handle recommends (soft dependencies)
    if !options.skip_recommends {
        install_recommends(
            package_name,
            &dep_graph.root_recommends,
            repo,
            config,
            command_runner,
            sender,
            token,
            settled,
            covered,
        )
        .await;
    }

    let (name, installed) = root.unwrap_or((
        package_name,
        Installed {
            was_already_installed: false,
            executable_path: None,
            gap: None,
        },
    ));
    OperationResult::Success(OperationSuccess::package_installed(
        name.to_string(),
        config.environment().to_string(),
        installed.was_already_installed,
        installed.executable_path,
        gaps,
        (progress.current_step(), progress.total_steps()).into(),
    ))
}

/// A package that its install installed, or found already installed, with the
/// gap its check left when it gave no answer.
#[derive(Debug, Clone)]
pub(super) struct Installed {
    was_already_installed: bool,
    executable_path: Option<String>,
    pub(super) gap: Option<Gap>,
}

impl From<&Installed> for Settled {
    fn from(installed: &Installed) -> Self {
        if installed.gap.is_some() {
            Settled::Unconfirmed
        } else if installed.was_already_installed {
            Settled::AlreadyInstalled
        } else {
            Settled::Installed
        }
    }
}

/// The packages that settled earlier in an install run, by name, in the order
/// they settled. Only a success is recorded, so a package that failed is tried
/// again by the next graph that needs it.
pub(super) type SettledPackages = IndexMap<String, Settled>;

/// Remove from `graph`'s install order every package in `settled`, and return
/// those packages with how each settled, in install order.
pub(super) fn drop_settled(
    graph: &mut deps::DependencyGraph,
    settled: &SettledPackages,
) -> Vec<(String, Settled)> {
    let reused = graph
        .install_order
        .iter()
        .filter_map(|name| settled.get(name).map(|how| (name.clone(), *how)))
        .collect();
    // Still a dependency order: a package is recorded only once every package
    // before it in its own graph had settled, so whatever it depends on is
    // settled too, and a subsequence of a dependency order is one.
    graph
        .install_order
        .retain(|name| !settled.contains_key(name));
    reused
}

/// A package that failed, or that cannot be installed here, and why.
pub(super) struct Refusal {
    pub(super) package: String,
    pub(super) failure: Box<OperationFailure>,
}

/// Refuse a package in `graph` that cannot be installed here, before any install
/// command runs, and run the check of each package that can be installed only by
/// already being installed.
///
/// Returns those checks' results, by package, so each package's turn reports it
/// installed without running its check again. Adds each of those packages to
/// `found_installed` as it is found, also when a later one is then refused.
///
/// # Errors
///
/// The first refusal in install order, or the refusal of a package whose check
/// does not say it is installed, naming that package.
pub(super) async fn confirm_installable<CR: CommandRunner>(
    graph: &deps::DependencyGraph,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    token: &CancellationToken,
    found_installed: &mut Vec<String>,
) -> Result<HashMap<String, CheckResultData>, Refusal> {
    let verdict = |name: &String| graph.installability.get(name);
    if let Some((name, failure)) = graph.refusals().next() {
        return Err(Refusal {
            package: name.to_string(),
            failure: Box::new(failure.clone()),
        });
    }

    // The check is the step the package's own turn would take first, taken
    // earlier rather than added, so the step count is unchanged.
    let mut confirmed = HashMap::new();
    for name in &graph.install_order {
        let refused = |failure: Box<OperationFailure>| Refusal {
            package: name.clone(),
            failure,
        };
        let Some(Installability::CheckFirst(check, otherwise)) = verdict(name) else {
            continue;
        };
        let result = check::execute_check_command(
            name,
            config.environment(),
            Some(check),
            config.package_directory(),
            command_runner,
            sender,
            progress,
            already_installed_step(name),
            token,
        )
        .await
        .map_err(|err| refused(Box::new(err.into())))?;
        // A check that ran and said "not installed" leaves no way to install the
        // package. One that could not answer says why, so the user is not sent to
        // write an install command when the fix is elsewhere.
        match &result.result {
            CheckResult::Success { .. } => {}
            CheckResult::CouldNotRun(failure) => {
                return Err(refused(Box::new(OperationFailure::from(failure))));
            }
            CheckResult::Failed { .. } | CheckResult::NoCheckCommand => {
                return Err(refused(otherwise.clone()));
            }
        }
        found_installed.push(name.clone());
        confirmed.insert(name.clone(), result);
    }
    Ok(confirmed)
}

/// Install a single package (without dependency resolution).
///
/// `pre_checked` is the result of the package's check when it already ran, in
/// which case it is not run again.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::result_large_err)] // OperationFailure is the standard error type across the service layer
pub(super) async fn install_single_package<PR, CR>(
    package_name: &str,
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    token: &CancellationToken,
    pre_checked: Option<CheckResultData>,
    required_by: Option<&str>,
) -> Result<Installed, OperationFailure>
where
    PR: PackageRepository,
    CR: CommandRunner,
{
    // Fetch package
    let package_blob = match steps::fetch_package(repo, package_name, sender, progress).await {
        Ok(pkg) => pkg,
        Err(err) => {
            return Err(err.into());
        }
    };

    // Find environment configuration
    let env_config = match get_environment_config(
        package_name,
        &package_blob,
        config.environment(),
        sender,
        progress,
    )
    .await
    {
        Ok(config) => config,
        Err(failure) => return Err(*failure),
    };

    // Check if package is already installed. A check that could not start,
    // because nothing can start in the package directory or the operation was
    // canceled, ends the install here, rather than as a warning followed by
    // the same failure from the install.
    let pre_install_check = match pre_checked {
        Some(check) => check,
        None => match check::execute_check_command(
            package_name,
            config.environment(),
            env_config.check(),
            config.package_directory(),
            command_runner,
            sender,
            progress,
            already_installed_step(package_name),
            token,
        )
        .await
        {
            Ok(check) => check,
            Err(err) => return Err(err.into()),
        },
    };

    // If package is already installed, exit early
    if let Some(installed) = handle_already_installed_package(
        package_name,
        &pre_install_check,
        command_runner,
        sender,
        progress,
        config,
        token,
    )
    .await
    {
        return Ok(installed);
    }

    // Log that we're proceeding with installation
    log_proceeding_with_installation(package_name, &pre_install_check, sender).await;

    // Get install command
    let Ok(install_cmd) = steps::get_command(
        env_config,
        "install",
        EnvironmentConfig::install,
        sender,
        progress,
    )
    .await
    else {
        // Resolution refuses a blank install before any package installs, so this
        // is reached only if the spec changed in between.
        return Err(OperationFailure::no_install_command(
            package_name.to_string(),
            config.environment().to_string(),
            package_blob.package.path().clone(),
            Vec::new(),
            None,
        ));
    };

    // Execute installation and verification
    let context = InstallationContext {
        package_name,
        install_cmd,
        env_config,
        config,
        pre_install_check: &pre_install_check,
        post_install_note: package_blob.package.post_install_note(),
        required_by,
    };

    execute_installation_and_verification(context, command_runner, sender, progress, token).await
}

async fn handle_already_installed_package<CR>(
    package_name: &str,
    pre_install_check: &CheckResultData,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    config: &SelfieConfig,
    token: &CancellationToken,
) -> Option<Installed>
where
    CR: CommandRunner,
{
    if matches!(pre_install_check.result, CheckResult::Success { .. }) {
        sender
            .send_debug(format!("Package '{package_name}' is already installed"))
            .await;

        // Reduce total steps by 4 (get_cmd, execute, verify, complete) since
        // we're skipping the actual installation for this package.
        progress.reduce_total_steps(4);

        let executable_path = find_executable_path(
            package_name,
            config.package_directory(),
            command_runner,
            sender,
            token,
        )
        .await;

        return Some(Installed {
            was_already_installed: true,
            executable_path,
            gap: None,
        });
    }
    None
}

async fn find_executable_path<CR>(
    package_name: &str,
    package_dir: &std::path::Path,
    command_runner: &CR,
    sender: &EventSender,
    token: &CancellationToken,
) -> Option<String>
where
    CR: CommandRunner,
{
    // A name no shell word can carry names no executable either.
    let finder_command = format!("which {}", crate::fs::shell_word(package_name)?);

    // In the package directory, which the install has just run in. The runner
    // has no way to run a command where selfie was started without entering it
    // again, and selfie's own directory may be one it cannot enter.
    match command_runner
        .execute(&finder_command, package_dir, token)
        .await
    {
        Ok(output) if output.is_success() && !output.stdout_str().trim().is_empty() => {
            let executable_path = output.stdout_str().trim().to_string();
            sender
                .send_debug(format!("Found executable at: {executable_path}"))
                .await;
            Some(executable_path.to_string())
        }
        Ok(_) => {
            sender
                .send_debug(format!(
                    "No executable named '{package_name}' found in PATH"
                ))
                .await;
            None
        }
        // No path rather than a guessed one. This covers the command failing to
        // run *and* its output failing to read part-way through — the latter
        // would otherwise hand back a truncated path that either fails to
        // resolve or, worse, names a different binary than the command found.
        // Rendered with `Display`: `Debug` would print whatever fields a future
        // `CommandError` variant adds.
        Err(err) => {
            sender
                .send_debug(format!(
                    "Could not determine the path of '{package_name}': {err}"
                ))
                .await;
            None
        }
    }
}

async fn log_proceeding_with_installation(
    package_name: &str,
    pre_install_check: &CheckResultData,
    sender: &EventSender,
) {
    match pre_install_check.result {
        CheckResult::Failed { .. } => {
            sender
                .send_debug(format!(
                    "Package '{package_name}' is not installed, proceeding with installation"
                ))
                .await;
        }
        CheckResult::NoCheckCommand => {
            sender
                .send_debug("No check command defined, proceeding with installation")
                .await;
        }
        CheckResult::CouldNotRun(_) => {
            sender
                .send_warning("Check command failed, but proceeding with installation anyway")
                .await;
        }
        CheckResult::Success { .. } => {
            // Already handled in handle_already_installed_package
        }
    }
}

struct InstallationContext<'a> {
    package_name: &'a str,
    install_cmd: &'a str,
    env_config: &'a EnvironmentConfig,
    config: &'a SelfieConfig,
    pre_install_check: &'a CheckResultData,
    post_install_note: Option<&'a str>,
    required_by: Option<&'a str>,
}

#[allow(clippy::result_large_err)] // OperationFailure is the standard error type across the service layer
async fn execute_installation_and_verification<CR>(
    context: InstallationContext<'_>,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    token: &CancellationToken,
) -> Result<Installed, OperationFailure>
where
    CR: CommandRunner,
{
    // Execute install command with streaming output
    let install_output = match steps::execute_command_streaming(
        command_runner,
        context.package_name,
        context.install_cmd,
        "install",
        context.config,
        sender,
        progress,
        token,
    )
    .await
    {
        Ok(output) => output,
        Err(err) => return Err(err.into()),
    };

    if !install_output.is_success() {
        sender
            .send_warning(Message::from(
                Parts::new()
                    .text("Package '")
                    .name(context.package_name)
                    .text("' installation command failed"),
            ))
            .await;
        // Both pipes ride the failure, bounded, for an adapter that did not show
        // the command's output as it ran. A timeout carries them too, through
        // the streaming step's own failure. The CLI reprints the stderr tail with
        // the error and leaves stdout to the step's own tail.
        return Err(OperationFailure::command_failed(
            context.install_cmd.to_string(),
            &install_output,
        ));
    }

    // The post-install check decides the install by ADR 0010's table: one that
    // says not installed, or that never ran, fails it; one that started and gave
    // no answer leaves it unconfirmed, a gap. A check that could not start in
    // the package directory, or was canceled, arrives as the error instead, and
    // keeps that error's own failure and wording.
    let gap = match verify_installation(&context, command_runner, sender, progress, token).await {
        Ok(AfterInstall::Confirmed) => None,
        Ok(AfterInstall::Unconfirmed(gap)) => Some(gap),
        Ok(AfterInstall::NotInstalled { exit_code }) => {
            return Err(OperationFailure::not_installed_after_install(
                context.package_name.to_string(),
                context.env_config.check().unwrap_or_default().to_string(),
                exit_code,
                context.required_by.map(str::to_string),
                &install_output,
            ));
        }
        Ok(AfterInstall::Failed(failure)) => {
            return Err(OperationFailure::from(&failure));
        }
        Err(err) => return Err(err.into()),
    };

    let executable_path = find_executable_path(
        context.package_name,
        context.config.package_directory(),
        command_runner,
        sender,
        token,
    )
    .await;

    // Emit post-install note if this was a fresh install and the package has one
    if !matches!(
        context.pre_install_check.result,
        CheckResult::Success { .. }
    ) && let Some(note) = context.post_install_note
    {
        sender
            .send_post_install_note(context.package_name, note)
            .await;
    }

    // Final step: Report success
    progress
        .next(sender, "Package installation completed")
        .await;

    Ok(Installed {
        was_already_installed: false,
        executable_path,
        gap,
    })
}

async fn get_environment_config<'a>(
    package_name: &str,
    package_blob: &'a crate::package::GetPackage,
    current_env: &str,
    sender: &EventSender,
    progress: &mut ProgressTracker,
) -> Result<&'a EnvironmentConfig, Box<OperationFailure>> {
    progress.next(sender, "Checking package environment").await;

    // Get environment configuration
    let Some(env_config) = package_blob.package.environments().get(current_env) else {
        return Err(Box::new(
            steps::missing_environment(package_name, package_blob, current_env).into(),
        ));
    };

    sender
        .send_debug(format!(
            "Found environment configuration for '{current_env}'"
        ))
        .await;
    Ok(env_config)
}

/// Run the post-install check and report its verdict.
///
/// # Errors
///
/// The [`CommandError`] that kept the check from starting when nothing can run
/// in the package directory: it cannot be entered, the shell cannot start, or
/// the install was canceled.
async fn verify_installation<CR>(
    context: &InstallationContext<'_>,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    token: &CancellationToken,
) -> Result<AfterInstall, CommandError>
where
    CR: CommandRunner,
{
    if context.pre_install_check.check_command.is_some() {
        let post_install_check = check::execute_check_command(
            context.package_name,
            context.config.environment(),
            context.env_config.check(),
            context.config.package_directory(),
            command_runner,
            sender,
            progress,
            Parts::new()
                .text("Verifying the installation of ")
                .name(context.package_name),
            token,
        )
        .await?;

        return Ok(after_install(
            &post_install_check.result,
            context.package_name,
        ));
    } else {
        progress
            .next(
                sender,
                "Skipping installation verification (no check command)",
            )
            .await;
    }
    Ok(AfterInstall::Confirmed)
}

/// What a package's check, run right after its install command succeeded,
/// says about the install (ADR 0010 §3).
#[derive(Debug, Clone)]
enum AfterInstall {
    /// It exited 0, or there is no check to run.
    Confirmed,
    /// It exited non-zero: the package is still not installed.
    NotInstalled { exit_code: Option<i32> },
    /// It started and gave no answer, timing out or leaving its result
    /// unreadable, so the install may have worked: a gap.
    Unconfirmed(Gap),
    /// It could not answer at all: it could not start, its working directory
    /// was unusable, it was canceled, or selfie failed running it. The install
    /// fails with this.
    Failed(CheckFailure),
}

/// Decide the install by its post-install check's `result` for
/// `package_name`.
fn after_install(result: &CheckResult, package_name: &str) -> AfterInstall {
    let failure = match result {
        CheckResult::Success { .. } | CheckResult::NoCheckCommand => {
            return AfterInstall::Confirmed;
        }
        CheckResult::Failed { exit_code, .. } => {
            return AfterInstall::NotInstalled {
                exit_code: *exit_code,
            };
        }
        CheckResult::CouldNotRun(failure) => failure,
    };
    // ADR 0010 §3 departs from coverage() here. A check that could not start,
    // or whose working directory is unusable, leaves a listed package
    // unanswered, but fails an install, whose own verification could not run
    // where the install ran. A canceled check fails it too; a canceled run ends
    // Canceled through the stream, so that verdict never decides an exit.
    match failure {
        CheckFailure::CouldNotStart { .. }
        | CheckFailure::WorkingDirectoryUnusable(_)
        | CheckFailure::Canceled { .. } => return AfterInstall::Failed(failure.clone()),
        CheckFailure::TimedOut(_)
        | CheckFailure::InputRequired { .. }
        | CheckFailure::ResultUnreadable { .. }
        | CheckFailure::Internal(_) => {}
    }
    // Everywhere else the install follows coverage(): an unanswered check
    // leaves it unconfirmed, and an error in selfie fails it.
    match Gap::new(package_name, UnknownStatus::CheckFailed(failure.clone())) {
        Some(gap) if gap.coverage() == Coverage::Unanswered => AfterInstall::Unconfirmed(gap),
        Some(_) | None => AfterInstall::Failed(failure.clone()),
    }
}

/// Install recommended (soft) dependencies for a package.
///
/// Recommends are one-level deep only — we do NOT follow recommends of recommends.
/// Each recommend's hard dependencies ARE resolved and installed.
/// Recommends install one at a time, in the order listed.
/// Failures are emitted as `RecommendFailed` events but never propagate to the parent result.
/// When a cancel leaves recommends untried, one `RecommendsUntried` event names
/// them all.
///
/// `recommends` must be the root package's list for `config.environment()`, as
/// `DependencyGraph::root_recommends` holds it.
#[allow(clippy::too_many_arguments)]
async fn install_recommends<PR, CR>(
    package_name: &str,
    recommends: &[String],
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    token: &CancellationToken,
    settled: &mut SettledPackages,
    covered: &mut Covered,
) where
    PR: PackageRepository + Sync,
    CR: CommandRunner,
{
    if recommends.is_empty() {
        return;
    }

    sender
        .send_debug(format!(
            "Package '{package_name}' recommends: {recommends:?}"
        ))
        .await;

    // One at a time, in the order listed. Two recommends' installs at once can
    // contend for a package manager's lock, and the loser would be reported
    // failed for a lock rather than for anything it ran.
    //
    // Once canceled, every recommend not yet started returns at once without
    // trying. All of them are named, so a canceled install never reads as one
    // that tried every recommend.
    let mut untried: Vec<String> = Vec::new();
    for asked in recommends {
        // Each goes by its file's name in everything reported about it, and one with
        // no spec to read by the name it was asked for.
        let name = match repo.get_package(asked) {
            Ok(package) => deps::file_name_of(&package.package, asked),
            Err(_) => asked.clone(),
        };
        let tried = install_recommend_in_bulk(
            &name,
            repo,
            config,
            command_runner,
            sender,
            token,
            settled,
            covered,
        )
        .await;
        if !tried {
            untried.push(name);
        }
    }

    if !untried.is_empty() {
        sender.send_recommends_untried(untried).await;
    }
}

/// Install a single recommend within a bulk operation, and say whether it was
/// tried: `false` when a cancel came before it started, or before it installed
/// the next of its packages.
///
/// A tried recommend emits started, then succeeded or failed; one the cancel
/// stopped part way emits only started. Failures are reported but never
/// propagate — recommends are soft dependencies.
#[allow(clippy::too_many_arguments)]
async fn install_recommend_in_bulk<PR, CR>(
    recommend_name: &str,
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    token: &CancellationToken,
    settled: &mut SettledPackages,
    covered: &mut Covered,
) -> bool
where
    PR: PackageRepository + Sync,
    CR: CommandRunner,
{
    if token.is_cancelled() {
        return false;
    }

    sender.send_recommend_started(recommend_name).await;

    // Each recommend gets its own progress tracker, whose total its graph sets.
    let mut rec_progress = ProgressTracker::new(0);

    match install_single_recommend(
        recommend_name,
        repo,
        config,
        command_runner,
        sender,
        &mut rec_progress,
        token,
        settled,
        covered,
    )
    .await
    {
        Ok(()) => {
            sender.send_recommend_succeeded(recommend_name).await;
        }
        // Stopped between its packages, so nothing of it failed: it is named
        // with the untried ones.
        Err(RecommendError::Interrupted) => return false,
        // Everything else is a failure, decided by what happened and never by
        // the token: a command that failed, one the cancel interrupted, and one
        // the cancel stopped just before it spawned, which the runner reports
        // the same way as an interrupted one.
        Err(RecommendError::Failed(error)) => {
            sender.send_recommend_failed(recommend_name, error).await;
        }
    }
    true
}

/// Why a recommend was not installed.
enum RecommendError {
    /// A cancel came before it installed the next of its packages.
    Interrupted,
    /// Resolving or installing one of its packages failed.
    // Boxed because a failure is large for an error every `?` here returns, and
    // resolution hands it back boxed already.
    Failed(Box<OperationFailure>),
}

/// Try to install a single recommended package (with its hard dependencies).
#[allow(clippy::too_many_arguments)]
async fn install_single_recommend<PR, CR>(
    recommend_name: &str,
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    token: &CancellationToken,
    settled: &mut SettledPackages,
    covered: &mut Covered,
) -> Result<(), RecommendError>
where
    PR: PackageRepository + Sync,
    CR: CommandRunner,
{
    // Resolve hard dependencies for this recommend
    let mut dep_graph =
        deps::resolve_dependencies(recommend_name, repo, config.environment(), sender)
            .await
            .map_err(|failure| {
                covered.set_out.push(recommend_name.to_string());
                RecommendError::Failed(failure)
            })?;
    covered
        .set_out
        .extend(dep_graph.install_order.iter().cloned());
    // A package that settled earlier in the run is neither refused, checked,
    // counted nor installed again here. Its outcome, gap included, was
    // reported under the graph that settled it.
    let reused = drop_settled(&mut dep_graph, settled);
    // 7 per package (fetch, env, check, get_cmd, execute, verify, complete).
    // Resolution takes no step here.
    progress.set_total_steps(7 * dep_graph.install_order.len());
    // A recommend that cannot be installed is refused before its dependencies
    // install, exactly as the package that recommends it would be.
    let mut confirmed = confirm_installable(
        &dep_graph,
        config,
        command_runner,
        sender,
        progress,
        token,
        &mut covered.found_installed,
    )
    .await
    .map_err(|refusal| RecommendError::Failed(refusal.failure))?;
    // Only now, since a refused recommend reused nothing.
    for (name, how) in reused {
        sender.send_settled_earlier(name, recommend_name, how).await;
    }

    // Install each package in dependency order
    for pkg_name in &dep_graph.install_order {
        if token.is_cancelled() {
            return Err(RecommendError::Interrupted);
        }

        let installed = install_single_package(
            pkg_name,
            repo,
            config,
            command_runner,
            sender,
            progress,
            token,
            confirmed.remove(pkg_name),
            dep_graph.required_by.get(pkg_name).map(String::as_str),
        )
        .await
        .map_err(|failure| RecommendError::Failed(Box::new(failure)))?;
        settled.insert(pkg_name.clone(), Settled::from(&installed));

        // A recommend leaves the run clean whatever happens to it, so a check
        // that gave no answer for it, or for one of its own dependencies, is a
        // warning, never one of the run's gaps.
        if let Some(gap) = installed.gap {
            let whose = if gap.package_name() == dep_graph.root {
                Parts::new()
                    .text("Recommended package '")
                    .name(recommend_name)
                    .text("'")
            } else {
                Parts::new()
                    .text("'")
                    .name(gap.package_name())
                    .text("', a dependency of recommended package '")
                    .name(recommend_name)
                    .text("',")
            };
            // Only a check that ran after the install leaves a gap here. Its
            // failure's parts name the check command and its directory.
            sender
                .send_warning(Message::from(
                    whose
                        .text(" installed, but its check gave no answer: ")
                        .append(crate::parts::Composed::parts(gap.reason())),
                ))
                .await;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each way a post-install check can end decides the install by ADR 0010's
    // table: confirmed, not installed, unconfirmed with a gap, or failed.
    #[test]
    fn after_install_decides_the_install_table() {
        let verdict = |result: &CheckResult| match after_install(result, "p") {
            AfterInstall::Confirmed => "confirmed",
            AfterInstall::NotInstalled { .. } => "not installed",
            AfterInstall::Unconfirmed(gap) => {
                assert_eq!(gap.package_name(), "p");
                "unconfirmed"
            }
            AfterInstall::Failed(_) => "failed",
        };
        let ran = [
            (
                CheckResult::Success {
                    stdout: crate::commands::BoundedText::bound(b""),
                    stderr: crate::commands::BoundedText::bound(b""),
                },
                "confirmed",
            ),
            (CheckResult::NoCheckCommand, "confirmed"),
            (
                CheckResult::Failed {
                    stdout: crate::commands::BoundedText::bound(b""),
                    stderr: crate::commands::BoundedText::bound(b""),
                    exit_code: Some(1),
                },
                "not installed",
            ),
        ];
        // In `every_check_failure`'s order.
        let gave_none = [
            "unconfirmed",
            "failed",
            "failed",
            "unconfirmed",
            "failed",
            "failed",
        ];
        let gave_none = crate::package::event::every_check_failure()
            .into_iter()
            .map(CheckResult::CouldNotRun)
            .zip(gave_none);

        for (result, expected) in ran.into_iter().chain(gave_none) {
            assert_eq!(verdict(&result), expected, "{result:?}");
        }
    }
}
