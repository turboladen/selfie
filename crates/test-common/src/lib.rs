//! Common test utilities shared across all selfie crates.
//!
//! This crate provides standardized test helpers to eliminate code duplication
//! while maintaining test clarity and ergonomics.

pub mod config;
pub mod constants;
pub mod deadline;
pub mod deploy_state;
pub mod events;
pub mod failed_format;
pub mod fixtures;
pub mod git;
pub mod listing;
pub mod locked;
pub mod messages;
pub mod package;
pub mod plant;
pub mod runner;
pub mod scripts;
pub mod secrets;
pub mod service;
pub mod skip;
pub mod successes;
pub mod tracing_capture;

// Re-export the most commonly used items for convenience
pub use config::{
    test_config, test_config_for_env, test_config_with_dir, test_config_with_dir_and_env,
    test_config_with_sibling_dirs,
};
pub use constants::*;
pub use deadline::{ReleaseFifo, within_deadline};
pub use deploy_state::{
    StateValue, every_cause, every_state_path_error, every_state_value, permission_denied,
};
pub use events::{
    assert_failed_answer, assert_failed_operation, assert_successful_operation, collect_events,
    create_test_operation_info, get_operation_result, relays_output_containing, warning_text,
};
pub use failed_format::{FailsToFormat, assert_failed_formats_escaped, stderr_of_this_test};
pub use fixtures::{
    TestPackageBehavior, create_circular_dependency, create_dependency_chain,
    create_invalid_package_file, create_package_file_with_check,
    create_service_install_test_package_file, create_service_install_test_package_file_with_note,
    create_service_invalid_package_file, create_service_test_package_file,
    create_service_test_package_file_with_behavior, create_service_test_package_file_with_deps,
    create_test_package_file,
};
pub use git::{
    git, isolated_git, isolated_git_adapter, package_repo_with_remote, push_from_another_machine,
};
pub use listing::{every_directory_state, every_listing_error};
pub use locked::LockedDir;
pub use messages::{every_message, message};
pub use package::{multi_env_test_package, simple_test_package, test_package_with_check};
pub use plant::{PLANTED, Plant, PlantsBeforeWrite, Rewrite};
pub use runner::{command_output, secret_between_filler};
pub use scripts::{LONG_THEN_QUIET, two_marking_lines, write_executable};
pub use secrets::{FIXTURE_TOKEN, LEAKY_TEXT_REDACTED, assert_secret_free, leaky_text};
pub use selfie::commands::FakeCommandRunner;
pub use service::{
    create_cli_service, create_service_test_service, create_service_test_service_with_runner,
    create_service_with_config_and_runner, create_service_with_fs_and_runner, create_test_service,
    create_test_service_for_env, create_test_service_with_config,
};
pub use successes::{every_success, plain_success, worded_failure};
pub use tracing_capture::{CapturedTracing, capture_tracing};

// Re-export commonly used external dependencies for convenience
pub use selfie::{
    config::SelfieConfigBuilder,
    package::{Package, PackageBuilder},
};
pub use tempfile::TempDir;
