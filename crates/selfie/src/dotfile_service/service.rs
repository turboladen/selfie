//! The [`DotfileService`] port's adapter.
//!
//! Holds [`DotfileServiceImpl`], which collects the packages an operation covers
//! from the package repository and the standalone dotfiles directory, then hands
//! each operation to its handler.

use indexmap::IndexSet;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    commands::CommandRunner,
    config::SelfieConfig,
    fs::filesystem::FileSystem,
    namespace::{NamespaceValidationError, validate_unique_name},
    package::{
        Package,
        event::metadata::OperationType,
        event::{
            EventSender, EventStream, OperationContext, OperationFailure, OperationResult,
            OperationSuccess, PackageEvent, RefusedSpec, Settle, create_settling_event_stream,
        },
        port::{PackageListError, PackageRepository},
    },
    privilege::{Privilege, SudoPolicy, SudoRefusal, WriteScope},
};

use super::deploy_run::{DeployContext, Scope, handle_deploy};
use super::drift::handle_check_drift;
use super::orphan::Catalog;
use super::port::{DeployOptions, DotfileService, TrackMode};
use super::track::{TrackRequest, handle_track_for_package, handle_track_standalone};
use super::unread::Unread;
use crate::package::SpecOrigin;
use crate::package::collect::unchecked::collect_others;
use crate::package::collect::warning::{CollectionRefusal, Finding, no_such_package};
use crate::package::collect::{Collected, collect_all_packages};

/// Whether `package` is the one `folded_name`, already lowercased, names.
///
/// A package is named by its spec file, with case folded, as package lookup
/// resolves a name. The YAML `name:` field does not decide it.
fn is_named(package: &Package, folded_name: &str) -> bool {
    package
        .spec_name()
        .is_some_and(|spec_name| spec_name == folded_name)
}

/// Whether `package` is the package spec an install by `folded_name` means. A
/// standalone dotfile spec of that name is not: an install never installs one.
fn is_installable_as(package: &Package, folded_name: &str) -> bool {
    package.origin() == SpecOrigin::PackageDirectory && is_named(package, folded_name)
}

/// Concrete implementation of the [`DotfileService`] trait
///
/// Coordinates between the package repository, file system, and application
/// configuration to deploy dotfiles and check for drift.
///
/// Reads a second repository for standalone dotfiles (the `dotfiles/` directory)
/// alongside the package repository.
#[derive(Debug, Clone)]
pub struct DotfileServiceImpl<R, F, CR, P> {
    package_repository: R,
    dotfiles_repository: R,
    filesystem: F,
    /// Runs the commands that produce secret-bearing dotfile content.
    runner: CR,
    config: SelfieConfig,
    /// Token used to signal graceful cancellation of in-flight operations.
    cancellation_token: CancellationToken,
    /// Whether this process reached root through `sudo`, and whether that was
    /// asked for.
    sudo_policy: SudoPolicy<P>,
}

impl<R, F, CR, P> DotfileServiceImpl<R, F, CR, P>
where
    R: PackageRepository + Clone + Send + Sync + 'static,
    F: FileSystem + Clone + Send + Sync + 'static,
    CR: CommandRunner + Clone + Send + Sync + 'static,
    P: Privilege,
{
    /// Create a new dotfile service instance
    ///
    /// `cancellation_token` is required rather than defaulted, mirroring
    /// [`PackageServiceImpl::new`](crate::package::service::PackageServiceImpl::new).
    /// Deploy runs the user's provider commands, so an adapter that cannot supply
    /// a live token has to say so at its own boundary — where it is visible —
    /// instead of a fresh token being conjured deep in the resolve path, which is
    /// what made Ctrl+C a no-op here for as long as this path could run commands.
    ///
    /// `sudo_policy` is required for the same reason. Sniffing the environment
    /// inline would leave the MCP server — a second driving adapter that needs
    /// the same refusal — to repeat the rule, and would leave no way to test
    /// "running under sudo" short of running the suite as root.
    ///
    /// `dotfiles_repository`, which shares `package_repository`'s type and so
    /// must follow it, reads the standalone dotfiles directory. `list`,
    /// `deploy`, `deploy_all` and `check_drift` read it alongside the package
    /// repository, and `track_standalone` writes a new spec into it. Pass it
    /// whether or not its directory exists: each of those operations decides for
    /// itself what a missing or unlistable directory means.
    pub fn new(
        package_repository: R,
        dotfiles_repository: R,
        filesystem: F,
        runner: CR,
        config: SelfieConfig,
        cancellation_token: CancellationToken,
        sudo_policy: SudoPolicy<P>,
    ) -> Self {
        Self {
            package_repository,
            dotfiles_repository,
            filesystem,
            runner,
            config,
            cancellation_token,
            sudo_policy,
        }
    }

    /// A copy of this service whose operations are canceled by
    /// `cancellation_token` instead of the token it was built with.
    #[must_use]
    pub fn with_cancellation(&self, cancellation_token: CancellationToken) -> Self
    where
        Self: Clone,
    {
        Self {
            cancellation_token,
            ..self.clone()
        }
    }

    /// The refusal this run must report instead of writing anything, if any.
    ///
    /// Every caller evaluates this *before* building the event stream, so `P`
    /// itself never enters the spawned task — only the plain [`SudoRefusal`]
    /// does. `Send + Sync` are still required, because the policy is a field of a
    /// service the trait declares `Send + Sync`; what evaluating early buys is
    /// that the [`DotfileService`] impl needs no `'static`, `Clone` or `Debug`
    /// bound on `P`, which the other three ports all carry.
    ///
    /// That is a claim about the trait impl and not about the type. `Clone` is
    /// derived, so cloning the service still requires `P: Clone` — which is why
    /// the MCP server's `RealPrivilege` has it. A `P` with none of the three can
    /// drive every method here; it just cannot be cloned along with the service.
    fn sudo_refusal(&self) -> Option<SudoRefusal> {
        self.sudo_policy.refusal(WriteScope::Dotfiles)
    }

    /// What a deploy by this service runs on.
    ///
    /// # Errors
    ///
    /// The [`SudoRefusal`] to report when this run may not write dotfiles.
    pub(crate) fn deployer(&self) -> Result<Deployer<R, F, CR>, SudoRefusal> {
        if let Some(refusal) = self.sudo_refusal() {
            return Err(refusal);
        }
        Ok(Deployer {
            package_repository: self.package_repository.clone(),
            dotfiles_repository: self.dotfiles_repository.clone(),
            filesystem: self.filesystem.clone(),
            runner: self.runner.clone(),
            config: self.config.clone(),
            cancellation_token: self.cancellation_token.clone(),
        })
    }

    /// Create an event stream from an async operation.
    ///
    /// Delegates to the shared [`crate::package::event::create_event_stream`] utility.
    fn create_event_stream<Func, Fut>(f: Func) -> EventStream
    where
        Func: FnOnce(mpsc::Sender<PackageEvent>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        crate::package::event::create_event_stream(f)
    }

    /// Create an event stream whose operation can wait for its consumer.
    ///
    /// Delegates to [`create_settling_event_stream`].
    fn create_settling_event_stream<Func, Fut>(f: Func) -> EventStream
    where
        Func: FnOnce(mpsc::Sender<PackageEvent>, Settle) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        create_settling_event_stream(f)
    }
}

impl<R, F, CR, P> DotfileServiceImpl<R, F, CR, P>
where
    R: PackageRepository + Clone + std::fmt::Debug + Send + Sync + 'static,
    F: FileSystem + Clone + std::fmt::Debug + Send + Sync + 'static,
    CR: CommandRunner + Clone + std::fmt::Debug + Send + Sync + 'static,
    P: Privilege + Send + Sync,
{
    /// Deploy every package, or only the one named by `filter`.
    fn deploy_matching(&self, filter: Option<String>, options: DeployOptions) -> EventStream {
        let environment = self.config.environment().to_string();
        // Refused before collecting, so a run that will write nothing does not
        // read and parse every spec in both repositories first.
        let prepared = match self.deployer() {
            Err(refusal) => Err(OperationFailure::Privilege(refusal)),
            Ok(deployer) => match deployer.collect() {
                Ok(collected) => Ok((deployer, collected)),
                Err(error) => Err(OperationFailure::PackageList(error)),
            },
        };

        Self::create_settling_event_stream(move |tx, settle| async move {
            let sender = EventSender::new_with_context(
                tx,
                OperationType::DotfileDeploy,
                filter.clone().unwrap_or_default(),
                environment,
                OperationContext::default(),
            );

            sender.send_started().await;

            let selection = filter.map_or(Selection::All, Selection::Named);
            let result = match prepared {
                Ok((deployer, collected)) => {
                    deployer
                        .deploy(collected, selection, &options, &sender, &settle)
                        .await
                }
                Err(failure) => Some(OperationResult::Failure(failure)),
            };

            // A collection failure is a failure however the token stands; only the
            // handler says whether the run itself was canceled, as drift's does.
            match result {
                Some(result) => sender.send_completed(result).await,
                None => {
                    sender
                        .send_canceled(crate::package::event::Cancellation::Deploy)
                        .await
                }
            }
        })
    }
}

/// Which packages a deploy covers.
pub(crate) enum Selection {
    /// Every package.
    All,
    /// The one package the user named.
    Named(String),
    /// The packages an install ended with, in the order to deploy them.
    Installed(Vec<String>),
}

/// Everything a deploy runs on, held only by a run that may write dotfiles.
// The fields are private and `DotfileServiceImpl::deployer`, which asks the sudo
// policy first, is the one place that builds this. No caller can deploy without
// that check.
#[derive(Debug, Clone)]
pub(crate) struct Deployer<R, F, CR> {
    package_repository: R,
    dotfiles_repository: R,
    filesystem: F,
    runner: CR,
    config: SelfieConfig,
    cancellation_token: CancellationToken,
}

impl<R, F, CR> Deployer<R, F, CR>
where
    R: PackageRepository,
    F: FileSystem,
    CR: CommandRunner,
{
    /// Read every spec a deploy looks at.
    ///
    /// # Errors
    ///
    /// [`PackageListError`] when the package directory cannot be listed.
    pub(crate) fn collect(&self) -> Result<Collected, PackageListError> {
        collect_all_packages(
            &self.package_repository,
            &self.dotfiles_repository,
            self.config.dotfiles_directory_is_expected(),
            self.config.environment(),
        )
    }

    /// Whether the package `name` in `collected` has a dotfile to deploy in this
    /// environment. False when no usable package spec has that name, even when a
    /// standalone dotfile spec does.
    pub(crate) fn has_dotfiles(&self, collected: &Collected, name: &str) -> bool {
        let folded_name = name.to_lowercase();
        let home = super::classify::ResolvedHome::of(&self.filesystem);
        collected
            .packages
            .iter()
            .filter(|package| is_installable_as(package, &folded_name))
            .any(|package| {
                !package
                    .effective_dotfiles(&home, Some(self.config.environment()))
                    .is_empty()
            })
    }

    /// Deploy the packages in `collected` that `selection` covers. `None` when
    /// the run was canceled part way.
    pub(crate) async fn deploy(
        &self,
        collected: Collected,
        selection: Selection,
        options: &DeployOptions,
        sender: &EventSender,
        settle: &Settle,
    ) -> Option<OperationResult> {
        let shortfall = super::orphan::shortfall(&collected);
        let refusals: Vec<CollectionRefusal> = collected.refusals().cloned().collect();
        let Collected {
            packages,
            findings,
            unrefused_ambiguities,
            ..
        } = collected;
        let no_such = |name: &str, among: &[Package]| {
            no_such_package(name, among, &findings, &unrefused_ambiguities)
        };
        let find = |folded_name: &str, answers: fn(&Package, &str) -> bool| {
            packages
                .iter()
                .filter(|package| answers(package, folded_name))
                .cloned()
                .collect::<Vec<Package>>()
        };
        // Drained first, in the order found, so a skipped spec's own reason
        // precedes the failure it explains. A named deploy sends no finding about
        // a name it was not asked for, and counts none of the refusals: its own
        // is the failure. It does not send an ambiguity either, since its failure
        // already names the files. `handle_deploy` names what it could not check
        // for a shared target, once it is known to be deploying something.
        for finding in &findings {
            let reported = match &selection {
                Selection::All => true,
                Selection::Named(name) => finding.reported_for(name),
                Selection::Installed(names) => names.iter().any(|name| finding.reported_for(name)),
            };
            if reported {
                finding.send(sender).await;
            }
        }

        // The catalog keeps every package beside the selection: whether a record
        // is orphaned is asked of every package, since another may deploy to the
        // same target.
        //
        // Deploying everything carries on with what it could collect and counts
        // what collection refused as refusals. A deploy by name lost nothing to
        // those, so it counts none, and only names them as unchecked.
        let selected;
        let (selected, scope): (&[Package], Scope) = match selection {
            Selection::All => (&packages, Scope::All(refusals)),
            Selection::Named(name) => {
                let folded_name = name.to_lowercase();
                selected = find(&folded_name, is_named);
                // A name matching nothing has nothing to deploy. Completing as a
                // success with every count at zero would read as "already up to
                // date" to a user who mistyped the name.
                if selected.is_empty() {
                    return Some(OperationResult::Failure(no_such(&name, &packages)));
                }
                (&selected, Scope::Named(folded_name, refusals))
            }
            Selection::Installed(installed) => {
                // Two spellings of one name are one package, deployed once.
                let names: IndexSet<String> =
                    installed.iter().map(|name| name.to_lowercase()).collect();
                let mut found = Vec::new();
                let mut missing = Vec::new();
                for name in &names {
                    // An install command can remove a spec, and a standalone
                    // spec of the same name must not then be deployed for it.
                    let matching = find(name, is_installable_as);
                    if matching.is_empty() {
                        // Without the standalone specs, or the failure would
                        // offer the one of that name as the package.
                        let installable: Vec<Package> = packages
                            .iter()
                            .filter(|package| package.origin() == SpecOrigin::PackageDirectory)
                            .cloned()
                            .collect();
                        missing.push((name.clone(), no_such(name, &installable)));
                    }
                    found.extend(matching);
                }
                selected = found;
                let scope = Scope::Installed {
                    names: names.into_iter().collect(),
                    missing,
                    refusals,
                };
                (&selected, scope)
            }
        };
        let ctx = DeployContext {
            filesystem: &self.filesystem,
            runner: &self.runner,
            config: &self.config,
            sender,
            options,
            settle,
            token: &self.cancellation_token,
        };
        let catalog = Catalog {
            packages: &packages,
            shortfall,
        };
        handle_deploy(selected, &ctx, scope, catalog).await
    }
}

impl<R, F, CR, P> DotfileService for DotfileServiceImpl<R, F, CR, P>
where
    R: PackageRepository + Clone + std::fmt::Debug + Send + Sync + 'static,
    F: FileSystem + Clone + std::fmt::Debug + Send + Sync + 'static,
    CR: CommandRunner + Clone + std::fmt::Debug + Send + Sync + 'static,
    P: Privilege + Send + Sync,
{
    async fn deploy_all(&self, options: DeployOptions) -> EventStream {
        self.deploy_matching(None, options)
    }

    async fn deploy(&self, name: &str, options: DeployOptions) -> EventStream {
        self.deploy_matching(Some(name.to_string()), options)
    }

    async fn check_drift(&self) -> EventStream {
        let collected = collect_all_packages(
            &self.package_repository,
            &self.dotfiles_repository,
            self.config.dotfiles_directory_is_expected(),
            self.config.environment(),
        );
        let fs = self.filesystem.clone();
        let config = self.config.clone();
        // The caller's live token, cloned as `deploy_matching` clones it. A fresh
        // one here would leave Ctrl+C with nothing to reach.
        let token = self.cancellation_token.clone();

        Self::create_event_stream(move |tx| async move {
            let sender = EventSender::new_with_context(
                tx,
                OperationType::DotfileDrift,
                String::new(),
                config.environment().to_string(),
                OperationContext::default(),
            );

            sender.send_started().await;

            let outcome = match collected {
                Ok(collected) => {
                    let shortfall = super::orphan::shortfall(&collected);
                    let refused: Vec<CollectionRefusal> = collected.refusals().cloned().collect();
                    let Collected {
                        packages, findings, ..
                    } = collected;
                    // Carries on with what it could collect, and
                    // `handle_check_drift` counts what collection refused.
                    for finding in &findings {
                        finding.send(&sender).await;
                    }
                    let catalog = Catalog {
                        packages: &packages,
                        shortfall,
                    };
                    handle_check_drift(catalog, &fs, &config, &sender, &token, &refused).await
                }
                Err(e) => Some(OperationResult::Failure(
                    crate::package::event::OperationFailure::PackageList(e),
                )),
            };

            // The handler says whether it stopped part way; the token is not asked
            // again here. A run that finished is a whole answer even if the token
            // was canceled after it, and a collection failure is a failure however
            // the token stands.
            match outcome {
                Some(result) => sender.send_completed(result).await,
                None => {
                    sender
                        .send_canceled(crate::package::event::Cancellation::DriftCheck)
                        .await
                }
            }
        })
    }

    async fn list(&self) -> EventStream {
        // The collection deploy makes, so the listing shows what deploy would use
        // and says what deploy says about every file it would not.
        let collected = collect_all_packages(
            &self.package_repository,
            &self.dotfiles_repository,
            self.config.dotfiles_directory_is_expected(),
            self.config.environment(),
        );
        let config = self.config.clone();

        Self::create_event_stream(move |tx| async move {
            let sender = EventSender::new_with_context(
                tx,
                OperationType::DotfileList,
                String::new(),
                config.environment().to_string(),
                OperationContext::default(),
            );

            sender.send_started().await;

            let result = match collected {
                Ok(collected) => {
                    // A directory selfie found and could not list is fatal HERE.
                    // Deploy and drift still have the package dotfiles to act on,
                    // so they count it as a refusal and carry on. A listing has
                    // nothing to carry on to except a table missing every
                    // standalone dotfile.
                    let unreadable = collected
                        .refusals()
                        .any(CollectionRefusal::is_unreadable_directory);
                    let Collected {
                        packages,
                        findings,
                        unrefused_ambiguities,
                        ..
                    } = collected;

                    // Drained before the listing is sent, so a consumer reading
                    // events in order has the caveats in hand before the answer
                    // they qualify. An ambiguous name is not sent: its files are
                    // refused rows of the listing itself.
                    let mut unread = Unread::default();
                    let unloadable: Vec<&std::path::Path> = findings
                        .iter()
                        .filter_map(|finding| match finding {
                            Finding::Refusal(CollectionRefusal::UnloadableSpec {
                                error, ..
                            }) => Some(error.package_path()),
                            _ => None,
                        })
                        .collect();
                    // A file that did not parse keeps its own row.
                    let refuse_name =
                        |unread: &mut Unread, name: &str, paths: &[std::path::PathBuf]| {
                            for path in paths
                                .iter()
                                .filter(|path| !unloadable.contains(&path.as_path()))
                            {
                                unread.refuse(RefusedSpec::ambiguous_file(name, path, paths));
                            }
                        };
                    for finding in &findings {
                        match finding {
                            Finding::Refusal(CollectionRefusal::AmbiguousName {
                                name,
                                paths,
                                ..
                            }) => {
                                refuse_name(&mut unread, name, paths);
                            }
                            Finding::Refusal(CollectionRefusal::UnloadableSpec { error, base }) => {
                                unread.unparsable(error, &config.directory_of(*base));
                                finding.send(&sender).await;
                            }
                            _ => finding.send(&sender).await,
                        }
                    }
                    // The listing spans every environment, so a name deploy leaves
                    // unmentioned here, its files declaring no dotfiles in this
                    // one, is refused rows too.
                    for (name, paths, _) in &unrefused_ambiguities {
                        refuse_name(&mut unread, name, paths);
                    }

                    if unreadable {
                        return sender
                            .send_completed(OperationResult::Failure(
                                crate::package::event::OperationFailure::DotfilesUnlisted,
                            ))
                            .await;
                    }

                    // Not `spec_refusal`: this listing spans every environment,
                    // so a reason keyed to one would refuse a package for a
                    // question the table never asks, while a shadowing key in
                    // ANY of them empties a list it would show as simply absent.
                    let mut listable = Vec::new();
                    for package in packages {
                        if let Some(reason) = package.every_environment_refusal() {
                            unread.refuse(RefusedSpec::new(&package, &reason));
                        } else if !package.dotfiles_with_scope().is_empty() {
                            listable.push(package);
                        }
                    }

                    let packages = listable;
                    let count = packages.len();
                    let (refused, gaps) = unread.finish();

                    sender
                        .send_dotfile_list(crate::package::event::DotfileListData {
                            current_environment: config.environment().to_string(),
                            packages,
                            refused,
                            package_directory: config.package_directory().display().to_string(),
                            dotfiles_directory: config.dotfiles_directory().display().to_string(),
                        })
                        .await;

                    OperationResult::Success(OperationSuccess::DotfilesListed {
                        package_count: count,
                        gaps,
                    })
                }
                Err(e) => OperationResult::Failure(
                    crate::package::event::OperationFailure::PackageList(e),
                ),
            };

            sender.send_completed(result).await;
        })
    }

    async fn track_standalone(
        &self,
        name: &str,
        target_path: &str,
        mode: TrackMode,
    ) -> Result<EventStream, NamespaceValidationError> {
        validate_unique_name(name, &self.package_repository, &self.dotfiles_repository)?;

        let refusal = self.sudo_refusal();
        // A directory configured as both is read as the package directory, so a
        // standalone spec written there declares no environment and deploy
        // refuses it. The track is refused before anything is written.
        let shared_directory = crate::package::collect::same_directory(
            &self.package_repository,
            &self.dotfiles_repository,
        );
        let package_repo = self.package_repository.clone();
        let dotfiles_repo = self.dotfiles_repository.clone();
        let fs = self.filesystem.clone();
        let config = self.config.clone();
        let name = name.to_string();
        let target_path = target_path.to_string();

        Ok(Self::create_event_stream(move |tx| async move {
            let sender = EventSender::new_with_context(
                tx,
                OperationType::DotfileTrack,
                name.clone(),
                config.environment().to_string(),
                OperationContext::default(),
            );
            sender.send_started().await;

            let result = match refusal {
                Some(refusal) => OperationResult::Failure(OperationFailure::Privilege(refusal)),
                None if shared_directory => {
                    OperationResult::Failure(OperationFailure::UnusableDotfilesDirectory(
                        crate::package::event::TrackDirectoryRefusal::SharedWithPackages(
                            config.dotfiles_directory().to_path_buf(),
                        ),
                    ))
                }
                None => {
                    handle_track_standalone(
                        &name,
                        TrackRequest {
                            target_path: &target_path,
                            mode,
                        },
                        || collect_others(&package_repo, &dotfiles_repo, &config),
                        &dotfiles_repo,
                        &fs,
                        &sender,
                        &config,
                    )
                    .await
                }
            };

            sender.send_completed(result).await;
        }))
    }

    async fn track_for_package(
        &self,
        package_name: &str,
        target_path: &str,
        mode: TrackMode,
    ) -> EventStream {
        let refusal = self.sudo_refusal();
        let dotfiles_repo = self.dotfiles_repository.clone();
        let repo = self.package_repository.clone();
        let fs = self.filesystem.clone();
        let config = self.config.clone();
        let package_name = package_name.to_string();
        let target_path = target_path.to_string();

        Self::create_event_stream(move |tx| async move {
            let sender = EventSender::new_with_context(
                tx,
                OperationType::DotfileTrack,
                package_name.clone(),
                config.environment().to_string(),
                OperationContext::default(),
            );
            sender.send_started().await;

            let result = match refusal {
                Some(refusal) => OperationResult::Failure(OperationFailure::Privilege(refusal)),
                None => {
                    handle_track_for_package(
                        &package_name,
                        TrackRequest {
                            target_path: &target_path,
                            mode,
                        },
                        || collect_others(&repo, &dotfiles_repo, &config),
                        &repo,
                        &fs,
                        &sender,
                        &config,
                    )
                    .await
                }
            };

            sender.send_completed(result).await;
        })
    }
}
