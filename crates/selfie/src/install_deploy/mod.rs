//! Installing packages and deploying their dotfiles in one run.
//!
//! [`InstallDeployService`] is the port and [`InstallDeployServiceImpl`] its
//! adapter, which runs the install a [`PackageService`](crate::package::PackageService)
//! runs and then the deploy a
//! [`DotfileService`](crate::dotfile_service::port::DotfileService) runs.

pub mod port;
pub mod service;

pub use self::port::InstallDeployService;
pub use self::service::InstallDeployServiceImpl;

#[cfg(any(test, feature = "with_mocks"))]
pub use self::port::MockInstallDeployService;
