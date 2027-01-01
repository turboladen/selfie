//! The [`InstallDeployService`] port's adapter.

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::{
    commands::CommandRunner,
    dotfile_service::{
        port::DeployOptions,
        service::{Deployer, DotfileServiceImpl, Selection},
    },
    fs::filesystem::FileSystem,
    git::GitStatusProvider,
    package::{
        InstallOptions,
        event::{
            Cancellation, EventSender, EventStream, LeftOut, NotDeployedReason, OperationContext,
            OperationFailure, OperationResult, OperationSuccess, PackageEvent, Settle,
            create_event_stream, create_settling_event_stream, metadata::OperationType,
        },
        port::PackageRepository,
        service::{Coverage, InstallRun, PackageServiceImpl, RunRecord},
    },
    parts::{GlobalOptions, SuggestedCommand},
    privilege::{Privilege, SudoRefusal},
};

use super::port::{DeployStep, InstallDeployService, InstallThenDeploy};

/// Concrete implementation of the [`InstallDeployService`] trait, over the
/// package service that installs and the dotfile service that deploys.
#[derive(Debug, Clone)]
pub struct InstallDeployServiceImpl<R, F, CR, G, P> {
    packages: PackageServiceImpl<R, CR, G>,
    dotfiles: DotfileServiceImpl<R, F, CR, P>,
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
    /// cancel stops only one of the two.
    pub fn new(
        packages: PackageServiceImpl<R, CR, G>,
        dotfiles: DotfileServiceImpl<R, F, CR, P>,
    ) -> Self {
        Self { packages, dotfiles }
    }

    // Install `what`, and leave the deploy ready to start on what the install finds.
    fn run(&self, what: InstallRun) -> InstallThenDeploy {
        let operation = what.operation(true);
        // Asked before the install, since a run that installs and then refuses to
        // write the dotfiles has done half of what was asked.
        let deployer = match self.dotfiles.deployer() {
            Ok(deployer) => deployer,
            Err(refusal) => {
                let environment = self.packages.config().environment().to_string();
                let token = self.packages.cancellation_token().clone();
                return InstallThenDeploy {
                    install: refused(operation, environment, refusal, token),
                    deploy: DeployStep::new(|_| None),
                };
            }
        };
        let dry_run = matches!(what, InstallRun::All { dry_run: true });

        // The record is sent before the install's result is, so a consumer that has
        // the result always finds it. An install that is canceled or dies sends none.
        let (hand_over, mut handed_over) = oneshot::channel();
        let install = self.packages.start_install(what, true, |record| {
            let _ = hand_over.send(record);
        });
        let environment = self.packages.config().environment().to_string();
        let global_options = self.packages.config().global_options().clone();
        let token = self.packages.cancellation_token().clone();
        let deploy = DeployStep::new(move |conflict_resolver| {
            let record = handed_over.try_recv().ok()?;
            if !record.has_read_a_spec() {
                return None;
            }
            let options = DeployOptions {
                dry_run,
                auto_accept: false,
                conflict_resolver,
            };
            let run = DeployRun {
                deployer,
                options,
                record,
                operation,
                environment,
                global_options,
                token,
            };
            Some(create_settling_event_stream(|tx, settle| {
                run.deploy(tx, settle)
            }))
        });
        InstallThenDeploy { install, deploy }
    }
}

// The events of an install that `refusal` keeps from starting, or a cancel that came
// before it.
fn refused(
    (package_name, context): (String, OperationContext),
    environment: String,
    refusal: SudoRefusal,
    token: CancellationToken,
) -> EventStream {
    create_event_stream(move |tx| async move {
        let sender = EventSender::new_with_context(
            tx,
            OperationType::PackageInstall,
            package_name,
            environment,
            context,
        );
        if token.is_cancelled() {
            return sender.send_canceled(Cancellation::BeforeStart).await;
        }
        sender.send_started().await;
        let failure = OperationFailure::Privilege(refusal);
        sender
            .send_completed(OperationResult::Failure(failure))
            .await;
    })
}

/// The deploy of what an install left installed.
struct DeployRun<R, F, CR> {
    deployer: Deployer<R, F, CR>,
    options: DeployOptions,
    record: RunRecord,
    /// The install's package and what it was asked for.
    operation: (String, OperationContext),
    environment: String,
    global_options: GlobalOptions,
    token: CancellationToken,
}

impl<R, F, CR> DeployRun<R, F, CR>
where
    R: PackageRepository,
    F: FileSystem,
    CR: CommandRunner,
{
    async fn deploy(self, tx: mpsc::Sender<PackageEvent>, settle: Settle) {
        let (package_name, context) = self.operation;
        let install_again =
            SuggestedCommand::install(&self.global_options, &package_name, context.install);
        let sender = EventSender::new_with_context(
            tx,
            OperationType::DotfileDeploy,
            package_name,
            self.environment,
            context,
        );
        sender.send_started().await;

        // Collected here, after the install, so the deploy reads each spec and
        // source as the install commands left them.
        let collected = self.deployer.collect();
        if self.token.is_cancelled() {
            return sender.send_canceled(Cancellation::Deploy).await;
        }
        let collected = match collected {
            Ok(collected) => collected,
            // Which packages have dotfiles is unknown, so none is named, and the
            // failure speaks for them all.
            Err(error) => {
                let failure = OperationFailure::PackageList(error);
                return sender
                    .send_completed(OperationResult::Failure(failure))
                    .await;
            }
        };

        let Coverage {
            installed,
            left_out,
        } = self.record.into_coverage();
        // A package with nothing to deploy here lost nothing, and the install's own
        // result already says what became of it.
        let left_out: Vec<LeftOut> = left_out
            .into_iter()
            .filter(|(name, _)| self.deployer.has_dotfiles(&collected, name))
            .map(|(package_name, reason)| LeftOut {
                command: match reason {
                    NotDeployedReason::NotInstalled => install_again.clone(),
                    NotDeployedReason::NoCheckCommand | NotDeployedReason::NoCheckAnswer => {
                        SuggestedCommand::deploy(&self.global_options, &package_name)
                    }
                },
                package_name,
                reason,
            })
            .collect();
        if !left_out.is_empty() {
            sender.send_dotfiles_left_out(left_out).await;
        }

        let result = if installed.is_empty() {
            // With no deploy to notice it, a cancel since the last look is looked
            // for here.
            (!self.token.is_cancelled()).then_some(OperationResult::Success(
                OperationSuccess::NoPackageToDeploy {
                    dry_run: self.options.dry_run,
                },
            ))
        } else {
            self.deployer
                .deploy(
                    collected,
                    Selection::Installed(installed),
                    &self.options,
                    &sender,
                    &settle,
                )
                .await
        };
        match result {
            Some(result) => sender.send_completed(result).await,
            None => sender.send_canceled(Cancellation::Deploy).await,
        }
    }
}

impl<R, F, CR, G, P> InstallDeployService for InstallDeployServiceImpl<R, F, CR, G, P>
where
    R: PackageRepository + Clone + std::fmt::Debug + Send + Sync + 'static,
    F: FileSystem + Clone + std::fmt::Debug + Send + Sync + 'static,
    CR: CommandRunner + Clone + std::fmt::Debug + Send + Sync + 'static,
    G: GitStatusProvider + Clone + std::fmt::Debug + Send + Sync + 'static,
    P: Privilege + Send + Sync,
{
    async fn install(&self, package_name: &str, options: InstallOptions) -> InstallThenDeploy {
        self.run(InstallRun::One(package_name.to_string(), options))
    }

    async fn install_all(&self, dry_run: bool) -> InstallThenDeploy {
        self.run(InstallRun::All { dry_run })
    }
}
