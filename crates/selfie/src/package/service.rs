//! Package service implementation and core business logic
//!
//! This module provides the main service layer for package operations in the selfie library.
//! It implements the hexagonal architecture pattern with two primary ports:
//!
//! - [`SpecService`] — file/definition operations (create, validate, update, remove, spec_info)
//!   that work with package YAML files but never execute commands.
//! - [`PackageService`] — runtime operations (check, installed-by, install, list, status) that may
//!   execute system commands via [`CommandRunner`].
//!
//! Both traits are implemented by [`PackageServiceImpl`], which coordinates between the package
//! repository, command runner, and event streaming.

mod check;
mod create;
mod deps;
pub(crate) use deps::dependencies_first;
mod info;
mod install;
mod install_all;
mod installed_by;
mod list;
mod remove;
mod run_record;
pub use remove::RemovalPlan;
pub(crate) use run_record::{Coverage, RunRecord};
mod spec_common;
mod spec_list;
mod spec_search;
mod steps;
mod update;
mod validate;
mod validate_all;
mod validate_deps;

use std::{future::Future, path::PathBuf};

/// Options controlling package installation behavior.
///
/// Used to pass optional flags (like `--no-recommends`) into the install flow
/// without bloating the method signature as more options are added.
#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    /// When `true`, skip installing recommended (soft) dependencies.
    pub skip_recommends: bool,
}

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use super::{
    event::{
        EventSender, EventStream, InstallAsked, ListScope, OperationContext, OperationResult,
        PackageEvent, StepId, StepKind, metadata::OperationType,
    },
    git::GitStatusProvider,
    port::PackageRepository,
};

use crate::{
    commands::runner::CommandRunner,
    config::SelfieConfig,
    namespace::{NamespaceValidationError, validate_unique_name},
};

/// How to describe a package file that could not be loaded, so every command
/// describes it the same way.
///
/// A file that fails to load is dropped by
/// [`valid_packages`](super::port::ListPackagesOutput::valid_packages), which is
/// what most callers iterate. Say what was skipped and why, or the run reports
/// on the files it could read and looks like a clean result.
#[must_use]
pub fn skipped_spec_warning(invalid: &super::port::PackageParseError) -> crate::parts::Message {
    // A `PackageParseKind` has no field for a path, so nothing here checks
    // whether the message already names one.
    //
    // The wording avoids both "invalid" and "unparsable". A fifo is neither: it
    // was never opened, let alone parsed.
    skipping(
        invalid.package_path(),
        crate::parts::Composed::parts(invalid),
    )
}

// The warning that a run leaves out the spec file at `path`, for `reason`.
fn skipping<'a>(
    path: &'a std::path::Path,
    reason: crate::parts::Parts<'a>,
) -> crate::parts::Message {
    crate::parts::Parts::new()
        .text("Skipping package file ")
        .path(path)
        .text(": ")
        .append(reason)
        .into()
}

/// The warning for a run that could not compare its entries' targets with
/// `sources`, naming each, so every command words it the same way.
#[must_use]
pub fn collisions_unchecked_warning(
    sources: &[super::event::UncheckedSource],
) -> crate::parts::Message {
    crate::parts::Parts::new()
        .text("Collisions with these were not checked, since selfie could not use them: ")
        .append(crate::parts::Parts::joined(
            sources,
            ", ",
            crate::parts::Composed::parts,
        ))
        .into()
}

/// The warning for a spec file a listing leaves out because several files claim
/// its name, as [`skipped_spec_warning`] words one that did not parse.
#[must_use]
pub fn ambiguous_spec_warning(row: &crate::package::event::RefusedSpec) -> crate::parts::Message {
    skipping(&row.path, crate::parts::Composed::parts(&row.reason))
}

/// Helper for tracking progress through operation steps
///
/// Provides a simple mechanism for tracking and reporting progress through
/// multi-step operations. Each operation can define a total number of steps
/// and then advance through them while providing user feedback.
#[derive(Debug, Clone)]
pub(crate) struct ProgressTracker {
    /// Current step number (0-based internally, 1-based for display)
    current_step: usize,
    /// Total number of steps in the operation
    total_steps: usize,
}

impl ProgressTracker {
    /// Create a tracker for an operation of `total_steps` steps.
    pub(crate) fn new(total_steps: usize) -> Self {
        Self {
            current_step: 0,
            total_steps,
        }
    }

    /// Advance one step that selfie does itself, and emit its progress event,
    /// carrying `message` and the step numbers.
    pub(crate) async fn next(
        &mut self,
        sender: &EventSender,
        message: impl Into<crate::parts::Message>,
    ) {
        self.advance(sender, StepKind::Local, message).await;
    }

    /// Advance one step that waits on something outside selfie, which
    /// `message` names, and emit its progress event.
    ///
    /// The caller must end the step with `EventSender::send_step_ended`.
    #[must_use = "a waiting step must be ended with `send_step_ended`"]
    pub(crate) async fn next_waiting(
        &mut self,
        sender: &EventSender,
        message: impl Into<crate::parts::Message>,
    ) -> StepId {
        self.current_step += 1;
        sender
            .send_waiting_progress(self.current_step, self.total_steps, message)
            .await
    }

    async fn advance(
        &mut self,
        sender: &EventSender,
        kind: StepKind,
        message: impl Into<crate::parts::Message>,
    ) {
        self.current_step += 1;
        // The numbers travel as the event's fields, not in the message: a display
        // that shows them formats them itself.
        sender
            .send_progress(self.current_step, self.total_steps, kind, message)
            .await;
    }

    /// Get the current step number (1-based for display)
    pub(crate) fn current_step(&self) -> usize {
        self.current_step
    }

    /// Get the total number of steps in the operation
    pub(crate) fn total_steps(&self) -> usize {
        self.total_steps
    }

    /// Update the total number of steps after initial creation
    ///
    /// This is useful when the total step count isn't known until after
    /// dependency resolution determines how many packages need installing.
    pub(crate) fn set_total_steps(&mut self, total: usize) {
        self.total_steps = total;
    }

    /// Reduce the total number of steps by the given amount
    ///
    /// Used when an early return skips steps (e.g., a package is already
    /// installed and skips the install/verify/complete steps).
    pub(crate) fn reduce_total_steps(&mut self, by: usize) {
        self.total_steps = self.total_steps.saturating_sub(by);
    }
}

/// Port for package definition (spec/file) operations (Hexagonal Architecture)
///
/// This trait defines the interface for operations on package definition files:
/// creating, validating, updating, removing, and retrieving spec info. These
/// operations do not run commands or check installation status.
#[cfg_attr(any(test, feature = "with_mocks"), mockall::automock)]
pub trait SpecService: Send + Sync {
    /// Create a new package definition file, under a name no spec claims.
    ///
    /// # Errors
    ///
    /// Why the name cannot be used, as [`check_new_name`](Self::check_new_name)
    /// answers it. No event is sent and nothing is written.
    fn create(
        &self,
        package: super::Package,
    ) -> impl Future<Output = Result<EventStream, NamespaceValidationError>> + Send;

    /// Whether a spec could be created under `name`, for a caller that has to
    /// know before it has the whole spec. [`create`](Self::create) asks again.
    ///
    /// # Errors
    ///
    /// [`NamespaceValidationError`] when a spec in the package directory or the
    /// dotfiles directory claims `name`, or when selfie cannot read one of those
    /// directories and so cannot tell. A directory that does not exist holds no
    /// names.
    fn check_new_name(&self, name: &str) -> Result<(), NamespaceValidationError>;

    /// Validate a package definition file
    fn validate(
        &self,
        package_name: &str,
        package_path: Option<PathBuf>,
    ) -> impl Future<Output = EventStream> + Send;

    /// Update a package's fields
    fn update(
        &self,
        package_name: &str,
        fields: super::event::PackageUpdateFields,
    ) -> impl Future<Output = EventStream> + Send;

    /// Remove a package from the repository
    fn remove(&self, package_name: &str) -> impl Future<Output = EventStream> + Send;

    /// Load a package and scan for what depends on it, for a caller that shows
    /// both before removing it. Nothing is removed and no event is sent.
    ///
    /// # Errors
    ///
    /// [`PackageRepoError`](super::port::PackageRepoError) when the package
    /// cannot be loaded, as [`PackageRepository::get_package`] reports it. A
    /// failed dependents scan is not an error: the plan carries it.
    fn prepare_removal(
        &self,
        package_name: &str,
    ) -> impl Future<Output = Result<RemovalPlan, super::port::PackageRepoError>> + Send;

    /// Remove the spec `plan` describes, if the file still holds what was loaded
    /// and no second file answers to its name.
    ///
    /// For a caller that showed `plan` to the user and asked to confirm: an edit
    /// made while the user decided, or a second file for the name appearing, is
    /// kept and the removal refused. Sends nothing about the plan's unreadable
    /// specs, which the caller has already shown, and reports dependents and
    /// dotfiles only once the spec is gone.
    fn remove_shown(&self, plan: RemovalPlan) -> impl Future<Output = EventStream> + Send;

    /// Get package definition info (no runtime status check)
    fn spec_info(&self, package_name: &str) -> impl Future<Output = EventStream> + Send;

    /// List all specs without checking runtime status
    fn list(&self, show_all: bool) -> impl Future<Output = EventStream> + Send;

    /// Search specs by keyword (matches name and description)
    fn search(&self, pattern: &str) -> impl Future<Output = EventStream> + Send;

    /// Validate all specs for the current environment
    fn validate_all(&self) -> impl Future<Output = EventStream> + Send;
}

/// Port for runtime package operations (Hexagonal Architecture)
///
/// This trait defines the interface for operations that interact with the system
/// at runtime: checking installation status, installing packages, reporting what installed them, and
/// listing. These operations may execute commands.
#[cfg_attr(any(test, feature = "with_mocks"), mockall::automock)]
pub trait PackageService: Send + Sync {
    /// Check if a package is already installed
    fn check(&self, package_name: &str) -> impl Future<Output = EventStream> + Send;

    /// Report where a package was installed from and flag conflicting installers
    fn installed_by(&self, package_name: &str) -> impl Future<Output = EventStream> + Send;

    /// Report where every package was installed from and flag conflicting installers
    fn installed_by_all(&self) -> impl Future<Output = EventStream> + Send;

    /// Install a package using its configured installation method
    fn install(
        &self,
        package_name: &str,
        options: InstallOptions,
    ) -> impl Future<Output = EventStream> + Send;

    /// Install every package in the current environment whose check says it is
    /// not installed, going on past a failure, or with `dry_run` report what
    /// that would install. A dry run runs the check commands and no install
    /// command.
    fn install_all(&self, dry_run: bool) -> impl Future<Output = EventStream> + Send;

    /// List the packages `scope` names, each with its installation status
    fn list(&self, scope: ListScope) -> impl Future<Output = EventStream> + Send;

    /// Check installation status for a package in the current environment
    fn status(&self, package_name: &str) -> impl Future<Output = EventStream> + Send;
}

/// Concrete implementation of the `PackageService` trait
///
/// This implementation coordinates between the package repository (for loading
/// package definitions), command runner (for executing installation/check commands),
/// and application configuration to provide complete package management functionality.
///
/// The implementation uses dependency injection through generic parameters to
/// support different storage backends and command execution strategies.
#[derive(Debug, Clone)]
pub struct PackageServiceImpl<R, CR, G> {
    /// Repository for loading and managing package definitions
    package_repository: R,
    /// Repository for the standalone dotfile specs, which spec validation reads
    /// alongside the package definitions
    dotfiles_repository: R,
    /// Command runner for executing system commands
    command_runner: CR,
    /// Git status provider for annotating specs with git state
    git_provider: G,
    /// Application configuration including environment and settings
    config: SelfieConfig,
    /// Token used to signal graceful cancellation of in-flight operations
    cancellation_token: CancellationToken,
}

/// What an install run installs.
pub(crate) enum InstallRun {
    /// One package, by name.
    One(String, InstallOptions),
    /// Every package that is not installed.
    All { dry_run: bool },
}

impl InstallRun {
    /// The package the operation names, empty for every package, and its context.
    pub(crate) fn operation(&self, deploy_dotfiles: bool) -> (String, OperationContext) {
        let (package_name, skip_recommends) = match self {
            Self::One(name, options) => (name.clone(), options.skip_recommends),
            Self::All { .. } => (String::new(), true),
        };
        let context = OperationContext {
            install: InstallAsked {
                skip_recommends,
                deploy_dotfiles,
            },
            ..OperationContext::default()
        };
        (package_name, context)
    }
}

impl<R, CR, G> PackageServiceImpl<R, CR, G>
where
    R: PackageRepository + Clone + 'static,
    CR: CommandRunner + Clone + 'static,
    G: GitStatusProvider + Clone + 'static,
{
    /// Create a package service over the package repository, the standalone
    /// dotfiles repository, a command runner and a git status provider.
    ///
    /// The two repositories share a type, so pass them in this order: spec
    /// validation reads the second as the standalone dotfile specs, which are
    /// exempt from the rules about environments.
    pub fn new(
        package_repository: R,
        dotfiles_repository: R,
        command_runner: CR,
        git_provider: G,
        config: SelfieConfig,
        cancellation_token: CancellationToken,
    ) -> Self {
        Self {
            package_repository,
            dotfiles_repository,
            command_runner,
            git_provider,
            config,
            cancellation_token,
        }
    }

    /// A copy of this service whose operations are canceled by
    /// `cancellation_token` instead of the token it was built with.
    #[must_use]
    pub fn with_cancellation(&self, cancellation_token: CancellationToken) -> Self {
        Self {
            cancellation_token,
            ..self.clone()
        }
    }

    /// Start installing `what`, calling `hand_over` with what the run learned of
    /// each package just before its result is sent. A canceled install never calls
    /// it.
    ///
    /// `deploy_dotfiles` says that a deploy follows, which only the operation's
    /// context tells.
    pub(crate) fn start_install(
        &self,
        what: InstallRun,
        deploy_dotfiles: bool,
        hand_over: impl FnOnce(RunRecord) + Send + 'static,
    ) -> EventStream {
        let (package_name, context) = what.operation(deploy_dotfiles);
        // An install of one package sets its own total once it knows the packages.
        let steps = match what {
            InstallRun::One(..) => 1,    // Resolve dependencies
            InstallRun::All { .. } => 2, // Load packages + check status
        };
        self.execute_operation_then(
            OperationType::PackageInstall,
            &package_name,
            context,
            steps,
            move |repo, runner, config, sender, mut progress, token| async move {
                let mut record = RunRecord::default();
                let result = match &what {
                    InstallRun::One(name, options) => {
                        install::handle_install(
                            name,
                            &repo,
                            &config,
                            &runner,
                            &sender,
                            &mut progress,
                            &token,
                            options,
                            &mut record,
                        )
                        .await
                    }
                    InstallRun::All { dry_run } => {
                        install_all::handle_install_all(
                            &repo,
                            &config,
                            &runner,
                            &sender,
                            &mut progress,
                            *dry_run,
                            &token,
                            &mut record,
                        )
                        .await
                    }
                };
                (result, record)
            },
            hand_over,
        )
    }

    /// The configuration this service runs under.
    pub(crate) fn config(&self) -> &SelfieConfig {
        &self.config
    }

    /// The token that cancels this service's operations.
    pub(crate) fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    /// Create an event stream from an async operation
    ///
    /// This helper function creates a [`futures::Stream`] that emits [`PackageEvent`]s
    /// from an async operation. The operation is executed in a background task and
    /// communicates through a channel.
    ///
    /// Delegates to the shared [`crate::package::event::create_event_stream`] utility.
    fn create_event_stream<F, Fut>(f: F) -> EventStream
    where
        F: FnOnce(mpsc::Sender<PackageEvent>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        crate::package::event::create_event_stream(f)
    }

    /// Run `handler` as a package operation, wrapping it in the standard event
    /// handling: startup, environment logging, progress tracking over
    /// `total_steps`, and completion.
    ///
    /// This is the shape every operation on this service takes.
    fn execute_operation_with_deps<F, Fut>(
        &self,
        operation_type: OperationType,
        package_name: &str,
        context: OperationContext,
        total_steps: usize,
        handler: F,
    ) -> EventStream
    where
        F: FnOnce(R, CR, SelfieConfig, EventSender, ProgressTracker, CancellationToken) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = OperationResult> + Send,
    {
        self.execute_operation_then(
            operation_type,
            package_name,
            context,
            total_steps,
            |repo, runner, config, sender, progress, token| async move {
                (
                    handler(repo, runner, config, sender, progress, token).await,
                    (),
                )
            },
            drop,
        )
    }

    /// Run `handler` as [`execute_operation_with_deps`](Self::execute_operation_with_deps)
    /// does, and pass what it returns beside its result to `before_completed`, which
    /// runs just before the result is sent. A canceled operation never calls it.
    fn execute_operation_then<F, Fut, T>(
        &self,
        operation_type: OperationType,
        package_name: &str,
        context: OperationContext,
        total_steps: usize,
        handler: F,
        before_completed: impl FnOnce(T) + Send + 'static,
    ) -> EventStream
    where
        F: FnOnce(R, CR, SelfieConfig, EventSender, ProgressTracker, CancellationToken) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = (OperationResult, T)> + Send,
        T: Send,
    {
        let repo = self.package_repository.clone();
        let command_runner = self.command_runner.clone();
        let config = self.config.clone();
        let package_name = package_name.to_string();
        let token = self.cancellation_token.clone();

        Self::create_event_stream(move |tx| async move {
            let sender = EventSender::new_with_context(
                tx.clone(),
                operation_type,
                package_name.clone(),
                config.environment().to_string(),
                context,
            );

            // Check for cancellation before starting
            if token.is_cancelled() {
                sender
                    .send_canceled(crate::package::event::Cancellation::BeforeStart)
                    .await;
                return;
            }

            sender.send_started().await;
            sender
                .send_trace(format!("Current environment: {}", config.environment()))
                .await;

            let progress = ProgressTracker::new(total_steps);
            let (result, beside) = handler(
                repo,
                command_runner,
                config,
                sender.clone(),
                progress,
                token.clone(),
            )
            .await;

            // If canceled during execution, emit Canceled instead of Completed
            if token.is_cancelled() {
                sender
                    .send_canceled(crate::package::event::Cancellation::Operation)
                    .await;
            } else {
                before_completed(beside);
                sender.send_completed(result).await;
            }
        })
    }
}

impl<R, CR, G> SpecService for PackageServiceImpl<R, CR, G>
where
    R: PackageRepository + Clone + std::fmt::Debug + Send + Sync + 'static,
    CR: CommandRunner + Clone + std::fmt::Debug + Send + Sync + 'static,
    G: GitStatusProvider + Clone + std::fmt::Debug + Send + Sync + 'static,
{
    #[instrument]
    async fn create(
        &self,
        package: super::Package,
    ) -> Result<EventStream, NamespaceValidationError> {
        // Worked out once: the run is named the way the result names it, by the
        // file name, and a refused create, which has no such name, keeps the one it
        // was given.
        let identity = create::creatable_identity(&package, &self.config);
        let package_name = identity
            .clone()
            .unwrap_or_else(|_| package.name().to_string());
        self.check_new_name(&package_name)?;
        let dotfiles_repo = self.dotfiles_repository.clone();
        Ok(self.execute_operation_with_deps(
            OperationType::PackageCreate,
            &package_name,
            OperationContext::default(),
            2, // Check existence + save
            move |repo, _, config, sender, mut progress, _token| async move {
                create::handle_create(
                    package,
                    identity,
                    &repo,
                    &dotfiles_repo,
                    &config,
                    &sender,
                    &mut progress,
                )
                .await
            },
        ))
    }

    fn check_new_name(&self, name: &str) -> Result<(), NamespaceValidationError> {
        validate_unique_name(name, &self.package_repository, &self.dotfiles_repository)
    }

    async fn validate(&self, package_name: &str, package_path: Option<PathBuf>) -> EventStream {
        let context = OperationContext {
            package_path,
            ..OperationContext::default()
        };

        let package_name_owned = package_name.to_string();
        let dotfiles_repo = self.dotfiles_repository.clone();
        self.execute_operation_with_deps(
            OperationType::PackageValidate,
            package_name,
            context,
            3, // load_package + validate_package + result processing
            move |repo, _, config, sender, mut progress, _token| async move {
                validate::handle_validate(
                    &package_name_owned,
                    &repo,
                    &dotfiles_repo,
                    &config,
                    &sender,
                    &mut progress,
                )
                .await
            },
        )
    }

    #[instrument]
    async fn update(
        &self,
        package_name: &str,
        fields: super::event::PackageUpdateFields,
    ) -> EventStream {
        let package_name_owned = package_name.to_string();
        let dotfiles_repo = self.dotfiles_repository.clone();
        self.execute_operation_with_deps(
            OperationType::PackageUpdate,
            package_name,
            OperationContext::default(),
            3, // Load + apply changes + save
            move |repo, _, config, sender, mut progress, _token| async move {
                update::handle_update(
                    &package_name_owned,
                    fields,
                    &repo,
                    &dotfiles_repo,
                    &config,
                    &sender,
                    &mut progress,
                )
                .await
            },
        )
    }

    #[instrument]
    async fn remove(&self, package_name: &str) -> EventStream {
        let package_name_owned = package_name.to_string();
        self.execute_operation_with_deps(
            OperationType::PackageRemove,
            package_name,
            OperationContext::default(),
            3, // Load + check dependents + remove
            move |repo, _, config, sender, mut progress, _token| async move {
                remove::handle_remove(&package_name_owned, &repo, &config, &sender, &mut progress)
                    .await
            },
        )
    }

    async fn prepare_removal(
        &self,
        package_name: &str,
    ) -> Result<RemovalPlan, super::port::PackageRepoError> {
        // The not-found answer carries the name hint `remove` gives, so a caller
        // that prompts shows the same "did you mean" a caller that does not would.
        let shown = self
            .package_repository
            .get_package(package_name)
            .map_err(|err| super::port::with_name_hint(&self.package_repository, err))?;
        Ok(remove::plan_removal(
            package_name,
            shown,
            &self.package_repository,
        ))
    }

    #[instrument(skip(plan))]
    async fn remove_shown(&self, plan: RemovalPlan) -> EventStream {
        let package_name = plan.package_name().to_string();
        self.execute_operation_with_deps(
            OperationType::PackageRemove,
            &package_name,
            OperationContext::default(),
            1, // Remove
            move |repo, _, config, sender, mut progress, _token| async move {
                // The plan was shown and confirmed some time ago, so what depends
                // on the spec is checked again before anything is removed.
                if let Some(failure) = remove::dependents_since(&plan, &repo) {
                    return OperationResult::Failure(failure);
                }
                remove::remove_planned(plan, &repo, &config, &sender, &mut progress).await
            },
        )
    }

    async fn spec_info(&self, package_name: &str) -> EventStream {
        let package_name_owned = package_name.to_string();
        let git = self.git_provider.clone();
        self.execute_operation_with_deps(
            OperationType::SpecInfo,
            package_name,
            OperationContext::default(),
            2, // Load package + gather info
            move |repo, _, config, sender, mut progress, _token| async move {
                info::handle_spec_info(
                    &package_name_owned,
                    &repo,
                    &config,
                    &git,
                    &sender,
                    &mut progress,
                )
                .await
            },
        )
    }

    async fn list(&self, show_all: bool) -> EventStream {
        let git = self.git_provider.clone();
        self.execute_operation_with_deps(
            OperationType::SpecList,
            "",
            OperationContext::default(),
            2, // Load packages + emit items
            move |repo, _, config, sender, mut progress, _token| async move {
                spec_list::handle_spec_list(&repo, &config, &git, &sender, &mut progress, show_all)
                    .await
            },
        )
    }

    async fn search(&self, pattern: &str) -> EventStream {
        let pattern = pattern.to_string();
        let git = self.git_provider.clone();
        self.execute_operation_with_deps(
            OperationType::SpecSearch,
            "",
            OperationContext::default(),
            2, // Load packages + filter/emit
            move |repo, _, config, sender, mut progress, _token| async move {
                spec_search::handle_spec_search(
                    &repo,
                    &config,
                    &git,
                    &sender,
                    &mut progress,
                    &pattern,
                )
                .await
            },
        )
    }

    async fn validate_all(&self) -> EventStream {
        let dotfiles_repo = self.dotfiles_repository.clone();
        self.execute_operation_with_deps(
            OperationType::SpecValidateAll,
            "",
            OperationContext::default(),
            2, // Load packages + validate each
            move |repo, _, config, sender, mut progress, _token| async move {
                validate_all::handle_validate_all(
                    &repo,
                    &dotfiles_repo,
                    &config,
                    &sender,
                    &mut progress,
                )
                .await
            },
        )
    }
}

impl<R, CR, G> PackageService for PackageServiceImpl<R, CR, G>
where
    R: PackageRepository + Clone + std::fmt::Debug + Send + Sync + 'static,
    CR: CommandRunner + Clone + std::fmt::Debug + Send + Sync + 'static,
    G: GitStatusProvider + Clone + std::fmt::Debug + Send + Sync + 'static,
{
    #[instrument]
    async fn check(&self, package_name: &str) -> EventStream {
        let package_name_owned = package_name.to_string();
        self.execute_operation_with_deps(
            OperationType::PackageCheck,
            package_name,
            OperationContext::default(),
            3, // Load package + check environment + run check command
            move |repo, command_runner, config, sender, mut progress, token| async move {
                check::handle_check(
                    &package_name_owned,
                    &repo,
                    &config,
                    &command_runner,
                    &sender,
                    &mut progress,
                    &token,
                )
                .await
            },
        )
    }

    #[instrument]
    async fn installed_by(&self, package_name: &str) -> EventStream {
        let package_name_owned = package_name.to_string();
        self.execute_operation_with_deps(
            OperationType::PackageInstalledBy,
            package_name,
            OperationContext::default(),
            3, // Load package + check environment + run installed-by command
            move |repo, command_runner, config, sender, mut progress, token| async move {
                installed_by::handle_installed_by(
                    &package_name_owned,
                    &repo,
                    &config,
                    &command_runner,
                    &sender,
                    &mut progress,
                    &token,
                )
                .await
            },
        )
    }

    #[instrument]
    async fn installed_by_all(&self) -> EventStream {
        self.execute_operation_with_deps(
            OperationType::PackageInstalledBy,
            "",
            OperationContext::default(),
            1,
            move |repo, command_runner, config, sender, mut progress, token| async move {
                installed_by::handle_installed_by_all(
                    &repo,
                    &config,
                    &command_runner,
                    &sender,
                    &mut progress,
                    &token,
                )
                .await
            },
        )
    }

    #[instrument]
    async fn install(&self, package_name: &str, options: InstallOptions) -> EventStream {
        let what = InstallRun::One(package_name.to_string(), options);
        self.start_install(what, false, drop)
    }

    #[instrument]
    async fn install_all(&self, dry_run: bool) -> EventStream {
        self.start_install(InstallRun::All { dry_run }, false, drop)
    }

    async fn list(&self, scope: ListScope) -> EventStream {
        self.execute_operation_with_deps(
            OperationType::PackageList,
            "",
            OperationContext::default(),
            2, // Load packages + check status
            move |repo, command_runner, config, sender, mut progress, token| async move {
                list::handle_list(
                    &repo,
                    &config,
                    &command_runner,
                    &sender,
                    &mut progress,
                    scope,
                    &token,
                )
                .await
            },
        )
    }

    async fn status(&self, package_name: &str) -> EventStream {
        let package_name_owned = package_name.to_string();
        self.execute_operation_with_deps(
            OperationType::PackageStatus,
            package_name,
            OperationContext::default(),
            2, // Load package + check status (including dependencies)
            move |repo, command_runner, config, sender, mut progress, token| async move {
                info::handle_status(
                    &package_name_owned,
                    &repo,
                    &config,
                    &command_runner,
                    &sender,
                    &mut progress,
                    &token,
                )
                .await
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{collisions_unchecked_warning, skipped_spec_warning};
    use crate::package::port::{PackageParseError, PackageParseKind};

    // Each spec file the warning names is a path part, never words of its
    // sentence: the fixture's file name holds U+200B, which `values_of` refuses
    // in a text part. The dotfiles directory is selfie's own words.
    #[test]
    fn the_collisions_warning_names_each_spec_file_as_a_path() {
        use crate::package::event::{BaseKind, UncheckedSource};
        let warning = collisions_unchecked_warning(&[
            UncheckedSource::SpecFile {
                base: BaseKind::PackageDirectory,
                file: "t\u{200b}ool.yml".to_string(),
            },
            UncheckedSource::DotfilesDirectory,
            UncheckedSource::SpecFile {
                base: BaseKind::DotfilesDirectory,
                file: "rc\u{200b}.yml".to_string(),
            },
        ]);
        assert_eq!(
            crate::parts::values_of(&warning),
            ["packages/t\u{200b}ool.yml", "dotfiles/rc\u{200b}.yml"]
        );
        assert_eq!(
            warning.to_string(),
            "Collisions with these were not checked, since selfie could not use them: \
             packages/t\u{200b}ool.yml, the dotfiles directory, dotfiles/rc\u{200b}.yml"
        );
    }

    // Every kind, not just the one an end-to-end test happens to reach.
    //
    // A `PackageParseKind` has no path field, so no kind can name the file in its
    // own wording. What it can do is carry one at runtime, which the type cannot
    // prevent and this test does not cover:
    // `a_payload_carrying_the_path_doubles_it` states that boundary.
    #[test]
    fn every_kind_names_the_package_file_exactly_once() {
        let path = std::path::PathBuf::from("/test/packages/ghost.yml");
        let yaml_failure = crate::yaml::parse::<crate::package::Package>("name: [oops")
            .expect_err("fixture must fail to parse");

        let cases: Vec<(&str, PackageParseKind)> = vec![
            (
                "Yaml",
                PackageParseKind::Yaml {
                    cause: yaml_failure,
                },
            ),
            (
                "Io",
                PackageParseKind::Io {
                    cause: std::io::Error::other("permission denied").into(),
                },
            ),
            (
                "Unreadable",
                PackageParseKind::Unreadable(
                    crate::package::port::UnreadableSpecFile::HomeDirectory,
                ),
            ),
            (
                "IrregularFile",
                PackageParseKind::IrregularFile {
                    kind: crate::fs::IrregularKind::Fifo,
                },
            ),
            (
                "Refused",
                PackageParseKind::Refused(crate::package::port::RefusedSpecFile::Symlink(
                    crate::package::port::SymlinkReason { to: None },
                )),
            ),
            (
                "InvalidName",
                PackageParseKind::InvalidName {
                    name: "ghost".to_string(),
                },
            ),
        ];

        for (kind, parse_kind) in cases {
            let error = PackageParseError::new(path.clone(), parse_kind);
            let message = skipped_spec_warning(&error).to_string();
            let count = message.matches("/test/packages/ghost.yml").count();
            assert_eq!(count, 1, "{kind}: named {count} times in: {message}");
        }
    }

    // The boundary of the invariant above. `Io`, `Refused` and `Unreadable` can
    // carry a path of their own, so a payload can arrive already naming the file,
    // and the warning then says it twice.
    //
    // Left open deliberately: closing it means inspecting a payload's text for the
    // path before prefixing, which is the string-matching this area was rewritten
    // to remove. The constraint sits on whoever builds these kinds, and the one
    // production builder is held to it by `a_real_unreadable_spec_is_named_once`.
    #[test]
    fn a_payload_carrying_the_path_doubles_it() {
        let path = std::path::PathBuf::from("/test/packages/ghost.yml");

        let retagged: Vec<(&str, PackageParseKind)> = vec![
            (
                "Io",
                PackageParseKind::Io {
                    cause: crate::fs::IoFailure::at(
                        &path,
                        std::io::Error::other("permission denied"),
                    ),
                },
            ),
            (
                "Refused",
                PackageParseKind::Refused(crate::package::port::RefusedSpecFile::Symlink(
                    crate::package::port::SymlinkReason {
                        to: Some(path.clone()),
                    },
                )),
            ),
            (
                "Unreadable",
                PackageParseKind::Unreadable(
                    crate::package::port::UnreadableSpecFile::CannotCreateIn {
                        directory: path.clone(),
                        cause: std::io::Error::other("could not be opened").into(),
                    },
                ),
            ),
        ];

        for (kind, parse_kind) in retagged {
            let error = PackageParseError::new(path.clone(), parse_kind);
            let message = skipped_spec_warning(&error).to_string();
            let count = message.matches("/test/packages/ghost.yml").count();
            assert_eq!(
                count, 2,
                "{kind}: a re-tagged payload must double the path, or the count \
                 above is no longer checking anything: {message}"
            );
        }
    }
}
