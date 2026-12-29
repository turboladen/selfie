//! Routing a parsed command line to the handler that serves it.
//!
//! Every handler returns the [`Exit`] its run ended with; `main` turns it into
//! the process's exit code.

pub(crate) mod common;
pub(crate) mod completion;
pub(crate) mod config;
pub(crate) mod dotfiles;
pub(crate) mod package;
pub(crate) mod presentation;
pub(crate) mod spec;
pub(crate) mod sync;
pub(crate) mod validation_display;

use common::{create_install_deploy_service, create_package_service};
use package::list::ListCommand;
use selfie::package::ListScope;
use selfie::sync_service::PushMode;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::config::CliConfig;

use crate::{
    cli::{
        ClapCommands, ConfigSubcommands, DotfilesSubcommands, PackageSubcommands, SpecSubcommands,
        SyncSubcommands,
    },
    display_manager::DisplayManager,
    event_processor::Exit,
};
use completion::generate_completion;

/// Primary command dispatcher that routes to the appropriate command handler
pub(crate) async fn dispatch_command(
    command: &ClapCommands,
    config: &CliConfig,
    display: DisplayManager,
    cancellation_token: CancellationToken,
    fs: &impl selfie::fs::FileSystem,
) -> Exit {
    debug!("Dispatching command: {:?}", command);

    match command {
        ClapCommands::Dotfiles(dotfiles_cmd) => {
            dispatch_dotfiles_command(&dotfiles_cmd.command, config, &display, cancellation_token)
                .await
        }
        ClapCommands::Spec(spec_cmd) => {
            dispatch_spec_command(&spec_cmd.command, config, display, cancellation_token).await
        }
        ClapCommands::Package(package_cmd) => {
            dispatch_package_command(&package_cmd.command, config, display, cancellation_token)
                .await
        }
        ClapCommands::Sync(sync_cmd) => {
            dispatch_sync_command(&sync_cmd.command, config, &display, cancellation_token).await
        }
        ClapCommands::Config(config_cmd) => {
            dispatch_config_command(&config_cmd.command, display, fs)
        }
        ClapCommands::Completion { shell } => {
            generate_completion(*shell);
            Exit::Clean
        }
    }
}

/// Handle spec (definition) commands
///
/// Routes spec-related subcommands to their handlers. Spec operations work
/// with package definition files without executing system commands.
async fn dispatch_spec_command(
    command: &SpecSubcommands,
    config: &CliConfig,
    display: DisplayManager,
    cancellation_token: CancellationToken,
) -> Exit {
    debug!("Handling spec command: {:?}", command);

    let service = create_package_service(config, &display, cancellation_token);
    match command {
        SpecSubcommands::Create {
            package_name,
            interactive,
        } => {
            spec::create::handle_create(&service, package_name, config, &display, *interactive)
                .await
        }
        SpecSubcommands::Remove { package_name, yes } => {
            spec::remove::handle_remove(&service, package_name, &display, *yes).await
        }
        SpecSubcommands::Validate { package_name, all } => {
            if *all {
                spec::validate::handle_validate_all(&service, &display).await
            } else {
                // clap enforces: package_name is required unless --all
                let name = package_name.as_ref().unwrap();
                spec::validate::handle_validate(&service, name, &display).await
            }
        }
        SpecSubcommands::List { all_environments } => {
            spec::list::handle_list(&service, &display, *all_environments).await
        }
        SpecSubcommands::Search { pattern } => {
            spec::search::handle_search(&service, pattern, &display).await
        }
        SpecSubcommands::Info { package_name } => {
            spec::info::handle_info(&service, package_name, &display).await
        }
        SpecSubcommands::Edit { package_name } => {
            spec::edit::handle_edit(&service, package_name, config, &display).await
        }
    }
}

/// Handle package (runtime) commands
///
/// Routes package-related subcommands to their handlers. Package operations
/// execute configured commands on the system.
async fn dispatch_package_command(
    command: &PackageSubcommands,
    config: &CliConfig,
    display: DisplayManager,
    cancellation_token: CancellationToken,
) -> Exit {
    debug!("Handling package command: {:?}", command);

    let service = create_package_service(config, &display, cancellation_token.clone());

    match command {
        PackageSubcommands::Install {
            package_name,
            all,
            dry_run,
            no_recommends,
            deploy_dotfiles,
        } => {
            // clap enforces: package_name is required unless --all
            let what = match package_name {
                Some(name) if !*all => package::install::Install::One {
                    name,
                    options: selfie::package::service::InstallOptions {
                        skip_recommends: *no_recommends,
                    },
                },
                _ => package::install::Install::All { dry_run: *dry_run },
            };
            if *deploy_dotfiles {
                let service = create_install_deploy_service(config, &display, cancellation_token);
                package::install::handle_install_and_deploy(&service, what, config, &display).await
            } else {
                package::install::handle_install(&service, what, config, &display).await
            }
        }
        PackageSubcommands::Check { package_name } => {
            package::check::handle_check(&service, package_name, config, &display).await
        }
        PackageSubcommands::InstalledBy { package_name, all } => {
            if *all {
                package::installed_by::handle_installed_by_all(&service, &display).await
            } else {
                // clap enforces: package_name is required unless --all
                let name = package_name.as_ref().unwrap();
                package::installed_by::handle_installed_by(&service, name, config, &display).await
            }
        }
        PackageSubcommands::List {
            all_environments,
            not_installed,
            conflicts,
        } => {
            // clap refuses any two of the flags together.
            let scope = if *not_installed {
                ListScope::NotInstalled
            } else if *conflicts {
                ListScope::Conflicts
            } else if *all_environments {
                ListScope::AllEnvironments
            } else {
                ListScope::CurrentEnvironment
            };
            ListCommand::new(config, display, scope)
                .handle_command(&service)
                .await
        }
        PackageSubcommands::Status { package_name } => {
            package::status::handle_status(&service, package_name, &display).await
        }
    }
}

/// Handle dotfile management commands
async fn dispatch_dotfiles_command(
    command: &DotfilesSubcommands,
    config: &CliConfig,
    display: &DisplayManager,
    cancellation_token: CancellationToken,
) -> Exit {
    debug!("Handling dotfiles command: {:?}", command);

    match command {
        DotfilesSubcommands::Deploy(args) => {
            dotfiles::deploy::handle_deploy(args, config, display, cancellation_token).await
        }
        DotfilesSubcommands::Drift { name } => {
            dotfiles::drift::handle_drift(name.as_deref(), config, display, cancellation_token)
                .await
        }
        DotfilesSubcommands::List { name } => {
            dotfiles::list::handle_list(name.as_deref(), config, display, cancellation_token).await
        }
        DotfilesSubcommands::Track {
            file,
            package,
            name,
            mode,
        } => {
            let mode = mode.into();
            // clap refuses the two flags together.
            if let Some(package) = package {
                common::handle_track_for_package(
                    package,
                    file,
                    mode,
                    config,
                    display,
                    cancellation_token,
                )
                .await
            } else if let Some(name) = name {
                common::handle_track_standalone(
                    name,
                    file,
                    mode,
                    config,
                    display,
                    cancellation_token,
                )
                .await
            } else {
                dotfiles::track::handle_track(file, mode, config, display, cancellation_token).await
            }
        }
    }
}

/// Handle sync commands
async fn dispatch_sync_command(
    command: &SyncSubcommands,
    config: &CliConfig,
    display: &DisplayManager,
    cancellation_token: CancellationToken,
) -> Exit {
    debug!("Handling sync command: {:?}", command);

    match command {
        SyncSubcommands::Status => {
            sync::status::handle_status(config, display, cancellation_token).await
        }
        SyncSubcommands::Push {
            batch,
            message,
            yes,
            include_ungrouped,
            push_waiting,
        } => {
            let args = sync::push::PushArgs {
                // clap refuses a message without --batch, so none is dropped.
                mode: if *batch {
                    PushMode::Batch {
                        message: message.clone(),
                    }
                } else {
                    PushMode::PerPackage
                },
                yes: *yes,
                include_ungrouped: *include_ungrouped,
                push_waiting: *push_waiting,
            };
            sync::push::handle_push(&args, config, display, cancellation_token).await
        }
        SyncSubcommands::Pull => sync::pull::handle_pull(config, display, cancellation_token).await,
    }
}

/// Handle configuration management commands
fn dispatch_config_command(
    command: &ConfigSubcommands,
    display: DisplayManager,
    fs: &impl selfie::fs::FileSystem,
) -> Exit {
    debug!("Handling config command: {:?}", command);

    match command {
        // Not reached: `main` runs `config validate` before it resolves a
        // configuration, so the command can report a file no run could use.
        ConfigSubcommands::Validate => config::handle_validate(&display, fs),
    }
}
