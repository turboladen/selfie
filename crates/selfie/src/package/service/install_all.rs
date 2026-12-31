//! Runs `package install --all`: installs every package in the environment
//! whose check says it is not installed.

use std::collections::HashSet;

use tokio_util::sync::CancellationToken;

use crate::{
    commands::runner::CommandRunner,
    config::SelfieConfig,
    package::{
        event::{
            BulkOutcome, EnvironmentStatus, EventSender, Gap, ListCounts, OperationFailure,
            OperationResult, OperationSuccess, RefusedSpec, Settled, UnknownStatus,
        },
        port::PackageRepository,
        service::ProgressTracker,
    },
};

use super::{
    deps::{self, DependencyGraph, Installability},
    install::{self, Refusal},
    list,
    run_record::RunRecord,
};

/// Install every package in the environment whose check says it is not
/// installed, each with its dependencies first, or with `dry_run` report what
/// that would install.
///
/// One package's failure does not stop the others. A package is tried at most
/// once, so one that needs a failed package is not tried. Recommends are not
/// followed. What the run learns of each package goes in `record`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_install_all<PR, CR>(
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    dry_run: bool,
    token: &CancellationToken,
    record: &mut RunRecord,
) -> OperationResult
where
    PR: PackageRepository + Sync,
    CR: CommandRunner + Clone + 'static,
{
    let scan = match list::scan_packages(
        repo,
        config,
        command_runner,
        sender,
        progress,
        None,
        token,
    )
    .await
    {
        Ok(scan) => scan,
        Err(failure) => return OperationResult::Failure(*failure),
    };

    // A spec with no entry for this environment, or one refused whole, makes no
    // package part of the run.
    if !scan.environment_stats.is_empty() || !scan.refused.is_empty() {
        record.read_a_spec();
    }

    // Named by its file, as everything else in the run is. The `name:` field can be
    // another package's.
    let scan_gaps: Vec<(&str, Gap)> = scan
        .packages
        .iter()
        .filter_map(|package| {
            let gap = package.item.status.gap(&package.spec_name)?;
            Some((package.spec_name.as_str(), gap))
        })
        .collect();
    let refused: Vec<RefusedSpec> = scan
        .refused
        .iter()
        .cloned()
        .map(RefusedSpec::named_by_file)
        .collect();
    let unusable_gaps = list::listing_gaps([], &scan.invalid, &refused, config.package_directory());
    let named = |wanted: fn(&EnvironmentStatus) -> bool| {
        scan.packages
            .iter()
            .filter(move |package| wanted(&package.item.status))
            .map(|package| package.spec_name.clone())
    };
    let targets: Vec<String> =
        named(|status| matches!(status, EnvironmentStatus::NotInstalled { .. })).collect();
    let mut no_check: Vec<String> = named(|status| {
        matches!(
            status,
            EnvironmentStatus::Unknown(UnknownStatus::NoCheckCommand)
        )
    })
    .collect();
    let counts = ListCounts::of(scan.packages.iter().map(|package| &package.item));

    // What the scan found installed is neither checked again nor asked whether it
    // can be installed.
    for name in named(|status| matches!(status, EnvironmentStatus::Installed)) {
        record.settled(&name, Settled::AlreadyInstalled);
    }
    for name in &targets {
        record.covered(name);
    }
    for name in &no_check {
        record.no_check_command(name);
    }
    for (name, _) in &scan_gaps {
        record.no_check_answer(name);
    }

    let mut run = Run {
        repo,
        config,
        command_runner,
        sender,
        token,
        dry_run,
        targets: targets.iter().cloned().collect(),
        record,
        installed: Vec::new(),
        dependencies: Vec::new(),
        failed: Vec::new(),
        not_tried: Vec::new(),
        gaps: Vec::new(),
    };
    for name in &targets {
        if token.is_cancelled() {
            return OperationResult::Failure(OperationFailure::Canceled);
        }
        run.package(name).await;
    }
    // A cancel that lands in the last package leaves no later turn to see it.
    if token.is_cancelled() {
        return OperationResult::Failure(OperationFailure::Canceled);
    }

    // A package left out of the targets can still be reached as a dependency, and
    // what became of it then replaces what the scan said. A dry run runs no check
    // after the scan, so what the scan could not answer stays unanswered.
    no_check.retain(|name| !run.record.is_answered(name));
    let gaps = scan_gaps
        .into_iter()
        .filter(|(spec_name, _)| dry_run || !run.record.is_answered(spec_name))
        .map(|(_, gap)| gap)
        .chain(unusable_gaps)
        .chain(run.gaps)
        .collect();

    OperationResult::Success(OperationSuccess::AllPackagesInstalled {
        dry_run,
        counts,
        installed: run.installed,
        dependencies: run.dependencies,
        failed: run.failed,
        not_tried: run.not_tried,
        no_check,
        gaps,
        environment: config.environment().to_string(),
        steps_completed: (progress.current_step(), progress.total_steps()).into(),
    })
}

/// A bulk install under way, with what became of each package so far.
struct Run<'a, PR, CR> {
    repo: &'a PR,
    config: &'a SelfieConfig,
    command_runner: &'a CR,
    sender: &'a EventSender,
    token: &'a CancellationToken,
    dry_run: bool,
    /// The packages the scan found not installed.
    targets: HashSet<String>,
    /// What the run knows of each package. A dry run records as installed what it
    /// has reported it would install.
    record: &'a mut RunRecord,
    installed: Vec<String>,
    dependencies: Vec<String>,
    failed: Vec<String>,
    not_tried: Vec<String>,
    gaps: Vec<Gap>,
}

impl<PR, CR> Run<'_, PR, CR>
where
    PR: PackageRepository + Sync,
    CR: CommandRunner,
{
    /// Install `target` with its dependencies, unless it was already reached as
    /// an earlier package's dependency.
    async fn package(&mut self, target: &str) {
        if self.record.how_settled(target).is_some() || self.record.failure_behind(target).is_some()
        {
            return;
        }
        let mut graph = match deps::resolve_for_run(
            target,
            self.repo,
            self.config.environment(),
            self.sender,
            self.record,
        )
        .await
        {
            Ok(graph) => graph,
            Err(failure) => return self.fail(target, failure).await,
        };
        // A package that failed is never tried again in a bulk run, unlike in
        // one package's install. Most packages share a few dependencies, such
        // as a package manager, and a failing one would run its installer once
        // for every package that needs it.
        if let Some(cause) = graph
            .install_order
            .iter()
            .find_map(|name| self.record.failure_behind(name))
            .map(str::to_string)
        {
            return self.leave_untried(target, cause).await;
        }
        install::drop_settled(&mut graph, self.record);

        let failure = if self.dry_run {
            self.plan(&graph).await
        } else {
            self.install(&graph).await
        };
        let Err(Refusal { package, failure }) = failure else {
            return;
        };
        // The cancel, not the package, is what stopped it.
        if self.token.is_cancelled() {
            return;
        }
        let of_target = package == target;
        self.fail(&package, failure).await;
        if !of_target {
            self.leave_untried(target, package).await;
        }
    }

    /// Report each package in `graph` a real run would install.
    ///
    /// # Errors
    ///
    /// The first package that cannot be installed, before any is reported.
    async fn plan(&mut self, graph: &DependencyGraph) -> Result<(), Refusal> {
        for name in &graph.install_order {
            let failure = match graph.installability.get(name) {
                Some(Installability::Refused(failure)) => failure,
                // Only its check could allow it, by saying it is installed, and
                // the scan ran that check. What the scan found installed has
                // already left the graph.
                Some(Installability::CheckFirst(_, failure)) => failure,
                _ => continue,
            };
            return Err(Refusal {
                package: name.clone(),
                failure: failure.clone(),
            });
        }
        for name in &graph.install_order {
            self.record.settled(name, Settled::Installed);
            let required_by = if self.targets.contains(name) {
                self.installed.push(name.clone());
                None
            } else {
                self.dependencies.push(name.clone());
                graph.required_by.get(name).cloned()
            };
            self.sender.send_install_planned(name, required_by).await;
        }
        Ok(())
    }

    /// Install every package in `graph`, in order.
    ///
    /// # Errors
    ///
    /// The first package that failed, or that cannot be installed.
    async fn install(&mut self, graph: &DependencyGraph) -> Result<(), Refusal> {
        // 7 per package (fetch, env, check, get_cmd, execute, verify, complete).
        let mut progress = ProgressTracker::new(7 * graph.install_order.len());
        let mut confirmed = install::confirm_installable(
            graph,
            self.config,
            self.command_runner,
            self.sender,
            &mut progress,
            self.token,
            self.record,
        )
        .await?;
        for name in &graph.install_order {
            if self.token.is_cancelled() {
                return Ok(());
            }
            let mut installed = install::install_single_package(
                name,
                self.repo,
                self.config,
                self.command_runner,
                self.sender,
                &mut progress,
                self.token,
                confirmed.remove(name),
                graph.required_by.get(name).map(String::as_str),
            )
            .await
            .map_err(|failure| Refusal {
                package: name.clone(),
                failure: Box::new(failure),
            })?;
            // Read before the gap is taken, or an unconfirmed install would be
            // recorded as a confirmed one.
            let how = Settled::from(&installed);
            self.gaps.extend(installed.gap.take());
            self.record.settled(name, how);
            if self.targets.contains(name) {
                self.installed.push(name.clone());
            } else if how == Settled::AlreadyInstalled {
                // Nothing happened to a package the run was not asked about.
                continue;
            } else {
                self.dependencies.push(name.clone());
            }
            self.sender
                .send_bulk_install_outcome(name, BulkOutcome::Settled(how))
                .await;
        }
        Ok(())
    }

    async fn fail(&mut self, name: &str, failure: Box<OperationFailure>) {
        self.record.not_installed(name, name);
        self.failed.push(name.to_string());
        self.sender
            .send_bulk_install_outcome(name, BulkOutcome::Failed(failure))
            .await;
    }

    async fn leave_untried(&mut self, name: &str, needs: String) {
        self.record.not_installed(name, &needs);
        self.not_tried.push(name.to_string());
        self.sender
            .send_bulk_install_outcome(name, BulkOutcome::NotTried { needs })
            .await;
    }
}
