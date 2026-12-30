//! The [`InstallDeployService`] port's adapter.

use std::sync::Arc;

use crate::{
    commands::CommandRunner,
    dotfile_service::{
        port::{ConflictResolver, DeployOptions},
        service::{Deployer, DotfileServiceImpl, Selection},
    },
    fs::filesystem::FileSystem,
    git::GitStatusProvider,
    package::{
        InstallOptions,
        collect::Collected,
        event::{
            Cancellation, EventSender, EventStream, InstallAndDeploy, OperationContext,
            OperationFailure, OperationResult, Settle, create_settling_event_stream,
            metadata::OperationType,
        },
        port::{PackageListError, PackageRepository},
        service::{InstallRun, PackageServiceImpl, ProgressTracker},
    },
    privilege::Privilege,
};

use super::port::InstallDeployService;

/// Concrete implementation of the [`InstallDeployService`] trait, over the
/// package service that installs and the dotfile service that deploys.
#[derive(Debug, Clone)]
pub struct InstallDeployServiceImpl<R, F, CR, G, P> {
    packages: PackageServiceImpl<R, CR, G>,
    dotfiles: DotfileServiceImpl<R, F, CR, P>,
}

/// What a run installs.
enum Install {
    One(String, InstallOptions),
    All { dry_run: bool },
}

impl<R, F, CR, G, P> InstallDeployServiceImpl<R, F, CR, G, P>
where
    R: PackageRepository + Clone + 'static,
    F: FileSystem + Clone + Send + Sync + 'static,
    CR: CommandRunner + Clone + 'static,
    G: GitStatusProvider + Clone + 'static,
    P: Privilege,
{
    /// Create the service over `packages` and `dotfiles`.
    ///
    /// Build both over the same configuration and cancellation token, or a
    /// cancel stops only one half of a run.
    pub fn new(
        packages: PackageServiceImpl<R, CR, G>,
        dotfiles: DotfileServiceImpl<R, F, CR, P>,
    ) -> Self {
        Self { packages, dotfiles }
    }

    fn run(
        &self,
        install: Install,
        conflict_resolver: Option<Arc<dyn ConflictResolver>>,
    ) -> EventStream {
        let deployer = self.dotfiles.deployer();
        let packages = self.packages.clone();

        create_settling_event_stream(move |tx, settle| async move {
            let package_name = match &install {
                Install::One(name, _) => name.clone(),
                Install::All { .. } => String::new(),
            };
            let sender = EventSender::new_with_context(
                tx,
                OperationType::PackageInstall,
                package_name,
                packages.config().environment().to_string(),
                OperationContext::default(),
            );
            let token = packages.cancellation_token();
            if token.is_cancelled() {
                return sender.send_canceled(Cancellation::BeforeStart).await;
            }
            sender.send_started().await;
            // Before the install, since a run that installs and then refuses to
            // write the dotfiles has done half of what was asked.
            let deployer = match deployer {
                Ok(deployer) => deployer,
                Err(refusal) => {
                    let failure = OperationFailure::Privilege(refusal);
                    return sender
                        .send_completed(OperationResult::Failure(failure))
                        .await;
                }
            };

            let (ran, dry_run) = match &install {
                Install::One(name, options) => {
                    let mut progress =
                        ProgressTracker::new(PackageServiceImpl::<R, CR, G>::INSTALL_STEPS);
                    let ran = packages
                        .run_install(name, options, &sender, &mut progress)
                        .await;
                    (ran, false)
                }
                Install::All { dry_run } => {
                    let mut progress =
                        ProgressTracker::new(PackageServiceImpl::<R, CR, G>::INSTALL_ALL_STEPS);
                    let ran = packages
                        .run_install_all(*dry_run, &sender, &mut progress)
                        .await;
                    (ran, *dry_run)
                }
            };
            if token.is_cancelled() {
                return sender.send_canceled(Cancellation::Operation).await;
            }

            let InstallRun {
                result,
                installed,
                mut not_deployed,
            } = ran;
            // Collected here, after the install, so the deploy reads each spec and
            // source as the install commands left them.
            let collected = deployer.collect();
            // A package with nothing to deploy here lost nothing, and the install's
            // own result already says what became of it.
            not_deployed.retain(|left| {
                collected
                    .as_ref()
                    .is_ok_and(|collected| deployer.has_dotfiles(collected, &left.package_name))
            });
            let deploy = if installed.is_empty() {
                // With no deploy to notice it, a cancel since the install ended is
                // looked for here.
                if token.is_cancelled() {
                    return sender.send_canceled(Cancellation::DeployAfterInstall).await;
                }
                None
            } else {
                let options = DeployOptions {
                    dry_run,
                    auto_accept: false,
                    conflict_resolver,
                };
                match deploy(&deployer, collected, installed, &options, &sender, &settle).await {
                    Some(result) => Some(result),
                    None => return sender.send_canceled(Cancellation::DeployAfterInstall).await,
                }
            };
            sender
                .send_completed(OperationResult::InstallAndDeploy(Box::new(
                    InstallAndDeploy {
                        install: result,
                        deploy,
                        not_deployed,
                    },
                )))
                .await;
        })
    }
}

/// Deploy the packages in `installed`. `None` when the run was canceled part way.
async fn deploy<R, F, CR>(
    deployer: &Deployer<R, F, CR>,
    collected: Result<Collected, PackageListError>,
    installed: Vec<String>,
    options: &DeployOptions,
    sender: &EventSender,
    settle: &Settle,
) -> Option<OperationResult>
where
    R: PackageRepository,
    F: FileSystem,
    CR: CommandRunner,
{
    match collected {
        Ok(collected) => {
            deployer
                .deploy(
                    collected,
                    Selection::Installed(installed),
                    options,
                    sender,
                    settle,
                )
                .await
        }
        Err(error) => Some(OperationResult::Failure(OperationFailure::PackageList(
            error,
        ))),
    }
}

impl<R, F, CR, G, P> InstallDeployService for InstallDeployServiceImpl<R, F, CR, G, P>
where
    R: PackageRepository + Clone + 'static,
    F: FileSystem + Clone + Send + Sync + 'static,
    CR: CommandRunner + Clone + 'static,
    G: GitStatusProvider + Clone + 'static,
    P: Privilege + Send + Sync,
{
    async fn install(
        &self,
        package_name: &str,
        options: InstallOptions,
        conflict_resolver: Option<Arc<dyn ConflictResolver>>,
    ) -> EventStream {
        self.run(
            Install::One(package_name.to_string(), options),
            conflict_resolver,
        )
    }

    async fn install_all(
        &self,
        dry_run: bool,
        conflict_resolver: Option<Arc<dyn ConflictResolver>>,
    ) -> EventStream {
        self.run(Install::All { dry_run }, conflict_resolver)
    }
}
