//! The port for an install that is followed by a deploy of dotfiles.

use std::sync::Arc;

use crate::{
    dotfile_service::port::ConflictResolver,
    package::{InstallOptions, event::EventStream},
};

/// Port for installing packages and then deploying the dotfiles of every
/// package that ended the run installed.
///
/// These are two operations. Each method returns the install's events and a
/// [`DeployStep`], which starts the deploy once the install has ended.
///
/// A package ends the run installed when the run installed it or its check found
/// it already installed, so a dependency or a recommend counts as the package
/// asked for does, also when the install failed part way.
///
/// An install that will not go on to write dotfiles, because it is under sudo,
/// fails before it installs anything.
#[cfg_attr(any(test, feature = "with_mocks"), mockall::automock)]
pub trait InstallDeployService: Send + Sync {
    /// Install a package as [`PackageService::install`](crate::package::PackageService::install)
    /// does.
    fn install(
        &self,
        package_name: &str,
        options: InstallOptions,
    ) -> impl Future<Output = InstallThenDeploy> + Send;

    /// Install as [`PackageService::install_all`](crate::package::PackageService::install_all)
    /// does. The deploy then covers every package whose check says it is
    /// installed, not only those the run installed.
    ///
    /// With `dry_run`, both operations report what they would do, and write
    /// nothing.
    fn install_all(&self, dry_run: bool) -> impl Future<Output = InstallThenDeploy> + Send;
}

/// An install under way, and the deploy to start after it.
pub struct InstallThenDeploy {
    /// The install's events, which are those of an install without a deploy.
    pub install: EventStream,
    /// The deploy, to start once `install` has ended.
    pub deploy: DeployStep,
}

type Start = Box<dyn FnOnce(Option<Arc<dyn ConflictResolver>>) -> Option<EventStream> + Send>;

/// The deploy that follows an install.
#[must_use = "the dotfiles deploy only when the step is started"]
pub struct DeployStep(Start);

impl DeployStep {
    /// A step that calls `start` when it is started.
    pub fn new(
        start: impl FnOnce(Option<Arc<dyn ConflictResolver>>) -> Option<EventStream> + Send + 'static,
    ) -> Self {
        Self(Box::new(start))
    }

    /// Start the deploy and return its events. Call this once the install's stream
    /// has given its result or ended: before that there is nothing to deploy, and
    /// the answer is `None`.
    ///
    /// `None` too when the install was canceled, was refused, or read no spec.
    /// Otherwise the deploy starts even when no package ended the run installed,
    /// and says so. Before anything is deployed,
    /// [`PackageEvent::DotfilesLeftOut`](crate::package::event::PackageEvent::DotfilesLeftOut)
    /// names each package of the run whose dotfiles it does not deploy.
    ///
    /// A target whose content selfie did not write, or that was edited since, is a
    /// conflict. `conflict_resolver` answers for each one, and with `None` each is
    /// left as it is and reported. No option overwrites without asking.
    // The resolver is a parameter, not a `DeployOptions`, whose `auto_accept` would
    // let a caller overwrite targets nobody was asked about.
    #[must_use]
    pub fn start(
        self,
        conflict_resolver: Option<Arc<dyn ConflictResolver>>,
    ) -> Option<EventStream> {
        (self.0)(conflict_resolver)
    }
}
