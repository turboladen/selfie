//! The port for an install that also deploys dotfiles.

use std::sync::Arc;

use crate::{
    dotfile_service::port::ConflictResolver,
    package::{InstallOptions, event::EventStream},
};

/// Port for installing packages and then deploying the dotfiles of every
/// package that ended the run installed.
///
/// A package ends the run installed when the run installed it or its check found
/// it already installed, so a dependency or a recommend counts as the package
/// asked for does. They deploy in the order the run settled them, also when the
/// install failed part way.
///
/// A target whose content selfie did not write, or that was edited since, is a
/// conflict. `conflict_resolver` answers for each one, and with `None` each is
/// left as it is and reported. No option overwrites without asking.
///
/// The stream ends with one result,
/// [`OperationResult::InstallAndDeploy`](crate::package::event::OperationResult::InstallAndDeploy),
/// which holds how each half ended and names the packages whose dotfiles were
/// not deployed, leaving out any that has none in this environment. A run that will not write dotfiles, because it is under sudo,
/// fails before it installs anything. A cancel during the install deploys
/// nothing.
// The resolver is a parameter, not a `DeployOptions`, whose `auto_accept` would
// let a caller overwrite targets nobody was asked about.
#[cfg_attr(any(test, feature = "with_mocks"), mockall::automock)]
pub trait InstallDeployService: Send + Sync {
    /// Install a package as [`PackageService::install`](crate::package::PackageService::install)
    /// does, then deploy.
    fn install(
        &self,
        package_name: &str,
        options: InstallOptions,
        conflict_resolver: Option<Arc<dyn ConflictResolver>>,
    ) -> impl Future<Output = EventStream> + Send;

    /// Install as [`PackageService::install_all`](crate::package::PackageService::install_all)
    /// does, then deploy. That covers every package whose check says it is
    /// installed, not only those the run installed.
    ///
    /// With `dry_run`, report what both halves would do, and write nothing.
    fn install_all(
        &self,
        dry_run: bool,
        conflict_resolver: Option<Arc<dyn ConflictResolver>>,
    ) -> impl Future<Output = EventStream> + Send;
}
