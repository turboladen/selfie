//! The [`InstallDeployService`] port's adapter.

use std::sync::Arc;

use crate::{
    commands::CommandRunner,
    dotfile_service::{
        port::{ConflictResolver, DeployOptions},
        service::{DotfileServiceImpl, Selection},
    },
    fs::filesystem::FileSystem,
    git::GitStatusProvider,
    package::{
        InstallOptions,
        event::{
            Cancellation, EventSender, EventStream, InstallAndDeploy, InstallAsked,
            OperationContext, OperationFailure, OperationResult, create_settling_event_stream,
            metadata::OperationType,
        },
        port::PackageRepository,
        service::{Coverage, PackageServiceImpl, ProgressTracker, RunRecord},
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
            let (package_name, skip_recommends) = match &install {
                Install::One(name, options) => (name.clone(), options.skip_recommends),
                Install::All { .. } => (String::new(), false),
            };
            let sender = EventSender::new_with_context(
                tx,
                OperationType::PackageInstall,
                package_name,
                packages.config().environment().to_string(),
                OperationContext {
                    install: InstallAsked {
                        skip_recommends,
                        deploy_dotfiles: true,
                    },
                    ..OperationContext::default()
                },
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

            let mut record = RunRecord::default();
            let (result, dry_run) = match &install {
                Install::One(name, options) => {
                    let mut progress =
                        ProgressTracker::new(PackageServiceImpl::<R, CR, G>::INSTALL_STEPS);
                    let result = packages
                        .run_install(name, options, &sender, &mut progress, &mut record)
                        .await;
                    (result, false)
                }
                Install::All { dry_run } => {
                    let mut progress =
                        ProgressTracker::new(PackageServiceImpl::<R, CR, G>::INSTALL_ALL_STEPS);
                    let result = packages
                        .run_install_all(*dry_run, &sender, &mut progress, &mut record)
                        .await;
                    (result, *dry_run)
                }
            };
            if token.is_cancelled() {
                return sender.send_canceled(Cancellation::Operation).await;
            }

            // Collected here, after the install, so the deploy reads each spec and
            // source as the install commands left them.
            let collected = deployer.collect();
            if token.is_cancelled() {
                return sender.send_canceled(Cancellation::DeployAfterInstall).await;
            }
            let Coverage {
                installed,
                mut left_out,
            } = record.into_coverage();
            let deploy = match collected {
                Ok(collected) => {
                    // A package with nothing to deploy here lost nothing, and the
                    // install's own result already says what became of it.
                    left_out.retain(|left| deployer.has_dotfiles(&collected, &left.package_name));
                    if installed.is_empty() {
                        None
                    } else {
                        let options = DeployOptions {
                            dry_run,
                            auto_accept: false,
                            conflict_resolver,
                        };
                        let selection = Selection::Installed(installed);
                        let deployed = deployer
                            .deploy(collected, selection, &options, &sender, &settle)
                            .await;
                        if deployed.is_none() {
                            return sender.send_canceled(Cancellation::DeployAfterInstall).await;
                        }
                        deployed
                    }
                }
                Err(error) => {
                    // Which packages have dotfiles is unknown, so none is named, and
                    // the failure speaks for them all.
                    left_out.clear();
                    Some(OperationResult::Failure(OperationFailure::PackageList(
                        error,
                    )))
                }
            };
            sender
                .send_completed(OperationResult::InstallAndDeploy(Box::new(
                    InstallAndDeploy {
                        install: result,
                        deploy,
                        not_deployed: left_out,
                    },
                )))
                .await;
        })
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
