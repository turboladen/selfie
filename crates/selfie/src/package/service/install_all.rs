//! Runs `package install --all`: installs every package in the environment
//! whose check says it is not installed.

use std::collections::{HashMap, HashSet};

use tokio_util::sync::CancellationToken;

use crate::{
    commands::runner::CommandRunner,
    config::SelfieConfig,
    package::{
        event::{
            BulkOutcome, EnvironmentStatus, EventSender, Gap, ListCounts, NotDeployed,
            NotDeployedReason, OperationFailure, OperationResult, OperationSuccess, Settled,
            UnknownStatus,
        },
        port::PackageRepository,
        service::ProgressTracker,
    },
};

use super::{
    deps::{self, DependencyGraph, Installability},
    install::{self, InstallRun, Refusal, SettledPackages},
    list,
};

/// Install every package in the environment whose check says it is not
/// installed, each with its dependencies first, or with `dry_run` report what
/// that would install.
///
/// One package's failure does not stop the others. A package is tried at most
/// once, so one that needs a failed package is not tried. Recommends are not
/// followed.
pub(super) async fn handle_install_all<PR, CR>(
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    dry_run: bool,
    token: &CancellationToken,
) -> InstallRun
where
    PR: PackageRepository + Sync,
    CR: CommandRunner + Clone + 'static,
{
    let stopped = |failure| InstallRun {
        result: OperationResult::Failure(failure),
        installed: Vec::new(),
        not_deployed: Vec::new(),
    };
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
        Err(failure) => return stopped(*failure),
    };

    // Kept with the name each spec is looked up by. A gap names the package's
    // `name:` field, which can be another package's.
    let scan_gaps: Vec<(&str, Gap)> = scan
        .packages
        .iter()
        .filter_map(|package| {
            let gap = package.item.status.gap(&package.item.name)?;
            Some((package.spec_name.as_str(), gap))
        })
        .collect();
    let unusable_gaps =
        list::listing_gaps([], &scan.invalid, &scan.refused, config.package_directory());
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

    let mut run = Run {
        repo,
        config,
        command_runner,
        sender,
        token,
        dry_run,
        targets: targets.iter().cloned().collect(),
        spellings: scan
            .packages
            .iter()
            .map(|package| (package.spec_name.to_lowercase(), package.spec_name.clone()))
            .collect(),
        // What the scan found installed is neither checked again nor asked
        // whether it can be installed.
        settled: named(|status| matches!(status, EnvironmentStatus::Installed))
            .map(|name| (name, Settled::AlreadyInstalled))
            .collect(),
        unsettled: HashMap::new(),
        installed: Vec::new(),
        dependencies: Vec::new(),
        failed: Vec::new(),
        not_tried: Vec::new(),
        gaps: Vec::new(),
    };
    for name in &targets {
        if token.is_cancelled() {
            return stopped(OperationFailure::Canceled);
        }
        run.package(name).await;
    }
    // A cancel that lands in the last package leaves no later turn to see it.
    if token.is_cancelled() {
        return stopped(OperationFailure::Canceled);
    }

    // A package left out of the targets can still install as a dependency, and
    // its outcome then replaces what the scan said. A dry run runs no check
    // after the scan, so what the scan could not answer stays unanswered.
    let reached = |name: &str| run.settled.contains_key(name) || run.unsettled.contains_key(name);
    no_check.retain(|name| !reached(name));
    let left_out = |names: &mut dyn Iterator<Item = &str>, reason| {
        names
            .map(|name| NotDeployed {
                package_name: name.to_string(),
                reason,
            })
            .collect::<Vec<_>>()
    };
    let not_deployed = [
        left_out(
            &mut run.failed.iter().chain(&run.not_tried).map(String::as_str),
            NotDeployedReason::NotInstalled,
        ),
        left_out(
            &mut no_check.iter().map(String::as_str),
            NotDeployedReason::NoCheckCommand,
        ),
        left_out(
            &mut scan_gaps
                .iter()
                .map(|(name, _)| *name)
                .filter(|name| !reached(name)),
            NotDeployedReason::NoCheckAnswer,
        ),
    ]
    .concat();
    let gaps = scan_gaps
        .into_iter()
        .filter(|(spec_name, _)| dry_run || !reached(spec_name))
        .map(|(_, gap)| gap)
        .chain(unusable_gaps)
        .chain(run.gaps)
        .collect();

    let result = OperationResult::Success(OperationSuccess::AllPackagesInstalled {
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
    });
    InstallRun {
        result,
        installed: run.settled.into_keys().collect(),
        not_deployed,
    }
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
    /// Each package's name as its file spells it, by that name in lower case.
    spellings: HashMap<String, String>,
    /// Packages no later package's graph checks or installs again. A dry run
    /// records here what it has reported it would install.
    settled: SettledPackages,
    /// Packages that failed or were not tried, each with the package that
    /// failed: itself, or the one it needs.
    unsettled: HashMap<String, String>,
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
        if self.settled.contains_key(target) || self.unsettled.contains_key(target) {
            return;
        }
        let mut graph = match deps::resolve_dependencies(
            target,
            self.repo,
            self.config.environment(),
            self.sender,
        )
        .await
        {
            Ok(graph) => graph,
            Err(failure) => return self.fail(target, failure).await,
        };
        self.respell(&mut graph);
        // A package that failed is never tried again in a bulk run, unlike in
        // one package's install. Most packages share a few dependencies, such
        // as a package manager, and a failing one would run its installer once
        // for every package that needs it.
        if let Some(cause) = graph
            .install_order
            .iter()
            .find_map(|name| self.unsettled.get(name))
            .cloned()
        {
            return self.leave_untried(target, cause).await;
        }
        install::drop_settled(&mut graph, &self.settled);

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

    /// Name each package in `graph` as its file spells it, once.
    // A dependency is looked up without regard to case, and the graph keeps
    // the spelling of the spec that asked for it. Every record of the run is by
    // name, so two spellings of one package would be two packages to it.
    fn respell(&self, graph: &mut DependencyGraph) {
        let spelled = |name: String| {
            self.spellings
                .get(&name.to_lowercase())
                .cloned()
                .unwrap_or(name)
        };
        let mut seen = HashSet::new();
        graph.install_order = std::mem::take(&mut graph.install_order)
            .into_iter()
            .map(spelled)
            .filter(|name| seen.insert(name.clone()))
            .collect();
        graph.installability = std::mem::take(&mut graph.installability)
            .into_iter()
            .map(|(name, verdict)| (spelled(name), verdict))
            .collect();
        graph.required_by = std::mem::take(&mut graph.required_by)
            .into_iter()
            .map(|(name, by)| (spelled(name), spelled(by)))
            .collect();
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
            self.settled.insert(name.clone(), Settled::Installed);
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
            // Not used. The scan ran each of these checks: one it found installed
            // has left the graph, one it did not is a target with its own turn, and
            // one that gave it no answer is in the result as that.
            &mut Vec::new(),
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
            self.settled.insert(name.clone(), how);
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
        self.unsettled.insert(name.to_string(), name.to_string());
        self.failed.push(name.to_string());
        self.sender
            .send_bulk_install_outcome(name, BulkOutcome::Failed(failure))
            .await;
    }

    async fn leave_untried(&mut self, name: &str, needs: String) {
        self.unsettled.insert(name.to_string(), needs.clone());
        self.not_tried.push(name.to_string());
        self.sender
            .send_bulk_install_outcome(name, BulkOutcome::NotTried { needs })
            .await;
    }
}
