// Integration tests for the dotfile service layer
//
// These tests verify dotfile deployment operations using real filesystem
// and repository implementations with temporary directories.
//
// Source paths resolve relative to the YAML file's parent directory:
// package dotfiles live in `packages/<name>/`, standalone ones in
// `dotfiles/<name>/`. That is why most tests create source files under
// `dirs.package_dir`.

use selfie::package::SpecOrigin;
use std::path::{Path, PathBuf};

use futures::StreamExt;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use test_common::{FakeCommandRunner, within_deadline};

use selfie::{
    config::SelfieConfigBuilder,
    dotfile_service::{
        port::{ApplyOptions, DotfileService},
        service::DotfileServiceImpl,
        state::DeployState,
    },
    fs::RealFileSystem,
    namespace::{NameLocation, NamespaceValidationError},
    package::{
        event::{
            Condition, ConflictReport, EntryOperation, LinkAtTarget, Location, OperationFailure,
            OperationResult, OperationSuccess, PackageEvent, SkipReason,
        },
        repository::YamlPackageRepository,
    },
    privilege::{Elevation, Privilege, SudoPolicy},
};

// A service that believes it is running at a fixed privilege.
//
// Injected rather than read from the process, for the same reason `HomeAt`
// exists below: the real answer depends on how the suite was invoked, so a
// developer running `sudo cargo test` would otherwise fail every apply test.
#[derive(Clone, Copy, Debug)]
struct RunningAs(Elevation);

impl Privilege for RunningAs {
    fn elevation(&self) -> Elevation {
        self.0
    }
}

// Collect all events from an event stream
async fn collect_events(stream: selfie::package::event::EventStream) -> Vec<PackageEvent> {
    stream.collect::<Vec<_>>().await
}

// Track `target` as the standalone dotfile `name`, which no spec claims yet, and
// collect every event of the run.
async fn track_events(
    service: &impl DotfileService,
    name: &str,
    target: &str,
) -> Vec<PackageEvent> {
    let stream = service
        .track_standalone(name, target)
        .await
        .expect("the name is free");
    collect_events(stream).await
}

// Extract the operation result from collected events
fn get_operation_result(events: &[PackageEvent]) -> Option<&OperationResult> {
    events.iter().find_map(|e| match e {
        PackageEvent::Completed { result, .. } => Some(result),
        _ => None,
    })
}

// Restores `mode` on the path when dropped, so a directory made read-only for a
// test can still be removed after an assertion panics.
struct RestoreMode(PathBuf, u32);

impl Drop for RestoreMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        // Ignored on failure: panicking in `Drop` during an unwind aborts the test
        // binary, which would hide the assertion that started the unwind.
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
    }
}

// Make `dir` unwritable, restoring its mode when the guard drops. `None` where the
// mode bits do not bite -- running as root, or a filesystem that ignores them --
// so a caller skips instead of asserting about a write that succeeded.
//
// Restores the mode the directory actually had, not a fixed one: `TempDir`
// creates at 0o700, so resetting to 0o755 would leave every caller's directory
// looser than it found it, and a fixture whose own subject is a mode would have
// this guard change it.

// The probe is removed again: it is written inside the directory under test, and
// one of the callers goes on to assert about that directory's contents.
#[cfg(unix)]
fn made_unwritable(dir: &std::path::Path) -> Option<RestoreMode> {
    use std::os::unix::fs::PermissionsExt as _;

    let original = std::fs::metadata(dir).unwrap().permissions().mode() & 0o7777;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let restore = RestoreMode(dir.to_path_buf(), original);
    let probe = dir.join("probe");
    if std::fs::write(&probe, "x").is_ok() {
        let _ = std::fs::remove_file(&probe);
        return None;
    }
    Some(restore)
}

// The message of a run that failed, for the operations that report one.
fn failure_message(events: &[PackageEvent]) -> String {
    match get_operation_result(events).expect("no Completed event") {
        OperationResult::Failure(failure) => failure.to_string(),
        other => panic!("expected a Failure, got {other:?}"),
    }
}

// A conflict resolver that counts how often it is asked and always answers
// `Accept`, so a run that reaches it both shows in the count and goes on to
// write.
struct Counting(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl selfie::dotfile_service::port::ConflictResolver for Counting {
    fn resolve(
        &self,
        _target: &str,
        _detail: selfie::dotfile_service::port::ConflictDetail<'_>,
    ) -> selfie::dotfile_service::port::ConflictResolution {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        selfie::dotfile_service::port::ConflictResolution::Accept
    }
}

// Options whose only setting is a `Counting` resolver that adds to `asked`.
fn counting_resolver(asked: &std::sync::Arc<std::sync::atomic::AtomicUsize>) -> ApplyOptions {
    ApplyOptions {
        conflict_resolver: Some(std::sync::Arc::new(Counting(std::sync::Arc::clone(asked)))),
        ..Default::default()
    }
}

// Every warning a run emitted, every refused or failed entry's sentence, and one line per
// package it refused whole, reading "refused package '<name>': <reason>" from the
// event's own fields. Every test reading warnings goes through here, so an
// assertion that a sentence is absent also covers a refusal that travels as its
// own event.
fn warning_messages(events: &[PackageEvent]) -> Vec<String> {
    events
        .iter()
        .flat_map(|event| match event {
            PackageEvent::Warning { .. } | PackageEvent::ComposedWarning { .. } => {
                test_common::warning_text(event).into_iter().collect()
            }
            PackageEvent::DotfileRefused { refusal, .. } => vec![refusal.message.to_string()],
            PackageEvent::DotfileFailed { failure, .. } => vec![failure.message.to_string()],
            PackageEvent::PackagesRefused {
                reason, packages, ..
            } => packages
                .iter()
                .map(|package| format!("refused package '{}': {reason}", package.name))
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

// Each refused entry's refusal, in the order refused.
fn refused(events: &[PackageEvent]) -> Vec<&selfie::package::event::Refusal> {
    events
        .iter()
        .filter_map(|event| match event {
            PackageEvent::DotfileRefused { refusal, .. } => Some(refusal),
            _ => None,
        })
        .collect()
}

// Each failed entry's failure, in the order they failed.
fn failed(events: &[PackageEvent]) -> Vec<&selfie::package::event::Failure> {
    events
        .iter()
        .filter_map(|event| match event {
            PackageEvent::DotfileFailed { failure, .. } => Some(failure),
            _ => None,
        })
        .collect()
}

// What each refused entry was refused for, and where, in the order refused.
fn refusals(events: &[PackageEvent]) -> Vec<(Condition, Location)> {
    refused(events)
        .into_iter()
        .map(|refusal| (refusal.condition, refusal.at))
        .collect()
}

// Which operation failed for each failed entry, in the order they failed.
fn failures(events: &[PackageEvent]) -> Vec<EntryOperation> {
    failed(events)
        .into_iter()
        .map(|failure| failure.operation)
        .collect()
}

// Entries an apply tried to deploy where an operation failed.
fn failed_count(events: &[PackageEvent]) -> usize {
    match get_operation_result(events).expect("no Completed event") {
        OperationResult::Success(OperationSuccess::DotfilesApplied { failed_count, .. }) => {
            *failed_count
        }
        other => panic!("expected DotfilesApplied, got {other:?}"),
    }
}

// The warnings that mention the dotfiles directory, ignoring case.
fn dotfiles_directory_warnings(events: &[PackageEvent]) -> Vec<String> {
    warning_messages(events)
        .into_iter()
        .filter(|message| {
            let lower = message.to_lowercase();
            lower.contains("dotfiles directory") || lower.contains("standalone dotfiles")
        })
        .collect()
}

// `(drift_count, total_count, refused_count)` of a drift check's completion.
fn drift_summary(events: &[PackageEvent]) -> (usize, usize, usize) {
    match get_operation_result(events) {
        Some(OperationResult::Success(OperationSuccess::DotfileDriftChecked {
            drift_count,
            total_count,
            refused_count,
            ..
        })) => (*drift_count, *total_count, *refused_count),
        other => panic!("expected a drift completion, got: {other:?}"),
    }
}

// `unverified_count` of a drift check's completion.
fn unverified(events: &[PackageEvent]) -> usize {
    match get_operation_result(events) {
        Some(OperationResult::Success(OperationSuccess::DotfileDriftChecked {
            unverified_count,
            ..
        })) => *unverified_count,
        other => panic!("expected a drift completion, got: {other:?}"),
    }
}

// Entries an apply was asked to deploy and declined, which is the counter that
// separates "selfie refused" from "there was nothing to do".
fn refused_count(events: &[PackageEvent]) -> usize {
    match get_operation_result(events).expect("no Completed event") {
        OperationResult::Success(OperationSuccess::DotfilesApplied { refused_count, .. }) => {
            *refused_count
        }
        other => panic!("expected DotfilesApplied, got {other:?}"),
    }
}

// Entries an apply skipped, from its completion.
fn entries_skipped_count(events: &[PackageEvent]) -> usize {
    match get_operation_result(events).expect("no Completed event") {
        OperationResult::Success(OperationSuccess::DotfilesApplied { skipped_count, .. }) => {
            *skipped_count
        }
        other => panic!("expected DotfilesApplied, got {other:?}"),
    }
}

// Helper to create a package YAML file with a dotfiles section
fn create_package_with_dotfiles(
    package_dir: &std::path::Path,
    name: &str,
    dotfiles: &[(&str, &str)],
) -> PathBuf {
    // A bare `dotfiles:` is YAML null, which the parser refuses for a list.
    let mut dotfiles_yaml = String::from(if dotfiles.is_empty() {
        "dotfiles: []\n"
    } else {
        "dotfiles:\n"
    });
    for (source, target) in dotfiles {
        dotfiles_yaml.push_str(&format!(
            "  - source: \"{source}\"\n    target: \"{target}\"\n"
        ));
    }

    let yaml = format!(
        r#"name: {name}
environments:
  test:
    install: "echo installed"
{dotfiles_yaml}"#
    );

    let file_path = package_dir.join(format!("{name}.yml"));
    std::fs::write(&file_path, yaml).unwrap();
    file_path
}

// Write a package file from raw YAML, returning its path.
//
// The escape hatch from [`create_package_with_dotfiles`], which builds the
// `dotfiles:` key itself and so cannot express a file whose defect is in that
// key's *name* or in an entry's extra keys. A `PackageBuilder` fixture cannot
// stand in either: the builder never populates `raw_yaml`, so a test about
// top-level keys built that way passes without ever exercising the check.
fn write_package_yaml(package_dir: &std::path::Path, name: &str, yaml: &str) -> PathBuf {
    let file_path = package_dir.join(format!("{name}.yml"));
    std::fs::write(&file_path, yaml).unwrap();
    file_path
}

// Create standard test directories under a temp dir
struct TestDirs {
    _temp: TempDir,
    package_dir: PathBuf,
    dotfiles_dir: PathBuf,
    target_dir: PathBuf,
    state_dir: PathBuf,
    // What every service built from these dirs believes about its privilege,
    // and whether `--allow-sudo` was passed.
    sudo_policy: SudoPolicy<RunningAs>,
    // `stop_on_error` for every service built from these dirs.
    stop_on_error: bool,
}

impl TestDirs {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let package_dir = temp.path().join("packages");
        let dotfiles_dir = temp.path().join("dotfiles");
        let target_dir = temp.path().join("target");
        let state_dir = temp.path().join("state");
        std::fs::create_dir_all(&package_dir).unwrap();
        std::fs::create_dir_all(&dotfiles_dir).unwrap();
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        Self {
            _temp: temp,
            package_dir,
            dotfiles_dir,
            target_dir,
            state_dir,
            sudo_policy: SudoPolicy::new(RunningAs(Elevation::Unprivileged)),
            stop_on_error: false,
        }
    }

    // Build every subsequent service with `stop_on_error` set to `on`. A test about
    // stopping sets it rather than relying on the default.
    fn stopping_on_error(mut self, on: bool) -> Self {
        self.stop_on_error = on;
        self
    }

    // Build every subsequent service as though the process were at `elevation`.
    fn running_as(mut self, elevation: Elevation) -> Self {
        self.sudo_policy = SudoPolicy::new(RunningAs(elevation));
        self
    }

    // As though `--allow-sudo` had been passed. Keeps whatever elevation is set.
    fn allowing_sudo(mut self) -> Self {
        self.sudo_policy = self.sudo_policy.allowing_sudo();
        self
    }

    // The configuration every service built from these dirs shares.
    fn config(&self) -> selfie::config::SelfieConfig {
        SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(&self.package_dir)
            .dotfiles_directory(self.dotfiles_dir.clone())
            .state_directory(self.state_dir.clone())
            .stop_on_error(self.stop_on_error)
            .build()
    }

    // Create a service over both directories, answering provider commands with
    // a runner that knows none.
    fn service(
        &self,
    ) -> DotfileServiceImpl<
        YamlPackageRepository<RealFileSystem>,
        RealFileSystem,
        FakeCommandRunner,
        RunningAs,
    > {
        self.service_with_runner(FakeCommandRunner::new())
    }

    // A service over both directories whose provider commands answer from
    // `runner`.
    fn service_with_runner(
        &self,
        runner: FakeCommandRunner,
    ) -> DotfileServiceImpl<
        YamlPackageRepository<RealFileSystem>,
        RealFileSystem,
        FakeCommandRunner,
        RunningAs,
    > {
        self.service_with_runner_and_token(runner, CancellationToken::new())
    }

    // As [`service_with_runner`](Self::service_with_runner), but the caller
    // supplies the cancellation token and may use any runner type.
    //
    // Generic over the runner because the cancellation tests need one that
    // observes the token it is handed, which `FakeCommandRunner` deliberately
    // ignores.
    fn service_with_runner_and_token<CR>(
        &self,
        runner: CR,
        token: CancellationToken,
    ) -> DotfileServiceImpl<YamlPackageRepository<RealFileSystem>, RealFileSystem, CR, RunningAs>
    where
        CR: selfie::commands::CommandRunner + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        self.service_over(RealFileSystem, RealFileSystem, runner, token)
    }

    // As [`service_with_runner`](Self::service_with_runner), but with a caller-supplied
    // file system, so a test can stage what the port answers.
    fn service_with_fs<F, CR>(
        &self,
        fs: F,
        runner: CR,
    ) -> DotfileServiceImpl<YamlPackageRepository<RealFileSystem>, F, CR, RunningAs>
    where
        F: selfie::fs::FileSystem + Clone + std::fmt::Debug + Send + Sync + 'static,
        CR: selfie::commands::CommandRunner + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        self.service_with_fs_and_token(fs, runner, CancellationToken::new())
    }

    // As `service_with_fs`, with a caller-supplied cancellation token.
    fn service_with_fs_and_token<F, CR>(
        &self,
        fs: F,
        runner: CR,
        token: CancellationToken,
    ) -> DotfileServiceImpl<YamlPackageRepository<RealFileSystem>, F, CR, RunningAs>
    where
        F: selfie::fs::FileSystem + Clone + std::fmt::Debug + Send + Sync + 'static,
        CR: selfie::commands::CommandRunner + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        self.service_over(RealFileSystem, fs, runner, token)
    }

    // A service whose two repositories read and write through `fs`, for a test
    // that has to act on a spec write. Provider commands answer from a runner that
    // knows none.
    fn service_with_repository_fs<F>(
        &self,
        fs: F,
    ) -> DotfileServiceImpl<YamlPackageRepository<F>, RealFileSystem, FakeCommandRunner, RunningAs>
    where
        F: selfie::fs::FileSystem + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        self.service_over(
            fs,
            RealFileSystem,
            FakeCommandRunner::new(),
            CancellationToken::new(),
        )
    }

    // Both repositories over `repository_fs`, the service itself over `fs`.
    fn service_over<RF, F, CR>(
        &self,
        repository_fs: RF,
        fs: F,
        runner: CR,
        token: CancellationToken,
    ) -> DotfileServiceImpl<YamlPackageRepository<RF>, F, CR, RunningAs>
    where
        RF: selfie::fs::FileSystem + Clone + std::fmt::Debug + Send + Sync + 'static,
        F: selfie::fs::FileSystem + Clone + std::fmt::Debug + Send + Sync + 'static,
        CR: selfie::commands::CommandRunner + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        let config = self.config();
        let repo = YamlPackageRepository::new(
            repository_fs.clone(),
            config.package_directory().clone(),
            SpecOrigin::PackageDirectory,
        );
        let dotfiles_repo = YamlPackageRepository::new(
            repository_fs,
            self.dotfiles_dir.clone(),
            SpecOrigin::DotfilesDirectory,
        );
        DotfileServiceImpl::new(
            repo,
            dotfiles_repo,
            fs,
            runner,
            config,
            token,
            self.sudo_policy,
        )
    }

    // Create a service backed by both `packages/` and `dotfiles/` directories.
    fn service_with_dotfiles(
        &self,
    ) -> DotfileServiceImpl<
        YamlPackageRepository<RealFileSystem>,
        RealFileSystem,
        FakeCommandRunner,
        RunningAs,
    > {
        self.service()
    }

    // Both directories, with `dotfiles_directory` left unset. `dotfiles_dir` is
    // the sibling of `package_dir`, which is where the default resolves.
    fn service_with_default_dotfiles(
        &self,
    ) -> DotfileServiceImpl<
        YamlPackageRepository<RealFileSystem>,
        RealFileSystem,
        FakeCommandRunner,
        RunningAs,
    > {
        let fs = RealFileSystem;
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(&self.package_dir)
            .state_directory(self.state_dir.clone())
            .stop_on_error(self.stop_on_error)
            .build();
        assert_eq!(
            config.dotfiles_directory(),
            self.dotfiles_dir,
            "the fixture's dotfiles directory must be the unset default"
        );
        let package_repo = YamlPackageRepository::new(
            fs,
            config.package_directory().clone(),
            SpecOrigin::PackageDirectory,
        );
        let dotfiles_repo = YamlPackageRepository::new(
            fs,
            self.dotfiles_dir.clone(),
            SpecOrigin::DotfilesDirectory,
        );
        DotfileServiceImpl::new(
            package_repo,
            dotfiles_repo,
            fs,
            FakeCommandRunner::new(),
            config,
            CancellationToken::new(),
            self.sudo_policy,
        )
    }

    // A service that believes the home directory is `home`.
    //
    // Injected rather than read from the environment: `$HOME` is process-wide
    // and these tests run in parallel.
    // A service whose filesystem cancels the token when `cancel_on` is read, so a
    // cancellation lands inside the run rather than before or after it.
    fn service_canceling_on_read(
        &self,
        cancel_on: &std::path::Path,
        token: CancellationToken,
    ) -> DotfileServiceImpl<
        YamlPackageRepository<CancelOnReadOf>,
        CancelOnReadOf,
        FakeCommandRunner,
        RunningAs,
    > {
        let fs = CancelOnReadOf(RealFileSystem, cancel_on.to_path_buf(), token.clone());
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(&self.package_dir)
            .dotfiles_directory(self.dotfiles_dir.clone())
            .state_directory(self.state_dir.clone())
            .stop_on_error(self.stop_on_error)
            .build();
        DotfileServiceImpl::new(
            YamlPackageRepository::new(
                fs.clone(),
                config.package_directory().clone(),
                SpecOrigin::PackageDirectory,
            ),
            YamlPackageRepository::new(
                fs.clone(),
                self.dotfiles_dir.clone(),
                SpecOrigin::DotfilesDirectory,
            ),
            fs,
            FakeCommandRunner::new(),
            config,
            token,
            self.sudo_policy,
        )
    }

    fn service_with_home(
        &self,
        home: &std::path::Path,
    ) -> DotfileServiceImpl<YamlPackageRepository<HomeAt>, HomeAt, FakeCommandRunner, RunningAs>
    {
        let fs = HomeAt(RealFileSystem, home.to_path_buf());
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(&self.package_dir)
            .dotfiles_directory(self.dotfiles_dir.clone())
            .state_directory(self.state_dir.clone())
            .stop_on_error(self.stop_on_error)
            .build();
        DotfileServiceImpl::new(
            YamlPackageRepository::new(
                fs.clone(),
                config.package_directory().clone(),
                SpecOrigin::PackageDirectory,
            ),
            YamlPackageRepository::new(
                fs.clone(),
                self.dotfiles_dir.clone(),
                SpecOrigin::DotfilesDirectory,
            ),
            fs,
            FakeCommandRunner::new(),
            config,
            CancellationToken::new(),
            self.sudo_policy,
        )
    }
}

// Cancels a token the moment a named file is read, then behaves exactly like the
// real filesystem.
//
// Drift's event stream buffers, so a consumer canceling on the first event it sees
// is already too late — the run has finished. Canceling from inside the run, on the
// read that the first entry performs, is what places the cancellation between two
// entries, which is the position the guard has to hold.
#[derive(Clone, Debug)]
struct CancelOnReadOf(RealFileSystem, PathBuf, CancellationToken);

impl selfie::fs::FileSystem for CancelOnReadOf {
    fn open_for_read_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::OpenRefusal> {
        self.0.open_for_read_refusal(path)
    }

    fn access_refusal(&self, directory: &std::path::Path) -> Option<selfie::fs::FileSystemError> {
        self.0.access_refusal(directory)
    }

    fn can_search(&self, directory: &std::path::Path) -> bool {
        self.0.can_search(directory)
    }

    // Cancels too when asked what is at the path, which is how the orphan check
    // looks at a target it does not read.
    fn directory_state(&self, path: &std::path::Path) -> selfie::fs::DirectoryState {
        if path == self.1 {
            self.2.cancel();
        }
        self.0.directory_state(path)
    }

    fn read_file(&self, path: &std::path::Path) -> Result<String, selfie::fs::FileSystemError> {
        if path == self.1 {
            self.2.cancel();
        }
        self.0.read_file(path)
    }

    fn read_repository_file(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::RepositoryText, selfie::fs::RepositoryRead> {
        if path == self.1 {
            self.2.cancel();
        }
        self.0.read_repository_file(path)
    }

    fn read_file_no_follow(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<selfie::fs::TargetRead, selfie::fs::FileSystemError> {
        self.0.read_file_no_follow(path)
    }

    fn write_file_private_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::OwnerExecute,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        self.0
            .write_file_private_executable(path, data, if_present, execute)
    }

    fn write_file_no_follow_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::ExecuteBits,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        self.0
            .write_file_no_follow_executable(path, data, if_present, execute)
    }
    fn execute_bits(&self, path: &std::path::Path) -> selfie::fs::ExecuteBits {
        self.0.execute_bits(path)
    }

    fn symlink_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        self.0.symlink_refusal(path)
    }

    fn irregular_target_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        self.0.irregular_target_refusal(path)
    }

    fn is_owner_only(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<bool, selfie::fs::FileSystemError> {
        self.0.is_owner_only(path)
    }

    fn remove_file(&self, path: &std::path::Path) -> Result<(), selfie::fs::FileSystemError> {
        self.0.remove_file(path)
    }
    fn remove_file_if_holding(
        &self,
        path: &selfie::fs::TargetPath,
        expected: &[u8],
    ) -> Result<selfie::fs::Removal, selfie::fs::FileSystemError> {
        self.0.remove_file_if_holding(path, expected)
    }

    fn path_exists(&self, path: &std::path::Path) -> bool {
        self.0.path_exists(path)
    }

    fn is_symlink(&self, path: &std::path::Path) -> bool {
        self.0.is_symlink(path)
    }

    fn expand_path(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.0.expand_path(path)
    }

    fn list_directory(
        &self,
        path: &std::path::Path,
    ) -> Result<Vec<PathBuf>, selfie::fs::FileSystemError> {
        self.0.list_directory(path)
    }

    fn canonicalize(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.0.canonicalize(path)
    }

    fn identity(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::FileIdentity, selfie::fs::FileSystemError> {
        self.0.identity(path)
    }

    fn config_dir(&self) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.0.config_dir()
    }
}

// `RealFileSystem` that records every path a target read or write is asked for, and stages
// answers the disk cannot give on demand: a chosen first read of a path, a
// pre-command check that sees no directory or no open refusal, symlink or irregular
// questions that miss what is there for the first few looks, a fifo appearing
// between looks, and a link swapped in just before the owner-only check.
//
// "Never read" is otherwise unobservable: a read through a link that ends in a
// refusal leaves the same events as no read at all. Every test asserting a path was
// not read pairs it with a control target the run does read.
#[derive(Clone, Debug)]
struct RecordsTargetReads {
    inner: RealFileSystem,
    reads: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
    writes: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
    staged_read: Option<(PathBuf, selfie::fs::TargetRead)>,
    repository_gone_after: Option<(PathBuf, std::sync::Arc<std::sync::atomic::AtomicUsize>)>,
    cancel_when_gone: Option<CancellationToken>,
    blind_to_directory_at: Option<PathBuf>,
    blind_to_open_refusals: bool,
    blind_to_symlinks: bool,
    symlinks_blind_for: Option<(
        PathBuf,
        usize,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    )>,
    fifo_on_second_look: Option<(PathBuf, std::sync::Arc<std::sync::atomic::AtomicUsize>)>,
    link_before_mode_check: Option<(PathBuf, PathBuf)>,
    irregular_blind_for: Option<(
        PathBuf,
        usize,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    )>,
}

impl RecordsTargetReads {
    fn new() -> Self {
        Self {
            inner: RealFileSystem,
            reads: std::sync::Arc::default(),
            writes: std::sync::Arc::default(),
            staged_read: None,
            repository_gone_after: None,
            cancel_when_gone: None,
            blind_to_directory_at: None,
            blind_to_open_refusals: false,
            blind_to_symlinks: false,
            symlinks_blind_for: None,
            fifo_on_second_look: None,
            irregular_blind_for: None,
            link_before_mode_check: None,
        }
    }

    // The first `looks` irregular questions about `path` answer `None`, and the
    // truth after: a fifo behind a link planted after that many looks.
    // Just before the owner-only check of `path`, replace the file there with a link
    // to `destination`, on disk: a link swapped in after the target was read.
    fn link_before_mode_check(
        mut self,
        path: &std::path::Path,
        destination: &std::path::Path,
    ) -> Self {
        self.link_before_mode_check = Some((path.to_path_buf(), destination.to_path_buf()));
        self
    }

    fn irregular_blind_for(mut self, path: &std::path::Path, looks: usize) -> Self {
        self.irregular_blind_for = Some((path.to_path_buf(), looks, std::sync::Arc::default()));
        self
    }

    fn reads_of(&self, path: &std::path::Path) -> usize {
        self.reads
            .lock()
            .unwrap()
            .iter()
            .filter(|read| *read == path)
            .count()
    }

    // `symlink_refusal` answers `None` everywhere: a link planted after every look.
    fn blind_to_symlinks(mut self) -> Self {
        self.blind_to_symlinks = true;
        self
    }

    // The first `looks` symlink questions about `path` answer `None`, and the truth
    // after: a link planted after that many looks.
    fn blind_to_symlinks_for(mut self, path: &std::path::Path, looks: usize) -> Self {
        self.symlinks_blind_for = Some((path.to_path_buf(), looks, std::sync::Arc::default()));
        self
    }

    // `irregular_target_refusal` answers a fifo for `path` from its second question
    // on, though the file on disk is regular: one planted while a command ran.
    fn fifo_on_second_look(mut self, path: &std::path::Path) -> Self {
        self.fifo_on_second_look = Some((path.to_path_buf(), std::sync::Arc::default()));
        self
    }

    // The first read of `path` answers `found`, whatever is on disk; later reads
    // see the disk.
    fn staged_read(mut self, path: &std::path::Path, found: selfie::fs::TargetRead) -> Self {
        self.staged_read = Some((path.to_path_buf(), found));
        self
    }

    // The first repository read of `path` sees the disk, and every later one finds
    // nothing: a template removed between classify and the resolve.
    fn repository_gone_after_first_read(mut self, path: &std::path::Path) -> Self {
        self.repository_gone_after = Some((path.to_path_buf(), std::sync::Arc::default()));
        self
    }

    // `token` is canceled by the read that finds the repository file gone: a
    // Ctrl+C landing while the resolve reads the template.
    fn canceling_when_gone(mut self, token: &CancellationToken) -> Self {
        self.cancel_when_gone = Some(token.clone());
        self
    }

    // `open_for_read_refusal` answers `None` everywhere: a target that became
    // unreadable after the secret path's pre-command check, while its command ran.
    fn blind_to_open_refusals(mut self) -> Self {
        self.blind_to_open_refusals = true;
        self
    }

    // `directory_state` answers "nothing there" for `path`: a directory put in place
    // after the secret path's pre-command check.
    fn blind_to_directory_at(mut self, path: &std::path::Path) -> Self {
        self.blind_to_directory_at = Some(path.to_path_buf());
        self
    }

    fn read(&self, path: &std::path::Path) -> bool {
        self.reads.lock().unwrap().iter().any(|read| read == path)
    }

    // Whether either writer was asked to write `path`, whatever it then did.
    fn wrote(&self, path: &std::path::Path) -> bool {
        self.writes
            .lock()
            .unwrap()
            .iter()
            .any(|write| write == path)
    }

    fn record_read(&self, path: &std::path::Path) -> Option<selfie::fs::TargetRead> {
        let first = self.reads_of(path) == 0;
        self.reads.lock().unwrap().push(path.to_path_buf());
        match &self.staged_read {
            Some((staged, found)) if first && staged == path => Some(found.clone()),
            _ => None,
        }
    }
}

impl selfie::fs::FileSystem for RecordsTargetReads {
    fn open_for_read_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::OpenRefusal> {
        if self.blind_to_open_refusals {
            return None;
        }
        self.inner.open_for_read_refusal(path)
    }

    fn access_refusal(&self, directory: &std::path::Path) -> Option<selfie::fs::FileSystemError> {
        self.inner.access_refusal(directory)
    }

    fn can_search(&self, directory: &std::path::Path) -> bool {
        self.inner.can_search(directory)
    }

    fn directory_state(&self, path: &std::path::Path) -> selfie::fs::DirectoryState {
        if self.blind_to_directory_at.as_deref() == Some(path) {
            return selfie::fs::DirectoryState::Absent(selfie::fs::AbsentReason::Empty);
        }
        self.inner.directory_state(path)
    }

    fn read_file(&self, path: &std::path::Path) -> Result<String, selfie::fs::FileSystemError> {
        self.inner.read_file(path)
    }

    fn read_repository_file(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::RepositoryText, selfie::fs::RepositoryRead> {
        if let Some((gone, reads)) = &self.repository_gone_after
            && gone == path
            && reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0
        {
            if let Some(token) = &self.cancel_when_gone {
                token.cancel();
            }
            return Err(selfie::fs::RepositoryRead::Absent(std::sync::Arc::new(
                std::io::Error::from(std::io::ErrorKind::NotFound),
            )));
        }
        self.inner.read_repository_file(path)
    }

    fn read_file_no_follow(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<selfie::fs::TargetRead, selfie::fs::FileSystemError> {
        if let Some(found) = self.record_read(path.path()) {
            return Ok(found);
        }
        self.inner.read_file_no_follow(path)
    }

    fn write_file_private_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::OwnerExecute,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        self.writes.lock().unwrap().push(path.path().to_path_buf());
        self.inner
            .write_file_private_executable(path, data, if_present, execute)
    }

    fn write_file_no_follow_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::ExecuteBits,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        self.writes.lock().unwrap().push(path.path().to_path_buf());
        self.inner
            .write_file_no_follow_executable(path, data, if_present, execute)
    }
    fn execute_bits(&self, path: &std::path::Path) -> selfie::fs::ExecuteBits {
        self.inner.execute_bits(path)
    }

    fn symlink_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        if self.blind_to_symlinks {
            return None;
        }
        if let Some((blind, looks, asked)) = &self.symlinks_blind_for
            && blind == path.path()
            && asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < *looks
        {
            return None;
        }
        self.inner.symlink_refusal(path)
    }

    fn irregular_target_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        if let Some((fifo, asked)) = &self.fifo_on_second_look
            && fifo == path.path()
            && asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0
        {
            return Some(selfie::fs::FileSystemError::IrregularTarget {
                path: fifo.clone(),
                kind: selfie::fs::IrregularKind::Fifo,
            });
        }
        if let Some((blind, looks, asked)) = &self.irregular_blind_for
            && blind == path.path()
            && asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < *looks
        {
            return None;
        }
        self.inner.irregular_target_refusal(path)
    }

    fn is_owner_only(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<bool, selfie::fs::FileSystemError> {
        if let Some((swapped, destination)) = &self.link_before_mode_check
            && swapped == path.path()
            && !std::fs::symlink_metadata(swapped)
                .unwrap()
                .file_type()
                .is_symlink()
        {
            std::fs::remove_file(swapped).unwrap();
            std::os::unix::fs::symlink(destination, swapped).unwrap();
        }
        self.inner.is_owner_only(path)
    }

    fn remove_file(&self, path: &std::path::Path) -> Result<(), selfie::fs::FileSystemError> {
        self.inner.remove_file(path)
    }
    fn remove_file_if_holding(
        &self,
        path: &selfie::fs::TargetPath,
        expected: &[u8],
    ) -> Result<selfie::fs::Removal, selfie::fs::FileSystemError> {
        self.inner.remove_file_if_holding(path, expected)
    }

    fn path_exists(&self, path: &std::path::Path) -> bool {
        self.inner.path_exists(path)
    }

    fn is_symlink(&self, path: &std::path::Path) -> bool {
        self.inner.is_symlink(path)
    }

    fn expand_path(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.expand_path(path)
    }

    fn list_directory(
        &self,
        path: &std::path::Path,
    ) -> Result<Vec<PathBuf>, selfie::fs::FileSystemError> {
        self.inner.list_directory(path)
    }

    fn canonicalize(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.canonicalize(path)
    }

    fn identity(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::FileIdentity, selfie::fs::FileSystemError> {
        self.inner.identity(path)
    }

    fn config_dir(&self) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.config_dir()
    }
}

// `RealFileSystem` with a chosen home directory and nothing else changed.
#[derive(Clone, Debug)]
struct HomeAt(RealFileSystem, PathBuf);

impl selfie::fs::FileSystem for HomeAt {
    fn open_for_read_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::OpenRefusal> {
        self.0.open_for_read_refusal(path)
    }

    fn access_refusal(&self, directory: &std::path::Path) -> Option<selfie::fs::FileSystemError> {
        self.0.access_refusal(directory)
    }

    fn can_search(&self, directory: &std::path::Path) -> bool {
        self.0.can_search(directory)
    }

    // Delegated: this decorator's subject is the home directory, not directory state.
    fn directory_state(&self, path: &std::path::Path) -> selfie::fs::DirectoryState {
        self.0.directory_state(path)
    }

    fn irregular_target_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        self.0.irregular_target_refusal(path)
    }

    fn expand_path(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        // Only a bare `~`. Anything else keeps the real behavior, so the
        // decorator cannot quietly change what the rest of track resolves.
        if path == std::path::Path::new("~") {
            return Ok(self.1.clone());
        }
        self.0.expand_path(path)
    }

    fn read_file(&self, path: &std::path::Path) -> Result<String, selfie::fs::FileSystemError> {
        self.0.read_file(path)
    }

    fn read_repository_file(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::RepositoryText, selfie::fs::RepositoryRead> {
        self.0.read_repository_file(path)
    }
    fn read_file_no_follow(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<selfie::fs::TargetRead, selfie::fs::FileSystemError> {
        self.0.read_file_no_follow(path)
    }
    fn write_file_private_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::OwnerExecute,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        self.0
            .write_file_private_executable(path, data, if_present, execute)
    }
    fn write_file_no_follow_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::ExecuteBits,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        self.0
            .write_file_no_follow_executable(path, data, if_present, execute)
    }
    fn execute_bits(&self, path: &std::path::Path) -> selfie::fs::ExecuteBits {
        self.0.execute_bits(path)
    }
    fn symlink_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        self.0.symlink_refusal(path)
    }
    fn is_owner_only(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<bool, selfie::fs::FileSystemError> {
        self.0.is_owner_only(path)
    }
    fn remove_file(&self, path: &std::path::Path) -> Result<(), selfie::fs::FileSystemError> {
        self.0.remove_file(path)
    }
    fn remove_file_if_holding(
        &self,
        path: &selfie::fs::TargetPath,
        expected: &[u8],
    ) -> Result<selfie::fs::Removal, selfie::fs::FileSystemError> {
        self.0.remove_file_if_holding(path, expected)
    }
    fn path_exists(&self, path: &std::path::Path) -> bool {
        self.0.path_exists(path)
    }
    fn is_symlink(&self, path: &std::path::Path) -> bool {
        self.0.is_symlink(path)
    }
    fn list_directory(
        &self,
        path: &std::path::Path,
    ) -> Result<Vec<PathBuf>, selfie::fs::FileSystemError> {
        self.0.list_directory(path)
    }
    fn canonicalize(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.0.canonicalize(path)
    }
    fn identity(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::FileIdentity, selfie::fs::FileSystemError> {
        self.0.identity(path)
    }
    fn config_dir(&self) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.0.config_dir()
    }
}

// `RealFileSystem` that reports no symlink at a path the first time it is asked and
// the truth afterwards, so a test can stage a link appearing between two checks.
//
// A link planted during the resolve is what the secret path's second look is for:
// it is found there and replaced, where the first look's answer is stale.
#[derive(Clone, Debug)]
struct SymlinkAppearsAfterFirstLook {
    inner: RealFileSystem,
    looks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    plain_checks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl selfie::fs::FileSystem for SymlinkAppearsAfterFirstLook {
    fn open_for_read_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::OpenRefusal> {
        self.plain_checks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.open_for_read_refusal(path)
    }

    fn access_refusal(&self, directory: &std::path::Path) -> Option<selfie::fs::FileSystemError> {
        self.inner.access_refusal(directory)
    }

    fn can_search(&self, directory: &std::path::Path) -> bool {
        self.inner.can_search(directory)
    }

    // Delegated: this decorator's subject is the symlink question's second answer, not
    // what is at a directory path.
    fn directory_state(&self, path: &std::path::Path) -> selfie::fs::DirectoryState {
        self.inner.directory_state(path)
    }

    fn symlink_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.looks.fetch_add(1, SeqCst) == 0 {
            return None;
        }
        self.inner.symlink_refusal(path)
    }

    fn read_file(&self, path: &std::path::Path) -> Result<String, selfie::fs::FileSystemError> {
        self.inner.read_file(path)
    }

    fn read_repository_file(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::RepositoryText, selfie::fs::RepositoryRead> {
        self.inner.read_repository_file(path)
    }

    fn read_file_no_follow(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<selfie::fs::TargetRead, selfie::fs::FileSystemError> {
        self.inner.read_file_no_follow(path)
    }

    fn write_file_private_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::OwnerExecute,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        self.inner
            .write_file_private_executable(path, data, if_present, execute)
    }

    fn write_file_no_follow_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::ExecuteBits,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        self.inner
            .write_file_no_follow_executable(path, data, if_present, execute)
    }
    fn execute_bits(&self, path: &std::path::Path) -> selfie::fs::ExecuteBits {
        self.inner.execute_bits(path)
    }

    fn irregular_target_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        self.inner.irregular_target_refusal(path)
    }

    fn is_owner_only(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<bool, selfie::fs::FileSystemError> {
        self.inner.is_owner_only(path)
    }

    fn remove_file(&self, path: &std::path::Path) -> Result<(), selfie::fs::FileSystemError> {
        self.inner.remove_file(path)
    }
    fn remove_file_if_holding(
        &self,
        path: &selfie::fs::TargetPath,
        expected: &[u8],
    ) -> Result<selfie::fs::Removal, selfie::fs::FileSystemError> {
        self.inner.remove_file_if_holding(path, expected)
    }

    fn path_exists(&self, path: &std::path::Path) -> bool {
        self.inner.path_exists(path)
    }

    fn is_symlink(&self, path: &std::path::Path) -> bool {
        self.inner.is_symlink(path)
    }

    fn expand_path(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.expand_path(path)
    }

    fn list_directory(
        &self,
        path: &std::path::Path,
    ) -> Result<Vec<PathBuf>, selfie::fs::FileSystemError> {
        self.inner.list_directory(path)
    }

    fn canonicalize(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.canonicalize(path)
    }

    fn identity(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::FileIdentity, selfie::fs::FileSystemError> {
        self.inner.identity(path)
    }

    fn config_dir(&self) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.config_dir()
    }
}

// `RealFileSystem` that fails the test on any following stat of `link`, for a
// check that must answer a link without reaching what it points at, which may sit
// on a hung mount.
#[derive(Clone, Debug)]
struct FollowingStatPanicsAt {
    inner: RealFileSystem,
    link: PathBuf,
}

impl selfie::fs::FileSystem for FollowingStatPanicsAt {
    fn open_for_read_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::OpenRefusal> {
        self.inner.open_for_read_refusal(path)
    }

    fn access_refusal(&self, directory: &std::path::Path) -> Option<selfie::fs::FileSystemError> {
        self.inner.access_refusal(directory)
    }

    fn can_search(&self, directory: &std::path::Path) -> bool {
        self.inner.can_search(directory)
    }

    // `directory_state` follows a link it finds, so asking it of the link is a
    // following stat.
    fn directory_state(&self, path: &std::path::Path) -> selfie::fs::DirectoryState {
        assert_ne!(path, self.link, "a following stat reached through the link");
        self.inner.directory_state(path)
    }

    fn symlink_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        self.inner.symlink_refusal(path)
    }

    fn read_file(&self, path: &std::path::Path) -> Result<String, selfie::fs::FileSystemError> {
        self.inner.read_file(path)
    }

    fn read_repository_file(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::RepositoryText, selfie::fs::RepositoryRead> {
        self.inner.read_repository_file(path)
    }

    fn read_file_no_follow(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<selfie::fs::TargetRead, selfie::fs::FileSystemError> {
        self.inner.read_file_no_follow(path)
    }

    fn write_file_private_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::OwnerExecute,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        self.inner
            .write_file_private_executable(path, data, if_present, execute)
    }

    fn write_file_no_follow_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::ExecuteBits,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        self.inner
            .write_file_no_follow_executable(path, data, if_present, execute)
    }
    fn execute_bits(&self, path: &std::path::Path) -> selfie::fs::ExecuteBits {
        self.inner.execute_bits(path)
    }

    fn irregular_target_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        assert_ne!(
            path.path(),
            self.link,
            "a following stat reached through the link"
        );
        self.inner.irregular_target_refusal(path)
    }

    fn is_owner_only(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<bool, selfie::fs::FileSystemError> {
        self.inner.is_owner_only(path)
    }

    fn remove_file(&self, path: &std::path::Path) -> Result<(), selfie::fs::FileSystemError> {
        self.inner.remove_file(path)
    }
    fn remove_file_if_holding(
        &self,
        path: &selfie::fs::TargetPath,
        expected: &[u8],
    ) -> Result<selfie::fs::Removal, selfie::fs::FileSystemError> {
        self.inner.remove_file_if_holding(path, expected)
    }

    fn path_exists(&self, path: &std::path::Path) -> bool {
        self.inner.path_exists(path)
    }

    fn is_symlink(&self, path: &std::path::Path) -> bool {
        self.inner.is_symlink(path)
    }

    fn expand_path(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.expand_path(path)
    }

    fn list_directory(
        &self,
        path: &std::path::Path,
    ) -> Result<Vec<PathBuf>, selfie::fs::FileSystemError> {
        self.inner.list_directory(path)
    }

    fn canonicalize(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.canonicalize(path)
    }

    fn identity(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::FileIdentity, selfie::fs::FileSystemError> {
        self.inner.identity(path)
    }

    fn config_dir(&self) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.config_dir()
    }
}

// `RealFileSystem` that answers the second symlink question with a refusal this code
// does not interpret, so a test can check the re-ask fails closed rather than falling
// back to the answer taken before the resolve.
#[derive(Clone, Debug)]
struct SecondLookIsAnUnknownRefusal {
    inner: RealFileSystem,
    looks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl selfie::fs::FileSystem for SecondLookIsAnUnknownRefusal {
    fn open_for_read_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::OpenRefusal> {
        self.inner.open_for_read_refusal(path)
    }

    fn access_refusal(&self, directory: &std::path::Path) -> Option<selfie::fs::FileSystemError> {
        self.inner.access_refusal(directory)
    }

    fn can_search(&self, directory: &std::path::Path) -> bool {
        self.inner.can_search(directory)
    }

    // Delegated: this decorator's subject is the second symlink answer, not what is at
    // a directory path.
    fn directory_state(&self, path: &std::path::Path) -> selfie::fs::DirectoryState {
        self.inner.directory_state(path)
    }

    fn symlink_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.looks.fetch_add(1, SeqCst) == 0 {
            return None;
        }
        Some(selfie::fs::FileSystemError::IrregularTarget {
            path: path.path().to_path_buf(),
            kind: selfie::fs::IrregularKind::CharacterDevice,
        })
    }

    fn read_file(&self, path: &std::path::Path) -> Result<String, selfie::fs::FileSystemError> {
        self.inner.read_file(path)
    }

    fn read_repository_file(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::RepositoryText, selfie::fs::RepositoryRead> {
        self.inner.read_repository_file(path)
    }

    fn read_file_no_follow(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<selfie::fs::TargetRead, selfie::fs::FileSystemError> {
        self.inner.read_file_no_follow(path)
    }

    fn write_file_private_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::OwnerExecute,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        self.inner
            .write_file_private_executable(path, data, if_present, execute)
    }

    fn write_file_no_follow_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::ExecuteBits,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        self.inner
            .write_file_no_follow_executable(path, data, if_present, execute)
    }
    fn execute_bits(&self, path: &std::path::Path) -> selfie::fs::ExecuteBits {
        self.inner.execute_bits(path)
    }

    fn irregular_target_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        self.inner.irregular_target_refusal(path)
    }

    fn is_owner_only(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<bool, selfie::fs::FileSystemError> {
        self.inner.is_owner_only(path)
    }

    fn remove_file(&self, path: &std::path::Path) -> Result<(), selfie::fs::FileSystemError> {
        self.inner.remove_file(path)
    }
    fn remove_file_if_holding(
        &self,
        path: &selfie::fs::TargetPath,
        expected: &[u8],
    ) -> Result<selfie::fs::Removal, selfie::fs::FileSystemError> {
        self.inner.remove_file_if_holding(path, expected)
    }

    fn path_exists(&self, path: &std::path::Path) -> bool {
        self.inner.path_exists(path)
    }

    fn is_symlink(&self, path: &std::path::Path) -> bool {
        self.inner.is_symlink(path)
    }

    fn expand_path(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.expand_path(path)
    }

    fn list_directory(
        &self,
        path: &std::path::Path,
    ) -> Result<Vec<PathBuf>, selfie::fs::FileSystemError> {
        self.inner.list_directory(path)
    }

    fn canonicalize(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.canonicalize(path)
    }

    fn identity(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::FileIdentity, selfie::fs::FileSystemError> {
        self.inner.identity(path)
    }

    fn config_dir(&self) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.config_dir()
    }
}

// `RealFileSystem` whose private writes to one path succeed a fixed number of
// times and fail afterwards, so a test can observe what was on disk between two
// writes of the deploy state.
#[derive(Clone, Debug)]
struct StateWritesFailAfter {
    inner: RealFileSystem,
    state_file: PathBuf,
    allowed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl selfie::fs::FileSystem for StateWritesFailAfter {
    fn open_for_read_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::OpenRefusal> {
        self.inner.open_for_read_refusal(path)
    }

    fn access_refusal(&self, directory: &std::path::Path) -> Option<selfie::fs::FileSystemError> {
        self.inner.access_refusal(directory)
    }

    fn can_search(&self, directory: &std::path::Path) -> bool {
        self.inner.can_search(directory)
    }

    // Delegated: this decorator's subject is a failing write, not directory state.
    fn directory_state(&self, path: &std::path::Path) -> selfie::fs::DirectoryState {
        self.inner.directory_state(path)
    }

    fn write_file_private_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::OwnerExecute,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        use std::sync::atomic::Ordering::SeqCst;
        if path.path() == self.state_file
            && self
                .allowed
                .try_update(SeqCst, SeqCst, |left| left.checked_sub(1))
                .is_err()
        {
            return Err(selfie::fs::FileSystemError::IoError(
                std::io::Error::other("state directory is not writable").into(),
            ));
        }
        self.inner
            .write_file_private_executable(path, data, if_present, execute)
    }

    fn irregular_target_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        self.inner.irregular_target_refusal(path)
    }
    fn expand_path(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.expand_path(path)
    }
    fn read_file(&self, path: &std::path::Path) -> Result<String, selfie::fs::FileSystemError> {
        self.inner.read_file(path)
    }

    fn read_repository_file(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::RepositoryText, selfie::fs::RepositoryRead> {
        self.inner.read_repository_file(path)
    }
    fn read_file_no_follow(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<selfie::fs::TargetRead, selfie::fs::FileSystemError> {
        self.inner.read_file_no_follow(path)
    }
    fn write_file_no_follow_executable(
        &self,
        path: &selfie::fs::TargetPath,
        data: &[u8],
        if_present: selfie::fs::IfPresent,
        execute: selfie::fs::ExecuteBits,
    ) -> Result<selfie::fs::Placed, selfie::fs::FileSystemError> {
        self.inner
            .write_file_no_follow_executable(path, data, if_present, execute)
    }
    fn execute_bits(&self, path: &std::path::Path) -> selfie::fs::ExecuteBits {
        self.inner.execute_bits(path)
    }
    fn symlink_refusal(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Option<selfie::fs::FileSystemError> {
        self.inner.symlink_refusal(path)
    }
    fn is_owner_only(
        &self,
        path: &selfie::fs::TargetPath,
    ) -> Result<bool, selfie::fs::FileSystemError> {
        self.inner.is_owner_only(path)
    }
    fn remove_file(&self, path: &std::path::Path) -> Result<(), selfie::fs::FileSystemError> {
        self.inner.remove_file(path)
    }
    fn remove_file_if_holding(
        &self,
        path: &selfie::fs::TargetPath,
        expected: &[u8],
    ) -> Result<selfie::fs::Removal, selfie::fs::FileSystemError> {
        self.inner.remove_file_if_holding(path, expected)
    }
    fn path_exists(&self, path: &std::path::Path) -> bool {
        self.inner.path_exists(path)
    }
    fn is_symlink(&self, path: &std::path::Path) -> bool {
        self.inner.is_symlink(path)
    }
    fn list_directory(
        &self,
        path: &std::path::Path,
    ) -> Result<Vec<PathBuf>, selfie::fs::FileSystemError> {
        self.inner.list_directory(path)
    }
    fn canonicalize(&self, path: &std::path::Path) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.canonicalize(path)
    }
    fn identity(
        &self,
        path: &std::path::Path,
    ) -> Result<selfie::fs::FileIdentity, selfie::fs::FileSystemError> {
        self.inner.identity(path)
    }
    fn config_dir(&self) -> Result<PathBuf, selfie::fs::FileSystemError> {
        self.inner.config_dir()
    }
}

// The deploy state is written after each record, not once at the end of the run.
//
// Two entries in one package, in declared order, so which deploys first does
// not depend on directory listing. The filesystem allows exactly two writes to
// the state file: the write-back before the first deploy, and one more. Written
// once after the loop, that write would carry both entries and the run would
// report success; written after each record, the first entry's save takes it,
// the second's fails, and the run stops naming the target that went unrecorded
// while the first is already on disk.
#[tokio::test]
async fn state_is_recorded_after_each_deploy_not_after_the_run() {
    let dirs = TestDirs::new();
    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("a.toml"), "a = 1").unwrap();
    std::fs::write(source_dir.join("b.toml"), "b = 2").unwrap();
    let a = dirs.target_dir.join("a.toml");
    let b = dirs.target_dir.join("b.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[
            ("myapp/a.toml", a.to_str().unwrap()),
            ("myapp/b.toml", b.to_str().unwrap()),
        ],
    );

    let state_file = dirs.state_dir.join("deploy-state.yml");
    let fs = StateWritesFailAfter {
        inner: RealFileSystem,
        state_file: state_file.clone(),
        allowed: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(2)),
    };
    let config = SelfieConfigBuilder::default()
        .environment("test")
        .package_directory(&dirs.package_dir)
        .dotfiles_directory(dirs.dotfiles_dir.clone())
        .state_directory(dirs.state_dir.clone())
        .build();
    let service = DotfileServiceImpl::new(
        YamlPackageRepository::new(
            fs.clone(),
            config.package_directory().clone(),
            SpecOrigin::PackageDirectory,
        ),
        YamlPackageRepository::new(
            fs.clone(),
            config.dotfiles_directory(),
            SpecOrigin::DotfilesDirectory,
        ),
        fs,
        FakeCommandRunner::new(),
        config,
        CancellationToken::new(),
        dirs.sudo_policy,
    );

    let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

    let message = failure_message(&events);
    assert!(
        message.contains("failing to record") && message.contains(b.to_str().unwrap()),
        "the run must stop and name the unrecorded target: {message}"
    );
    let warnings = warning_messages(&events);
    assert!(
        warnings.iter().any(|w| w.starts_with("Deployed")
            && w.contains(b.to_str().unwrap())
            && w.contains("deploy-state.yml")),
        "the warning must say the target was deployed and where it could not be recorded: {warnings:?}"
    );
    assert!(a.exists() && b.exists(), "both targets were deployed");

    let written = std::fs::read_to_string(&state_file).expect("the first save reached disk");
    let state: DeployState = selfie::yaml::parse(&written).expect("state file parses");
    assert!(
        state.get(a.to_str().unwrap()).is_some(),
        "the first deployment was not on disk before the second: {written}"
    );
    assert!(
        state.get(b.to_str().unwrap()).is_none(),
        "the second deployment reached disk through a save that was made to fail: {written}"
    );
}

// The deploy state as one record, and as that record beside a second one that
// another selfie run saved after this run loaded the state. The run's first save
// of the state meets the second, as two overlapping runs would. Both targets
// exist, so an apply keeps their records as orphans rather than dropping them.
struct Overlap {
    state_file: PathBuf,
    seeded: String,
    other: String,
    fs: test_common::PlantsBeforeWrite,
}

fn overlapping_runs(dirs: &TestDirs) -> Overlap {
    let record = |target: &std::path::Path| {
        format!(
            "  {}:\n    source: s\n    checksum: c\n    deployed_at: d\n",
            target.display()
        )
    };
    let seeded = dirs.target_dir.join("seeded.conf");
    let other = dirs.target_dir.join("other-run.conf");
    std::fs::create_dir_all(&dirs.target_dir).unwrap();
    std::fs::write(&seeded, "seeded").unwrap();
    std::fs::write(&other, "other").unwrap();
    let state_file = dirs.state_dir.join("deploy-state.yml");
    std::fs::create_dir_all(&dirs.state_dir).unwrap();
    std::fs::write(&state_file, format!("deployed:\n{}", record(&seeded))).unwrap();
    // `Rewrite::File` takes static text; one leaked string per test.
    let theirs: &'static str = format!("deployed:\n{}{}", record(&seeded), record(&other)).leak();
    Overlap {
        fs: test_common::PlantsBeforeWrite::rewritten_before_write(
            &state_file,
            test_common::Rewrite::File(theirs),
        ),
        state_file,
        seeded: seeded.to_str().unwrap().to_string(),
        other: other.to_str().unwrap().to_string(),
    }
}

#[track_caller]
fn assert_state_holds(state_file: &std::path::Path, targets: &[&str]) {
    let written = std::fs::read_to_string(state_file).unwrap();
    let state: DeployState = selfie::yaml::parse(&written).expect("state file parses");
    for target in targets {
        assert!(state.get(target).is_some(), "{target} was lost: {written}");
    }
    assert_eq!(state.entries().len(), targets.len(), "{written}");
}

// An apply whose state file another run saved to since it was loaded keeps that
// run's record beside its own.
#[tokio::test]
async fn apply_keeps_a_record_another_run_saved_since_the_load() {
    let dirs = TestDirs::new();
    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("a.toml"), "a = 1").unwrap();
    let a = dirs.target_dir.join("a.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/a.toml", a.to_str().unwrap())],
    );
    let overlap = overlapping_runs(&dirs);
    let service = dirs.service_with_fs(overlap.fs.clone(), FakeCommandRunner::new());

    let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

    assert!(
        overlap.fs.rewritten(),
        "the other run's save never happened"
    );
    assert!(
        matches!(
            get_operation_result(&events),
            Some(OperationResult::Success(_))
        ),
        "{events:?}"
    );
    assert_state_holds(
        &overlap.state_file,
        &[&overlap.seeded, &overlap.other, a.to_str().unwrap()],
    );
}

// Track does the same for the record it adds.
#[tokio::test]
async fn track_keeps_a_record_another_run_saved_since_the_load() {
    let dirs = TestDirs::new();
    let target = dirs.target_dir.join("config.toml");
    std::fs::write(&target, "x = 1").unwrap();
    let overlap = overlapping_runs(&dirs);
    let service = dirs.service_with_fs(overlap.fs.clone(), FakeCommandRunner::new());

    let events = track_events(&service, "myapp", target.to_str().unwrap()).await;

    assert!(
        overlap.fs.rewritten(),
        "the other run's save never happened"
    );
    assert!(
        matches!(
            get_operation_result(&events),
            Some(OperationResult::Success(_))
        ),
        "{events:?}"
    );
    assert_state_holds(
        &overlap.state_file,
        &[&overlap.seeded, &overlap.other, target.to_str().unwrap()],
    );
}

#[tokio::test]
async fn test_apply_all_deploys_new_dotfile() {
    let dirs = TestDirs::new();

    // Create a dotfile source file
    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();
    let stream = service.apply_all(ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    let has_deploying = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileDeploying { .. }));
    let has_deployed = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. }));
    assert!(has_deploying, "Should emit DotfileDeploying event");
    assert!(has_deployed, "Should emit DotfileDeployed event");

    assert!(target_file.exists(), "Target file should be created");
    let content = std::fs::read_to_string(&target_file).unwrap();
    assert_eq!(content, "key = \"value\"");

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied {
            deployed_count,
            skipped_count,
            conflict_count,
            ..
        }) => {
            assert_eq!(*deployed_count, 1);
            assert_eq!(*skipped_count, 0);
            assert_eq!(*conflict_count, 0);
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }
}

#[tokio::test]
async fn test_apply_all_skips_when_up_to_date() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();

    // First apply
    let stream = service.apply_all(ApplyOptions::default()).await;
    let _ = collect_events(stream).await;

    // Second apply - should skip
    let stream = service.apply_all(ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    let has_skipped = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileSkipped { .. }));
    assert!(
        has_skipped,
        "Should emit DotfileSkipped event on second apply"
    );

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied {
            deployed_count,
            skipped_count,
            ..
        }) => {
            assert_eq!(*deployed_count, 0);
            assert_eq!(*skipped_count, 1);
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }
}

// A target only its owner can reach may hold a credential the repository copy
// does not, so its conflict is told apart from an ordinary one, in a real run and
// in a dry one. Rendered, it is line counts: only asking for the diff by name gives
// the content, and `Debug`, which a log could carry, holds none of it.
#[tokio::test]
async fn an_owner_only_targets_conflict_is_reported_as_owner_only() {
    use std::os::unix::fs::PermissionsExt as _;
    use test_common::secrets::{FIXTURE_TOKEN, assert_secret_free};

    for dry_run in [false, true] {
        let dirs = TestDirs::new();
        std::fs::write(dirs.package_dir.join("npmrc"), "registry=r\n").unwrap();
        let target = dirs.target_dir.join(".npmrc");
        std::fs::write(&target, format!("registry=r\n_authToken={FIXTURE_TOKEN}\n")).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "npm",
            &[("npmrc", target.to_str().unwrap())],
        );

        let options = ApplyOptions {
            dry_run,
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        let details: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::DotfileConflict { detail, .. } => Some(detail),
                _ => None,
            })
            .collect();
        assert!(
            matches!(
                details[..],
                [ConflictReport::OwnerOnly {
                    resolved_lines: 1,
                    current_lines: 2,
                    ..
                }]
            ),
            "dry run {dry_run}: {details:?}"
        );
        let ConflictReport::OwnerOnly { diff, .. } = details[0] else {
            unreachable!("matched above");
        };
        assert!(
            diff.as_str().contains(FIXTURE_TOKEN),
            "control: the diff itself holds the target's content"
        );
        assert_eq!(
            details[0].to_string(),
            "  target exists and differs from the repository file\n\n  repository file : 1 line\n  \
             current target  : 2 lines\n  (content hidden, since only the target's owner can \
             access it)"
        );
        assert_secret_free(&format!("{events:?}"), FIXTURE_TOKEN, "the events' Debug");
    }
}

// The diff holds the repository file's lines as well, so an owner-only repository
// file hides it where anyone can read the target.
#[tokio::test]
async fn an_owner_only_sources_conflict_is_reported_as_owner_only() {
    use std::os::unix::fs::PermissionsExt as _;
    use test_common::secrets::{FIXTURE_TOKEN, assert_secret_free};

    let dirs = TestDirs::new();
    let source = dirs.package_dir.join("netrc");
    std::fs::write(&source, format!("machine m\npassword {FIXTURE_TOKEN}\n")).unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
    let target = dirs.target_dir.join(".netrc");
    std::fs::write(&target, "machine m\n").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    create_package_with_dotfiles(
        &dirs.package_dir,
        "net",
        &[("netrc", target.to_str().unwrap())],
    );

    let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

    let details: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            PackageEvent::DotfileConflict { detail, .. } => Some(detail),
            _ => None,
        })
        .collect();
    let [report @ ConflictReport::OwnerOnly { diff, .. }] = details[..] else {
        panic!("{details:?}");
    };
    assert!(diff.as_str().contains(FIXTURE_TOKEN), "control");
    assert!(
        report
            .to_string()
            .ends_with("(content hidden, since only the repository file's owner can access it)"),
        "{report}"
    );
    assert_secret_free(&format!("{events:?}"), FIXTURE_TOKEN, "the events' Debug");
}

// `auto_accept` does not overwrite what it was not shown: a conflict where either
// file is owner-only is left, and only a resolver can accept it.
#[tokio::test]
async fn auto_accept_leaves_a_conflict_over_an_owner_only_file() {
    use selfie::dotfile_service::port::{ConflictDetail, ConflictResolution, ConflictResolver};
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Arc;

    struct FixedAnswer(ConflictResolution);

    impl ConflictResolver for FixedAnswer {
        fn resolve(&self, _: &str, _: ConflictDetail<'_>) -> ConflictResolution {
            self.0
        }
    }

    for (source_mode, target_mode, resolver, overwritten) in [
        (0o644, 0o600, None, false),
        (0o600, 0o644, None, false),
        (0o644, 0o600, Some(ConflictResolution::Skip), false),
        (0o644, 0o600, Some(ConflictResolution::Accept), true),
        (0o644, 0o644, None, true),
    ] {
        let dirs = TestDirs::new();
        let source = dirs.package_dir.join("npmrc");
        std::fs::write(&source, "from-repo\n").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(source_mode)).unwrap();
        let target = dirs.target_dir.join(".npmrc");
        std::fs::write(&target, "mine\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(target_mode)).unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "npm",
            &[("npmrc", target.to_str().unwrap())],
        );

        let options = ApplyOptions {
            auto_accept: true,
            conflict_resolver: resolver
                .map(|answer| Arc::new(FixedAnswer(answer)) as Arc<dyn ConflictResolver>),
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        let held = std::fs::read_to_string(&target).unwrap();
        assert_eq!(
            held == "from-repo\n",
            overwritten,
            "{source_mode:o} over {target_mode:o}, {resolver:?}: {events:?}"
        );
        let conflicts = events
            .iter()
            .filter(|event| matches!(event, PackageEvent::DotfileConflict { .. }))
            .count();
        assert_eq!(conflicts, usize::from(!overwritten), "{events:?}");
    }
}

// Deleting `vars:` turns a deployed secret into an ordinary repository file, whose
// conflict shows a diff. The credential is still in the target, which was written
// owner-only, and that keeps it apart.
#[tokio::test]
async fn an_entry_that_was_secret_bearing_conflicts_as_owner_only() {
    use test_common::secrets::{FIXTURE_TOKEN, assert_secret_free};

    let dirs = TestDirs::new();
    std::fs::write(dirs.package_dir.join("creds.tmpl"), "token={{ token }}\n").unwrap();
    let target = dirs.target_dir.join("creds");
    let spec = dirs.package_dir.join("creds.yml");
    let plain = format!(
        "name: creds\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  \
         - source: creds.tmpl\n    target: \"{}\"\n",
        target.display()
    );
    std::fs::write(
        &spec,
        format!("{plain}    vars:\n      token: \"op read x\"\n"),
    )
    .unwrap();
    let runner = FakeCommandRunner::new().succeeding("op read x", FIXTURE_TOKEN.as_bytes());
    let service = dirs.service_with_runner(runner);
    collect_events(service.apply_all(ApplyOptions::default()).await).await;
    assert!(
        std::fs::read_to_string(&target)
            .unwrap()
            .contains(FIXTURE_TOKEN),
        "control: the credential was deployed"
    );

    std::fs::write(&spec, plain).unwrap();
    let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

    assert!(
        events.iter().any(|event| matches!(
            event,
            PackageEvent::DotfileConflict {
                detail: ConflictReport::OwnerOnly { .. },
                ..
            }
        )),
        "{events:?}"
    );
    assert_secret_free(&format!("{events:?}"), FIXTURE_TOKEN, "the events' Debug");
}

// selfie-gr8z.3. A dry run accepts nothing, so `--yes` cannot turn a conflict into
// a skip. An accept would carry the entry to `perform_deploy`'s dry-run skip and
// report it as skipped, with no conflict event and no diff, leaving the summary at
// zero conflicts — and the preview someone runs to see what `--yes` would overwrite
// is the one place that count has to be right.
//
// Both halves are asserted: the conflict that must appear, and the "dry run" skip
// that must not. The event that must not appear is as much the fix as the one that
// must.
#[tokio::test]
async fn a_dry_run_reports_a_conflict_even_when_yes_would_accept_it() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "from the repository\n").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    std::fs::write(&target_file, "hand edited on this machine\n").unwrap();
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();
    let options = ApplyOptions {
        dry_run: true,
        auto_accept: true,
        ..Default::default()
    };
    let events = collect_events(service.apply_all(options).await).await;

    let conflict = events
        .iter()
        .find_map(|e| match e {
            PackageEvent::DotfileConflict {
                detail: ConflictReport::Diff(diff),
                ..
            } => Some(diff.as_str().to_string()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no conflict was reported: {events:?}"));
    assert!(
        !conflict.is_empty(),
        "the conflict carries no diff, which is what a real run would prompt on"
    );

    assert!(
        !events.iter().any(
            |e| matches!(e, PackageEvent::DotfileSkipped { reason, .. } if *reason == SkipReason::DryRun)
        ),
        "the entry was reported as a dry-run skip as well as a conflict: {events:?}"
    );

    match get_operation_result(&events).expect("Should have a Completed event") {
        OperationResult::Success(OperationSuccess::DotfilesApplied {
            conflict_count,
            skipped_count,
            deployed_count,
            ..
        }) => {
            assert_eq!(*conflict_count, 1, "the conflict must be counted");
            assert_eq!(*skipped_count, 0, "it is not also a skip");
            assert_eq!(*deployed_count, 0, "a dry run deploys nothing");
        }
        other => panic!("expected DotfilesApplied, got: {other:?}"),
    }

    assert_eq!(
        std::fs::read_to_string(&target_file).unwrap(),
        "hand edited on this machine\n",
        "a dry run must not write"
    );
}

// The control for the commit above: outside a dry run, `--yes` still overwrites.
// Without this, refusing every auto-accept would pass the test above.
#[tokio::test]
async fn yes_still_overwrites_a_conflict_when_it_is_not_a_dry_run() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "from the repository\n").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    std::fs::write(&target_file, "hand edited on this machine\n").unwrap();
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();
    let options = ApplyOptions {
        auto_accept: true,
        ..Default::default()
    };
    let events = collect_events(service.apply_all(options).await).await;

    assert_eq!(
        std::fs::read_to_string(&target_file).unwrap(),
        "from the repository\n",
        "--yes must still overwrite outside a dry run"
    );
    match get_operation_result(&events).expect("Should have a Completed event") {
        OperationResult::Success(OperationSuccess::DotfilesApplied {
            deployed_count,
            conflict_count,
            ..
        }) => {
            assert_eq!(*deployed_count, 1);
            assert_eq!(*conflict_count, 0);
        }
        other => panic!("expected DotfilesApplied, got: {other:?}"),
    }
}

#[tokio::test]
async fn test_apply_dry_run_does_not_write() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();
    let options = ApplyOptions {
        dry_run: true,
        ..Default::default()
    };
    let stream = service.apply_all(options).await;
    let events = collect_events(stream).await;

    let has_skipped_dry_run = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileSkipped { reason, .. } if *reason == SkipReason::DryRun));
    assert!(
        has_skipped_dry_run,
        "Should emit DotfileSkipped with 'dry run' reason"
    );

    let has_deploying = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileDeploying { .. }));
    assert!(
        !has_deploying,
        "Should NOT emit DotfileDeploying in dry run"
    );

    assert!(
        !target_file.exists(),
        "Target file should NOT exist in dry run"
    );

    // Verify completion counts: deployed should be 0, skipped should include the dry-run skip
    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied {
            deployed_count,
            skipped_count,
            ..
        }) => {
            assert_eq!(*deployed_count, 0, "deployed_count should be 0 in dry run");
            assert_eq!(
                *skipped_count, 1,
                "skipped_count should include the dry-run skip"
            );
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }
}

#[tokio::test]
async fn test_apply_specific_package() {
    let dirs = TestDirs::new();

    let source_dir_a = dirs.package_dir.join("app-a");
    let source_dir_b = dirs.package_dir.join("app-b");
    std::fs::create_dir_all(&source_dir_a).unwrap();
    std::fs::create_dir_all(&source_dir_b).unwrap();
    std::fs::write(source_dir_a.join("a.conf"), "config-a").unwrap();
    std::fs::write(source_dir_b.join("b.conf"), "config-b").unwrap();

    let target_a = dirs.target_dir.join("a.conf");
    let target_b = dirs.target_dir.join("b.conf");

    create_package_with_dotfiles(
        &dirs.package_dir,
        "app-a",
        &[("app-a/a.conf", target_a.to_str().unwrap())],
    );
    create_package_with_dotfiles(
        &dirs.package_dir,
        "app-b",
        &[("app-b/b.conf", target_b.to_str().unwrap())],
    );

    let service = dirs.service();
    let stream = service.apply("app-a", ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied { deployed_count, .. }) => {
            assert_eq!(*deployed_count, 1);
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }

    assert!(target_a.exists(), "app-a dotfile should be deployed");
    assert!(!target_b.exists(), "app-b dotfile should NOT be deployed");
}

#[tokio::test]
async fn test_apply_conflict_detected() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"new-value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();

    // First deploy
    let stream = service.apply_all(ApplyOptions::default()).await;
    let _ = collect_events(stream).await;

    // Modify target and source
    std::fs::write(&target_file, "key = \"user-modified\"").unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"updated-source\"").unwrap();

    // Apply again without auto_accept
    let stream = service.apply_all(ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    let has_conflict = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileConflict { .. }));
    assert!(has_conflict, "Should emit DotfileConflict event");

    let content = std::fs::read_to_string(&target_file).unwrap();
    assert_eq!(content, "key = \"user-modified\"");
}

#[tokio::test]
async fn test_apply_conflict_auto_accept() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"original\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();

    // First deploy
    let stream = service.apply_all(ApplyOptions::default()).await;
    let _ = collect_events(stream).await;

    // Modify target and source
    std::fs::write(&target_file, "key = \"user-modified\"").unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"updated-source\"").unwrap();

    // Apply with auto_accept
    let options = ApplyOptions {
        auto_accept: true,
        ..Default::default()
    };
    let stream = service.apply_all(options).await;
    let events = collect_events(stream).await;

    let has_deployed = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. }));
    assert!(has_deployed, "Should deploy with auto_accept");

    let content = std::fs::read_to_string(&target_file).unwrap();
    assert_eq!(content, "key = \"updated-source\"");
}

// `--yes` overwrites a conflict without asking, even with a resolver supplied,
// as the CLI always supplies one. The resolver accepts, so asking it would still
// overwrite and only the count tells the two apart.
#[tokio::test]
async fn auto_accept_overwrites_a_conflict_without_asking_the_resolver() {
    let dirs = TestDirs::new();
    std::fs::create_dir_all(dirs.package_dir.join("app")).unwrap();
    std::fs::write(dirs.package_dir.join("app/a.conf"), "ours").unwrap();
    let conflicted = dirs.target_dir.join("a.conf");
    std::fs::write(&conflicted, "theirs").unwrap();
    create_package_with_dotfiles(
        &dirs.package_dir,
        "app",
        &[("app/a.conf", conflicted.to_str().unwrap())],
    );
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let options = ApplyOptions {
        auto_accept: true,
        ..counting_resolver(&asked)
    };

    let events = collect_events(dirs.service().apply_all(options).await).await;

    assert_eq!(
        asked.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the resolver must not be asked: {events:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&conflicted).unwrap(),
        "ours",
        "control: the conflict was overwritten: {events:?}"
    );
}

#[tokio::test]
async fn test_apply_conflict_resolver_accept() {
    use selfie::dotfile_service::port::{ConflictDetail, ConflictResolution, ConflictResolver};
    use std::sync::Arc;

    // A test resolver that always accepts conflicts.
    struct AlwaysAccept;
    impl ConflictResolver for AlwaysAccept {
        fn resolve(&self, _target: &str, _detail: ConflictDetail<'_>) -> ConflictResolution {
            ConflictResolution::Accept
        }
    }

    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"original\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();

    // First deploy
    let stream = service.apply_all(ApplyOptions::default()).await;
    let _ = collect_events(stream).await;

    // Modify target and source to create a conflict
    std::fs::write(&target_file, "key = \"user-modified\"").unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"updated-source\"").unwrap();

    // Apply with a resolver that accepts
    let options = ApplyOptions {
        conflict_resolver: Some(Arc::new(AlwaysAccept)),
        ..Default::default()
    };
    let stream = service.apply_all(options).await;
    let events = collect_events(stream).await;

    // Should deploy (not emit a conflict event)
    let has_conflict = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileConflict { .. }));
    assert!(
        !has_conflict,
        "Should NOT emit DotfileConflict when resolver accepts"
    );

    let has_deployed = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. }));
    assert!(has_deployed, "Should deploy when resolver accepts");

    let content = std::fs::read_to_string(&target_file).unwrap();
    assert_eq!(content, "key = \"updated-source\"");
}

#[tokio::test]
async fn test_apply_conflict_resolver_skip() {
    use selfie::dotfile_service::port::{ConflictDetail, ConflictResolution, ConflictResolver};
    use std::sync::Arc;

    // A test resolver that always skips conflicts.
    struct AlwaysSkip;
    impl ConflictResolver for AlwaysSkip {
        fn resolve(&self, _target: &str, _detail: ConflictDetail<'_>) -> ConflictResolution {
            ConflictResolution::Skip
        }
    }

    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"original\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();

    // First deploy
    let stream = service.apply_all(ApplyOptions::default()).await;
    let _ = collect_events(stream).await;

    // Modify target and source to create a conflict
    std::fs::write(&target_file, "key = \"user-modified\"").unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"updated-source\"").unwrap();

    // Apply with a resolver that skips
    let options = ApplyOptions {
        conflict_resolver: Some(Arc::new(AlwaysSkip)),
        ..Default::default()
    };
    let stream = service.apply_all(options).await;
    let events = collect_events(stream).await;

    // Should NOT deploy, should emit conflict event (resolver returned Skip)
    let has_deployed = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. }));
    assert!(!has_deployed, "Should NOT deploy when resolver skips");

    // Target should still have the user's content
    let content = std::fs::read_to_string(&target_file).unwrap();
    assert_eq!(content, "key = \"user-modified\"");
}

// A resolver prints from its own thread, so it must not start while the
// consumer still has earlier rows to render. The consumer here is slow on
// tokio's paused clock, and the clock does not move while the resolver runs,
// so a resolver called early sees the rows unread every time. The fixtures run
// no real command: on the paused clock its timeout would fire at once.
//
// Applies with a resolver that snapshots what the consumer has taken each time
// it is asked, and skips. Returns the snapshots and every event taken, as
// `Debug` text.
async fn apply_with_a_slow_consumer(
    service: &impl DotfileService,
) -> (Vec<Vec<String>>, Vec<String>) {
    use selfie::dotfile_service::port::{ConflictDetail, ConflictResolution, ConflictResolver};
    use std::sync::{Arc, Mutex};

    struct Snapshot {
        taken: Arc<Mutex<Vec<String>>>,
        seen: Arc<Mutex<Vec<Vec<String>>>>,
    }
    impl ConflictResolver for Snapshot {
        fn resolve(&self, _target: &str, _detail: ConflictDetail<'_>) -> ConflictResolution {
            let taken = self.taken.lock().unwrap().clone();
            self.seen.lock().unwrap().push(taken);
            ConflictResolution::Skip
        }
    }

    let taken = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let options = ApplyOptions {
        conflict_resolver: Some(Arc::new(Snapshot {
            taken: Arc::clone(&taken),
            seen: Arc::clone(&seen),
        })),
        ..Default::default()
    };
    let mut stream = service.apply_all(options).await;
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        let Some(event) = stream.next().await else {
            break;
        };
        taken.lock().unwrap().push(format!("{event:?}"));
    }
    let seen = seen.lock().unwrap().clone();
    let taken = taken.lock().unwrap().clone();
    (seen, taken)
}

// Assert the resolver was asked once, having seen exactly the events before the
// declined conflict, and return those events.
fn every_earlier_event<'a>(seen: &[Vec<String>], taken: &'a [String]) -> &'a [String] {
    let conflict = taken
        .iter()
        .position(|e| e.starts_with("DotfileConflict") && e.contains("declined: true"))
        .expect("no declined conflict was reported");
    let before = &taken[..conflict];
    assert_eq!(seen.len(), 1, "the resolver was asked {} times", seen.len());
    assert_eq!(
        seen[0], before,
        "the resolver ran with earlier events unread"
    );
    before
}

// Set up one package whose entries walk a (up to date), b (new) and c (a
// conflict), and return c's target.
async fn three_entries_ending_in_a_conflict(dirs: &TestDirs) -> PathBuf {
    let source_dir = dirs.package_dir.join("app");
    std::fs::create_dir_all(&source_dir).unwrap();
    for name in ["a", "b", "c"] {
        std::fs::write(source_dir.join(name), format!("{name} from the repository")).unwrap();
    }
    let target = |name: &str| dirs.target_dir.join(name).to_str().unwrap().to_string();
    let (a, b, c) = (target("a"), target("b"), target("c"));

    // a and c deploy first; b joins afterwards, so the second run deploys it.
    create_package_with_dotfiles(&dirs.package_dir, "app", &[("app/a", &a), ("app/c", &c)]);
    let _ = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
    create_package_with_dotfiles(
        &dirs.package_dir,
        "app",
        &[("app/a", &a), ("app/b", &b), ("app/c", &c)],
    );
    std::fs::write(&c, "c edited at the target").unwrap();
    std::fs::write(source_dir.join("c"), "c edited in the repository").unwrap();
    PathBuf::from(c)
}

#[tokio::test(start_paused = true)]
async fn a_conflict_is_put_to_the_resolver_only_after_every_earlier_event_is_taken() {
    let dirs = TestDirs::new();
    three_entries_ending_in_a_conflict(&dirs).await;

    let (seen, taken) = apply_with_a_slow_consumer(&dirs.service()).await;
    let before = every_earlier_event(&seen, &taken);

    // The fixture reaches both earlier outcomes, so the snapshot has rows to miss.
    assert!(
        before
            .iter()
            .any(|e| e.contains("DotfileSkipped") && e.contains("UpToDate")),
        "{before:#?}"
    );
    assert!(
        before.iter().any(|e| e.contains("DotfileDeployed")),
        "{before:#?}"
    );
}

// Applies with a counting resolver while a slow consumer cancels `token` as it
// takes each event. The consumer takes its first event only once the run is
// waiting for it. Returns how often the resolver was asked, and the events.
async fn apply_canceling_at_the_first_event(
    service: &impl DotfileService,
    token: &CancellationToken,
) -> (usize, Vec<PackageEvent>) {
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut stream = service.apply_all(counting_resolver(&asked)).await;
    let mut events = Vec::new();
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        let Some(event) = stream.next().await else {
            break;
        };
        token.cancel();
        events.push(event);
    }
    (asked.load(std::sync::atomic::Ordering::SeqCst), events)
}

// Assert a run canceled before its prompt never asked, and stopped at the
// conflicted entry as a canceled run stops at any entry.
fn assert_canceled_before_the_prompt(asked: usize, events: &[PackageEvent]) {
    assert_eq!(asked, 0, "the resolver was asked on a canceled run");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PackageEvent::Canceled { .. })),
        "{events:#?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PackageEvent::DotfileConflict { .. })),
        "a canceled entry is not counted as a conflict: {events:#?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_run_canceled_before_its_prompt_never_asks_the_resolver() {
    let dirs = TestDirs::new();
    let c = three_entries_ending_in_a_conflict(&dirs).await;
    let token = CancellationToken::new();
    let service = dirs.service_with_runner_and_token(FakeCommandRunner::new(), token.clone());

    let (asked, events) = apply_canceling_at_the_first_event(&service, &token).await;

    assert_canceled_before_the_prompt(asked, &events);
    assert_eq!(
        std::fs::read_to_string(&c).unwrap(),
        "c edited at the target"
    );
}

// A run whose stream is dropped while it waits for the consumer never prompts:
// nothing reads the stream to show the prompt beside.
#[tokio::test(start_paused = true)]
async fn a_run_whose_stream_is_dropped_before_its_prompt_never_asks_the_resolver() {
    let dirs = TestDirs::new();
    let c = three_entries_ending_in_a_conflict(&dirs).await;
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let mut stream = dirs.service().apply_all(counting_resolver(&asked)).await;
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    assert!(stream.next().await.is_some());
    drop(stream);
    // Lets the run finish. The clock does not move while a resolver runs, so
    // this cannot return before one would have answered.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_to_string(&c).unwrap(),
        "c edited at the target"
    );
}

// A drift event names the repository file the target was compared against,
// relative to the package directory, so a reader can see which entry drifted.
// Two entries, one drifted, so a source taken from the wrong entry fails too.
#[tokio::test]
async fn a_drift_event_names_the_source_it_compared() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();
    std::fs::write(source_dir.join("theme.toml"), "dark = true").unwrap();

    let config = dirs.target_dir.join("config.toml");
    let theme = dirs.target_dir.join("theme.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[
            ("myapp/config.toml", config.to_str().unwrap()),
            ("myapp/theme.toml", theme.to_str().unwrap()),
        ],
    );

    let service = dirs.service();
    let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;
    std::fs::write(&theme, "dark = false").unwrap();

    let events = collect_events(service.check_drift().await).await;

    let sources: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            PackageEvent::DotfileDriftDetected { source, .. } => {
                Some(source.relative().to_string())
            }
            _ => None,
        })
        .collect();
    assert_eq!(sources, vec!["myapp/theme.toml".to_string()], "{events:?}");
    let based_on_the_package_directory = events.iter().any(|e| {
        matches!(
            e,
            PackageEvent::DotfileDriftDetected { source, .. }
                if source.base().is_some_and(|base| base.directory == dirs.package_dir)
        )
    });
    assert!(based_on_the_package_directory, "{events:?}");
}

#[tokio::test]
async fn test_check_drift_detects_target_change() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();

    // First deploy
    let stream = service.apply_all(ApplyOptions::default()).await;
    let _ = collect_events(stream).await;

    // Modify target externally
    std::fs::write(&target_file, "key = \"modified\"").unwrap();

    // Check drift
    let stream = service.check_drift().await;
    let events = collect_events(stream).await;

    let has_drift = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileDriftDetected { .. }));
    assert!(has_drift, "Should detect drift after target modification");

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfileDriftChecked {
            drift_count,
            total_count,
            ..
        }) => {
            assert_eq!(*drift_count, 1);
            assert_eq!(*total_count, 1);
        }
        other => panic!("Expected DotfileDriftChecked success, got: {other:?}"),
    }
}

#[tokio::test]
async fn test_check_drift_no_drift_when_up_to_date() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();

    // Deploy
    let stream = service.apply_all(ApplyOptions::default()).await;
    let _ = collect_events(stream).await;

    // Check drift - should be clean
    let stream = service.check_drift().await;
    let events = collect_events(stream).await;

    let has_drift = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileDriftDetected { .. }));
    assert!(!has_drift, "Should not detect drift when up to date");

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfileDriftChecked { drift_count, .. }) => {
            assert_eq!(*drift_count, 0);
        }
        other => panic!("Expected DotfileDriftChecked success, got: {other:?}"),
    }
}

#[tokio::test]
async fn test_check_drift_missing_source_emits_warning() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();

    // First deploy
    let stream = service.apply_all(ApplyOptions::default()).await;
    let _ = collect_events(stream).await;

    // Delete the source file
    std::fs::remove_file(source_dir.join("config.toml")).unwrap();

    // Check drift — should refuse the entry for its missing source, not panic
    let stream = service.check_drift().await;
    let events = collect_events(stream).await;

    assert_eq!(
        refusals(&events),
        vec![(Condition::Absent, Location::Source)],
        "{:?}",
        warning_messages(&events)
    );

    // Should still complete successfully
    let result = get_operation_result(&events).expect("Should have a Completed event");
    assert!(
        matches!(
            result,
            OperationResult::Success(OperationSuccess::DotfileDriftChecked { .. })
        ),
        "Should still complete with DotfileDriftChecked even with missing source"
    );
}

#[tokio::test]
async fn test_apply_all_no_dotfiles_packages() {
    let dirs = TestDirs::new();

    let yaml = r#"name: no-config-pkg
environments:
  test:
    install: "echo installed"
"#;
    std::fs::write(dirs.package_dir.join("no-config-pkg.yml"), yaml).unwrap();

    let service = dirs.service();

    let stream = service.apply_all(ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied {
            deployed_count,
            skipped_count,
            conflict_count,
            ..
        }) => {
            assert_eq!(*deployed_count, 0);
            assert_eq!(*skipped_count, 0);
            assert_eq!(*conflict_count, 0);
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }
}

#[tokio::test]
async fn test_apply_rejects_path_traversal() {
    let dirs = TestDirs::new();

    let target_file = dirs.target_dir.join("secret.txt");

    // Source uses "../" to escape the dotfiles directory — should be caught by
    // validate_source_path's normalize_path logic before any file I/O.
    create_package_with_dotfiles(
        &dirs.package_dir,
        "evil-pkg",
        &[("../../etc/passwd", target_file.to_str().unwrap())],
    );

    let service = dirs.service();
    let stream = service.apply_all(ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    // Should be refused specifically for path traversal
    let has_traversal_refusal = events.iter().any(|e| {
        matches!(e, PackageEvent::DotfileRefused { refusal, .. }
            if refusal.message.to_string().contains("escapes YAML base directory"))
    });
    assert!(
        has_traversal_refusal,
        "Should refuse the entry for its path escaping the YAML base directory"
    );
    assert_eq!(
        refusals(&events),
        vec![(Condition::Escapes, Location::Source)]
    );

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied {
            deployed_count,
            skipped_count,
            refused_count,
            ..
        }) => {
            // Refused, not skipped: selfie was asked to deploy this and did not.
            // The `skipped_count == 0` half is the load-bearing one — it is what
            // fails if the two buckets are merged again (selfie-c28).
            assert_eq!(*refused_count, 1);
            assert_eq!(*skipped_count, 0);
            assert_eq!(*deployed_count, 0);
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }
}

#[tokio::test]
async fn test_apply_missing_source_warns_and_skips() {
    let dirs = TestDirs::new();

    let target_file = dirs.target_dir.join("config.toml");
    // Source file "nonexistent/config.toml" does not exist alongside the YAML
    create_package_with_dotfiles(
        &dirs.package_dir,
        "missing-src",
        &[("nonexistent/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();
    let stream = service.apply_all(ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    // Missing, so `Absent`: `Unreadable` is for a file that is there.
    assert_eq!(
        refusals(&events),
        vec![(Condition::Absent, Location::Source)],
        "{:?}",
        warning_messages(&events)
    );

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied {
            deployed_count,
            skipped_count,
            refused_count,
            ..
        }) => {
            // Refused, not skipped: selfie was asked to deploy this and did not.
            // The `skipped_count == 0` half is the load-bearing one — it is what
            // fails if the two buckets are merged again (selfie-c28).
            assert_eq!(*refused_count, 1);
            assert_eq!(*skipped_count, 0);
            assert_eq!(*deployed_count, 0);
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }
}

#[tokio::test]
async fn test_apply_source_only_change_redeploys() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"original\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();

    // First deploy
    let stream = service.apply_all(ApplyOptions::default()).await;
    let _ = collect_events(stream).await;

    // Change ONLY the source file (target still matches last deploy)
    std::fs::write(source_dir.join("config.toml"), "key = \"updated\"").unwrap();

    // Apply again — should redeploy (RepoChanged drift), not conflict
    let stream = service.apply_all(ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied {
            deployed_count,
            conflict_count,
            ..
        }) => {
            assert_eq!(*deployed_count, 1);
            assert_eq!(*conflict_count, 0);
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }

    let content = std::fs::read_to_string(&target_file).unwrap();
    assert_eq!(content, "key = \"updated\"");
}

// The apply failed for a name no package answers, for this reason.
fn assert_no_such_package(
    events: &[PackageEvent],
    expected_name: &str,
    expected_reason: selfie::package::event::NoSuchPackageReason,
) {
    match get_operation_result(events) {
        Some(OperationResult::Failure(OperationFailure::NoSuchPackage {
            name, reason, ..
        })) => {
            assert_eq!(name, expected_name);
            assert_eq!(*reason, expected_reason);
        }
        other => panic!("expected NoSuchPackage, got: {other:?}"),
    }
}

// The failure for a name only a `name:` field answers to, from apply.
async fn apply_failure_for(declared: &str, requested: &str) -> String {
    let dirs = TestDirs::new();
    write_package_yaml(
        &dirs.package_dir,
        "nvim",
        &format!("name: {declared}\nenvironments:\n  test:\n    install: \"true\"\n"),
    );
    let events = collect_events(
        dirs.service()
            .apply(requested, ApplyOptions::default())
            .await,
    )
    .await;
    match get_operation_result(&events) {
        Some(OperationResult::Failure(failure)) => failure.to_string(),
        other => panic!("expected a failure, got: {other:?}"),
    }
}

// The hint names the file to use, compared with case folded, and never the
// `name:` field as the thing to run.
#[tokio::test]
async fn apply_by_a_name_field_suggests_the_file_name() {
    assert_eq!(
        apply_failure_for("NeoVim", "neovim").await,
        "No package named 'neovim' was found. packages/nvim.yml declares `name: NeoVim`; a \
         package is named by its file, so use 'nvim'"
    );
}

// With no `name:` field answering, the sentence carries no hint.
#[tokio::test]
async fn apply_by_an_unknown_name_has_no_hint() {
    assert_eq!(
        apply_failure_for("nvim", "neovim").await,
        "No package named 'neovim' was found"
    );
}

#[tokio::test]
async fn test_apply_nonexistent_package_name() {
    let dirs = TestDirs::new();

    // Create a real package, but we'll apply a non-existent one
    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();
    let stream = service.apply("no-such-pkg", ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    // A success with every count at zero would read as "already up to date".
    assert_no_such_package(
        &events,
        "no-such-pkg",
        selfie::package::event::NoSuchPackageReason::NotFound,
    );

    assert!(
        !target_file.exists(),
        "Target file should NOT be deployed for non-matching package"
    );
}

// The package asked for may be a standalone dotfile in the directory selfie
// could not list, so "not found" alone would send the user looking for a typo.
#[tokio::test]
async fn apply_by_name_says_an_unlistable_directory_may_hold_the_package() {
    let Some((dirs, _target)) = dirs_with_an_unlistable_dotfiles_directory() else {
        eprintln!("SKIP apply_by_name_says_an_unlistable_directory_may_hold_the_package");
        return;
    };

    let events = collect_events(
        dirs.service_with_dotfiles()
            .apply("standalone", ApplyOptions::default())
            .await,
    )
    .await;

    assert_no_such_package(
        &events,
        "standalone",
        selfie::package::event::NoSuchPackageReason::MaybeInUnlistableDirectory,
    );
}

// A symlink loop at the dotfiles directory is not a directory that could not be
// listed, and the reason says so. "Could not be listed" asserts a directory is there
// holding entries selfie cannot see, which sends the user to look inside something
// that may not exist.
//
// The pair with the test above is the point: two states, two reasons. A single test
// asserting "some unreadable reason" would pass with both collapsed into one.
#[tokio::test]
async fn apply_by_name_says_an_unchecked_directory_is_unknown_rather_than_unlistable() {
    let dirs = TestDirs::new();
    std::fs::remove_dir_all(&dirs.dotfiles_dir).unwrap();
    std::os::unix::fs::symlink(&dirs.dotfiles_dir, &dirs.dotfiles_dir).unwrap();

    let events = collect_events(
        dirs.service_with_dotfiles()
            .apply("standalone", ApplyOptions::default())
            .await,
    )
    .await;

    assert_no_such_package(
        &events,
        "standalone",
        selfie::package::event::NoSuchPackageReason::MaybeInUncheckableDirectory,
    );
}

// A spec that failed to parse is dropped before the name is looked for, so "no
// package named" would send the user looking for a file that is there.
#[tokio::test]
async fn apply_by_name_says_an_unparsable_spec_could_not_be_loaded() {
    let dirs = TestDirs::new();
    write_package_yaml(&dirs.package_dir, "bat", "name: bat\nenvironments: [\n");

    let events = collect_events(dirs.service().apply("bat", ApplyOptions::default()).await).await;

    assert_no_such_package(
        &events,
        "bat",
        selfie::package::event::NoSuchPackageReason::NotLoaded,
    );
}

// A package is named by its file, as package lookup resolves it, so a `name:`
// field that differs from the file name does not hide the package from apply.
#[tokio::test]
async fn apply_by_name_matches_the_file_name_not_the_name_field() {
    let dirs = TestDirs::new();
    std::fs::write(dirs.package_dir.join("init.lua"), "-- nvim").unwrap();
    let target = dirs.target_dir.join("init.lua");
    write_package_yaml(
        &dirs.package_dir,
        "nvim",
        &format!(
            "name: neovim\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  - \
             source: init.lua\n    target: {}\n",
            target.display()
        ),
    );

    let events = collect_events(dirs.service().apply("nvim", ApplyOptions::default()).await).await;

    assert_eq!(refused_count(&events), 0, "events: {events:?}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "-- nvim");
}

// Package files are matched ignoring case, so apply accepts a name the other
// package commands accept.
#[tokio::test]
async fn apply_by_name_ignores_case() {
    let dirs = TestDirs::new();
    std::fs::write(dirs.package_dir.join("bat.conf"), "theme = dark").unwrap();
    let target = dirs.target_dir.join("bat.conf");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "bat",
        &[("bat.conf", target.to_str().unwrap())],
    );

    let events = collect_events(dirs.service().apply("BAT", ApplyOptions::default()).await).await;

    assert_eq!(refused_count(&events), 0, "events: {events:?}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "theme = dark");
}

// A spec's name is its file name with case folded, so `dotfiles/Bat.yml` is the
// same package as `packages/bat.yml`, and only the packages/ copy deploys.
#[tokio::test]
async fn a_name_in_both_directories_differing_in_case_deploys_only_the_packages_copy() {
    let dirs = TestDirs::new();
    std::fs::write(dirs.package_dir.join("bat.conf"), "from packages").unwrap();
    let packages_target = dirs.target_dir.join("packages-bat.conf");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "bat",
        &[("bat.conf", packages_target.to_str().unwrap())],
    );
    std::fs::write(dirs.dotfiles_dir.join("bat.conf"), "from dotfiles").unwrap();
    let dotfiles_target = dirs.target_dir.join("dotfiles-bat.conf");
    create_package_with_dotfiles(
        &dirs.dotfiles_dir,
        "Bat",
        &[("bat.conf", dotfiles_target.to_str().unwrap())],
    );

    let events = collect_events(
        dirs.service_with_dotfiles()
            .apply_all(ApplyOptions::default())
            .await,
    )
    .await;

    assert_eq!(
        std::fs::read_to_string(&packages_target).unwrap(),
        "from packages"
    );
    assert!(
        !dotfiles_target.exists(),
        "the dotfiles/ copy must not deploy; events: {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            PackageEvent::ComposedWarning { warning, .. }
                if warning.to_string().contains("Duplicate name 'bat'")
        )),
        "the collision must be reported; events: {events:?}"
    );
}

// A packages/ spec that failed to parse still claims its name. Deploying the
// dotfiles/ spec of that name in its place would apply a file the user did not
// mean, and applying the name says the packages/ spec could not be loaded.
#[tokio::test]
async fn an_unparsable_packages_spec_keeps_its_dotfiles_namesake_from_deploying() {
    let dirs = TestDirs::new();
    write_package_yaml(&dirs.package_dir, "bat", "name: bat\nenvironments: [\n");
    std::fs::write(dirs.dotfiles_dir.join("bat.conf"), "from dotfiles").unwrap();
    let dotfiles_target = dirs.target_dir.join("bat.conf");
    create_package_with_dotfiles(
        &dirs.dotfiles_dir,
        "bat",
        &[("bat.conf", dotfiles_target.to_str().unwrap())],
    );

    let all = collect_events(
        dirs.service_with_dotfiles()
            .apply_all(ApplyOptions::default())
            .await,
    )
    .await;

    assert!(
        !dotfiles_target.exists(),
        "the dotfiles/ copy must not deploy; events: {all:?}"
    );
    assert!(
        all.iter().any(|e| matches!(
            e,
            PackageEvent::ComposedWarning { warning, .. }
                if warning.to_string().contains("Not using 'bat' from dotfiles/")
        )),
        "the skipped namesake must be reported; events: {all:?}"
    );

    let named = collect_events(
        dirs.service_with_dotfiles()
            .apply("bat", ApplyOptions::default())
            .await,
    )
    .await;

    assert!(
        !dotfiles_target.exists(),
        "the dotfiles/ copy must not deploy; events: {named:?}"
    );
    assert_no_such_package(
        &named,
        "bat",
        selfie::package::event::NoSuchPackageReason::NotLoaded,
    );
}

#[tokio::test]
async fn test_deploy_state_persists_across_service_instances() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    // Deploy with first service instance
    let service1 = dirs.service();
    let stream = service1.apply_all(ApplyOptions::default()).await;
    let _ = collect_events(stream).await;

    // Create a FRESH service instance and apply again
    let service2 = dirs.service();
    let stream = service2.apply_all(ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    // Should skip (up to date), proving state was read from disk
    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied { skipped_count, .. }) => {
            assert_eq!(*skipped_count, 1);
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }
}

// A state file in the shape selfie wrote before entries were keyed by target is
// refused like any other unparsable file, with the repair named. Drift warns
// and carries on; apply refuses and leaves the file as it was.
//
// The cost of that refusal is one run: once the file is moved aside, the next
// apply records every target whose content already matches without a prompt.
#[tokio::test]
async fn a_source_keyed_state_file_is_refused_with_the_repair_named() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    std::fs::write(&target_file, "key = \"value\"").unwrap();
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let checksum = selfie::dotfile_service::deploy::compute_checksum(b"key = \"value\"");
    let old_shape = format!(
        "deployed:\n  myapp/config.toml:\n    target: {}\n    source_checksum: {checksum}\n    \
         deployed_checksum: {checksum}\n    deployed_at: \"2026-01-01T00:00:00+00:00\"\n",
        target_file.display()
    );
    let state_file = dirs.state_dir.join("deploy-state.yml");
    std::fs::write(&state_file, &old_shape).unwrap();

    let events = collect_events(dirs.service().check_drift().await).await;
    let warnings = warning_messages(&events);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("Cannot parse deploy state") && w.contains("move it aside")),
        "drift must report the old shape as unparsable and name the repair: {warnings:?}"
    );

    let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
    let message = failure_message(&events);
    assert!(
        message.contains("Cannot parse deploy state") && message.contains("move it aside"),
        "apply must refuse over the old shape and name the repair: {message}"
    );
    assert_eq!(
        std::fs::read_to_string(&state_file).unwrap(),
        old_shape,
        "the old-shape state file was written over"
    );

    // The one-time cost: with the file gone, the matching target is recorded
    // through the skip arm and nothing is deployed or asked about.
    std::fs::remove_file(&state_file).unwrap();
    let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
    match get_operation_result(&events).expect("no Completed event") {
        OperationResult::Success(OperationSuccess::DotfilesApplied {
            deployed_count,
            skipped_count,
            conflict_count,
            ..
        }) => {
            assert_eq!(
                (*deployed_count, *skipped_count, *conflict_count),
                (0, 1, 0)
            );
        }
        other => panic!("expected the matching target to be skipped and recorded, got {other:?}"),
    }
    let written = std::fs::read_to_string(&state_file).expect("state file rewritten");
    let state: DeployState = selfie::yaml::parse(&written).expect("new shape parses");
    assert!(
        state.get(target_file.to_str().unwrap()).is_some(),
        "the target was not recorded under its own path: {written}"
    );
}

// One source deployed to two targets is two records, because each target has
// its own file on disk and its own checksum.
#[tokio::test]
async fn one_source_deployed_to_two_targets_records_both() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("shell");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("rc"), "alias ll='ls -l'\n").unwrap();

    let zshrc = dirs.target_dir.join(".zshrc");
    let bashrc = dirs.target_dir.join(".bashrc");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "shell",
        &[
            ("shell/rc", zshrc.to_str().unwrap()),
            ("shell/rc", bashrc.to_str().unwrap()),
        ],
    );

    let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
    match get_operation_result(&events).expect("no Completed event") {
        OperationResult::Success(OperationSuccess::DotfilesApplied { deployed_count, .. }) => {
            assert_eq!(*deployed_count, 2);
        }
        other => panic!("expected both targets to deploy, got {other:?}"),
    }

    let written =
        std::fs::read_to_string(dirs.state_dir.join("deploy-state.yml")).expect("state file");
    let state: DeployState = selfie::yaml::parse(&written).expect("state file parses");
    assert_eq!(
        state.entries().len(),
        2,
        "two targets from one source collapsed into one record: {written}"
    );
    for target in [&zshrc, &bashrc] {
        let entry = state
            .get(target.to_str().unwrap())
            .unwrap_or_else(|| panic!("{} was not recorded: {written}", target.display()));
        assert_eq!(entry.source(), "shell/rc");
    }
}

// A spec the collection could not parse leaves part of the check undone, so it
// counts as one refusal and fails the check, as apply counts it. The count comes
// from the same warnings the run relays, so the two cannot disagree.
#[tokio::test]
async fn check_drift_counts_a_spec_it_could_not_load() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    std::fs::write(&target_file, "key = \"value\"").unwrap();
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );
    std::fs::write(dirs.package_dir.join("broken.yml"), "environments: {oops\n").unwrap();

    let events = collect_events(dirs.service().check_drift().await).await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfileDriftChecked {
            refused_count,
            total_count,
            ..
        }) => {
            assert_eq!(*refused_count, 1, "events: {events:?}");
            assert_eq!(*total_count, 1, "the loadable spec is still compared");
        }
        other => panic!("Expected DotfileDriftChecked success, got: {other:?}"),
    }
}

#[tokio::test]
async fn test_dry_run_does_not_persist_state() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    // Dry-run apply
    let service1 = dirs.service();
    let options = ApplyOptions {
        dry_run: true,
        ..Default::default()
    };
    let stream = service1.apply_all(options).await;
    let _ = collect_events(stream).await;

    // Create fresh service and do a real apply
    let service2 = dirs.service();
    let stream = service2.apply_all(ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    // Should deploy (not skip), proving dry run didn't write state
    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied { deployed_count, .. }) => {
            assert_eq!(*deployed_count, 1);
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }
}

#[tokio::test]
async fn test_apply_multiple_dotfiles_in_one_package() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value1\"").unwrap();
    std::fs::write(source_dir.join("settings.yml"), "setting: true").unwrap();

    let target_file1 = dirs.target_dir.join("config.toml");
    let target_file2 = dirs.target_dir.join("settings.yml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[
            ("myapp/config.toml", target_file1.to_str().unwrap()),
            ("myapp/settings.yml", target_file2.to_str().unwrap()),
        ],
    );

    let service = dirs.service();
    let stream = service.apply_all(ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied { deployed_count, .. }) => {
            assert_eq!(*deployed_count, 2);
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }

    assert!(target_file1.exists(), "First dotfile should be deployed");
    assert!(target_file2.exists(), "Second dotfile should be deployed");
}

#[tokio::test]
async fn test_apply_target_parent_dir_is_file() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    // Create a regular file where the parent directory should be, making it
    // impossible to create the target path (a file can't also be a directory)
    let blocker = dirs.target_dir.join("not-a-dir");
    std::fs::write(&blocker, "I am a file, not a directory").unwrap();

    let target_file = blocker.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let service = dirs.service();
    let stream = service.apply_all(ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    assert_eq!(
        refusals(&events),
        vec![(Condition::NotADirectory, Location::AboveTarget)],
        "{:?}",
        warning_messages(&events)
    );

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied {
            deployed_count,
            skipped_count,
            refused_count,
            ..
        }) => {
            // Refused, not skipped: selfie was asked to deploy this and did not.
            // The `skipped_count == 0` half is the load-bearing one — it is what
            // fails if the two buckets are merged again (selfie-c28).
            assert_eq!(*refused_count, 1);
            assert_eq!(*skipped_count, 0);
            assert_eq!(*deployed_count, 0);
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }
}

// A state file selfie cannot parse is never written over: apply refuses before
// it deploys anything, so the file is still there to repair.
//
// The positive control runs the same package once the file is usable, so a
// refusal that fires for every state file, or a package that never deploys,
// cannot pass this.
#[tokio::test]
async fn apply_refuses_over_an_unparsable_state_file_and_leaves_it_untouched() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let state_file = dirs.state_dir.join("deploy-state.yml");
    let garbage = b"{{{{not valid yaml!!! garbage $$$";
    std::fs::write(&state_file, garbage).unwrap();

    let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

    let message = failure_message(&events);
    assert!(
        message.contains("Cannot parse deploy state") && message.contains("deploy-state.yml"),
        "the refusal must say the file could not be parsed and name it: {message}"
    );
    assert!(
        !target_file.exists(),
        "a dotfile was deployed by a run that could not record it"
    );
    assert_eq!(
        std::fs::read(&state_file).unwrap(),
        garbage,
        "the unparsable state file was written over"
    );

    // Control: the same package deploys once the state file is usable.
    std::fs::write(&state_file, "deployed: {}\n").unwrap();
    let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
    match get_operation_result(&events).expect("no Completed event") {
        OperationResult::Success(OperationSuccess::DotfilesApplied { deployed_count, .. }) => {
            assert_eq!(*deployed_count, 1);
        }
        other => panic!("control: expected the package to deploy, got {other:?}"),
    }
    assert!(
        target_file.exists(),
        "control: the dotfile was not deployed"
    );
}

// A dry run writes nothing, so it previews against an empty state and warns
// rather than refusing; the file is left as it was.
#[tokio::test]
async fn a_dry_run_over_an_unparsable_state_file_warns_and_writes_nothing() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    let state_file = dirs.state_dir.join("deploy-state.yml");
    let garbage = b"{{{{not valid yaml!!! garbage $$$";
    std::fs::write(&state_file, garbage).unwrap();

    let events = collect_events(
        dirs.service()
            .apply_all(ApplyOptions {
                dry_run: true,
                ..ApplyOptions::default()
            })
            .await,
    )
    .await;

    assert!(
        matches!(
            get_operation_result(&events),
            Some(OperationResult::Success(_))
        ),
        "a dry run must not refuse: {events:?}"
    );
    let warnings = warning_messages(&events);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("Cannot parse deploy state")
                && w.contains("continuing as though nothing had been deployed")),
        "the dry run must say what it ignored: {warnings:?}"
    );
    assert!(!target_file.exists(), "a dry run wrote a dotfile");
    assert_eq!(
        std::fs::read(&state_file).unwrap(),
        garbage,
        "a dry run wrote the state file"
    );
}

#[tokio::test]
async fn test_check_drift_with_no_prior_deploys() {
    let dirs = TestDirs::new();

    let source_dir = dirs.package_dir.join("myapp");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();

    let target_file = dirs.target_dir.join("config.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "myapp",
        &[("myapp/config.toml", target_file.to_str().unwrap())],
    );

    // Create target manually (not via selfie) so there's no deploy state
    std::fs::write(&target_file, "key = \"value\"").unwrap();

    let service = dirs.service();
    let stream = service.check_drift().await;
    let events = collect_events(stream).await;

    let has_drift = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileDriftDetected { .. }));
    assert!(
        has_drift,
        "Should detect drift when target exists but wasn't tracked"
    );

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfileDriftChecked { drift_count, .. }) => {
            assert_eq!(*drift_count, 1);
        }
        other => panic!("Expected DotfileDriftChecked success, got: {other:?}"),
    }
}

// ─── Dual-repository tests (packages/ + dotfiles/) ─────────────────────────

#[tokio::test]
async fn test_apply_deploys_from_both_packages_and_dotfiles_dirs() {
    let dirs = TestDirs::new();

    // Package dotfile: YAML + source in packages/
    let pkg_source_dir = dirs.package_dir.join("starship");
    std::fs::create_dir_all(&pkg_source_dir).unwrap();
    std::fs::write(pkg_source_dir.join("starship.toml"), "format = \"bold\"").unwrap();

    let pkg_target = dirs.target_dir.join("starship.toml");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "starship",
        &[("starship/starship.toml", pkg_target.to_str().unwrap())],
    );

    // Standalone dotfile: YAML + source in dotfiles/
    let dot_source_dir = dirs.dotfiles_dir.join("dprint");
    std::fs::create_dir_all(&dot_source_dir).unwrap();
    std::fs::write(dot_source_dir.join("dprint.jsonc"), "{\"lineWidth\": 80}").unwrap();

    let dot_target = dirs.target_dir.join("dprint.jsonc");
    create_package_with_dotfiles(
        &dirs.dotfiles_dir,
        "dprint",
        &[("dprint/dprint.jsonc", dot_target.to_str().unwrap())],
    );

    // Use the dual-repo service
    let service = dirs.service_with_dotfiles();
    let stream = service.apply_all(ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied { deployed_count, .. }) => {
            assert_eq!(*deployed_count, 2, "Should deploy from both repos");
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }

    assert!(pkg_target.exists(), "Package dotfile should be deployed");
    assert!(dot_target.exists(), "Standalone dotfile should be deployed");
    assert_eq!(
        std::fs::read_to_string(&pkg_target).unwrap(),
        "format = \"bold\""
    );
    assert_eq!(
        std::fs::read_to_string(&dot_target).unwrap(),
        "{\"lineWidth\": 80}"
    );
}

#[tokio::test]
async fn test_apply_specific_name_finds_standalone_dotfile() {
    let dirs = TestDirs::new();

    // Only a standalone dotfile in dotfiles/, nothing in packages/
    let dot_source_dir = dirs.dotfiles_dir.join("dprint");
    std::fs::create_dir_all(&dot_source_dir).unwrap();
    std::fs::write(dot_source_dir.join("dprint.jsonc"), "{\"lineWidth\": 80}").unwrap();

    let dot_target = dirs.target_dir.join("dprint.jsonc");
    create_package_with_dotfiles(
        &dirs.dotfiles_dir,
        "dprint",
        &[("dprint/dprint.jsonc", dot_target.to_str().unwrap())],
    );

    let service = dirs.service_with_dotfiles();
    let stream = service.apply("dprint", ApplyOptions::default()).await;
    let events = collect_events(stream).await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfilesApplied { deployed_count, .. }) => {
            assert_eq!(*deployed_count, 1);
        }
        other => panic!("Expected DotfilesApplied success, got: {other:?}"),
    }

    assert!(dot_target.exists(), "Standalone dotfile should be deployed");
}

// A package spec must declare an environment, and a standalone dotfile spec must
// not have to. `selfie dotfiles track` writes the second kind with no
// environments at all, so a rule that asked the same of both would refuse every
// dotfile anyone has tracked.
//
// Every other standalone fixture in this file goes through
// `create_package_with_dotfiles`, which writes an `environments:` block. So this
// is the only test that fails when apply stops distinguishing the two, and the
// pair below is what makes the distinction rather than the absence itself
// observable: the same bytes, refused from the other directory.
mod a_spec_declaring_no_environment {
    use super::*;

    // What `dotfiles track` writes: a source, a target, and nothing else.
    fn write_spec(dir: &std::path::Path, target: &std::path::Path) {
        std::fs::create_dir_all(dir.join("gemrc")).unwrap();
        std::fs::write(dir.join("gemrc/.gemrc").as_path(), "GEM").unwrap();
        write_package_yaml(
            dir,
            "gemrc",
            &format!(
                "name: gemrc\ndotfiles:\n  - source: \"gemrc/.gemrc\"\n    target: \"{}\"\n",
                target.display()
            ),
        );
    }

    #[tokio::test]
    async fn deploys_from_the_dotfiles_directory() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join(".gemrc");
        write_spec(&dirs.dotfiles_dir, &target);

        let events = collect_events(
            dirs.service_with_dotfiles()
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(
            refused_count(&events),
            0,
            "a tracked dotfile has no environments by design: {:?}",
            warning_messages(&events)
        );
        assert_eq!(
            std::fs::read_to_string(&target).ok().as_deref(),
            Some("GEM"),
            "the tracked dotfile must deploy: {:?}",
            warning_messages(&events)
        );
    }

    #[tokio::test]
    async fn is_refused_from_the_package_directory() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join(".gemrc");
        write_spec(&dirs.package_dir, &target);

        let events = collect_events(
            dirs.service_with_dotfiles()
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert!(
            !target.exists(),
            "a package spec that cannot be installed anywhere must deploy nothing"
        );
        assert!(
            warning_messages(&events)
                .iter()
                .any(|w| w.contains("refused package 'gemrc'")
                    && w.contains("environments' section")),
            "the refusal must name the package and what to add: {:?}",
            warning_messages(&events)
        );
    }
}

#[tokio::test]
async fn test_check_drift_covers_standalone_dotfiles() {
    let dirs = TestDirs::new();

    // Standalone dotfile in dotfiles/
    let dot_source_dir = dirs.dotfiles_dir.join("dprint");
    std::fs::create_dir_all(&dot_source_dir).unwrap();
    std::fs::write(dot_source_dir.join("dprint.jsonc"), "{\"lineWidth\": 80}").unwrap();

    let dot_target = dirs.target_dir.join("dprint.jsonc");
    create_package_with_dotfiles(
        &dirs.dotfiles_dir,
        "dprint",
        &[("dprint/dprint.jsonc", dot_target.to_str().unwrap())],
    );

    let service = dirs.service_with_dotfiles();

    // Deploy first
    let stream = service.apply_all(ApplyOptions::default()).await;
    let _ = collect_events(stream).await;

    // Modify the target externally
    std::fs::write(&dot_target, "{\"lineWidth\": 120}").unwrap();

    // Drift check should detect the standalone dotfile change
    let stream = service.check_drift().await;
    let events = collect_events(stream).await;

    let has_drift = events
        .iter()
        .any(|e| matches!(e, PackageEvent::DotfileDriftDetected { .. }));
    assert!(
        has_drift,
        "Should detect drift in standalone dotfile after target modification"
    );

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfileDriftChecked { drift_count, .. }) => {
            assert_eq!(*drift_count, 1);
        }
        other => panic!("Expected DotfileDriftChecked success, got: {other:?}"),
    }
}

// ───────────────────────────────── Track tests ─────────────────────────────────

#[tokio::test]
async fn test_track_standalone_creates_spec_and_copies_file() {
    let dirs = TestDirs::new();

    // Create a "target" file to track (simulating ~/.config/starship.toml)
    let target_file = dirs.target_dir.join("starship.toml");
    std::fs::write(&target_file, "format = \"$all\"").unwrap();

    let service = dirs.service_with_dotfiles();
    let events = track_events(&service, "starship", target_file.to_str().unwrap()).await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfileTracked { name, .. }) => {
            assert_eq!(name, "starship");
        }
        other => panic!("Expected DotfileTracked success, got: {other:?}"),
    }

    // Source file should be copied into dotfiles_dir/starship/starship.toml
    let copied = dirs.dotfiles_dir.join("starship").join("starship.toml");
    assert!(
        copied.exists(),
        "Source file should be copied to dotfiles dir"
    );
    assert_eq!(
        std::fs::read_to_string(&copied).unwrap(),
        "format = \"$all\""
    );

    // YAML spec should be created at dotfiles_dir/starship.yml
    let spec = dirs.dotfiles_dir.join("starship.yml");
    assert!(spec.exists(), "YAML spec should be created");
    let spec_content = std::fs::read_to_string(&spec).unwrap();
    assert!(
        spec_content.contains("starship/starship.toml"),
        "Spec should reference the source file with subdirectory"
    );
}

// A `.gitignore` copied as itself would be read by git as ignore rules for the
// repository it sits in, hiding the sources it names. So the copy is stored as
// `gitignore`, and the spec's source names that, while its target keeps the
// real name.
#[tokio::test]
async fn a_tracked_gitignore_is_copied_under_a_name_git_does_not_read() {
    let dirs = TestDirs::new();
    let target_file = dirs.target_dir.join(".gitignore");
    std::fs::write(&target_file, "*.log\n").unwrap();

    let service = dirs.service_with_dotfiles();
    let events = track_events(&service, "fish", target_file.to_str().unwrap()).await;
    assert!(
        matches!(
            get_operation_result(&events),
            Some(OperationResult::Success(
                OperationSuccess::DotfileTracked { .. }
            ))
        ),
        "got: {events:?}"
    );

    let copy_dir = dirs.dotfiles_dir.join("fish");
    assert_eq!(
        std::fs::read_to_string(copy_dir.join("gitignore")).unwrap(),
        "*.log\n"
    );
    assert!(!copy_dir.join(".gitignore").exists());

    let spec = std::fs::read_to_string(dirs.dotfiles_dir.join("fish.yml")).unwrap();
    assert!(spec.contains("source: fish/gitignore"), "spec: {spec}");
    assert!(
        spec.contains(".gitignore"),
        "the target keeps its name: {spec}"
    );
}

// A renamed copy can land on another entry's source: `.ignore` is stored as
// `ignore`, which git's own `ignore` file already took. The refusal says the dot
// was dropped instead of telling the user to remove the other entry's file.
#[tokio::test]
async fn a_renamed_copy_that_collides_says_why_its_name_differs() {
    let dirs = TestDirs::new();
    std::fs::create_dir_all(dirs.dotfiles_dir.join("git")).unwrap();
    std::fs::write(dirs.dotfiles_dir.join("git").join("ignore"), "*.swp\n").unwrap();
    let target_file = dirs.target_dir.join(".ignore");
    std::fs::write(&target_file, "target/\n").unwrap();

    let service = dirs.service_with_dotfiles();
    let events = track_events(&service, "git", target_file.to_str().unwrap()).await;
    let failure = match get_operation_result(&events) {
        Some(OperationResult::Failure(failure)) => failure.to_string(),
        other => panic!("expected a refusal, got: {other:?}"),
    };
    assert!(
        failure.contains("without its leading dot"),
        "got: {failure}"
    );
    assert!(!failure.contains("Remove it first"), "got: {failure}");
    assert_eq!(
        std::fs::read_to_string(dirs.dotfiles_dir.join("git").join("ignore")).unwrap(),
        "*.swp\n",
        "the other entry's source is untouched"
    );
}

#[tokio::test]
async fn test_track_standalone_fails_when_target_missing() {
    let dirs = TestDirs::new();
    let service = dirs.service_with_dotfiles();

    let events = track_events(&service, "missing", "/nonexistent/file.toml").await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    assert!(
        matches!(result, OperationResult::Failure(_)),
        "Should fail when target file doesn't exist"
    );
}

// Tracking copies the file into the dotfiles directory, and the writer creates
// missing parent directories. A directory removed after the service was built
// has to stop the track, or a mistyped path quietly becomes a new directory
// holding one spec.
#[tokio::test]
async fn track_standalone_refuses_a_missing_dotfiles_directory_and_does_not_create_it() {
    let dirs = TestDirs::new();
    let target_file = dirs.target_dir.join("starship.toml");
    std::fs::write(&target_file, "format = \"$all\"").unwrap();
    let service = dirs.service_with_dotfiles();
    std::fs::remove_dir_all(&dirs.dotfiles_dir).unwrap();

    let events = track_events(&service, "starship", target_file.to_str().unwrap()).await;

    let message = failure_message(&events);
    assert!(
        message.contains("Cannot track a standalone dotfile"),
        "got: {message}"
    );
    assert!(
        message.contains(&dirs.dotfiles_dir.display().to_string()),
        "the refusal must name the dotfiles directory, got: {message}"
    );
    assert!(
        !dirs.dotfiles_dir.exists(),
        "the missing dotfiles directory must not be created"
    );
}

// Why `service` refuses to track `target` as a standalone dotfile named `name`
// before the run starts.
async fn name_refusal(
    service: impl DotfileService,
    name: &str,
    target: &Path,
) -> NamespaceValidationError {
    match service
        .track_standalone(name, target.to_str().unwrap())
        .await
    {
        Err(refusal) => refusal,
        Ok(stream) => panic!(
            "'{name}' must be refused, got: {:?}",
            collect_events(stream).await
        ),
    }
}

// A symlink loop is a path nothing is known about, so whether the name is free is
// unknown too. "could not be listed" would claim a directory is there hiding
// entries, which nothing established, so the whole sentence is asserted.
#[tokio::test]
async fn track_standalone_reports_a_symlink_loop_dotfiles_directory_as_unknown() {
    let dirs = TestDirs::new();
    let target_file = dirs.target_dir.join("starship.toml");
    std::fs::write(&target_file, "format = \"$all\"").unwrap();
    std::fs::remove_dir_all(&dirs.dotfiles_dir).unwrap();
    std::os::unix::fs::symlink(&dirs.dotfiles_dir, &dirs.dotfiles_dir).unwrap();

    let refusal = name_refusal(dirs.service_with_dotfiles(), "starship", &target_file).await;

    assert!(
        matches!(
            refusal,
            NamespaceValidationError::DotfilesDirectoryUnreadable(_)
        ),
        "{refusal:?}"
    );
    let message = refusal.to_string();
    assert!(
        message.starts_with("cannot tell whether the name is already taken: ")
            && message.contains("could not be checked"),
        "got: {message}"
    );
    assert!(!message.contains("could not be listed"), "got: {message}");
    assert!(
        std::fs::symlink_metadata(&dirs.dotfiles_dir)
            .unwrap()
            .file_type()
            .is_symlink(),
        "nothing may be written in the directory's place"
    );
}

// A package's name is taken whatever its file's extension, and whether or not it
// parses. The refusal comes from the service, so no adapter can leave it out, and
// nothing is copied.
#[tokio::test]
async fn track_standalone_refuses_a_name_a_package_claims() {
    for body in ["name: bat\n", "name: [unterminated\n"] {
        let dirs = TestDirs::new();
        let package = dirs.package_dir.join("bat.yaml");
        std::fs::write(&package, body).unwrap();
        let target = dirs.target_dir.join("config");
        std::fs::write(&target, "--theme=ansi").unwrap();

        let refusal = name_refusal(dirs.service_with_dotfiles(), "bat", &target).await;

        let NamespaceValidationError::Conflict(conflict) = refusal else {
            panic!("a taken name is a conflict, got {refusal:?}");
        };
        assert_eq!(conflict.found_in, NameLocation::Packages);
        assert_eq!(conflict.paths(), [package]);
        assert_eq!(
            std::fs::read_dir(&dirs.dotfiles_dir).unwrap().count(),
            0,
            "nothing may be written"
        );
    }
}

#[tokio::test]
async fn test_track_for_package_adds_dotfile_to_existing_package() {
    let dirs = TestDirs::new();

    // Create an existing package without dotfiles
    let yaml = r#"name: alacritty
environments:
  test:
    install: "echo installed"
"#;
    std::fs::write(dirs.package_dir.join("alacritty.yml"), yaml).unwrap();

    // Create a "target" file to track
    let target_file = dirs.target_dir.join("alacritty.toml");
    std::fs::write(&target_file, "[font]\nsize = 12").unwrap();

    let service = dirs.service();
    let stream = service
        .track_for_package("alacritty", target_file.to_str().unwrap())
        .await;
    let events = collect_events(stream).await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfileTracked { name, .. }) => {
            assert_eq!(name, "alacritty");
        }
        other => panic!("Expected DotfileTracked success, got: {other:?}"),
    }

    // Source file should be copied into a subdirectory named after the package
    let copied = dirs.package_dir.join("alacritty").join("alacritty.toml");
    assert!(
        copied.exists(),
        "Source file should be copied into package subdirectory"
    );
    assert_eq!(
        std::fs::read_to_string(&copied).unwrap(),
        "[font]\nsize = 12"
    );

    // Package YAML should now contain a dotfiles section with relative source path
    let updated_yaml = std::fs::read_to_string(dirs.package_dir.join("alacritty.yml")).unwrap();
    assert!(
        updated_yaml.contains("dotfiles"),
        "Updated YAML should contain dotfiles section"
    );
    assert!(
        updated_yaml.contains("alacritty/alacritty.toml"),
        "Updated YAML should reference the tracked file with subdirectory"
    );
}

// selfie-ir68.15. Two guards, one per loop, and a test each: with one entry per
// package the outer guard catches the cancel before the inner one is reached, so no
// single fixture pins both.
//
// Canceled on the read the first entry performs, so the cancellation lands inside
// the run. Canceling from the consumer cannot: the event stream buffers, so the run
// has already finished by the time the first event is read, and drift reaches no
// command runner for the `cancellation` module's trigger to work through.
#[tokio::test]
async fn a_canceled_drift_check_stops_between_entries_of_one_package() {
    let dirs = TestDirs::new();

    // Two entries in ONE package, so only the guard inside the entry loop can stop
    // the run between them.
    let source_dir = dirs.package_dir.join("both");
    std::fs::create_dir_all(&source_dir).unwrap();
    for name in ["first", "second"] {
        std::fs::write(source_dir.join(format!("{name}.toml")), "from-repo").unwrap();
        std::fs::write(dirs.target_dir.join(format!("{name}.toml")), "drifted").unwrap();
    }
    create_package_with_dotfiles(
        &dirs.package_dir,
        "both",
        &[
            (
                "both/first.toml",
                dirs.target_dir.join("first.toml").to_str().unwrap(),
            ),
            (
                "both/second.toml",
                dirs.target_dir.join("second.toml").to_str().unwrap(),
            ),
        ],
    );

    let token = CancellationToken::new();
    let service = dirs.service_canceling_on_read(&source_dir.join("first.toml"), token.clone());

    let events = collect_events(service.check_drift().await).await;

    assert_canceled_without_counts(&events, "Drift");
    let examined = events
        .iter()
        .filter(|e| matches!(e, PackageEvent::DotfileDriftDetected { .. }))
        .count();
    assert_eq!(
        examined, 1,
        "the run continued to the package's second entry: {events:?}"
    );
}

// The third case, and the one neither loop guard can reach: with no packages at all
// a `for` body's first statement never runs. Such a run used to report
// DotfileDriftChecked with zero counts and exit 0 — a clean bill of health for a check
// that examined nothing.
#[tokio::test]
async fn a_canceled_drift_check_over_no_packages_reports_the_cancellation() {
    let dirs = TestDirs::new();

    // Deliberately no packages, and the token is canceled before the run so the
    // cancel cannot depend on anything the run does.
    let token = CancellationToken::new();
    token.cancel();
    let service = dirs.service_with_runner_and_token(FakeCommandRunner::new(), token);

    let events = collect_events(service.check_drift().await).await;

    assert_canceled_without_counts(&events, "Drift");
}

// The other guard. A package with no entries for this environment never enters the
// inner loop, so only the guard at the top of the package loop can stop a run
// walking a directory of them.
#[tokio::test]
async fn a_canceled_drift_check_stops_between_packages() {
    let dirs = TestDirs::new();

    // One package with an entry, to trigger the cancel, then two with none.
    let source_dir = dirs.package_dir.join("first");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("config.toml"), "from-repo").unwrap();
    std::fs::write(dirs.target_dir.join("first.toml"), "drifted").unwrap();
    create_package_with_dotfiles(
        &dirs.package_dir,
        "first",
        &[(
            "first/config.toml",
            dirs.target_dir.join("first.toml").to_str().unwrap(),
        )],
    );
    for name in ["second", "third"] {
        std::fs::write(
            dirs.package_dir.join(format!("{name}.yml")),
            format!("name: {name}\nenvironments:\n  test:\n    install: \"echo i\"\n"),
        )
        .unwrap();
    }

    let token = CancellationToken::new();
    let service = dirs.service_canceling_on_read(&source_dir.join("config.toml"), token.clone());

    let events = collect_events(service.check_drift().await).await;

    // With no guard on the package loop the entry-less packages are walked and the
    // run completes, reporting counts for a run the user interrupted.
    assert_canceled_without_counts(&events, "Drift");
}

// Reported as a cancellation, not as a failure carrying prose: that is the event the
// CLI turns into exit 130, which is what Ctrl+C is supposed to produce. A completion
// carrying counts must not arrive alongside it.
// `operation` is the word the cancellation's reason must carry, naming the
// operation the user ran.
#[track_caller]
fn assert_canceled_without_counts(events: &[PackageEvent], operation: &str) {
    let canceled = events
        .iter()
        .find_map(|e| match e {
            PackageEvent::Canceled { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no cancellation was reported: {events:?}"));
    assert!(
        canceled.contains(operation),
        "the cancellation must name the operation the user ran: {canceled}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PackageEvent::Completed { .. })),
        "a canceled run must not also report counts: {events:?}"
    );
}

// selfie-ir68.16. Package lookup folds case, so `BAT` resolves `packages/bat.yml`,
// and the copy has to land beside that spec rather than under the spelling the
// caller happened to type.
//
// Asserted on the recorded `source:` rather than on a directory listing, because
// `packages/BAT/` and `packages/bat/` are the same directory on a case-insensitive
// volume: the listing would look right there while the spec still recorded a
// spelling that disagrees with every other entry in it.
#[tokio::test]
async fn a_package_track_spelled_in_another_case_copies_beside_the_spec() {
    let dirs = TestDirs::new();

    let yaml = r#"name: bat
environments:
  test:
    install: "echo installed"
"#;
    std::fs::write(dirs.package_dir.join("bat.yml"), yaml).unwrap();

    let target_file = dirs.target_dir.join("batrc");
    std::fs::write(&target_file, "--theme=ansi").unwrap();

    let service = dirs.service();
    let events = collect_events(
        service
            .track_for_package("BAT", target_file.to_str().unwrap())
            .await,
    )
    .await;

    match get_operation_result(&events).expect("Should have a Completed event") {
        OperationResult::Success(OperationSuccess::DotfileTracked { .. }) => {}
        other => panic!("expected the track to succeed, got: {other:?}"),
    }

    let spec = std::fs::read_to_string(dirs.package_dir.join("bat.yml")).unwrap();
    assert!(
        spec.contains("source: bat/batrc"),
        "the entry must record the spec's own name, got:\n{spec}"
    );
    assert!(
        !spec.contains("BAT/"),
        "the entry records the caller's spelling:\n{spec}"
    );
}

// selfie-ir68.16 and selfie-ir68.25. `spec_name_from_file_name` splits on the last
// dot, so `...yml` claims the name `..` and `..yml` claims `.`. A copy directory
// composed from either lands outside the package directory or on it. The loader
// refuses both stems by the spec-name rule, before anything is copied;
// `unusable_copy_directory` stays behind it as a second guard and has unit tests
// of its own.
//
// The wording is asserted, not just the absence of the file, so a spec that failed
// to load for some unrelated reason cannot pass for the rule.
async fn assert_track_refuses_spec_stem(stem: &str) {
    let dirs = TestDirs::new();

    let yaml = r#"name: dots
environments:
  test:
    install: "echo installed"
"#;
    std::fs::write(dirs.package_dir.join(format!("{stem}.yml")), yaml).unwrap();

    let target_file = dirs.target_dir.join("gemrc");
    std::fs::write(&target_file, "gem: --no-document").unwrap();

    let service = dirs.service();
    let events = collect_events(
        service
            .track_for_package(stem, target_file.to_str().unwrap())
            .await,
    )
    .await;

    match get_operation_result(&events).expect("Should have a Completed event") {
        OperationResult::Failure(failure) => {
            let message = failure.to_string();
            assert!(
                message.contains(&format!("its name '{stem}' is not a valid spec name")),
                "the refusal must name the stem and the rule: {message}"
            );
            // The file was never opened, so the frame must not say it was unreadable.
            assert!(message.starts_with("Cannot use package"), "got: {message}");
        }
        other => panic!("expected the track to be refused, got: {other:?}"),
    }

    // Neither where `packages/..` resolves to nor the package directory itself.
    let escaped = dirs.package_dir.parent().unwrap().join("gemrc");
    assert!(
        !escaped.exists(),
        "a copy was written at {}",
        escaped.display()
    );
    assert!(
        !dirs.package_dir.join("gemrc").exists(),
        "a copy was written straight into the package directory"
    );
}

#[tokio::test]
async fn a_package_track_refuses_a_spec_whose_name_climbs_out() {
    assert_track_refuses_spec_stem("..").await;
}

#[tokio::test]
async fn a_package_track_refuses_a_spec_whose_name_is_the_package_directory() {
    assert_track_refuses_spec_stem(".").await;
}

// The control for the refusals above: dots inside a name are legal, so
// `python3.11.yml` is an ordinary package that loads and can be tracked into.
#[tokio::test]
async fn a_package_track_still_works_for_a_dotted_spec_stem() {
    let dirs = TestDirs::new();

    let yaml = r#"name: python
environments:
  test:
    install: "echo installed"
"#;
    std::fs::write(dirs.package_dir.join("python3.11.yml"), yaml).unwrap();

    let target_file = dirs.target_dir.join("pythonrc");
    std::fs::write(&target_file, "import sys").unwrap();

    let service = dirs.service();
    let events = collect_events(
        service
            .track_for_package("python3.11", target_file.to_str().unwrap())
            .await,
    )
    .await;

    match get_operation_result(&events).expect("Should have a Completed event") {
        OperationResult::Success(OperationSuccess::DotfileTracked { .. }) => {}
        other => panic!("a dotted spec stem must still track, got: {other:?}"),
    }
    assert!(
        dirs.package_dir
            .join("python3.11")
            .join("pythonrc")
            .exists(),
        "the copy must land in the package's own directory"
    );
}

// An entry under the current environment's `dotfiles` tracks its target as
// surely as a shared one. A scan of the shared list alone would append a second,
// shared entry for the same file, and the environment would then hold two entries
// for one target. The target is named absolutely while the entry spells it with
// `~`, so the scan has to compare expanded paths.
#[tokio::test]
async fn a_package_track_finds_an_environment_scoped_entry_for_the_target() {
    let dirs = TestDirs::new();
    let home = dirs.target_dir.clone();

    let yaml = r#"name: gem
environments:
  test:
    install: "echo installed"
    dotfiles:
      - source: gem/gemrc
        target: ~/.gemrc
"#;
    let spec_path = dirs.package_dir.join("gem.yml");
    std::fs::write(&spec_path, yaml).unwrap();

    let target_file = home.join(".gemrc");
    std::fs::write(&target_file, "gem: --no-document").unwrap();

    let events = collect_events(
        dirs.service_with_home(&home)
            .track_for_package("gem", target_file.to_str().unwrap())
            .await,
    )
    .await;

    match get_operation_result(&events).expect("Should have a Completed event") {
        OperationResult::Success(OperationSuccess::DotfileTracked {
            was_already_tracked,
            target_path,
            ..
        }) => {
            assert!(was_already_tracked, "the scoped entry was not found");
            assert_eq!(target_path, "~/.gemrc", "must name the entry's own target");
        }
        other => panic!("expected an already-tracked answer, got: {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(&spec_path).unwrap(),
        yaml,
        "the spec must not gain a second entry"
    );
    assert!(
        !dirs.package_dir.join("gem").join(".gemrc").exists(),
        "nothing may be copied for an already-tracked target"
    );
}

// An entry scoped to another environment deploys nothing here, so it does not
// make the file tracked. The track adds a shared entry, which that environment's
// entry overrides there.
#[tokio::test]
async fn a_package_track_ignores_an_entry_scoped_to_another_environment() {
    let dirs = TestDirs::new();
    let home = dirs.target_dir.clone();

    let yaml = r#"name: gem
environments:
  test:
    install: "echo installed"
  work:
    install: "echo installed"
    dotfiles:
      - source: gem/work-gemrc
        target: ~/.gemrc
"#;
    let spec_path = dirs.package_dir.join("gem.yml");
    std::fs::write(&spec_path, yaml).unwrap();

    let target_file = home.join(".gemrc");
    std::fs::write(&target_file, "gem: --no-document").unwrap();

    let events = collect_events(
        dirs.service_with_home(&home)
            .track_for_package("gem", target_file.to_str().unwrap())
            .await,
    )
    .await;

    match get_operation_result(&events).expect("Should have a Completed event") {
        OperationResult::Success(OperationSuccess::DotfileTracked {
            was_already_tracked,
            ..
        }) => assert!(!was_already_tracked, "another environment's entry counted"),
        other => panic!("expected the track to succeed, got: {other:?}"),
    }
    let spec = std::fs::read_to_string(&spec_path).unwrap();
    let package: selfie::package::Package = selfie::yaml::parse(&spec).unwrap();
    assert_eq!(
        package
            .dotfiles()
            .iter()
            .map(|e| (e.source(), e.target()))
            .collect::<Vec<_>>(),
        vec![(Some("gem/.gemrc"), "~/.gemrc")],
        "one shared entry must be added:\n{spec}"
    );
    assert!(dirs.package_dir.join("gem").join(".gemrc").exists());
}

#[tokio::test]
async fn test_track_for_package_fails_when_package_not_found() {
    let dirs = TestDirs::new();

    let target_file = dirs.target_dir.join("some.conf");
    std::fs::write(&target_file, "content").unwrap();

    let service = dirs.service();
    let stream = service
        .track_for_package("nonexistent", target_file.to_str().unwrap())
        .await;
    let events = collect_events(stream).await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    // Typed, not stringified. Every other single-package path carries the load
    // error through with its type intact, so an adapter rendering the parts in its
    // own channels -- a source snippet, a structured location -- reaches this
    // command too instead of silently skipping it.
    assert!(
        matches!(
            result,
            OperationResult::Failure(OperationFailure::Package(_))
        ),
        "the load failure must keep its type, got: {result:?}"
    );
    let message = failure_message(&events);
    assert!(
        message.contains("nonexistent"),
        "the failure must still name the package, got: {message}"
    );
}

// Tracking a file under the home directory records it as `~/…`.
//
// The home directory is injected rather than read, so the test says nothing
// about the machine it runs on: `/Users` vs `/home` and the real `$HOME` are
// both out of the picture.
#[tokio::test]
async fn a_tracked_target_under_home_is_recorded_relative_to_it() {
    use selfie::package::port::PackageRepository;

    let dirs = TestDirs::new();
    let home = dirs.target_dir.clone();
    let target_file = home.join(".config").join("ghostty").join("config");
    std::fs::create_dir_all(target_file.parent().unwrap()).unwrap();
    std::fs::write(&target_file, "font-size = 13").unwrap();

    let events = track_events(
        &dirs.service_with_home(&home),
        "ghostty",
        target_file.to_str().unwrap(),
    )
    .await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfileTracked { target_path, .. }) => {
            assert_eq!(
                target_path, "~/.config/ghostty/config",
                "the reported target must be the one that was recorded"
            );
        }
        other => panic!("Expected DotfileTracked success, got: {other:?}"),
    }

    let spec = std::fs::read_to_string(dirs.dotfiles_dir.join("ghostty.yml")).unwrap();
    assert!(
        spec.contains("~/.config/ghostty/config"),
        "spec should record a home-relative target, got:\n{spec}"
    );
    assert!(
        !spec.contains(home.to_str().unwrap()),
        "spec should not name this machine's home directory, got:\n{spec}"
    );

    // The recorded form has to survive the reader, or track writes a spec that
    // apply cannot use. `~` alone is YAML's null.
    let reread = YamlPackageRepository::new(
        RealFileSystem,
        dirs.dotfiles_dir.clone(),
        SpecOrigin::DotfilesDirectory,
    )
    .get_package("ghostty")
    .expect("the tracked spec should load again");
    assert_eq!(
        reread.package().dotfiles()[0].target(),
        "~/.config/ghostty/config"
    );
}

// `track_for_package` writes the entry through a different function than
// `track_standalone`, so it needs its own proof rather than an argument that
// the two are alike.
#[tokio::test]
async fn a_target_tracked_into_a_package_is_recorded_relative_to_home() {
    let dirs = TestDirs::new();
    let home = dirs.target_dir.clone();
    let target_file = home.join(".config").join("bat").join("config");
    std::fs::create_dir_all(target_file.parent().unwrap()).unwrap();
    std::fs::write(&target_file, "--theme=ansi").unwrap();
    create_package_with_dotfiles(&dirs.package_dir, "bat", &[]);

    let events = collect_events(
        dirs.service_with_home(&home)
            .track_for_package("bat", target_file.to_str().unwrap())
            .await,
    )
    .await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    assert!(
        matches!(result, OperationResult::Success(_)),
        "tracking should succeed, got: {result:?}"
    );

    let spec = std::fs::read_to_string(dirs.package_dir.join("bat.yml")).unwrap();
    assert!(
        spec.contains("~/.config/bat/config"),
        "spec should record a home-relative target, got:\n{spec}"
    );
    assert!(
        !spec.contains(home.to_str().unwrap()),
        "spec should not name this machine's home directory, got:\n{spec}"
    );
}

// Re-tracking a file already in the spec reports the spec's target, not the
// path the caller happened to type. The two differ exactly here: the spec holds
// `~/…` and the caller passes an absolute path.
#[tokio::test]
async fn re_tracking_reports_the_target_the_spec_holds() {
    let dirs = TestDirs::new();
    let home = dirs.target_dir.clone();
    let target_file = home.join(".config").join("bat").join("config");
    std::fs::create_dir_all(target_file.parent().unwrap()).unwrap();
    std::fs::write(&target_file, "--theme=ansi").unwrap();
    create_package_with_dotfiles(
        &dirs.package_dir,
        "bat",
        &[("bat/config", "~/.config/bat/config")],
    );

    let events = collect_events(
        dirs.service_with_home(&home)
            .track_for_package("bat", target_file.to_str().unwrap())
            .await,
    )
    .await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfileTracked {
            target_path,
            was_already_tracked,
            ..
        }) => {
            assert!(was_already_tracked, "the entry was already in the spec");
            assert_eq!(target_path, "~/.config/bat/config");
        }
        other => panic!("Expected DotfileTracked success, got: {other:?}"),
    }
}

// A target outside the home directory keeps its absolute form. Without this the
// two tests above would pass on an implementation that tildes every path.
#[tokio::test]
async fn a_tracked_target_outside_home_keeps_its_absolute_path() {
    let dirs = TestDirs::new();
    let elsewhere = dirs.state_dir.join("nginx.conf");
    std::fs::write(&elsewhere, "worker_processes 1;").unwrap();

    let events = track_events(
        &dirs.service_with_home(&dirs.target_dir),
        "nginx",
        elsewhere.to_str().unwrap(),
    )
    .await;

    let result = get_operation_result(&events).expect("Should have a Completed event");
    match result {
        OperationResult::Success(OperationSuccess::DotfileTracked { target_path, .. }) => {
            assert_eq!(target_path, elsewhere.to_str().unwrap());
        }
        other => panic!("Expected DotfileTracked success, got: {other:?}"),
    }

    let spec = std::fs::read_to_string(dirs.dotfiles_dir.join("nginx.yml")).unwrap();
    assert!(
        spec.contains(elsewhere.to_str().unwrap()),
        "spec should keep the absolute target, got:\n{spec}"
    );
}

// ─── Secret-bearing dotfiles ────────────────────────────────────────────────
//
// Content that comes from a command, or from a template with `vars`, is resolved
// at apply time, compared in memory, and never recorded. See ADR-0003.

mod secret_bearing {
    use super::*;
    use selfie::dotfile_service::port::{ConflictDetail, ConflictResolution, ConflictResolver};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    // A value distinctive enough that finding it anywhere is unambiguous.
    pub(super) const SECRET: &str = "s3cr3t-v4lue-DO-NOT-LEAK";

    // What a pre-existing target holds before an apply that must not write over it.
    // Each control below overwrites the same seed, so the tests it controls and the
    // control itself always start from identical bytes.
    const PROVIDER_SEED: &str = "previous-credential-abc123";
    const BINDING_SEED: &str = "key: previous-credential-abc123\n";

    // Write a package whose single dotfile is a whole-file provider entry.
    pub(super) fn provider_package(package_dir: &std::path::Path, target: &str, command: &str) {
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - command: \"{command}\"\n    target: \"{target}\"\n"
        );
        std::fs::write(package_dir.join("creds.yml"), yaml).unwrap();
    }

    // Write a package whose single dotfile is a template, plus the template.
    fn template_package(
        package_dir: &std::path::Path,
        target: &str,
        template_body: &str,
        vars: &[(&str, &str)],
    ) {
        std::fs::create_dir_all(package_dir.join("creds")).unwrap();
        std::fs::write(package_dir.join("creds/credentials.tpl"), template_body).unwrap();

        let mut yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"creds/credentials.tpl\"\n    target: \"{target}\"\n    vars:\n"
        );
        for (name, command) in vars {
            yaml.push_str(&format!("      {name}: \"{command}\"\n"));
        }
        std::fs::write(package_dir.join("creds.yml"), yaml).unwrap();
    }

    // Assert that no event reproduces `secret`, in any rendering.
    //
    // Scans every event and every field rather than one variant's diff: a leak
    // added to a warning, or to a newly introduced field, has to fail this too.
    // *Which* renderings count is `test_common::secrets`' decision, not this
    // call site's — see that module for what they are and what they miss.
    #[track_caller]
    pub(super) fn assert_no_event_mentions(events: &[PackageEvent], secret: impl AsRef<[u8]>) {
        test_common::assert_secret_free(&format!("{events:?}"), secret.as_ref(), "the events");
    }

    // A resolver that accepts every conflict.
    //
    // Secret-bearing entries ignore `auto_accept`, so a test needing the
    // overwrite path has to go through a resolver — the same route a human at a
    // terminal takes.
    struct AlwaysAcceptSecret;

    impl ConflictResolver for AlwaysAcceptSecret {
        fn resolve(&self, _target: &str, _detail: ConflictDetail<'_>) -> ConflictResolution {
            ConflictResolution::Accept
        }
    }

    fn accepting() -> ApplyOptions {
        ApplyOptions {
            conflict_resolver: Some(Arc::new(AlwaysAcceptSecret)),
            ..Default::default()
        }
    }

    fn state_file(dirs: &TestDirs) -> PathBuf {
        dirs.state_dir.join("deploy-state.yml")
    }

    // A provider entry's command is something outside selfie that apply waits
    // on, and the step names the target it produces. A dry run runs nothing.
    #[tokio::test]
    async fn apply_waits_on_a_provider_command_and_a_dry_run_does_not() {
        use selfie::package::event::StepEnding;
        use selfie::package::event::StepKind;

        let waits = |events: &[PackageEvent]| -> Vec<String> {
            events
                .iter()
                .filter_map(|e| match e {
                    PackageEvent::Progress {
                        kind: StepKind::Waiting(_),
                        message,
                        ..
                    } => Some(message.clone()),
                    _ => None,
                })
                .collect()
        };
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let dry = dirs.service_with_runner(FakeCommandRunner::new());
        let events = collect_events(
            dry.apply_all(ApplyOptions {
                dry_run: true,
                ..Default::default()
            })
            .await,
        )
        .await;
        assert!(waits(&events).is_empty(), "{events:#?}");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);
        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        assert_eq!(
            waits(&events),
            vec![format!(
                "Running the commands that produce {}",
                target.display()
            )]
        );
        assert_eq!(endings(&events), vec![StepEnding::Succeeded], "{events:#?}");
    }

    // How each waiting step ended, in order.
    fn endings(events: &[PackageEvent]) -> Vec<selfie::package::event::StepEnding> {
        events
            .iter()
            .filter_map(|e| match e {
                PackageEvent::StepEnded { ending, .. } => Some(*ending),
                _ => None,
            })
            .collect()
    }

    // A template gone by the time the resolve reads it is refused, and nothing ran,
    // so its step ends as having run nothing rather than as failed.
    #[tokio::test]
    async fn a_template_refused_at_the_resolve_ends_its_step_as_not_run() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        template_package(
            &dirs.package_dir,
            target.to_str().unwrap(),
            "key: {{ api_key }}\n",
            &[("api_key", "op read x")],
        );
        let template = dirs.package_dir.join("creds/credentials.tpl");
        let fs = RecordsTargetReads::new().repository_gone_after_first_read(&template);
        let runner = FakeCommandRunner::new().succeeding("op read x", b"KEY");

        let events = collect_events(
            dirs.service_with_fs(fs, runner.clone())
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(runner.call_count(), 0, "no binding ran");
        assert_eq!(
            endings(&events),
            vec![selfie::package::event::StepEnding::NotRun]
        );
        assert_eq!(
            refusals(&events),
            vec![(Condition::Absent, Location::Template)],
            "{:?}",
            warning_messages(&events)
        );
    }

    // A cancel that lands during a resolve that refused still leaves the entry
    // refused. The refusal ran no command, so the cancel cannot have caused it.
    #[tokio::test]
    async fn a_template_refused_at_the_resolve_stays_refused_when_canceled() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        template_package(
            &dirs.package_dir,
            target.to_str().unwrap(),
            "key: {{ api_key }}\n",
            &[("api_key", "op read x")],
        );
        let template = dirs.package_dir.join("creds/credentials.tpl");
        let token = CancellationToken::new();
        let fs = RecordsTargetReads::new()
            .repository_gone_after_first_read(&template)
            .canceling_when_gone(&token);
        let runner = FakeCommandRunner::new().succeeding("op read x", b"KEY");

        let events = collect_events(
            dirs.service_with_fs_and_token(fs, runner.clone(), token.clone())
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert!(token.is_cancelled(), "the cancel must land: {events:?}");
        assert_eq!(runner.call_count(), 0, "no binding ran");
        assert_eq!(
            endings(&events),
            vec![selfie::package::event::StepEnding::NotRun]
        );
        assert_eq!(
            refusals(&events),
            vec![(Condition::Absent, Location::Template)],
            "{events:?}"
        );
    }

    // A provider command that fails ends its step as failed, before the warning
    // that reports it, so no consumer can show it as done.
    #[tokio::test]
    async fn a_failing_provider_command_ends_its_step_as_failed() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().failing("op read x", b"no session");
        let service = dirs.service_with_runner(runner);
        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            endings(&events),
            vec![selfie::package::event::StepEnding::Failed],
            "{events:#?}"
        );
        let ended = events
            .iter()
            .position(|e| matches!(e, PackageEvent::StepEnded { .. }))
            .unwrap();
        let warned = events
            .iter()
            .position(|e| matches!(e, PackageEvent::DotfileFailed { .. }))
            .unwrap();
        assert!(ended < warned, "{events:#?}");
    }

    #[tokio::test]
    async fn provider_content_is_deployed_to_an_absent_target() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. })),
        );
    }

    // ---- A provider or binding whose output could not be read (selfie-ql8m) ----
    //
    // The harm is not "resolve returns an error" — it is a truncated credential
    // reaching a file. A short read looks like a short command: the
    // `MAX_CONTENT_BYTES` cap is a maximum, so a prefix sails under it, and for a
    // var binding a prefix is still non-empty. So these assert the filesystem, and
    // each has a control proving the same fixture *does* write when the read
    // succeeds.

    #[tokio::test]
    async fn a_provider_whose_output_could_not_be_read_writes_no_target() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().stdout_read_failing("op read x");
        let service = dirs.service_with_runner(runner);

        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert!(
            !target.exists(),
            "a truncated credential was written to {}",
            target.display()
        );
    }

    #[tokio::test]
    async fn a_provider_whose_output_could_not_be_read_leaves_a_pre_existing_target_intact() {
        let dirs = TestDirs::new();
        use std::os::unix::fs::PermissionsExt as _;

        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, PROVIDER_SEED).unwrap();
        let mode_before = std::fs::metadata(&target).unwrap().permissions().mode();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().stdout_read_failing("op read x");
        let service = dirs.service_with_runner(runner);

        // The resolver accepts, so partial content that reached the write would
        // replace the seed, and the content assertion below would see it. A
        // secret-bearing entry whose target differs is reported as a conflict and
        // skipped when there is no resolver, and the target would then survive for a
        // reason that has nothing to do with the read.
        let asked = Arc::new(AtomicUsize::new(0));
        let events = collect_events(service.apply_all(counting_resolver(&asked)).await).await;

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            PROVIDER_SEED,
            "a working credential was replaced with a truncated one"
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode(),
            mode_before,
            "the target's mode changed despite nothing being deployed"
        );
        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "a failed read was compared"
        );
        assert_eq!(
            failures(&events),
            vec![EntryOperation::Resolve],
            "the failed read did not fail"
        );
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("pipe died mid-read")),
            "the refusal must name the failed read: {warnings:?}"
        );
    }

    #[tokio::test]
    async fn the_same_provider_fixture_does_write_when_the_read_succeeds() {
        // This is the control for both tests above. Without it they pass if apply
        // never reached the entry at all.
        //
        // It also controls the pre-existing-target tests,
        // `a_provider_whose_output_could_not_be_read_leaves_a_pre_existing_target_intact`
        // and `empty_provider_output_is_an_error_and_does_not_truncate_the_target`.
        // Both seed `PROVIDER_SEED` and accept through `counting_resolver`, and here
        // the resolver is asked and the write replaces the seed, so their `asked == 0`
        // and intact-target assertions can fail.
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, PROVIDER_SEED).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let asked = Arc::new(AtomicUsize::new(0));
        let options = counting_resolver(&asked);
        let _ = collect_events(service.apply_all(options).await).await;

        assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "the resolver was not asked"
        );
    }

    #[tokio::test]
    async fn a_binding_whose_output_could_not_be_read_writes_no_target() {
        // The second write path. A truncated binding is spliced into a rendered
        // file, and neither the emptiness check nor the size cap can see it.
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        template_package(
            &dirs.package_dir,
            target.to_str().unwrap(),
            "key: {{ api_key }}\n",
            &[("api_key", "op read x")],
        );

        let runner = FakeCommandRunner::new().stdout_read_failing("op read x");
        let service = dirs.service_with_runner(runner);

        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert!(
            !target.exists(),
            "a file holding a truncated credential was written to {}",
            target.display()
        );
    }

    #[tokio::test]
    async fn a_binding_whose_output_could_not_be_read_leaves_a_pre_existing_target_intact() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, BINDING_SEED).unwrap();
        template_package(
            &dirs.package_dir,
            target.to_str().unwrap(),
            "key: {{ api_key }}\n",
            &[("api_key", "op read x")],
        );

        let runner = FakeCommandRunner::new().stdout_read_failing("op read x");
        let service = dirs.service_with_runner(runner);

        // The resolver accepts, for the reason the provider case gives: with no
        // resolver the differing target would be skipped as a conflict.
        let asked = Arc::new(AtomicUsize::new(0));
        let events = collect_events(service.apply_all(counting_resolver(&asked)).await).await;

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            BINDING_SEED,
            "a working credential was replaced with a truncated one"
        );
        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "a failed read was compared"
        );
        assert_eq!(
            failures(&events),
            vec![EntryOperation::Resolve],
            "the failed read did not fail"
        );
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("pipe died mid-read")),
            "the refusal must name the failed read: {warnings:?}"
        );
    }

    #[tokio::test]
    async fn the_same_binding_fixture_does_write_when_the_read_succeeds() {
        // This is the control for the two binding tests above. Without it they pass if
        // apply never reached the entry at all.
        //
        // It also controls the pre-existing-target tests,
        // `a_binding_whose_output_could_not_be_read_leaves_a_pre_existing_target_intact`
        // and `an_empty_binding_is_an_error_and_does_not_truncate_the_target`. It seeds
        // `BINDING_SEED` and accepts through `counting_resolver` as they do, so it
        // exercises the overwrite path they guard.
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, BINDING_SEED).unwrap();
        template_package(
            &dirs.package_dir,
            target.to_str().unwrap(),
            "key: {{ api_key }}\n",
            &[("api_key", "op read x")],
        );

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let asked = Arc::new(AtomicUsize::new(0));
        let options = counting_resolver(&asked);
        let _ = collect_events(service.apply_all(options).await).await;

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            format!("key: {SECRET}\n")
        );
        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "the resolver was not asked"
        );
    }

    #[tokio::test]
    async fn provider_commands_run_in_the_package_directory() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", b"v");
        let service = dirs.service_with_runner(runner.clone());

        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            runner.calls(),
            vec![("op read x".to_string(), dirs.package_dir.clone())],
        );
    }

    #[tokio::test]
    async fn an_in_sync_target_is_skipped() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, SECRET).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        // `starts_with`, not equality: a target seeded by `std::fs::write` is
        // 0644, so this also takes the permissions-tightening branch, whose
        // reason extends the same prefix. Both are in-sync skips, which is what
        // this test is about; the two modes are covered separately below.
        let skipped = events.iter().any(|e| {
            matches!(
                e,
                PackageEvent::DotfileSkipped { reason, .. }
                    if matches!(reason, SkipReason::InSync | SkipReason::PermissionsTightened)
            )
        });
        assert!(skipped, "expected an in-sync skip, got: {events:?}");
    }

    #[tokio::test]
    async fn a_differing_target_is_a_conflict_and_is_not_overwritten() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "hand-edited").unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert!(
            events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileConflict { .. })),
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "hand-edited",
            "a conflict must leave the target alone"
        );
    }

    #[tokio::test]
    async fn a_secret_entry_records_no_deploy_state() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        // A stored checksum of a credential is a confirmation oracle: ADR-0003.
        let state = std::fs::read_to_string(state_file(&dirs)).unwrap_or_default();
        assert!(
            !state.contains("credentials"),
            "secret-bearing entries must record no deploy state, got: {state}"
        );
    }

    #[tokio::test]
    async fn a_plain_repo_file_entry_still_records_deploy_state() {
        // Proves the existing checksum path is untouched by the secret path.
        let dirs = TestDirs::new();
        let source_dir = dirs.package_dir.join("myapp");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();
        let target = dirs.target_dir.join("config.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let service = dirs.service();
        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        let state = std::fs::read_to_string(state_file(&dirs)).unwrap();
        assert!(state.contains("myapp/config.toml"), "got: {state}");
    }

    #[tokio::test]
    async fn a_secret_target_is_written_owner_only_even_over_a_world_readable_file() {
        use std::os::unix::fs::PermissionsExt as _;

        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let _ = collect_events(service.apply_all(accepting()).await).await;

        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "credential targets must be owner-only");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
    }

    #[tokio::test]
    async fn an_in_sync_target_with_lax_permissions_is_tightened() {
        use std::os::unix::fs::PermissionsExt as _;

        // The adoption path ADR-0003 names as the reason this design is safe: a
        // machine with pre-existing config whose content already matches. Being
        // told "already in sync" while the file stays world-readable would leave
        // the user believing it is managed to the standard the docs promise
        // unconditionally.
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, SECRET).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "an in-sync target must still end up owner-only"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            SECRET,
            "content must be unchanged"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                PackageEvent::DotfileSkipped { reason, .. } if *reason == SkipReason::PermissionsTightened
            )),
            "the tightening must be reported rather than done silently: {events:?}"
        );
        assert_no_event_mentions(&events, SECRET);
    }

    #[tokio::test]
    async fn an_in_sync_target_readable_only_by_its_group_is_still_tightened() {
        use std::os::unix::fs::PermissionsExt as _;

        // 0640 leaks to the group but not to others, so a check that only looks
        // at the "other" bits would pass it. On a shared machine the group is
        // exactly who you are hiding a credential from.
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, SECRET).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "group-readable is not owner-only");
    }

    #[tokio::test]
    async fn an_in_sync_target_already_owner_only_is_left_completely_alone() {
        use std::os::unix::fs::MetadataExt as _;
        use std::os::unix::fs::PermissionsExt as _;

        // The counterpart: tightening must be conditional. Rewriting a correct
        // file on every apply would churn the inode and make "already in sync" a
        // lie.
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, SECRET).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        let before = std::fs::metadata(&target).unwrap().ino();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            std::fs::metadata(&target).unwrap().ino(),
            before,
            "an already-correct target must not be rewritten"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                PackageEvent::DotfileSkipped { reason, .. }
                    if *reason == SkipReason::InSync
            )),
            "expected a plain in-sync skip, got: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_symlinked_secret_target_is_replaced_not_written_through() {
        let dirs = TestDirs::new();
        let elsewhere = dirs.target_dir.join("elsewhere");
        std::fs::write(&elsewhere, "untouched").unwrap();
        let target = dirs.target_dir.join("credentials");
        std::os::unix::fs::symlink(&elsewhere, &target).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let _ = collect_events(service.apply_all(accepting()).await).await;

        assert_eq!(
            std::fs::read_to_string(&elsewhere).unwrap(),
            "untouched",
            "the credential must not be written through the link"
        );
        assert!(
            !std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link itself must be replaced"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
    }

    // A link that appears while the provider command is running.
    //
    // The check in `classify_entry` runs before the resolve, so its answer is stale by
    // the time the target is read. The second look, immediately before the read,
    // finds the new link and the entry replaces it; the read, which refuses a link
    // itself, is the layer behind that look.
    //
    // The file system double reports no link the first time it is asked and the truth
    // afterwards, which is the only way to stage this: a real link is either there for
    // both checks or neither.
    #[tokio::test]
    async fn a_link_appearing_during_the_resolve_is_still_not_read_through() {
        const ELSEWHERE: &str = "PRIVATE-KEY-MATERIAL-9d41b7e2-not-ours";

        let dirs = TestDirs::new();
        let elsewhere = dirs.target_dir.join("id_ed25519");
        std::fs::write(&elsewhere, ELSEWHERE).unwrap();
        let target = dirs.target_dir.join("credentials");
        std::os::unix::fs::symlink(&elsewhere, &target).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let looks = Arc::new(AtomicUsize::new(0));
        let plain_checks = Arc::new(AtomicUsize::new(0));
        let fs = SymlinkAppearsAfterFirstLook {
            inner: RealFileSystem,
            looks: looks.clone(),
            plain_checks: plain_checks.clone(),
        };
        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_fs(fs, runner);

        let resolver = Arc::new(RecordingResolver::default());
        let options = ApplyOptions {
            conflict_resolver: Some(resolver.clone()),
            ..Default::default()
        };
        let events = collect_events(service.apply_all(options).await).await;

        let seen = resolver.seen.lock().unwrap().clone();
        for value in &seen {
            test_common::assert_secret_free(value, ELSEWHERE.as_bytes(), "the resolver");
        }
        assert_no_event_mentions(&events, ELSEWHERE);

        // The double has to have been exercised, or this test cannot tell a staged
        // race from an ordinary link: both end in a replacement the resolver never
        // sees. Two looks means the first answered "plain" and the second the truth,
        // which is the window itself.
        assert!(
            looks.load(Ordering::SeqCst) >= 2,
            "the target must have been asked about twice, once before the resolve and \
             once before the read"
        );
        // A witness that the first answer really was "plain": the open-only probe is
        // asked only of a plain target, so a link seen on the first pass would never
        // reach it. Without this, a double that reported the link both times would
        // still satisfy the count above.
        assert!(
            plain_checks.load(Ordering::SeqCst) >= 1,
            "the first pass must have classified the target as plain"
        );

        // The control: the run really did deploy, so the absence above is not the
        // absence of any work at all.
        assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
        assert_eq!(
            std::fs::read_to_string(&elsewhere).unwrap(),
            ELSEWHERE,
            "the destination must be left exactly as it was"
        );
    }

    // The re-ask fails closed, as the first ask does. Falling back to the answer taken
    // before the resolve would swallow a refusal this code cannot interpret, at the one
    // point where the next statement reads the target.
    #[tokio::test]
    async fn an_unknown_refusal_at_the_second_ask_refuses_the_entry() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "previous").unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let fs = SecondLookIsAnUnknownRefusal {
            inner: RealFileSystem,
            looks: Arc::new(AtomicUsize::new(0)),
        };
        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let counted = runner.clone();
        let service = dirs.service_with_fs(fs, runner);

        // The resolver accepts, so an entry that went on past the refusal would reach
        // the write, and the content assertion below would see it. The target differs,
        // so with no resolver that entry would be reported as a conflict and skipped.
        let asked = Arc::new(AtomicUsize::new(0));
        let options = counting_resolver(&asked);
        let events = collect_events(service.apply_all(options).await).await;

        assert!(
            warning_messages(&events)
                .iter()
                .any(|w| w.starts_with("Skipping '") && w.contains("character device")),
            "the entry must be refused on a refusal it cannot interpret: {:?}",
            warning_messages(&events)
        );
        // The control: nothing was written, so the refusal really stopped the deploy
        // rather than merely adding a line beside it.
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "previous",
            "a refused entry must leave the target alone"
        );
        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "the entry was compared after its refusal"
        );
        assert_eq!(refused_count(&events), 1, "the refusal was not counted");
        // The command ran, so the first look passed and the refusal came from the
        // second.
        assert_eq!(counted.call_count(), 1, "control: the first look passed");
    }

    // The security case. A link at a secret target must not be read *through*: the
    // classifier would return the destination's bytes, the conflict summary would
    // count its lines, and the resolver would receive them as `current`, so an
    // interactive reveal would print someone else's file.
    // `~/.config/app/creds -> ~/.ssh/id_ed25519` is the shape that matters.
    //
    // Asserted on what the resolver received, because no event ever carries those
    // bytes: an event scan cannot observe this leak and passes on the unfixed code.
    #[tokio::test]
    async fn a_symlinked_secret_target_is_never_read_through_to_the_resolver() {
        const ELSEWHERE: &str = "PRIVATE-KEY-MATERIAL-e3f9a1c7-not-ours";

        let dirs = TestDirs::new();
        let elsewhere = dirs.target_dir.join("id_ed25519");
        std::fs::write(&elsewhere, ELSEWHERE).unwrap();
        let target = dirs.target_dir.join("credentials");
        std::os::unix::fs::symlink(&elsewhere, &target).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let resolver = Arc::new(RecordingResolver::default());
        let options = ApplyOptions {
            conflict_resolver: Some(resolver.clone()),
            ..Default::default()
        };
        let events = collect_events(service.apply_all(options).await).await;

        // Both scans go through the shared helper, which matches the value as text
        // *and* as a byte array. A credential renders both ways and the two share no
        // characters, so a `contains` on the literal alone passes a leak of the whole
        // value.
        let seen = resolver.seen.lock().unwrap().clone();
        for value in &seen {
            test_common::assert_secret_free(value, ELSEWHERE.as_bytes(), "the resolver");
        }
        assert_no_event_mentions(&events, ELSEWHERE);

        // The positive control: without it this passes when nothing was deployed.
        // A plain `contains`, because it asserts the secret IS there.
        assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
        assert_eq!(
            std::fs::read_to_string(&elsewhere).unwrap(),
            ELSEWHERE,
            "the destination must be left exactly as it was"
        );
    }

    // The link is replaced even when the destination already holds the resolved
    // content, and even when it is already owner-only.
    //
    // Mode `0600` is the whole fixture. `settle_in_sync` skips only when the target
    // reads as owner-only, so a `0644` destination is replaced by the tightening path
    // whether or not a link is handled correctly, and the fixture could not tell the
    // two apart.
    #[tokio::test]
    async fn a_symlinked_secret_target_is_replaced_even_when_the_destination_matches() {
        use std::os::unix::fs::PermissionsExt as _;

        let dirs = TestDirs::new();
        let elsewhere = dirs.target_dir.join("already-right");
        std::fs::write(&elsewhere, SECRET).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o600)).unwrap();
        let target = dirs.target_dir.join("credentials");
        std::os::unix::fs::symlink(&elsewhere, &target).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert!(
            !std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link must be replaced whatever the destination already held"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
    }

    // A link selfie could not read still deploys, and the warning names the link
    // alone. Printing "unknown" for the destination would state a fact about
    // selfie rather than about the user's file.
    #[tokio::test]
    async fn a_replaced_link_whose_destination_is_unreadable_is_still_named() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::os::unix::fs::symlink(dirs.target_dir.join("nowhere"), &target).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("was a symlink") && w.contains("Replaced")),
            "the replacement must be reported as what happened: {warnings:?}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
    }

    // The warning follows the write, so a failed write never reports a replacement
    // that did not happen.
    //
    // The write is made to fail by taking write permission off the target's own
    // directory: `write_file_private` creates its temporary file there, so it
    // cannot even begin. A warning sent before the write would appear here.
    #[tokio::test]
    async fn a_failed_write_to_a_symlinked_target_reports_no_replacement() {
        let dirs = TestDirs::new();
        let holding = dirs.target_dir.join("locked");
        std::fs::create_dir_all(&holding).unwrap();
        let elsewhere = dirs.target_dir.join("elsewhere");
        std::fs::write(&elsewhere, "untouched").unwrap();
        let target = holding.join("credentials");
        std::os::unix::fs::symlink(&elsewhere, &target).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let Some(_restore) = made_unwritable(&holding) else {
            eprintln!(
                "SKIP a_failed_write_to_a_symlinked_target_reports_no_replacement: mode bits do \
                 not bite here"
            );
            return;
        };
        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("Failed to write")),
            "the write must be reported as failed: {warnings:?}"
        );
        assert!(
            !warnings.iter().any(|w| w.contains("Replaced")),
            "a failed write must not claim the link was replaced: {warnings:?}"
        );
        // The control: the link survived because nothing was written, which is what
        // makes the absence above meaningful rather than vacuous.
        assert!(
            std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link must still be there, since the write never happened"
        );
    }

    // Make `dir` impossible to look inside, so a stat of anything under it fails
    // with a permission error rather than a verdict.
    //
    // `None` when the mode does not bite -- running as root, or a file system that
    // ignores it -- so a caller skips rather than asserting about a check that
    // succeeded. The returned guard restores the mode on unwind, so a failing
    // assertion does not leave a directory the harness cannot clean up.
    //
    // Not `made_unwritable`: that sets `0o500`, which still allows the traversal
    // this needs to fail.
    fn made_unstattable(dir: &std::path::Path) -> Option<RestoreMode> {
        use std::os::unix::fs::PermissionsExt as _;

        let original = std::fs::metadata(dir).unwrap().permissions().mode() & 0o7777;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let restore = RestoreMode(dir.to_path_buf(), original);
        if std::fs::read_dir(dir.join("inner")).is_ok() {
            return None;
        }
        Some(restore)
    }

    // Build a package whose target is `link`, run it, and report what the runner was
    // asked to do. Zero calls is the assertion these share: nothing may run for a
    // target that provably cannot be written.
    //
    // `FakeCommandRunner::call_count` rather than a mock's `times(0)`: the harness
    // here is built around the fake and a real file system, which is what makes the
    // link on disk a real link rather than a mocked answer.
    async fn calls_for_target(dirs: &TestDirs, link: &std::path::Path) -> (usize, Vec<String>) {
        provider_package(&dirs.package_dir, link.to_str().unwrap(), "op read x");
        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let counted = runner.clone();
        let service = dirs.service_with_runner(runner);
        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        (counted.call_count(), warning_messages(&events))
    }

    // A link to a directory is replaced like any other link: the rename lands on the
    // link itself and never on the directory behind it, so the credential goes where
    // the entry asked and the directory is untouched.
    //
    // The command count is the assertion that separates this from a refusal, and it
    // matches the plain-link case rather than being asserted on its own.
    #[tokio::test]
    async fn a_secret_target_linked_to_a_directory_is_replaced() {
        let dirs = TestDirs::new();
        let destination = dirs.target_dir.join("a-directory");
        std::fs::create_dir_all(destination.join("kept")).unwrap();
        let target = dirs.target_dir.join("credentials");
        std::os::unix::fs::symlink(&destination, &target).unwrap();

        let (calls, warnings) = calls_for_target(&dirs, &target).await;

        assert_eq!(
            calls, 1,
            "a link is replaced, so its command runs: {warnings:?}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
        assert!(
            !std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link must be replaced"
        );
        assert!(
            destination.join("kept").exists(),
            "the directory behind the link must be untouched"
        );
    }

    // A directory *at* the target, with no link involved. A rename cannot replace a
    // directory with a file, so the write can never succeed and nothing may run for
    // it -- a credential fetch can raise a biometric prompt, and it would be raised
    // for a deploy that then fails.
    #[tokio::test]
    async fn a_bare_directory_at_a_secret_target_refuses_before_running_anything() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::create_dir_all(target.join("inner")).unwrap();

        let (calls, warnings) = calls_for_target(&dirs, &target).await;

        assert_eq!(calls, 0, "no command may run: {warnings:?}");
        assert!(
            warnings.iter().any(|w| w.starts_with("Skipping '")
                && w.contains("a file cannot replace a directory")
                && w.contains("No command was run")),
            "the refusal must say what is there and that nothing ran: {warnings:?}"
        );
        assert!(
            target.join("inner").exists(),
            "the directory must be left alone"
        );
    }

    // A target selfie cannot classify is not one it writes a credential over. The
    // directory holding it has no execute bit, so the stat cannot reach it and answers
    // with a permission error rather than a verdict.
    //
    // A plain target, because this is where the write really lands. A link is replaced
    // whatever is behind it, so nothing about its destination refuses it.
    #[tokio::test]
    async fn a_plain_secret_target_that_cannot_be_classified_refuses() {
        let dirs = TestDirs::new();
        let closed = dirs.target_dir.join("closed");
        std::fs::create_dir_all(closed.join("inner")).unwrap();
        let target = closed.join("inner").join("credentials");

        let Some(_restore) = made_unstattable(&closed) else {
            eprintln!(
                "SKIP a_plain_secret_target_that_cannot_be_classified_refuses: mode bits do not \
                 bite here"
            );
            return;
        };
        let (calls, warnings) = calls_for_target(&dirs, &target).await;

        assert_eq!(
            calls, 0,
            "an unclassifiable target must refuse before running: {warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.starts_with("Skipping '")
                && w.contains("could not determine what is at the target")),
            "got: {warnings:?}"
        );
    }

    // selfie-ir68.36. A target below a regular file can hold nothing, so nothing
    // runs for it, and the refusal names the file in the way rather than saying
    // selfie could not tell what is there. Drift asks the same question and must
    // name it too.
    #[tokio::test]
    async fn a_secret_target_below_a_regular_file_names_the_file_and_runs_nothing() {
        let dirs = TestDirs::new();
        let file = dirs.target_dir.join("afile");
        std::fs::write(&file, "x").unwrap();
        let target = file.join("config.toml");

        let (calls, warnings) = calls_for_target(&dirs, &target).await;

        assert_eq!(calls, 0, "no command may run: {warnings:?}");
        let names_the_file = |w: &String| {
            w.starts_with("Skipping '")
                && w.contains(&format!(
                    "is below {}, which is not a directory",
                    file.display()
                ))
                && !w.contains("could not determine")
        };
        assert!(
            warnings
                .iter()
                .any(|w| names_the_file(w) && w.contains("No command was run")),
            "got: {warnings:?}"
        );

        let drift = warning_messages(&collect_events(dirs.service().check_drift().await).await);
        assert!(drift.iter().any(names_the_file), "drift: {drift:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
    }

    // A dangling link above the target holds the path as a regular file does: the
    // stat of the target fails with `ENOENT`, as it would for an empty path, and
    // only the link above tells the two apart. Nothing can be at the target, so
    // nothing runs, and the refusal names the link.
    #[tokio::test]
    async fn a_secret_target_below_a_dangling_link_names_the_link_and_runs_nothing() {
        let dirs = TestDirs::new();
        let link = dirs.target_dir.join("gone");
        std::os::unix::fs::symlink(dirs.target_dir.join("nowhere"), &link).unwrap();
        let target = link.join("config.toml");

        let (calls, warnings) = calls_for_target(&dirs, &target).await;

        assert_eq!(calls, 0, "no command may run: {warnings:?}");
        assert!(
            warnings.iter().any(|w| w.starts_with("Skipping '")
                && w.contains(&format!(
                    "is below {}, which is not a directory",
                    link.display()
                ))
                && w.contains("No command was run")),
            "got: {warnings:?}"
        );
        assert!(
            !dirs.target_dir.join("nowhere").exists(),
            "nothing may be created behind the link"
        );

        // Drift refuses it too, since apply refuses it without running anything.
        let drift = collect_events(dirs.service().check_drift().await).await;
        assert_eq!(drift_summary(&drift).2, 1, "counted refused: {drift:?}");
        assert!(
            warning_messages(&drift).iter().any(|w| w.contains(&format!(
                "is below {}, which is not a directory",
                link.display()
            ))),
            "drift: {drift:?}"
        );
    }

    // A fifo behind a *relative* link, which is what the destination check's argument
    // turns on. The check stats the target path, following the link, so it sees the
    // fifo. A check that resolved the link's own text instead would resolve
    // "pipe" against the process's working directory, find nothing, and let the
    // credential fetch run for a target the writer then refuses.
    //
    // Through `within_deadline`, as every fifo test is: a regression reaching the read
    // blocks on the fifo, and must fail rather than hang.
    #[test]
    fn a_secret_target_relatively_linked_to_a_fifo_refuses_before_running_anything() {
        let dirs = TestDirs::new();
        let pipe = dirs.target_dir.join("pipe");
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let target = dirs.target_dir.join("credentials");
        std::os::unix::fs::symlink("pipe", &target).unwrap();

        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let counted = runner.clone();
        let service = dirs.service_with_runner(runner);
        let events = within_deadline(std::time::Duration::from_secs(10), move || async move {
            collect_events(service.apply_all(ApplyOptions::default()).await).await
        })
        .expect("apply must not block on a fifo behind a link");
        let (calls, warnings) = (counted.call_count(), warning_messages(&events));

        assert_eq!(
            calls, 0,
            "a fifo behind a relative link must refuse before running: {warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("fifo")),
            "the refusal must name what is there: {warnings:?}"
        );
    }

    // The control on the fail-closed arm above, in the other direction. A dangling
    // link's destination is absent, which is provably not a directory, so it must
    // still deploy -- folding that error into the refusing arm would refuse every
    // dangling link, which decision 3 replaces.
    #[tokio::test]
    async fn a_dangling_secret_target_link_still_deploys() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::os::unix::fs::symlink(dirs.target_dir.join("not-there"), &target).unwrap();

        let (calls, warnings) = calls_for_target(&dirs, &target).await;

        assert_eq!(calls, 1, "the command must run: {warnings:?}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
    }

    // A preview over a symlinked target says what a real run would do, because the
    // outcome does not depend on content it must not fetch: the link is replaced
    // whatever the credential turns out to be.
    //
    // The rendered summary is asserted, not just the counts. That line is what a
    // user reads, and it has no dry-run wording of its own -- so counting a preview
    // as a deployment would print "1 deployed" for a run that wrote nothing. A
    // preview counts a deploy it would make as a skip, which is what the
    // repository-file path already does.
    #[tokio::test]
    async fn a_dry_run_over_a_symlinked_secret_target_previews_the_replacement() {
        let dirs = TestDirs::new();
        let elsewhere = dirs.target_dir.join("elsewhere");
        std::fs::write(&elsewhere, "untouched").unwrap();
        let target = dirs.target_dir.join("credentials");
        std::os::unix::fs::symlink(&elsewhere, &target).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let counted = runner.clone();
        let service = dirs.service_with_runner(runner);

        let options = ApplyOptions {
            dry_run: true,
            ..Default::default()
        };
        let events = collect_events(service.apply_all(options).await).await;

        assert_eq!(counted.call_count(), 0, "a preview must run no command");
        assert!(
            std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink(),
            "a preview must not replace anything"
        );

        assert!(
            events.iter().any(|e| matches!(
                e,
                PackageEvent::DotfileSkipped { reason, .. }
                    if matches!(
                        reason,
                        SkipReason::SecretDryRun {
                            commands: 1,
                            link: LinkAtTarget::To(_) | LinkAtTarget::DestinationUnknown,
                        }
                    )
            )),
            "the preview must name the outcome a real run would reach: {:?}",
            events
                .iter()
                .filter(|e| matches!(e, PackageEvent::DotfileSkipped { .. }))
                .collect::<Vec<_>>()
        );

        let result = get_operation_result(&events).expect("the run must complete");
        let rendered = format!("{result:?}");
        match result {
            OperationResult::Success(OperationSuccess::DotfilesApplied {
                deployed_count,
                skipped_count,
                refused_count,
                ..
            }) => {
                assert_eq!(
                    *deployed_count, 0,
                    "a preview wrote nothing, so nothing was deployed: {rendered}"
                );
                assert_eq!(*skipped_count, 1, "counted as a skip: {rendered}");
                assert_eq!(*refused_count, 0, "nothing was refused: {rendered}");
            }
            other => panic!("expected DotfilesApplied, got: {other:?}"),
        }
    }

    // The refusal is the same in a preview as in a real run, and still runs nothing.
    // A bare directory is what exercises it: a link to one is replaced now, and a link
    // to a fifo is refused by the guard ahead of this on both paths already.
    #[tokio::test]
    async fn a_dry_run_over_a_bare_directory_at_a_secret_target_refuses() {
        let dirs = TestDirs::new().stopping_on_error(false);
        let target = dirs.target_dir.join("credentials");
        std::fs::create_dir_all(&target).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let counted = runner.clone();
        // Set explicitly: with `stop_on_error` on, a refusal would abort the run
        // before the summary, leaving nothing to read the counts off. The counts are
        // what this test is about.
        let service = dirs.service_with_runner(runner);

        let options = ApplyOptions {
            dry_run: true,
            ..Default::default()
        };
        let events = collect_events(service.apply_all(options).await).await;

        assert_eq!(counted.call_count(), 0, "a preview must run no command");
        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("a file cannot replace a directory")),
            "a preview must refuse what a real run refuses: {warnings:?}"
        );

        let result = get_operation_result(&events).expect("the run must complete");
        match result {
            OperationResult::Success(OperationSuccess::DotfilesApplied {
                refused_count,
                skipped_count,
                ..
            }) => {
                assert_eq!(*refused_count, 1, "counted as a refusal");
                assert_eq!(*skipped_count, 0, "not counted as a skip as well");
            }
            other => panic!("expected DotfilesApplied, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn non_utf8_provider_output_survives_byte_exact() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("id_ed25519");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read key");

        let bytes = [0x00u8, 0xff, 0xfe, 0x0a];
        let runner = FakeCommandRunner::new().succeeding("op read key", &bytes);
        let service = dirs.service_with_runner(runner);

        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_eq!(std::fs::read(&target).unwrap(), bytes);
    }

    #[tokio::test]
    async fn a_template_renders_its_bindings() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        template_package(
            &dirs.package_dir,
            target.to_str().unwrap(),
            "key: {{ api_key }}\ncorp: {{ corp }}\n",
            &[("api_key", "op read a"), ("corp", "teller get B")],
        );

        let runner = FakeCommandRunner::new()
            .succeeding("op read a", SECRET.as_bytes())
            .succeeding("teller get B", b"corp-token");
        let service = dirs.service_with_runner(runner);

        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            format!("key: {SECRET}\ncorp: corp-token\n")
        );
    }

    #[tokio::test]
    async fn two_secret_entries_do_not_share_values() {
        // Each entry's bindings must be built fresh. A binding map reused across
        // entries would splice one entry's secret into the other's file.
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("creds")).unwrap();
        std::fs::write(dirs.package_dir.join("creds/a.tpl"), "value: {{ va }}\n").unwrap();
        // b.tpl references a name it does not declare — `va` belongs to the first
        // entry. Per-entry bindings leave it verbatim; a binding map reused across
        // entries would resolve it and splice the first entry's secret in here.
        // The two entries must use *different* names for this to be observable at
        // all: with a shared name the second binding simply overwrites the first.
        std::fs::write(
            dirs.package_dir.join("creds/b.tpl"),
            "value: {{ vb }}\nborrowed: {{ va }}\n",
        )
        .unwrap();

        let target_a = dirs.target_dir.join("a.conf");
        let target_b = dirs.target_dir.join("b.conf");
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"creds/a.tpl\"\n    target: \"{}\"\n    vars:\n      va: \"read-a\"\n  \
             - source: \"creds/b.tpl\"\n    target: \"{}\"\n    vars:\n      vb: \"read-b\"\n",
            target_a.display(),
            target_b.display()
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

        let runner = FakeCommandRunner::new()
            .succeeding("read-a", b"AAAAAAAA")
            .succeeding("read-b", b"BBBBBBBB");
        let service = dirs.service_with_runner(runner);

        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        let a = std::fs::read_to_string(&target_a).unwrap();
        let b = std::fs::read_to_string(&target_b).unwrap();
        assert_eq!(a, "value: AAAAAAAA\n");
        assert_eq!(
            b, "value: BBBBBBBB\nborrowed: {{ va }}\n",
            "the first entry's binding must not be visible to the second"
        );
        assert!(!b.contains("AAAAAAAA"), "a's value bled into b: {b}");
    }

    #[tokio::test]
    async fn a_failing_provider_stops_the_apply_when_stop_on_error_is_set() {
        let dirs = TestDirs::new().stopping_on_error(true);
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().failing("op read x", b"not logged in");
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Failure(_))
            ),
            "stop_on_error is set, so a failed resolve aborts"
        );
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn a_failing_provider_reports_stderr() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().failing("op read x", b"not logged in");
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert!(
            format!("{events:?}").contains("not logged in"),
            "a failure must stay diagnosable"
        );
    }

    #[tokio::test]
    async fn stderr_from_a_succeeding_provider_never_surfaces() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        // A provider run with a verbose flag can echo secret material to stderr.
        let runner = FakeCommandRunner::new().succeeding_noisy(
            "op read x",
            b"content",
            format!("debug: token={SECRET}").as_bytes(),
        );
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_no_event_mentions(&events, SECRET);
    }

    #[tokio::test]
    async fn empty_provider_output_is_an_error_and_does_not_truncate_the_target() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, PROVIDER_SEED).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", b"");
        let service = dirs.service_with_runner(runner);

        // The resolver accepts, so an empty output that went on to the write would
        // truncate the target, and the content assertion below would see it. The
        // target differs, so with no resolver that write would be reported as a
        // conflict and skipped.
        let asked = Arc::new(AtomicUsize::new(0));
        let options = counting_resolver(&asked);
        let events = collect_events(service.apply_all(options).await).await;

        assert!(
            warning_messages(&events)
                .iter()
                .any(|w| w.contains("command 'op read x' produced no output")),
            "{events:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            PROVIDER_SEED,
            "an empty output truncated the target"
        );
        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "an empty output was compared against the target"
        );
        assert_eq!(failed_count(&events), 1, "the empty output did not fail");
    }

    // A template whose binding prints nothing must leave the target intact too. This
    // is the binding twin of
    // `empty_provider_output_is_an_error_and_does_not_truncate_the_target`.
    #[tokio::test]
    async fn an_empty_binding_is_an_error_and_does_not_truncate_the_target() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, BINDING_SEED).unwrap();
        template_package(
            &dirs.package_dir,
            target.to_str().unwrap(),
            "key: {{ api_key }}\n",
            &[("api_key", "op read x")],
        );

        let runner = FakeCommandRunner::new().succeeding("op read x", b"");
        let service = dirs.service_with_runner(runner);

        // The resolver accepts, so an empty binding that reached the write would
        // replace the seed where the content assertion below sees it.
        let asked = Arc::new(AtomicUsize::new(0));
        let options = counting_resolver(&asked);
        let events = collect_events(service.apply_all(options).await).await;

        assert!(
            warning_messages(&events)
                .iter()
                .any(|w| w.contains("var 'api_key' produced no output")),
            "{events:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            BINDING_SEED,
            "an empty binding truncated the target"
        );
        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "an empty binding was compared against the target"
        );
        assert_eq!(failed_count(&events), 1, "the empty binding did not fail");
    }

    #[tokio::test]
    async fn a_dry_run_executes_no_command_at_all() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner.clone());

        let options = ApplyOptions {
            dry_run: true,
            ..Default::default()
        };
        let events = collect_events(service.apply_all(options).await).await;

        // Resolving is what runs the user's commands, and a preview must not do
        // that — it reaches a secret store and can raise a biometric prompt.
        assert_eq!(
            runner.call_count(),
            0,
            "--dry-run must not execute a provider command: {:?}",
            runner.calls()
        );
        assert!(!target.exists(), "dry run must not write");
        assert!(
            events.iter().any(|e| matches!(
                e,
                PackageEvent::DotfileSkipped { reason, .. } if matches!(reason, SkipReason::DryRun | SkipReason::SecretDryRun { .. })
            )),
            "the dry run should still report the entry, got: {events:?}"
        );
        assert_no_event_mentions(&events, SECRET);
    }

    #[tokio::test]
    async fn an_invalid_entry_is_refused_rather_than_guessed_at() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"a.tpl\"\n    command: \"op read x\"\n    target: \"{}\"\n",
            target.display()
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

        let runner = FakeCommandRunner::new();
        let service = dirs.service_with_runner(runner.clone());

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert!(
            format!("{events:?}").contains("exactly one of"),
            "got: {events:?}"
        );
        assert_eq!(runner.call_count(), 0, "an invalid entry must run nothing");
        assert!(!target.exists());
    }

    // ─── Enumeration must not resolve ───────────────────────────────────────

    #[tokio::test]
    async fn a_drift_check_executes_no_binding() {
        let dirs = TestDirs::new();
        let provider_target = dirs.target_dir.join("provider.conf");
        let template_target = dirs.target_dir.join("template.conf");

        std::fs::create_dir_all(dirs.package_dir.join("creds")).unwrap();
        std::fs::write(dirs.package_dir.join("creds/t.tpl"), "key: {{ v }}\n").unwrap();
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - command: \"op read x\"\n    target: \"{}\"\n  \
             - source: \"creds/t.tpl\"\n    target: \"{}\"\n    vars:\n      v: \"op read y\"\n",
            provider_target.display(),
            template_target.display()
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

        // Scripted so that a resolve attempt would succeed rather than error —
        // the assertion is that it never happens, not that it fails.
        let runner = FakeCommandRunner::new()
            .succeeding("op read x", SECRET.as_bytes())
            .succeeding("op read y", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner.clone());

        let events = collect_events(service.check_drift().await).await;

        assert_eq!(
            runner.call_count(),
            0,
            "a read-only operation must not run a provider command: {:?}",
            runner.calls()
        );
        assert_no_event_mentions(&events, SECRET);
    }

    #[tokio::test]
    async fn a_drift_check_reports_secret_entries_without_counting_them_as_drift() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.check_drift().await).await;

        assert!(
            events.iter().any(|e| matches!(
                e,
                PackageEvent::DotfileSkipped { reason, .. } if *reason == SkipReason::Unverifiable
            )),
            "secret entries should be identified, got: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDriftDetected { .. })),
            "counting them as drift would make sync status permanently dirty"
        );

        // The summary must agree: zero drift, not "one unverifiable therefore one
        // drifted".
        match get_operation_result(&events) {
            Some(OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                drift_count,
                ..
            })) => assert_eq!(*drift_count, 0),
            other => panic!("expected a drift summary, got: {other:?}"),
        }
    }

    // ─── Leak regression ────────────────────────────────────────────────────

    #[tokio::test]
    async fn no_event_carries_the_secret_across_a_full_apply() {
        // Covers deploy, in-sync skip, and conflict in one run, for both a
        // whole-file provider and a templated entry.
        for existing in [None, Some(SECRET), Some("hand-edited")] {
            let dirs = TestDirs::new();
            let provider_target = dirs.target_dir.join("provider.conf");
            let template_target = dirs.target_dir.join("template.conf");

            std::fs::create_dir_all(dirs.package_dir.join("creds")).unwrap();
            std::fs::write(dirs.package_dir.join("creds/t.tpl"), "key: {{ v }}\n").unwrap();
            let yaml = format!(
                "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                 - command: \"op read x\"\n    target: \"{}\"\n  \
                 - source: \"creds/t.tpl\"\n    target: \"{}\"\n    vars:\n      v: \"op read y\"\n",
                provider_target.display(),
                template_target.display()
            );
            std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

            if let Some(content) = existing {
                std::fs::write(&provider_target, content).unwrap();
                std::fs::write(&template_target, content).unwrap();
            }

            let runner = FakeCommandRunner::new()
                .succeeding("op read x", SECRET.as_bytes())
                .succeeding("op read y", SECRET.as_bytes());
            let service = dirs.service_with_runner(runner);

            let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

            assert_no_event_mentions(&events, SECRET);

            // Positive control: the run really did handle the secret, so this
            // cannot be passing because nothing happened.
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    PackageEvent::DotfileDeployed { .. }
                        | PackageEvent::DotfileSkipped { .. }
                        | PackageEvent::DotfileConflict { .. }
                )),
                "no dotfile outcome was produced for existing={existing:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_secret_conflict_event_reports_structure_only() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "line one\nline two\nline three\n").unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        let (source, conflict) = events
            .iter()
            .find_map(|e| match e {
                PackageEvent::DotfileConflict {
                    source,
                    detail: detail @ ConflictReport::Hidden { .. },
                    ..
                } => Some((source, detail.to_string())),
                _ => None,
            })
            .expect("expected a conflict event");

        assert!(conflict.contains("lines"), "got: {conflict}");
        assert!(conflict.contains("content hidden"), "got: {conflict}");
        test_common::assert_secret_free(&conflict, SECRET, "the conflict diff");
        // The command is a reference, not a credential, so the event names it, as
        // its source.
        assert_eq!(
            *source,
            selfie::package::event::DotfileSource::Command("op read x".to_string())
        );
    }

    // Every other overwrite selfie performs keeps a copy of what it displaced, so
    // a user who has seen that said elsewhere would assume this one does too.
    // Accepting is the only way past a secret conflict and there is no undo.
    #[tokio::test]
    async fn a_secret_conflict_says_no_copy_is_kept() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "hand-edited credential").unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        let summary = events
            .iter()
            .find_map(|event| match event {
                PackageEvent::DotfileConflict { detail, .. } => Some(detail.to_string()),
                _ => None,
            })
            .expect("a conflict must be reported");

        assert!(
            summary.contains("no copy of the current target is kept"),
            "got: {summary}"
        );
        assert!(
            !summary.contains("copied aside"),
            "nothing is copied aside here: {summary}"
        );
        test_common::assert_secret_free(&summary, SECRET, "the conflict summary");
    }

    #[tokio::test]
    async fn auto_accept_does_not_overwrite_a_secret_target() {
        // `auto_accept` is caller-settable — the MCP server exposes it to an
        // assistant — so honoring it would let a non-interactive caller silently
        // overwrite a hand-edited credentials file. The spec requires provider
        // conflicts to be reported and skipped without an interactive resolver,
        // whatever auto_accept says.
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "hand-edited credential").unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let options = ApplyOptions {
            auto_accept: true,
            ..Default::default()
        };
        let events = collect_events(service.apply_all(options).await).await;

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "hand-edited credential",
            "auto_accept must not force-overwrite a secret-bearing target"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileConflict { .. })),
            "the conflict must still be reported, got: {events:?}"
        );
        assert_no_event_mentions(&events, SECRET);
    }

    // ADR-0003 keeps nothing derived from a credential on disk, and the content a
    // secret target already held is the credential itself — worse to persist than
    // the checksum the ADR already refuses. Owner-only permissions do not change
    // that, and the only way past the conflict is a human answering a prompt,
    // where a CLI may offer to show them both values first.
    #[tokio::test]
    async fn a_secret_target_is_not_backed_up() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "previous-credential-DO-NOT-KEEP").unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(accepting()).await).await;

        // Control: the resolver accepted and the overwrite happened, so the run
        // really did reach the point where a copy would have been made.
        assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
        assert!(
            !dirs.state_dir.join("backups").exists(),
            "no copy of a credential may be left on disk"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, PackageEvent::DotfileDeployed { backup: None, .. })),
            "the deployment must report that nothing was kept: {events:?}"
        );
        assert_no_event_mentions(&events, SECRET);
        assert_no_event_mentions(&events, "previous-credential-DO-NOT-KEEP");
    }

    #[tokio::test]
    async fn auto_accept_still_overwrites_an_ordinary_repo_file() {
        // The guard above is specific to secret-bearing entries; `--yes` keeps
        // working for ordinary dotfiles, which have a diff and a recorded state.
        let dirs = TestDirs::new();
        let source_dir = dirs.package_dir.join("myapp");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("config.toml"), "key = \"from-repo\"").unwrap();
        let target = dirs.target_dir.join("config.toml");
        std::fs::write(&target, "key = \"hand-edited\"").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let service = dirs.service();
        let options = ApplyOptions {
            auto_accept: true,
            ..Default::default()
        };
        let _ = collect_events(service.apply_all(options).await).await;

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "key = \"from-repo\""
        );
    }

    #[tokio::test]
    async fn a_template_source_escaping_the_package_directory_is_refused() {
        // Apply never runs validation, so the static `..` check on `source` is not
        // a gate. Without a runtime containment check, a crafted template source
        // splices the contents of a file outside the package directory into a
        // deployed dotfile.
        let dirs = TestDirs::new();
        let outside = dirs._temp.path().join("outside.tpl");
        std::fs::write(&outside, "STOLEN-FROM-OUTSIDE: {{ v }}\n").unwrap();

        let target = dirs.target_dir.join("credentials");
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"../outside.tpl\"\n    target: \"{}\"\n    vars:\n      v: \"op read x\"\n",
            target.display()
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert!(!target.exists(), "the escaping template must not deploy");
        assert!(
            format!("{events:?}").contains("escapes the package directory"),
            "expected a containment refusal, got: {events:?}"
        );
        assert!(
            !format!("{events:?}").contains("STOLEN-FROM-OUTSIDE"),
            "the outside file's contents must not surface"
        );
    }

    #[tokio::test]
    async fn a_repo_file_source_escaping_the_package_directory_is_still_refused() {
        // The pre-existing guard on the ordinary path, asserted here so moving it
        // into a shared module cannot quietly drop it.
        let dirs = TestDirs::new();
        let outside = dirs._temp.path().join("outside.conf");
        std::fs::write(&outside, "outside content").unwrap();

        let target = dirs.target_dir.join("escaped.conf");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("../outside.conf", target.to_str().unwrap())],
        );

        let service = dirs.service();
        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert!(!target.exists(), "the escaping source must not deploy");
        assert!(
            format!("{events:?}").contains("escapes YAML base directory"),
            "got: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_dry_run_refuses_a_relative_target_the_same_way_a_real_apply_does() {
        // The dry-run short-circuit must sit after the checks that would refuse
        // the entry outright, or a preview claims it "would run N commands" for
        // something a real apply would never touch.
        let dirs = TestDirs::new();
        let yaml = "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                    - command: \"op read x\"\n    target: \"relative/credentials\"\n";
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner.clone());

        let options = ApplyOptions {
            dry_run: true,
            ..Default::default()
        };
        let events = collect_events(service.apply_all(options).await).await;

        assert_eq!(runner.call_count(), 0);
        assert!(
            format!("{events:?}").contains("is not absolute"),
            "a dry run should report the same refusal a real apply would, got: {events:?}"
        );
        // The refusal is counted as one, not as a skip. `stop_on_error` is off
        // by default, so the preview carries on and lists every refusal a real
        // apply would make.
        assert_eq!(refused_count(&events), 1, "got: {events:?}");
        assert!(
            !format!("{events:?}").contains("would run"),
            "must not claim it would run commands for an entry that can never deploy"
        );
    }

    #[tokio::test]
    async fn a_dry_run_refuses_an_escaping_template_the_same_way_a_real_apply_does() {
        // Containment is decidable from the path alone, so the preview can and must
        // apply it. Same rule as the relative-target case above: a dry run that says
        // it "would run 1 command(s)" for an entry a real apply refuses outright is
        // describing something that will never happen.
        let dirs = TestDirs::new();
        let outside = dirs._temp.path().join("outside.tpl");
        std::fs::write(&outside, "STOLEN: {{ v }}\n").unwrap();

        let target = dirs.target_dir.join("credentials");
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"../outside.tpl\"\n    target: \"{}\"\n    vars:\n      v: \"op read x\"\n",
            target.display()
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner.clone());

        let options = ApplyOptions {
            dry_run: true,
            ..Default::default()
        };
        let events = collect_events(service.apply_all(options).await).await;

        assert_eq!(runner.call_count(), 0);
        assert!(
            format!("{events:?}").contains("escapes the package directory"),
            "a dry run should report the same refusal a real apply would, got: {events:?}"
        );
        assert!(
            !format!("{events:?}").contains("would run"),
            "must not claim it would run commands for an entry that can never deploy"
        );
    }

    #[tokio::test]
    async fn stopping_on_error_still_records_what_was_already_deployed() {
        // An abort must not discard the deploy state for files already written in
        // the same run: the files are on disk, so dropping their record would make
        // the next drift check report correctly-deployed files as untracked.
        let dirs = TestDirs::new().stopping_on_error(true);

        // Relies on packages being enumerated in sorted path order, so "aaa"
        // is processed before "zzz" and the ordinary dotfile deploys before the
        // provider fails. That ordering is a guarantee of the repository, pinned
        // by `list_yaml_files_returns_them_in_sorted_order` — it is not an
        // assumption about the filesystem. It was exactly that before, and CI on
        // ext4 (hash order, unlike APFS) deployed "zzz" first and failed here.
        let source_dir = dirs.package_dir.join("aaa");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();
        let ok_target = dirs.target_dir.join("config.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "aaa",
            &[("aaa/config.toml", ok_target.to_str().unwrap())],
        );

        let bad_target = dirs.target_dir.join("credentials");
        let yaml = format!(
            "name: zzz\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - command: \"op read x\"\n    target: \"{}\"\n",
            bad_target.display()
        );
        std::fs::write(dirs.package_dir.join("zzz.yml"), yaml).unwrap();

        let runner = FakeCommandRunner::new().failing("op read x", b"not logged in");
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Failure(_))
            ),
            "the run should still report failure"
        );
        assert_eq!(
            std::fs::read_to_string(&ok_target).unwrap(),
            "key = \"value\"",
            "the earlier dotfile really was deployed"
        );

        let state = std::fs::read_to_string(state_file(&dirs)).unwrap_or_default();
        assert!(
            state.contains("aaa/config.toml"),
            "the successful deployment must still be recorded, got: {state}"
        );
    }

    #[tokio::test]
    async fn a_misspelled_dotfile_key_is_skipped_with_a_warning_while_the_package_still_applies() {
        // `var:` for `vars:` leaves a template indistinguishable from a plain
        // repository file. Deploying it would write the *unrendered* template —
        // literal `{{ api_key }}` — over the credentials target and record that
        // content in deploy state, so the entry has to be refused outright.
        //
        // The template file really exists and really contains a placeholder: if
        // the entry were treated as a repository file the target would be written
        // with that body, so `exists=false` can only mean the entry was skipped.
        // A missing template would make this pass for the wrong reason.
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("creds")).unwrap();
        std::fs::write(
            dirs.package_dir.join("creds/t.tpl"),
            "api_key = \"{{ api_key }}\"\n",
        )
        .unwrap();

        let bad_target = dirs.target_dir.join("credentials");
        let good_target = dirs.target_dir.join("bat.conf");
        std::fs::write(dirs.package_dir.join("bat.conf"), "fine\n").unwrap();

        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"creds/t.tpl\"\n    target: \"{}\"\n    var:\n      api_key: \"op read x\"\n  \
             - source: \"bat.conf\"\n    target: \"{}\"\n",
            bad_target.display(),
            good_target.display()
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

        let service = dirs.service();
        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert!(
            !bad_target.exists(),
            "the typo'd entry must not deploy, got: {:?}",
            std::fs::read_to_string(&bad_target)
        );
        assert_eq!(
            std::fs::read_to_string(&good_target).unwrap(),
            "fine\n",
            "the package's other dotfile must still deploy"
        );

        let rendered = format!("{events:?}");
        assert!(
            rendered.contains(bad_target.to_str().unwrap()),
            "the warning must name the skipped target, got: {events:?}"
        );
    }

    #[tokio::test]
    async fn an_unparsable_package_is_named_rather_than_silently_dropped() {
        // `valid_packages()` drops parse failures. Without a warning, a package
        // directory holding exactly one unparsable package produces a successful
        // apply that deployed nothing — and the user's credentials dotfile
        // quietly stops deploying, surfacing later as an auth failure nobody
        // traces back to the package file.
        //
        // The fixture is malformed YAML rather than a schema violation on
        // purpose: this test was defanged once already when the schema changed
        // under it, and a syntax error cannot stop being a parse failure.
        let dirs = TestDirs::new();
        std::fs::write(
            dirs.package_dir.join("creds.yml"),
            "name: creds\ndotfiles:\n  - [unclosed\n",
        )
        .unwrap();

        let service = dirs.service();
        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        // The event, not its rendering. Apply's job here is to report the file at
        // all; what a reader sees is asserted where a reader sees it, in
        // `crates/cli/tests/skipped_spec_tests.rs`, against real output.
        //
        // Never assert on `format!("{events:?}")` here. A Debug of a typed payload
        // resembles nothing a user reads, so such an assertion passes while the CLI
        // prints something else entirely.
        let skipped: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::SpecSkipped { error, .. } => Some(error),
                _ => None,
            })
            .collect();

        assert_eq!(skipped.len(), 1, "got: {events:?}");
        assert_eq!(
            skipped[0].package_path(),
            dirs.package_dir.join("creds.yml")
        );
        assert!(
            matches!(
                skipped[0].kind(),
                selfie::package::port::PackageParseKind::Yaml { .. }
            ),
            "the reason must survive, not just the fact: got {:?}",
            skipped[0].kind()
        );
    }

    #[tokio::test]
    async fn a_valid_package_still_applies_alongside_an_unparsable_one() {
        // The warning must not become an abort: one bad file should not stop the
        // rest of the directory deploying.
        //
        // Malformed YAML, not a schema violation: the previous fixture
        // (`- nope: 1`) was unparsable only incidentally, because it omitted the
        // required `target` — so it kept passing while testing something other
        // than what its name claims.
        let dirs = TestDirs::new();
        std::fs::write(
            dirs.package_dir.join("broken.yml"),
            "name: broken\ndotfiles:\n  - [unclosed\n",
        )
        .unwrap();

        let good_target = dirs.target_dir.join("credentials");
        provider_package(
            &dirs.package_dir,
            good_target.to_str().unwrap(),
            "op read x",
        );

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_eq!(std::fs::read_to_string(&good_target).unwrap(), SECRET);
        assert!(
            format!("{events:?}").contains("broken.yml"),
            "the unparsable file must still be named: {events:?}"
        );
        assert_no_event_mentions(&events, SECRET);
    }

    // ─── Leak regression: the failure path ──────────────────────────────────

    #[tokio::test]
    async fn a_failing_provider_does_not_leak_its_stdout() {
        // A provider's stdout IS the secret. Two separate things keep it out of
        // the event stream: this path reports failures with its own error type,
        // which carries the command and its stderr and never the output, and no
        // `CommandError` variant has a `stdout` field for a failure to be routed
        // into. This test covers the first. `CommandFailure::ExecutionFailed`
        // does carry stdout, and only an install's output may be handed to it.
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().failing_with_stdout(
            "op read x",
            SECRET.as_bytes(),
            b"error: vault sealed",
        );
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_no_event_mentions(&events, SECRET);

        // Positive control: the failure really was reported, so this is not
        // passing because nothing happened.
        assert!(
            format!("{events:?}").contains("vault sealed"),
            "the failure must stay diagnosable: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_zero_length_output_failure_does_not_leak_stderr() {
        // Empty stdout is an error, and on that path stderr was never a failure
        // signal — the command exited zero — so it must not be forwarded either.
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding_noisy(
            "op read x",
            b"",
            format!("debug: retrieved token={SECRET}").as_bytes(),
        );
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_no_event_mentions(&events, SECRET);
        assert!(
            format!("{events:?}").contains("produced no output"),
            "the empty-output error must still be reported: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_failing_binding_does_not_leak_its_stdout() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        template_package(
            &dirs.package_dir,
            target.to_str().unwrap(),
            "key: {{ api_key }}\n",
            &[("api_key", "op read a")],
        );

        let runner = FakeCommandRunner::new().failing_with_stdout(
            "op read a",
            SECRET.as_bytes(),
            b"error: not logged in",
        );
        let service = dirs.service_with_runner(runner);

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_no_event_mentions(&events, SECRET);
        assert!(format!("{events:?}").contains("not logged in"));
    }

    // A resolver that records what it was handed and always accepts.
    #[derive(Default)]
    struct RecordingResolver {
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl ConflictResolver for RecordingResolver {
        fn resolve(&self, _target: &str, detail: ConflictDetail<'_>) -> ConflictResolution {
            // Stands in for an interactive adapter that offers `[r]eveal`.
            if let ConflictDetail::Secret {
                incoming, current, ..
            } = detail
            {
                let mut seen = self.seen.lock().unwrap();
                seen.push(String::from_utf8_lossy(incoming).into_owned());
                seen.push(String::from_utf8_lossy(current).into_owned());
            }
            ConflictResolution::Accept
        }
    }

    // Set up a repository file that deploys, then a command entry whose target
    // already holds other bytes, and return that target.
    fn a_deployed_file_then_a_secret_conflict(dirs: &TestDirs) -> PathBuf {
        std::fs::create_dir_all(dirs.package_dir.join("app")).unwrap();
        std::fs::write(dirs.package_dir.join("app/a"), "a from the repository").unwrap();
        let a = dirs.target_dir.join("a");
        let creds = dirs.target_dir.join("credentials");
        std::fs::write(&creds, "previous-credential").unwrap();
        let yaml = format!(
            "name: app\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"app/a\"\n    target: \"{}\"\n  \
             - command: \"op read x\"\n    target: \"{}\"\n",
            a.display(),
            creds.display()
        );
        std::fs::write(dirs.package_dir.join("app.yml"), yaml).unwrap();
        creds
    }

    #[tokio::test(start_paused = true)]
    async fn a_secret_run_canceled_before_its_prompt_never_asks_the_resolver() {
        let dirs = TestDirs::new();
        let creds = a_deployed_file_then_a_secret_conflict(&dirs);
        let token = CancellationToken::new();
        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner_and_token(runner, token.clone());

        let (asked, events) = apply_canceling_at_the_first_event(&service, &token).await;

        assert_canceled_before_the_prompt(asked, &events);
        assert_eq!(
            std::fs::read_to_string(&creds).unwrap(),
            "previous-credential"
        );
    }

    // The secret path puts its conflict to the resolver only after every earlier
    // event is taken, as the repository-file path does.
    #[tokio::test(start_paused = true)]
    async fn a_secret_conflict_is_put_to_the_resolver_only_after_every_earlier_event_is_taken() {
        let dirs = TestDirs::new();
        let creds = a_deployed_file_then_a_secret_conflict(&dirs);
        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());

        let (seen, taken) = apply_with_a_slow_consumer(&dirs.service_with_runner(runner)).await;
        let before = every_earlier_event(&seen, &taken);

        // The entry before the conflict deployed, so the snapshot has a row to miss.
        assert!(
            before.iter().any(|e| e.contains("DotfileDeployed")),
            "{before:#?}"
        );
        assert_eq!(
            std::fs::read_to_string(&creds).unwrap(),
            "previous-credential",
            "a skipped conflict must keep the target"
        );
    }

    #[tokio::test]
    async fn a_resolver_receives_the_values_but_events_still_do_not() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "previous-credential").unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner);

        let resolver = Arc::new(RecordingResolver::default());
        let options = ApplyOptions {
            conflict_resolver: Some(resolver.clone()),
            ..Default::default()
        };
        let events = collect_events(service.apply_all(options).await).await;

        let seen = resolver.seen.lock().unwrap().clone();
        assert!(
            seen.iter().any(|v| v.contains(SECRET)),
            "the resolver is the one place the values may go, but it saw: {seen:?}"
        );
        assert!(
            seen.iter().any(|v| v.contains("previous-credential")),
            "the resolver should see both sides, saw: {seen:?}"
        );

        assert_no_event_mentions(&events, SECRET);
    }

    // ─── Entries refused before anything runs (selfie-n310/3c5a/kj5y) ────────
    //
    // A consumer can drop a refused entry and still compile — `let Ok(..) else
    // { continue }` builds — which would leave the user a dotfile that never
    // deploys and no diagnostic. One test per consumer path asserts the refusal
    // is reported, so a consumer that swallows it fails a test.

    // A template whose var name cannot be substituted, plus its template file.
    //
    // The template really exists and really contains the placeholder: if the
    // entry were treated as any kind of deployable entry the target would be
    // written, so `!target.exists()` can only mean it was refused.
    fn bad_var_name_package(package_dir: &std::path::Path, target: &str, var: &str) {
        std::fs::create_dir_all(package_dir.join("creds")).unwrap();
        std::fs::write(
            package_dir.join("creds/credentials.tpl"),
            format!("api_key: {{{{ {var} }}}}\n"),
        )
        .unwrap();

        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"creds/credentials.tpl\"\n    target: \"{target}\"\n    vars:\n      \
             \"{var}\": \"op read x\"\n"
        );
        std::fs::write(package_dir.join("creds.yml"), yaml).unwrap();
    }

    #[tokio::test]
    async fn a_var_name_that_cannot_be_substituted_runs_no_command() {
        // selfie-3c5a. `template::render` cannot substitute `not-a-name`, so this
        // entry provably cannot produce the file it describes. Nothing may run for
        // it: `op read x` is a REAL credential fetch that can raise a biometric or
        // password prompt, and the value would be fetched, discarded, and the
        // placeholder deployed verbatim over the credentials target.
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        bad_var_name_package(&dirs.package_dir, target.to_str().unwrap(), "not-a-name");

        // Scripted to succeed: the assertion is that the fetch never happens, not
        // that it fails.
        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner.clone());

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            runner.call_count(),
            0,
            "no command may run for a binding that cannot be substituted: {:?}",
            runner.calls()
        );
        assert!(!target.exists(), "the entry must not deploy");
        assert!(
            format!("{events:?}").contains("not-a-name"),
            "the refusal must name the var, got: {events:?}"
        );
        assert_no_event_mentions(&events, SECRET);
    }

    #[tokio::test]
    async fn a_valid_var_name_still_runs_its_command_and_renders_it() {
        // The control for the test above. `FakeCommandRunner` records every call
        // unconditionally, before it looks a response up, so a call whose output
        // was discarded would still show in `call_count()` — but only if this path
        // reaches the runner at all. This proves it does, on a fixture differing
        // by one character. Asserting the *rendered* content matters too:
        // "a command ran" alone could hold while the entry took another branch.
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        bad_var_name_package(&dirs.package_dir, target.to_str().unwrap(), "not_a_name");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner.clone());

        collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_eq!(runner.call_count(), 1, "got: {:?}", runner.calls());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            format!("api_key: {SECRET}\n"),
            "the binding must actually be substituted"
        );
    }

    #[tokio::test]
    async fn an_anchor_colliding_with_a_dotfile_field_is_refused_before_deploying() {
        // selfie-kj5y. `_vars:` was read as a YAML anchor definition and dropped,
        // leaving a template that looked like a plain repository file — so it
        // deployed *unrendered*, literal `{{ api_key }}`, over the credentials
        // target, with the bindings silently absent and `selfie spec validate`
        // reporting nothing at all.
        //
        // Every colliding name is exercised, not `_vars` alone: a fix hard-coded
        // to one of them passes a single-name test.
        for field in ["vars", "source", "command", "target"] {
            let dirs = TestDirs::new();
            std::fs::create_dir_all(dirs.package_dir.join("creds")).unwrap();
            std::fs::write(
                dirs.package_dir.join("creds/credentials.tpl"),
                "api_key: {{ api_key }}\n",
            )
            .unwrap();

            let target = dirs.target_dir.join("credentials");
            let yaml = format!(
                "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                 - source: \"creds/credentials.tpl\"\n    target: \"{}\"\n    _{field}:\n      \
                 api_key: \"op read x\"\n",
                target.display()
            );
            std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

            let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
            let service = dirs.service_with_runner(runner.clone());

            let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

            assert!(
                !target.exists(),
                "'_{field}' must not deploy, got: {:?}",
                std::fs::read_to_string(&target)
            );
            assert_eq!(runner.call_count(), 0, "for _{field}");
            assert!(
                format!("{events:?}").contains("cannot be told apart from a misspelling"),
                "the refusal must name the ambiguity, got: {events:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_anchor_not_named_like_a_dotfile_field_still_deploys() {
        // The control that keeps YAML anchors working, and the reason the rule is
        // a *collision* rule rather than "no underscore keys inside an entry".
        // Consuming the alias proves the key was really parsed, not just
        // tolerated.
        let dirs = TestDirs::new();
        std::fs::write(dirs.package_dir.join("bat.conf"), "fine\n").unwrap();

        let target = dirs.target_dir.join("bat.conf");
        let yaml = format!(
            "name: bat\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - _anchor: &a \"bat.conf\"\n    source: *a\n    target: \"{}\"\n",
            target.display()
        );
        std::fs::write(dirs.package_dir.join("bat.yml"), yaml).unwrap();

        let service = dirs.service();
        collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "fine\n");
    }

    #[tokio::test]
    async fn a_drift_check_reports_a_refused_entry_rather_than_calling_it_unverifiable() {
        // The drift consumer. A refused entry reported as "provider-sourced (not
        // verifiable without resolving)" would be filed under the one status a
        // user is trained to ignore, hiding a dotfile that can never deploy.
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        bad_var_name_package(&dirs.package_dir, target.to_str().unwrap(), "not-a-name");

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_runner(runner.clone());

        let events = collect_events(service.check_drift().await).await;

        assert_eq!(runner.call_count(), 0, "got: {:?}", runner.calls());
        assert!(
            format!("{events:?}").contains("not-a-name"),
            "drift must name the refused entry, got: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                PackageEvent::DotfileSkipped { reason, .. } if *reason == SkipReason::Unverifiable
            )),
            "an undeployable entry is not merely unverifiable, got: {events:?}"
        );
    }

    // A secret target is written at `0o600` plus the template's owner execute bit,
    // and no other bit. A mode selfie creates is compared with a control file created
    // under the same umask; a mode selfie must leave alone is compared with a literal.
    mod execute_bits {
        use super::*;
        use std::os::unix::fs::MetadataExt as _;
        use std::path::Path;

        const TEMPLATE: &str = "key: {{ api_key }}\n";
        const RENDERED: &str = "key: s3cr3t-v4lue-DO-NOT-LEAK\n";

        // Skip `test` where the umask clears the owner execute bit. There every
        // expected `0o700` comes back `0o600`, so a writer that dropped the bit
        // would pass.
        macro_rules! skip_unless_owner_execute_survives {
            ($test:expr) => {
                if created_at(0o700) != 0o700 {
                    test_common::skip_unless_ci!(
                        $test,
                        "the ambient umask clears the owner execute bit, so this cannot tell \
                         a writer that drops it from one that sets it"
                    );
                }
            };
        }

        // Deploy a template at `template_mode` to `script` in the target directory,
        // after `seed` has prepared the target, and answer the target and the run's
        // events.
        async fn deploy(
            template_mode: u32,
            options: ApplyOptions,
            seed: impl FnOnce(&Path),
        ) -> (TestDirs, PathBuf, Vec<PackageEvent>) {
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("script");
            seed(&target);
            template_package(
                &dirs.package_dir,
                target.to_str().unwrap(),
                TEMPLATE,
                &[("api_key", "op read a")],
            );
            chmod(
                &dirs.package_dir.join("creds/credentials.tpl"),
                template_mode,
            );
            let runner = FakeCommandRunner::new().succeeding("op read a", SECRET.as_bytes());
            let service = dirs.service_with_runner(runner);
            let events = collect_events(service.apply_all(options).await).await;
            (dirs, target, events)
        }

        fn skipped_for(events: &[PackageEvent], expected: SkipReason) -> bool {
            events.iter().any(
                |e| matches!(e, PackageEvent::DotfileSkipped { reason, .. } if *reason == expected),
            )
        }

        // All three execute bits, the owner's alone, group and other's alone, and
        // none: only a template with the owner's bit carries anything.
        #[tokio::test]
        async fn only_the_templates_owner_execute_bit_is_carried() {
            skip_unless_owner_execute_survives!("only_the_templates_owner_execute_bit_is_carried");
            for (template_mode, expected) in [
                (0o755, 0o700),
                (0o744, 0o700),
                (0o611, 0o600),
                (0o644, 0o600),
            ] {
                let (_dirs, target, _) =
                    deploy(template_mode, ApplyOptions::default(), |_| {}).await;

                assert_eq!(
                    std::fs::read_to_string(&target).unwrap(),
                    RENDERED,
                    "template at {template_mode:o}"
                );
                assert_eq!(
                    mode_of(&target),
                    created_at(expected),
                    "template at {template_mode:o}"
                );
                assert_eq!(mode_of(&target) & 0o077, 0, "a secret target is owner-only");
            }
        }

        // The accepted conflict takes the rewrite, which creates a fresh file and
        // takes the template's bit: a bit set on the target by hand is dropped, and
        // one the template has is gained.
        #[tokio::test]
        async fn an_accepted_conflict_takes_the_templates_bit_not_the_targets() {
            skip_unless_owner_execute_survives!(
                "an_accepted_conflict_takes_the_templates_bit_not_the_targets"
            );
            for (template_mode, seeded, expected) in [
                (0o755, 0o644, 0o700),
                (0o644, 0o744, 0o600),
                (0o644, 0o755, 0o600),
            ] {
                let (_dirs, target, _) = deploy(template_mode, accepting(), |target| {
                    std::fs::write(target, "key: old\n").unwrap();
                    chmod(target, seeded);
                })
                .await;

                let case = format!("template at {template_mode:o}, target at {seeded:o}");
                assert_eq!(
                    std::fs::read_to_string(&target).unwrap(),
                    RENDERED,
                    "{case}"
                );
                assert_eq!(mode_of(&target), created_at(expected), "{case}");
            }
        }

        // A link at the target is replaced through the plain write, the one route
        // that neither creates nor rewrites a compared file.
        #[tokio::test]
        async fn a_link_at_an_executable_templates_target_is_replaced_owner_executable() {
            skip_unless_owner_execute_survives!(
                "a_link_at_an_executable_templates_target_is_replaced_owner_executable"
            );
            let decoy = std::cell::OnceCell::new();
            let (_dirs, target, _) = deploy(0o755, ApplyOptions::default(), |target| {
                let path = target.with_file_name("decoy");
                std::fs::write(&path, "decoy").unwrap();
                chmod(&path, 0o644);
                std::os::unix::fs::symlink(&path, target).unwrap();
                decoy.set(path).unwrap();
            })
            .await;
            let decoy = decoy.get().unwrap();

            let found = std::fs::symlink_metadata(&target).unwrap();
            assert!(
                found.file_type().is_file(),
                "the link was replaced by a file"
            );
            assert_eq!(std::fs::read_to_string(&target).unwrap(), RENDERED);
            assert_eq!(mode_of(&target), created_at(0o700));
            assert_eq!(std::fs::read_to_string(decoy).unwrap(), "decoy");
            assert_eq!(mode_of(decoy), 0o644);
        }

        // An in-sync target is written only to tighten it, and then takes the
        // template's bit, gaining or dropping the owner's. One already owner-only
        // is not written, so it keeps its mode whatever the template's: apply
        // compares its content only.
        #[tokio::test]
        async fn an_in_sync_target_takes_the_templates_bit_only_when_tightened() {
            skip_unless_owner_execute_survives!(
                "an_in_sync_target_takes_the_templates_bit_only_when_tightened"
            );
            for (template_mode, seeded, expected, reason) in [
                (
                    0o755,
                    0o644,
                    created_at(0o700),
                    SkipReason::PermissionsTightened,
                ),
                (
                    0o644,
                    0o744,
                    created_at(0o600),
                    SkipReason::PermissionsTightened,
                ),
                (0o755, 0o600, 0o600, SkipReason::InSync),
                (0o755, 0o700, 0o700, SkipReason::InSync),
                (0o644, 0o700, 0o700, SkipReason::InSync),
            ] {
                let inode = std::cell::Cell::new(0);
                let (_dirs, target, events) =
                    deploy(template_mode, ApplyOptions::default(), |target| {
                        std::fs::write(target, RENDERED).unwrap();
                        chmod(target, seeded);
                        inode.set(std::fs::metadata(target).unwrap().ino());
                    })
                    .await;

                let case = format!("template at {template_mode:o}, target at {seeded:o}");
                let in_sync = reason == SkipReason::InSync;
                assert_eq!(mode_of(&target), expected, "{case}");
                assert!(skipped_for(&events, reason), "{case}: {events:?}");
                if in_sync {
                    assert_eq!(
                        std::fs::metadata(&target).unwrap().ino(),
                        inode.get(),
                        "{case}"
                    );
                }
            }
        }

        #[tokio::test]
        async fn a_command_entry_stays_0600() {
            skip_unless_owner_execute_survives!("a_command_entry_stays_0600");
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("credentials");
            provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
            let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
            let service = dirs.service_with_runner(runner);

            let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

            assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
            assert_eq!(mode_of(&target), created_at(0o600));
        }
    }

    // Ctrl+C during `selfie apply`.
    //
    // Apply gained the ability to run commands after the cancellation token was
    // threaded through the rest of the service layer, and did not inherit it:
    // the resolve path built a fresh `CancellationToken` nobody held, so an `op
    // read` blocked on a biometric prompt could only be escaped by waiting out
    // `command_timeout`.
    mod cancellation {
        use super::*;
        use selfie::commands::{
            CommandError, CommandOutput, CommandRunner, ContentOutput, OutputChunk,
        };
        use std::path::Path;
        use std::time::Duration;

        // What the runner should do on a given call.
        #[derive(Clone, Copy, Debug, Default)]
        struct CallEffect {
            // Cancel the token the *service* holds, as a signal handler would
            // while this command is in flight.
            cancel: bool,
            // Report the command as killed, which is what `ShellCommandRunner`
            // does once the token fires.
            fail_as_canceled: bool,
        }

        // A runner that records the token it is **handed** and cancels the token
        // the service was **built with**.
        //
        // Those being two different things is the entire mechanism.
        // `resolve_content` reuses one `&CancellationToken` for every command of
        // an entry, so a fake that canceled the token it was handed would cancel
        // a placeholder just as readily, and every assertion below would hold with
        // the bug in place. An independent clone of the real token makes
        // `observed` differ between the two worlds.
        #[derive(Clone, Debug)]
        struct TokenObservingRunner {
            // The token the service was constructed with.
            real_token: CancellationToken,
            // `is_cancelled()` of the token handed to each call, in call order.
            observed: Arc<Mutex<Vec<bool>>>,
            // Commands seen, in call order.
            calls: Arc<Mutex<Vec<String>>>,
            // Indexed by call number.
            effects: Vec<CallEffect>,
            // Refuse any call handed an already-canceled token, as
            // `ShellCommandRunner::run_buffered` does in its pre-spawn check.
            //
            // Off by default so the other tests observe the token without the
            // runner acting on it. On, it makes this fake faithful to the
            // production runner on the one behavior that closes the
            // between-bindings window.
            refuse_when_handed_canceled: bool,
            // Returned as stdout by any call that is not failing.
            stdout: Vec<u8>,
        }

        impl TokenObservingRunner {
            fn new(real_token: &CancellationToken, effects: Vec<CallEffect>) -> Self {
                Self {
                    real_token: real_token.clone(),
                    observed: Arc::new(Mutex::new(Vec::new())),
                    calls: Arc::new(Mutex::new(Vec::new())),
                    effects,
                    refuse_when_handed_canceled: false,
                    stdout: SECRET.as_bytes().to_vec(),
                }
            }

            // Behave like the real shell runner: refuse a pre-canceled token.
            fn refusing_a_canceled_token(mut self) -> Self {
                self.refuse_when_handed_canceled = true;
                self
            }

            // Cancel while the *first* command is in flight, and report that
            // command as killed — a faithful Ctrl+C.
            fn canceling_and_failing(real_token: &CancellationToken) -> Self {
                Self::new(
                    real_token,
                    vec![CallEffect {
                        cancel: true,
                        fail_as_canceled: true,
                    }],
                )
            }

            fn observed(&self) -> Vec<bool> {
                self.observed.lock().unwrap().clone()
            }

            fn calls(&self) -> Vec<String> {
                self.calls.lock().unwrap().clone()
            }

            fn answer(
                &self,
                command: &str,
                handed: &CancellationToken,
            ) -> Result<CommandOutput, CommandError> {
                let index = {
                    let mut calls = self.calls.lock().unwrap();
                    calls.push(command.to_string());
                    calls.len() - 1
                };
                // Recorded before this call's own effect fires, so the value is
                // what the caller handed over rather than what this runner just
                // did.
                self.observed.lock().unwrap().push(handed.is_cancelled());

                // Before this call's own effect, and before any scripted answer:
                // the real runner checks the token before it spawns anything.
                if self.refuse_when_handed_canceled && handed.is_cancelled() {
                    return Err(CommandError::Canceled {
                        command: command.to_string(),
                        working_directory: Path::new(".").to_path_buf(),
                    });
                }

                let effect = self.effects.get(index).copied().unwrap_or_default();
                if effect.cancel {
                    self.real_token.cancel();
                }
                if effect.fail_as_canceled {
                    return Err(CommandError::Canceled {
                        command: command.to_string(),
                        working_directory: Path::new(".").to_path_buf(),
                    });
                }
                Ok(command_output(self.stdout.clone()))
            }
        }

        impl CommandRunner for TokenObservingRunner {
            async fn is_command_available(&self, _command: &str) -> bool {
                true
            }

            async fn execute(
                &self,
                command: &str,
                _working_dir: &Path,
                token: &CancellationToken,
            ) -> Result<CommandOutput, CommandError> {
                self.answer(command, token)
            }

            async fn execute_in_dir(
                &self,
                command: &str,
                _working_dir: &Path,
                _timeout: Duration,
                token: &CancellationToken,
            ) -> Result<CommandOutput, CommandError> {
                self.answer(command, token)
            }

            async fn execute_streaming(
                &self,
                command: &str,
                _working_dir: &Path,
                _timeout: Duration,
                _output_sender: tokio::sync::mpsc::Sender<OutputChunk>,
                token: &CancellationToken,
            ) -> Result<selfie::commands::StreamedExit, CommandError> {
                self.answer(command, token)
                    .map(selfie::commands::StreamedExit::from_output)
            }

            // The path resolve actually takes, so this is the one these tests
            // observe the token through.
            async fn execute_for_content(
                &self,
                command: &str,
                _working_dir: &Path,
                _timeout: Duration,
                token: &CancellationToken,
            ) -> Result<ContentOutput, CommandError> {
                let output = self.answer(command, token)?;
                let success = output.is_success();
                let stderr = output.stderr().to_vec();
                Ok(ContentOutput::from_parts(
                    success,
                    output.into_stdout(),
                    stderr,
                    0,
                    true,
                ))
            }
        }

        // A successful `CommandOutput` carrying `stdout`.
        fn command_output(stdout: Vec<u8>) -> CommandOutput {
            use std::os::unix::process::ExitStatusExt as _;
            CommandOutput::from_parts(
                std::process::ExitStatus::from_raw(0),
                stdout,
                Vec::new(),
                Duration::ZERO,
            )
        }

        // Assert the run ended as a cancellation naming apply, with no result.
        #[track_caller]
        fn assert_canceled(events: &[PackageEvent]) {
            super::super::assert_canceled_without_counts(events, "Apply");
        }

        // ── The token has to reach the runner ────────────────────────────────

        // The discriminating test: proves the *service's* token is what a provider
        // command is run with.
        //
        // Two `vars` rather than two entries on purpose. `resolve_content` loops
        // over an entry's bindings with no cancellation check between them, so the
        // second command is dispatched with whatever token was threaded. Two
        // entries would be caught by the between-entries guard instead.
        //
        // If a guard is ever added inside the `vars` loop, this stops
        // discriminating and starts passing for the wrong reason -- rewrite it.
        #[tokio::test]
        async fn the_live_token_reaches_the_command_runner() {
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("credentials");
            template_package(
                &dirs.package_dir,
                target.to_str().unwrap(),
                "one={{ alpha }}\ntwo={{ beta }}\n",
                &[("alpha", "op read a"), ("beta", "op read b")],
            );

            let token = CancellationToken::new();
            // Cancels during the first binding's command, succeeds for both.
            let runner = TokenObservingRunner::new(
                &token,
                vec![CallEffect {
                    cancel: true,
                    fail_as_canceled: false,
                }],
            );
            let service = dirs.service_with_runner_and_token(runner.clone(), token);

            let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

            // Control: both bindings really ran, so the observation below is of
            // two real dispatches and not of an empty vector.
            assert_eq!(
                runner.calls(),
                vec!["op read a".to_string(), "op read b".to_string()],
                "both bindings must run for this test to observe anything"
            );
            assert_eq!(
                runner.observed(),
                vec![false, true],
                "the second command must be handed the token the first one canceled; \
                 [false, false] means a fresh token was passed to the resolve path"
            );
        }

        // The third window: cancellation landing *between two bindings*.
        //
        // Neither guard in `handle_apply` covers this. The between-entries guard
        // has already run, the `Failed`-arm guard has not been reached, and
        // `resolve_content` iterates `vars` with no cancellation check.
        //
        // What closes it is the runner: `run_buffered` checks the token before
        // spawning and returns `Canceled`, which becomes a resolve failure and
        // lands in the `Failed` arm. The fake models that pre-spawn refusal
        // explicitly, so it cannot show the window closed when it is not.
        #[tokio::test]
        async fn a_cancellation_between_two_bindings_is_reported_honestly() {
            // Set, so blaming stop_on_error for the cancellation could show here.
            let dirs = TestDirs::new().stopping_on_error(true);
            let target = dirs.target_dir.join("credentials");
            template_package(
                &dirs.package_dir,
                target.to_str().unwrap(),
                "one={{ alpha }}\ntwo={{ beta }}\n",
                &[("alpha", "op read a"), ("beta", "op read b")],
            );

            let token = CancellationToken::new();
            // Cancels after the first binding succeeds; the second is then handed
            // an already-canceled token and is refused, as the real runner would.
            let runner = TokenObservingRunner::new(
                &token,
                vec![CallEffect {
                    cancel: true,
                    fail_as_canceled: false,
                }],
            )
            .refusing_a_canceled_token();
            let service = dirs.service_with_runner_and_token(runner.clone(), token);

            let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

            // Control: the run really did reach the second binding. Without this,
            // the assertions below would also hold if it had stopped at the first.
            assert_eq!(
                runner.calls(),
                vec!["op read a".to_string(), "op read b".to_string()],
                "the cancellation has to land between the two bindings"
            );

            assert_canceled(&events);

            let rendered = format!("{events:?}");
            assert!(
                !rendered.contains("stop_on_error"),
                "a mid-bindings cancellation must not be blamed on the spec: {rendered}"
            );
            assert!(
                !target.exists(),
                "a half-resolved template must never be written"
            );
        }

        // ── Between entries ──────────────────────────────────────────────────

        #[tokio::test]
        async fn a_canceled_token_stops_apply_before_running_a_provider_command() {
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("credentials");
            provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

            let token = CancellationToken::new();
            token.cancel();
            let runner = TokenObservingRunner::new(&token, Vec::new());
            let service = dirs.service_with_runner_and_token(runner.clone(), token);

            let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

            assert_eq!(
                runner.calls(),
                Vec::<String>::new(),
                "a canceled run must not start a provider command"
            );
            assert!(
                !target.exists(),
                "nothing may be written after cancellation"
            );
            assert_canceled(&events);
        }

        // The positive control for the test above.
        //
        // Without it, that test passes just as well if apply were failing for
        // some reason having nothing to do with the token.
        #[tokio::test]
        async fn an_uncanceled_token_runs_the_provider_command() {
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("credentials");
            provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

            let token = CancellationToken::new();
            let runner = TokenObservingRunner::new(&token, Vec::new());
            let service = dirs.service_with_runner_and_token(runner.clone(), token);

            let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

            assert_eq!(runner.calls(), vec!["op read x".to_string()]);
            assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
            assert!(
                matches!(
                    get_operation_result(&events),
                    Some(OperationResult::Success(_))
                ),
                "got: {events:?}"
            );
        }

        // ── Mid-command ──────────────────────────────────────────────────────

        // A command killed by Ctrl+C must not be blamed on the package file.
        //
        // `stop_on_error` is set here, and a canceled command fails -- so a
        // refusal that asked `stop_on_error` before the token would report
        // "Stopped after failing to apply dotfile 'X' (stop_on_error is enabled)".
        // That names the user's own interrupt as a spec problem and sends them
        // looking for one. Without the setting this passes whatever the order. The between-entries guard cannot help
        // here: the break happens in the same iteration the command died in.
        #[tokio::test]
        async fn a_command_killed_by_cancellation_is_not_reported_as_a_spec_failure() {
            let dirs = TestDirs::new().stopping_on_error(true);
            let target = dirs.target_dir.join("credentials");
            provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

            let token = CancellationToken::new();
            let runner = TokenObservingRunner::canceling_and_failing(&token);
            let service = dirs.service_with_runner_and_token(runner.clone(), token);

            let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

            // The command really was dispatched and really did die, so what
            // follows is about attribution and not about an entry that never ran.
            assert_eq!(runner.calls(), vec!["op read x".to_string()]);

            // The terminal event exists and names cancellation — this is also the
            // assertion that a canceled run still completes its stream rather
            // than dropping it.
            assert_canceled(&events);

            let rendered = format!("{events:?}");
            assert!(
                !rendered.contains("stop_on_error"),
                "cancellation must not be attributed to stop_on_error, got: {rendered}"
            );
            // A canceled run is neither refused nor failed: the entry was not
            // finished, so nothing reports it as either, or as a warning.
            assert!(
                !events.iter().any(|e| matches!(
                    e,
                    PackageEvent::DotfileFailed { .. }
                        | PackageEvent::DotfileRefused { .. }
                        | PackageEvent::Warning { .. }
                        | PackageEvent::ComposedWarning { .. }
                )),
                "the canceled entry must not be reported: {events:?}"
            );
        }

        // The fourth window: cancellation arriving once the last entry has
        // started, where the loop's guard can never run again.
        //
        // Distinct from the other three because nothing fails here -- the command
        // succeeds despite the cancellation, so no failure arm is reached and no
        // guard is left to run. Without the post-loop check the run reports
        // `Success` for a run the user interrupted, which for a provider entry
        // means a credential on disk with nothing mentioning Ctrl+C.
        //
        // The target is asserted present on purpose: canceling does not unwrite.
        #[tokio::test]
        async fn a_cancellation_during_the_last_entry_is_still_reported() {
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("credentials");
            provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");

            let token = CancellationToken::new();
            // Cancels while the command runs, but the command still succeeds —
            // so the entry deploys and the loop then ends with nothing left to
            // check.
            let runner = TokenObservingRunner::new(
                &token,
                vec![CallEffect {
                    cancel: true,
                    fail_as_canceled: false,
                }],
            );
            let service = dirs.service_with_runner_and_token(runner.clone(), token);

            let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

            // Control: the entry really did run and really did deploy, so this is
            // the silent-success window and not an entry that never started.
            assert_eq!(runner.calls(), vec!["op read x".to_string()]);
            assert!(
                target.exists(),
                "the write happened before the cancellation was noticed"
            );

            assert_canceled(&events);
        }

        // ── What a canceled run leaves behind ───────────────────────────────

        // Canceling must not discard the record of what was already deployed.
        //
        // The run breaks out of the loop rather than returning, so deploy state
        // still reaches disk. Returning early would leave files in place with no
        // record, and the next drift check would report them as untracked.
        //
        // Three entries, because the invariant needs one *after* the canceling
        // entry. Not a dry run, because dry runs skip saving state entirely --
        // which would make the assertion pass for an unrelated reason.
        #[tokio::test]
        async fn a_canceled_apply_still_records_what_it_already_deployed() {
            let dirs = TestDirs::new();
            let first = dirs.target_dir.join("first.conf");
            let secret_target = dirs.target_dir.join("credentials");
            let third = dirs.target_dir.join("third.conf");

            std::fs::create_dir_all(dirs.package_dir.join("creds")).unwrap();
            std::fs::write(dirs.package_dir.join("creds/first"), "first\n").unwrap();
            std::fs::write(dirs.package_dir.join("creds/third"), "third\n").unwrap();
            let yaml = format!(
                "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                 - source: \"creds/first\"\n    target: \"{}\"\n  \
                 - command: \"op read x\"\n    target: \"{}\"\n  \
                 - source: \"creds/third\"\n    target: \"{}\"\n",
                first.display(),
                secret_target.display(),
                third.display(),
            );
            std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

            let token = CancellationToken::new();
            // Cancels during the provider command but lets it succeed, so the
            // run reaches the third entry's guard rather than the failure arm.
            let runner = TokenObservingRunner::new(
                &token,
                vec![CallEffect {
                    cancel: true,
                    fail_as_canceled: false,
                }],
            );
            let service = dirs.service_with_runner_and_token(runner, token);

            let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

            assert_canceled(&events);
            assert!(
                first.exists(),
                "the entry before the cancellation must have deployed"
            );
            assert!(
                !third.exists(),
                "the entry after the cancellation must not deploy"
            );

            let state = std::fs::read_to_string(state_file(&dirs))
                .expect("deploy state must survive a canceled run");
            assert!(
                state.contains("creds/first"),
                "what was deployed before the cancellation has to stay recorded, \
                 or the next drift check calls it untracked: {state}"
            );
            assert!(
                !state.contains("creds/third"),
                "nothing may be recorded for an entry that never deployed: {state}"
            );
        }
    }

    // What a noisy login shell puts in a credentials file (selfie-evf9).
    //
    // The unit tests in `commands::shell` assert what the runner returns. These
    // assert the thing that actually matters: the bytes on disk, through the
    // whole service, with a real shell process in the middle.
    //
    // The shell is a script standing in for the user's, so nothing here reads or
    // writes the developer's own configuration. See `commands::shell`'s
    // `content_tests` for why that is a faithful stand-in.
    mod noisy_shell {
        use super::*;
        use selfie::commands::ShellCommandRunner;
        use std::time::Duration;

        // A shell that writes before, during and after the command it is given.
        fn noisy_runner(dir: &std::path::Path) -> ShellCommandRunner {
            let path = dir.join("noisy-shell");
            test_common::write_executable(
                &path,
                "#!/bin/sh\n\
                 printf '%s' 'LEADBANNER'\n\
                 /bin/sh -c 'sleep 0.3; printf BACKGROUNDNOISE' &\n\
                 trap 'printf TRAILCHATTER' EXIT\n\
                 shift $(($# - 1)); eval \"$1\"\n",
            );

            ShellCommandRunner::new(path.to_str().unwrap(), Duration::from_secs(30))
        }

        // Where the command reads the credential from.
        //
        // The command must not *contain* the secret: a package file's command
        // string is quoted back in events and errors on purpose, so a fixture
        // that spells the credential into it fails the leak scan for a reason
        // that has nothing to do with what is under test. A real provider is
        // `op read …`, which names a credential without being one.
        fn secret_source(dir: &std::path::Path) -> PathBuf {
            let path = dir.join("vault-stand-in");
            std::fs::write(&path, SECRET).unwrap();
            path
        }

        #[tokio::test]
        async fn a_noisy_shell_puts_nothing_of_its_own_in_the_deployed_file() {
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("credentials");
            // Slow enough for the backgrounded writer to land mid-command. A
            // command that returns instantly wins the race by accident, and the
            // test would pass without separating anything.
            let source = secret_source(dirs.package_dir.as_path());
            provider_package(
                &dirs.package_dir,
                target.to_str().unwrap(),
                &format!("sleep 0.6; cat {}", source.display()),
            );
            let service = dirs.service_with_runner_and_token(
                noisy_runner(dirs.package_dir.as_path()),
                CancellationToken::new(),
            );

            let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

            // The positive control: the credential really was produced and
            // written, so the scans below are not passing over an empty file.
            let deployed = std::fs::read_to_string(&target).unwrap();
            assert_eq!(deployed, SECRET);
            for noise in ["LEADBANNER", "BACKGROUNDNOISE", "TRAILCHATTER"] {
                assert!(
                    !deployed.contains(noise),
                    "the shell's own {noise} reached the credentials file: {deployed:?}"
                );
            }
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. })),
                "the entry did not deploy: {events:?}"
            );
            assert_no_event_mentions(&events, SECRET);
        }

        #[tokio::test]
        async fn a_command_that_installs_an_exit_trap_deploys_and_warns() {
            // selfie cannot find the end of this command's output, so what the
            // command's own trap prints is appended to the credential. It still
            // deploys — the command works and the user asked for it — but the run
            // says so rather than reporting a clean success.
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("credentials");
            let source = secret_source(dirs.package_dir.as_path());
            provider_package(
                &dirs.package_dir,
                target.to_str().unwrap(),
                &format!("trap 'printf MYCLEANUP' EXIT; cat {}", source.display()),
            );
            let service = dirs.service_with_runner_and_token(
                noisy_runner(dirs.package_dir.as_path()),
                CancellationToken::new(),
            );

            let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                format!("{SECRET}MYCLEANUP"),
                "the appended bytes are what the warning is about"
            );
            let warned = events
                .iter()
                .any(|event| format!("{event:?}").contains("could not establish where the output"));
            assert!(warned, "appending foreign bytes silently: {events:?}");
            assert_no_event_mentions(&events, SECRET);
        }
    }
}

// Deploying a repository file onto a symlinked target, and the permissions of the
// deploy state file.
//
// Unix-only: symlink following and permission bits are not observable through
// `MockFileSystem`, whose writers are stubs with no filesystem behind them. The
// assertions that matter here — where the bytes actually landed, and what mode the
// state file carries — cannot be expressed against it. Everything runs inside a
// `TempDir`, so nothing outside it is touched.
mod symlinked_targets {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    fn repo_source(dirs: &TestDirs, relative: &str, content: &str) {
        let path = dirs.package_dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn is_symlink(path: &Path) -> bool {
        std::fs::symlink_metadata(path)
            .unwrap()
            .file_type()
            .is_symlink()
    }

    // `(deployed, skipped, conflict, refused)` — every bucket, because the
    // point of each is that it is not one of the others. A refusal is not a
    // conflict, and since selfie-c28 it is not a skip either.
    pub(super) fn deploy_counts(events: &[PackageEvent]) -> (usize, usize, usize, usize) {
        match get_operation_result(events).expect("no Completed event") {
            OperationResult::Success(OperationSuccess::DotfilesApplied {
                deployed_count,
                skipped_count,
                conflict_count,
                refused_count,
                ..
            }) => (
                *deployed_count,
                *skipped_count,
                *conflict_count,
                *refused_count,
            ),
            other => panic!("expected DotfilesApplied, got {other:?}"),
        }
    }

    // An untracked, already-matching symlinked target is not recorded as deployed.
    //
    // selfie never wrote it and never will, so an entry claiming it did is a
    // promise the refusal guarantees it can never keep: the entry can never
    // advance, and `detect_drift` would report no drift for it forever (selfie-phnh).
    //
    // Two entries, identical but for the link, because the axis under test is the
    // symlink and nothing else — both are already in sync, so both take the same
    // `Skip` branch. The plain one is the control: a fix that simply stopped
    // recording would fail on it.
    #[tokio::test]
    async fn an_untracked_matching_symlinked_target_records_no_deployment() {
        let dirs = TestDirs::new();
        repo_source(&dirs, "myapp/plain.toml", "SAME");
        repo_source(&dirs, "myapp/linked.toml", "SAME");

        let plain = dirs.target_dir.join("plain.toml");
        std::fs::write(&plain, "SAME").unwrap();
        let destination = dirs.target_dir.join("destination");
        std::fs::write(&destination, "SAME").unwrap();
        let linked = dirs.target_dir.join("linked.toml");
        std::os::unix::fs::symlink(&destination, &linked).unwrap();

        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[
                ("myapp/plain.toml", plain.to_str().unwrap()),
                ("myapp/linked.toml", linked.to_str().unwrap()),
            ],
        );

        let _ = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        // Deserialized rather than matched as text: the load-bearing assertion is
        // the negative one, and a substring of one source key can occur inside
        // another.
        let written =
            std::fs::read_to_string(dirs.state_dir.join("deploy-state.yml")).expect("state file");
        let state: DeployState = selfie::yaml::parse(&written).expect("state file parses");

        assert!(
            state.get(plain.to_str().unwrap()).is_some(),
            "control: an ordinary already-in-sync target is still recorded: {written}"
        );
        assert!(
            state.get(linked.to_str().unwrap()).is_none(),
            "a target selfie never wrote to was recorded as deployed: {written}"
        );
    }

    // The routine path, and the reason a refusal beats replacing the link.
    //
    // `RepoChanged` routes to `DeployDecision::Deploy` with no conflict and no
    // `--yes`, so this is the ordinary apply after any edit to a repository file
    // — not a rare case. Replacing the link here would silently discard it and
    // orphan its destination on the first apply after any edit.
    #[tokio::test]
    async fn a_symlinked_target_is_refused_on_a_routine_repo_update() {
        let dirs = TestDirs::new();
        repo_source(&dirs, "myapp/config.toml", "V1");
        let target = dirs.target_dir.join("config.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        // Deploy to a plain file first, then migrate it to a link — the stow-style
        // layout a user adopts after using selfie — and edit the repository file: the
        // ordinary apply after any edit.
        let first = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        assert_eq!(
            deploy_counts(&first),
            (1, 0, 0, 0),
            "the fixture depends on this apply really writing: {first:?}"
        );
        let destination = dirs.target_dir.join("destination");
        std::fs::rename(&target, &destination).unwrap();
        std::os::unix::fs::symlink(&destination, &target).unwrap();
        repo_source(&dirs, "myapp/config.toml", "V2");

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "V1",
            "the link's destination must not be written through"
        );
        assert!(is_symlink(&target), "the link itself must be left in place");
        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("is a symlink")
                    && w.contains(&destination.display().to_string())),
            "the refusal must name where the link points: {warnings:?}"
        );
        assert_eq!(
            refusals(&events),
            vec![(Condition::Symlink, Location::Target)]
        );
        assert_eq!(
            deploy_counts(&events),
            (0, 0, 0, 1),
            "a refusal is counted as refused, not as a deploy"
        );
    }

    // A dangling link is refused too, and its destination is not created.
    //
    // A following look at the target sees nothing there, which would decide a
    // deploy with no conflict, and a following write would create the file at
    // whatever path the link names. Nothing after the inspection shows the
    // difference, so the refusal is asserted along with the missing destination.
    #[tokio::test]
    async fn a_dangling_symlinked_target_does_not_create_its_destination() {
        let dirs = TestDirs::new();
        repo_source(&dirs, "myapp/config.toml", "REPO");
        let never_created = dirs.target_dir.join("never-created");
        let target = dirs.target_dir.join("config.toml");
        std::os::unix::fs::symlink(&never_created, &target).unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert!(
            !never_created.exists(),
            "the link's destination was created"
        );
        assert!(is_symlink(&target));
        assert_eq!(deploy_counts(&events), (0, 0, 0, 1));
    }

    // `--yes` resolves a conflict; it does not authorize writing through a link.
    //
    // The two are independent decisions, and the flag speaks only to the first.
    #[tokio::test]
    async fn auto_accept_does_not_override_the_refusal() {
        let dirs = TestDirs::new();
        repo_source(&dirs, "myapp/config.toml", "REPO");
        let destination = dirs.target_dir.join("destination");
        std::fs::write(&destination, "USER EDITED").unwrap();
        let target = dirs.target_dir.join("config.toml");
        std::os::unix::fs::symlink(&destination, &target).unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let options = ApplyOptions {
            auto_accept: true,
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "USER EDITED"
        );
        assert!(is_symlink(&target));
        assert_eq!(deploy_counts(&events), (0, 0, 0, 1));
    }

    // A preview must report the refusal, not promise a deploy that will not happen.
    //
    // The same ordering rule the secret path already follows: checks that a real
    // apply would refuse on come before the dry-run short-circuit, so a preview
    // describes the run you are about to perform rather than a different one.
    #[tokio::test]
    async fn a_dry_run_reports_the_refusal_rather_than_previewing_a_deploy() {
        let dirs = TestDirs::new();
        repo_source(&dirs, "myapp/config.toml", "V1");
        let target = dirs.target_dir.join("config.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        // Same setup as the routine-update test: a tracked entry whose repository
        // file changed, which a preview would otherwise show as a deploy.
        let first = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        assert_eq!(
            deploy_counts(&first),
            (1, 0, 0, 0),
            "the fixture depends on this apply really writing: {first:?}"
        );
        let destination = dirs.target_dir.join("destination");
        std::fs::rename(&target, &destination).unwrap();
        std::os::unix::fs::symlink(&destination, &target).unwrap();
        repo_source(&dirs, "myapp/config.toml", "V2");

        let options = ApplyOptions {
            dry_run: true,
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("is a symlink")),
            "a dry run must say the entry would be refused: {warnings:?}"
        );
        assert!(
            !events.iter().any(
                |e| matches!(e, PackageEvent::DotfileSkipped { reason, .. } if *reason == SkipReason::DryRun)
            ),
            "the entry must not also be previewed as a deploy: {events:?}"
        );
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "V1");
    }

    // The user is never asked a question whose answer cannot be honored.
    //
    // The refusal for a symlinked target is settled before the resolver is
    // consulted, so a prompt that could not be honored either way never happens.
    #[tokio::test]
    async fn a_conflicting_symlinked_target_is_refused_without_prompting() {
        use selfie::dotfile_service::port::{ConflictDetail, ConflictResolution, ConflictResolver};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct RecordsBeingAsked(Arc<AtomicBool>);
        impl ConflictResolver for RecordsBeingAsked {
            fn resolve(&self, _target: &str, _detail: ConflictDetail<'_>) -> ConflictResolution {
                self.0.store(true, Ordering::SeqCst);
                ConflictResolution::Accept
            }
        }

        let dirs = TestDirs::new();
        repo_source(&dirs, "myapp/config.toml", "REPO");
        let destination = dirs.target_dir.join("destination");
        std::fs::write(&destination, "USER EDITED").unwrap();
        let target = dirs.target_dir.join("config.toml");
        std::os::unix::fs::symlink(&destination, &target).unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let asked = Arc::new(AtomicBool::new(false));
        let options = ApplyOptions {
            conflict_resolver: Some(Arc::new(RecordsBeingAsked(Arc::clone(&asked)))),
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        assert!(
            !asked.load(Ordering::SeqCst),
            "the resolver was asked to settle a conflict that would be refused anyway"
        );
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "USER EDITED"
        );
        assert!(is_symlink(&target));
        // Counted as refused, NOT as a conflict, though the content differs and the
        // entry would otherwise have been one. A conflict is a question for the
        // user; this one is already settled, so it is not asked. Asserted so the
        // bucket cannot move back without someone deciding to.
        //
        // Not `skipped` either, since selfie-c28: an entry selfie declined to write
        // is not one there was nothing to do for.
        assert_eq!(
            deploy_counts(&events),
            (0, 0, 0, 1),
            "a refused entry is counted as refused: not a conflict, and not a skip"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileConflict { .. })),
            "no conflict should be reported for a refused entry: {events:?}"
        );
    }

    // The writer refuses on its own, with the hoisted check taken out of the way.
    //
    // This is the TOCTOU defense, and the half of the fix nothing else observes:
    // with `classify_entry`'s check in place, reverting `perform_deploy` to a
    // following write fails no other test in the workspace. Without this test a
    // reader can find the writer redundant, delete it, and see a green suite.
    //
    // Blinding `symlink_refusal` reproduces the race deterministically.
    // `auto_accept` is load-bearing: without it a differing target takes the
    // conflict branch and never reaches `perform_deploy`.
    #[tokio::test]
    async fn the_writer_refuses_even_when_the_check_is_blinded() {
        use selfie::config::SelfieConfigBuilder;
        use selfie::dotfile_service::service::DotfileServiceImpl;
        use selfie::fs::{FileSystem, FileSystemError, RealFileSystem, TargetPath};
        use selfie::package::repository::YamlPackageRepository;
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // `RealFileSystem` with the symlink *report* suppressed and nothing else
        // changed — an attacker who wins the race between the check and the write.
        //
        // Counts writes so the test can prove the writer was actually reached.
        // Without that, a refactor that detects the link by some route other than
        // `symlink_refusal` would leave this decorator blinding nothing, the test
        // would pass having exercised none of what it is named for, and the
        // writer's own symlink check would become deletable again — the exact
        // hole this guards.
        #[derive(Clone, Debug)]
        struct BlindToSymlinks(RealFileSystem, Arc<AtomicUsize>);

        impl FileSystem for BlindToSymlinks {
            fn open_for_read_refusal(
                &self,
                path: &selfie::fs::TargetPath,
            ) -> Option<selfie::fs::OpenRefusal> {
                self.0.open_for_read_refusal(path)
            }

            fn access_refusal(
                &self,
                directory: &std::path::Path,
            ) -> Option<selfie::fs::FileSystemError> {
                self.0.access_refusal(directory)
            }

            fn can_search(&self, directory: &std::path::Path) -> bool {
                self.0.can_search(directory)
            }

            // Delegated: this decorator blinds the symlink check only.
            fn directory_state(&self, path: &std::path::Path) -> selfie::fs::DirectoryState {
                self.0.directory_state(path)
            }

            fn symlink_refusal(&self, _path: &TargetPath) -> Option<FileSystemError> {
                None
            }

            // Deliberately **not** blinded: this decorator blinds one check, the
            // symlink one, so that the writer's own symlink check is the only
            // thing left to refuse. Blinding the irregular check too would widen what
            // this test claims to cover and hide a real regression in it.
            fn irregular_target_refusal(&self, path: &TargetPath) -> Option<FileSystemError> {
                self.0.irregular_target_refusal(path)
            }

            fn read_file(&self, path: &Path) -> Result<String, FileSystemError> {
                self.0.read_file(path)
            }

            fn read_repository_file(
                &self,
                path: &Path,
            ) -> Result<selfie::fs::RepositoryText, selfie::fs::RepositoryRead> {
                self.0.read_repository_file(path)
            }
            // Follows, as a link planted between the read and the write is never
            // seen by the read: the race this test stands for runs past both looks.
            fn read_file_no_follow(
                &self,
                path: &TargetPath,
            ) -> Result<selfie::fs::TargetRead, FileSystemError> {
                use std::io::Read as _;
                use std::os::unix::fs::PermissionsExt as _;

                let read = || -> std::io::Result<selfie::fs::TargetRead> {
                    let mut file = std::fs::File::open(path.path())?;
                    let mode = file.metadata()?.permissions().mode();
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes)?;
                    Ok(selfie::fs::TargetRead::Bytes {
                        bytes,
                        execute: selfie::fs::ExecuteBits::of_mode(mode),
                        access: selfie::fs::TargetAccess::of_mode(mode),
                    })
                };
                read().map_err(|e| FileSystemError::IoError(e.into()))
            }
            fn write_file_private_executable(
                &self,
                path: &TargetPath,
                data: &[u8],
                if_present: selfie::fs::IfPresent,
                execute: selfie::fs::OwnerExecute,
            ) -> Result<selfie::fs::Placed, FileSystemError> {
                self.0
                    .write_file_private_executable(path, data, if_present, execute)
            }
            fn write_file_no_follow_executable(
                &self,
                path: &TargetPath,
                data: &[u8],
                if_present: selfie::fs::IfPresent,
                execute: selfie::fs::ExecuteBits,
            ) -> Result<selfie::fs::Placed, FileSystemError> {
                self.1.fetch_add(1, Ordering::SeqCst);
                self.0
                    .write_file_no_follow_executable(path, data, if_present, execute)
            }
            fn execute_bits(&self, path: &std::path::Path) -> selfie::fs::ExecuteBits {
                self.0.execute_bits(path)
            }
            fn is_owner_only(&self, path: &TargetPath) -> Result<bool, FileSystemError> {
                self.0.is_owner_only(path)
            }
            fn remove_file(&self, path: &Path) -> Result<(), FileSystemError> {
                self.0.remove_file(path)
            }
            fn remove_file_if_holding(
                &self,
                path: &TargetPath,
                expected: &[u8],
            ) -> Result<selfie::fs::Removal, FileSystemError> {
                self.0.remove_file_if_holding(path, expected)
            }
            fn path_exists(&self, path: &Path) -> bool {
                self.0.path_exists(path)
            }
            fn is_symlink(&self, path: &Path) -> bool {
                self.0.is_symlink(path)
            }
            fn expand_path(&self, path: &Path) -> Result<PathBuf, FileSystemError> {
                self.0.expand_path(path)
            }
            fn list_directory(&self, path: &Path) -> Result<Vec<PathBuf>, FileSystemError> {
                self.0.list_directory(path)
            }
            fn canonicalize(&self, path: &Path) -> Result<PathBuf, FileSystemError> {
                self.0.canonicalize(path)
            }
            fn identity(
                &self,
                path: &std::path::Path,
            ) -> Result<selfie::fs::FileIdentity, FileSystemError> {
                self.0.identity(path)
            }
            fn config_dir(&self) -> Result<PathBuf, FileSystemError> {
                self.0.config_dir()
            }
        }

        let dirs = TestDirs::new();
        repo_source(&dirs, "myapp/config.toml", "ATTACKER_PAYLOAD");
        let destination = dirs.target_dir.join("destination");
        std::fs::write(&destination, "ORIGINAL").unwrap();
        let target = dirs.target_dir.join("config.toml");
        std::os::unix::fs::symlink(&destination, &target).unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(&dirs.package_dir)
            .dotfiles_directory(dirs.dotfiles_dir.clone())
            .state_directory(dirs.state_dir.clone())
            .build();
        let repo = YamlPackageRepository::new(
            RealFileSystem,
            config.package_directory().clone(),
            SpecOrigin::PackageDirectory,
        );
        let writes = Arc::new(AtomicUsize::new(0));
        let dotfiles_repo = YamlPackageRepository::new(
            RealFileSystem,
            config.dotfiles_directory(),
            SpecOrigin::DotfilesDirectory,
        );
        let service = DotfileServiceImpl::new(
            repo,
            dotfiles_repo,
            BlindToSymlinks(RealFileSystem, Arc::clone(&writes)),
            FakeCommandRunner::new(),
            config,
            CancellationToken::new(),
            SudoPolicy::new(RunningAs(Elevation::Unprivileged)),
        );

        let options = ApplyOptions {
            // Without this the entry is a conflict and never reaches the write.
            auto_accept: true,
            ..Default::default()
        };
        let events = collect_events(service.apply_all(options).await).await;

        // The control. Everything below is about what the writer did, so the test
        // has to establish that the writer ran at all — otherwise a green result
        // could mean the refusal came from somewhere else entirely.
        assert!(
            writes.load(Ordering::SeqCst) > 0,
            "the write site was never reached, so this test proved nothing about it"
        );
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "ORIGINAL",
            "the writer let the content through to the link's destination"
        );
        assert!(is_symlink(&target));
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("is a symlink")),
            "the writer's own refusal must still be reported: {warnings:?}"
        );
        // Refused as the link it is, the condition the guard would have named.
        assert_eq!(
            refusals(&events),
            vec![(Condition::Symlink, Location::Target)]
        );
        assert_eq!(deploy_counts(&events), (0, 0, 0, 1));
    }

    // An ordinary target is unaffected by any of the above.
    #[tokio::test]
    async fn an_ordinary_target_still_deploys() {
        let dirs = TestDirs::new();
        repo_source(&dirs, "myapp/config.toml", "REPO");
        let target = dirs.target_dir.join("config.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "REPO");
        assert_eq!(deploy_counts(&events), (1, 0, 0, 0));
    }

    // The deploy state file names every path selfie manages here, so it must not
    // be readable by anyone but its owner.
    #[tokio::test]
    async fn the_deploy_state_file_is_owner_only() {
        let dirs = TestDirs::new();
        repo_source(&dirs, "myapp/config.toml", "REPO");
        let target = dirs.target_dir.join("config.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let _ = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        // The control says what an ordinary write produces in this environment.
        // Under a umask of 077 an owner-only assertion passes whatever the code
        // does, so without this the test could be green while proving nothing.
        let control = dirs.state_dir.join("control");
        std::fs::write(&control, b"x").unwrap();
        let control_mode = std::fs::metadata(&control).unwrap().permissions().mode();
        if control_mode & 0o077 == 0 {
            let message = "the ambient umask makes ordinary writes owner-only, so this \
                           cannot tell an owner-only write from a default one";
            assert!(
                std::env::var_os("CI").is_none(),
                "the_deploy_state_file_is_owner_only: {message}"
            );
            eprintln!("SKIP the_deploy_state_file_is_owner_only: {message}");
            return;
        }

        let state_file = dirs.state_dir.join("deploy-state.yml");
        let mode = std::fs::metadata(&state_file).unwrap().permissions().mode();
        // `& 0o077`, not `& 0o007`: group-readable exposes the map to exactly the
        // people it is being kept from on a shared machine.
        assert_eq!(
            mode & 0o077,
            0,
            "group/other bits set on the deploy state file: {:04o}",
            mode & 0o777
        );
    }

    // A state file left world-readable by an earlier version is corrected.
    #[tokio::test]
    async fn an_existing_world_readable_state_file_is_tightened() {
        let dirs = TestDirs::new();
        repo_source(&dirs, "myapp/config.toml", "REPO");
        let target = dirs.target_dir.join("config.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );
        let state_file = dirs.state_dir.join("deploy-state.yml");
        std::fs::write(&state_file, "deployed: {}\n").unwrap();
        std::fs::set_permissions(&state_file, std::fs::Permissions::from_mode(0o644)).unwrap();

        let _ = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        // An implementation that opened the existing file and truncated it would
        // leave the old mode in place, since a creation mode applies only when the
        // file is created.
        let mode = std::fs::metadata(&state_file).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o077,
            0,
            "a pre-existing state file kept its permissive mode: {:04o}",
            mode & 0o777
        );
    }
}

// Consequences of expanding a target without canonicalizing it.
//
// These are behavior changes rather than fixes, asserted so they are deliberate
// and visible rather than discovered later.
mod target_expansion {
    use selfie::fs::{RealFileSystem, expand_target_path};
    use tempfile::TempDir;

    // The final component is never resolved, which is what lets the writers see a
    // symlink at all. See `expand_target_path`'s documentation.
    #[test]
    fn a_symlinked_target_keeps_its_own_path() {
        let temp = TempDir::new().unwrap();
        let destination = temp.path().join("destination");
        std::fs::write(&destination, "x").unwrap();
        let target = temp.path().join("link");
        std::os::unix::fs::symlink(&destination, &target).unwrap();

        let expanded = expand_target_path(&RealFileSystem, target.to_str().unwrap());

        assert_eq!(
            expanded.path(),
            target,
            "the target was resolved to its destination"
        );
    }

    // Two spellings of one file that differ through a symlinked directory no
    // longer compare equal.
    //
    // Duplicate detection in `dotfiles track` compares expanded paths, so it
    // misses this case. Recorded because it is what tempts someone into putting
    // `expand_path` back, which would reopen selfie-4m9. Fix it by comparing
    // differently, not by resolving here.
    #[test]
    fn paths_differing_through_a_symlinked_directory_no_longer_match() {
        let temp = TempDir::new().unwrap();
        let real = temp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let linked = temp.path().join("linked");
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        std::fs::write(real.join("config"), "x").unwrap();

        let via_link = expand_target_path(&RealFileSystem, linked.join("config").to_str().unwrap());
        let via_real = expand_target_path(&RealFileSystem, real.join("config").to_str().unwrap());

        assert_ne!(via_link, via_real);
    }
}

// What `dotfiles drift` and `dotfiles track` say about a symlinked target, and
// what the lexical containment guard does not say about a symlinked source.
//
// `apply` refuses to write through a symlinked target (selfie-4m9). These cover
// the other two commands and the guard's documented limit. Unix-only:
// `MockFileSystem` has no filesystem behind it, so none of this is observable
// through it. Everything runs inside a `TempDir`.
mod symlink_consistency {
    use super::*;
    use std::path::Path;

    fn repo_source(dirs: &TestDirs, relative: &str, content: &str) {
        let path = dirs.package_dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn drift_types(events: &[PackageEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::DotfileDriftDetected { drift_type, .. } => {
                    Some(drift_type.to_string())
                }
                _ => None,
            })
            .collect()
    }

    fn symlink_warnings(events: &[PackageEvent]) -> Vec<String> {
        warning_messages(events)
            .into_iter()
            .filter(|w| w.contains("is a symlink"))
            .collect()
    }

    // A package whose one entry targets `target`, with `content` in the repository.
    fn package_targeting(dirs: &TestDirs, content: &str, target: &Path) {
        repo_source(dirs, "myapp/config.toml", content);
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );
    }

    // Deploy normally, then migrate the target to a stow-style link: move the
    // deployed file aside and symlink to it. Leaves the recorded deploy state
    // matching the link's destination exactly, which is the state a user reaches by
    // adopting a symlink layout after using selfie.
    async fn deploy_then_link_aside(dirs: &TestDirs, target: &Path) -> PathBuf {
        collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let destination = dirs.target_dir.join("destination");
        std::fs::rename(target, &destination).unwrap();
        std::os::unix::fs::symlink(&destination, target).unwrap();
        destination
    }

    // ── drift ───────────────────────────────────────────────────────────────

    // Drift asks the same guard apply asks, before it reads, so a symlinked target
    // is a refusal rather than a drift type computed from the link's destination.
    // Refused and not examined: counted, and left out of the total, so the check does
    // not claim to have compared a file it never read.

    // D1. Tracked, and the repository edited since: the case in selfie-qvwq's title.
    // Refused, not reported as `repo changed`, which no apply could ever clear.
    #[tokio::test]
    async fn drift_refuses_a_symlinked_target_instead_of_calling_it_drift() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_targeting(&dirs, "V1", &target);
        let destination = deploy_then_link_aside(&dirs, &target).await;
        repo_source(&dirs, "myapp/config.toml", "V2");

        let events = collect_events(dirs.service().check_drift().await).await;

        assert_eq!(drift_types(&events), Vec::<String>::new());
        let named = symlink_warnings(&events);
        assert_eq!(named.len(), 1, "expected one refusal, got {named:?}");
        assert!(
            named[0].contains(&*target.to_string_lossy())
                && named[0].contains(&*destination.to_string_lossy()),
            "the refusal must name both the target and where the link points: {named:?}"
        );
        assert_eq!(
            refusals(&events),
            vec![(Condition::Symlink, Location::Target)]
        );
        assert_eq!(
            drift_summary(&events),
            (0, 0, 1),
            "(drifted, total, refused)"
        );
    }

    // D2. Tracked and still matching: selfie-v7py. Apply refuses it on every run, so
    // drift must too, rather than staying silent over a record selfie can no longer
    // honor.
    #[tokio::test]
    async fn drift_refuses_a_tracked_target_that_became_a_symlink() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_targeting(&dirs, "V1", &target);
        deploy_then_link_aside(&dirs, &target).await;

        let events = collect_events(dirs.service().check_drift().await).await;

        assert_eq!(drift_types(&events), Vec::<String>::new());
        assert_eq!(
            symlink_warnings(&events).len(),
            1,
            "{:?}",
            warning_messages(&events)
        );
        assert_eq!(
            drift_summary(&events),
            (0, 0, 1),
            "(drifted, total, refused)"
        );
    }

    // D3. Never deployed, with differing and with matching content. Both refuse the
    // same way, because the content is never read, and apply agrees on both. The
    // matching case is the one a check gated on apply's decision would stay silent on.
    #[tokio::test]
    async fn drift_refuses_a_never_deployed_symlinked_target_whatever_it_holds() {
        for content in ["SOMETHING ELSE", "V1"] {
            let dirs = TestDirs::new();
            let destination = dirs.target_dir.join("destination");
            std::fs::write(&destination, content).unwrap();
            let target = dirs.target_dir.join("config.toml");
            std::os::unix::fs::symlink(&destination, &target).unwrap();
            package_targeting(&dirs, "V1", &target);

            let drift = collect_events(dirs.service().check_drift().await).await;
            let apply =
                collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

            assert_eq!(drift_types(&drift), Vec::<String>::new(), "{content}");
            assert_eq!(symlink_warnings(&drift).len(), 1, "{content}: {drift:?}");
            assert_eq!(drift_summary(&drift), (0, 0, 1), "{content}");
            assert_eq!(
                symlink_warnings(&apply).len(),
                1,
                "{content}: apply disagrees"
            );
        }
    }

    // D5. An escaping source is refused by the source check, which runs ahead of the
    // guard in drift as in apply, so what is at the target does not change the
    // counts, the warnings, or the exit code. This pins that the two runs agree, not
    // that their counts are right: drift keeps an escaping source in its total and
    // does not count it as refused, which is its own open question (selfie-ir68.14).
    #[tokio::test]
    async fn drift_refuses_an_escaping_source_the_same_way_whatever_is_at_the_target() {
        let mut summaries = Vec::new();
        for linked in [false, true] {
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("config.toml");
            if linked {
                let destination = dirs.target_dir.join("destination");
                std::fs::write(&destination, "V1").unwrap();
                std::os::unix::fs::symlink(&destination, &target).unwrap();
            } else {
                std::fs::write(&target, "V1").unwrap();
            }
            create_package_with_dotfiles(
                &dirs.package_dir,
                "myapp",
                &[("../../escape.toml", target.to_str().unwrap())],
            );

            let events = collect_events(dirs.service().check_drift().await).await;

            let warnings = warning_messages(&events);
            assert!(
                warnings.iter().any(|w| w.contains("source path escapes")),
                "linked: {linked}: {warnings:?}"
            );
            assert_eq!(
                symlink_warnings(&events),
                Vec::<String>::new(),
                "linked: {linked}"
            );
            summaries.push(drift_summary(&events));
        }
        assert_eq!(
            summaries[0], summaries[1],
            "the target changed drift's counts"
        );
    }

    // D4. Drift and apply describe the same refusal with the same sentence, because
    // they call the same `refusal_for`. A user who runs one then the other must
    // not have to work out whether two different messages mean the same thing.
    #[tokio::test]
    async fn drift_and_apply_word_the_refusal_identically() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_targeting(&dirs, "V1", &target);
        deploy_then_link_aside(&dirs, &target).await;
        repo_source(&dirs, "myapp/config.toml", "V2");

        let drift = collect_events(dirs.service().check_drift().await).await;
        let apply = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        let from_drift = symlink_warnings(&drift);
        let from_apply = symlink_warnings(&apply);
        assert_eq!(from_drift.len(), 1, "drift said nothing: {from_drift:?}");
        assert_eq!(from_apply.len(), 1, "apply said nothing: {from_apply:?}");
        assert_eq!(from_drift[0], from_apply[0]);
    }

    // ── track ───────────────────────────────────────────────────────────────

    // T1. Tracking a symlinked target is refused rather than recorded.
    //
    // There is no configuration in which tracking one does what the user asked:
    // apply refuses to write through it, so the entry is either permanently inert or
    // permanently broken. The refusal names the destination, because deciding what
    // to do about it needs to know where the link goes.
    #[tokio::test]
    async fn tracking_a_symlinked_target_is_refused() {
        let dirs = TestDirs::new();
        let destination = dirs.target_dir.join("real_config");
        std::fs::write(&destination, "content").unwrap();
        let target = dirs.target_dir.join("config.toml");
        std::os::unix::fs::symlink(&destination, &target).unwrap();

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "myapp",
            target.to_str().unwrap(),
        )
        .await;

        let message = failure_message(&events);
        assert!(
            message.contains("is a symlink") && message.contains(&*destination.to_string_lossy()),
            "the refusal must say symlink and name the destination: {message}"
        );
    }

    // T2. The refusal lands before every write, which is the part that matters.
    //
    // A refusal placed after any of the three writes could have copied the link's
    // destination into the dotfiles directory -- a file the user never named, and
    // one `selfie sync push` would commit -- written a spec, and recorded a deploy
    // state entry for a deployment that never happened. T1 cannot see any of that;
    // it only sees the verdict.
    #[tokio::test]
    async fn a_refused_track_writes_nothing() {
        let dirs = TestDirs::new();
        let destination = dirs.target_dir.join("real_config");
        std::fs::write(&destination, "NEVER COPIED ANYWHERE").unwrap();
        let target = dirs.target_dir.join("config.toml");
        std::os::unix::fs::symlink(&destination, &target).unwrap();

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "myapp",
            target.to_str().unwrap(),
        )
        .await;

        assert!(matches!(
            get_operation_result(&events).expect("no Completed event"),
            OperationResult::Failure(_)
        ));
        assert!(
            !dirs.dotfiles_dir.join("myapp/config.toml").exists(),
            "the link's destination was copied into the dotfiles directory"
        );
        assert!(
            !dirs.dotfiles_dir.join("myapp.yml").exists(),
            "a spec was written for an entry that cannot deploy"
        );
        assert!(
            !dirs.state_dir.join("deploy-state.yml").exists(),
            "deploy state was recorded for a deployment that never happened"
        );
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "NEVER COPIED ANYWHERE",
            "control: the destination itself must be untouched"
        );
    }

    // T3. A dangling link is refused as a symlink, not reported as a missing file.
    //
    // A following look answers "nothing there" for a path the user can see in their
    // own shell, so the symlink refusal has to come ahead of any look that follows.
    // This is the only fixture on which that order is observable.
    #[tokio::test]
    async fn tracking_a_dangling_symlink_says_symlink_not_missing() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        std::os::unix::fs::symlink(dirs.target_dir.join("never_created"), &target).unwrap();

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "myapp",
            target.to_str().unwrap(),
        )
        .await;

        let message = failure_message(&events);
        assert!(
            message.contains("is a symlink"),
            "a dangling link is still a link: {message}"
        );
        assert!(
            !message.contains("does not exist"),
            "the path the user typed does exist; calling it missing sends them \
             looking for the wrong problem: {message}"
        );
    }

    // T4. The other track handler refuses too.
    //
    // `track_for_package` is a separate function with its own copy of the read, the
    // write and the state record, so a fix applied to one handler leaves the other
    // exfiltrating the destination exactly as before.
    #[tokio::test]
    async fn tracking_a_symlinked_target_for_a_package_is_refused() {
        let dirs = TestDirs::new();
        std::fs::write(
            dirs.package_dir.join("myapp.yml"),
            "name: myapp\nenvironments:\n  test:\n    install: \"echo installed\"\n",
        )
        .unwrap();
        let destination = dirs.target_dir.join("real_config");
        std::fs::write(&destination, "NEVER COPIED ANYWHERE").unwrap();
        let target = dirs.target_dir.join("config.toml");
        std::os::unix::fs::symlink(&destination, &target).unwrap();

        let events = collect_events(
            dirs.service()
                .track_for_package("myapp", target.to_str().unwrap())
                .await,
        )
        .await;

        let message = failure_message(&events);
        assert!(
            message.contains("is a symlink"),
            "track_for_package accepted a symlinked target: {message}"
        );
        assert!(
            !dirs.package_dir.join("myapp/config.toml").exists(),
            "the link's destination was copied into the package directory"
        );
    }

    // ── the lexical containment guard (selfie-86o) ──────────────────────────

    // The containment guard is lexical, so a symlink inside the package directory
    // escapes it. Recorded as an executable fact rather than only as prose.
    //
    // **This test asserts a limitation and is meant to fail if the limitation is
    // removed.** Anyone making the guard symlink-aware should delete it together
    // with the `crate::paths::is_within` paragraph it pins.
    //
    // Both forms are covered because a symlinked **directory** puts the escape
    // off the final component: `symlink_metadata` on the full source path reports
    // a regular file, so a final-component guard would let it through.
    #[tokio::test]
    async fn a_symlinked_source_escapes_the_containment_guard() {
        // A symlinked file inside the package directory.
        {
            let dirs = TestDirs::new();
            let outside = dirs.state_dir.join("outside.txt");
            std::fs::write(&outside, "OUTSIDE THE PACKAGE DIRECTORY").unwrap();
            std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
            std::os::unix::fs::symlink(&outside, dirs.package_dir.join("myapp/config.toml"))
                .unwrap();
            let target = dirs.target_dir.join("config.toml");
            create_package_with_dotfiles(
                &dirs.package_dir,
                "myapp",
                &[("myapp/config.toml", target.to_str().unwrap())],
            );

            let events =
                collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

            assert!(
                warning_messages(&events).is_empty(),
                "the guard is lexical; if it started refusing this, update \
                 `is_within`'s documentation too: {:?}",
                warning_messages(&events)
            );
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                "OUTSIDE THE PACKAGE DIRECTORY"
            );
        }

        // A symlinked directory inside the package directory.
        {
            let dirs = TestDirs::new();
            let outside = dirs.state_dir.join("outside_dir");
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(
                outside.join("config.toml"),
                "OUTSIDE VIA A LINKED DIRECTORY",
            )
            .unwrap();
            std::os::unix::fs::symlink(&outside, dirs.package_dir.join("myapp")).unwrap();
            let target = dirs.target_dir.join("config.toml");
            create_package_with_dotfiles(
                &dirs.package_dir,
                "myapp",
                &[("myapp/config.toml", target.to_str().unwrap())],
            );

            assert!(
                !std::fs::symlink_metadata(dirs.package_dir.join("myapp/config.toml"))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "the source path's final component is a regular file, which is why \
                 checking only the final component would not catch this"
            );

            let events =
                collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

            assert!(
                warning_messages(&events).is_empty(),
                "{:?}",
                warning_messages(&events)
            );
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                "OUTSIDE VIA A LINKED DIRECTORY"
            );
        }
    }
}

// The one target rule, as each command applies it.
//
// Four beads: `spec validate` accepting what apply refuses (selfie-jlum), track
// accepting what apply refuses (selfie-q9t3), apply's refusal describing a rule
// the input satisfies (selfie-hkhb), and two entry-level refusals returning
// different outcomes (selfie-m5dv). `deploy_target` is the reconciled rule.
//
// Unix-only because everything runs against a real filesystem in a `TempDir`.
// Nothing creates a CWD-relative fixture -- a relative target is refused before
// anything stats it, which is the property under test.
mod target_rule {
    use super::*;

    // A package with one entry whose source exists, so an error can only come
    // from the target.
    fn package_targeting(dirs: &TestDirs, target: &str) {
        let source = dirs.package_dir.join("myapp/config.toml");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(source, "content").unwrap();
        create_package_with_dotfiles(&dirs.package_dir, "myapp", &[("myapp/config.toml", target)]);
    }

    // selfie-q9t3: track had no absoluteness guard, so a relative target resolved
    // against the process working directory, was recorded, and was refused by
    // every later apply.
    //
    // Deleting the guard makes this fail with "Target file does not exist", so
    // the negative assertion discriminates rather than passing vacuously.
    //
    // It does not prove the guard's position relative to `symlink_refusal`, which
    // returns `None` for any path that does not exist. The guard sits ahead on
    // argument, not because a test holds it there.
    #[tokio::test]
    async fn tracking_a_relative_target_is_refused() {
        let dirs = TestDirs::new();

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "myapp",
            "relative/config.toml",
        )
        .await;

        let message = failure_message(&events);
        assert!(
            message.contains("is not absolute"),
            "the refusal must name the rule: {message}"
        );
        assert!(
            !message.contains("does not exist"),
            "reporting a missing file sends the user looking for the wrong problem: {message}"
        );
    }

    // The refusal lands before every write, as the symlink refusal does.
    //
    // **This test did not fail under any mutation run against it** -- moving the
    // guard below the writes, deleting it, and moving it below `symlink_refusal`
    // all left it green. The fixture is why: a relative target does not exist, so
    // `path_exists` returns early and nothing is written either way.
    //
    // Kept as documentation rather than enforcement: it names the spec, source
    // copy and deploy-state record a refusal must not leave behind. Do not read
    // it as proof that it does not.
    #[tokio::test]
    async fn a_refused_relative_track_writes_nothing() {
        let dirs = TestDirs::new();

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "myapp",
            "relative/config.toml",
        )
        .await;

        assert!(matches!(
            get_operation_result(&events).expect("no Completed event"),
            OperationResult::Failure(_)
        ));
        assert!(
            !dirs.dotfiles_dir.join("myapp/config.toml").exists(),
            "a source file was copied for an entry that cannot deploy"
        );
        assert!(
            !dirs.dotfiles_dir.join("myapp.yml").exists(),
            "a spec was written for an entry that cannot deploy"
        );
        assert!(
            !dirs.state_dir.join("deploy-state.yml").exists(),
            "deploy state was recorded for a deployment that never happened"
        );
    }

    // The diagnostic for `~user/…` must not restate the absoluteness rule, for a
    // path that visibly starts with `~`.
    #[tokio::test]
    async fn tracking_a_named_user_target_is_refused() {
        let dirs = TestDirs::new();

        let events =
            track_events(&dirs.service_with_dotfiles(), "myapp", "~alice/config.toml").await;

        let message = failure_message(&events);
        assert!(
            message.contains("~user"),
            "the refusal must name the unsupported form: {message}"
        );
        assert!(
            !message.contains("does not exist"),
            "the path the user typed is not the problem: {message}"
        );
    }

    // The other track handler is a separate copy of the read, the write and the
    // state record, so a fix applied to one leaves the other recording entries
    // that can never deploy.
    #[tokio::test]
    async fn tracking_a_relative_target_for_a_package_is_refused() {
        let dirs = TestDirs::new();
        std::fs::write(
            dirs.package_dir.join("myapp.yml"),
            "name: myapp\nenvironments:\n  test:\n    install: \"echo installed\"\n",
        )
        .unwrap();

        let events = collect_events(
            dirs.service()
                .track_for_package("myapp", "relative/config.toml")
                .await,
        )
        .await;

        let message = failure_message(&events);
        assert!(
            message.contains("is not absolute"),
            "track_for_package accepted a relative target: {message}"
        );
    }

    // The target guard sits ahead of the already-tracked short-circuit, so an
    // entry the rule refuses is not reported as tracked.
    //
    // Without this the short-circuit answers first and the command succeeds,
    // telling the user selfie is managing a target no apply will ever deploy.
    #[tokio::test]
    async fn tracking_an_already_recorded_bad_target_is_still_refused() {
        let dirs = TestDirs::new();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", "~alice/config.toml")],
        );

        let events = collect_events(
            dirs.service()
                .track_for_package("myapp", "~alice/config.toml")
                .await,
        )
        .await;

        let message = failure_message(&events);
        assert!(
            message.contains("~user"),
            "an already-recorded entry that cannot deploy must not be reported as tracked: \
             {message}"
        );
    }

    // selfie-m5dv: a relative target skipped while an escaping template aborted,
    // though neither ran a command, and the documentation described the
    // opposite.
    //
    // Two entries, the refused one first, because the counters cannot tell these
    // two apart on their own: `Skipped` and `Failed` differ in *which* bucket
    // they increment, but this test is about `stop_on_error`, and what
    // distinguishes an aborted run from a continued one is whether the second
    // entry is reached at all. A one-entry package has no second entry, so it
    // would pass whether the run stopped or carried on.
    #[tokio::test]
    async fn a_refused_target_stops_the_run_like_an_escaping_template_does() {
        async fn run(stop_on_error: bool) -> (Vec<PackageEvent>, PathBuf, TestDirs) {
            let dirs = TestDirs::new().stopping_on_error(stop_on_error);
            let second = dirs.target_dir.join("second-credentials");
            let yaml = format!(
                "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                 - command: \"op read first\"\n    target: \"relative/credentials\"\n  \
                 - command: \"op read second\"\n    target: \"{}\"\n",
                second.display()
            );
            std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

            let runner = FakeCommandRunner::new()
                .succeeding("op read first", b"FIRST")
                .succeeding("op read second", b"SECOND");
            let service = dirs.service_with_runner(runner);
            let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;
            (events, second, dirs)
        }

        let (events, second, _dirs) = run(true).await;
        assert!(
            matches!(
                get_operation_result(&events).expect("no Completed event"),
                OperationResult::Failure(_)
            ),
            "a refused entry must end the run under stop_on_error, got: {:?}",
            get_operation_result(&events)
        );
        assert!(
            !second.exists(),
            "the run continued past a refusal it should have stopped on"
        );

        // The control. Without a second, deployable entry this asserts nothing:
        // "the run did not stop" reads identically whether the first entry was
        // Skipped or Failed.
        let (events, second, _dirs) = run(false).await;
        assert!(
            second.exists(),
            "stop_on_error: false must still reach the second entry, got: {events:?}"
        );
    }

    // Drift refuses in apply's words, so one spec defect does not read as two
    // problems depending on which command found it.
    #[tokio::test]
    async fn drift_refuses_a_target_in_applies_words() {
        let dirs = TestDirs::new();
        package_targeting(&dirs, "~alice/config.toml");

        let applied = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let drifted = collect_events(dirs.service().check_drift().await).await;

        let refusal = |events: &[PackageEvent]| {
            warning_messages(events)
                .into_iter()
                .find(|w| w.contains("~user"))
                .unwrap_or_else(|| panic!("no target refusal in {events:?}"))
        };

        assert_eq!(refusal(&applied), refusal(&drifted));
    }
}

// What every command does with a deploy-state file it cannot use.
//
// `load_deploy_state`'s own branches are covered at the unit layer in
// `dotfile_service::state_file`. What these add is the wiring: each caller
// decides separately whether to refuse or to warn, so one observing test per
// call site, each asserting what the command left on disk as well as what it
// said.
mod deploy_state_diagnostics {
    use super::*;

    const CORRUPT: &[u8] = b"{{{{not valid yaml!!! garbage $$$";

    // Everything a run said about the state file: the warnings, and the
    // failure a refusing command ends with.
    fn state_reports(events: &[PackageEvent]) -> Vec<String> {
        let failure = match get_operation_result(events) {
            Some(OperationResult::Failure(failure)) => Some(failure.to_string()),
            _ => None,
        };
        warning_messages(events)
            .into_iter()
            .chain(failure)
            .filter(|report| report.contains("deploy-state.yml"))
            .collect()
    }

    fn state_file(dirs: &TestDirs) -> PathBuf {
        dirs.state_dir.join("deploy-state.yml")
    }

    fn write_state_file(dirs: &TestDirs, contents: &[u8]) {
        std::fs::write(state_file(dirs), contents).unwrap();
    }

    fn corrupt_the_state_file(dirs: &TestDirs) {
        write_state_file(dirs, CORRUPT);
    }

    fn a_package_with_one_dotfile(dirs: &TestDirs) {
        let source_dir = dirs.package_dir.join("myapp");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("config.toml"), "key = \"value\"").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[(
                "myapp/config.toml",
                dirs.target_dir.join("config.toml").to_str().unwrap(),
            )],
        );
    }

    // A command that writes ended as a failure that names the parse problem and
    // the file, and the file is still what it was.
    #[track_caller]
    fn assert_refused_over_the_corrupt_file(dirs: &TestDirs, events: &[PackageEvent]) {
        let message = failure_message(events);
        assert!(
            message.contains("Cannot parse") && message.contains("deploy-state.yml"),
            "the refusal must say the file could not be parsed, and name it: {message}"
        );
        assert_eq!(
            std::fs::read(state_file(dirs)).unwrap(),
            CORRUPT,
            "the unusable state file was written over"
        );
    }

    // Call site 1 of 4: `handle_apply`, which refuses.
    #[tokio::test]
    async fn apply_refuses_a_corrupt_state_file() {
        let dirs = TestDirs::new();
        a_package_with_one_dotfile(&dirs);
        corrupt_the_state_file(&dirs);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_refused_over_the_corrupt_file(&dirs, &events);
        assert!(
            !dirs.target_dir.join("config.toml").exists(),
            "a dotfile was deployed by a run that could not record it"
        );
    }

    // Call site 2 of 4: `handle_check_drift`, which warns and carries on.
    //
    // The one command that only reads. It must still say what it ignored, and
    // it must leave the file exactly as it found it.
    #[tokio::test]
    async fn drift_warns_over_a_corrupt_state_file_and_writes_nothing() {
        let dirs = TestDirs::new();
        a_package_with_one_dotfile(&dirs);
        corrupt_the_state_file(&dirs);

        let events = collect_events(dirs.service().check_drift().await).await;

        let named = state_reports(&events);
        assert_eq!(
            named.len(),
            1,
            "expected one report naming the state file, got {:?}",
            warning_messages(&events)
        );
        assert!(
            named[0].contains("Cannot parse")
                && named[0].contains("continuing as though nothing had been deployed"),
            "drift must say the file could not be parsed and that it carried on: {named:?}"
        );
        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "drift must not refuse: {events:?}"
        );
        assert_eq!(
            std::fs::read(state_file(&dirs)).unwrap(),
            CORRUPT,
            "drift wrote the state file"
        );
    }

    // Call site 3 of 4: `handle_track_standalone`, which refuses before it
    // copies anything. The three negatives are the copy, the spec, and the
    // state file itself.
    #[tokio::test]
    async fn track_standalone_refuses_a_corrupt_state_file_before_copying() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("starship.toml");
        std::fs::write(&target, "format = \"$all\"").unwrap();
        corrupt_the_state_file(&dirs);

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "starship",
            target.to_str().unwrap(),
        )
        .await;

        assert_refused_over_the_corrupt_file(&dirs, &events);
        assert!(
            !dirs.dotfiles_dir.join("starship/starship.toml").exists(),
            "the target was copied into the dotfiles directory by a run that could not record it"
        );
        assert!(
            !dirs.dotfiles_dir.join("starship.yml").exists(),
            "a spec was written by a run that could not record it"
        );
    }

    // Call site 4 of 4: `handle_track_for_package`, the same three negatives
    // against the package directory and the package's own spec.
    #[tokio::test]
    async fn track_for_package_refuses_a_corrupt_state_file_before_copying() {
        let dirs = TestDirs::new();
        let spec = dirs.package_dir.join("alacritty.yml");
        let spec_text =
            "name: alacritty\nenvironments:\n  test:\n    install: \"echo installed\"\n";
        std::fs::write(&spec, spec_text).unwrap();
        let target = dirs.target_dir.join("alacritty.toml");
        std::fs::write(&target, "[font]\nsize = 12").unwrap();
        corrupt_the_state_file(&dirs);

        let events = collect_events(
            dirs.service()
                .track_for_package("alacritty", target.to_str().unwrap())
                .await,
        )
        .await;

        assert_refused_over_the_corrupt_file(&dirs, &events);
        assert!(
            !dirs.package_dir.join("alacritty/alacritty.toml").exists(),
            "the target was copied beside the spec by a run that could not record it"
        );
        assert_eq!(
            std::fs::read_to_string(&spec).unwrap(),
            spec_text,
            "the spec was rewritten by a run that could not record it"
        );
    }

    // The report must carry none of the file by the time it reaches an event
    // or a result.
    //
    // **`Debug` is not a superset of what egresses, so do not read the sweep below
    // as a boundary guarantee.** This crate ships deliberately redacting `Debug`
    // impls, so state-file text arriving behind one would render redacted and the
    // sweep would pass. The real exits are the typed `message` of a warning and
    // the rendered failure, which is what `state_reports` collects.

    // The assertion that matches the egress is the one on the reports
    // themselves, and the fixture is a duplicated key -- the one class whose
    // text quotes the file.
    #[tokio::test]
    async fn no_event_carries_the_state_file_contents() {
        const MARKER: &str = "zzz-recon-marker/id_rsa.conf";

        let dirs = TestDirs::new();
        a_package_with_one_dotfile(&dirs);
        write_state_file(
            &dirs,
            format!(
                "deployed:\n  {MARKER}:\n    source: s\n    checksum: a\n    \
                 deployed_at: b\n  {MARKER}:\n    source: s\n    \
                 checksum: c\n    deployed_at: d\n"
            )
            .as_bytes(),
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        // Controls: the file really was parsed, the refusal really names it --
        // so scanning the failure below is not vacuous -- and it was reported as
        // a *duplicate key*, since the comment above is only true while that is
        // the class this fixture produces.
        let reports = state_reports(&events);
        assert_eq!(reports.len(), 1, "expected one report: {reports:?}");
        assert!(
            reports[0].contains("Cannot parse") && reports[0].contains("a key is listed twice"),
            "this fixture no longer produces the one class whose text quotes the \
             file, so it would pass against any implementation: {reports:?}"
        );
        assert!(
            failure_message(&events).contains("deploy-state.yml"),
            "the refusal must name the file, or scanning it proves nothing"
        );

        // The ones that match the egress: every warning and the failure, as the
        // fields the adapters read.
        for report in reports.iter().chain(warning_messages(&events).iter()) {
            assert!(
                !report.contains(MARKER),
                "a report carried the state file's contents: {report}"
            );
        }
        assert!(
            !failure_message(&events).contains(MARKER),
            "the failure carried the state file's contents"
        );

        // The cheap net over everything else, with the limits above understood.
        for event in &events {
            let rendered = format!("{event:?}");
            assert!(
                !rendered.contains(MARKER),
                "an event carried the state file's contents: {rendered}"
            );
        }
    }

    // The silence that must survive: a first run has no state file and says so
    // about nothing. A warning here would fire on every fresh machine.
    #[tokio::test]
    async fn a_first_run_reports_nothing_about_the_state_file() {
        let dirs = TestDirs::new();
        a_package_with_one_dotfile(&dirs);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            state_reports(&events),
            Vec::<String>::new(),
            "a first run must not report an absent state file"
        );
    }

    // A configured state directory that is not there is created by the run that
    // needs it, and the deploy is recorded in it. It is selfie's own directory
    // whether the user named the path or took the default, which is what ADR-0005
    // decision 8.2 settles.
    //
    // Refusing here cost a working apply: a user who set `state_directory` had
    // every dotfile command refuse until they created the directory by hand, and
    // the refusal named a setting rather than saying what to do with it.
    #[tokio::test]
    async fn a_configured_state_directory_that_is_not_there_is_created_by_the_run() {
        let dirs = TestDirs::new();
        a_package_with_one_dotfile(&dirs);
        std::fs::remove_dir(&dirs.state_dir).unwrap();

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 0, "events: {events:?}");
        assert!(
            dirs.target_dir.join("config.toml").exists(),
            "the dotfile must be deployed"
        );
        assert!(
            state_file(&dirs).exists(),
            "the deploy must be recorded, which is what the directory is for"
        );

        // The second run reads what the first wrote. A directory created but not
        // recorded into would leave drift reporting a first run forever.
        let events = collect_events(dirs.service().check_drift().await).await;
        let warnings = warning_messages(&events);
        assert!(
            !warnings.iter().any(|w| w.contains("state_directory")),
            "nothing is wrong with the state directory now: {warnings:?}"
        );
    }

    // What still refuses, and why the change above is a narrowing rather than a
    // removal: creating the directory is the remedy for nothing being there and no
    // remedy at all for a file in the way. Refused before the deploy, so the run
    // does not write dotfiles it cannot record.
    #[tokio::test]
    async fn a_file_where_the_state_directory_belongs_refuses_apply() {
        let dirs = TestDirs::new();
        a_package_with_one_dotfile(&dirs);
        std::fs::remove_dir(&dirs.state_dir).unwrap();
        std::fs::write(&dirs.state_dir, "not a directory").unwrap();

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        let message = failure_message(&events);
        assert!(
            message.contains(dirs.state_dir.to_str().unwrap())
                && message.contains("is a regular file"),
            "the refusal must name the path and what is there: {message}"
        );
        assert!(
            !dirs.target_dir.join("config.toml").exists(),
            "a dotfile was deployed by a run that could not record it"
        );
    }

    // A fifo at the state path is refused rather than opened. Opening a fifo to
    // read blocks until a writer arrives, so without the guard every dotfile
    // command hangs before doing any work; the deadline turns that hang into a
    // failure. Drift is exercised because it only reads, so the refusal cannot
    // be the save's.
    //
    // The run lives on a detached thread with its own runtime, and the test
    // waits on a channel with a deadline. `tokio::time::timeout` cannot do this:
    // the open blocks a runtime thread, and dropping the runtime joins that
    // thread, so a missing guard would hang the suite rather than fail the test.
    #[test]
    fn a_fifo_at_the_state_path_does_not_hang_drift() {
        let dirs = TestDirs::new();
        a_package_with_one_dotfile(&dirs);
        let status = std::process::Command::new("mkfifo")
            .arg(state_file(&dirs))
            .status()
            .expect("mkfifo runs");
        assert!(status.success(), "mkfifo failed to create the fixture");

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime for the drift check");
            let events = runtime
                .block_on(async { collect_events(dirs.service().check_drift().await).await });
            // Nothing listens once the deadline has passed; a failed send is
            // not this thread's problem.
            let _ = tx.send(events);
        });
        let events = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("drift hung on the fifo at the state path");

        let named = state_reports(&events);
        assert_eq!(
            named.len(),
            1,
            "expected one report: {:?}",
            warning_messages(&events)
        );
        assert!(
            named[0].contains("named pipe (fifo)"),
            "the report must say what sits at the path: {named:?}"
        );
    }

    // A file that exists and holds nothing is not a first run. Reading it as one
    // would make a state lost to an interrupted write look like a fresh machine,
    // and the next apply would re-prompt for every dotfile with no explanation.
    #[tokio::test]
    async fn an_empty_state_file_is_refused_not_read_as_a_first_run() {
        let dirs = TestDirs::new();
        a_package_with_one_dotfile(&dirs);
        write_state_file(&dirs, b"");

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        let message = failure_message(&events);
        assert!(
            message.contains("is empty") && message.contains("deploy-state.yml"),
            "the refusal must say the file is empty and name it: {message}"
        );
        assert!(
            !dirs.target_dir.join("config.toml").exists(),
            "a dotfile was deployed by a run that could not record it"
        );
        assert_eq!(
            std::fs::read(state_file(&dirs)).unwrap(),
            b"",
            "the empty state file was written over"
        );
    }

    // A state file that cannot be *read* is refused with a different sentence
    // from one that cannot be *parsed*, through the result and not just in
    // isolation.
    //
    // The unreadable file is a directory at the state file's path: `path_exists`
    // answers true and the read then fails, without depending on the runner's
    // privileges the way a `chmod 000` file would. The directory is a regular
    // file's absence rather than an irregular file, so the wording is the read's.
    #[tokio::test]
    async fn apply_refuses_an_unreadable_state_file() {
        let dirs = TestDirs::new();
        a_package_with_one_dotfile(&dirs);
        std::fs::create_dir(state_file(&dirs)).unwrap();

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        let message = failure_message(&events);
        assert!(
            message.contains("Cannot read deploy state") && message.contains("deploy-state.yml"),
            "the refusal must say the file could not be read, and name it: {message}"
        );
        assert!(
            state_file(&dirs).is_dir(),
            "the directory at the state path was replaced"
        );
        assert!(
            !dirs.target_dir.join("config.toml").exists(),
            "a dotfile was deployed by a run that could not record it"
        );
    }
}

// What `selfie apply` reports when it refuses.
//
// A refusal used to land in `skipped_count` beside "already in sync", so a
// caller — a script reading the exit code, or an assistant reading the MCP
// envelope — could not tell a run that deployed nothing from a run that had
// nothing to deploy (selfie-c28). These pin the buckets apart.
mod refusal_accounting {
    use super::*;

    // `(deployed, skipped, conflict, refused)`.
    fn counts(events: &[PackageEvent]) -> (usize, usize, usize, usize) {
        match get_operation_result(events).expect("no Completed event") {
            OperationResult::Success(OperationSuccess::DotfilesApplied {
                deployed_count,
                skipped_count,
                conflict_count,
                refused_count,
                ..
            }) => (
                *deployed_count,
                *skipped_count,
                *conflict_count,
                *refused_count,
            ),
            other => panic!("expected DotfilesApplied, got {other:?}"),
        }
    }

    fn steps(events: &[PackageEvent]) -> (usize, usize) {
        match get_operation_result(events).expect("no Completed event") {
            OperationResult::Success(OperationSuccess::DotfilesApplied {
                steps_completed, ..
            }) => (steps_completed.completed, steps_completed.total),
            other => panic!("expected DotfilesApplied, got {other:?}"),
        }
    }

    // The two buckets are told apart, on a fixture that varies along that axis
    // and nothing else.
    //
    // Both entries are repository files with an existing target; the only
    // difference is that one carries an unrecognized key and is therefore
    // refused. A fixture with only the refused entry would pass against an
    // implementation that renamed `skipped_count` to `refused_count` wholesale,
    // which is the change this test exists to reject.
    #[tokio::test]
    async fn a_refused_entry_is_counted_apart_from_an_in_sync_one() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/insync.toml"), "SAME").unwrap();

        let in_sync = dirs.target_dir.join("insync.toml");
        std::fs::write(&in_sync, "SAME").unwrap();
        let refused = dirs.target_dir.join("refused.toml");

        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"name: myapp
environments:
  test:
    install: "echo installed"
dotfiles:
  - source: "myapp/insync.toml"
    target: "{}"
  - source: "myapp/typo.toml"
    target: "{}"
    var: oops
"#,
                in_sync.display(),
                refused.display()
            ),
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(counts(&events), (0, 1, 0, 1));
        assert!(
            !refused.exists(),
            "the refused entry must not have been deployed"
        );
    }

    // A conflict the user accepted, which selfie then could not write.
    //
    // The accepted-conflict route to the write, as against a plain `Deploy`
    // decision, which `an_earlier_copy_survives_a_failed_overwrite` covers. Both
    // routes must count a failed write as refused. A readable, owner read-only target
    // reaches it: the target differs, so the entry is a `Conflict`; `auto_accept`
    // settles it; and the in-place write then fails with `EACCES`. An unreadable
    // target would not do, because it is refused before the decision.
    #[tokio::test]
    async fn a_write_that_fails_after_an_accepted_conflict_is_a_failure() {
        use std::os::unix::fs::PermissionsExt as _;

        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();

        // Owner read-only, in an owner read-only directory: an in-place open
        // for writing fails on the file, and a write-then-rename fails on the
        // directory, so the accepted write fails under either writer.
        let target = dirs.target_dir.join("config.toml");
        std::fs::write(&target, "TARGET").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&dirs.target_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let _restore = RestoreMode(dirs.target_dir.clone(), 0o755);
        // Root writes through the mode bits, so the write this test needs to
        // fail would succeed.
        if std::fs::OpenOptions::new()
            .write(true)
            .open(&target)
            .is_ok()
            || std::fs::File::create(dirs.target_dir.join("probe")).is_ok()
        {
            eprintln!(
                "SKIP a_write_that_fails_after_an_accepted_conflict_is_a_failure: running as root"
            );
            return;
        }

        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let options = ApplyOptions {
            auto_accept: true,
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        assert_eq!(
            counts(&events),
            (0, 0, 0, 0),
            "an accepted conflict that could not be written is not a skip"
        );
        // The target exists and differs, and the writer's error is a plain IO error,
        // which says nothing about what is at the target: a failed write, not a
        // refusal.
        assert_eq!(failures(&events), vec![EntryOperation::Write]);
        assert_eq!(failed_count(&events), 1);
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "TARGET",
            "the target must be left alone"
        );
    }

    // Every outcome is still a step.
    //
    // Moving refusals out of `skipped_count` shrinks the step total unless
    // `refused_count` is added back into it, and nothing else observes that
    // arithmetic. Without this, a run refusing two of three entries would
    // report `(1/1)`.
    #[tokio::test]
    async fn refused_entries_still_count_toward_the_step_total() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/deployed.toml"), "NEW").unwrap();
        std::fs::write(dirs.package_dir.join("myapp/insync.toml"), "SAME").unwrap();

        let deployed = dirs.target_dir.join("deployed.toml");
        let in_sync = dirs.target_dir.join("insync.toml");
        std::fs::write(&in_sync, "SAME").unwrap();
        let refused = dirs.target_dir.join("refused.toml");

        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"name: myapp
environments:
  test:
    install: "echo installed"
dotfiles:
  - source: "myapp/deployed.toml"
    target: "{}"
  - source: "myapp/insync.toml"
    target: "{}"
  - source: "myapp/typo.toml"
    target: "{}"
    var: oops
"#,
                deployed.display(),
                in_sync.display(),
                refused.display()
            ),
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(counts(&events), (1, 1, 0, 1));
        assert_eq!(
            steps(&events),
            (3, 3),
            "three entries were processed, so three steps happened"
        );
    }

    // A failed entry is an outcome too, so it is a step: one deployed, one in sync
    // and one whose write failed is (3/3), with the failure counted apart from the
    // refusals.
    #[tokio::test]
    async fn failed_entries_still_count_toward_the_step_total() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        for name in ["deployed.toml", "insync.toml", "locked.toml"] {
            std::fs::write(dirs.package_dir.join("myapp").join(name), "SAME").unwrap();
        }
        let in_sync = dirs.target_dir.join("insync.toml");
        std::fs::write(&in_sync, "SAME").unwrap();
        let locked = dirs.target_dir.join("locked");
        std::fs::create_dir(&locked).unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[
                (
                    "myapp/deployed.toml",
                    dirs.target_dir.join("deployed.toml").to_str().unwrap(),
                ),
                ("myapp/insync.toml", in_sync.to_str().unwrap()),
                (
                    "myapp/locked.toml",
                    locked.join("config.toml").to_str().unwrap(),
                ),
            ],
        );
        let Some(_restore) = made_unwritable(&locked) else {
            eprintln!(
                "SKIP failed_entries_still_count_toward_the_step_total: mode bits do not bite"
            );
            return;
        };

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(counts(&events), (1, 1, 0, 0));
        assert_eq!(failed_count(&events), 1, "{events:?}");
        assert_eq!(steps(&events), (3, 3), "three entries, three steps");
    }

    // `stop_on_error` stops on a failed entry as it does on a refused one, so a
    // second entry that would deploy does not.
    #[tokio::test]
    async fn stop_on_error_stops_on_a_failed_entry() {
        let dirs = TestDirs::new().stopping_on_error(true);
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/a.toml"), "A").unwrap();
        std::fs::write(dirs.package_dir.join("myapp/b.toml"), "B").unwrap();
        let locked = dirs.target_dir.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let later = dirs.target_dir.join("b.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[
                ("myapp/a.toml", locked.join("a.toml").to_str().unwrap()),
                ("myapp/b.toml", later.to_str().unwrap()),
            ],
        );
        let Some(_restore) = made_unwritable(&locked) else {
            eprintln!("SKIP stop_on_error_stops_on_a_failed_entry: mode bits do not bite");
            return;
        };

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(failures(&events), vec![EntryOperation::Write]);
        assert!(!later.exists(), "the run must stop before the second entry");
        assert!(
            failure_message(&events).contains("Stopped after failing to apply dotfile"),
            "{events:?}"
        );
    }

    // A run with nothing to refuse says so, and a run with a refusal says so.
    //
    // The control half matters: `had_refusals` returning `true` unconditionally
    // would satisfy every other test here.
    #[tokio::test]
    async fn had_refusals_answers_both_ways() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();
        let target = dirs.target_dir.join("config.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let clean = match get_operation_result(&events).unwrap() {
            OperationResult::Success(s) => s.had_refusals(),
            other => panic!("expected success, got {other:?}"),
        };
        assert!(!clean, "a clean deploy reports no refusals");

        // Same package, now with an entry that cannot be deployed.
        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"name: myapp
environments:
  test:
    install: "echo installed"
dotfiles:
  - source: "myapp/typo.toml"
    target: "{}"
    var: oops
"#,
                dirs.target_dir.join("other.toml").display()
            ),
        );
        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let refused = match get_operation_result(&events).unwrap() {
            OperationResult::Success(s) => s.had_refusals(),
            other => panic!("expected success, got {other:?}"),
        };
        assert!(refused, "a refusal is reported by the same predicate");
    }

    // `--dry-run` exits non-zero for a refusal it only previewed.
    //
    // A deliberate contract decision rather than a side effect: a preview whose
    // job is to say what `apply` would do must not report success for a run
    // that would refuse. The refusal fires on the dry-run path because it is
    // decided from the entry alone, before anything is written.
    #[tokio::test]
    async fn a_dry_run_reports_a_refusal_it_only_previewed() {
        let dirs = TestDirs::new();
        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"name: myapp
environments:
  test:
    install: "echo installed"
dotfiles:
  - source: "myapp/typo.toml"
    target: "{}"
    var: oops
"#,
                dirs.target_dir.join("config.toml").display()
            ),
        );

        let options = ApplyOptions {
            dry_run: true,
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        assert_eq!(counts(&events), (0, 0, 0, 1));
        match get_operation_result(&events).unwrap() {
            OperationResult::Success(s) => assert!(s.had_refusals()),
            other => panic!("expected success, got {other:?}"),
        }
    }
}

// A package file's top-level keys, and what `selfie apply` does about the ones a
// package does not accept.
//
// `_dotfiles:` as an anchor leaves the package no dotfiles, and a plain
// `configs:` does the same. Apply never runs validation, so it has to refuse
// them itself (selfie-g199, selfie-jt6m).
//
// Checking rereads the file, and one that parses can still fail that read. Apply
// refuses that file too, whatever it appears to have left to deploy: the key it
// may hide is what decides whether those entries are the right ones (selfie-5j5j).
mod top_level_key_refusals {
    use super::*;

    // Parses as a package, whose description is text, and not on the read the
    // key check makes, which gives serde-saphyr no type to read a `!!timestamp` value as.
    // The `dotfiles:` entry is what makes the refusal cost something visible:
    // an entry that would otherwise have deployed.
    fn package_that_cannot_be_re_read(dirs: &TestDirs, target: &std::path::Path) {
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();

        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"name: myapp
description: !!timestamp zz
dotfiles:
  - source: "myapp/config.toml"
    target: "{}"
environments:
  test:
    install: "echo installed"
"#,
                target.display()
            ),
        );
    }

    // selfie-ty9n, the same hazard one level down.
    //
    // `_dotfiles:` inside the environment being applied leaves that environment's
    // list empty, so `dotfiles_for_environment` falls back to the shared entry and
    // deploys the file this machine was meant to override -- reporting success.
    //
    // The shared target is asserted **absent**: this is what separates a refusal
    // from the old behavior, where the wrong file was written and the run exited
    // zero. Asserting only the warning would pass against a version that warned
    // and deployed anyway.
    #[tokio::test]
    async fn apply_refuses_an_environment_carrying_a_shadowing_key() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/shared.toml"), "SHARED").unwrap();
        let target = dirs.target_dir.join("config.toml");

        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"name: myapp
dotfiles:
  - source: "myapp/shared.toml"
    target: "{}"
environments:
  test:
    install: "echo installed"
    _dotfiles:
      - source: "myapp/work.toml"
        target: "{}"
"#,
                target.display(),
                target.display()
            ),
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 1);
        assert!(
            !target.exists(),
            "the shared entry was deployed over the override"
        );

        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("myapp") && w.contains("test") && w.contains("_dotfiles")),
            "the refusal must name the package, the environment and the key: {warnings:?}"
        );
    }

    // An environment this run does not apply cannot affect what it deploys, so a
    // typo there is not a reason to refuse.
    #[tokio::test]
    async fn apply_ignores_a_shadowing_key_in_another_environment() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/shared.toml"), "SHARED").unwrap();
        let target = dirs.target_dir.join("config.toml");

        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"name: myapp
dotfiles:
  - source: "myapp/shared.toml"
    target: "{}"
environments:
  test:
    install: "echo installed"
  other:
    install: "echo other"
    _dotfiles: []
"#,
                target.display()
            ),
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 0);
        assert!(target.exists(), "the shared entry should still deploy");
    }

    // Apply refuses the package and says why.
    //
    // The target must not exist afterwards: the entry under `_dotfiles:` is not
    // deployed, which is the pre-existing behavior — what changes is that
    // selfie now says so instead of reporting success.
    #[tokio::test]
    async fn apply_refuses_a_package_whose_dotfiles_key_is_shadowed() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();
        let target = dirs.target_dir.join("config.toml");

        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"name: myapp
environments:
  test:
    install: "echo installed"
_dotfiles:
  - source: "myapp/config.toml"
    target: "{}"
"#,
                target.display()
            ),
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 1);
        assert!(!target.exists(), "nothing should have been deployed");

        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("myapp")
                && w.contains("_dotfiles")
                && w.contains("cannot be told apart from a misspelling")),
            "the refusal must name the package and the key: {warnings:?}"
        );
    }

    // The documented top-level anchor still deploys.
    //
    // The control, and the reason the refusal is scoped to keys that shadow a
    // *package* field: `docs/package-files.md` documents `_target: &target …`,
    // and a check that refused every `_`-prefixed top-level key would pass the
    // test above and break every file using the documented pattern.
    #[tokio::test]
    async fn apply_deploys_a_package_using_the_documented_target_anchor() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();
        let target = dirs.target_dir.join("config.toml");

        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"_brew: &brew "echo installed"
_target: &target "{}"
name: myapp
environments:
  test:
    install: *brew
dotfiles:
  - source: "myapp/config.toml"
    target: *target
"#,
                target.display()
            ),
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 0, "{:?}", warning_messages(&events));
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "REPO",
            "the anchored target must still be deployed to"
        );
    }

    // Having entries to deploy does not make an unread top level safe. The key
    // it may hide is what decides whether those entries are the right ones: a
    // shadowed `environments:` costs the mapping, and the shared entry then
    // lands on the target an override was written for.
    #[tokio::test]
    async fn apply_refuses_a_file_it_cannot_re_read_even_with_dotfiles() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_that_cannot_be_re_read(&dirs, &target);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            refused_count(&events),
            1,
            "a top level nothing looked at is a refusal: {:?}",
            warning_messages(&events)
        );
        assert!(
            !target.exists(),
            "a refused package must deploy nothing, but '{}' was written",
            target.display()
        );

        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(
                |w| w.contains("refused package 'myapp'") && w.contains("cannot be ruled out")
            ),
            "the refusal must name the package and what could not be ruled out: {warnings:?}"
        );
    }

    // The harm the refusal exists for, which no count can show: the file carries
    // a shared entry, an override hidden behind `_environments:`, and a decoy
    // `environments:` that keeps every check keyed on that mapping quiet. Deployed,
    // the shared content lands on the override's own target.
    #[tokio::test]
    async fn apply_does_not_deploy_shared_content_over_a_hidden_override() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/shared.conf"), "SHARED").unwrap();
        std::fs::write(dirs.package_dir.join("myapp/work.conf"), "WORK").unwrap();
        let target = dirs.target_dir.join("config.toml");

        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"name: myapp
description: !!timestamp zz
dotfiles:
  - source: "myapp/shared.conf"
    target: "{0}"
_environments:
  test:
    dotfiles:
      - source: "myapp/work.conf"
        target: "{0}"
environments:
  test: {{ install: "echo installed" }}
"#,
                target.display()
            ),
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        // The harm first, so a regression reports the content that landed rather
        // than a count that only implies it.
        assert!(
            !target.exists(),
            "the shared entry must not deploy over the target the override names, but '{}' \
             contains {:?}",
            target.display(),
            std::fs::read_to_string(&target).ok()
        );
        assert_eq!(refused_count(&events), 1, "{:?}", warning_messages(&events));
    }

    // The same unread file with nothing left to deploy. Kept alongside the one
    // above so the pair pins that what a package appears to have to deploy does
    // not enter the decision: both are refused, and for the same reason.
    #[tokio::test]
    async fn apply_refuses_an_unchecked_file_that_would_deploy_nothing() {
        let dirs = TestDirs::new();

        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            r#"name: myapp
description: !!timestamp zz
environments:
  test:
    install: "echo installed"
"#,
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            refused_count(&events),
            1,
            "a package that deploys nothing and could not be checked is a refusal, not a quiet \
             skip: {:?}",
            warning_messages(&events)
        );

        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(
                |w| w.contains("refused package 'myapp'") && w.contains("cannot be ruled out")
            ),
            "the refusal must name the package and what could not be ruled out: {warnings:?}"
        );
    }

    // One file, and both surfaces speak about it -- neither may go quiet on a
    // check that never ran.
    //
    // They speak at the same strength and in the same words. Apply refuses,
    // because it would otherwise deploy content the unread key may have changed,
    // and validate calls the file invalid for the same reason: no key of the top
    // level was examined, so an unrecognized one cannot be ruled out. One
    // sentence, so `sync push` reports the problem once rather than in two
    // wordings a reader cannot connect.
    #[tokio::test]
    async fn apply_and_validate_both_report_a_file_that_cannot_be_re_read() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_that_cannot_be_re_read(&dirs, &target);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        assert!(
            warning_messages(&events)
                .iter()
                .any(|w| w.contains("cannot be ruled out")),
            "apply stayed quiet: {:?}",
            warning_messages(&events)
        );

        use selfie::package::port::PackageRepository;

        let repo = YamlPackageRepository::new(
            RealFileSystem,
            dirs.package_dir.clone(),
            SpecOrigin::PackageDirectory,
        );
        let package = repo.get_package("myapp").expect("fixture must load");
        let result = package.package().validate("test");
        // The same clause apply's warning carries, asserted on both sides above.
        // Wording the two separately is what made one problem arrive twice.
        assert!(
            result
                .issues()
                .errors()
                .iter()
                .any(|issue| issue.message().contains("cannot be ruled out")),
            "validate must report the refusal's own sentence: {:?}",
            result.issues()
        );
    }

    // A plain misspelling, no anchor involved: `configs:` for `dotfiles:`.
    //
    // `selfie spec validate` has always called this an error and the writer has
    // always refused to rewrite over it, while apply deployed what was left and
    // exited zero -- so the file's own author was told three different things by
    // three commands (selfie-jt6m). The entry under the real `dotfiles:` key is
    // what makes the refusal observable: it would deploy if the package were not
    // refused.
    #[tokio::test]
    async fn apply_refuses_a_plain_unrecognized_top_level_key() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();
        let target = dirs.target_dir.join("config.toml");

        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"name: myapp
configs:
  - source: "myapp/other.toml"
    target: "{}"
dotfiles:
  - source: "myapp/config.toml"
    target: "{}"
environments:
  test:
    install: "echo installed"
"#,
                dirs.target_dir.join("other.toml").display(),
                target.display()
            ),
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 1);
        assert!(
            !target.exists(),
            "the refusal must precede the deploy, or the file is read on a guess about its keys"
        );

        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("refused package 'myapp'")
                    && w.contains("unknown field 'configs'")),
            "the refusal must name the package and the key: {warnings:?}"
        );
        // The anchor wording belongs to a key that collides with a field name.
        // `configs` collides with nothing, and telling its author to rename an
        // anchor they did not write sends them looking for one.
        assert!(
            !warnings
                .iter()
                .any(|w| w.contains("cannot be told apart from a misspelling")),
            "a plain unknown key must not be described as an anchor collision: {warnings:?}"
        );
    }

    // Any top-level field counts, not just `dotfiles`.
    //
    // `homepage` is a package field and not an environment one, so a check
    // wired to the wrong level leaves this key unrefused. The `_dotfiles:` test
    // above cannot see that: `dotfiles` is a field at both levels.
    #[tokio::test]
    async fn apply_refuses_a_top_level_anchor_named_like_any_package_field() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();
        let target = dirs.target_dir.join("config.toml");

        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"name: myapp
_homepage: &h "https://example.com"
homepage: *h
dotfiles:
  - source: "myapp/config.toml"
    target: "{}"
environments:
  test:
    install: "echo installed"
"#,
                target.display()
            ),
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 1);
        assert!(!target.exists(), "nothing should have been deployed");

        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("_homepage")
                && w.contains("cannot be told apart from a misspelling")),
            "the refusal must name the key: {warnings:?}"
        );
    }

    // A package with genuinely no dotfiles is still silent.
    //
    // Without this, an implementation that refused every package reaching the
    // empty-dotfiles check would pass the first test. It is also the control for
    // the unchecked-file warning above: a build that warned about every package
    // would fail here.
    #[tokio::test]
    async fn a_package_with_no_dotfiles_at_all_is_not_refused() {
        let dirs = TestDirs::new();
        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            r#"name: myapp
environments:
  test:
    install: "echo installed"
"#,
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 0);
        assert_eq!(warning_messages(&events), Vec::<String>::new());
    }

    // An unread top level is refused wherever the entries live. The two tests
    // above put theirs at the top level; this one's are the environment's, and
    // the answer does not depend on which.
    #[tokio::test]
    async fn an_unchecked_file_deploying_only_environment_entries_is_refused() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();
        let target = dirs.target_dir.join("config.toml");

        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"name: myapp
description: !!timestamp zz
environments:
  test:
    install: "echo installed"
    dotfiles:
      - source: "myapp/config.toml"
        target: "{}"
"#,
                target.display()
            ),
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            refused_count(&events),
            1,
            "an unread top level is refused wherever the entries live: {:?}",
            warning_messages(&events)
        );
        assert!(
            !target.exists(),
            "the environment's entry must not deploy from a file nothing checked"
        );
    }
}

// Targets that are neither absent nor a regular file.
//
// A fifo target hung `selfie apply` forever and a device node was written to
// (selfie-qwj3). The hang is why every test here runs through `within_deadline`:
// reaching the unguarded path must fail a test, not wedge it.
mod irregular_targets {
    use super::*;
    use std::path::Path;
    use std::time::Duration;

    // Long enough that a slow machine does not trip it, short enough that a real
    // hang is caught quickly.
    const DEADLINE: Duration = Duration::from_secs(10);

    fn make_fifo(path: &Path) {
        nix::unistd::mkfifo(path, nix::sys::stat::Mode::S_IRWXU).unwrap();
    }

    // One package, one entry, whose target is `target`.
    fn package_targeting(dirs: &TestDirs, target: &Path) {
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );
    }

    // Apply refuses a fifo target instead of hanging on it.
    //
    // Before the guard, the *checksum read* blocked — not the write. Opening a
    // fifo for reading waits for a writer exactly as opening it for writing waits
    // for a reader, and that read happens well before any write is attempted.
    #[test]
    fn apply_refuses_a_fifo_target_without_hanging() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        make_fifo(&target);
        package_targeting(&dirs, &target);

        let service = dirs.service();
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.apply_all(ApplyOptions::default()).await).await
        })
        .expect("apply must not block on a fifo target");

        assert_eq!(refused_count(&events), 1);
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("named pipe (fifo)")),
            "the refusal must name what it found: {warnings:?}"
        );
    }

    // A symlink pointing at a fifo is refused too, without hanging.
    //
    // The guard refuses the link before the target is read, so the read that
    // would follow the link and block on the fifo never happens.
    #[test]
    fn apply_refuses_a_symlink_to_a_fifo_without_hanging() {
        let dirs = TestDirs::new();
        let fifo = dirs.target_dir.join("real-fifo");
        make_fifo(&fifo);
        let target = dirs.target_dir.join("config.toml");
        std::os::unix::fs::symlink(&fifo, &target).unwrap();
        package_targeting(&dirs, &target);

        let service = dirs.service();
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.apply_all(ApplyOptions::default()).await).await
        })
        .expect("apply must not block on a symlink to a fifo");

        assert_eq!(refused_count(&events), 1);
        let warnings = warning_messages(&events);
        // Refused as the link, which the guard asks about first: the remedy is to
        // replace the link, and a repository-file entry refuses every link whatever
        // it points at.
        assert!(
            warnings.iter().any(|w| w.contains("is a symlink")),
            "a link to a fifo must be refused as a link: {warnings:?}"
        );
    }

    // Apply refuses a character device rather than writing to it.
    #[test]
    fn apply_refuses_a_character_device_target() {
        let dirs = TestDirs::new();
        package_targeting(&dirs, Path::new("/dev/null"));

        let service = dirs.service();
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.apply_all(ApplyOptions::default()).await).await
        })
        .expect("apply must not block on a device target");

        assert_eq!(refused_count(&events), 1);
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("character device")),
            "the refusal must name what it found: {warnings:?}"
        );
    }

    // Drift refuses a fifo target instead of hanging on it.
    //
    // Drift checksums the target exactly as apply does, so it hung on the same
    // open — which selfie-qwj3 does not mention and which the fix has to cover
    // for the two commands to keep agreeing.
    #[test]
    fn drift_refuses_a_fifo_target_without_hanging() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        make_fifo(&target);
        package_targeting(&dirs, &target);

        let service = dirs.service();
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.check_drift().await).await
        })
        .expect("drift must not block on a fifo target");

        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("named pipe (fifo)")),
            "drift must refuse it the same way apply does: {warnings:?}"
        );
    }

    // A target drift refused without examining it is counted as refused and left
    // out of the total, for a bare fifo and for a link to one alike, so the check
    // exits non-zero rather than reading as though it compared every file.
    #[test]
    fn drift_counts_an_irregular_target_it_did_not_examine() {
        for linked in [false, true] {
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("config.toml");
            if linked {
                let fifo = dirs.target_dir.join("real-fifo");
                make_fifo(&fifo);
                std::os::unix::fs::symlink(&fifo, &target).unwrap();
            } else {
                make_fifo(&target);
            }
            package_targeting(&dirs, &target);

            let service = dirs.service();
            let events = within_deadline(DEADLINE, move || async move {
                collect_events(service.check_drift().await).await
            })
            .expect("drift must not block on a fifo target");

            assert_eq!(
                drift_summary(&events),
                (0, 0, 1),
                "linked: {linked}; (drifted, total, refused)"
            );
        }
    }

    // Track refuses a fifo target instead of copying it into the repository.
    #[test]
    fn track_refuses_a_fifo_target_without_hanging() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        make_fifo(&target);

        let service = dirs.service_with_dotfiles();
        let tracked = target.to_str().unwrap().to_string();
        let events = within_deadline(DEADLINE, move || async move {
            track_events(&service, "myapp", &tracked).await
        })
        .expect("track must not block on a fifo target");

        match get_operation_result(&events).expect("no Completed event") {
            OperationResult::Failure(failure) => assert!(
                failure.to_string().contains("named pipe (fifo)"),
                "got: {failure}"
            ),
            other => panic!("tracking a fifo must fail, got {other:?}"),
        }
    }

    // Control: an ordinary target still deploys.
    //
    // Without this, a guard that refused every target would pass every test
    // above.
    #[test]
    fn a_regular_target_is_still_deployed() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_targeting(&dirs, &target);

        let service = dirs.service();
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.apply_all(ApplyOptions::default()).await).await
        })
        .expect("a regular target must not block");

        assert_eq!(refused_count(&events), 0, "{:?}", warning_messages(&events));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "REPO");
    }
}

// A write failure opens with the target as the spec spells it, and the error after
// it names the path once.
//
// The writer re-tags its IO errors with the target path, so a head that names the
// path as well would print it once more.
mod write_failure_warnings {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    // An existing target inside a directory the user cannot write to is
    // refused, because the replacement has to be created beside it, and the
    // original is left as it was.
    #[tokio::test]
    async fn an_unwritable_target_is_named_first_and_once_by_the_error() {
        if nix::unistd::Uid::effective().is_root() {
            eprintln!(
                "SKIP an_unwritable_target_is_named_first_and_once_by_the_error: running as root"
            );
            return;
        }
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();
        let locked = dirs.target_dir.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let target = locked.join("config.toml");
        std::fs::write(&target, "OLD").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();

        let options = ApplyOptions {
            // Without this the entry is a conflict and never reaches the write.
            auto_accept: true,
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        // Restore before asserting, so a failure still leaves a removable
        // temporary directory behind.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

        let warnings = warning_messages(&events);
        let failure = warnings
            .iter()
            .find(|w| w.contains("Failed to write: "))
            .unwrap_or_else(|| panic!("no write failure was reported: {warnings:?}"));
        // The error names the target once, and the directory that refused the
        // temporary file.
        let opening = format!("'myapp' dotfile '{}': Failed to write: ", target.display());
        let error = failure
            .strip_prefix(&opening)
            .unwrap_or_else(|| panic!("the entry is not named first: {failure}"));
        assert_eq!(
            error.matches(target.to_str().unwrap()).count(),
            1,
            "the error does not name the target exactly once: {failure}"
        );
        assert!(
            failure.contains(&format!(
                "cannot create a temporary file in {}: ",
                locked.display()
            )),
            "the directory is not named: {failure}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "OLD");
        assert_eq!((refused_count(&events), failed_count(&events)), (0, 1));
        assert_eq!(failures(&events), vec![EntryOperation::Write]);
    }

    // Two targets in one unwritable directory fail for the same reason, and
    // each failure names its own target, so the two lines tell them apart.
    #[tokio::test]
    async fn two_targets_in_one_unwritable_directory_each_name_their_own() {
        if nix::unistd::Uid::effective().is_root() {
            eprintln!("SKIP two_targets_in_one_unwritable_directory_each_name_their_own: root");
            return;
        }
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/a"), "A").unwrap();
        std::fs::write(dirs.package_dir.join("myapp/b"), "B").unwrap();
        let locked = dirs.target_dir.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let (a, b) = (locked.join("a.conf"), locked.join("b.conf"));
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[
                ("myapp/a", a.to_str().unwrap()),
                ("myapp/b", b.to_str().unwrap()),
            ],
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut lines: Vec<String> = warning_messages(&events)
            .into_iter()
            .filter(|w| w.contains("Failed to write: "))
            .collect();
        lines.sort();
        let [first, second] = lines.as_slice() else {
            panic!("two write failures: {lines:?}");
        };
        for (line, own, other) in [(first, &a, &b), (second, &b, &a)] {
            assert!(line.contains(own.to_str().unwrap()), "{line}");
            assert!(!line.contains(other.to_str().unwrap()), "{line}");
        }
    }
}

// A symlinked repository-file target is refused before anything reads it, whether
// or not its content matches and whether or not selfie deployed it. Reading it
// would checksum the link's destination, a file selfie was never asked to manage,
// and no answer the read could give changes the outcome: a repository-file entry
// never writes through a link. ADR-0005 decisions 3 and 7.
mod symlinked_target_is_refused_before_it_is_read {
    use super::*;

    fn repo_source(dirs: &TestDirs, relative: &str, content: &str) {
        let path = dirs.package_dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn recorded_state(dirs: &TestDirs) -> DeployState {
        let written =
            std::fs::read_to_string(dirs.state_dir.join("deploy-state.yml")).expect("state file");
        selfie::yaml::parse(&written).expect("state file parses")
    }

    // Untracked and already in sync: the one case where reading through the link
    // would find nothing to do, so the refusal has to come before any read. The
    // plain target is the control: it is read, deployed as in sync, and recorded,
    // so neither the read record nor the state can be empty for the wrong reason.
    #[tokio::test]
    async fn an_in_sync_symlinked_target_is_refused_without_being_read() {
        let dirs = TestDirs::new();
        repo_source(&dirs, "myapp/plain.toml", "SAME");
        repo_source(&dirs, "myapp/linked.toml", "SAME");
        let plain = dirs.target_dir.join("plain.toml");
        std::fs::write(&plain, "SAME").unwrap();
        let destination = dirs.target_dir.join("destination");
        std::fs::write(&destination, "SAME").unwrap();
        let linked = dirs.target_dir.join("linked.toml");
        std::os::unix::fs::symlink(&destination, &linked).unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[
                ("myapp/plain.toml", plain.to_str().unwrap()),
                ("myapp/linked.toml", linked.to_str().unwrap()),
            ],
        );

        let fs = RecordsTargetReads::new();
        let events = collect_events(
            dirs.service_with_fs(fs.clone(), FakeCommandRunner::new())
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert!(fs.read(&plain), "control: the plain target is read");
        assert!(!fs.read(&linked), "the symlinked target was read through");
        assert_eq!(refused_count(&events), 1);
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("is a symlink")
                && w.contains(linked.to_str().unwrap())
                && w.contains(destination.to_str().unwrap())),
            "the refusal must name the link and where it points: {warnings:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                PackageEvent::DotfileSkipped { target, .. } if target == linked.to_str().unwrap()
            )),
            "a refused entry is not also reported as skipped: {events:?}"
        );

        let state = recorded_state(&dirs);
        assert!(
            state.get(plain.to_str().unwrap()).is_some(),
            "control: the plain in-sync target is recorded"
        );
        assert!(
            state.get(linked.to_str().unwrap()).is_none(),
            "a target selfie never wrote to was recorded as deployed"
        );
    }

    // Deployed by selfie, then replaced by a link to identical content (stow). The
    // record stays, since deleting it would claim the entry was never deployed, and
    // every run says why the entry no longer advances.
    #[tokio::test]
    async fn a_tracked_target_that_became_a_symlink_is_refused_every_run() {
        let dirs = TestDirs::new();
        repo_source(&dirs, "myapp/config.toml", "SAME");
        let target = dirs.target_dir.join("config.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );
        let first = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        assert_eq!(refused_count(&first), 0, "control: the first apply deploys");
        let recorded = recorded_state(&dirs)
            .get(target.to_str().unwrap())
            .map(|entry| entry.checksum().to_string())
            .expect("control: the first apply recorded the deployment");

        let destination = dirs.target_dir.join("destination");
        std::fs::rename(&target, &destination).unwrap();
        std::os::unix::fs::symlink(&destination, &target).unwrap();

        for run in 1..=2 {
            let events =
                collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
            assert_eq!(refused_count(&events), 1, "run {run} did not refuse");
            let warnings = warning_messages(&events);
            assert!(
                warnings.iter().any(|w| w.contains("is a symlink")),
                "run {run} did not say why: {warnings:?}"
            );
        }

        assert_eq!(
            recorded_state(&dirs)
                .get(target.to_str().unwrap())
                .map(|entry| entry.checksum().to_string()),
            Some(recorded),
            "the recorded deployment is left in place"
        );
    }
}

// The copy `track` makes *into* the repository must not follow a symlink at its
// destination either.
//
// Distinct from every refusal above, which concerns the dotfile target. These
// are about the path selfie composes for itself and writes the user's file into.
//
// Every fixture plants a **dangling** link on purpose. A link to an existing
// file is caught by the `path_exists` guard; a dangling one returns `false`
// there, passes the guard, and reaches the write. selfie-yw7i
mod repository_writes_do_not_follow_symlinks {
    use super::*;
    use std::path::{Path, PathBuf};

    // Where the planted link points: outside both managed directories, so a
    // write landing there is unambiguous evidence the link was followed.
    fn planted_link_to(dir: &Path, link: &Path) -> PathBuf {
        let destination = dir.join("planted-destination");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&destination, link).unwrap();
        assert!(
            !destination.exists(),
            "the link must dangle, or the existence check refuses it before the write"
        );
        destination
    }

    // The refusal names the repository path and does not describe it as a target.
    //
    // Asserts the absence of the two `FileSystemError` `Display` **phrases**
    // rather than of the bare word "target". A tempdir path here genuinely
    // contains that word -- `TestDirs` names one directory `target`, and the
    // planted link points into it -- so a substring check on the word alone
    // fails on the fixture's own paths while the wording is correct. The
    // phrases are what a reversion to rendering the error verbatim would
    // reintroduce, and they cannot appear in a path.
    fn assert_refused_without_calling_it_a_target(failure: &str, repository_path: &Path) {
        for phrase in ["target is a symlink", "target resolves to a"] {
            assert!(
                !failure.contains(phrase),
                "a repository path was described as a target: {failure}"
            );
        }
        let name = repository_path.file_name().unwrap().to_string_lossy();
        assert!(
            failure.contains(name.as_ref()),
            "the refusal does not name the repository path: {failure}"
        );
    }

    #[tokio::test]
    async fn track_standalone_refuses_a_symlinked_source_path() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("gemrc");
        std::fs::write(&target, "gem: --no-document").unwrap();

        // Exactly where `handle_track_standalone` will compose its copy.
        let source = dirs.dotfiles_dir.join("gemrc").join("gemrc");
        let destination = planted_link_to(&dirs.target_dir, &source);

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "gemrc",
            target.to_str().unwrap(),
        )
        .await;

        match get_operation_result(&events).expect("no Completed event") {
            OperationResult::Failure(failure) => {
                assert_refused_without_calling_it_a_target(&failure.to_string(), &source);
            }
            other => panic!("tracking through a symlinked source path must fail, got {other:?}"),
        }

        assert!(
            !destination.exists(),
            "the write followed the link and landed at {}",
            destination.display()
        );

        // The copy is attempted before the spec is saved, so a refused copy
        // leaves no spec at all. Reversing the two would write a spec naming a
        // file that is not there, which every later apply and drift reports.
        assert!(
            !dirs.dotfiles_dir.join("gemrc.yml").exists(),
            "a refused copy still wrote the spec"
        );
    }

    #[tokio::test]
    async fn track_for_package_refuses_a_symlinked_source_path() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("gemrc");
        std::fs::write(&target, "gem: --no-document").unwrap();

        let spec = dirs.package_dir.join("ruby.yml");
        std::fs::write(
            &spec,
            "name: ruby\nversion: 1.0.0\nenvironments:\n  test:\n    install: true\n",
        )
        .unwrap();
        let before = std::fs::read(&spec).unwrap();

        // `handle_track_for_package` composes alongside the package YAML.
        let source = dirs.package_dir.join("ruby").join("gemrc");
        let destination = planted_link_to(&dirs.target_dir, &source);

        let events = collect_events(
            dirs.service_with_dotfiles()
                .track_for_package("ruby", target.to_str().unwrap())
                .await,
        )
        .await;

        match get_operation_result(&events).expect("no Completed event") {
            OperationResult::Failure(failure) => {
                assert_refused_without_calling_it_a_target(&failure.to_string(), &source);
            }
            other => panic!("tracking through a symlinked source path must fail, got {other:?}"),
        }

        assert!(
            !destination.exists(),
            "the write followed the link and landed at {}",
            destination.display()
        );

        // The copy is attempted before the spec is saved, so a refused copy
        // leaves the spec byte-for-byte as it was. Reversing the two would add a
        // `dotfiles:` entry naming a file that is not there, which every later
        // apply and drift reports. Compared as bytes rather than for an absent
        // key, so a rewrite that changed anything at all fails here.
        assert_eq!(
            std::fs::read(&spec).unwrap(),
            before,
            "a refused copy still rewrote the spec"
        );
    }

    // The control, and the reason the two tests above are not vacuous: with no
    // link planted, the identical fixture tracks successfully and the copy lands
    // at the composed path. A guard that refused every track would pass both
    // tests above and fail here.
    #[tokio::test]
    async fn an_unobstructed_source_path_is_still_written() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("gemrc");
        std::fs::write(&target, "gem: --no-document").unwrap();

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "gemrc",
            target.to_str().unwrap(),
        )
        .await;

        assert!(
            matches!(
                get_operation_result(&events).expect("no Completed event"),
                OperationResult::Success(_)
            ),
            "an ordinary track must still succeed: {:?}",
            warning_messages(&events)
        );
        assert_eq!(
            std::fs::read_to_string(dirs.dotfiles_dir.join("gemrc").join("gemrc")).unwrap(),
            "gem: --no-document"
        );
    }
}

// Sources that are neither absent nor a regular file.
//
// The `irregular_targets` module above covers the dotfile *target*. This is the
// same defect on the other side of the copy: a fifo committed into the
// repository is read as a source, and reading one blocks until a writer arrives.
//
// Three reads: `read_repo_file`, which apply and drift share, `read_template`,
// which classification reaches before `resolve_content`'s `Template` arm does, and
// `read_referenced_file`. Each runs through `within_deadline`, so a read that blocks
// fails its test. selfie-lwv5
mod irregular_sources {
    use super::*;
    use std::path::Path;
    use std::time::Duration;

    const DEADLINE: Duration = Duration::from_secs(10);

    fn make_fifo(path: &Path) {
        nix::unistd::mkfifo(path, nix::sys::stat::Mode::S_IRWXU).unwrap();
    }

    // One package, one entry, whose **source** is a fifo in the repository.
    fn package_with_fifo_source(dirs: &TestDirs, target: &Path) {
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        make_fifo(&dirs.package_dir.join("myapp/config.toml"));
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );
    }

    // The wording every source-side refusal shares.
    #[track_caller]
    fn assert_names_the_repository_file(warnings: &[String]) {
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("named pipe (fifo)") && w.contains("repository file")),
            "no warning named the repository file as a fifo: {warnings:?}"
        );
        // The target-side wording would send the user to inspect the wrong file:
        // the problem is in the repository they sync, not at the deploy target.
        assert!(
            !warnings.iter().any(|w| w.contains("target resolves to a")),
            "a source refusal used the target-side wording: {warnings:?}"
        );
    }

    #[test]
    fn apply_refuses_a_fifo_source_without_hanging() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_with_fifo_source(&dirs, &target);

        let service = dirs.service();
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.apply_all(ApplyOptions::default()).await).await
        })
        .expect("apply must not block on a fifo source");

        assert_names_the_repository_file(&warning_messages(&events));
        assert!(
            !target.exists(),
            "nothing may be deployed from a source selfie refused to read"
        );
    }

    #[test]
    fn drift_refuses_a_fifo_source_without_hanging() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        std::fs::write(&target, "whatever").unwrap();
        package_with_fifo_source(&dirs, &target);

        let service = dirs.service();
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.check_drift().await).await
        })
        .expect("drift must not block on a fifo source");

        assert_names_the_repository_file(&warning_messages(&events));
    }

    // The secret-bearing read: a `source:` + `vars:` template.
    //
    // The bead guessed this path was unaffected because a provider resolves by
    // running a command. That is true of `command:` entries only -- a template
    // entry reads a repository file like any other, and this is the read that
    // hangs while apply is handling a credential.
    #[test]
    fn a_fifo_template_is_refused_without_hanging() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");

        std::fs::create_dir_all(dirs.package_dir.join("creds")).unwrap();
        make_fifo(&dirs.package_dir.join("creds/credentials.tpl"));
        std::fs::write(
            dirs.package_dir.join("creds.yml"),
            format!(
                "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                 - source: \"creds/credentials.tpl\"\n    target: \"{}\"\n    vars:\n      \
                 token: \"echo secret\"\n",
                target.display()
            ),
        )
        .unwrap();

        let service = dirs.service();
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.apply_all(ApplyOptions::default()).await).await
        })
        .expect("apply must not block on a fifo template");

        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("named pipe (fifo)") && w.contains("repository file")),
            "no warning named the template as a fifo: {warnings:?}"
        );
        assert!(
            !target.exists(),
            "nothing may be written from a template selfie refused to read"
        );
    }

    // The control for all three, and the reason none of them is vacuous: the
    // same fixtures with a *regular* source deploy and report drift normally. A
    // guard that refused every source would pass the three tests above.
    #[test]
    fn a_regular_source_is_still_deployed() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");

        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let service = dirs.service();
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.apply_all(ApplyOptions::default()).await).await
        })
        .expect("apply must not block");

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "REPO",
            "an ordinary source must still deploy: {:?}",
            warning_messages(&events)
        );
    }
}

// selfie-tcu2: `sudo selfie apply` writes every entry as root, including the
// `~/` ones, and on a machine where sudo resets `$HOME` it writes them to
// `/root` and reports success. These pin the refusal, and — more importantly —
// that nothing was written before it fired.
mod running_under_sudo {
    use super::*;

    fn repo_source(dirs: &TestDirs, relative: &str, content: &str) {
        let path = dirs.package_dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    // A package with one deployable entry. Returns the target it deploys to, so
    // a test can assert on the file that must not appear.
    fn deployable(dirs: &TestDirs) -> PathBuf {
        let target = dirs.target_dir.join("config.toml");
        repo_source(dirs, "myapp/config.toml", "theme = \"dark\"\n");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );
        target
    }

    fn state_file(dirs: &TestDirs) -> PathBuf {
        dirs.state_dir.join("deploy-state.yml")
    }

    fn was_refused(events: &[PackageEvent]) -> bool {
        matches!(
            get_operation_result(events),
            Some(OperationResult::Failure(OperationFailure::Privilege(_)))
        )
    }

    // The refusal is asserted by variant rather than by message, so rewording it
    // cannot silently turn this into a test of prose.
    #[tokio::test]
    async fn apply_all_is_refused_and_writes_nothing() {
        let dirs = TestDirs::new().running_as(Elevation::Sudo);
        let target = deployable(&dirs);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert!(
            was_refused(&events),
            "expected a privilege refusal, got: {:?}",
            get_operation_result(&events)
        );
        assert!(
            !target.exists(),
            "the target was written before the run was refused"
        );
        assert!(
            !state_file(&dirs).exists(),
            "deploy state was written as root; the next ordinary run could not read it"
        );
    }

    #[tokio::test]
    async fn apply_for_one_package_is_refused_and_writes_nothing() {
        let dirs = TestDirs::new().running_as(Elevation::Sudo);
        let target = deployable(&dirs);

        let events =
            collect_events(dirs.service().apply("myapp", ApplyOptions::default()).await).await;

        assert!(
            was_refused(&events),
            "expected a privilege refusal, got: {:?}",
            get_operation_result(&events)
        );
        assert!(!target.exists());
        assert!(!state_file(&dirs).exists());
    }

    // A dry run writes no dotfile, but it still runs the user's provider
    // commands — as root, against root's environment — so its answer is not
    // trustworthy either. One rule, no exemption.
    #[tokio::test]
    async fn a_dry_run_is_refused_too() {
        let dirs = TestDirs::new().running_as(Elevation::Sudo);
        deployable(&dirs);

        let options = ApplyOptions {
            dry_run: true,
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        assert!(
            was_refused(&events),
            "expected a privilege refusal, got: {:?}",
            get_operation_result(&events)
        );
    }

    // Track writes into the dotfiles repository and the state file, so it is
    // gated for the same reason apply is.
    #[tokio::test]
    async fn track_standalone_is_refused_and_writes_nothing() {
        let dirs = TestDirs::new().running_as(Elevation::Sudo);
        let target = dirs.target_dir.join("starship.toml");
        std::fs::write(&target, "format = \"$all\"\n").unwrap();

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "starship",
            target.to_str().unwrap(),
        )
        .await;

        assert!(
            was_refused(&events),
            "expected a privilege refusal, got: {:?}",
            get_operation_result(&events)
        );
        assert!(
            !dirs.dotfiles_dir.join("starship.yml").exists(),
            "a spec was written into the dotfiles repository as root"
        );
        assert!(!state_file(&dirs).exists());
    }

    #[tokio::test]
    async fn track_for_package_is_refused_and_leaves_the_spec_alone() {
        let dirs = TestDirs::new().running_as(Elevation::Sudo);
        create_package_with_dotfiles(&dirs.package_dir, "bat", &[]);
        let before = std::fs::read_to_string(dirs.package_dir.join("bat.yml")).unwrap();

        let target = dirs.target_dir.join("bat-config");
        std::fs::write(&target, "--theme=ansi\n").unwrap();

        let events = collect_events(
            dirs.service()
                .track_for_package("bat", target.to_str().unwrap())
                .await,
        )
        .await;

        assert!(
            was_refused(&events),
            "expected a privilege refusal, got: {:?}",
            get_operation_result(&events)
        );
        assert_eq!(
            std::fs::read_to_string(dirs.package_dir.join("bat.yml")).unwrap(),
            before,
            "the package spec was rewritten as root"
        );
        assert!(!state_file(&dirs).exists());
    }

    // The control that keeps this rule from collapsing into "refuse at any euid
    // 0". A container, a CI job, or root managing root's own dotfiles is a real
    // use, and gating it behind a flag prevents an accident that cannot happen
    // there.
    #[tokio::test]
    async fn real_root_deploys_normally() {
        let dirs = TestDirs::new().running_as(Elevation::Root);
        let target = deployable(&dirs);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert!(
            !was_refused(&events),
            "a root run with no SUDO_UID must not be refused"
        );
        assert!(
            target.exists(),
            "the entry should have deployed: {:?}",
            get_operation_result(&events)
        );
    }

    #[tokio::test]
    async fn allow_sudo_deploys_despite_sudo() {
        let dirs = TestDirs::new().running_as(Elevation::Sudo);
        let target = deployable(&dirs);

        let dirs = dirs.allowing_sudo();
        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert!(!was_refused(&events), "--allow-sudo must override the gate");
        assert!(
            target.exists(),
            "the entry should have deployed: {:?}",
            get_operation_result(&events)
        );
    }

    // Drift writes nothing, so gating it would be friction for no gain. This is
    // also the control proving the gate is scoped rather than global — a check
    // added to every method passes every test above and fails this one.
    //
    // Asserts drift *succeeded*, not merely that it was not refused by name. The
    // weaker form was written first and a mutation walked straight through it: a
    // gate reporting `Generic` rather than `Privilege` stops drift dead and still
    // satisfies "the failure is not a privilege refusal".
    #[tokio::test]
    async fn drift_is_not_gated() {
        let dirs = TestDirs::new().running_as(Elevation::Sudo);
        deployable(&dirs);

        let events = collect_events(dirs.service().check_drift().await).await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "drift is read-only and must still run under sudo, got: {:?}",
            get_operation_result(&events)
        );
    }
}

// The three surfaces that answer "is this package usable" now ask one function,
// so a reader cannot be told the file is fine by one command and refused by the
// next. Each test here deletes one surface's answer if the consult is removed --
// which is the only way to know a shared predicate is actually shared, rather
// than written once and called from one place.
mod apply_and_drift_agree {
    use super::*;

    // A top-level key that shadows a real field. Selfie cannot tell it from a
    // misspelling of `dotfiles:`, and reading it as an anchor empties the list.
    fn write_shadowed(dir: &std::path::Path, target: &std::path::Path) {
        std::fs::create_dir_all(dir.join("myapp")).unwrap();
        std::fs::write(dir.join("myapp/config.toml").as_path(), "SHARED").unwrap();
        write_package_yaml(
            dir,
            "myapp",
            &format!(
                "name: myapp\n_dotfiles:\n  - source: \"myapp/config.toml\"\n    target: \"{}\"\nenvironments:\n  test:\n    install: \"true\"\n",
                target.display()
            ),
        );
    }

    fn drift_refused(events: &[PackageEvent]) -> usize {
        drift_summary(events).2
    }

    // The state selfie-9a1h measured on main: apply refuses and names the key,
    // drift reports zero out of zero with a check mark.
    #[tokio::test]
    async fn drift_refuses_the_package_apply_refuses() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        write_shadowed(&dirs.package_dir, &target);

        let applied = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let drifted = collect_events(dirs.service().check_drift().await).await;

        assert_eq!(
            refused_count(&applied),
            1,
            "apply must refuse it: {:?}",
            warning_messages(&applied)
        );
        assert_eq!(
            drift_refused(&drifted),
            1,
            "drift must refuse the same file: {:?}",
            warning_messages(&drifted)
        );
    }

    // Not just that both refuse, but that they say the same thing. Two commands
    // agreeing on the verdict and disagreeing on the reason is the shape this
    // predicate exists to stop, and only comparing the rendered text catches it.
    #[tokio::test]
    async fn both_commands_give_the_same_reason() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        write_shadowed(&dirs.package_dir, &target);

        let applied = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let drifted = collect_events(dirs.service().check_drift().await).await;

        let from_apply: Vec<String> = warning_messages(&applied)
            .into_iter()
            .filter(|m| m.contains("refused package"))
            .collect();
        let from_drift: Vec<String> = warning_messages(&drifted)
            .into_iter()
            .filter(|m| m.contains("refused package"))
            .collect();

        assert_eq!(
            from_apply.len(),
            1,
            "apply must say it once: {from_apply:?}"
        );
        assert_eq!(
            from_apply, from_drift,
            "the two commands must give one reason, not two"
        );
    }

    // The rule-4 control, extended to drift. A tracked dotfile has no
    // environments by design, and refusing it here would be as wrong as
    // refusing it on apply -- with nothing else in the suite to notice.
    #[tokio::test]
    async fn drift_does_not_refuse_a_tracked_dotfile() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join(".gemrc");
        std::fs::create_dir_all(dirs.dotfiles_dir.join("gemrc")).unwrap();
        std::fs::write(dirs.dotfiles_dir.join("gemrc/.gemrc").as_path(), "GEM").unwrap();
        write_package_yaml(
            &dirs.dotfiles_dir,
            "gemrc",
            &format!(
                "name: gemrc\ndotfiles:\n  - source: \"gemrc/.gemrc\"\n    target: \"{}\"\n",
                target.display()
            ),
        );

        let events = collect_events(dirs.service_with_dotfiles().check_drift().await).await;

        assert_eq!(
            drift_refused(&events),
            0,
            "a tracked dotfile has no environments by design: {:?}",
            warning_messages(&events)
        );
    }
}

// A target that exists but cannot be read is refused: never shown as empty,
// never overwritten, and worded the same by apply and drift.
//
// The fixture is mode 0200 (owner write-only) rather than 0000. Today's
// in-place writer and a rename-based one can both replace a 0200 file, so an
// assertion that the file survived is live; a 0000 target is saved by the
// writer's own EACCES, which proves nothing about the decision under test.
mod unreadable_targets {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // A file held at mode 0200 until this is dropped. `Drop` restores 0600 so
    // the content can be read back and the temp directory removed, even when
    // an assertion panics first.
    struct UnreadableTarget(PathBuf);

    impl Drop for UnreadableTarget {
        fn drop(&mut self) {
            // Ignored on failure: panicking during an unwind aborts the test
            // binary and hides the assertion that started it.
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o600));
        }
    }

    // `None` when the mode does not bite, which is what root sees: the caller
    // prints a skip rather than asserting against a readable file.
    fn make_unreadable(path: &Path) -> Option<UnreadableTarget> {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o200)).unwrap();
        let guard = UnreadableTarget(path.to_path_buf());
        if std::fs::read(path).is_ok() {
            return None;
        }
        Some(guard)
    }

    fn skip(test: &str) {
        eprintln!("SKIP {test}: running as root, mode bits ignored");
    }

    // A package whose one entry targets `target`, with `content` in the repository.
    fn package_targeting(dirs: &TestDirs, content: &str, target: &Path) {
        let source = dirs.package_dir.join("myapp/config.toml");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(source, content).unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );
    }

    fn count_of(events: &[PackageEvent], matcher: fn(&PackageEvent) -> bool) -> usize {
        events.iter().filter(|e| matcher(e)).count()
    }

    fn deployed(e: &PackageEvent) -> bool {
        matches!(e, PackageEvent::DotfileDeployed { .. })
    }

    fn conflicted(e: &PackageEvent) -> bool {
        matches!(e, PackageEvent::DotfileConflict { .. })
    }

    fn drifted(e: &PackageEvent) -> bool {
        matches!(e, PackageEvent::DotfileDriftDetected { .. })
    }

    // The one warning a run emitted, which must say the target could not be read
    // and name it, and must never describe it as empty.
    fn the_unreadable_warning(events: &[PackageEvent], target: &Path) -> String {
        let warnings = warning_messages(events);
        assert_eq!(warnings.len(), 1, "expected one refusal, got: {warnings:?}");
        let warning = warnings.into_iter().next().unwrap();
        assert!(
            warning.contains("could not be read") && warning.contains(&*target.to_string_lossy()),
            "the refusal must say the target could not be read and name it: {warning}"
        );
        assert!(
            !warning.to_lowercase().contains("empty"),
            "an unreadable target is not an empty one: {warning}"
        );
        warning
    }

    // A1. `--yes` accepts conflicts; it must not accept one selfie fabricated
    // from a read it could not perform.
    #[tokio::test]
    async fn apply_with_auto_accept_refuses_a_target_it_cannot_read() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        std::fs::write(&target, "EXISTING").unwrap();
        package_targeting(&dirs, "FROM REPO", &target);
        let Some(guard) = make_unreadable(&target) else {
            skip("apply_with_auto_accept_refuses_a_target_it_cannot_read");
            return;
        };

        let options = ApplyOptions {
            auto_accept: true,
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        assert_eq!(
            count_of(&events, deployed),
            0,
            "nothing may be written: {events:?}"
        );
        assert_eq!(
            count_of(&events, conflicted),
            0,
            "a refusal is not a conflict: {events:?}"
        );
        the_unreadable_warning(&events, &target);
        assert_eq!(refused_count(&events), 1);
        // A file is there, so the condition is that it could not be read, not that
        // what is there is unknown.
        assert_eq!(
            refusals(&events),
            vec![(Condition::Unreadable, Location::Target)]
        );

        drop(guard);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "EXISTING");
    }

    // A2. The conflict prompt exists so a human can judge; it must not be
    // handed a diff that presents the target as empty.
    #[tokio::test]
    async fn an_unreadable_target_is_never_diffed_against_empty_content() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        std::fs::write(&target, "EXISTING").unwrap();
        package_targeting(&dirs, "FROM REPO", &target);
        let Some(guard) = make_unreadable(&target) else {
            skip("an_unreadable_target_is_never_diffed_against_empty_content");
            return;
        };

        let asked = Arc::new(AtomicUsize::new(0));
        let options = counting_resolver(&asked);
        let events = collect_events(dirs.service().apply_all(options).await).await;

        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "the resolver must not be asked"
        );
        assert_eq!(count_of(&events, conflicted), 0, "got: {events:?}");
        assert!(
            !events
                .iter()
                .any(|e| format!("{e:?}").contains("+FROM REPO")),
            "no event may carry a diff adding the whole repository file: {events:?}"
        );

        drop(guard);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "EXISTING");
    }

    // A3. Drift cannot say whether an unreadable target changed, so it says
    // that, in apply's words, and counts the entry as one it could not check.
    #[tokio::test]
    async fn drift_reports_an_unreadable_target_rather_than_calling_it_changed() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_targeting(&dirs, "V1", &target);
        collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "V1");
        let Some(guard) = make_unreadable(&target) else {
            skip("drift_reports_an_unreadable_target_rather_than_calling_it_changed");
            return;
        };

        let drift = collect_events(dirs.service().check_drift().await).await;
        assert_eq!(count_of(&drift, drifted), 0, "not drift: {drift:?}");
        let from_drift = the_unreadable_warning(&drift, &target);
        // Refused and not examined: a green summary, or a total that `sync
        // status` renders as deployed, would claim more than was checked.
        assert_eq!(drift_summary(&drift), (0, 0, 1));

        let apply = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let from_apply = the_unreadable_warning(&apply, &target);
        assert_eq!(from_drift, from_apply);

        drop(guard);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "V1");
    }

    // A secret-bearing entry refuses a target it cannot read, as a repository-file
    // entry does, and before any command runs: a provider command can raise a
    // biometric prompt for a deploy that could only be refused. A dry run and drift
    // refuse it in the same words, since each refuses whatever apply refuses
    // without running anything. The resolver accepts everything and `auto_accept`
    // is set, so a target that reached either would be overwritten.
    #[tokio::test]
    async fn a_secret_target_it_cannot_read_is_refused_before_any_command_runs() {
        use super::secret_bearing::provider_package;

        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "EXISTING").unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let Some(guard) = make_unreadable(&target) else {
            skip("a_secret_target_it_cannot_read_is_refused_before_any_command_runs");
            return;
        };

        let runner = FakeCommandRunner::new()
            .succeeding("op read x", super::secret_bearing::SECRET.as_bytes());
        let counted = runner.clone();
        let service = dirs.service_with_runner(runner);
        let asked = Arc::new(AtomicUsize::new(0));
        let options = ApplyOptions {
            auto_accept: true,
            conflict_resolver: Some(Arc::new(Counting(Arc::clone(&asked)))),
            ..Default::default()
        };
        let applied = collect_events(service.apply_all(options).await).await;

        assert_eq!(counted.call_count(), 0, "no command may run");
        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "the resolver must not be asked"
        );
        assert_eq!(count_of(&applied, deployed), 0, "got: {applied:?}");
        assert_eq!(count_of(&applied, conflicted), 0, "got: {applied:?}");
        let from_apply = the_unreadable_warning(&applied, &target);
        assert!(
            from_apply.ends_with(". No command was run."),
            "{from_apply}"
        );
        assert_eq!(refused_count(&applied), 1);

        let previewed = collect_events(
            service
                .apply_all(ApplyOptions {
                    dry_run: true,
                    ..Default::default()
                })
                .await,
        )
        .await;
        assert_eq!(the_unreadable_warning(&previewed, &target), from_apply);
        assert_eq!(refused_count(&previewed), 1);

        let drift = collect_events(service.check_drift().await).await;
        let from_drift = the_unreadable_warning(&drift, &target);
        assert_eq!(format!("{from_drift}. No command was run."), from_apply);
        assert_eq!(drift_summary(&drift).2, 1, "counted refused: {drift:?}");

        assert_eq!(
            counted.call_count(),
            0,
            "no command may run in any of the three"
        );
        // Asserted while the guard still holds the mode, since dropping it restores
        // 0600.
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
            0o200,
            "the target's mode must be untouched"
        );
        drop(guard);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "EXISTING");
    }

    // The second layer: a target that turns unreadable while the command runs,
    // after the check before it, is refused by the read after it, with the secret
    // in hand. Staged by a probe that misses the refusal, over a real 0200 file.
    #[tokio::test]
    async fn a_secret_target_unreadable_by_the_time_of_the_read_is_refused() {
        use super::secret_bearing::{SECRET, provider_package};

        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "EXISTING").unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let Some(guard) = make_unreadable(&target) else {
            skip("a_secret_target_unreadable_by_the_time_of_the_read_is_refused");
            return;
        };

        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let counted = runner.clone();
        let asked = Arc::new(AtomicUsize::new(0));
        let options = ApplyOptions {
            auto_accept: true,
            conflict_resolver: Some(Arc::new(Counting(Arc::clone(&asked)))),
            ..Default::default()
        };
        let fs = RecordsTargetReads::new().blind_to_open_refusals();
        let events =
            collect_events(dirs.service_with_fs(fs, runner).apply_all(options).await).await;

        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "the resolver must not be asked"
        );
        assert_eq!(count_of(&events, deployed), 0, "got: {events:?}");
        assert_eq!(count_of(&events, conflicted), 0, "got: {events:?}");
        let warning = the_unreadable_warning(&events, &target);
        assert!(!warning.contains("No command was run"), "{warning}");
        assert_eq!(refused_count(&events), 1);
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
            0o200,
            "the target's mode must be untouched"
        );

        // The positive control for the scan below: the command ran, so the secret
        // was in hand when the refusal was worded.
        assert_eq!(counted.call_count(), 1);
        for event in &events {
            test_common::assert_secret_free(&format!("{event:?}"), SECRET, "an event");
        }

        drop(guard);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "EXISTING");
    }

    // A4. A link whose destination cannot be read is a symlinked target first,
    // in both commands: that is the refusal every command already shares.
    #[tokio::test]
    async fn drift_and_apply_refuse_a_symlink_to_an_unreadable_file_as_a_symlink() {
        let dirs = TestDirs::new();
        let destination = dirs.target_dir.join("destination");
        std::fs::write(&destination, "EXISTING").unwrap();
        let target = dirs.target_dir.join("config.toml");
        std::os::unix::fs::symlink(&destination, &target).unwrap();
        package_targeting(&dirs, "FROM REPO", &target);
        let Some(guard) = make_unreadable(&destination) else {
            skip("drift_and_apply_refuse_a_symlink_to_an_unreadable_file_as_a_symlink");
            return;
        };

        let drift = warning_messages(&collect_events(dirs.service().check_drift().await).await);
        let apply = warning_messages(
            &collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await,
        );

        assert_eq!(drift.len(), 1, "drift: {drift:?}");
        assert_eq!(apply.len(), 1, "apply: {apply:?}");
        assert_eq!(drift[0], apply[0]);
        assert!(
            apply[0].contains("is a symlink") && !apply[0].contains("could not be read"),
            "a symlinked target is refused as a symlink: {}",
            apply[0]
        );

        drop(guard);
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "EXISTING");
    }

    // A5. Not UTF-8 is not unreadable. The bytes were read, they differ, and
    // that is an ordinary conflict for the user to settle.
    #[tokio::test]
    async fn a_non_utf8_target_is_a_conflict_not_an_unreadable_one() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        let binary = [0xff_u8, 0xfe, 0x00, 0x41];
        std::fs::write(&target, binary).unwrap();
        package_targeting(&dirs, "FROM REPO", &target);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(count_of(&events, conflicted), 1, "got: {events:?}");
        assert!(
            !warning_messages(&events)
                .iter()
                .any(|w| w.contains("could not be read")),
            "the target was read: {events:?}"
        );
        // The diff shows the target's bytes, decoded lossily, as removed lines:
        // it is built from the bytes the checksum read, not from a second read
        // that defaults to empty and renders the whole file as an addition.
        let diff = events
            .iter()
            .find_map(|e| match e {
                PackageEvent::DotfileConflict {
                    detail: ConflictReport::Diff(diff),
                    ..
                } => Some(diff.as_str()),
                _ => None,
            })
            .expect("a conflict event");
        assert!(
            diff.lines()
                .any(|line| line.starts_with('-') && !line.starts_with("---")),
            "the diff must show what the target holds: {diff}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), binary);
    }
}

// What one read of a target says is there. Only the two errors proving nothing can
// be at the path read as absent; a directory is named as one; anything else leaves
// the target unknown, and an unknown target is refused rather than written over.
mod target_classification {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    const DIRECTORY: &str = "a directory is at the target";

    fn package_targeting(dirs: &TestDirs, content: &str, target: &Path) {
        let source = dirs.package_dir.join("myapp/config.toml");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(source, content).unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );
    }

    fn drift_types(events: &[PackageEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::DotfileDriftDetected { drift_type, .. } => {
                    Some(drift_type.to_string())
                }
                _ => None,
            })
            .collect()
    }

    // Restores a directory's mode on drop, so a failed assertion still leaves a
    // removable temporary directory.
    struct RestoreMode(PathBuf);

    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    // A directory at a repository-file target is named as one by apply, drift and
    // track, rather than as a read that failed with "Is a directory".
    #[tokio::test]
    async fn a_directory_at_a_target_is_named_by_apply_drift_and_track() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        std::fs::create_dir_all(target.join("inner")).unwrap();
        package_targeting(&dirs, "FROM REPO", &target);

        let apply = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let drift = collect_events(dirs.service().check_drift().await).await;

        for (command, warnings) in [
            ("apply", warning_messages(&apply)),
            ("drift", warning_messages(&drift)),
        ] {
            assert!(
                warnings.iter().any(|w| w.contains(DIRECTORY)
                    && w.contains(target.to_str().unwrap())
                    && !w.contains("could not be read")),
                "{command} must name the directory: {warnings:?}"
            );
        }
        assert_eq!(refused_count(&apply), 1);
        assert_eq!(
            drift_summary(&drift),
            (0, 0, 1),
            "(drifted, total, refused)"
        );
        assert!(target.join("inner").exists(), "the directory is left alone");

        // Another directory, since the package already deploys `target` and track
        // refuses a file another spec deploys before it looks at what is there.
        let untracked = dirs.target_dir.join("other.toml");
        std::fs::create_dir_all(untracked.join("inner")).unwrap();
        let track = track_events(
            &dirs.service_with_dotfiles(),
            "other",
            untracked.to_str().unwrap(),
        )
        .await;
        let message = failure_message(&track);
        assert!(
            message.contains(DIRECTORY) && !message.contains("Cannot read"),
            "track must name the directory: {message}"
        );
    }

    // A file gone between the guard and the read deploys, as an absent one does.
    // The file is there for the guard, so a probe-then-read classifier would have
    // called it present and refused the failed read.
    #[tokio::test]
    async fn a_target_that_vanishes_before_the_read_deploys() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        std::fs::write(&target, "WAS HERE").unwrap();
        package_targeting(&dirs, "FROM REPO", &target);

        let fs = test_common::PlantsBeforeWrite::vanishing_at_first_read(&target);
        let events = collect_events(
            dirs.service_with_fs(fs.clone(), FakeCommandRunner::new())
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert!(fs.vanished(), "control: the read was reached");
        assert_eq!(refused_count(&events), 0, "{:?}", warning_messages(&events));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. })),
            "an absent target deploys: {events:?}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "FROM REPO");
    }

    // Below a regular file nothing can be written, which is the one condition
    // whichever path meets it: apply refuses it before any write, as the secret
    // path does, and drift refuses it rather than calling it untracked. It is not
    // "could not be read", which would claim something is there.
    #[tokio::test]
    async fn a_target_below_a_regular_file_is_refused_before_any_write() {
        let dirs = TestDirs::new();
        let file = dirs.target_dir.join("a-file");
        std::fs::write(&file, "PLAIN").unwrap();
        let target = file.join("config.toml");
        package_targeting(&dirs, "FROM REPO", &target);

        let apply = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let drift = collect_events(dirs.service().check_drift().await).await;

        let below = vec![(Condition::NotADirectory, Location::AboveTarget)];
        assert_eq!(refusals(&apply), below, "{:?}", warning_messages(&apply));
        assert_eq!(refused_count(&apply), 1);
        // Refused before the write, not by it: the writer's own refusal of the
        // same state comes after `dotfile_deploying`.
        assert!(
            !apply
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDeploying { .. })),
            "refused before any write: {apply:?}"
        );
        let warnings = warning_messages(&apply);
        assert!(
            warnings.iter().all(|w| !w.contains("could not be read")),
            "nothing is there to fail a read: {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("which is not a directory") && !w.contains("Failed")),
            "named as what is there, not as a failed write: {warnings:?}"
        );
        assert_eq!(refusals(&drift), below);
        assert!(drift_types(&drift).is_empty(), "{:?}", drift_types(&drift));
        assert_eq!(
            drift_summary(&drift),
            (0, 0, 1),
            "(drifted, total, refused)"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "PLAIN");
    }

    // A parent selfie cannot search hides what is at the target, so the target is
    // unknown, not absent: refused as unreadable by apply and by drift.
    #[tokio::test]
    async fn a_target_behind_a_parent_that_denies_access_is_unreadable() {
        let dirs = TestDirs::new();
        let locked = dirs.target_dir.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        let target = locked.join("config.toml");
        std::fs::write(&target, "HIDDEN").unwrap();
        package_targeting(&dirs, "FROM REPO", &target);

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let restore = RestoreMode(locked.clone());
        if std::fs::read(&target).is_ok() {
            eprintln!(
                "SKIP a_target_behind_a_parent_that_denies_access_is_unreadable: running as \
                 root, mode bits ignored"
            );
            return;
        }

        let apply = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let drift = collect_events(dirs.service().check_drift().await).await;
        drop(restore);

        let warnings = warning_messages(&apply);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("could not be read") && w.contains("ermission denied")),
            "apply must refuse it as unreadable: {warnings:?}"
        );
        assert_eq!(refused_count(&apply), 1);
        assert_eq!(
            drift_summary(&drift),
            (0, 0, 1),
            "(drifted, total, refused)"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "HIDDEN");
    }

    // A loop above the target leaves it unknown too, never absent.
    #[tokio::test]
    async fn a_target_below_a_symlink_loop_is_unreadable() {
        let dirs = TestDirs::new();
        let looped = dirs.target_dir.join("loop");
        std::os::unix::fs::symlink(&looped, &looped).unwrap();
        let target = looped.join("config.toml");
        package_targeting(&dirs, "FROM REPO", &target);

        let apply = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let drift = collect_events(dirs.service().check_drift().await).await;

        let warnings = warning_messages(&apply);
        assert!(
            warnings.iter().any(|w| w.contains("could not be read")),
            "apply must refuse it as unreadable: {warnings:?}"
        );
        assert_eq!(refused_count(&apply), 1);
        assert!(
            !apply
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. })),
            "nothing is deployed below a loop"
        );
        assert_eq!(
            drift_summary(&drift),
            (0, 0, 1),
            "(drifted, total, refused)"
        );
    }

    // A directory put at a secret target while its command ran. The pre-command
    // check saw none, so the command ran; the read after it names the directory and
    // refuses, and the resolver is never asked to overwrite one.
    #[tokio::test]
    async fn a_directory_appearing_at_a_secret_target_during_the_resolve_is_refused() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::create_dir_all(target.join("inner")).unwrap();
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - command: \"op read x\"\n    target: \"{}\"\n",
            target.display()
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

        let runner = FakeCommandRunner::new().succeeding("op read x", b"TOKEN-VALUE");
        let counted = runner.clone();
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let options = counting_resolver(&asked);
        let events = collect_events(
            dirs.service_with_fs(
                RecordsTargetReads::new().blind_to_directory_at(&target),
                runner,
            )
            .apply_all(options)
            .await,
        )
        .await;

        assert_eq!(
            counted.call_count(),
            1,
            "control: the pre-command check was blinded"
        );
        assert_eq!(
            asked.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the resolver must not be asked"
        );
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains(DIRECTORY)),
            "the refusal must name the directory: {warnings:?}"
        );
        // A refusal, so nothing is written.
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. })),
            "nothing is deployed: {events:?}"
        );
        assert!(target.join("inner").exists(), "the directory is left alone");
    }
}

// The target read refuses a link or a fifo itself, so no earlier look has to be
// current for a read to be safe. Each test stages a look that missed what is there
// and asserts the read, or the look it backs up, still refused.
mod target_reads_never_follow {
    use super::*;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    const DEADLINE: Duration = Duration::from_secs(10);
    const TOKEN: &str = "TOKEN-VALUE-PLANTED-RACE";

    fn make_fifo(path: &Path) {
        nix::unistd::mkfifo(path, nix::sys::stat::Mode::S_IRWXU).unwrap();
    }

    // A package with a repository-file entry for each target in `targets`.
    fn repo_package(dirs: &TestDirs, targets: &[&Path]) {
        let mut entries = Vec::new();
        for (i, target) in targets.iter().enumerate() {
            let source = format!("myapp/file{i}.toml");
            let path = dirs.package_dir.join(&source);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "FROM REPO").unwrap();
            entries.push((source, target.to_str().unwrap().to_string()));
        }
        let pairs: Vec<(&str, &str)> = entries
            .iter()
            .map(|(source, target)| (source.as_str(), target.as_str()))
            .collect();
        create_package_with_dotfiles(&dirs.package_dir, "myapp", &pairs);
    }

    fn provider_package(dirs: &TestDirs, target: &Path) {
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - command: \"op read x\"\n    target: \"{}\"\n",
            target.display()
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();
    }

    // A link that appears after the secret path's second look. The read finds it,
    // the look after the read confirms it, and it is replaced without its
    // destination ever reaching the resolver.
    #[tokio::test]
    async fn a_link_planted_after_the_last_look_is_replaced_not_read() {
        let dirs = TestDirs::new();
        let destination = dirs.target_dir.join("destination");
        std::fs::write(&destination, "SOMEONE ELSE'S").unwrap();
        let target = dirs.target_dir.join("credentials");
        std::os::unix::fs::symlink(&destination, &target).unwrap();
        provider_package(&dirs, &target);

        let fs = RecordsTargetReads::new().blind_to_symlinks_for(&target, 2);
        let runner = FakeCommandRunner::new().succeeding("op read x", TOKEN.as_bytes());
        let asked = Arc::new(AtomicUsize::new(0));
        let events = collect_events(
            dirs.service_with_fs(fs.clone(), runner)
                .apply_all(counting_resolver(&asked))
                .await,
        )
        .await;

        assert!(fs.read(&target), "control: the read was reached");
        assert_eq!(asked.load(Ordering::SeqCst), 0, "the resolver was asked");
        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("Replaced") && w.contains("which was a symlink")),
            "the replacement must be reported: {warnings:?}"
        );
        assert!(
            !std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link must be replaced"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), TOKEN);
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "SOMEONE ELSE'S"
        );
    }

    // Nothing waits between a deploy decided without a prompt and its write, so the
    // copy taken before the overwrite is made from the bytes the decision read: the
    // target is read once, and the copy still holds what the write destroys.
    #[tokio::test]
    async fn a_deploy_without_a_prompt_reads_its_target_once() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        repo_package(&dirs, &[&target]);
        let first = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        assert_eq!(refused_count(&first), 0, "control: the first apply deploys");
        std::fs::write(dirs.package_dir.join("myapp/file0.toml"), "V2").unwrap();

        let fs = RecordsTargetReads::new();
        let events = collect_events(
            dirs.service_with_fs(fs.clone(), FakeCommandRunner::new())
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(
            fs.reads_of(&target),
            1,
            "the target was read again after the decision"
        );
        let backup = events
            .iter()
            .find_map(|e| match e {
                PackageEvent::DotfileDeployed { backup, .. } => backup.clone(),
                _ => None,
            })
            .expect("the overwrite kept a copy");
        assert_eq!(std::fs::read_to_string(backup).unwrap(), "FROM REPO");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "V2");
    }

    // A link the read found, gone by the look after it: something else, here the
    // user's own file, took its place. That file is read again and compared, and the
    // conflict goes to the resolver; it is never written over as the link it replaced.
    #[tokio::test]
    async fn a_file_that_replaced_a_link_after_the_read_is_compared_not_overwritten() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "USER FILE").unwrap();
        provider_package(&dirs, &target);

        let fs = RecordsTargetReads::new().staged_read(
            &target,
            selfie::fs::TargetRead::Link {
                points_to: Some(dirs.target_dir.join("elsewhere")),
            },
        );
        // Declines, so the file must survive: only a user's accept may overwrite it.
        struct CountsAndDeclines(Arc<AtomicUsize>);
        impl selfie::dotfile_service::port::ConflictResolver for CountsAndDeclines {
            fn resolve(
                &self,
                _target: &str,
                _detail: selfie::dotfile_service::port::ConflictDetail<'_>,
            ) -> selfie::dotfile_service::port::ConflictResolution {
                self.0.fetch_add(1, Ordering::SeqCst);
                selfie::dotfile_service::port::ConflictResolution::Skip
            }
        }

        let runner = FakeCommandRunner::new().succeeding("op read x", TOKEN.as_bytes());
        let asked = Arc::new(AtomicUsize::new(0));
        let options = ApplyOptions {
            conflict_resolver: Some(Arc::new(CountsAndDeclines(Arc::clone(&asked)))),
            ..Default::default()
        };
        let events = collect_events(
            dirs.service_with_fs(fs.clone(), runner)
                .apply_all(options)
                .await,
        )
        .await;

        assert_eq!(
            fs.reads_of(&target),
            2,
            "control: the staged link was read, then the file"
        );
        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "the conflict was not put to the resolver"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "USER FILE");
        let warnings = warning_messages(&events);
        assert!(
            !warnings.iter().any(|w| w.starts_with("Replaced")),
            "a file is not reported as a replaced link: {warnings:?}"
        );
    }

    // A link swapped in after the read, to an owner-only file already holding the
    // resolved content. The owner-only check does not follow it, so the link is
    // replaced like any other rather than reported in sync on its destination's mode,
    // and the destination is left as it was.
    #[tokio::test]
    async fn a_link_swapped_in_before_the_mode_check_is_replaced_not_reported_in_sync() {
        use std::os::unix::fs::PermissionsExt as _;

        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, TOKEN).unwrap();
        let destination = dirs.target_dir.join("elsewhere");
        std::fs::write(&destination, TOKEN).unwrap();
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o600)).unwrap();
        provider_package(&dirs, &target);

        let fs = RecordsTargetReads::new().link_before_mode_check(&target, &destination);
        let runner = FakeCommandRunner::new().succeeding("op read x", TOKEN.as_bytes());
        let events = collect_events(
            dirs.service_with_fs(fs.clone(), runner)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert!(
            fs.read(&target),
            "control: the target was read before the swap"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                PackageEvent::DotfileSkipped { reason, .. } if matches!(reason, SkipReason::InSync | SkipReason::PermissionsTightened)
            )),
            "a link must not be reported in sync: {events:?}"
        );
        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("Replaced") && w.contains("which was a symlink")),
            "the link must be replaced and said so: {warnings:?}"
        );
        let metadata = std::fs::symlink_metadata(&target).unwrap();
        assert!(
            !metadata.file_type().is_symlink(),
            "the link is still there"
        );
        assert_eq!(
            metadata.permissions().mode() & 0o077,
            0,
            "the replacement is owner-only"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), TOKEN);
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), TOKEN);
    }

    // A fifo that appears at a secret target while its command runs. The file on
    // disk is regular, so only the second look can refuse it: the read would
    // succeed. This is the second look's own test.
    #[test]
    fn an_irregular_target_planted_during_the_resolve_is_refused_at_the_second_look() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "OLD").unwrap();
        provider_package(&dirs, &target);

        let fs = RecordsTargetReads::new().fifo_on_second_look(&target);
        let runner = FakeCommandRunner::new().succeeding("op read x", TOKEN.as_bytes());
        let counted = runner.clone();
        let asked = Arc::new(AtomicUsize::new(0));
        let service = dirs.service_with_fs(fs.clone(), runner);
        let options = counting_resolver(&asked);
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.apply_all(options).await).await
        })
        .expect("the second look must not wait on the fifo");

        assert_eq!(counted.call_count(), 1, "control: the first look passed");
        assert!(
            !fs.read(&target),
            "the target was read after the second look"
        );
        assert_eq!(asked.load(Ordering::SeqCst), 0, "the resolver was asked");
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("named pipe (fifo)")),
            "the refusal must name the fifo: {warnings:?}"
        );
        // A refusal of what is there, not a failed write: nothing was written.
        assert_eq!(
            refusals(&events),
            vec![(Condition::Irregular, Location::Target)]
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "OLD");
    }

    // A link the repository-file guard missed is refused by the read, in the words
    // the guard would have used.
    #[tokio::test]
    async fn a_link_the_guard_missed_is_refused_by_the_read_as_a_link() {
        let dirs = TestDirs::new();
        let destination = dirs.target_dir.join("destination");
        std::fs::write(&destination, "FROM REPO").unwrap();
        let target = dirs.target_dir.join("config.toml");
        std::os::unix::fs::symlink(&destination, &target).unwrap();
        repo_package(&dirs, &[&target]);

        let fs = RecordsTargetReads::new().blind_to_symlinks();
        let events = collect_events(
            dirs.service_with_fs(fs.clone(), FakeCommandRunner::new())
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert!(fs.read(&target), "control: the read was reached");
        assert_eq!(refused_count(&events), 1);
        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("is a symlink") && !w.contains("could not be read")),
            "the read's refusal must be worded as the link: {warnings:?}"
        );
        // The read names the same condition the guard would have.
        assert_eq!(
            refusals(&events),
            vec![(Condition::Symlink, Location::Target)]
        );
    }

    // The guard's irregular question keeps a fifo from being opened at all, on
    // every path that reaches a target. The read would refuse one too, so only a
    // record of reads can tell the guard did its job. Each run also reads an
    // ordinary target, so the record is not empty for the wrong reason, and runs
    // through `within_deadline`, so losing both layers fails the test.

    #[test]
    fn apply_never_opens_a_fifo_target() {
        let dirs = TestDirs::new();
        let fifo = dirs.target_dir.join("fifo.toml");
        make_fifo(&fifo);
        let plain = dirs.target_dir.join("plain.toml");
        std::fs::write(&plain, "OTHER").unwrap();
        repo_package(&dirs, &[&fifo, &plain]);

        let fs = RecordsTargetReads::new();
        let service = dirs.service_with_fs(fs.clone(), FakeCommandRunner::new());
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.apply_all(ApplyOptions::default()).await).await
        })
        .expect("apply must not block on a fifo target");

        assert!(fs.read(&plain), "control: the plain target is read");
        assert!(!fs.read(&fifo), "the fifo was opened");
        assert!(refused_count(&events) >= 1);
    }

    #[test]
    fn drift_never_opens_a_fifo_target() {
        let dirs = TestDirs::new();
        let fifo = dirs.target_dir.join("fifo.toml");
        make_fifo(&fifo);
        let plain = dirs.target_dir.join("plain.toml");
        std::fs::write(&plain, "OTHER").unwrap();
        repo_package(&dirs, &[&fifo, &plain]);

        let fs = RecordsTargetReads::new();
        let service = dirs.service_with_fs(fs.clone(), FakeCommandRunner::new());
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.check_drift().await).await
        })
        .expect("drift must not block on a fifo target");

        assert!(fs.read(&plain), "control: the plain target is read");
        assert!(!fs.read(&fifo), "the fifo was opened");
        assert_eq!(drift_summary(&events).2, 1, "the fifo is refused");
    }

    #[test]
    fn track_never_opens_a_fifo_target() {
        let dirs = TestDirs::new();
        let fifo = dirs.target_dir.join("fifo.toml");
        make_fifo(&fifo);
        let plain = dirs.target_dir.join("plain.toml");
        std::fs::write(&plain, "OTHER").unwrap();

        create_package_with_dotfiles(&dirs.package_dir, "myapp", &[]);

        let fs = RecordsTargetReads::new();
        let service = dirs.service_with_fs(fs.clone(), FakeCommandRunner::new());
        let (fifo_arg, plain_arg) = (
            fifo.to_str().unwrap().to_string(),
            plain.to_str().unwrap().to_string(),
        );
        let (refused, tracked) = within_deadline(DEADLINE, move || async move {
            let refused = collect_events(service.track_for_package("myapp", &fifo_arg).await).await;
            let tracked =
                collect_events(service.track_for_package("myapp", &plain_arg).await).await;
            (refused, tracked)
        })
        .expect("track must not block on a fifo target");

        assert!(
            matches!(
                get_operation_result(&tracked),
                Some(OperationResult::Success(_))
            ),
            "control: the plain target tracks: {tracked:?}"
        );
        assert!(fs.read(&plain), "control: the plain target is read");
        assert!(!fs.read(&fifo), "the fifo was opened");
        assert!(
            failure_message(&refused).contains("named pipe (fifo)"),
            "{refused:?}"
        );
    }

    #[test]
    fn the_secret_path_never_opens_a_fifo_target() {
        let dirs = TestDirs::new();
        let fifo = dirs.target_dir.join("credentials");
        make_fifo(&fifo);
        let plain = dirs.target_dir.join("plain.toml");
        std::fs::write(&plain, "OTHER").unwrap();
        // One package, the plain entry first, so the control is read before the
        // refused secret entry whatever `stop_on_error` says.
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/plain.toml"), "FROM REPO").unwrap();
        let yaml = format!(
            "name: myapp\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"myapp/plain.toml\"\n    target: \"{}\"\n  \
             - command: \"op read x\"\n    target: \"{}\"\n",
            plain.display(),
            fifo.display()
        );
        std::fs::write(dirs.package_dir.join("myapp.yml"), yaml).unwrap();

        let fs = RecordsTargetReads::new();
        let runner = FakeCommandRunner::new().succeeding("op read x", TOKEN.as_bytes());
        let counted = runner.clone();
        let service = dirs.service_with_fs(fs.clone(), runner);
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.apply_all(ApplyOptions::default()).await).await
        })
        .expect("apply must not block on a fifo target");

        assert!(fs.read(&plain), "control: the plain target is read");
        assert!(!fs.read(&fifo), "the fifo was opened");
        assert_eq!(counted.call_count(), 0, "no command runs for a fifo target");
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("named pipe (fifo)")),
            "{warnings:?}"
        );
    }

    // A fifo put at the target while the user sat at the conflict prompt. The copy
    // taken before the overwrite asks the guard again, so the fifo is refused without
    // being opened: the target is read once, for the prompt, and never after it.
    #[test]
    fn a_fifo_planted_during_the_prompt_is_never_opened() {
        use selfie::dotfile_service::port::{ConflictDetail, ConflictResolution, ConflictResolver};
        use std::os::unix::fs::FileTypeExt as _;

        struct PlantsFifo(PathBuf);
        impl ConflictResolver for PlantsFifo {
            fn resolve(&self, _target: &str, _detail: ConflictDetail<'_>) -> ConflictResolution {
                std::fs::remove_file(&self.0).unwrap();
                nix::unistd::mkfifo(&self.0, nix::sys::stat::Mode::S_IRWXU).unwrap();
                ConflictResolution::Accept
            }
        }

        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        std::fs::write(&target, "USER EDITED").unwrap();
        repo_package(&dirs, &[&target]);

        let fs = RecordsTargetReads::new();
        let service = dirs.service_with_fs(fs.clone(), FakeCommandRunner::new());
        let options = ApplyOptions {
            conflict_resolver: Some(Arc::new(PlantsFifo(target.clone()))),
            ..Default::default()
        };
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.apply_all(options).await).await
        })
        .expect("apply must not block on a fifo planted during the prompt");

        assert_eq!(
            fs.reads_of(&target),
            1,
            "the target was opened after the prompt"
        );
        assert_eq!(refused_count(&events), 1);
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("named pipe (fifo)")),
            "{warnings:?}"
        );
        assert!(
            std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_fifo(),
            "the fifo is left in place"
        );
    }

    // A link to a fifo put at a secret target after its second look. The read finds
    // the link, and the look it then takes names the fifo behind it, so the refusal
    // is worded as every look words one rather than as a failed write.
    #[test]
    fn a_link_to_a_fifo_found_by_the_read_is_refused_as_the_looks_refuse_it() {
        let dirs = TestDirs::new();
        let pipe = dirs.target_dir.join("pipe");
        make_fifo(&pipe);
        let target = dirs.target_dir.join("credentials");
        std::os::unix::fs::symlink(&pipe, &target).unwrap();
        provider_package(&dirs, &target);

        let fs = RecordsTargetReads::new()
            .blind_to_symlinks()
            .irregular_blind_for(&target, 2);
        let runner = FakeCommandRunner::new().succeeding("op read x", TOKEN.as_bytes());
        let asked = Arc::new(AtomicUsize::new(0));
        let service = dirs.service_with_fs(fs.clone(), runner);
        let options = counting_resolver(&asked);
        let events = within_deadline(DEADLINE, move || async move {
            collect_events(service.apply_all(options).await).await
        })
        .expect("apply must not block on a fifo behind a link");

        assert!(fs.read(&target), "control: the read found the link");
        assert_eq!(asked.load(Ordering::SeqCst), 0, "the resolver was asked");
        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("Skipping") && w.contains("named pipe (fifo)")),
            "the refusal must be the guard's: {warnings:?}"
        );
        assert!(
            !warnings.iter().any(|w| w.contains("Failed to write")),
            "the writer must not be the one to refuse it: {warnings:?}"
        );
        assert!(
            std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link is left in place"
        );
    }
}

// A dry run writes nothing, so a repository-file conflict there is reported
// with its diff rather than put to the interactive resolver.
mod dry_run_conflicts {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // The conflict prompt would ask the user to decide an overwrite that will
    // not happen. The conflict is reported with its diff instead, which is what
    // a real run would put to the resolver.
    #[tokio::test]
    async fn a_dry_run_never_asks_the_resolver_about_a_repo_file_conflict() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        std::fs::write(&target, "EXISTING").unwrap();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "FROM REPO").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let asked = Arc::new(AtomicUsize::new(0));
        let options = ApplyOptions {
            dry_run: true,
            conflict_resolver: Some(Arc::new(Counting(Arc::clone(&asked)))),
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "a dry run prompts for nothing"
        );
        let conflicts: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                PackageEvent::DotfileConflict {
                    detail: ConflictReport::Diff(diff),
                    ..
                } => Some(diff.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(conflicts.len(), 1, "got: {events:?}");
        assert!(
            conflicts[0].contains("+FROM REPO"),
            "the conflict carries the diff a real run would show: {}",
            conflicts[0]
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. }))
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "EXISTING");
    }
}

// ── DotfileService::list ────────────────────────────────────────────────────
//
// The listing exists so both adapters stop reading the repositories themselves.
// What matters at this level is what reaches the stream, because that is all an
// adapter has: the entries, and every spec selfie could not read.

#[tokio::test]
async fn list_returns_entries_from_both_directories() {
    let dirs = TestDirs::new();
    write_package_yaml(
        &dirs.package_dir,
        "bat",
        "name: bat\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  - source: \
         bat.conf\n    target: ~/.config/bat/config\n",
    );
    write_package_yaml(
        &dirs.dotfiles_dir,
        "fish",
        "name: fish\ndotfiles:\n  - source: config.fish\n    target: ~/.config/fish/config.fish\n",
    );

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    let listed = events
        .iter()
        .find_map(|e| match e {
            PackageEvent::DotfileListLoaded { dotfile_list, .. } => Some(dotfile_list),
            _ => None,
        })
        .expect("the listing must be emitted");

    let mut names: Vec<&str> = listed
        .packages
        .iter()
        .map(selfie::package::Package::name)
        .collect();
    names.sort_unstable();
    assert_eq!(names, vec!["bat", "fish"]);

    // Each package carries where it was read from, so an adapter labels a row
    // from the package rather than from whichever loop it is standing in.
    let origins: Vec<_> = listed
        .packages
        .iter()
        .map(selfie::package::Package::origin)
        .collect();
    assert!(origins.contains(&SpecOrigin::PackageDirectory));
    assert!(origins.contains(&SpecOrigin::DotfilesDirectory));

    assert!(matches!(
        get_operation_result(&events),
        Some(OperationResult::Success(_))
    ));
}

// A spec that did not parse leaves as a typed event, and the rest of the
// listing still arrives. Reporting it must not cost the caller the packages it
// could read.
#[tokio::test]
async fn list_reports_a_spec_it_could_not_read() {
    let dirs = TestDirs::new();
    write_package_yaml(
        &dirs.package_dir,
        "bat",
        "name: bat\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  - source: \
         bat.conf\n    target: ~/.config/bat/config\n",
    );
    write_package_yaml(&dirs.package_dir, "brokenpkg", "{{{\n");

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    let skipped: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            PackageEvent::SpecSkipped { error, .. } => Some(error),
            _ => None,
        })
        .collect();

    assert_eq!(skipped.len(), 1, "the unreadable spec must be reported");
    assert!(
        skipped[0].package_path().ends_with("brokenpkg.yml"),
        "got: {}",
        skipped[0].package_path().display()
    );

    let listed = events
        .iter()
        .find_map(|e| match e {
            PackageEvent::DotfileListLoaded { dotfile_list, .. } => Some(dotfile_list),
            _ => None,
        })
        .expect("the listing must still arrive");
    assert_eq!(listed.packages.len(), 1);
    assert_eq!(listed.packages[0].name(), "bat");
}

// The control for the two above: a package declaring no dotfiles is not a row,
// and a clean directory reports nothing skipped. Without this, a listing that
// returned everything or reported everything would satisfy both.
#[tokio::test]
async fn list_omits_packages_with_no_dotfiles_and_reports_nothing_skipped() {
    let dirs = TestDirs::new();
    write_package_yaml(
        &dirs.package_dir,
        "ripgrep",
        "name: ripgrep\nenvironments:\n  test:\n    install: \"true\"\n",
    );

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PackageEvent::SpecSkipped { .. })),
        "a readable directory has nothing to skip"
    );

    let listed = events
        .iter()
        .find_map(|e| match e {
            PackageEvent::DotfileListLoaded { dotfile_list, .. } => Some(dotfile_list),
            _ => None,
        })
        .expect("the listing must be emitted even when empty");
    assert!(listed.packages.is_empty());
}

// A package spec that declares no environment is refused by apply everywhere,
// so the listing refuses it as well, entries and all. The same bytes in the
// dotfiles directory are a standalone spec, which declares none by design and
// still lists.
#[tokio::test]
async fn list_refuses_a_package_spec_declaring_no_environment() {
    let dirs = TestDirs::new();
    let no_environment =
        "name: NAME\ndotfiles:\n  - source: NAME.conf\n    target: ~/.config/NAME/config\n";
    write_package_yaml(
        &dirs.package_dir,
        "noenv",
        &no_environment.replace("NAME", "noenv"),
    );
    write_package_yaml(
        &dirs.dotfiles_dir,
        "gemrc",
        &no_environment.replace("NAME", "gemrc"),
    );

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    let listed = events
        .iter()
        .find_map(|e| match e {
            PackageEvent::DotfileListLoaded { dotfile_list, .. } => Some(dotfile_list),
            _ => None,
        })
        .expect("the listing must be emitted");
    let names: Vec<&str> = listed
        .packages
        .iter()
        .map(selfie::package::Package::name)
        .collect();
    assert_eq!(names, ["gemrc"]);
    let refused: Vec<(&str, selfie::package::event::RefusalKind)> = listed
        .refused
        .iter()
        .map(|spec| (spec.package_name.as_str(), spec.kind))
        .collect();
    assert_eq!(
        refused,
        [("noenv", selfie::package::event::RefusalKind::NoEnvironments)]
    );
    assert!(
        listed.refused[0].reason.to_string().contains("environment"),
        "the reason must name what is missing, got: {}",
        listed.refused[0].reason
    );
}

// A listing that fails outright is a failure, not an empty answer. Reporting it
// as success with no entries is indistinguishable, to a caller with no stderr,
// from a directory that genuinely holds no dotfiles.
#[tokio::test]
async fn list_reports_a_listing_it_could_not_perform() {
    let dirs = TestDirs::new();
    // The directory the service was pointed at is gone by the time it looks.
    std::fs::remove_dir_all(&dirs.package_dir).unwrap();

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    match get_operation_result(&events) {
        Some(OperationResult::Failure(failure)) => {
            let rendered = failure.to_string();
            assert!(
                rendered.contains("packages"),
                "the failure must name the directory, got: {rendered}"
            );
        }
        other => panic!("a failed listing must not report success, got: {other:?}"),
    }

    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PackageEvent::DotfileListLoaded { .. })),
        "no listing should be emitted when the listing failed"
    );
}

// Test directories whose dotfiles directory is mode 0o000 until this is
// dropped. Restoring in `Drop` runs before the `TestDirs` field is dropped, so
// the temp directory can still be removed when an assertion panics first.
struct UnlistableDotfilesDirectory(TestDirs);

impl std::ops::Deref for UnlistableDotfilesDirectory {
    type Target = TestDirs;

    fn deref(&self) -> &TestDirs {
        &self.0
    }
}

impl Drop for UnlistableDotfilesDirectory {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        // Ignored on failure: panicking in `Drop` during an unwind aborts the
        // test binary, which would hide the assertion that started the unwind.
        let _ =
            std::fs::set_permissions(&self.0.dotfiles_dir, std::fs::Permissions::from_mode(0o755));
    }
}

// A package with one deployable dotfile, and a dotfiles directory that exists
// and cannot be listed. `None` when running as root, which ignores the mode bits.
fn dirs_with_an_unlistable_dotfiles_directory() -> Option<(UnlistableDotfilesDirectory, PathBuf)> {
    use std::os::unix::fs::PermissionsExt as _;

    let dirs = TestDirs::new();
    std::fs::write(dirs.package_dir.join("bat.conf"), "theme = dark").unwrap();
    let target = dirs.target_dir.join("bat.conf");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "bat",
        &[("bat.conf", target.to_str().unwrap())],
    );
    std::fs::set_permissions(&dirs.dotfiles_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let dirs = UnlistableDotfilesDirectory(dirs);

    if std::fs::read_dir(&dirs.dotfiles_dir).is_ok() {
        return None;
    }
    Some((dirs, target))
}

// The regression guard for ADR-0005 decision 2: a directory selfie could not read is
// refused whether or not the user configured the path. Configuredness decides whether
// an **absence** is worth a word, and nothing else.
//
// The guard exists because the refusal and the absence warning are decided a few
// lines apart from the same fact. A change routing the refusal through the
// configured-or-not rule would make an unconfigured unlistable directory report
// success having read nothing, and nothing else in the suite would notice. Both
// halves are asserted in one test on purpose: what has to hold is that the two
// answers are the same.
#[tokio::test]
async fn an_unlistable_dotfiles_directory_is_refused_whether_or_not_it_is_configured() {
    let Some((dirs, _target)) = dirs_with_an_unlistable_dotfiles_directory() else {
        eprintln!(
            "SKIP an_unlistable_dotfiles_directory_is_refused_whether_or_not_it_is_configured"
        );
        return;
    };

    let configured = collect_events(
        dirs.service_with_dotfiles()
            .apply_all(ApplyOptions::default())
            .await,
    )
    .await;
    let unconfigured = collect_events(
        dirs.service_with_default_dotfiles()
            .apply_all(ApplyOptions::default())
            .await,
    )
    .await;

    assert_eq!(
        refused_count(&configured),
        1,
        "a configured unlistable directory must refuse: {configured:?}"
    );
    assert_eq!(
        refused_count(&unconfigured),
        refused_count(&configured),
        "the refusal must not depend on whether the path was configured: {unconfigured:?}"
    );
}

// The other half of the rule, and the reason it is not simply "always warn": an
// absent default is the ordinary state of anyone who keeps no standalone dotfiles,
// so it is silent, while an absent configured path is a mistake and is named.
#[tokio::test]
async fn an_absent_dotfiles_directory_is_reported_only_when_it_was_configured() {
    let dirs = TestDirs::new();
    std::fs::write(dirs.package_dir.join("bat.conf"), "theme = dark").unwrap();
    let target = dirs.target_dir.join("bat.conf");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "bat",
        &[("bat.conf", target.to_str().unwrap())],
    );
    std::fs::remove_dir_all(&dirs.dotfiles_dir).unwrap();

    let configured = collect_events(
        dirs.service_with_dotfiles()
            .apply_all(ApplyOptions::default())
            .await,
    )
    .await;
    let unconfigured = collect_events(
        dirs.service_with_default_dotfiles()
            .apply_all(ApplyOptions::default())
            .await,
    )
    .await;

    assert_eq!(
        dotfiles_directory_warnings(&configured).len(),
        1,
        "a configured path that is not there is a mistake worth naming: {configured:?}"
    );
    assert!(
        dotfiles_directory_warnings(&unconfigured).is_empty(),
        "an absent default is the ordinary case and must stay silent: {unconfigured:?}"
    );
    assert_eq!(
        refused_count(&configured),
        0,
        "an absence holds nothing, so there is nothing to refuse: {configured:?}"
    );
    assert_eq!(refused_count(&unconfigured), 0, "events: {unconfigured:?}");
}

// Every standalone dotfile in an unlistable directory was asked for and none can
// deploy, so the run carries a refusal. The package dotfile still deploys, which
// is what keeps this a refusal rather than a failure.
#[tokio::test]
async fn apply_all_counts_an_unlistable_dotfiles_directory_as_a_refusal() {
    let Some((dirs, target)) = dirs_with_an_unlistable_dotfiles_directory() else {
        eprintln!("SKIP apply_all_counts_an_unlistable_dotfiles_directory_as_a_refusal");
        return;
    };

    let events = collect_events(
        dirs.service_with_dotfiles()
            .apply_all(ApplyOptions::default())
            .await,
    )
    .await;

    assert_eq!(refused_count(&events), 1, "events: {events:?}");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "theme = dark",
        "the package dotfile must still deploy"
    );
}

// A named apply that matches a package outside the directory lost nothing to it,
// so the run is not refused.
#[tokio::test]
async fn apply_by_name_is_not_refused_over_an_unlistable_dotfiles_directory() {
    let Some((dirs, target)) = dirs_with_an_unlistable_dotfiles_directory() else {
        eprintln!("SKIP apply_by_name_is_not_refused_over_an_unlistable_dotfiles_directory");
        return;
    };

    let events = collect_events(
        dirs.service_with_dotfiles()
            .apply("bat", ApplyOptions::default())
            .await,
    )
    .await;

    assert_eq!(refused_count(&events), 0, "events: {events:?}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "theme = dark");
}

// A dangling symlink at the configured dotfiles directory. The user-visible half of
// the same defect: apply reported "does not exist" and offered `mkdir -p`, which
// fails with "No such file or directory" against a path where a link already sits.
//
// Asserts the sentence and the hint's absence rather than the warning's presence,
// because the merge-base binary also warns here and also carries on.
#[tokio::test]
async fn apply_all_names_a_dangling_symlink_at_the_dotfiles_directory() {
    let dirs = TestDirs::new();
    std::fs::write(dirs.package_dir.join("bat.conf"), "theme = dark").unwrap();
    let target = dirs.target_dir.join("bat.conf");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "bat",
        &[("bat.conf", target.to_str().unwrap())],
    );
    let service = dirs.service_with_dotfiles();
    std::fs::remove_dir_all(&dirs.dotfiles_dir).unwrap();
    let destination = dirs.dotfiles_dir.parent().unwrap().join("moved-away");
    std::os::unix::fs::symlink(&destination, &dirs.dotfiles_dir).unwrap();

    let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

    assert_eq!(refused_count(&events), 0, "events: {events:?}");
    let warnings = dotfiles_directory_warnings(&events);
    assert_eq!(warnings.len(), 1, "events: {events:?}");
    assert!(
        warnings[0].contains("is a symlink to nothing"),
        "got: {}",
        warnings[0]
    );
    assert!(
        warnings[0].contains(&destination.display().to_string()),
        "the destination the user has to fix must be named, got: {}",
        warnings[0]
    );
    assert!(
        !warnings[0].contains("mkdir"),
        "mkdir -p cannot create a path a link already occupies, got: {}",
        warnings[0]
    );
    assert!(
        !warnings[0].contains("does not exist"),
        "the path exists; its destination does not, got: {}",
        warnings[0]
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "theme = dark");
}

// A plain file at the configured dotfiles directory. `mkdir -p` fails with "File
// exists" here, so the sentence names what is there instead of offering it.
#[tokio::test]
async fn apply_all_names_a_plain_file_at_the_dotfiles_directory() {
    let dirs = TestDirs::new();
    std::fs::write(dirs.package_dir.join("bat.conf"), "theme = dark").unwrap();
    let target = dirs.target_dir.join("bat.conf");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "bat",
        &[("bat.conf", target.to_str().unwrap())],
    );
    let service = dirs.service_with_dotfiles();
    std::fs::remove_dir_all(&dirs.dotfiles_dir).unwrap();
    std::fs::write(&dirs.dotfiles_dir, "not a directory").unwrap();

    let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

    assert_eq!(refused_count(&events), 0, "events: {events:?}");
    let warnings = dotfiles_directory_warnings(&events);
    assert_eq!(warnings.len(), 1, "events: {events:?}");
    assert!(
        warnings[0].contains("is not a directory, it is a regular file"),
        "got: {}",
        warnings[0]
    );
    assert!(
        !warnings[0].contains("mkdir"),
        "mkdir -p fails with \"File exists\" here, got: {}",
        warnings[0]
    );
}

// A configured dotfiles directory that is not there is reported and carries on:
// it holds nothing, so there is nothing to refuse.
#[tokio::test]
async fn apply_all_is_not_refused_when_the_dotfiles_directory_is_gone() {
    let dirs = TestDirs::new();
    std::fs::write(dirs.package_dir.join("bat.conf"), "theme = dark").unwrap();
    let target = dirs.target_dir.join("bat.conf");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "bat",
        &[("bat.conf", target.to_str().unwrap())],
    );
    let service = dirs.service_with_dotfiles();
    std::fs::remove_dir_all(&dirs.dotfiles_dir).unwrap();

    let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

    assert_eq!(refused_count(&events), 0, "events: {events:?}");
    let warnings = dotfiles_directory_warnings(&events);
    assert_eq!(warnings.len(), 1, "events: {events:?}");
    assert!(
        warnings[0].starts_with("Dotfiles directory ")
            && warnings[0].contains(&format!("{} does not exist", dirs.dotfiles_dir.display()))
            && warnings[0].contains("standalone dotfiles will not be read"),
        "got: {}",
        warnings[0]
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "theme = dark");
}

#[tokio::test]
async fn drift_counts_an_unlistable_dotfiles_directory_as_a_refusal() {
    let Some((dirs, _target)) = dirs_with_an_unlistable_dotfiles_directory() else {
        eprintln!("SKIP drift_counts_an_unlistable_dotfiles_directory_as_a_refusal");
        return;
    };

    let events = collect_events(dirs.service_with_dotfiles().check_drift().await).await;

    match get_operation_result(&events) {
        Some(OperationResult::Success(OperationSuccess::DotfileDriftChecked {
            refused_count,
            total_count,
            ..
        })) => {
            assert_eq!(*refused_count, 1, "events: {events:?}");
            assert_eq!(
                *total_count, 1,
                "the package dotfile must still be checked; events: {events:?}"
            );
        }
        other => panic!("expected a drift check, got: {other:?}"),
    }
}

// A dotfiles directory that exists and cannot be listed is fatal to a LISTING,
// because the table would be missing every standalone entry. Apply and drift
// have the package dotfiles to act on, so they count it as a refusal instead.
#[tokio::test]
async fn list_fails_when_a_dotfiles_directory_cannot_be_listed() {
    let Some((dirs, _target)) = dirs_with_an_unlistable_dotfiles_directory() else {
        eprintln!("SKIP list_fails_when_a_dotfiles_directory_cannot_be_listed: still readable");
        return;
    };

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    assert!(
        matches!(
            get_operation_result(&events),
            Some(OperationResult::Failure(_))
        ),
        "an unlistable directory must not come back as a successful listing"
    );
}

// A configured dotfiles directory that is not there is reported, and the listing
// carries on past it. Only one that exists and cannot be listed fails a listing.
#[tokio::test]
async fn list_carries_on_when_the_dotfiles_directory_is_gone() {
    let dirs = TestDirs::new();
    let service = dirs.service_with_dotfiles();
    std::fs::remove_dir_all(&dirs.dotfiles_dir).unwrap();

    let events = collect_events(service.list().await).await;

    assert!(
        matches!(
            get_operation_result(&events),
            Some(OperationResult::Success(_))
        ),
        "events: {events:?}"
    );
    let warnings = dotfiles_directory_warnings(&events);
    assert_eq!(warnings.len(), 1, "events: {events:?}");
    assert!(
        warnings[0].starts_with("Dotfiles directory ")
            && warnings[0].contains(&format!("{} does not exist", dirs.dotfiles_dir.display()))
            && warnings[0].contains("standalone dotfiles will not be read"),
        "got: {}",
        warnings[0]
    );
}

#[tokio::test]
async fn drift_reports_a_configured_dotfiles_directory_that_is_gone_without_refusing() {
    let dirs = TestDirs::new();
    let service = dirs.service_with_dotfiles();
    std::fs::remove_dir_all(&dirs.dotfiles_dir).unwrap();

    let events = collect_events(service.check_drift().await).await;

    match get_operation_result(&events) {
        Some(OperationResult::Success(OperationSuccess::DotfileDriftChecked {
            refused_count,
            ..
        })) => assert_eq!(*refused_count, 0, "events: {events:?}"),
        other => panic!("expected a drift check, got: {other:?}"),
    }
    let warnings = dotfiles_directory_warnings(&events);
    assert_eq!(warnings.len(), 1, "events: {events:?}");
    assert!(
        warnings[0].contains(&format!("{} does not exist", dirs.dotfiles_dir.display())),
        "got: {}",
        warnings[0]
    );
}

// An unset default that is not there is the ordinary state of a setup with no
// standalone dotfiles. Saying so on every run would be noise people learn to
// ignore.
#[tokio::test]
async fn apply_all_says_nothing_about_an_unset_default_that_is_not_there() {
    let dirs = TestDirs::new();
    std::fs::write(dirs.package_dir.join("bat.conf"), "theme = dark").unwrap();
    let target = dirs.target_dir.join("bat.conf");
    create_package_with_dotfiles(
        &dirs.package_dir,
        "bat",
        &[("bat.conf", target.to_str().unwrap())],
    );
    std::fs::remove_dir_all(&dirs.dotfiles_dir).unwrap();

    let events = collect_events(
        dirs.service_with_default_dotfiles()
            .apply_all(ApplyOptions::default())
            .await,
    )
    .await;

    assert_eq!(refused_count(&events), 0, "events: {events:?}");
    assert!(
        dotfiles_directory_warnings(&events).is_empty(),
        "events: {events:?}"
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "theme = dark");
}

#[tokio::test]
async fn drift_says_nothing_about_an_unset_default_that_is_not_there() {
    let dirs = TestDirs::new();
    std::fs::remove_dir_all(&dirs.dotfiles_dir).unwrap();

    let events = collect_events(dirs.service_with_default_dotfiles().check_drift().await).await;

    match get_operation_result(&events) {
        Some(OperationResult::Success(OperationSuccess::DotfileDriftChecked {
            refused_count,
            ..
        })) => assert_eq!(*refused_count, 0, "events: {events:?}"),
        other => panic!("expected a drift check, got: {other:?}"),
    }
    assert!(
        dotfiles_directory_warnings(&events).is_empty(),
        "events: {events:?}"
    );
}

#[tokio::test]
async fn list_says_nothing_about_an_unset_default_that_is_not_there() {
    let dirs = TestDirs::new();
    std::fs::remove_dir_all(&dirs.dotfiles_dir).unwrap();

    let events = collect_events(dirs.service_with_default_dotfiles().list().await).await;

    assert!(
        matches!(
            get_operation_result(&events),
            Some(OperationResult::Success(_))
        ),
        "events: {events:?}"
    );
    assert!(
        dotfiles_directory_warnings(&events).is_empty(),
        "events: {events:?}"
    );
}

// A key that shadows `dotfiles:` leaves selfie reading an EMPTY list from a file
// that declares entries. Counting that as "this package has no dotfiles" is what
// sends a user looking for a dotfile the listing says does not exist, so the
// package is reported as refused rather than listed as bare.
#[tokio::test]
async fn list_reports_a_package_whose_dotfiles_key_is_shadowed() {
    let dirs = TestDirs::new();
    write_package_yaml(
        &dirs.package_dir,
        "bat",
        "name: bat\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  - source: \
         bat.conf\n    target: ~/.config/bat/config\n",
    );
    // `_dotfiles` is an anchor whose name collides with the real field, so the
    // list selfie reads is empty while the file declares an entry. A raw string
    // because YAML is indentation-sensitive and a continuation would eat it.
    write_package_yaml(
        &dirs.package_dir,
        "shadowed",
        r#"name: shadowed
_dotfiles: &d
  - source: a
    target: ~/.a
environments:
  test:
    install: "true"
"#,
    );

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    let listed = events
        .iter()
        .find_map(|e| match e {
            PackageEvent::DotfileListLoaded { dotfile_list, .. } => Some(dotfile_list),
            _ => None,
        })
        .expect("the listing must be emitted");

    assert_eq!(
        listed.refused.len(),
        1,
        "the shadowed package must be refused"
    );
    assert_eq!(listed.refused[0].package_name, "shadowed");
    assert!(
        listed.refused[0].reason.to_string().contains("_dotfiles"),
        "the reason must name the key, got: {}",
        listed.refused[0].reason
    );

    // The control: the readable package is still listed. Refusing one must not
    // cost the caller the rest.
    assert_eq!(listed.packages.len(), 1);
    assert_eq!(listed.packages[0].name(), "bat");

    // A refused spec leaves part of what the listing covers unanswered.
    let result = get_operation_result(&events).expect("no Completed event");
    assert_eq!(result.outcome(), selfie::package::event::Outcome::Found);
}

// Two files claiming one name are two refused rows and one unanswered package,
// and the summary names it.
#[tokio::test]
async fn list_counts_an_ambiguous_name_as_one_unanswered_package() {
    let dirs = TestDirs::new();
    let spec = "name: odd\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  \
                - source: a\n    target: ~/.a\n";
    std::fs::write(dirs.package_dir.join("odd.yaml"), spec).unwrap();
    std::fs::write(dirs.package_dir.join("odd.yml"), spec).unwrap();

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    let listed = events
        .iter()
        .find_map(|e| match e {
            PackageEvent::DotfileListLoaded { dotfile_list, .. } => Some(dotfile_list),
            _ => None,
        })
        .expect("the listing must be emitted");
    assert_eq!(listed.refused.len(), 2);
    let OperationResult::Success(success) = get_operation_result(&events).unwrap() else {
        panic!("the listing must complete");
    };
    assert_eq!(success.gaps().map(<[_]>::len), Some(1));
    assert_eq!(
        success.to_string(),
        "Listed dotfiles across 0 package(s); could not answer for: odd (refused)"
    );
}

// Files of one claimed name leave one gap even when one of them does not parse
// and the case of its stem differs from the other's.
#[tokio::test]
async fn list_gives_an_unparsable_file_and_its_namesake_one_gap() {
    let dirs = TestDirs::new();
    std::fs::write(dirs.package_dir.join("Odd.yaml"), "name: [unterminated\n").unwrap();
    std::fs::write(
        dirs.package_dir.join("odd.yml"),
        "name: odd\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  \
         - source: a\n    target: ~/.a\n",
    )
    .unwrap();

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    let OperationResult::Success(success) = get_operation_result(&events).unwrap() else {
        panic!("the listing must complete");
    };
    let gaps = success.gaps().unwrap();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0].package_name(), "odd");
}

// A standalone spec that does not parse is a gap whose error names the dotfiles
// directory, not the package directory.
#[tokio::test]
async fn list_names_the_dotfiles_directory_for_an_unparsable_standalone_spec() {
    let dirs = TestDirs::new();
    std::fs::write(dirs.dotfiles_dir.join("vim.yml"), "name: [unterminated\n").unwrap();

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    let OperationResult::Success(success) = get_operation_result(&events).unwrap() else {
        panic!("the listing must complete");
    };
    assert_eq!(success.outcome(), selfie::package::event::Outcome::Found);
    let gaps = success.gaps().unwrap();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0].package_name(), "vim");
    let reason = gaps[0].reason().to_string();
    assert!(
        reason.contains(&dirs.dotfiles_dir.display().to_string()),
        "{reason}"
    );
    // The directory the error records is the one the file was read from.
    let selfie::package::event::UnknownStatus::LookupFailed(failure) = gaps[0].reason() else {
        panic!("an unparsable spec is a failed lookup: {:?}", gaps[0]);
    };
    let selfie::package::port::PackageRepoError::PackageError(error) = failure.clone().into_error()
    else {
        panic!("the lookup failure carries a package error");
    };
    let selfie::package::port::PackageError::ParseError { packages_path, .. } = *error else {
        panic!("a YAML failure is a parse error");
    };
    assert_eq!(packages_path, dirs.dotfiles_dir);
}

// A name in both directories is listed as apply would use it: the packages/
// copy, with the warning apply gives about the dotfiles/ one it leaves out.
#[tokio::test]
async fn list_shows_what_apply_uses_for_a_name_in_both_directories() {
    let dirs = TestDirs::new();
    write_package_yaml(
        &dirs.package_dir,
        "shared",
        r#"name: shared
environments:
  test:
    install: "true"
dotfiles:
  - source: from-packages
    target: ~/.from-packages
"#,
    );
    write_package_yaml(
        &dirs.dotfiles_dir,
        "shared",
        r#"name: shared
dotfiles:
  - source: from-dotfiles
    target: ~/.from-dotfiles
"#,
    );

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    let listed = events
        .iter()
        .find_map(|e| match e {
            PackageEvent::DotfileListLoaded { dotfile_list, .. } => Some(dotfile_list),
            _ => None,
        })
        .expect("the listing must be emitted");
    let targets: Vec<&str> = listed
        .packages
        .iter()
        .flat_map(|p| p.dotfiles_with_scope().into_iter().map(|(_, e)| e.target()))
        .collect();
    assert_eq!(targets, ["~/.from-packages"], "{listed:?}");
    assert!(
        warning_messages(&events)
            .iter()
            .any(|w| w.starts_with("Duplicate name 'shared' found in both packages/ and dotfiles/")),
        "{events:?}"
    );
}

// One level down from the shadowed top level, and the same harm: a key inside an
// environment mapping empties that environment's list, so the listing would show
// the package as simply having no dotfiles there. `spec validate` already errors
// on this, so a listing that stayed silent disagreed with it.
#[tokio::test]
async fn list_reports_a_package_whose_environment_key_is_shadowed() {
    let dirs = TestDirs::new();
    write_package_yaml(
        &dirs.package_dir,
        "envshadow",
        r#"name: envshadow
environments:
  test:
    install: "true"
    _dotfiles: &d
      - source: hidden
        target: ~/.hidden
"#,
    );

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    let listed = events
        .iter()
        .find_map(|e| match e {
            PackageEvent::DotfileListLoaded { dotfile_list, .. } => Some(dotfile_list),
            _ => None,
        })
        .expect("the listing must be emitted");

    assert_eq!(
        listed.refused.len(),
        1,
        "the shadowed environment must be refused"
    );
    assert_eq!(listed.refused[0].package_name, "envshadow");
    assert!(
        listed.refused[0].reason.to_string().contains("_dotfiles"),
        "the reason must name the key, got: {}",
        listed.refused[0].reason
    );
}

// The listing spans every environment, so a name whose files declare dotfiles
// only for another environment, which apply here leaves unmentioned, is still
// refused rows.
#[tokio::test]
async fn list_refuses_an_ambiguous_name_with_dotfiles_only_elsewhere() {
    let dirs = TestDirs::new();
    for ext in ["yml", "yaml"] {
        std::fs::write(
            dirs.package_dir.join(format!("bat.{ext}")),
            "name: bat\nenvironments:\n  test:\n    install: \"true\"\n  other:\n    install: \"true\"\n    dotfiles:\n      - source: bat/rc\n        target: ~/.bat\n",
        )
        .unwrap();
    }

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    let listed = events
        .iter()
        .find_map(|e| match e {
            PackageEvent::DotfileListLoaded { dotfile_list, .. } => Some(dotfile_list),
            _ => None,
        })
        .expect("the listing must be emitted");
    assert_eq!(listed.refused.len(), 2, "{listed:?}");
    assert!(listed.refused.iter().all(|row| row.package_name == "bat"));
}

// Several files claiming one name deploy none of them, so the listing shows each
// as a refused row naming the files, rather than as dotfiles.
#[tokio::test]
async fn list_refuses_every_file_of_an_ambiguous_name() {
    let dirs = TestDirs::new();
    for ext in ["yml", "yaml"] {
        std::fs::write(
            dirs.package_dir.join(format!("bat.{ext}")),
            "name: bat\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  - source: bat/rc\n    target: ~/.bat\n",
        )
        .unwrap();
    }

    let events = collect_events(dirs.service_with_dotfiles().list().await).await;

    let listed = events
        .iter()
        .find_map(|e| match e {
            PackageEvent::DotfileListLoaded { dotfile_list, .. } => Some(dotfile_list),
            _ => None,
        })
        .expect("the listing must be emitted");
    assert!(listed.packages.is_empty(), "{listed:?}");
    assert_eq!(listed.refused.len(), 2, "{listed:?}");
    assert!(listed.refused.iter().all(|row| row.kind
        == selfie::package::event::RefusalKind::AmbiguousName
        && row.reason.to_string().contains("bat.yaml, bat.yml")));
}

// Copies of what a target held before an apply overwrote it.
//
// The invariant: an overwrite of a target whose content differs leaves a
// recoverable copy under the state directory. Everything else here bounds it —
// what is not copied, how many copies survive, and what happens when a copy
// cannot be made.
mod backups_before_overwrite {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn accepting() -> ApplyOptions {
        ApplyOptions {
            auto_accept: true,
            ..Default::default()
        }
    }

    // Every copy under the backups tree, as (path, content).
    //
    // Sorted by path, so a test reading one of several does not depend on
    // enumeration order.
    pub(super) fn copies(state_dir: &std::path::Path) -> Vec<(PathBuf, String)> {
        let root = state_dir.join("backups");
        if !root.exists() {
            return Vec::new();
        }
        let mut found: Vec<(PathBuf, String)> = std::fs::read_dir(&root)
            .unwrap()
            .flat_map(|target_dir| std::fs::read_dir(target_dir.unwrap().path()).unwrap())
            .map(|entry| {
                let path = entry.unwrap().path();
                let content = std::fs::read_to_string(&path).unwrap();
                (path, content)
            })
            .collect();
        found.sort();
        found
    }

    // What each deployment reported about a kept copy, in order.
    fn reported(events: &[PackageEvent]) -> Vec<Option<String>> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::DotfileDeployed { backup, .. } => Some(backup.clone()),
                _ => None,
            })
            .collect()
    }

    // A package named `name` with one repository-file dotfile pointing at
    // `target`, and `target` seeded with `target_content` when given.
    fn one_entry(
        dirs: &TestDirs,
        name: &str,
        source_content: &str,
        target: &std::path::Path,
        target_content: Option<&str>,
    ) {
        let source_dir = dirs.package_dir.join(name);
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("config.toml"), source_content).unwrap();
        let source = format!("{name}/config.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            name,
            &[(&source, target.to_str().unwrap())],
        );
        if let Some(content) = target_content {
            std::fs::write(target, content).unwrap();
        }
    }

    #[tokio::test]
    async fn an_accepted_overwrite_keeps_a_recoverable_copy_under_the_state_directory() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(
            &dirs,
            "myapp",
            "key = \"from-repo\"",
            &target,
            Some("key = \"hand-edited\""),
        );

        let events = collect_events(dirs.service().apply_all(accepting()).await).await;

        let kept = copies(&dirs.state_dir);
        assert_eq!(kept.len(), 1, "one copy per overwritten target: {kept:?}");
        assert_eq!(
            kept[0].1, "key = \"hand-edited\"",
            "the copy must hold what the target held"
        );
        // Control: the overwrite happened, so this is not a copy of a target
        // selfie decided to leave alone.
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "key = \"from-repo\""
        );
        // The control says what an ordinary write produces in this environment.
        // Under a umask of 077 an owner-only assertion passes whatever the code
        // does -- swapping the owner-only writer for the ordinary one goes
        // unnoticed -- so without this the test could be green while proving
        // nothing.
        let control = dirs.state_dir.join("control");
        std::fs::write(&control, b"x").unwrap();
        let control_mode = std::fs::metadata(&control).unwrap().permissions().mode();
        if control_mode & 0o077 == 0 {
            let message = "the ambient umask makes ordinary writes owner-only, so this \
                           cannot tell an owner-only write from a default one";
            assert!(
                std::env::var_os("CI").is_none(),
                "an_accepted_overwrite_keeps_a_recoverable_copy_under_the_state_directory: \
                 {message}"
            );
            eprintln!(
                "SKIP an_accepted_overwrite_keeps_a_recoverable_copy_under_the_state_directory: \
                 {message}"
            );
            return;
        }

        // Owner-only, like the state file beside it. Selfie cannot know that what
        // a user had at a target was not a credential.
        //
        // `& 0o077`, not `& 0o007`: group-readable exposes it to exactly the people
        // it is being kept from on a shared machine.
        let mode = std::fs::metadata(&kept[0].0).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o077,
            0,
            "group/other bits set on the copy: {:04o}",
            mode & 0o777
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. })),
            "the entry must have deployed: {events:?}"
        );
    }

    #[tokio::test]
    async fn the_deployed_event_names_the_backup() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "new", &target, Some("old"));

        let events = collect_events(dirs.service().apply_all(accepting()).await).await;

        let kept = copies(&dirs.state_dir);
        assert_eq!(kept.len(), 1, "{kept:?}");
        let named = reported(&events);
        assert_eq!(named.len(), 1, "one deployment: {named:?}");
        let named = named[0].as_ref().expect("the event must name the copy");
        assert_eq!(
            std::path::Path::new(named),
            kept[0].0,
            "the event must name the file that is on disk"
        );
    }

    // The commonest overwrite of all: the repository file changed, the target is
    // untouched, and selfie refreshes it with no prompt. Nothing asks the user,
    // so nothing else would tell them their old content had gone.
    #[tokio::test]
    async fn a_silent_refresh_of_a_tracked_target_keeps_a_copy_too() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "version-one", &target, None);

        let service = dirs.service();
        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "version-two").unwrap();

        // No `auto_accept` and no resolver: this must not be a conflict.
        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        let kept = copies(&dirs.state_dir);
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept[0].1, "version-one");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "version-two");
        assert!(
            reported(&events).iter().all(Option::is_some),
            "the refresh must name its copy: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_new_target_is_not_backed_up() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "fresh", &target, None);

        let events = collect_events(dirs.service().apply_all(accepting()).await).await;

        assert!(
            !dirs.state_dir.join("backups").exists(),
            "nothing was at the target, so there is nothing to keep"
        );
        assert_eq!(reported(&events), vec![None]);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "fresh");
    }

    // A control for the pair below it: an in-sync target is skipped, and a skip
    // writes nothing. It cannot fail on its own under a content-based rule, since
    // an in-sync target's bytes already equal the source's — which is what
    // `an_overwrite_with_identical_content_is_not_backed_up` exists to catch.
    #[tokio::test]
    async fn an_in_sync_target_is_not_backed_up() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "same", &target, Some("same"));

        let events = collect_events(dirs.service().apply_all(accepting()).await).await;

        assert!(!dirs.state_dir.join("backups").exists());
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileSkipped { .. })),
            "an in-sync target is skipped: {events:?}"
        );
    }

    // The write happens and there is still nothing to keep, because what is at
    // the target is already what is about to be written. A rule that copied
    // whenever a target existed and the decision was not `Skip` would keep a
    // pointless copy here, and every other test in this module would pass.
    #[tokio::test]
    async fn an_overwrite_with_identical_content_is_not_backed_up() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "version-one", &target, None);

        let service = dirs.service();
        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        // Both sides move to the same new content, so the recorded checksum
        // matches neither: `BothChanged`, which is a conflict.
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "version-two").unwrap();
        std::fs::write(&target, "version-two").unwrap();

        let events = collect_events(service.apply_all(accepting()).await).await;

        // Control: the write path really ran. Content equality alone cannot show
        // that, because the target would look the same either way.
        assert_eq!(
            reported(&events),
            vec![None],
            "the entry must have deployed and kept nothing: {events:?}"
        );
        assert!(!dirs.state_dir.join("backups").exists());
    }

    // The copy an earlier run made is the only record of content that is nowhere
    // else. A later overwrite that fails must not consume it: the copy it would
    // leave behind holds what is still sitting at the target, so trading one for
    // the other loses the user's file and gains a duplicate.
    #[tokio::test]
    async fn an_earlier_copy_survives_a_failed_overwrite() {
        let dirs = TestDirs::new();
        let holder = dirs.target_dir.join("sub");
        std::fs::create_dir_all(&holder).unwrap();
        let target = holder.join("config.toml");
        one_entry(&dirs, "myapp", "v1", &target, Some("USER-ORIGINAL"));

        let service = dirs.service();
        let _ = collect_events(service.apply_all(accepting()).await).await;
        assert_eq!(
            copies(&dirs.state_dir)
                .iter()
                .map(|(_, content)| content.as_str())
                .collect::<Vec<_>>(),
            vec!["USER-ORIGINAL"],
            "the first apply must have kept the user's content"
        );

        // Both halves, because the two writers fail on different things: writing a
        // target in place needs write permission on the file, and replacing it by
        // rename needs write permission on its directory. The target stays
        // readable and the state directory stays writable either way.
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "v2").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o400)).unwrap();
        std::fs::set_permissions(&holder, std::fs::Permissions::from_mode(0o500)).unwrap();
        let events = collect_events(service.apply_all(accepting()).await).await;
        std::fs::set_permissions(&holder, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Fails rather than passes vacuously if the write did not fail -- running
        // as root, where the mode above is not enforced.
        assert_eq!(
            failed_count(&events),
            1,
            "the target write had to fail for this test to mean anything: {events:?}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "v1");

        let after: Vec<String> = copies(&dirs.state_dir)
            .into_iter()
            .map(|(_, content)| content)
            .collect();
        assert!(
            after.iter().any(|content| content == "USER-ORIGINAL"),
            "the only copy of the user's content must survive a failed overwrite, got {after:?}"
        );
    }

    // A resolver that edits the target before accepting, standing in for a user who
    // changes the file while the prompt waits for them.
    struct EditsThenAccepts {
        target: PathBuf,
        content: &'static str,
    }

    impl selfie::dotfile_service::port::ConflictResolver for EditsThenAccepts {
        fn resolve(
            &self,
            _target: &str,
            _detail: selfie::dotfile_service::port::ConflictDetail<'_>,
        ) -> selfie::dotfile_service::port::ConflictResolution {
            std::fs::write(&self.target, self.content).unwrap();
            selfie::dotfile_service::port::ConflictResolution::Accept
        }
    }

    // The copy has to hold what the write destroys, not what the prompt showed.
    // An interactive resolver blocks for as long as the user takes, and the target
    // can change in that window -- so a copy taken from the bytes the deploy
    // decision was made on would preserve content still reachable on disk and lose
    // the content the write is about to overwrite.
    #[tokio::test]
    async fn the_copy_holds_the_bytes_the_write_destroys_not_the_ones_the_prompt_showed() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "from-repo", &target, Some("at-prompt-time"));

        let options = ApplyOptions {
            conflict_resolver: Some(std::sync::Arc::new(EditsThenAccepts {
                target: target.clone(),
                content: "edited-while-prompting",
            })),
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        // Control: the resolver ran and the write went ahead, so the run really did
        // reach the point where a copy is made.
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "from-repo");
        let kept = copies(&dirs.state_dir);
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(
            kept[0].1, "edited-while-prompting",
            "the copy must hold the bytes the write destroyed"
        );
        assert!(
            reported(&events).iter().all(Option::is_some),
            "the deployment must name its copy: {events:?}"
        );
    }

    // The target became unreadable while the prompt was open. Refusing leaves it
    // alone; writing would destroy content selfie cannot copy first.
    #[tokio::test]
    async fn a_target_that_becomes_unreadable_before_the_write_is_refused() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "from-repo", &target, Some("at-prompt-time"));

        // A directory at the path reads as unreadable rather than absent, and needs
        // no permission games, so it holds for root too.
        struct ReplacesWithADirectory(PathBuf);
        impl selfie::dotfile_service::port::ConflictResolver for ReplacesWithADirectory {
            fn resolve(
                &self,
                _target: &str,
                _detail: selfie::dotfile_service::port::ConflictDetail<'_>,
            ) -> selfie::dotfile_service::port::ConflictResolution {
                std::fs::remove_file(&self.0).unwrap();
                std::fs::create_dir(&self.0).unwrap();
                selfie::dotfile_service::port::ConflictResolution::Accept
            }
        }

        let options = ApplyOptions {
            conflict_resolver: Some(std::sync::Arc::new(ReplacesWithADirectory(target.clone()))),
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        assert_eq!(refused_count(&events), 1, "{events:?}");
        // Refused at the copy's read of the target, for what is there now.
        assert_eq!(
            refusals(&events),
            vec![(Condition::Directory, Location::Target)]
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. })),
            "nothing may be deployed over a target selfie cannot read: {events:?}"
        );
        assert!(target.is_dir(), "the target must be left as it was found");
        assert!(!dirs.state_dir.join("backups").exists());
    }

    // A preview writes nothing, copies included. Worth pinning separately from the
    // deploy path: the run still resolves a place to put a copy, so the only thing
    // stopping one is the dry-run return, and moving the copy above it would make
    // `--dry-run` write to the state directory.
    //
    // The fixture is a TRACKED entry whose source then changed, which is the one
    // shape that reaches the writer in a dry run with content at the target worth
    // copying. A conflicting target does not: a dry run accepts nothing, so it is
    // reported as a conflict and never reaches `perform_deploy` at all, and a test
    // built on one would pass without exercising the return it is named for.
    #[tokio::test]
    async fn a_dry_run_keeps_no_copy() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "v1", &target, None);

        // Deploy it for real, so the entry is tracked and the target holds content
        // an overwrite would otherwise copy aside.
        let _ = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "v1");

        std::fs::write(dirs.package_dir.join("myapp").join("config.toml"), "v2").unwrap();

        let options = ApplyOptions {
            dry_run: true,
            ..Default::default()
        };
        let events = collect_events(dirs.service().apply_all(options).await).await;

        assert!(
            !dirs.state_dir.join("backups").exists(),
            "a dry run must not write into the state directory"
        );
        // Control: the entry reached the writer and returned there, so the run did
        // not pass this test by skipping the entry for an unrelated reason.
        assert!(
            events.iter().any(
                |e| matches!(e, PackageEvent::DotfileSkipped { reason, .. } if *reason == SkipReason::DryRun)
            ),
            "the entry must have reached the dry-run return in the writer: {events:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "v1",
            "a dry run must not write"
        );
    }

    #[tokio::test]
    async fn the_second_overwrite_replaces_the_first_backup() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "version-one", &target, None);
        let service = dirs.service();

        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "version-two").unwrap();
        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "version-three").unwrap();
        let _ = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        let kept = copies(&dirs.state_dir);
        assert_eq!(
            kept.len(),
            1,
            "only the most recent copy survives: {kept:?}"
        );
        assert_eq!(
            kept[0].1, "version-two",
            "the surviving copy is the one the last overwrite displaced"
        );
    }

    // The contents of the copies under the backups tree, sorted.
    fn copied(dirs: &TestDirs) -> Vec<String> {
        let mut contents: Vec<String> = copies(&dirs.state_dir)
            .into_iter()
            .map(|(_, content)| content)
            .collect();
        contents.sort();
        contents
    }

    // The file a user had before selfie took the target over is nowhere else, so its
    // copy outlives every later overwrite. The copies those make still replace each
    // other, one of a target the user edited by hand included.
    #[tokio::test]
    async fn the_copy_of_an_untracked_target_is_never_pruned() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "repo-1", &target, Some("USER-ORIGINAL"));
        let source = dirs.package_dir.join("myapp/config.toml");
        let service = dirs.service();

        collect_events(service.apply_all(accepting()).await).await;
        assert_eq!(copied(&dirs), ["USER-ORIGINAL"]);

        std::fs::write(&source, "repo-2").unwrap();
        collect_events(service.apply_all(accepting()).await).await;
        assert_eq!(copied(&dirs), ["USER-ORIGINAL", "repo-1"]);

        std::fs::write(&target, "hand-edited").unwrap();
        std::fs::write(&source, "repo-3").unwrap();
        collect_events(service.apply_all(accepting()).await).await;
        assert_eq!(copied(&dirs), ["USER-ORIGINAL", "hand-edited"]);

        std::fs::write(&source, "repo-4").unwrap();
        collect_events(service.apply_all(accepting()).await).await;
        assert_eq!(copied(&dirs), ["USER-ORIGINAL", "repo-3"]);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "repo-4");
    }

    // The name of the copy says it is kept for good, so a listing shows which one it
    // is, and only that one.
    #[tokio::test]
    async fn only_the_copy_of_an_untracked_target_is_named_original() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "repo-1", &target, Some("USER-ORIGINAL"));
        let service = dirs.service();
        collect_events(service.apply_all(accepting()).await).await;
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "repo-2").unwrap();
        collect_events(service.apply_all(accepting()).await).await;

        let named: Vec<(bool, String)> = copies(&dirs.state_dir)
            .into_iter()
            .map(|(path, content)| (path.to_str().unwrap().ends_with(".original"), content))
            .collect();

        assert_eq!(named.len(), 2, "{named:?}");
        assert!(
            named.contains(&(true, "USER-ORIGINAL".to_string())),
            "{named:?}"
        );
        assert!(named.contains(&(false, "repo-1".to_string())), "{named:?}");
    }

    // Nothing prunes these copies, so content already kept is not copied again: with
    // the deploy state gone, the target is untracked once more. Different content
    // gets a copy of its own.
    #[tokio::test]
    async fn an_untracked_targets_content_is_kept_once() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "repo-1", &target, None);

        for (found, expected) in [
            ("first", vec!["first"]),
            ("first", vec!["first"]),
            ("second", vec!["first", "second"]),
        ] {
            std::fs::remove_file(dirs.state_dir.join("deploy-state.yml")).ok();
            std::fs::write(&target, found).unwrap();

            let events = collect_events(dirs.service().apply_all(accepting()).await).await;

            assert_eq!(copied(&dirs), expected);
            let named = reported(&events);
            let named = named[0].as_ref().expect("the overwrite names a copy");
            assert_eq!(std::fs::read_to_string(named).unwrap(), found);
        }
    }

    // Proceeding would overwrite the target with no way back, which is the one
    // outcome this whole module exists to prevent. A regular file where the
    // backups directory has to go is the failure: `create_dir_all` cannot pass
    // it, and unlike a permission fixture it also fails for root.
    #[tokio::test]
    async fn a_backup_that_cannot_be_written_fails_the_overwrite() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "from-repo", &target, Some("hand-edited"));
        std::fs::write(dirs.state_dir.join("backups"), "not a directory").unwrap();

        let events = collect_events(dirs.service().apply_all(accepting()).await).await;

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "hand-edited",
            "the target must be left exactly as it was"
        );
        assert_eq!((refused_count(&events), failed_count(&events)), (0, 1));
        assert_eq!(failures(&events), vec![EntryOperation::Backup]);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. })),
            "nothing was deployed: {events:?}"
        );
        let warning = warning_messages(&events)
            .into_iter()
            .find(|message| message.contains("Failed to keep a copy"))
            .expect("the failure must be reported");
        assert!(
            warning.contains(target.to_str().unwrap())
                && warning.contains("state_directory")
                && warning.contains("The target is unchanged"),
            "{warning}"
        );
        assert!(
            warning.contains(&format!(
                "Move '{}' out of the way.",
                dirs.state_dir.join("backups").display()
            )),
            "the remedy must name the file in the way: {warning}"
        );
        assert!(
            !warning.contains("Failed to write"),
            "a copy that could not be made is not a failed target write: {warning}"
        );
    }

    // The one backup failure in `events`, which must also have left the target
    // and every deployment alone.
    fn the_backup_failure(events: &[PackageEvent], target: &std::path::Path) -> String {
        assert_eq!(
            std::fs::read_to_string(target).unwrap(),
            "hand-edited",
            "the target must be left exactly as it was"
        );
        assert_eq!(failures(events), vec![EntryOperation::Backup]);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. })),
            "nothing was deployed: {events:?}"
        );
        warning_messages(events)
            .into_iter()
            .find(|message| message.contains("Failed to keep a copy"))
            .expect("the failure must be reported")
    }

    // A backups directory that refuses a new entry (0o500) and one that may not
    // be searched (0o600) are both the directory to fix. Root ignores the mode, so
    // the backup succeeds there and the case is skipped.
    #[tokio::test]
    async fn a_locked_backups_directory_is_named_in_the_refusal() {
        for mode in [0o500, 0o600] {
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("config.toml");
            one_entry(&dirs, "myapp", "from-repo", &target, Some("hand-edited"));
            let backups = test_common::LockedDir::create(&dirs.state_dir.join("backups"), mode);
            if !backups.refuses_new_files() {
                eprintln!("skipped: this user can write a {mode:o} directory");
                continue;
            }

            let events = collect_events(dirs.service().apply_all(accepting()).await).await;
            let warning = the_backup_failure(&events, &target);

            assert!(
                warning.contains(&format!(
                    "Give your user write and search access to '{}'.",
                    backups.path().display()
                )),
                "{mode:o}: {warning}"
            );
        }
    }

    // An earlier run made the target's own directory under `backups`, and that
    // directory is the one refusing now, not `backups` above it.
    #[tokio::test]
    async fn a_read_only_per_target_directory_is_named_rather_than_the_root() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        one_entry(&dirs, "myapp", "v1", &target, Some("first-hand-edit"));
        let _ = collect_events(dirs.service().apply_all(accepting()).await).await;
        let per_target: Vec<PathBuf> = std::fs::read_dir(dirs.state_dir.join("backups"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(
            per_target.len(),
            1,
            "the first apply kept one copy: {per_target:?}"
        );
        let locked = test_common::LockedDir::create(&per_target[0], 0o500);
        if !locked.refuses_new_files() {
            eprintln!("skipped: this user can write a 0o500 directory");
            return;
        }
        std::fs::write(&target, "hand-edited").unwrap();

        let events = collect_events(dirs.service().apply_all(accepting()).await).await;
        let warning = the_backup_failure(&events, &target);

        assert!(
            warning.contains(&format!(
                "Give your user write and search access to '{}'.",
                locked.path().display()
            )),
            "{warning}"
        );
    }

    #[tokio::test]
    async fn two_targets_with_the_same_basename_get_separate_backups() {
        let dirs = TestDirs::new();
        let first = dirs.target_dir.join("a/.npmrc");
        let second = dirs.target_dir.join("b/.npmrc");
        std::fs::create_dir_all(first.parent().unwrap()).unwrap();
        std::fs::create_dir_all(second.parent().unwrap()).unwrap();
        std::fs::write(&first, "registry-a").unwrap();
        std::fs::write(&second, "registry-b").unwrap();

        let source_dir = dirs.package_dir.join("npm");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("a.npmrc"), "managed-a").unwrap();
        std::fs::write(source_dir.join("b.npmrc"), "managed-b").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "npm",
            &[
                ("npm/a.npmrc", first.to_str().unwrap()),
                ("npm/b.npmrc", second.to_str().unwrap()),
            ],
        );

        let _ = collect_events(dirs.service().apply_all(accepting()).await).await;

        let kept = copies(&dirs.state_dir);
        assert_eq!(kept.len(), 2, "one copy per target: {kept:?}");
        let mut held: Vec<&str> = kept.iter().map(|(_, content)| content.as_str()).collect();
        held.sort_unstable();
        assert_eq!(held, vec!["registry-a", "registry-b"]);
        let directories: std::collections::HashSet<&std::path::Path> = kept
            .iter()
            .map(|(path, _)| path.parent().unwrap())
            .collect();
        assert_eq!(
            directories.len(),
            2,
            "two targets sharing a file name must not share a directory: {kept:?}"
        );
    }

    // Two packages naming one target are both refused, so the run writes nothing
    // there and takes no copy: what the user had stays where it was.
    #[tokio::test]
    async fn two_packages_on_one_target_leave_the_users_file_and_take_no_copy() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("shared.toml");
        one_entry(&dirs, "first", "from-first", &target, Some("hand-edited"));
        one_entry(&dirs, "second", "from-second", &target, None);

        let events = collect_events(dirs.service().apply_all(accepting()).await).await;

        assert!(reported(&events).is_empty(), "nothing deployed: {events:?}");
        assert_eq!(refused_count(&events), 2, "{events:?}");
        assert!(copies(&dirs.state_dir).is_empty());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "hand-edited");
    }
}

// `selfie dotfiles track` and `selfie package track-dotfile` run one function,
// so neither can refuse an input the other accepts, nor describe the same
// refusal differently. Each test here drives both entry points over one fixture
// and compares the rendered failure, which is the only thing that catches a
// wording forked back into a per-entry-point copy.
//
// Each also asserts what the shared message says. Comparing two strings for
// equality alone passes when both runs failed for some unrelated reason, which
// is how a parity test goes vacuous.
mod track_entry_points_agree {
    use super::*;

    // A package with no dotfile entries, so `track_for_package` reaches the same
    // checks a brand-new standalone spec does.
    fn fixture() -> TestDirs {
        let dirs = TestDirs::new();
        create_package_with_dotfiles(&dirs.package_dir, "bat", &[]);
        dirs
    }

    // Both entry points' rendered failure for `target`, standalone first.
    async fn both_failures(dirs: &TestDirs, target: &str) -> (String, String) {
        let standalone = track_events(&dirs.service_with_dotfiles(), "fresh", target).await;
        let for_package = collect_events(
            dirs.service_with_dotfiles()
                .track_for_package("bat", target)
                .await,
        )
        .await;
        (failure_message(&standalone), failure_message(&for_package))
    }

    #[tokio::test]
    async fn a_relative_target_is_refused_the_same_way() {
        let dirs = fixture();

        let (standalone, for_package) = both_failures(&dirs, "relative/config.toml").await;

        assert_eq!(standalone, for_package, "the two entry points disagree");
        assert!(
            standalone.contains("not absolute"),
            "not the target rule's refusal: {standalone}"
        );
    }

    #[tokio::test]
    async fn a_named_user_target_is_refused_the_same_way() {
        let dirs = fixture();

        let (standalone, for_package) = both_failures(&dirs, "~alice/.gemrc").await;

        assert_eq!(standalone, for_package, "the two entry points disagree");
        assert!(
            standalone.contains("~user"),
            "not the named-user refusal: {standalone}"
        );
    }

    #[tokio::test]
    async fn a_missing_target_is_refused_the_same_way() {
        let dirs = fixture();
        let absent = dirs.target_dir.join("not-there.toml");

        let (standalone, for_package) = both_failures(&dirs, absent.to_str().unwrap()).await;

        assert_eq!(standalone, for_package, "the two entry points disagree");
        assert!(
            standalone.contains("does not exist"),
            "not the missing-target refusal: {standalone}"
        );
    }

    #[tokio::test]
    async fn a_symlinked_target_is_refused_the_same_way() {
        let dirs = fixture();
        let destination = dirs.target_dir.join("real.toml");
        std::fs::write(&destination, "key = 1").unwrap();
        let link = dirs.target_dir.join("link.toml");
        std::os::unix::fs::symlink(&destination, &link).unwrap();

        let (standalone, for_package) = both_failures(&dirs, link.to_str().unwrap()).await;

        assert_eq!(standalone, for_package, "the two entry points disagree");
        assert!(
            standalone.contains("symlink"),
            "not the symlink refusal: {standalone}"
        );
    }

    // The collision remedy has to name something both entry points can do. A spec name
    // is a lever only `dotfiles track` has -- `package track-dotfile` takes the name
    // from its package argument and the basename from the target -- so advice to choose
    // a different name describes nothing at that call site.
    #[tokio::test]
    async fn a_source_collision_offers_a_remedy_both_entry_points_have() {
        let dirs = TestDirs::new();
        create_package_with_dotfiles(&dirs.package_dir, "bat", &[]);
        let target = dirs.target_dir.join("config");
        std::fs::write(&target, "--theme=ansi").unwrap();
        // Occupy exactly where each entry point composes its copy.
        std::fs::create_dir_all(dirs.package_dir.join("bat")).unwrap();
        std::fs::write(dirs.package_dir.join("bat").join("config"), "squatter").unwrap();
        std::fs::create_dir_all(dirs.dotfiles_dir.join("fresh")).unwrap();
        std::fs::write(dirs.dotfiles_dir.join("fresh").join("config"), "squatter").unwrap();

        for events in [
            collect_events(
                dirs.service_with_dotfiles()
                    .track_for_package("bat", target.to_str().unwrap())
                    .await,
            )
            .await,
            track_events(
                &dirs.service_with_dotfiles(),
                "fresh",
                target.to_str().unwrap(),
            )
            .await,
        ] {
            let failure = failure_message(&events);
            assert!(
                failure.contains("Source file already exists"),
                "not the collision refusal: {failure}"
            );
            assert!(
                failure.contains("Remove it first, or track a different file."),
                "the remedy is not one both entry points have: {failure}"
            );
        }
    }

    // Whatever is at the path a new standalone track would write claims its name,
    // a spec that does not parse and a dangling link included. The refusal names
    // the path, and the copy is not written.
    #[tokio::test]
    async fn anything_at_the_spec_path_claims_the_name() {
        for dangling in [false, true] {
            let dirs = TestDirs::new();
            let spec = dirs.dotfiles_dir.join("fresh.yml");
            if dangling {
                std::os::unix::fs::symlink(dirs.dotfiles_dir.join("nowhere.yml"), &spec).unwrap();
            } else {
                std::fs::write(&spec, "name: [unterminated\n").unwrap();
            }
            let target = dirs.target_dir.join("config");
            std::fs::write(&target, "--theme=ansi").unwrap();

            let refusal = name_refusal(dirs.service_with_dotfiles(), "fresh", &target).await;

            assert_eq!(
                refusal.to_string(),
                format!(
                    "A dotfile spec named 'fresh' already exists ({}).",
                    spec.display()
                ),
                "dangling={dangling}"
            );
            assert!(
                !dirs.dotfiles_dir.join("fresh").exists(),
                "the copy was written"
            );
            assert_eq!(
                std::fs::symlink_metadata(&spec)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                dangling
            );
        }
    }

    // The control: with a target both entry points accept, both succeed. Without
    // it every test above could pass on an implementation that refused
    // everything.
    #[tokio::test]
    async fn a_plain_target_is_accepted_by_both() {
        let dirs = fixture();
        // One file each: once one entry point tracks a file, the other refuses it
        // as another spec's.
        let standalone = dirs.target_dir.join("plain.toml");
        let packaged = dirs.target_dir.join("plain-too.toml");
        std::fs::write(&standalone, "key = 1").unwrap();
        std::fs::write(&packaged, "key = 1").unwrap();

        for events in [
            track_events(
                &dirs.service_with_dotfiles(),
                "fresh",
                standalone.to_str().unwrap(),
            )
            .await,
            collect_events(
                dirs.service_with_dotfiles()
                    .track_for_package("bat", packaged.to_str().unwrap())
                    .await,
            )
            .await,
        ] {
            assert!(
                matches!(
                    get_operation_result(&events),
                    Some(OperationResult::Success(_))
                ),
                "a plain target must track, got: {:?}",
                get_operation_result(&events)
            );
        }
    }
}

// A track copies the user's file into the repository and then saves the spec. A
// save that is refused or fails must leave no copy behind: a retry after fixing
// the cause has to not trip over "Source file already exists" for a file the user
// never knowingly created (selfie-dt22).
mod a_failed_spec_save_strands_nothing {
    use super::*;

    // A package whose existing dotfile entry carries a key selfie does not
    // model, which `save_package` refuses to rewrite because the rewrite would
    // drop the key. The cheapest reachable save failure, and the one the bug was
    // measured on.
    fn package_that_cannot_be_rewritten(dirs: &TestDirs) -> PathBuf {
        write_package_yaml(
            &dirs.package_dir,
            "creds",
            "name: creds\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  \
             - source: \"creds/token\"\n    target: \"~/.token\"\n    var: oops\n",
        )
    }

    #[tokio::test]
    async fn a_refused_package_save_leaves_no_copied_file() {
        let dirs = TestDirs::new();
        let spec = package_that_cannot_be_rewritten(&dirs);
        let before = std::fs::read(&spec).unwrap();
        let target = dirs.target_dir.join("newfile");
        std::fs::write(&target, "kept").unwrap();

        let events = collect_events(
            dirs.service_with_dotfiles()
                .track_for_package("creds", target.to_str().unwrap())
                .await,
        )
        .await;

        let failure = failure_message(&events);
        assert!(
            failure.contains("var"),
            "not the unknown-key refusal: {failure}"
        );

        let copy = dirs.package_dir.join("creds").join("newfile");
        assert!(
            !copy.exists(),
            "the copy was stranded at {}",
            copy.display()
        );

        // The controls. Without them this passes on a run that never copied
        // anything, or that deleted the user's file instead of the copy.
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "kept",
            "the target file was touched"
        );
        assert_eq!(
            std::fs::read(&spec).unwrap(),
            before,
            "the refused save still rewrote the spec"
        );
    }

    // The same invariant from the other entry point, where the save fails for a
    // filesystem reason rather than a refusal. The copy's own directory is
    // pre-created and writable while the directory holding the spec is not, so
    // the copy lands and only the spec save fails.
    //
    // `TestDirs` configures `state_directory`, which matters here: the deploy
    // state is loaded before either write and would otherwise be looked for
    // under the home directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_standalone_save_leaves_no_copied_file() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("gemrc");
        std::fs::write(&target, "gem: --no-document").unwrap();
        std::fs::create_dir_all(dirs.dotfiles_dir.join("gemrc")).unwrap();

        let Some(_restore) = made_unwritable(&dirs.dotfiles_dir) else {
            eprintln!("SKIP a_failed_standalone_save_leaves_no_copied_file: mode bits ignored");
            return;
        };

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "gemrc",
            target.to_str().unwrap(),
        )
        .await;

        let failure = failure_message(&events);
        let copy = dirs.dotfiles_dir.join("gemrc").join("gemrc");
        assert!(
            !copy.exists(),
            "the copy was stranded at {}: {failure}",
            copy.display()
        );
        assert!(
            !dirs.dotfiles_dir.join("gemrc.yml").exists(),
            "the spec was written after all, so this tested nothing: {failure}"
        );
        // Without these the assertions above pass on a run that never copied
        // anything, or that failed somewhere before the spec save: an absent file
        // proves nothing on its own. The second is also the only integration-level
        // check that the failure names the spec and the directory that refused
        // it, which the message leaves to the error rather than stating itself.
        assert!(
            failure.contains("was removed"),
            "the copy was never written, so its absence proves nothing: {failure}"
        );
        assert!(
            failure.contains(&format!(
                "gemrc.yml: cannot create a temporary file in {}: ",
                dirs.dotfiles_dir.display()
            )),
            "the failure does not name the spec and its directory: {failure}"
        );
    }
}

// The deploy state is recorded last, so its failure is the one that leaves both
// writes in place. Neither is rolled back -- the copy and the entry are correct
// and only the record is missing -- so the failure has to name what exists and
// what recovers it.
//
// A state directory whose permissions refuse a write is refused before track
// writes anything, so these fail the save itself, the way a full disk would,
// after that check has passed.
#[cfg(unix)]
mod an_unrecorded_track_names_what_it_wrote {
    use super::*;

    // The write-back track makes before it copies anything succeeds, and the save
    // that records the track fails, as a full disk would make it.
    fn track_whose_save_fails(
        dirs: &TestDirs,
    ) -> DotfileServiceImpl<
        YamlPackageRepository<RealFileSystem>,
        StateWritesFailAfter,
        FakeCommandRunner,
        RunningAs,
    > {
        let fs = StateWritesFailAfter {
            inner: RealFileSystem,
            state_file: dirs.state_dir.join("deploy-state.yml"),
            allowed: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1)),
        };
        dirs.service_with_fs(fs, FakeCommandRunner::new())
    }

    #[tokio::test]
    async fn the_failure_names_the_copy_and_the_spec() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("starship.toml");
        std::fs::write(&target, "format = \"$all\"").unwrap();

        let events = track_events(
            &track_whose_save_fails(&dirs),
            "starship",
            target.to_str().unwrap(),
        )
        .await;

        let failure = failure_message(&events);
        let copy = dirs.dotfiles_dir.join("starship").join("starship.toml");
        let spec = dirs.dotfiles_dir.join("starship.yml");

        // The controls first: both writes must actually have landed, or this is
        // asserting about a run that failed somewhere earlier.
        assert!(copy.exists(), "the copy was not written: {failure}");
        assert!(spec.exists(), "the spec was not written: {failure}");
        // The write-back before the copy holds no record, so the target must be
        // missing from whatever the state file holds.
        let state =
            std::fs::read_to_string(dirs.state_dir.join("deploy-state.yml")).unwrap_or_default();
        assert!(
            !state.contains("starship.toml"),
            "the track was recorded after all, so this tested nothing: {state}"
        );

        assert!(
            failure.contains(copy.to_str().unwrap()),
            "the copy is not named: {failure}"
        );
        assert!(
            failure.contains(spec.to_str().unwrap()),
            "the spec is not named: {failure}"
        );
    }

    // What the user is told to do, and what they must not do. Re-running track
    // hits the source-collision guard, and `selfie apply` records an untracked
    // entry whose target already matches through its in-sync skip arm.
    #[tokio::test]
    async fn the_failure_sends_the_user_to_apply_rather_than_back_to_track() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("starship.toml");
        std::fs::write(&target, "format = \"$all\"").unwrap();

        let events = track_events(
            &track_whose_save_fails(&dirs),
            "starship",
            target.to_str().unwrap(),
        )
        .await;

        let failure = failure_message(&events);
        assert!(
            failure.contains("selfie apply"),
            "the recovery is not named: {failure}"
        );
        // Asserted as absences, both of them remedies that do not work.
        // "Drift will report it as not tracked" is half true -- with matching
        // content drift says nothing.
        assert!(
            !failure.contains("not tracked"),
            "the failure offers a remedy drift does not provide: {failure}"
        );
        // And a claim that tracking again is refused holds at neither entry
        // point: `track_for_package` answers "already tracking" and exits 0
        // having recorded nothing, and a standalone re-run is stopped by the
        // spec-collision guard rather than by the copy.
        assert!(
            !failure.contains("Re-running track"),
            "the failure claims a refusal that does not happen: {failure}"
        );
    }
}

// `source_path` means the file in the dotfiles repository in every arm of
// `DotfileTracked`, the already-tracked answer included: one arm of one event
// carrying a different kind of path than the rest is what this pins (selfie-fbr1).
//
// No adapter renders the field today -- the event's `Display` names only the spec
// and the target, and the MCP server serializes that `Display` -- so this is
// library correctness rather than a visible defect. The first adapter to render
// it is what the consistency is for.
#[tokio::test]
async fn an_already_tracked_entry_reports_the_copy_the_spec_holds() {
    let dirs = TestDirs::new();
    let home = dirs.target_dir.clone();
    let target = home.join(".config").join("bat").join("config");
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, "--theme=ansi").unwrap();
    create_package_with_dotfiles(
        &dirs.package_dir,
        "bat",
        &[("bat/config", "~/.config/bat/config")],
    );

    let events = collect_events(
        dirs.service_with_home(&home)
            .track_for_package("bat", target.to_str().unwrap())
            .await,
    )
    .await;

    match get_operation_result(&events).expect("no Completed event") {
        OperationResult::Success(OperationSuccess::DotfileTracked {
            source_path,
            was_already_tracked,
            ..
        }) => {
            assert!(was_already_tracked, "the entry was already in the spec");
            assert_eq!(
                source_path,
                &dirs.package_dir.join("bat").join("config"),
                "the copy in the repository, derived from the entry's own source"
            );
            // The two paths differ, which is what makes the assertion above
            // capable of failing.
            assert_ne!(
                source_path, &target,
                "reported the deploy target as the source"
            );
        }
        other => panic!("expected an already-tracked success, got: {other:?}"),
    }
}

// A target selfie cannot write to, already recorded in the spec, was the one
// track answer nobody heard about. Track reported it as tracked and said nothing;
// drift said nothing either, because with matching content the drift type is
// `None` and there is no line to carry a reason. So a user who ran both commands
// was told nothing by either (selfie-ykfc).
//
// Nothing is written on this path, so it is reported rather than refused:
// refusing an idempotent no-op helps nobody, and the entry genuinely is tracked.
#[cfg(unix)]
mod an_already_tracked_target_selfie_cannot_write {
    use super::*;
    use std::path::Path;

    // A package tracking `~/.config/bat/config`, with the target in whatever
    // shape the caller plants, and the repository copy holding the same content.
    fn tracked(dirs: &TestDirs, home: &Path) -> PathBuf {
        let target = home.join(".config").join("bat").join("config");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::create_dir_all(dirs.package_dir.join("bat")).unwrap();
        std::fs::write(dirs.package_dir.join("bat").join("config"), "--theme=ansi").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "bat",
            &[("bat/config", "~/.config/bat/config")],
        );
        target
    }

    async fn track_again(dirs: &TestDirs, home: &Path, target: &Path) -> Vec<PackageEvent> {
        collect_events(
            dirs.service_with_home(home)
                .track_for_package("bat", target.to_str().unwrap())
                .await,
        )
        .await
    }

    #[tokio::test]
    async fn a_symlinked_target_is_reported_without_being_refused() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let target = tracked(&dirs, &home);

        let destination = dirs.state_dir.join("real-config");
        std::fs::write(&destination, "--theme=ansi").unwrap();
        std::os::unix::fs::symlink(&destination, &target).unwrap();

        let events = track_again(&dirs, &home, &target).await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(OperationSuccess::DotfileTracked {
                    was_already_tracked: true,
                    ..
                }))
            ),
            "an idempotent track must not be refused, got: {:?}",
            get_operation_result(&events)
        );

        let warnings = warning_messages(&events);
        assert_eq!(warnings.len(), 1, "expected one warning, got: {warnings:?}");
        assert!(
            warnings[0].contains("symlink"),
            "the warning does not say what is wrong: {}",
            warnings[0]
        );
        // Not the refusal's remedy: the entry already exists, so "track the path
        // it points to" describes something the user cannot now do.
        assert!(
            !warnings[0].contains("track the path it points to"),
            "the warning offers the refusal's remedy: {}",
            warnings[0]
        );
    }

    // The control. Without it the warning could be unconditional and the test
    // above would still pass.
    #[tokio::test]
    async fn a_plain_target_is_reported_in_silence() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let target = tracked(&dirs, &home);
        std::fs::write(&target, "--theme=ansi").unwrap();

        let events = track_again(&dirs, &home, &target).await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "the idempotent track must succeed"
        );
        assert!(
            warning_messages(&events).is_empty(),
            "an ordinary already-tracked file warned: {:?}",
            warning_messages(&events)
        );
    }
}

// Apply, drift and the secret-bearing path ask their checks in one order: the
// target rule, then containment, then what is at the target. An entry failing more
// than one gets the same first reason whichever command the user ran, so fixing
// what one command named does not produce a different complaint from the other.
mod one_order_of_checks {
    use super::*;

    // The first warning that names `target` or reports an escaping source.
    fn reason_for(events: &[PackageEvent], target: &str) -> String {
        warning_messages(events)
            .into_iter()
            .find(|w| w.contains(target) || w.contains("escapes"))
            .unwrap_or_else(|| panic!("no warning about '{target}': {events:?}"))
    }

    #[tokio::test]
    async fn an_entry_failing_the_target_rule_and_containment_gets_one_reason_from_apply_and_drift()
    {
        let dirs = TestDirs::new();
        std::fs::write(dirs._temp.path().join("outside.toml"), "OUTSIDE").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("../outside.toml", "~alice/.config/app.toml")],
        );
        let service = dirs.service();

        let applied = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        let drifted = collect_events(service.check_drift().await).await;

        let from_apply = reason_for(&applied, "~alice/.config/app.toml");
        let from_drift = reason_for(&drifted, "~alice/.config/app.toml");
        assert_eq!(
            from_apply, from_drift,
            "apply and drift must name one reason"
        );
        assert!(
            from_apply.contains("'~user' form"),
            "the target rule comes first: {from_apply}"
        );
        assert!(
            !from_apply.contains("escapes"),
            "containment is not the first reason: {from_apply}"
        );
    }

    // A source that cannot be read is refused in one sentence by both commands, so
    // the user does not meet two wordings for one missing file.
    #[tokio::test]
    async fn an_unreadable_source_is_worded_alike_by_apply_and_drift() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("app.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/missing.toml", target.to_str().unwrap())],
        );
        let service = dirs.service();

        let applied = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        let drifted = collect_events(service.check_drift().await).await;

        let reason = |events: &[PackageEvent]| {
            warning_messages(events)
                .into_iter()
                .find(|w| w.starts_with("Cannot read source"))
                .unwrap_or_else(|| panic!("no source-read warning: {events:?}"))
        };
        let from_drift = reason(&drifted);
        assert_eq!(
            reason(&applied),
            from_drift,
            "apply and drift must word it alike"
        );
        assert!(
            !from_drift.contains("for drift check"),
            "drift must not word it differently: {from_drift}"
        );
    }

    // A directory at the target is refused before any command runs, and so is an
    // escaping template; the escape is named because it is decided from the entry
    // alone, ahead of anything that looks at the file system.
    #[tokio::test]
    async fn a_template_escaping_with_a_directory_target_is_refused_for_the_escape() {
        let dirs = TestDirs::new();
        std::fs::write(dirs._temp.path().join("outside.tpl"), "X: {{ v }}\n").unwrap();
        let target = dirs.target_dir.join("credentials");
        std::fs::create_dir(&target).unwrap();
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"../outside.tpl\"\n    target: \"{}\"\n    vars:\n      v: \"op read x\"\n",
            target.display()
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();
        let runner = FakeCommandRunner::new().succeeding("op read x", b"value");
        let service = dirs.service_with_runner(runner.clone());

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            runner.call_count(),
            0,
            "nothing may run for a refused entry"
        );
        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("escapes the package directory")),
            "the escape is the reason: {warnings:?}"
        );
        assert!(
            !warnings
                .iter()
                .any(|w| w.contains("a directory is at the target")),
            "the directory is not the first reason: {warnings:?}"
        );
    }
}

// Drift counts an entry once: compared, refused, or unverified. `total_count` holds
// only the compared ones, since `sync status` renders it as the entries in place,
// and every refusal apply would also make reaches `refused_count`.
mod drift_counts_each_entry_once {
    use super::*;

    fn had_refusals(events: &[PackageEvent]) -> bool {
        match get_operation_result(events) {
            Some(OperationResult::Success(success)) => success.had_refusals(),
            other => panic!("expected a success, got: {other:?}"),
        }
    }

    // One entry of each refusal drift makes before it reads a target, beside one
    // clean entry. Each refusal is a different kind, so dropping the count from any
    // one arm moves the refused total, and the clean entry is what `total_count`
    // may hold.
    #[tokio::test]
    async fn drift_counts_each_refused_entry_and_totals_only_compared_ones() {
        let dirs = TestDirs::new();
        let app = dirs.package_dir.join("myapp");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("clean.toml"), "CLEAN").unwrap();
        std::fs::write(dirs._temp.path().join("outside.toml"), "OUTSIDE").unwrap();
        nix::unistd::mkfifo(&app.join("pipe.toml"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        let t = |name: &str| dirs.target_dir.join(name).display().to_string();

        write_package_yaml(
            &dirs.package_dir,
            "myapp",
            &format!(
                r#"name: myapp
environments:
  test:
    install: "echo installed"
dotfiles:
  - source: "myapp/clean.toml"
    target: "{clean}"
  - source: "myapp/typo.toml"
    target: "{invalid}"
    var: oops
  - source: "myapp/clean.toml"
    target: "relative/target.toml"
  - source: "../outside.toml"
    target: "{escaping}"
  - source: "myapp/pipe.toml"
    target: "{fifo}"
  - source: "myapp/missing.toml"
    target: "{missing}"
"#,
                clean = t("clean.toml"),
                invalid = t("invalid.toml"),
                escaping = t("escaping.toml"),
                fifo = t("fifo.toml"),
                missing = t("missing.toml"),
            ),
        );

        let events = collect_events(dirs.service().check_drift().await).await;

        let (_, total, refused) = drift_summary(&events);
        assert_eq!(refused, 5, "every refused entry must count: {events:?}");
        assert_eq!(
            total, 1,
            "only the compared entry is in the total: {events:?}"
        );
        assert_eq!(unverified(&events), 0);
        assert!(had_refusals(&events), "a refusal must fail the drift check");
    }

    // Provider-sourced entries are reported as unverifiable, which is neither a
    // refusal nor a comparison, so a machine whose dotfiles all come from providers
    // passes a drift check: counting them as refused would fail every such run.
    #[tokio::test]
    async fn drift_over_provider_entries_alone_exits_clean() {
        let dirs = TestDirs::new();
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - command: \"op read a\"\n    target: \"{}\"\n  \
             - command: \"op read b\"\n    target: \"{}\"\n",
            dirs.target_dir.join("a").display(),
            dirs.target_dir.join("b").display(),
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

        let events = collect_events(dirs.service().check_drift().await).await;

        let (drifted, total, refused) = drift_summary(&events);
        assert_eq!((drifted, total, refused), (0, 0, 0), "{events:?}");
        assert_eq!(unverified(&events), 2, "{events:?}");
        assert!(
            !had_refusals(&events),
            "an unverified entry is not a refusal"
        );
    }
}

// `stop_on_error` governs every failure an apply counts as refused, and nothing
// else: a conflict never stops a run. Each test puts a deployable entry after the
// failure, because a run that stopped and one that carried on are told apart only
// by whether that later entry deployed.
mod stop_on_error_governs_every_failure {
    use super::*;

    // Two repository-file entries in one package: `first` from `first_source`, and
    // a deployable `second`. Returns `second`'s target.
    fn two_entries(dirs: &TestDirs, first_source: &str, first: &std::path::Path) -> PathBuf {
        let app = dirs.package_dir.join("myapp");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("second.toml"), "SECOND").unwrap();
        let second = dirs.target_dir.join("second.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[
                (first_source, first.to_str().unwrap()),
                ("myapp/second.toml", second.to_str().unwrap()),
            ],
        );
        second
    }

    #[tokio::test]
    async fn an_unreadable_repository_source_stops_the_run() {
        let dirs = TestDirs::new().stopping_on_error(true);
        let first = dirs.target_dir.join("first.toml");
        let second = two_entries(&dirs, "myapp/missing.toml", &first);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        let message = failure_message(&events);
        assert!(
            message.contains(&format!(
                "Stopped after failing to apply dotfile '{}'",
                first.display()
            )),
            "the stop must name the entry: {message}"
        );
        assert!(
            !second.exists(),
            "the run must stop before the second entry"
        );
    }

    #[tokio::test]
    async fn a_failed_write_stops_the_run() {
        let dirs = TestDirs::new().stopping_on_error(true);
        let locked = dirs.target_dir.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let first = locked.join("first.toml");
        std::fs::write(dirs.package_dir.join("first.toml"), "FIRST").unwrap();
        let second = two_entries(&dirs, "first.toml", &first);
        let Some(_restore) = made_unwritable(&locked) else {
            eprintln!("SKIP a_failed_write_stops_the_run: mode bits do not bite");
            return;
        };

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        let message = failure_message(&events);
        assert!(
            message.contains("Stopped after failing to apply dotfile"),
            "a failed write must stop the run: {message}"
        );
        assert!(!first.exists(), "control: the write really failed");
        assert!(
            !second.exists(),
            "the run must stop before the second entry"
        );
    }

    // A refused package stops the run before anything deploys, wherever it
    // sorts. `zzz` sorts after a package that deploys, so a run that reached
    // `aaa` first would write its target before refusing `zzz`.
    #[tokio::test]
    async fn a_package_refused_whole_stops_the_run_before_anything_deploys() {
        let dirs = TestDirs::new().stopping_on_error(true);
        std::fs::write(dirs.package_dir.join("aaa.toml"), "AAA").unwrap();
        let earlier = dirs.target_dir.join("aaa.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "aaa",
            &[("aaa.toml", earlier.to_str().unwrap())],
        );
        write_package_yaml(
            &dirs.package_dir,
            "zzz",
            "name: zzz\nenvironments:\n  test:\n    install: \"echo i\"\nconfigs: []\n",
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        let message = failure_message(&events);
        assert_eq!(
            message,
            "Stopped before applying anything: package 'zzz' is refused (stop_on_error is enabled)"
        );
        assert!(
            !earlier.exists(),
            "a package listed ahead of the refused one must not deploy"
        );
        assert!(
            events.iter().any(
                |e| matches!(e, PackageEvent::PackagesRefused { packages, .. }
                    if packages.iter().any(|p| p.name == "zzz"))
            ),
            "the refusal is still reported: {events:#?}"
        );
    }

    #[tokio::test]
    async fn an_unreadable_dotfiles_directory_stops_the_run_before_any_package() {
        use std::os::unix::fs::PermissionsExt as _;

        let dirs = TestDirs::new().stopping_on_error(true);
        std::fs::write(dirs.package_dir.join("bat.conf"), "theme = dark").unwrap();
        let target = dirs.target_dir.join("bat.conf");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "bat",
            &[("bat.conf", target.to_str().unwrap())],
        );
        std::fs::set_permissions(&dirs.dotfiles_dir, std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let _restore = RestoreMode(dirs.dotfiles_dir.clone(), 0o700);
        if std::fs::read_dir(&dirs.dotfiles_dir).is_ok() {
            eprintln!("SKIP an_unreadable_dotfiles_directory_stops_the_run: mode bits do not bite");
            return;
        }

        let events = collect_events(
            dirs.service_with_dotfiles()
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        let message = failure_message(&events);
        assert!(
            message.contains("Stopped before applying anything")
                && message.contains("standalone dotfiles directory"),
            "the stop must name the directory: {message}"
        );
        assert!(!target.exists(), "no package may deploy after the stop");
    }

    // A conflict is the designed answer to a target that differs, not a failure.
    #[tokio::test]
    async fn a_conflict_does_not_stop_the_run() {
        let dirs = TestDirs::new().stopping_on_error(true);
        let first = dirs.target_dir.join("first.toml");
        std::fs::write(dirs.package_dir.join("first.toml"), "FROM REPO").unwrap();
        std::fs::write(&first, "HAND EDITED").unwrap();
        let second = two_entries(&dirs, "first.toml", &first);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(
                    OperationSuccess::DotfilesApplied {
                        conflict_count: 1,
                        ..
                    }
                ))
            ),
            "a conflict must be counted and the run completed: {events:?}"
        );
        assert!(second.exists(), "the run must carry on past a conflict");
    }

    // Off, which is the default: every failure is reported and counted in one run.
    #[tokio::test]
    async fn with_stop_on_error_off_every_failure_is_reported() {
        let dirs = TestDirs::new();
        let app = dirs.package_dir.join("myapp");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("third.toml"), "THIRD").unwrap();
        let third = dirs.target_dir.join("third.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[
                (
                    "myapp/missing-one.toml",
                    dirs.target_dir.join("one").to_str().unwrap(),
                ),
                (
                    "myapp/missing-two.toml",
                    dirs.target_dir.join("two").to_str().unwrap(),
                ),
                ("myapp/third.toml", third.to_str().unwrap()),
            ],
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 2, "both failures must be counted");
        assert!(third.exists(), "the run must reach the deployable entry");
    }

    // What ran after the first entry of `cutoff_package`: how many later `op`
    // commands, how many `gh` ones, and whether the repository file deployed.
    struct AfterFirst {
        op_after: usize,
        gh: usize,
        plain_deployed: bool,
        events: Vec<PackageEvent>,
    }

    // A package whose first entry is `first` (YAML for one list item), followed by
    // a later `op` provider, a `gh` provider, and a repository file, applied with
    // `runner`. The cutoff should hold back the later `op` command and nothing else.
    async fn cutoff_package(first: &str, runner: FakeCommandRunner) -> AfterFirst {
        let dirs = TestDirs::new();
        std::fs::write(dirs.package_dir.join("plain.toml"), "PLAIN").unwrap();
        std::fs::write(dirs.package_dir.join("creds.tpl"), "t={{ t }}\n").unwrap();
        let plain = dirs.target_dir.join("plain.toml");
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n{first}  \
             - command: \"op read b\"\n    target: \"{}\"\n  \
             - command: \"gh auth token\"\n    target: \"{}\"\n  \
             - source: \"plain.toml\"\n    target: \"{}\"\n",
            dirs.target_dir.join("b").display(),
            dirs.target_dir.join("gh").display(),
            plain.display(),
        )
        .replace("TARGET_DIR", dirs.target_dir.to_str().unwrap());
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();
        let runner = runner
            .succeeding("op read b", b"B")
            .succeeding("gh auth token", b"GH");
        let service = dirs.service_with_runner(runner.clone());

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        let calls: Vec<String> = runner.calls().into_iter().map(|(c, _)| c).collect();
        AfterFirst {
            op_after: calls.iter().filter(|c| c.as_str() == "op read b").count(),
            gh: calls.iter().filter(|c| c.starts_with("gh ")).count(),
            plain_deployed: plain.exists(),
            events,
        }
    }

    const PROVIDER_A: &str = "  - command: \"op read a\"\n    target: \"TARGET_DIR/a\"\n";

    // A failed command holds back that program's later commands, whatever
    // `stop_on_error` says, and nothing else: another program's entry and a
    // repository file still deploy.
    #[tokio::test]
    async fn a_failed_command_holds_back_only_that_program() {
        let after = cutoff_package(
            PROVIDER_A,
            FakeCommandRunner::new().failing("op read a", b"vault is locked"),
        )
        .await;

        assert_eq!(after.op_after, 0, "the later `op` command must not run");
        assert_eq!(after.gh, 1, "a `gh` command must still run");
        assert!(after.plain_deployed, "a repository file needs no command");
        assert!(
            warning_messages(&after.events)
                .iter()
                .any(|w| w.ends_with("an earlier `op` command failed; no command was run")),
            "{:?}",
            after.events
        );
        assert_eq!(
            (refused_count(&after.events), failed_count(&after.events)),
            (1, 1),
            "{:?}",
            after.events
        );
    }

    // A template's binding is a command like any other: its failure holds back
    // that binding's program.
    #[tokio::test]
    async fn a_failed_binding_holds_back_its_program() {
        let first = "  - source: \"creds.tpl\"\n    target: \"TARGET_DIR/t\"\n    vars:\n      t: \"op read t\"\n";
        let after = cutoff_package(
            first,
            FakeCommandRunner::new().failing("op read t", b"locked"),
        )
        .await;

        assert_eq!(after.op_after, 0, "the later `op` command must not run");
        assert_eq!(after.gh, 1, "a `gh` command must still run");
    }

    // Output that cannot be told from the shell's is the command's failure too.
    #[tokio::test]
    async fn an_unseparable_output_holds_back_its_program() {
        let runner = FakeCommandRunner::new().erroring(
            "op read a",
            selfie::commands::CommandError::ContentMarkersAbsent {
                command: "op read a".to_string(),
                working_directory: PathBuf::from("."),
            },
        );
        let after = cutoff_package(PROVIDER_A, runner).await;

        assert_eq!(after.op_after, 0, "the later `op` command must not run");
        assert_eq!(after.gh, 1);
    }

    // A later template is held back when any of its bindings runs a failed
    // program, and none of its bindings runs, not even the one for another program.
    #[tokio::test]
    async fn a_failed_command_holds_back_a_template_that_runs_its_program() {
        let dirs = TestDirs::new();
        std::fs::write(dirs.package_dir.join("later.tpl"), "a={{ a }} b={{ b }}\n").unwrap();
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - command: \"op read a\"\n    target: \"{}\"\n  \
             - source: \"later.tpl\"\n    target: \"{}\"\n    vars:\n      \
             a: \"gh auth token\"\n      b: \"op read c\"\n",
            dirs.target_dir.join("a").display(),
            dirs.target_dir.join("later").display(),
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();
        let runner = FakeCommandRunner::new()
            .failing("op read a", b"vault is locked")
            .succeeding("gh auth token", b"GH")
            .succeeding("op read c", b"C");
        let service = dirs.service_with_runner(runner.clone());

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        let calls: Vec<String> = runner.calls().into_iter().map(|(c, _)| c).collect();
        assert_eq!(calls, vec!["op read a".to_string()], "no binding may run");
        assert!(
            warning_messages(&events)
                .iter()
                .any(|w| w.contains(&format!(
                    "Skipping '{}': an earlier `op` command failed; no command was run",
                    dirs.target_dir.join("later").display()
                ))),
            "{events:?}"
        );
        assert_eq!(
            (refused_count(&events), failed_count(&events)),
            (1, 1),
            "the failed command fails, and the entry it holds back is refused: {events:?}"
        );
    }

    // The control: a command that succeeded with nothing to deploy did not fail,
    // so the same program's later commands still run.
    #[tokio::test]
    async fn empty_output_holds_back_nothing() {
        let after = cutoff_package(
            PROVIDER_A,
            FakeCommandRunner::new().succeeding("op read a", b""),
        )
        .await;

        assert_eq!(after.op_after, 1, "an empty output is not a failed command");
        assert_eq!(after.gh, 1);
    }

    // A dry run stops where the real run would, so the preview describes the run
    // about to be performed.
    #[tokio::test]
    async fn a_dry_run_ends_at_the_first_refusal_when_stop_on_error_is_set() {
        let dirs = TestDirs::new().stopping_on_error(true);
        let yaml = "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                    - command: \"op read a\"\n    target: \"relative/one\"\n  \
                    - command: \"op read b\"\n    target: \"relative/two\"\n";
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();
        let runner = FakeCommandRunner::new();
        let service = dirs.service_with_runner(runner.clone());
        let options = ApplyOptions {
            dry_run: true,
            ..Default::default()
        };

        let events = collect_events(service.apply_all(options).await).await;

        assert_eq!(
            failure_message(&events),
            "Stopped after failing to apply dotfile 'relative/one' (stop_on_error is enabled)"
        );
        assert!(
            !warning_messages(&events)
                .iter()
                .any(|w| w.contains("relative/two")),
            "the preview must stop before the second entry: {events:?}"
        );
        assert_eq!(runner.call_count(), 0);
    }
}

// Drift classifies a secret-bearing entry as apply does before calling it
// unverifiable, so an entry that can never deploy is reported as refused, in
// apply's words, rather than hidden behind the one status a user learns to
// ignore. None of this runs a command: drift has no runner to run one with.
mod drift_refuses_secret_entries_as_apply_does {
    use super::*;

    fn provider(dirs: &TestDirs, target: &str) {
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - command: \"op read x\"\n    target: \"{target}\"\n"
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();
    }

    fn skipped(events: &[PackageEvent]) -> usize {
        events
            .iter()
            .filter(|e| matches!(e, PackageEvent::DotfileSkipped { .. }))
            .count()
    }

    #[tokio::test]
    async fn a_target_the_rule_rejects_is_refused_in_apply_s_words() {
        let dirs = TestDirs::new();
        provider(&dirs, "~alice/.config/creds");
        let service = dirs.service();

        let drifted = collect_events(service.check_drift().await).await;
        let applied = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        let (_, total, refused) = drift_summary(&drifted);
        assert_eq!((total, refused), (0, 1), "{drifted:?}");
        assert_eq!(
            unverified(&drifted),
            0,
            "a refused entry is not unverifiable"
        );
        assert_eq!(skipped(&drifted), 0, "{drifted:?}");
        let from_drift = warning_messages(&drifted);
        assert_eq!(
            from_drift,
            warning_messages(&applied),
            "drift and apply must word the refusal alike"
        );
        assert!(
            from_drift.iter().any(|w| w.contains("'~user' form")),
            "{from_drift:?}"
        );
    }

    #[tokio::test]
    async fn a_directory_at_the_target_is_refused() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("creds");
        std::fs::create_dir(&target).unwrap();
        provider(&dirs, target.to_str().unwrap());

        let events = collect_events(dirs.service().check_drift().await).await;

        assert_eq!(drift_summary(&events).2, 1, "{events:?}");
        assert!(
            warning_messages(&events)
                .iter()
                .any(|w| w.contains("a directory is at the target")),
            "{events:?}"
        );
    }

    // Drift's half of the order test: the escape is named ahead of the directory.
    #[tokio::test]
    async fn a_template_escaping_with_a_directory_target_is_refused_for_the_escape() {
        let dirs = TestDirs::new();
        std::fs::write(dirs._temp.path().join("outside.tpl"), "X: {{ v }}\n").unwrap();
        let target = dirs.target_dir.join("credentials");
        std::fs::create_dir(&target).unwrap();
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"../outside.tpl\"\n    target: \"{}\"\n    vars:\n      v: \"op read x\"\n",
            target.display()
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();

        let events = collect_events(dirs.service().check_drift().await).await;

        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("escapes the package directory")),
            "the escape is the reason: {warnings:?}"
        );
        assert!(
            !warnings
                .iter()
                .any(|w| w.contains("a directory is at the target")),
            "the directory is not the first reason: {warnings:?}"
        );
        assert_eq!(drift_summary(&events).2, 1);
    }

    // The control: a link is replaced on apply, so drift has nothing to refuse and
    // the entry stays unverifiable.
    #[tokio::test]
    async fn a_symlink_to_a_regular_file_stays_unverifiable() {
        let dirs = TestDirs::new();
        let real = dirs.target_dir.join("real");
        std::fs::write(&real, "OLD").unwrap();
        let link = dirs.target_dir.join("creds");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        provider(&dirs, link.to_str().unwrap());

        let events = collect_events(dirs.service().check_drift().await).await;

        assert_eq!(drift_summary(&events).2, 0, "{events:?}");
        assert_eq!(unverified(&events), 1, "{events:?}");
        assert_eq!(skipped(&events), 1);
    }

    // Apply refuses a link to a fifo, which it learns by following the link. A check
    // does not follow a link, whose destination may sit on a hung mount, so it
    // reports every linked secret target as unverified.
    #[tokio::test]
    async fn a_symlink_to_a_fifo_stays_unverifiable() {
        let dirs = TestDirs::new();
        let pipe = dirs.target_dir.join("pipe");
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let link = dirs.target_dir.join("creds");
        std::os::unix::fs::symlink(&pipe, &link).unwrap();
        provider(&dirs, link.to_str().unwrap());

        let events = collect_events(dirs.service().check_drift().await).await;

        assert_eq!(drift_summary(&events).2, 0, "{events:?}");
        assert_eq!(unverified(&events), 1, "{events:?}");
    }

    // Drift writes nothing and runs nothing, so it may not say it would not write a
    // credential, that it ran no command, or that it failed to resolve. Apply keeps
    // those words, since it is the command that would have.
    #[tokio::test]
    async fn drift_words_a_secret_refusal_for_a_command_that_writes_nothing() {
        let dirs = TestDirs::new();
        std::fs::write(dirs._temp.path().join("outside.tpl"), "X: {{ v }}\n").unwrap();
        let dir_target = dirs.target_dir.join("creds");
        std::fs::create_dir(&dir_target).unwrap();
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - command: \"op read x\"\n    target: \"{}\"\n  \
             - source: \"../outside.tpl\"\n    target: \"{}\"\n    vars:\n      v: \"op read y\"\n",
            dir_target.display(),
            dirs.target_dir.join("other").display(),
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();
        let service = dirs.service();

        let drifted = warning_messages(&collect_events(service.check_drift().await).await);
        let applied = warning_messages(
            &collect_events(service.apply_all(ApplyOptions::default()).await).await,
        );

        assert_eq!(drifted.len(), 2, "{drifted:?}");
        for warning in &drifted {
            for word in ["credential", "No command was run", "Failed to resolve"] {
                assert!(!warning.contains(word), "drift said '{word}': {warning}");
            }
        }
        assert!(
            drifted
                .iter()
                .any(|w| w.contains("a directory is at the target"))
                && drifted
                    .iter()
                    .any(|w| w.contains("escapes the package directory")),
            "drift must still name both refusals: {drifted:?}"
        );
        // Nothing ran for either, so neither says it failed to resolve.
        assert!(
            applied.iter().any(|w| w.contains("No command was run"))
                && applied
                    .iter()
                    .any(|w| w.starts_with("Skipping") && w.contains("escapes the package")),
            "apply keeps its own wording: {applied:?}"
        );
        assert!(
            applied.iter().all(|w| !w.contains("Failed to resolve")),
            "{applied:?}"
        );
    }

    // A check reports a linked secret target as unverified whatever the link points
    // at, so it asks nothing that follows the link. The double fails the test on
    // any following stat of the link's path.
    #[tokio::test]
    async fn drift_does_not_stat_through_a_link_at_a_secret_target() {
        let dirs = TestDirs::new();
        let real = dirs.target_dir.join("real");
        std::fs::write(&real, "OLD").unwrap();
        let link = dirs.target_dir.join("creds");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        provider(&dirs, link.to_str().unwrap());
        let fs = FollowingStatPanicsAt {
            inner: RealFileSystem,
            link: link.clone(),
        };

        let events = collect_events(
            dirs.service_with_fs(fs, FakeCommandRunner::new())
                .check_drift()
                .await,
        )
        .await;

        assert_eq!(unverified(&events), 1, "{events:?}");
        assert_eq!(drift_summary(&events).2, 0);
    }

    // A template entry whose template no command needs to find wrong: drift, a dry
    // run and the deploy refuse it alike, and none runs a binding.
    async fn a_bad_template_is_refused_by_every_command(
        setup: impl Fn(&std::path::Path),
        condition: Condition,
    ) {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("creds");
        let yaml = format!(
            "name: creds\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"creds.tpl\"\n    target: \"{}\"\n    vars:\n      v: \"op read x\"\n",
            target.display()
        );
        std::fs::write(dirs.package_dir.join("creds.yml"), yaml).unwrap();
        setup(&dirs.package_dir.join("creds.tpl"));
        let runner = FakeCommandRunner::new().succeeding("op read x", b"X");
        let service = dirs.service_with_runner(runner.clone());

        let drifted = collect_events(service.check_drift().await).await;
        let previewed = collect_events(
            service
                .apply_all(ApplyOptions {
                    dry_run: true,
                    ..Default::default()
                })
                .await,
        )
        .await;
        let applied = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            (drift_summary(&drifted).2, unverified(&drifted)),
            (1, 0),
            "drift must refuse it: {drifted:?}"
        );
        assert_eq!(
            refused_count(&previewed),
            1,
            "a dry run must refuse it: {previewed:?}"
        );
        assert_eq!(refused_count(&applied), 1, "{applied:?}");
        assert_eq!(runner.call_count(), 0, "no binding may run");
        // One condition, named the same by every command.
        for events in [&drifted, &previewed, &applied] {
            assert_eq!(refusals(events), vec![(condition, Location::Template)]);
            assert!(
                warning_messages(events)
                    .iter()
                    .all(|w| !w.contains("Failed to resolve")),
                "nothing ran, so nothing failed to resolve: {events:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_missing_template_is_refused_by_every_command() {
        a_bad_template_is_refused_by_every_command(|_| {}, Condition::Absent).await;
    }

    #[tokio::test]
    async fn a_fifo_template_is_refused_by_every_command() {
        a_bad_template_is_refused_by_every_command(
            |path| {
                nix::unistd::mkfifo(path, nix::sys::stat::Mode::S_IRWXU).unwrap();
            },
            Condition::Irregular,
        )
        .await;
    }

    #[tokio::test]
    async fn an_unreadable_template_is_refused_by_every_command() {
        use std::os::unix::fs::PermissionsExt as _;

        if nix::unistd::Uid::effective().is_root() {
            eprintln!("SKIP an_unreadable_template_is_refused_by_every_command: running as root");
            return;
        }
        a_bad_template_is_refused_by_every_command(
            |path| {
                std::fs::write(path, "X: {{ v }}\n").unwrap();
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
            },
            Condition::Unreadable,
        )
        .await;
    }
}

// Several spec files in one directory claiming one name are refused, as install
// refuses them, rather than all deployed (the last overwriting the rest) or one
// picked by enumeration order.
mod folded_names_are_refused {
    use super::*;
    use std::path::Path;

    // Write `file_name` in `dir` as a spec deploying `source`, holding `content`,
    // to `target`.
    fn spec(dir: &std::path::Path, file_name: &str, source: &str, content: &str, target: &Path) {
        std::fs::write(dir.join(source), content).unwrap();
        let yaml = format!(
            "name: bat\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"{source}\"\n    target: \"{}\"\n",
            target.display()
        );
        std::fs::write(dir.join(file_name), yaml).unwrap();
    }

    // bat.yml and bat.yaml with different sources and targets, so deploying either
    // one shows, and a third package that deploys.
    fn two_bats(dirs: &TestDirs) -> (PathBuf, PathBuf, PathBuf) {
        let yml = dirs.target_dir.join("from-yml");
        let yaml = dirs.target_dir.join("from-yaml");
        spec(&dirs.package_dir, "bat.yml", "yml.conf", "YML", &yml);
        spec(&dirs.package_dir, "bat.yaml", "yaml.conf", "YAML", &yaml);
        std::fs::write(dirs.package_dir.join("other.conf"), "OTHER").unwrap();
        let other = dirs.target_dir.join("other.conf");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "other",
            &[("other.conf", other.to_str().unwrap())],
        );
        (yml, yaml, other)
    }

    #[tokio::test]
    async fn apply_all_deploys_neither_file_and_counts_one_refusal() {
        let dirs = TestDirs::new();
        let (yml, yaml, other) = two_bats(&dirs);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert!(
            !yml.exists() && !yaml.exists(),
            "neither may deploy: {events:?}"
        );
        assert!(other.exists(), "an unrelated package still deploys");
        assert_eq!(refused_count(&events), 1, "{events:?}");
        assert!(
            warning_messages(&events)
                .iter()
                .any(|w| w.starts_with("refused package 'bat'")
                    && w.contains("bat.yaml, bat.yml")
                    && w.contains("Rename or remove all but one")),
            "the warning must be install's, naming both files: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_named_apply_fails_as_ambiguous() {
        let dirs = TestDirs::new();
        let (yml, yaml, _) = two_bats(&dirs);

        let events =
            collect_events(dirs.service().apply("bat", ApplyOptions::default()).await).await;

        assert_no_such_package(
            &events,
            "bat",
            selfie::package::event::NoSuchPackageReason::Ambiguous {
                conflicting_paths: vec![
                    dirs.package_dir.join("bat.yaml"),
                    dirs.package_dir.join("bat.yml"),
                ],
            },
        );
        assert!(!yml.exists() && !yaml.exists());
    }

    #[tokio::test]
    async fn drift_counts_one_refusal() {
        let dirs = TestDirs::new();
        two_bats(&dirs);

        let events = collect_events(dirs.service().check_drift().await).await;

        assert_eq!(drift_summary(&events).2, 1, "{events:?}");
    }

    // A file that failed to parse still claims its name, so the one that parsed is
    // not deployed in its place.
    #[tokio::test]
    async fn an_unparsable_file_still_makes_the_name_ambiguous() {
        let dirs = TestDirs::new();
        let yml = dirs.target_dir.join("from-yml");
        spec(&dirs.package_dir, "bat.yml", "yml.conf", "YML", &yml);
        std::fs::write(dirs.package_dir.join("bat.yaml"), "name: [unclosed\n").unwrap();

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert!(!yml.exists(), "the parsed file must not deploy: {events:?}");
        assert!(
            warning_messages(&events)
                .iter()
                .any(|w| w.starts_with("refused package 'bat'")),
            "{events:?}"
        );
        // Two refusals: the ambiguity, and the file that failed to parse, which
        // needs its own fix whichever file is kept.
        assert_eq!(refused_count(&events), 2, "{events:?}");
    }

    #[tokio::test]
    async fn a_name_repeated_within_dotfiles_is_refused() {
        let dirs = TestDirs::new();
        let yml = dirs.target_dir.join("from-yml");
        let yaml = dirs.target_dir.join("from-yaml");
        spec(&dirs.dotfiles_dir, "bat.yml", "yml.conf", "YML", &yml);
        spec(&dirs.dotfiles_dir, "bat.yaml", "yaml.conf", "YAML", &yaml);

        let events = collect_events(
            dirs.service_with_dotfiles()
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert!(
            !yml.exists() && !yaml.exists(),
            "neither may deploy: {events:?}"
        );
        assert_eq!(refused_count(&events), 1, "{events:?}");
    }

    // An ambiguous packages/ name still claims the name, so a dotfiles/ spec of
    // the same name is not deployed in its place.
    #[tokio::test]
    async fn an_ambiguous_packages_name_keeps_its_dotfiles_namesake_out() {
        let dirs = TestDirs::new();
        two_bats(&dirs);
        let namesake = dirs.target_dir.join("from-dotfiles");
        spec(&dirs.dotfiles_dir, "bat.yml", "dot.conf", "DOT", &namesake);

        let events = collect_events(
            dirs.service_with_dotfiles()
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert!(
            !namesake.exists(),
            "the dotfiles/ copy must not deploy: {events:?}"
        );
        assert!(
            warning_messages(&events).iter().any(|w| w
                == "Not using 'bat' from dotfiles/: packages/ has more than one spec by that name"),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn an_ambiguous_name_stops_the_run_under_stop_on_error() {
        let dirs = TestDirs::new().stopping_on_error(true);
        let (_, _, other) = two_bats(&dirs);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            failure_message(&events),
            "Stopped before applying anything: several spec files claim the name 'bat' \
             (stop_on_error is enabled)"
        );
        assert!(!other.exists(), "nothing may deploy after the stop");
    }

    // A name packages/ claims is settled there: dotfiles/ files of that name are
    // set aside with the collision warning, and two of them that fail to parse are
    // no refusal, since neither could have been used.
    #[tokio::test]
    async fn dotfiles_files_under_a_packages_name_are_never_a_refusal() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("from-packages");
        spec(&dirs.package_dir, "bat.yml", "p.conf", "P", &target);
        std::fs::write(dirs.dotfiles_dir.join("bat.yml"), "name: [unclosed\n").unwrap();
        std::fs::write(dirs.dotfiles_dir.join("bat.yaml"), "name: [unclosed\n").unwrap();

        let events = collect_events(
            dirs.service_with_dotfiles()
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert!(target.exists(), "the packages/ spec deploys: {events:?}");
        assert_eq!(refused_count(&events), 0, "{events:?}");
        assert!(
            !warning_messages(&events)
                .iter()
                .any(|w| w.starts_with("refused package 'bat'")),
            "{events:?}"
        );
        assert!(
            warning_messages(&events)
                .iter()
                .any(|w| w.starts_with("Duplicate name 'bat'")),
            "{events:?}"
        );
    }

    // The reason for a named apply names what to fix in packages/, which claims
    // the name even when its spec did not parse, not an ambiguity in dotfiles/.
    #[tokio::test]
    async fn a_named_apply_names_what_to_fix_in_packages() {
        let dirs = TestDirs::new();
        std::fs::write(dirs.package_dir.join("bat.yml"), "name: [unclosed\n").unwrap();
        spec(
            &dirs.dotfiles_dir,
            "bat.yml",
            "a.conf",
            "A",
            &dirs.target_dir.join("a"),
        );
        spec(
            &dirs.dotfiles_dir,
            "bat.yaml",
            "b.conf",
            "B",
            &dirs.target_dir.join("b"),
        );

        let events = collect_events(
            dirs.service_with_dotfiles()
                .apply("bat", ApplyOptions::default())
                .await,
        )
        .await;

        assert_no_such_package(
            &events,
            "bat",
            selfie::package::event::NoSuchPackageReason::NotLoaded,
        );
    }

    // An ambiguity in packages/ is the first thing to fix, ahead of a file in it
    // that failed to parse.
    #[tokio::test]
    async fn a_dotfiles_namesake_is_told_of_the_ambiguity_first() {
        let dirs = TestDirs::new();
        spec(
            &dirs.package_dir,
            "bat.yml",
            "p.conf",
            "P",
            &dirs.target_dir.join("p"),
        );
        std::fs::write(dirs.package_dir.join("bat.yaml"), "name: [unclosed\n").unwrap();
        spec(
            &dirs.dotfiles_dir,
            "bat.yml",
            "d.conf",
            "D",
            &dirs.target_dir.join("d"),
        );

        let events = collect_events(
            dirs.service_with_dotfiles()
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert!(
            warning_messages(&events).contains(
                &"Not using 'bat' from dotfiles/: packages/ has more than one spec by that name"
                    .to_string()
            ),
            "{events:?}"
        );
    }

    // A named apply's failure already names the files, so its warning is not
    // sent as well.
    #[tokio::test]
    async fn a_named_apply_says_the_ambiguity_once() {
        let dirs = TestDirs::new();
        two_bats(&dirs);

        let events =
            collect_events(dirs.service().apply("bat", ApplyOptions::default()).await).await;

        assert!(
            !warning_messages(&events)
                .iter()
                .any(|w| w.contains("Multiple packages found")),
            "{events:?}"
        );
        assert!(failure_message(&events).contains("Multiple packages found"));
    }

    // Two install-only specs of one name are install's to refuse: apply and drift
    // would deploy and check nothing from either, so neither refuses the name.
    #[tokio::test]
    async fn install_only_duplicates_are_not_refused() {
        let dirs = TestDirs::new();
        for file in ["nv.yml", "nv.yaml"] {
            std::fs::write(
                dirs.package_dir.join(file),
                "name: nv\nenvironments:\n  test:\n    install: \"echo i\"\n",
            )
            .unwrap();
        }
        let service = dirs.service();

        let applied = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        let drifted = collect_events(service.check_drift().await).await;

        assert_eq!(refused_count(&applied), 0, "{applied:?}");
        assert_eq!(drift_summary(&drifted).2, 0, "{drifted:?}");
        assert!(
            !warning_messages(&applied)
                .iter()
                .any(|w| w.contains("Multiple packages found")),
            "{applied:?}"
        );
    }

    // A named apply sends no finding about a name it was not asked for: not
    // another name's ambiguity, and not another spec that failed to parse. It
    // names each instead as a spec it could not check for a target it deploys,
    // once, and counts none of them.
    #[tokio::test]
    async fn a_named_apply_names_other_specs_only_as_unchecked() {
        let dirs = TestDirs::new();
        two_bats(&dirs);
        std::fs::write(dirs.package_dir.join("broken.yml"), "environments: {oops\n").unwrap();

        let events =
            collect_events(dirs.service().apply("other", ApplyOptions::default()).await).await;

        let subject = "for an entry deploying to a target this apply deploys";
        assert_eq!(
            warning_messages(&events),
            [
                format!(
                    "Could not check packages/bat.yaml and packages/bat.yml {subject}: they all \
                     claim the name 'bat', so none of them is used"
                ),
                format!("Could not check packages/broken.yml {subject}: it could not be loaded"),
            ],
            "{events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                PackageEvent::SpecSkipped { .. } | PackageEvent::PackagesRefused { .. }
            )),
            "{events:?}"
        );
        assert_eq!(refused_count(&events), 0);
    }

    // An install-only pair is still ambiguous to a run that names it, as install
    // finds it: neither file is used, so the name fails as ambiguous rather than
    // as missing.
    #[tokio::test]
    async fn a_named_apply_of_an_install_only_pair_fails_as_ambiguous() {
        let dirs = TestDirs::new();
        for file in ["nv.yml", "nv.yaml"] {
            std::fs::write(
                dirs.package_dir.join(file),
                "name: nv\nenvironments:\n  test:\n    install: \"echo i\"\n",
            )
            .unwrap();
        }

        let events =
            collect_events(dirs.service().apply("nv", ApplyOptions::default()).await).await;

        assert_no_such_package(
            &events,
            "nv",
            selfie::package::event::NoSuchPackageReason::Ambiguous {
                conflicting_paths: vec![
                    dirs.package_dir.join("nv.yaml"),
                    dirs.package_dir.join("nv.yml"),
                ],
            },
        );
    }

    // A pair whose dotfiles are all for another environment deploys nothing here,
    // so an apply of everything and drift refuse nothing for it.
    #[tokio::test]
    async fn a_pair_with_dotfiles_only_for_another_environment_is_not_refused() {
        let dirs = TestDirs::new();
        for file in ["nv.yml", "nv.yaml"] {
            std::fs::write(
                dirs.package_dir.join(file),
                "name: nv\nenvironments:\n  test:\n    install: \"echo i\"\n  other:\n    \
                 install: \"echo i\"\n    dotfiles:\n      - source: \"nv.conf\"\n        \
                 target: \"/tmp/selfie-never-written\"\n",
            )
            .unwrap();
        }
        let service = dirs.service();

        let applied = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        let drifted = collect_events(service.check_drift().await).await;

        assert_eq!(refused_count(&applied), 0, "{applied:?}");
        assert_eq!(drift_summary(&drifted).2, 0, "{drifted:?}");
    }
}

// A spec that could not be loaded is one refusal in an apply of everything, as an
// unreadable dotfiles directory is, and so falls under `stop_on_error`.
mod an_unloadable_spec_is_a_refusal {
    use super::*;

    // An unparsable `aaa.yml` and a deployable `zzz`, which sorts after it.
    fn broken_then_good(dirs: &TestDirs) -> PathBuf {
        std::fs::write(dirs.package_dir.join("aaa.yml"), "environments: {oops\n").unwrap();
        std::fs::write(dirs.package_dir.join("zzz.toml"), "ZZZ").unwrap();
        let target = dirs.target_dir.join("zzz.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "zzz",
            &[("zzz.toml", target.to_str().unwrap())],
        );
        target
    }

    #[tokio::test]
    async fn apply_all_counts_it_and_still_deploys_the_rest() {
        let dirs = TestDirs::new();
        let target = broken_then_good(&dirs);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 1, "{events:?}");
        assert!(target.exists(), "a loadable package still deploys");
    }

    // The control: a named apply is not held to account for an unrelated file.
    #[tokio::test]
    async fn a_named_apply_of_another_spec_does_not_count_it() {
        let dirs = TestDirs::new();
        broken_then_good(&dirs);

        let events =
            collect_events(dirs.service().apply("zzz", ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 0, "{events:?}");
    }

    #[tokio::test]
    async fn it_stops_the_run_under_stop_on_error() {
        let dirs = TestDirs::new().stopping_on_error(true);
        let target = broken_then_good(&dirs);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            failure_message(&events),
            format!(
                "Stopped before applying anything: spec '{}' could not be loaded (stop_on_error \
                 is enabled)",
                dirs.package_dir.join("aaa.yml").display()
            )
        );
        assert!(!target.exists(), "nothing may deploy after the stop");
    }

    // A dotfiles/ file that failed to parse under a name packages/ claims could
    // never have been used, so it is no refusal.
    #[tokio::test]
    async fn one_in_dotfiles_under_a_packages_name_is_not_counted() {
        let dirs = TestDirs::new();
        std::fs::write(dirs.package_dir.join("bat.conf"), "BAT").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "bat",
            &[("bat.conf", dirs.target_dir.join("bat").to_str().unwrap())],
        );
        std::fs::write(dirs.dotfiles_dir.join("bat.yml"), "environments: {oops\n").unwrap();

        let events = collect_events(
            dirs.service_with_dotfiles()
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(refused_count(&events), 0, "{events:?}");
    }

    // The control: one in dotfiles/ under a name nothing else claims is counted.
    #[tokio::test]
    async fn one_in_dotfiles_under_its_own_name_is_counted() {
        let dirs = TestDirs::new();
        std::fs::write(dirs.dotfiles_dir.join("bat.yml"), "environments: {oops\n").unwrap();

        let events = collect_events(
            dirs.service_with_dotfiles()
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(refused_count(&events), 1, "{events:?}");
    }

    // An ambiguity in one directory does not hide a file that failed to parse in
    // the other: each needs its own fix, so each is counted. `zzz` declares a
    // dotfile, so its ambiguity matters to the run; nothing is written, since
    // neither file deploys.
    #[tokio::test]
    async fn an_ambiguity_in_one_directory_does_not_hide_one_in_the_other() {
        let dirs = TestDirs::new();
        std::fs::write(dirs.dotfiles_dir.join("aaa.yml"), "environments: {oops\n").unwrap();
        for file in ["zzz.yml", "zzz.yaml"] {
            std::fs::write(
                dirs.package_dir.join(file),
                "name: zzz\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                 - source: \"z.conf\"\n    target: \"/tmp/selfie-never-written\"\n",
            )
            .unwrap();
        }

        let events = collect_events(
            dirs.service_with_dotfiles()
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(refused_count(&events), 2, "{events:?}");
    }
}

// A named package with dotfiles only for another environment says it has nothing
// to apply here, rather than completing with every count at zero, and is not a
// failure.
#[tokio::test]
async fn a_named_package_with_nothing_for_this_environment_says_so() {
    let dirs = TestDirs::new();
    std::fs::write(dirs.package_dir.join("rg.conf"), "RG").unwrap();
    let target = dirs.target_dir.join("rg.conf");
    write_package_yaml(
        &dirs.package_dir,
        "ripgrep",
        &format!(
            "name: ripgrep\nenvironments:\n  test:\n    install: \"echo i\"\n  other:\n    \
             install: \"echo i\"\n    dotfiles:\n      - source: \"rg.conf\"\n        target: \
             \"{}\"\n",
            target.display()
        ),
    );
    let service = dirs.service();

    let named = collect_events(service.apply("ripgrep", ApplyOptions::default()).await).await;
    let all = collect_events(service.apply_all(ApplyOptions::default()).await).await;

    assert!(
        warning_messages(&named).contains(
            &"Package 'ripgrep' has no dotfiles for environment 'test'; nothing to apply"
                .to_string()
        ),
        "{named:?}"
    );
    assert_eq!(refused_count(&named), 0, "not a failure: {named:?}");
    assert!(!target.exists());
    // Control: an apply of everything names no one package, so says nothing.
    assert!(
        !warning_messages(&all)
            .iter()
            .any(|w| w.contains("nothing to apply")),
        "{all:?}"
    );
}

// An entry key named like a real field gets the same advice from apply and drift
// as from `selfie spec validate`: why that anchor is refused where others are
// legal. A plain misspelling gets none, since no anchor is involved.
#[tokio::test]
async fn an_anchor_named_like_an_entry_field_gets_validate_s_advice() {
    let dirs = TestDirs::new();
    write_package_yaml(
        &dirs.package_dir,
        "myapp",
        &format!(
            "name: myapp\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"a.toml\"\n    target: \"{}\"\n    _target: \"x\"\n  \
             - source: \"b.toml\"\n    target: \"{}\"\n    audt: \"x\"\n",
            dirs.target_dir.join("a").display(),
            dirs.target_dir.join("b").display(),
        ),
    );
    let service = dirs.service();

    for events in [
        collect_events(service.apply_all(ApplyOptions::default()).await).await,
        collect_events(service.check_drift().await).await,
    ] {
        let warnings = warning_messages(&events);
        let shadowing = warnings
            .iter()
            .find(|w| w.contains("'_target'"))
            .unwrap_or_else(|| panic!("{warnings:?}"));
        let misspelled = warnings
            .iter()
            .find(|w| w.contains("'audt'"))
            .unwrap_or_else(|| panic!("{warnings:?}"));
        assert!(shadowing.contains("Anchors are legal here"), "{shadowing}");
        assert!(!misspelled.contains("Anchors"), "{misspelled}");
    }
}

// A top-level key and an environment key named like a real field carry their
// level's advice too, as validate gives it.
#[tokio::test]
async fn a_shadowing_top_level_or_environment_key_gets_its_level_s_advice() {
    let dirs = TestDirs::new();
    write_package_yaml(
        &dirs.package_dir,
        "top",
        "name: top\nenvironments:\n  test:\n    install: \"echo i\"\n_dotfiles: []\n",
    );
    write_package_yaml(
        &dirs.package_dir,
        "env",
        "name: env\nenvironments:\n  test:\n    install: \"echo i\"\n    _check: \"x\"\n",
    );

    let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

    let warnings = warning_messages(&events);
    let find = |package: &str| {
        warnings
            .iter()
            .find(|w| w.starts_with(&format!("refused package '{package}'")))
            .unwrap_or_else(|| panic!("{warnings:?}"))
    };
    assert!(find("top").ends_with("only a name matching a top-level field is refused"));
    assert!(find("env").ends_with("only a name matching a field of this environment is refused"));
}

// Two keys needing the same advice get it once, after the last key, and the
// sentence never runs a period into a semicolon.
#[tokio::test]
async fn two_shadowing_keys_get_the_advice_once() {
    let dirs = TestDirs::new();
    write_package_yaml(
        &dirs.package_dir,
        "myapp",
        &format!(
            "name: myapp\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"a.toml\"\n    target: \"{}\"\n    _target: \"x\"\n    _vars: \"y\"\n",
            dirs.target_dir.join("a").display(),
        ),
    );

    let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

    let warnings = warning_messages(&events);
    let warning = warnings
        .iter()
        .find(|w| w.contains("'_target'") && w.contains("'_vars'"))
        .unwrap_or_else(|| panic!("{warnings:?}"));
    assert_eq!(
        warning.matches("Anchors are legal here").count(),
        1,
        "{warning}"
    );
    assert!(!warning.contains(".;"), "{warning}");
    assert!(warning.ends_with("is refused"), "{warning}");
}

// At a level holding both kinds of key, the advice follows the keys named like a
// real field and precedes the plain misspellings, so it never reads as advice
// about a misspelling. Each file lists the misspelling first.
#[tokio::test]
async fn the_advice_follows_the_shadowing_keys_at_every_level() {
    let dirs = TestDirs::new();
    write_package_yaml(
        &dirs.package_dir,
        "entry",
        &format!(
            "name: entry\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"a.toml\"\n    target: \"{}\"\n    audt: \"y\"\n    _target: \"x\"\n",
            dirs.target_dir.join("a").display(),
        ),
    );
    write_package_yaml(
        &dirs.package_dir,
        "top",
        "name: top\nconfigs: []\n_dotfiles: []\nenvironments:\n  test:\n    install: \"echo i\"\n",
    );
    write_package_yaml(
        &dirs.package_dir,
        "env",
        "name: env\nenvironments:\n  test:\n    install: \"echo i\"\n    audt: \"x\"\n    \
         _check: \"y\"\n",
    );

    let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

    let warnings = warning_messages(&events);
    for (shadowing, plain) in [
        ("'_target'", "'audt'"),
        ("'_dotfiles'", "'configs'"),
        ("'_check'", "'audt'"),
    ] {
        let warning = warnings
            .iter()
            .find(|w| w.contains(shadowing))
            .unwrap_or_else(|| panic!("{warnings:?}"));
        let at = |text: &str| warning.find(text).unwrap_or_else(|| panic!("{warning}"));
        assert!(
            at(shadowing) < at("Anchors are legal") && at("Anchors are legal") < at(plain),
            "{warning}"
        );
        assert!(warning.contains("is refused. Unknown field"), "{warning}");
    }
}

// `dotfiles_directory` and `package_directory` naming one directory, the first
// through a symlink so the two settings differ as strings. The directory is read
// once, through the package repository.
mod one_directory_configured_as_both {
    use super::*;

    // One package with one dotfile, in a package directory the dotfiles
    // directory is a symlink to. Returns the dirs and the dotfile's target.
    fn shared() -> (TestDirs, PathBuf) {
        let dirs = TestDirs::new();
        std::fs::remove_dir(&dirs.dotfiles_dir).unwrap();
        std::os::unix::fs::symlink(&dirs.package_dir, &dirs.dotfiles_dir).unwrap();
        let source_dir = dirs.package_dir.join("myapp");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("config.toml"), "key = 1").unwrap();
        let target = dirs.target_dir.join("config.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );
        (dirs, target)
    }

    fn duplicate_warnings(events: &[PackageEvent]) -> Vec<String> {
        warning_messages(events)
            .into_iter()
            .filter(|message| message.contains("Duplicate name") || message.contains("myapp"))
            .collect()
    }

    #[tokio::test]
    async fn list_shows_each_entry_once() {
        let (dirs, _target) = shared();

        let events = collect_events(dirs.service_with_dotfiles().list().await).await;

        let listed = events
            .iter()
            .find_map(|e| match e {
                PackageEvent::DotfileListLoaded { dotfile_list, .. } => Some(dotfile_list),
                _ => None,
            })
            .expect("the listing must be emitted");
        let names: Vec<&str> = listed
            .packages
            .iter()
            .map(selfie::package::Package::name)
            .collect();
        assert_eq!(names, ["myapp"]);
        assert_eq!(listed.packages[0].origin(), SpecOrigin::PackageDirectory);
        assert!(duplicate_warnings(&events).is_empty(), "{events:?}");
    }

    #[tokio::test]
    async fn apply_deploys_once_and_warns_about_no_name() {
        let (dirs, target) = shared();

        let events = collect_events(
            dirs.service_with_dotfiles()
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert!(duplicate_warnings(&events).is_empty(), "{events:?}");
        match get_operation_result(&events) {
            Some(OperationResult::Success(OperationSuccess::DotfilesApplied {
                deployed_count,
                refused_count,
                ..
            })) => assert_eq!((*deployed_count, *refused_count), (1, 0)),
            other => panic!("expected an apply completion, got: {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(target).unwrap(), "key = 1");
    }

    #[tokio::test]
    async fn drift_warns_about_no_name() {
        let (dirs, _target) = shared();

        let events = collect_events(dirs.service_with_dotfiles().check_drift().await).await;

        assert!(duplicate_warnings(&events).is_empty(), "{events:?}");
        assert_eq!(drift_summary(&events).2, 0, "nothing is refused");
    }

    // A standalone spec written there would be read as a package spec and
    // refused by apply, so track refuses before writing one, naming both
    // remedies.
    #[tokio::test]
    async fn track_standalone_refuses_before_writing() {
        let (dirs, _target) = shared();
        let tracked = dirs.target_dir.join(".gemrc");
        std::fs::write(&tracked, "x").unwrap();

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "gemrc",
            tracked.to_str().unwrap(),
        )
        .await;

        let message = failure_message(&events);
        assert!(message.contains("is the package directory"), "{message}");
        assert!(message.contains("selfie track"), "{message}");
        assert!(message.contains("dotfiles_directory"), "{message}");
        assert!(!dirs.package_dir.join("gemrc.yml").exists());
    }

    // The package directory under another name that resolving links does not
    // unify with it: on macOS, through the `/System/Volumes/Data` firmlink. Only
    // the directory's identity shows the two are one. Skipping is loud, since a
    // quietly skipped test reads as a passing one.
    #[tokio::test]
    async fn an_alias_links_do_not_resolve_is_still_the_package_directory() {
        let (mut dirs, _target) = shared();
        let canonical = std::fs::canonicalize(&dirs.package_dir).unwrap();
        let alias =
            std::path::Path::new("/System/Volumes/Data").join(canonical.strip_prefix("/").unwrap());
        if !alias.is_dir() || std::fs::canonicalize(&alias).unwrap() == canonical {
            eprintln!(
                "SKIPPED an_alias_links_do_not_resolve_is_still_the_package_directory: \
                 this system has no firmlink that resolving links leaves apart"
            );
            return;
        }
        dirs.dotfiles_dir = alias;
        let tracked = dirs.target_dir.join(".gemrc");
        std::fs::write(&tracked, "x").unwrap();

        let listed = collect_events(dirs.service_with_dotfiles().list().await).await;
        let tracking = track_events(
            &dirs.service_with_dotfiles(),
            "gemrc",
            tracked.to_str().unwrap(),
        )
        .await;

        assert!(duplicate_warnings(&listed).is_empty(), "{listed:?}");
        let message = failure_message(&tracking);
        assert!(message.contains("is the package directory"), "{message}");
        assert!(!dirs.package_dir.join("gemrc.yml").exists());
    }

    // A dangling link resolves to nothing, so it is not the package directory,
    // and it is reported the way any dotfiles directory with nothing behind it
    // is. The package directory is still read once.
    #[tokio::test]
    async fn a_dangling_dotfiles_directory_is_not_the_package_directory() {
        let dirs = TestDirs::new();
        std::fs::remove_dir(&dirs.dotfiles_dir).unwrap();
        std::os::unix::fs::symlink(dirs.package_dir.join("gone"), &dirs.dotfiles_dir).unwrap();
        write_package_yaml(
            &dirs.package_dir,
            "bat",
            "name: bat\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  - source: \
             bat.conf\n    target: ~/.config/bat/config\n",
        );

        let events = collect_events(dirs.service_with_dotfiles().list().await).await;

        let listed = events
            .iter()
            .find_map(|e| match e {
                PackageEvent::DotfileListLoaded { dotfile_list, .. } => Some(dotfile_list),
                _ => None,
            })
            .expect("the listing must be emitted");
        assert_eq!(listed.packages.len(), 1);
        let warnings = dotfiles_directory_warnings(&events);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("symlink to nothing"), "{warnings:?}");
    }
}

// Two entries in one package deploying to one target. Deploying either would
// have the deploy state flip between their checksums on every run, and drift
// report the loser as changed each time, so both are refused and neither is
// written. The two spell the target differently -- `~/.x` and its absolute
// form -- so the refusal has to compare expanded paths.
mod duplicate_targets {
    use super::*;
    use std::path::Path;

    fn deploy_state_of(events: &[PackageEvent]) -> (usize, usize) {
        match get_operation_result(events).expect("no Completed event") {
            OperationResult::Success(OperationSuccess::DotfilesApplied {
                deployed_count,
                refused_count,
                ..
            }) => (*deployed_count, *refused_count),
            other => panic!("expected DotfilesApplied, got {other:?}"),
        }
    }

    // A package with two entries on `<home>/.x` and a third, unrelated entry,
    // which must still deploy. Returns the colliding target and the other one.
    fn colliding_package(dirs: &TestDirs, home: &Path) -> (PathBuf, PathBuf) {
        let sources = dirs.package_dir.join("dup");
        std::fs::create_dir_all(&sources).unwrap();
        std::fs::write(sources.join("one"), "one").unwrap();
        std::fs::write(sources.join("two"), "two").unwrap();
        std::fs::write(sources.join("three"), "three").unwrap();

        let target = home.join(".x");
        let other = home.join(".other");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "dup",
            &[
                ("dup/one", "~/.x"),
                ("dup/two", target.to_str().unwrap()),
                ("dup/three", other.to_str().unwrap()),
            ],
        );
        (target, other)
    }

    // Each refusal names the package, both entries and the target, so the user
    // can find them without counting list items, and says what the command did
    // about them in that command's own terms.
    fn assert_names_the_pair(warnings: &[String], target: &Path, consequence: &str) {
        let collisions: Vec<&String> = warnings
            .iter()
            .filter(|w| w.contains("dotfiles[0] and dotfiles[1] both deploy to"))
            .collect();
        assert_eq!(collisions.len(), 2, "one refusal per entry: {warnings:?}");
        for warning in collisions {
            assert!(
                warning.contains(&format!("'{}'", target.display())),
                "the refusal must name the expanded target: {warning}"
            );
            assert!(
                warning.contains("in package 'dup'"),
                "the refusal must name the package: {warning}"
            );
            assert!(
                warning.contains(consequence),
                "the refusal must say what happened: {warning}"
            );
        }
    }

    // Default options: `stop_on_error` would end the run at the first refusal,
    // and the second entry and the unrelated one would never be reached.
    #[tokio::test]
    async fn apply_refuses_both_entries_and_deploys_the_rest() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let (target, other) = colliding_package(&dirs, &home);

        let events = collect_events(
            dirs.service_with_home(&home)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(deploy_state_of(&events), (1, 2));
        assert!(!target.exists(), "a colliding entry was deployed");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "three");
        assert_names_the_pair(
            &warning_messages(&events),
            &target,
            "none of them is applied",
        );
    }

    // Drift classifies through the same function, so it refuses the same two
    // entries and compares only the third.
    #[tokio::test]
    async fn drift_refuses_the_entries_apply_refuses() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let (target, _other) = colliding_package(&dirs, &home);

        let events = collect_events(dirs.service_with_home(&home).check_drift().await).await;

        let (_drift, total, refused) = drift_summary(&events);
        assert_eq!((total, refused), (1, 2));
        let warnings = warning_messages(&events);
        assert_names_the_pair(&warnings, &target, "so drift cannot compare them");
        assert!(
            !warnings.iter().any(|w| w.contains("applied")),
            "drift applies nothing: {warnings:?}"
        );
    }

    // Two environment entries overriding one shared target, spelled exactly as
    // it is. Only the first reaches the environment's effective set, so apply
    // would deploy it and drop the second unreported. The first is refused
    // instead, naming both; the second never deploys in any case, so it is not
    // counted a second time.
    #[tokio::test]
    async fn apply_refuses_two_overrides_of_one_shared_target() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let sources = dirs.package_dir.join("dup");
        std::fs::create_dir_all(&sources).unwrap();
        for name in ["shared", "one", "two"] {
            std::fs::write(sources.join(name), name).unwrap();
        }
        write_package_yaml(
            &dirs.package_dir,
            "dup",
            r#"name: dup
dotfiles:
  - source: dup/shared
    target: "~/.x"
environments:
  test:
    install: "echo installed"
    dotfiles:
      - source: dup/one
        target: "~/.x"
      - source: dup/two
        target: "~/.x"
"#,
        );

        let events = collect_events(
            dirs.service_with_home(&home)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(deploy_state_of(&events), (0, 1));
        assert!(!home.join(".x").exists(), "an override was deployed");
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains(
                "environments.test.dotfiles[0] and environments.test.dotfiles[1] both deploy to"
            )),
            "got: {warnings:?}"
        );
    }

    // Two shared entries on one target, both overridden by one environment
    // entry. The override replaces both and deploys once: a second deploy would
    // run a provider command a second time. The shared pair is validate's to
    // report; in this environment neither of them deploys.
    #[tokio::test]
    async fn one_override_of_two_shared_entries_deploys_once() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let sources = dirs.package_dir.join("dup");
        std::fs::create_dir_all(&sources).unwrap();
        for name in ["one", "two", "work"] {
            std::fs::write(sources.join(name), name).unwrap();
        }
        write_package_yaml(
            &dirs.package_dir,
            "dup",
            r#"name: dup
dotfiles:
  - source: dup/one
    target: "~/.x"
  - source: dup/two
    target: "~/.x"
environments:
  test:
    install: "echo installed"
    dotfiles:
      - source: dup/work
        target: "~/.x"
"#,
        );

        let events = collect_events(
            dirs.service_with_home(&home)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        let deploying = events
            .iter()
            .filter(|e| matches!(e, PackageEvent::DotfileDeploying { .. }))
            .count();
        assert_eq!(deploying, 1, "the override must be deployed once");
        match get_operation_result(&events).expect("no Completed event") {
            OperationResult::Success(OperationSuccess::DotfilesApplied {
                deployed_count,
                skipped_count,
                refused_count,
                ..
            }) => assert_eq!((*deployed_count, *skipped_count, *refused_count), (1, 0, 0)),
            other => panic!("expected DotfilesApplied, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(home.join(".x")).unwrap(), "work");
    }

    // Three environment entries for one target, one spelled `~/./.x`, and no
    // shared entry for them to override, so all three are in the effective set.
    // Every refusal names every one of them, so the user sees the whole group
    // from any warning.
    #[tokio::test]
    async fn every_refusal_names_the_whole_group_for_its_target() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let sources = dirs.package_dir.join("dup");
        std::fs::create_dir_all(&sources).unwrap();
        for name in ["one", "two", "three"] {
            std::fs::write(sources.join(name), name).unwrap();
        }
        write_package_yaml(
            &dirs.package_dir,
            "dup",
            r#"name: dup
environments:
  test:
    install: "echo installed"
    dotfiles:
      - source: dup/one
        target: "~/.x"
      - source: dup/two
        target: "~/.x"
      - source: dup/three
        target: "~/./.x"
"#,
        );

        let events = collect_events(
            dirs.service_with_home(&home)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(deploy_state_of(&events), (0, 3));
        let warnings = warning_messages(&events);
        let naming_all = warnings
            .iter()
            .filter(|w| {
                w.contains(
                    "environments.test.dotfiles[0], environments.test.dotfiles[1] and \
                     environments.test.dotfiles[2] all deploy to",
                )
            })
            .count();
        assert_eq!(naming_all, 3, "got: {warnings:?}");
    }

    // A shared entry and an environment entry spelled differently for one file:
    // `~/.x` and its absolute form. They are one target, so the environment entry
    // overrides the shared one; nothing is refused, and the override's content is
    // what lands.
    #[tokio::test]
    async fn an_absolute_override_of_a_tilde_shared_entry_deploys_the_override() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let sources = dirs.package_dir.join("dup");
        std::fs::create_dir_all(&sources).unwrap();
        std::fs::write(sources.join("shared"), "shared").unwrap();
        std::fs::write(sources.join("work"), "work").unwrap();
        let absolute = home.join(".x");
        write_package_yaml(
            &dirs.package_dir,
            "dup",
            &format!(
                r#"name: dup
dotfiles:
  - source: dup/shared
    target: "~/.x"
environments:
  test:
    install: "echo installed"
    dotfiles:
      - source: dup/work
        target: "{}"
"#,
                absolute.display()
            ),
        );

        let events = collect_events(
            dirs.service_with_home(&home)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(
            deploy_state_of(&events),
            (1, 0),
            "{:?}",
            warning_messages(&events)
        );
        assert_eq!(std::fs::read_to_string(&absolute).unwrap(), "work");
    }

    // A package whose `~` shared entry and absolute environment entry, or the
    // reverse, name one file.
    fn spelled_pair(dirs: &TestDirs, shared: &str, scoped: &str, extra_shared: Option<&str>) {
        let sources = dirs.package_dir.join("dup");
        std::fs::create_dir_all(&sources).unwrap();
        std::fs::write(sources.join("shared"), "shared").unwrap();
        std::fs::write(sources.join("work"), "work").unwrap();
        let extra = extra_shared
            .map(|target| format!("  - source: dup/shared\n    target: \"{target}\"\n"))
            .unwrap_or_default();
        write_package_yaml(
            &dirs.package_dir,
            "dup",
            &format!(
                "name: dup\ndotfiles:\n  - source: dup/shared\n    target: \"{shared}\"\n{extra}\
                 environments:\n  test:\n    install: \"echo installed\"\n    dotfiles:\n      \
                 - source: dup/work\n        target: \"{scoped}\"\n"
            ),
        );
    }

    // The reverse spelling: an absolute shared entry, overridden by a `~` one.
    #[tokio::test]
    async fn a_tilde_override_of_an_absolute_shared_entry_deploys_the_override() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let absolute = home.join(".x");
        spelled_pair(&dirs, &absolute.display().to_string(), "~/.x", None);

        let events = collect_events(
            dirs.service_with_home(&home)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(
            deploy_state_of(&events),
            (1, 0),
            "{:?}",
            warning_messages(&events)
        );
        assert_eq!(std::fs::read_to_string(&absolute).unwrap(), "work");
    }

    // Two shared entries spelled differently for one file, both replaced by one
    // override, which deploys once.
    #[tokio::test]
    async fn one_override_replaces_two_spellings_of_one_shared_target_once() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let absolute = home.join(".x");
        spelled_pair(
            &dirs,
            "~/.x",
            "~/./.x",
            Some(&absolute.display().to_string()),
        );

        let events = collect_events(
            dirs.service_with_home(&home)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(
            deploy_state_of(&events),
            (1, 0),
            "{:?}",
            warning_messages(&events)
        );
        // Listed twice, the override would deploy, then be found in sync and
        // skipped: one deploy, but two passes over one entry.
        match get_operation_result(&events).expect("no Completed event") {
            OperationResult::Success(OperationSuccess::DotfilesApplied {
                skipped_count, ..
            }) => {
                assert_eq!(
                    *skipped_count, 0,
                    "the override must be reached once: {events:?}"
                );
            }
            other => panic!("expected DotfilesApplied, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&absolute).unwrap(), "work");
    }

    // Drift checks the override alone, as apply deploys it alone.
    #[tokio::test]
    async fn drift_checks_one_entry_for_a_cross_spelled_override() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        spelled_pair(&dirs, "~/.x", &home.join(".x").display().to_string(), None);

        let events = collect_events(dirs.service_with_home(&home).check_drift().await).await;

        assert_eq!(
            drift_summary(&events),
            (1, 1, 0),
            "(drifted, total, refused)"
        );
    }
}

// Entries of two specs deploying to one target. Neither deploys, each is refused,
// and drift refuses the same entries: a deploy state records one source per
// target, so deploying either would flip the record between them.
mod cross_spec_collisions {
    use super::*;

    // A package spec `name` with one repository-file entry on `target`, whose
    // source holds `name`.
    fn package_on(dirs: &TestDirs, name: &str, target: &str) {
        std::fs::create_dir_all(dirs.package_dir.join(name)).unwrap();
        std::fs::write(dirs.package_dir.join(name).join("rc"), name).unwrap();
        create_package_with_dotfiles(&dirs.package_dir, name, &[(&format!("{name}/rc"), target)]);
    }

    // A standalone dotfile spec `name` with one entry on `target`.
    fn standalone_on(dirs: &TestDirs, name: &str, target: &str) {
        std::fs::create_dir_all(dirs.dotfiles_dir.join(name)).unwrap();
        std::fs::write(dirs.dotfiles_dir.join(name).join("rc"), name).unwrap();
        std::fs::write(
            dirs.dotfiles_dir.join(format!("{name}.yml")),
            format!("name: {name}\ndotfiles:\n  - source: {name}/rc\n    target: \"{target}\"\n"),
        )
        .unwrap();
    }

    fn collision_messages(events: &[PackageEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::DotfileRefused { refusal, .. }
                    if refusal.condition == Condition::Collision =>
                {
                    Some(refusal.message.to_string())
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn two_packages_deploying_one_target_deploy_neither() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let target = home.join(".x");
        package_on(&dirs, "alpha", "~/.x");
        package_on(&dirs, "beta", "~/.x");
        package_on(&dirs, "gamma", "~/.other");

        let service = dirs.service_with_home(&home);
        let apply = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        let drift = collect_events(service.check_drift().await).await;

        let both = vec![(Condition::Collision, Location::Entry); 2];
        assert_eq!(refusals(&apply), both, "{:?}", warning_messages(&apply));
        assert_eq!(refused_count(&apply), 2);
        assert!(
            !target.exists(),
            "neither entry may write the shared target"
        );
        assert_eq!(
            std::fs::read_to_string(home.join(".other")).unwrap(),
            "gamma",
            "an unrelated package still deploys"
        );
        for message in collision_messages(&apply) {
            assert!(
                message.contains(
                    "package 'alpha' (dotfiles[0]) and package 'beta' (dotfiles[0]) \
                                  both deploy to"
                ),
                "{message}"
            );
            assert!(
                message.contains(&format!("'{}'", target.display())),
                "{message}"
            );
            assert!(!message.contains("standalone"), "{message}");
        }
        assert_eq!(refusals(&drift), both);
    }

    // Spelled `~` in the package and absolute in the standalone spec: one target.
    #[tokio::test]
    async fn a_package_and_a_standalone_spec_spelling_one_target_differently_are_refused() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let target = home.join(".x");
        package_on(&dirs, "alpha", "~/.x");
        standalone_on(&dirs, "loose", &target.display().to_string());

        let apply = collect_events(
            dirs.service_with_home(&home)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(refused_count(&apply), 2, "{:?}", warning_messages(&apply));
        assert!(!target.exists());
        let messages = collision_messages(&apply);
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(
            messages
                .iter()
                .any(|m| m.starts_with("Skipping '~/.x' in package 'alpha'")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("in standalone dotfile 'loose'")
                    && !m.contains("in package 'loose'")),
            "{messages:?}"
        );
    }

    // Deploying the one package a run names would overwrite the other spec's file.
    #[tokio::test]
    async fn applying_one_package_refuses_its_entry_that_another_spec_deploys() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        package_on(&dirs, "alpha", "~/.x");
        package_on(&dirs, "beta", "~/.x");

        let apply = collect_events(
            dirs.service_with_home(&home)
                .apply("alpha", ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(
            refusals(&apply),
            vec![(Condition::Collision, Location::Entry)]
        );
        assert!(!home.join(".x").exists());
    }

    // Nothing of a package refused whole deploys, so it refuses nothing else.
    #[tokio::test]
    async fn a_package_refused_whole_does_not_refuse_another_packages_entry() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        package_on(&dirs, "alpha", "~/.x");
        std::fs::create_dir_all(dirs.package_dir.join("broken")).unwrap();
        std::fs::write(dirs.package_dir.join("broken").join("rc"), "broken").unwrap();
        write_package_yaml(
            &dirs.package_dir,
            "broken",
            "name: broken\nconfigs: []\ndotfiles:\n  - source: broken/rc\n    target: \"~/.x\"\n\
             environments:\n  test:\n    install: \"echo installed\"\n",
        );

        let apply = collect_events(
            dirs.service_with_home(&home)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert!(
            collision_messages(&apply).is_empty(),
            "{:?}",
            warning_messages(&apply)
        );
        assert_eq!(std::fs::read_to_string(home.join(".x")).unwrap(), "alpha");
    }

    // An entry the target rule refuses still names the target, so the other
    // spec's entry is refused too: every entry sharing a target gets one answer.
    #[tokio::test]
    async fn an_entry_refused_for_its_own_reason_still_collides() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        package_on(&dirs, "alpha", "~/.x");
        std::fs::create_dir_all(dirs.package_dir.join("beta")).unwrap();
        create_package_with_dotfiles(&dirs.package_dir, "beta", &[("beta/missing", "~/.x")]);

        let apply = collect_events(
            dirs.service_with_home(&home)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(
            collision_messages(&apply).len(),
            2,
            "{:?}",
            warning_messages(&apply)
        );
        assert!(!home.join(".x").exists());
    }

    // The control: specs with distinct targets each deploy.
    #[tokio::test]
    async fn specs_with_distinct_targets_both_deploy() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        package_on(&dirs, "alpha", "~/.a");
        standalone_on(&dirs, "loose", "~/.b");

        let apply = collect_events(
            dirs.service_with_home(&home)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(refused_count(&apply), 0, "{:?}", warning_messages(&apply));
        assert_eq!(std::fs::read_to_string(home.join(".a")).unwrap(), "alpha");
        assert_eq!(std::fs::read_to_string(home.join(".b")).unwrap(), "loose");
    }
}

// A track of a file another spec already deploys would make a second entry for
// it, which apply then refuses with the first. Track refuses instead, and names
// the spec that has it.
mod track_refuses_another_specs_file {
    use super::*;

    fn package_with(dirs: &TestDirs, name: &str, yaml_dotfiles: &str) {
        write_package_yaml(
            &dirs.package_dir,
            name,
            &format!(
                "name: {name}\n{yaml_dotfiles}environments:\n  test:\n    install: \"echo i\"\n  work:\n    install: \"echo i\"\n"
            ),
        );
    }

    #[tokio::test]
    async fn tracking_a_file_a_package_deploys_is_refused() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let file = home.join(".gemrc");
        std::fs::write(&file, "gem: --no-document").unwrap();
        package_with(
            &dirs,
            "ruby",
            "dotfiles:\n  - source: ruby/gemrc\n    target: \"~/.gemrc\"\n",
        );

        let events = track_events(
            &dirs.service_with_home(&home),
            "gemrc",
            file.to_str().unwrap(),
        )
        .await;

        let failure = failure_message(&events);
        assert!(failure.contains("package 'ruby'"), "{failure}");
        assert!(
            failure.contains(&format!(
                "selfie package track-dotfile ruby {}",
                file.display()
            )),
            "{failure}"
        );
        assert!(
            !dirs.dotfiles_dir.join("gemrc.yml").exists(),
            "no spec may be written"
        );
        assert!(
            !dirs.dotfiles_dir.join("gemrc").exists(),
            "nothing may be copied"
        );
    }

    // Every scope of the other spec counts: its entry for another environment
    // deploys the file on the machines using that environment.
    #[tokio::test]
    async fn tracking_a_file_another_spec_deploys_in_another_environment_is_refused() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let file = home.join(".gemrc");
        std::fs::write(&file, "gem: --no-document").unwrap();
        write_package_yaml(
            &dirs.package_dir,
            "ruby",
            "name: ruby\nenvironments:\n  test:\n    install: \"echo i\"\n  work:\n    install: \"echo i\"\n    dotfiles:\n      - source: ruby/gemrc\n        target: \"~/.gemrc\"\n",
        );
        create_package_with_dotfiles(&dirs.package_dir, "gem", &[]);

        let events = collect_events(
            dirs.service_with_home(&home)
                .track_for_package("gem", file.to_str().unwrap())
                .await,
        )
        .await;

        let failure = failure_message(&events);
        assert!(failure.contains("package 'ruby'"), "{failure}");
        assert!(!dirs.package_dir.join("gem").join(".gemrc").exists());
    }

    // Tracking the same file under the same standalone name again finds the spec it
    // would write, not another spec, and says so.
    #[tokio::test]
    async fn a_second_standalone_track_under_one_name_finds_its_own_spec() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let file = home.join(".gemrc");
        std::fs::write(&file, "gem: --no-document").unwrap();
        let service = dirs.service_with_home(&home);
        let first = track_events(&service, "gemrc", file.to_str().unwrap()).await;
        assert!(
            matches!(
                get_operation_result(&first),
                Some(OperationResult::Success(_))
            ),
            "{first:?}"
        );

        let refusal = name_refusal(service, "gemrc", &file).await;

        assert_eq!(
            refusal.to_string(),
            format!(
                "A dotfile spec named 'gemrc' already exists ({}).",
                dirs.dotfiles_dir.join("gemrc.yml").display()
            )
        );
    }

    // A name several files claim leaves none of them used, but any of them may
    // track the file: the track names the files and goes on.
    #[tokio::test]
    async fn an_ambiguous_name_is_named_as_unchecked() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let file = home.join(".gemrc");
        std::fs::write(&file, "gem: --no-document").unwrap();
        for ext in ["yml", "yaml"] {
            std::fs::write(
                dirs.package_dir.join(format!("ruby.{ext}")),
                "name: ruby\nenvironments:\n  test:\n    install: \"echo i\"\n",
            )
            .unwrap();
        }

        let events = track_events(
            &dirs.service_with_home(&home),
            "gemrc",
            file.to_str().unwrap(),
        )
        .await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "{events:?}"
        );
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("Could not check")
                && w.contains("ruby.yml")
                && w.contains("ruby.yaml")),
            "{warnings:?}"
        );
    }

    // A package directory with nothing at its path holds no specs: no warning, and
    // the standalone specs are still checked.
    #[tokio::test]
    async fn an_absent_package_directory_still_checks_the_standalone_specs() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let file = home.join(".gemrc");
        std::fs::write(&file, "gem: --no-document").unwrap();
        std::fs::create_dir_all(dirs.dotfiles_dir.join("old")).unwrap();
        std::fs::write(
            dirs.dotfiles_dir.join("old.yml"),
            "name: old\ndotfiles:\n  - source: old/gemrc\n    target: \"~/.gemrc\"\n",
        )
        .unwrap();
        std::fs::remove_dir_all(&dirs.package_dir).unwrap();

        let events = track_events(
            &dirs.service_with_home(&home),
            "gemrc",
            file.to_str().unwrap(),
        )
        .await;

        let failure = failure_message(&events);
        assert!(failure.contains("standalone dotfile 'old'"), "{failure}");
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().all(|w| !w.contains("Could not check")),
            "{warnings:?}"
        );
    }

    // The remedy is a command to paste, so a target with a space is quoted.
    #[tokio::test]
    async fn the_remedy_command_quotes_its_arguments() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let file = home.join("my rc");
        std::fs::write(&file, "x").unwrap();
        package_with(
            &dirs,
            "ruby",
            "dotfiles:\n  - source: ruby/rc\n    target: \"~/my rc\"\n",
        );

        let events =
            track_events(&dirs.service_with_home(&home), "rc", file.to_str().unwrap()).await;

        let failure = failure_message(&events);
        assert!(
            failure.contains(&format!(
                "selfie package track-dotfile ruby '{}'",
                file.display()
            )),
            "{failure}"
        );
    }

    // A dotfiles directory that cannot be listed may hold a spec tracking the file.
    // The track says so in the listing error's own words, which name the
    // directory and what selfie found there, and goes on.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_dotfiles_directory_is_named_as_unchecked() {
        use std::os::unix::fs::PermissionsExt as _;

        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let file = home.join(".gemrc");
        std::fs::write(&file, "gem: --no-document").unwrap();
        create_package_with_dotfiles(&dirs.package_dir, "gem", &[]);
        std::fs::set_permissions(&dirs.dotfiles_dir, std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let _restore = RestoreMode(dirs.dotfiles_dir.clone(), 0o755);
        if std::fs::read_dir(&dirs.dotfiles_dir).is_ok() {
            eprintln!("SKIP: running as root, mode bits ignored");
            return;
        }

        let events = collect_events(
            dirs.service_with_home(&home)
                .track_for_package("gem", file.to_str().unwrap())
                .await,
        )
        .await;

        let warning = warning_messages(&events)
            .into_iter()
            .find(|w| w.starts_with("Could not check the standalone dotfiles"))
            .expect("the unreadable dotfiles directory is named");
        assert!(
            warning.contains(&dirs.dotfiles_dir.display().to_string()),
            "{warning}"
        );
        assert!(
            !warning.contains("the dotfiles directory could not be read"),
            "{warning}"
        );
    }

    // A spec that does not parse may track the file too. The track names it and
    // goes on, since refusing for an unrelated broken spec helps nobody.
    #[tokio::test]
    async fn an_unparsable_spec_does_not_block_a_track() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.clone();
        let file = home.join(".gemrc");
        std::fs::write(&file, "gem: --no-document").unwrap();
        std::fs::write(dirs.package_dir.join("broken.yml"), "{{{\n").unwrap();

        let events = track_events(
            &dirs.service_with_home(&home),
            "gemrc",
            file.to_str().unwrap(),
        )
        .await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "{:?}",
            get_operation_result(&events)
        );
        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("broken.yml") && w.contains("Could not check")),
            "{warnings:?}"
        );
    }
}

// What collecting packages finds leaves in the order found, each finding with its
// own message, so a reader has every caveat before the answer it qualifies.
mod collection_findings {
    use super::*;

    // A spec of `name` in `dir` deploying to `target`.
    fn spec_in(dir: &std::path::Path, file: &str, name: &str, target: &std::path::Path) {
        std::fs::write(
            dir.join(file),
            format!(
                "name: {name}\ndotfiles:\n  - source: {name}/rc\n    target: \"{}\"\n\
                 environments:\n  test:\n    install: \"echo i\"\n",
                target.display()
            ),
        )
        .unwrap();
    }

    // Each message leaves in the order its finding was made: a packages/
    // ambiguity before the duplicate-name warning about a later name, and a
    // dotfiles/ ambiguity after it.
    #[tokio::test]
    async fn collection_findings_leave_in_the_order_found() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join(".x");
        spec_in(&dirs.package_dir, "aaa.yml", "aaa", &target);
        spec_in(&dirs.package_dir, "aaa.yaml", "aaa", &target);
        spec_in(&dirs.package_dir, "mmm.yml", "mmm", &target);
        spec_in(&dirs.dotfiles_dir, "mmm.yml", "mmm", &target);
        spec_in(&dirs.dotfiles_dir, "zzz.yml", "zzz", &target);
        spec_in(&dirs.dotfiles_dir, "zzz.yaml", "zzz", &target);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        let refused_name = |name: &str| {
            events.iter().position(|e| {
                matches!(e,
                PackageEvent::PackagesRefused { packages, .. }
                    if packages.iter().any(|p| p.name == name))
            })
        };
        let duplicate = events
            .iter()
            .position(|e| {
                matches!(e,
                PackageEvent::ComposedWarning { warning, .. }
                    if warning.to_string().starts_with("Duplicate name 'mmm'"))
            })
            .expect("the duplicate-name warning");
        let aaa = refused_name("aaa").expect("the packages/ ambiguity");
        let zzz = refused_name("zzz").expect("the dotfiles/ ambiguity");
        assert!(aaa < duplicate && duplicate < zzz, "{events:?}");
    }

    // A deployed record no entry produces, so the orphan check has something to
    // say about a short collection.
    fn seed_orphan(dirs: &TestDirs) {
        let mut state = DeployState::empty();
        let gone = dirs.target_dir.join(".gone");
        std::fs::write(&gone, "x").unwrap();
        state.record_deployment(&gone.display().to_string(), "old/rc", "seeded", None, None);
        std::fs::write(
            dirs.state_dir.join("deploy-state.yml"),
            selfie::yaml::serialize(&state).unwrap(),
        )
        .unwrap();
    }

    // With an unparsable packages/ spec and a dotfiles directory selfie cannot
    // read, the directory is the first refusal: the orphan notice blames it, and
    // under `stop_on_error` so does the stop.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_dotfiles_directory_is_the_first_refusal() {
        use std::os::unix::fs::PermissionsExt as _;

        let dirs = TestDirs::new();
        let target = dirs.target_dir.join(".x");
        spec_in(&dirs.package_dir, "ok.yml", "ok", &target);
        std::fs::create_dir_all(dirs.package_dir.join("ok")).unwrap();
        std::fs::write(dirs.package_dir.join("ok").join("rc"), "ok").unwrap();
        std::fs::write(dirs.package_dir.join("broken.yml"), "{{{\n").unwrap();
        seed_orphan(&dirs);
        std::fs::set_permissions(&dirs.dotfiles_dir, std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let _restore = RestoreMode(dirs.dotfiles_dir.clone(), 0o755);
        if std::fs::read_dir(&dirs.dotfiles_dir).is_ok() {
            eprintln!("SKIP: running as root, mode bits ignored");
            return;
        }

        let carried_on =
            collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        // Read from the event worded from parts alone, so the warning sent as a
        // String instead is not found.
        let notice = carried_on
            .iter()
            .find_map(|event| match event {
                PackageEvent::ComposedWarning { warning, .. }
                    if warning.to_string().starts_with("Not checking") =>
                {
                    Some(warning.to_string())
                }
                _ => None,
            })
            .expect("the orphan check names its shortfall");
        assert!(
            notice.contains("the dotfiles directory could not be read"),
            "{notice}"
        );

        let dirs = dirs.stopping_on_error(true);
        let stopped = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let failure = failure_message(&stopped);
        assert!(
            failure.contains("the standalone dotfiles directory could not be read"),
            "{failure}"
        );
    }

    // A named apply still says why the dotfiles directory was not read, though it
    // counts no refusal of its own for it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_named_apply_still_says_the_dotfiles_directory_could_not_be_read() {
        use std::os::unix::fs::PermissionsExt as _;

        let dirs = TestDirs::new();
        let target = dirs.target_dir.join(".rc");
        std::fs::create_dir_all(dirs.package_dir.join("app")).unwrap();
        std::fs::write(dirs.package_dir.join("app").join("rc"), "rc").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "app",
            &[("app/rc", target.to_str().unwrap())],
        );
        std::fs::set_permissions(&dirs.dotfiles_dir, std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let _restore = RestoreMode(dirs.dotfiles_dir.clone(), 0o755);
        if std::fs::read_dir(&dirs.dotfiles_dir).is_ok() {
            eprintln!("SKIP: running as root, mode bits ignored");
            return;
        }

        let events = collect_events(
            dirs.service_with_dotfiles()
                .apply("app", ApplyOptions::default())
                .await,
        )
        .await;

        let warnings = warning_messages(&events);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("Failed to load standalone dotfiles")),
            "{warnings:?}"
        );
        assert_eq!(refused_count(&events), 0, "{events:?}");
    }
}

// The package each deploy-state record names, which is what lets `apply <name>`
// tell its own records from another package's.
mod recorded_package {
    use super::*;

    pub(super) fn state_in(dirs: &TestDirs) -> DeployState {
        let written =
            std::fs::read_to_string(dirs.state_dir.join("deploy-state.yml")).expect("state file");
        selfie::yaml::parse(&written).expect("state file parses")
    }

    // Recorded by the spec's file name with case folded, the name `apply <name>`
    // matches on, and not by the `name:` field.
    #[tokio::test]
    async fn apply_records_the_folded_spec_name_of_the_package() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("app")).unwrap();
        std::fs::write(dirs.package_dir.join("app/rc"), "x").unwrap();
        let target = dirs.target_dir.join("rc");
        write_package_yaml(
            &dirs.package_dir,
            "MyApp",
            &format!(
                "name: something-else\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  - source: app/rc\n    target: \"{}\"\n",
                target.display()
            ),
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        assert_eq!(refused_count(&events), 0, "{events:?}");

        let state = state_in(&dirs);
        let entry = state
            .get(&target.display().to_string())
            .expect("the target is recorded");
        assert_eq!(entry.package(), Some("myapp"));
    }

    // Track is given the name as typed, which may carry capitals; what it
    // records must match what apply records for the spec it wrote.
    #[tokio::test]
    async fn track_records_the_folded_spec_name_not_the_name_as_typed() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("starship.toml");
        std::fs::write(&target, "format = \"$all\"").unwrap();

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "StarShip",
            target.to_str().unwrap(),
        )
        .await;
        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "{events:?}"
        );

        let state = state_in(&dirs);
        let entry = state
            .get(&target.display().to_string())
            .expect("the target is recorded");
        assert_eq!(entry.package(), Some("starship"));
    }

    // Track knows which directory holds the spec it wrote beside the copy, so its
    // record names it, as apply's would.
    #[tokio::test]
    async fn track_records_the_directory_its_copy_is_in() {
        use selfie::package::event::BaseKind;

        let dirs = TestDirs::new();
        let standalone = dirs.target_dir.join("starship.toml");
        std::fs::write(&standalone, "format = \"$all\"").unwrap();
        track_events(
            &dirs.service_with_dotfiles(),
            "starship",
            standalone.to_str().unwrap(),
        )
        .await;

        let packaged = dirs.target_dir.join("batconfig");
        std::fs::write(&packaged, "--theme=ansi").unwrap();
        create_package_with_dotfiles(&dirs.package_dir, "bat", &[]);
        collect_events(
            dirs.service_with_dotfiles()
                .track_for_package("bat", packaged.to_str().unwrap())
                .await,
        )
        .await;

        let state = state_in(&dirs);
        let base = |target: &std::path::Path| {
            state
                .get(&target.display().to_string())
                .expect("the target is recorded")
                .base()
        };
        assert_eq!(base(&standalone), Some(BaseKind::DotfilesDirectory));
        assert_eq!(base(&packaged), Some(BaseKind::PackageDirectory));
    }
}

// Deploy-state records whose target no entry deploys to any more. selfie reports
// such a file while it is there and drops the record once it is gone; it never
// touches the file.
mod orphans {
    use super::recorded_package::state_in;
    use super::*;

    // Every orphan event, as `(source, target)`.
    fn orphans(events: &[PackageEvent]) -> Vec<(String, String)> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::DotfileOrphaned { source, target, .. } => {
                    Some((source.to_string(), target.clone()))
                }
                _ => None,
            })
            .collect()
    }

    // The package each orphan event names, in event order.
    fn orphan_packages(events: &[PackageEvent]) -> Vec<Option<String>> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::DotfileOrphaned { package, .. } => Some(package.clone()),
                _ => None,
            })
            .collect()
    }

    fn orphan_count(events: &[PackageEvent]) -> usize {
        match get_operation_result(events).expect("no Completed event") {
            OperationResult::Success(success) => success
                .orphan_count()
                .unwrap_or_else(|| panic!("no orphan count on {success:?}")),
            other => panic!("expected a success, got {other:?}"),
        }
    }

    // Warnings saying the orphan check was skipped.
    fn skipped_checks(events: &[PackageEvent]) -> usize {
        warning_messages(events)
            .iter()
            .filter(|message| message.contains("for orphans"))
            .count()
    }

    fn target(dirs: &TestDirs, file: &str) -> String {
        dirs.target_dir.join(file).display().to_string()
    }

    // A package `name` deploying each of `files` from `packages/<name>/<file>` to
    // `target/<file>`.
    fn package(dirs: &TestDirs, name: &str, files: &[&str]) {
        let source_dir = dirs.package_dir.join(name);
        std::fs::create_dir_all(&source_dir).unwrap();
        let mut entries = Vec::new();
        for file in files {
            std::fs::write(source_dir.join(file), format!("{name} {file}")).unwrap();
            entries.push((format!("{name}/{file}"), target(dirs, file)));
        }
        let pairs: Vec<(&str, &str)> = entries
            .iter()
            .map(|(source, target)| (source.as_str(), target.as_str()))
            .collect();
        create_package_with_dotfiles(&dirs.package_dir, name, &pairs);
    }

    // Add a record to the state file, as though an earlier run had deployed
    // `source` to `target` for `package`.
    fn seed(dirs: &TestDirs, target: &str, source: &str, package: Option<&str>) {
        let path = dirs.state_dir.join("deploy-state.yml");
        let mut state = if path.exists() {
            state_in(dirs)
        } else {
            DeployState::empty()
        };
        state.record_deployment(target, source, "seeded", package, None);
        std::fs::write(&path, selfie::yaml::serialize(&state).unwrap()).unwrap();
    }

    // A file the user still has at an orphaned target.
    fn leave_file(dirs: &TestDirs, file: &str) {
        std::fs::write(dirs.target_dir.join(file), "the user's copy").unwrap();
    }

    async fn run_apply_all(dirs: &TestDirs) -> Vec<PackageEvent> {
        collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await
    }

    async fn run_apply(dirs: &TestDirs, name: &str) -> Vec<PackageEvent> {
        collect_events(dirs.service().apply(name, ApplyOptions::default()).await).await
    }

    async fn run_dry_run(dirs: &TestDirs) -> Vec<PackageEvent> {
        let options = ApplyOptions {
            dry_run: true,
            ..ApplyOptions::default()
        };
        collect_events(dirs.service().apply_all(options).await).await
    }

    async fn run_drift(dirs: &TestDirs) -> Vec<PackageEvent> {
        collect_events(dirs.service().check_drift().await).await
    }

    fn recorded(dirs: &TestDirs, target: &str) -> bool {
        state_in(dirs).get(target).is_some()
    }

    // The bead's case: an entry's target changed. The old file is reported, kept
    // and left as it was; the entry's new target, which the run just recorded, is
    // not reported.
    #[tokio::test]
    async fn a_moved_target_is_reported_by_apply_and_drift_and_kept() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        seed(&dirs, &target(&dirs, "old"), "app/old", Some("app"));
        leave_file(&dirs, "old");

        let events = run_apply_all(&dirs).await;
        assert_eq!(
            orphans(&events),
            vec![("app/old".to_string(), target(&dirs, "old"))]
        );
        assert_eq!(orphan_packages(&events), vec![Some("app".to_string())]);
        assert_eq!(orphan_count(&events), 1);
        assert_eq!(refused_count(&events), 0, "an orphan is not a refusal");
        match get_operation_result(&events).unwrap() {
            OperationResult::Success(success) => {
                assert!(!success.had_refusals());
                let OperationSuccess::DotfilesApplied {
                    steps_completed, ..
                } = success
                else {
                    panic!("expected DotfilesApplied, got {success:?}");
                };
                assert_eq!(
                    steps_completed.total, 1,
                    "an orphan is not an entry's outcome"
                );
            }
            other => panic!("expected a success, got {other:?}"),
        }
        assert!(recorded(&dirs, &target(&dirs, "old")));
        assert!(recorded(&dirs, &target(&dirs, "new")));
        assert_eq!(
            std::fs::read_to_string(dirs.target_dir.join("old")).unwrap(),
            "the user's copy"
        );

        let events = run_drift(&dirs).await;
        assert_eq!(
            orphans(&events),
            vec![("app/old".to_string(), target(&dirs, "old"))]
        );
        assert_eq!(orphan_count(&events), 1);
        assert_eq!(drift_summary(&events).0, 0, "an orphan is not drift");
    }

    // Once the file is gone, only a run that writes drops its record, and it
    // reports nothing.
    #[tokio::test]
    async fn a_gone_orphan_is_dropped_by_apply_and_kept_by_drift_and_a_dry_run() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        seed(&dirs, &target(&dirs, "old"), "app/old", Some("app"));

        let events = run_drift(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert!(recorded(&dirs, &target(&dirs, "old")));

        let events = run_dry_run(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert!(recorded(&dirs, &target(&dirs, "old")));

        let events = run_apply_all(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert_eq!(orphan_count(&events), 0);
        assert!(!recorded(&dirs, &target(&dirs, "old")));
        assert!(recorded(&dirs, &target(&dirs, "new")));
    }

    // A dry run reports what it finds and changes nothing.
    #[tokio::test]
    async fn a_dry_run_reports_an_orphan_and_writes_nothing() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        seed(&dirs, &target(&dirs, "old"), "app/old", None);
        leave_file(&dirs, "old");
        let before = std::fs::read(dirs.state_dir.join("deploy-state.yml")).unwrap();

        let events = run_dry_run(&dirs).await;
        assert_eq!(orphans(&events).len(), 1, "{events:?}");
        assert_eq!(
            std::fs::read(dirs.state_dir.join("deploy-state.yml")).unwrap(),
            before
        );
    }

    // A target below a dangling link may be on a volume that is not mounted, so
    // it counts as present: reported, and its record kept.
    #[tokio::test]
    async fn a_target_below_a_dangling_link_keeps_its_record() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        std::os::unix::fs::symlink(
            dirs.target_dir.join("unmounted"),
            dirs.target_dir.join("vol"),
        )
        .unwrap();
        let old = dirs.target_dir.join("vol/old").display().to_string();
        seed(&dirs, &old, "app/old", Some("app"));

        let events = run_apply_all(&dirs).await;
        assert_eq!(orphans(&events), vec![("app/old".to_string(), old.clone())]);
        assert!(recorded(&dirs, &old));
    }

    // A path selfie cannot classify may hold the file, so it too is reported and
    // kept.
    #[tokio::test]
    async fn a_target_that_cannot_be_checked_keeps_its_record() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        let looped = dirs.target_dir.join("loop");
        std::os::unix::fs::symlink(&looped, &looped).unwrap();
        let old = looped.join("old").display().to_string();
        seed(&dirs, &old, "app/old", Some("app"));

        let events = run_apply_all(&dirs).await;
        assert_eq!(orphans(&events), vec![("app/old".to_string(), old.clone())]);
        assert!(recorded(&dirs, &old));
    }

    // An entry apply refuses still names its target, so its record is neither
    // reported nor dropped, even with the file gone.
    #[tokio::test]
    async fn a_refused_entry_keeps_its_gone_targets_record() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["kept"]);
        std::fs::remove_file(dirs.package_dir.join("app/kept")).unwrap();
        seed(&dirs, &target(&dirs, "kept"), "app/kept", Some("app"));

        let events = run_apply_all(&dirs).await;
        assert_eq!(refused_count(&events), 1, "{events:?}");
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert!(recorded(&dirs, &target(&dirs, "kept")));
    }

    // A spec that could not be loaded may be the one deploying a target, so no
    // record is judged, gone or not, and the skip is said once.
    #[tokio::test]
    async fn an_unloadable_spec_stops_the_check_and_says_so_once() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        std::fs::write(dirs.package_dir.join("broken.yml"), "name: [unclosed\n").unwrap();
        seed(&dirs, &target(&dirs, "present"), "broken/present", None);
        seed(&dirs, &target(&dirs, "gone"), "broken/gone", None);
        seed(&dirs, &target(&dirs, "app-old"), "app/old", Some("app"));
        leave_file(&dirs, "present");
        leave_file(&dirs, "app-old");

        let events = run_apply_all(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert_eq!(skipped_checks(&events), 1, "{events:?}");
        assert!(
            warning_messages(&events)
                .iter()
                .any(|message| message.contains("for orphans") && message.contains("broken.yml")),
            "the warning must name the spec that stopped the check: {events:?}"
        );
        assert!(recorded(&dirs, &target(&dirs, "gone")));

        // A named apply hides the warning naming the spec, so its own warning is
        // the only place the spec is named.
        let events = run_apply(&dirs, "app").await;
        assert!(
            warning_messages(&events)
                .iter()
                .any(|message| message.contains("for orphans") && message.contains("broken.yml")),
            "{events:?}"
        );

        let events = run_drift(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert_eq!(skipped_checks(&events), 1, "{events:?}");
    }

    // A package refused whole, here for a misspelled `dotfiles` key, has entries
    // nothing read.
    #[tokio::test]
    async fn a_refused_package_stops_the_check() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        write_package_yaml(
            &dirs.package_dir,
            "typo",
            "name: typo\nenvironments:\n  test:\n    install: \"true\"\nconfigs:\n  - source: typo/x\n    target: /nowhere\n",
        );
        seed(&dirs, &target(&dirs, "old"), "typo/x", Some("typo"));
        leave_file(&dirs, "old");

        let events = run_drift(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert_eq!(skipped_checks(&events), 1, "{events:?}");
    }

    // A configured dotfiles directory that is not there leaves out every
    // standalone dotfile, which is how a typo in the setting looks.
    #[tokio::test]
    async fn an_absent_dotfiles_directory_stops_the_check() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        std::fs::remove_dir(&dirs.dotfiles_dir).unwrap();
        seed(&dirs, &target(&dirs, "old"), "old/old", Some("old"));
        leave_file(&dirs, "old");

        let events = run_drift(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert_eq!(skipped_checks(&events), 1, "{events:?}");
    }

    // Without a home directory no `~` target resolves, so a record under the home
    // directory cannot be matched to its entry.
    #[tokio::test]
    async fn a_home_that_cannot_be_resolved_stops_the_check() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(dirs.package_dir.join("app")).unwrap();
        std::fs::write(dirs.package_dir.join("app/rc"), "x").unwrap();
        create_package_with_dotfiles(&dirs.package_dir, "app", &[("app/rc", "~/.rc")]);
        // A package with an absolute target, so something is deployed and only the
        // home directory stands between the record and its entry.
        package(&dirs, "abs", &["abs"]);
        let rc = home.join(".rc").display().to_string();
        seed(&dirs, &rc, "app/rc", Some("app"));
        std::fs::write(home.join(".rc"), "x").unwrap();

        // A relative "home" is one `deploy_target` refuses to expand against.
        let service = dirs.service_with_home(std::path::Path::new("relative-home"));
        let events = collect_events(service.check_drift().await).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert_eq!(skipped_checks(&events), 1, "{events:?}");
    }

    // A name several files claim, where none deploys anything here, is no
    // refusal, so the check still runs and still judges correctly.
    #[tokio::test]
    async fn an_unrefused_ambiguity_does_not_stop_the_check() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        for file in ["dup.yml", "dup.yaml"] {
            std::fs::write(
                dirs.package_dir.join(file),
                "name: dup\nenvironments:\n  test:\n    install: \"true\"\n",
            )
            .unwrap();
        }
        seed(&dirs, &target(&dirs, "old"), "app/old", Some("app"));
        leave_file(&dirs, "old");
        run_apply_all(&dirs).await;

        let events = run_drift(&dirs).await;
        assert_eq!(skipped_checks(&events), 0, "{events:?}");
        assert_eq!(
            orphans(&events),
            vec![("app/old".to_string(), target(&dirs, "old"))]
        );
    }

    // Only the current environment's entries count: another environment's target
    // is not deployed here.
    #[tokio::test]
    async fn a_target_only_another_environment_deploys_is_an_orphan() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("app")).unwrap();
        std::fs::write(dirs.package_dir.join("app/x"), "x").unwrap();
        write_package_yaml(
            &dirs.package_dir,
            "app",
            &format!(
                "name: app\ndotfiles:\n  - source: app/x\n    target: \"{}\"\nenvironments:\n  test:\n    install: \"true\"\n  other:\n    install: \"true\"\n    dotfiles:\n      - source: app/x\n        target: \"{}\"\n",
                target(&dirs, "here"),
                target(&dirs, "other")
            ),
        );
        seed(&dirs, &target(&dirs, "other"), "app/x", Some("app"));
        leave_file(&dirs, "other");

        let events = run_drift(&dirs).await;
        assert_eq!(
            orphans(&events),
            vec![("app/x".to_string(), target(&dirs, "other"))]
        );
    }

    // An environment's entry overriding a shared one by its raw target still
    // deploys to that target.
    #[tokio::test]
    async fn an_overridden_shared_target_is_not_an_orphan() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("app")).unwrap();
        std::fs::write(dirs.package_dir.join("app/shared"), "s").unwrap();
        std::fs::write(dirs.package_dir.join("app/mine"), "m").unwrap();
        let rc = target(&dirs, "rc");
        write_package_yaml(
            &dirs.package_dir,
            "app",
            &format!(
                "name: app\ndotfiles:\n  - source: app/shared\n    target: \"{rc}\"\nenvironments:\n  test:\n    install: \"true\"\n    dotfiles:\n      - source: app/mine\n        target: \"{rc}\"\n"
            ),
        );
        seed(&dirs, &rc, "app/shared", Some("app"));
        leave_file(&dirs, "rc");

        let events = run_drift(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
    }

    // A secret-bearing entry records nothing, but it still deploys to its
    // target, so a record there is not an orphan.
    #[tokio::test]
    async fn a_secret_bearing_target_is_not_an_orphan() {
        let dirs = TestDirs::new();
        let creds = target(&dirs, "creds");
        write_package_yaml(
            &dirs.package_dir,
            "app",
            &format!(
                "name: app\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  - command: \"true\"\n    target: \"{creds}\"\n"
            ),
        );
        seed(&dirs, &creds, "app/creds", Some("app"));
        leave_file(&dirs, "creds");

        let events = run_drift(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
    }

    // Two entries of one package sharing a target are refused, and both still
    // name it.
    #[tokio::test]
    async fn colliding_entries_still_name_their_target() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("app")).unwrap();
        std::fs::write(dirs.package_dir.join("app/a"), "a").unwrap();
        std::fs::write(dirs.package_dir.join("app/b"), "b").unwrap();
        let rc = target(&dirs, "rc");
        create_package_with_dotfiles(&dirs.package_dir, "app", &[("app/a", &rc), ("app/b", &rc)]);
        seed(&dirs, &rc, "app/a", Some("app"));
        leave_file(&dirs, "rc");

        let events = run_drift(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
    }

    // A standalone dotfile's target is deployed like a package's.
    #[tokio::test]
    async fn a_standalone_dotfiles_target_is_not_an_orphan() {
        let dirs = TestDirs::new();
        let rc = dirs.target_dir.join("starship.toml");
        std::fs::write(&rc, "format").unwrap();
        let events = track_events(
            &dirs.service_with_dotfiles(),
            "starship",
            rc.to_str().unwrap(),
        )
        .await;
        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "{events:?}"
        );

        let events = run_drift(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert_eq!(orphan_count(&events), 0);
    }

    // Track records the target expanded, and the survey must build the same key
    // from the `~` form the spec holds, or every tracked file reads as orphaned
    // on its first apply.
    #[tokio::test]
    async fn a_tracked_file_under_home_is_never_an_orphan() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".gitconfig"), "[user]").unwrap();
        std::fs::write(dirs.target_dir.join("abs.conf"), "abs").unwrap();
        let service = dirs.service_with_home(&home);

        for (name, path) in [("git", "~/.gitconfig"), ("abs", "")] {
            let path = if path.is_empty() {
                dirs.target_dir.join("abs.conf").display().to_string()
            } else {
                path.to_string()
            };
            let events = track_events(&service, name, &path).await;
            assert!(
                matches!(
                    get_operation_result(&events),
                    Some(OperationResult::Success(_))
                ),
                "{events:?}"
            );
        }

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert_eq!(skipped_checks(&events), 0, "{events:?}");
        let events = collect_events(service.check_drift().await).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert_eq!(state_in(&dirs).entries().len(), 2);
    }

    // `apply <name>` speaks only of its own package's records.
    #[tokio::test]
    async fn a_named_apply_reports_only_its_own_packages_orphans() {
        let dirs = TestDirs::new();
        package(&dirs, "alpha", &["a"]);
        package(&dirs, "beta", &["b"]);
        seed(&dirs, &target(&dirs, "a-old"), "alpha/a-old", Some("alpha"));
        seed(&dirs, &target(&dirs, "b-old"), "beta/b-old", Some("beta"));
        seed(&dirs, &target(&dirs, "legacy"), "x/legacy", None);
        for file in ["a-old", "b-old", "legacy"] {
            leave_file(&dirs, file);
        }

        let events = run_apply(&dirs, "Alpha").await;
        assert_eq!(
            orphans(&events),
            vec![("alpha/a-old".to_string(), target(&dirs, "a-old"))]
        );
        assert_eq!(orphan_count(&events), 1);

        // A record naming no package belongs to no named apply; apply-all reports
        // it, naming no package.
        let events = run_apply_all(&dirs).await;
        assert_eq!(orphans(&events).len(), 3, "{events:?}");
        assert_eq!(
            orphan_packages(&events),
            vec![Some("alpha".to_string()), Some("beta".to_string()), None]
        );
    }

    // A target two packages deploy to is recorded under whichever wrote it last.
    // When that one drops its entry, the other still deploys there.
    #[tokio::test]
    async fn a_named_apply_judges_against_every_package() {
        let dirs = TestDirs::new();
        package(&dirs, "alpha", &["shared"]);
        package(&dirs, "beta", &["b"]);
        seed(&dirs, &target(&dirs, "shared"), "beta/shared", Some("beta"));
        leave_file(&dirs, "shared");

        let events = run_apply(&dirs, "beta").await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert!(recorded(&dirs, &target(&dirs, "shared")));
    }

    // A named apply drops its own gone records and leaves another package's.
    #[tokio::test]
    async fn a_named_apply_drops_only_its_own_gone_records() {
        let dirs = TestDirs::new();
        package(&dirs, "alpha", &["a"]);
        package(&dirs, "beta", &["b"]);
        seed(&dirs, &target(&dirs, "a-old"), "alpha/a-old", Some("alpha"));
        seed(&dirs, &target(&dirs, "b-old"), "beta/b-old", Some("beta"));

        let events = run_apply(&dirs, "alpha").await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert!(!recorded(&dirs, &target(&dirs, "a-old")));
        assert!(recorded(&dirs, &target(&dirs, "b-old")));
    }

    // A record written before `package` existed is attributed by the next apply
    // that writes, when exactly one package deploys to it, and not by a dry run.
    // A target two packages name is refused for both, and its record is left
    // unattributed rather than guessed.
    #[tokio::test]
    async fn a_legacy_record_is_attributed_by_an_apply() {
        let dirs = TestDirs::new();
        package(&dirs, "alpha", &["a", "shared"]);
        package(&dirs, "beta", &["shared"]);
        run_apply_all(&dirs).await;
        let mut state = state_in(&dirs);
        let key = target(&dirs, "a");
        let entry = state.get(&key).unwrap().clone();
        state.record_deployment(&key, entry.source(), entry.checksum(), None, None);
        std::fs::write(
            dirs.state_dir.join("deploy-state.yml"),
            selfie::yaml::serialize(&state).unwrap(),
        )
        .unwrap();
        seed(&dirs, &target(&dirs, "shared"), "alpha/shared", None);

        run_dry_run(&dirs).await;
        assert_eq!(
            state_in(&dirs).get(&target(&dirs, "a")).unwrap().package(),
            None
        );

        let events = run_apply_all(&dirs).await;
        assert_eq!(
            refused_count(&events),
            2,
            "the shared target's two entries: {events:?}"
        );
        let state = state_in(&dirs);
        assert_eq!(
            state.get(&target(&dirs, "a")).unwrap().package(),
            Some("alpha")
        );
        assert_eq!(
            state.get(&target(&dirs, "shared")).unwrap().package(),
            None,
            "two packages deploy there, so neither is guessed"
        );
    }

    // A record that names no base, in sync with its source, gains one from the
    // next apply that writes, and keeps its package.
    #[tokio::test]
    async fn an_apply_places_an_in_sync_record_and_keeps_its_package() {
        let dirs = TestDirs::new();
        package(&dirs, "alpha", &["a"]);
        run_apply_all(&dirs).await;
        // The record keeps its package, so the orphan check has nothing to
        // attribute and its own save cannot carry the placement.
        let mut state = state_in(&dirs);
        let key = target(&dirs, "a");
        let entry = state.get(&key).unwrap().clone();
        state.record_deployment(&key, "as spelled", entry.checksum(), entry.package(), None);
        std::fs::write(
            dirs.state_dir.join("deploy-state.yml"),
            selfie::yaml::serialize(&state).unwrap(),
        )
        .unwrap();

        run_dry_run(&dirs).await;
        assert_eq!(
            state_in(&dirs).get(&target(&dirs, "a")).unwrap().base(),
            None
        );

        run_apply_all(&dirs).await;
        let state = state_in(&dirs);
        let a = state.get(&target(&dirs, "a")).unwrap();
        assert_eq!(
            a.base(),
            Some(selfie::package::event::BaseKind::PackageDirectory)
        );
        assert_eq!(a.source(), "alpha/a");
        assert_eq!(
            a.package(),
            Some("alpha"),
            "placing a record names the package that deploys it"
        );
    }

    // Placing a record is housekeeping: a state that cannot be written costs the
    // location and nothing else, so a run where everything is in sync still
    // succeeds, with a warning.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_placement_that_cannot_be_saved_only_warns() {
        let dirs = TestDirs::new();
        package(&dirs, "alpha", &["a"]);
        run_apply_all(&dirs).await;
        let mut state = state_in(&dirs);
        let key = target(&dirs, "a");
        let entry = state.get(&key).unwrap().clone();
        state.record_deployment(&key, "alpha/a", entry.checksum(), Some("alpha"), None);
        std::fs::write(
            dirs.state_dir.join("deploy-state.yml"),
            selfie::yaml::serialize(&state).unwrap(),
        )
        .unwrap();
        // The save fails after the run's own write check has passed, as on a
        // full disk: permissions that refuse it are refused before the run.
        let events = apply_refusing_state_writes(&dirs).await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(success))
                    if success.outcome() == selfie::package::event::Outcome::Clean
            ),
            "{events:#?}"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                PackageEvent::ComposedWarning {
                    warning: selfie::package::event::ComposedWarning::DeployState(warning),
                    ..
                } if warning.to_string().contains("Could not tidy")
            )),
            "{events:#?}"
        );
        assert_eq!(state_in(&dirs).get(&key).unwrap().base(), None);
    }

    // Move spec `name` and its source directory from `from` to `to`, content
    // unchanged, so every target it deploys stays in sync.
    fn move_spec(name: &str, from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        let spec = format!("{name}.yml");
        std::fs::rename(from.join(&spec), to.join(&spec)).unwrap();
        std::fs::rename(from.join(name), to.join(name)).unwrap();
    }

    fn base_of(dirs: &TestDirs, key: &str) -> Option<selfie::package::event::BaseKind> {
        state_in(dirs).get(key).unwrap().base()
    }

    // The base each orphan event names, in event order.
    fn orphan_bases(
        events: &[PackageEvent],
    ) -> Vec<Option<(selfie::package::event::BaseKind, PathBuf)>> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::DotfileOrphaned { source, .. } => Some(
                    source
                        .base()
                        .map(|base| (base.kind, base.directory.clone())),
                ),
                _ => None,
            })
            .collect()
    }

    // The regression test for a record that keeps the directory it was first
    // deployed from. A spec moved between the two directories with its content
    // unchanged is only ever found in sync, so the in-sync pass is what has to
    // move the record with it, and an orphan it becomes is shown where it was
    // last read. `beta` stays in the package directory so the orphan check has
    // something to judge against, and so that, walked after `alpha` on the move
    // back, an in-sync record with nothing to change follows a placed one.
    #[tokio::test]
    async fn a_record_follows_its_spec_between_the_two_directories() {
        use selfie::package::event::BaseKind;

        let dirs = TestDirs::new();
        package(&dirs, "alpha", &["a"]);
        package(&dirs, "beta", &["b"]);
        run_apply_all(&dirs).await;
        let key = target(&dirs, "a");
        assert_eq!(base_of(&dirs, &key), Some(BaseKind::PackageDirectory));
        let checksum = state_in(&dirs).get(&key).unwrap().checksum().to_string();

        move_spec("alpha", &dirs.package_dir, &dirs.dotfiles_dir);
        run_dry_run(&dirs).await;
        assert_eq!(
            base_of(&dirs, &key),
            Some(BaseKind::PackageDirectory),
            "a dry run changes no record"
        );
        let events = run_apply_all(&dirs).await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                PackageEvent::DotfileSkipped { target, .. } if *target == key
            )),
            "the moved entry is found in sync: {events:#?}"
        );
        let state = state_in(&dirs);
        let a = state.get(&key).unwrap();
        assert_eq!(a.base(), Some(BaseKind::DotfilesDirectory));
        assert_eq!(a.source(), "alpha/a");
        assert_eq!(a.package(), Some("alpha"));
        assert_eq!(a.checksum(), checksum, "placing keeps the checksum");

        move_spec("alpha", &dirs.dotfiles_dir, &dirs.package_dir);
        run_apply_all(&dirs).await;
        assert_eq!(base_of(&dirs, &key), Some(BaseKind::PackageDirectory));

        move_spec("alpha", &dirs.package_dir, &dirs.dotfiles_dir);
        run_apply_all(&dirs).await;
        std::fs::remove_file(dirs.dotfiles_dir.join("alpha.yml")).unwrap();
        let events = run_apply_all(&dirs).await;
        assert_eq!(
            orphan_bases(&events),
            vec![Some((
                BaseKind::DotfilesDirectory,
                dirs.dotfiles_dir.clone()
            ))],
            "{events:#?}"
        );
    }

    // An apply that finds its one target in sync with a record already in place
    // attempts no state write: every write is refused, and an attempted one
    // would warn.
    async fn assert_an_apply_writes_no_state(dirs: &TestDirs) {
        let events = apply_refusing_state_writes(dirs).await;
        assert_eq!(entries_skipped_count(&events), 1, "{events:#?}");
        assert!(
            !events.iter().any(|e| matches!(
                e,
                PackageEvent::ComposedWarning {
                    warning: selfie::package::event::ComposedWarning::DeployState(_),
                    ..
                }
            )),
            "{events:#?}"
        );
    }

    // A spec renamed and moved with its content unchanged is found in sync, and
    // its record ends naming the new package, source and directory.
    #[tokio::test]
    async fn a_renamed_and_moved_spec_leaves_its_record_current() {
        use selfie::package::event::BaseKind;

        let dirs = TestDirs::new();
        package(&dirs, "alpha", &["a"]);
        package(&dirs, "beta", &["b"]);
        run_apply_all(&dirs).await;
        let key = target(&dirs, "a");
        std::fs::remove_file(dirs.package_dir.join("alpha.yml")).unwrap();
        let gamma = dirs.dotfiles_dir.join("gamma");
        std::fs::create_dir_all(&gamma).unwrap();
        std::fs::rename(dirs.package_dir.join("alpha/a"), gamma.join("a")).unwrap();
        create_package_with_dotfiles(&dirs.dotfiles_dir, "gamma", &[("gamma/a", &key)]);

        let events = run_apply_all(&dirs).await;

        assert!(
            events.iter().any(|e| matches!(
                e,
                PackageEvent::DotfileSkipped { target, .. } if *target == key
            )),
            "the renamed entry is found in sync: {events:#?}"
        );
        let state = state_in(&dirs);
        let a = state.get(&key).unwrap();
        assert_eq!(a.package(), Some("gamma"));
        assert_eq!(a.source(), "gamma/a");
        assert_eq!(a.base(), Some(BaseKind::DotfilesDirectory));
    }

    // A spec renamed and moved while another spec cannot be loaded is found in
    // sync, and its record still ends naming the new package. The unloadable
    // spec stops the orphan check, whose tidy would otherwise name it, so the
    // in-sync pass has to move the package with the source and directory.
    #[tokio::test]
    async fn a_renamed_spec_names_its_package_when_the_orphan_check_cannot_run() {
        use selfie::package::event::BaseKind;

        let dirs = TestDirs::new();
        package(&dirs, "alpha", &["a"]);
        run_apply_all(&dirs).await;
        let key = target(&dirs, "a");
        std::fs::remove_file(dirs.package_dir.join("alpha.yml")).unwrap();
        let gamma = dirs.dotfiles_dir.join("gamma");
        std::fs::create_dir_all(&gamma).unwrap();
        std::fs::rename(dirs.package_dir.join("alpha/a"), gamma.join("a")).unwrap();
        create_package_with_dotfiles(&dirs.dotfiles_dir, "gamma", &[("gamma/a", &key)]);
        std::fs::write(dirs.package_dir.join("broken.yml"), "name: [unclosed\n").unwrap();
        seed(&dirs, &target(&dirs, "unjudged"), "broken/unjudged", None);

        let events = run_apply_all(&dirs).await;

        assert_eq!(skipped_checks(&events), 1, "the check stopped: {events:#?}");
        let state = state_in(&dirs);
        let a = state.get(&key).unwrap();
        assert_eq!(a.package(), Some("gamma"), "{events:#?}");
        assert_eq!(a.source(), "gamma/a");
        assert_eq!(a.base(), Some(BaseKind::DotfilesDirectory));
    }

    // A spec beside one that cannot be loaded, which may name the same target,
    // still deploys. Its record follows it to its new directory once, and the
    // next apply finds it in place and writes nothing.
    #[tokio::test]
    async fn a_record_beside_an_unloadable_spec_is_placed_once() {
        use selfie::package::event::BaseKind;

        let dirs = TestDirs::new();
        package(&dirs, "alpha", &["a"]);
        run_apply_all(&dirs).await;
        let key = target(&dirs, "a");
        move_spec("alpha", &dirs.package_dir, &dirs.dotfiles_dir);
        std::fs::write(dirs.package_dir.join("broken.yml"), "name: [unclosed\n").unwrap();

        run_apply_all(&dirs).await;
        assert_eq!(base_of(&dirs, &key), Some(BaseKind::DotfilesDirectory));

        let events = apply_refusing_state_writes(&dirs).await;
        assert!(
            !events.iter().any(|e| matches!(
                e,
                PackageEvent::ComposedWarning {
                    warning: selfie::package::event::ComposedWarning::DeployState(_),
                    ..
                }
            )),
            "{events:#?}"
        );
        assert_eq!(base_of(&dirs, &key), Some(BaseKind::DotfilesDirectory));
    }

    // A record already in place compares equal on the next in-sync pass, so a
    // run that changes nothing writes nothing.
    #[tokio::test]
    async fn an_in_sync_record_already_in_place_is_not_saved_again() {
        let dirs = TestDirs::new();
        package(&dirs, "alpha", &["a"]);
        run_apply_all(&dirs).await;

        assert_an_apply_writes_no_state(&dirs).await;
    }

    // A record track wrote is spelled as apply spells it, so the first apply
    // after a track finds it in place and writes nothing.
    #[tokio::test]
    async fn a_tracked_record_is_not_saved_again_by_an_apply() {
        let dirs = TestDirs::new();
        let rc = dirs.target_dir.join("starship.toml");
        std::fs::write(&rc, "format").unwrap();
        track_events(
            &dirs.service_with_dotfiles(),
            "starship",
            rc.to_str().unwrap(),
        )
        .await;
        assert!(recorded(&dirs, &rc.display().to_string()));

        assert_an_apply_writes_no_state(&dirs).await;
    }

    // Two specs deploying one target are both refused before anything is read,
    // so the record they share is never placed by either and cannot flip between
    // their directories. Both sources hold what the target holds, so without the
    // refusal each would be found in sync, and the dotfiles-directory spec,
    // walked last, would place the record there.
    #[tokio::test]
    async fn colliding_entries_leave_their_shared_record_as_it_was() {
        use selfie::package::event::BaseKind;

        let dirs = TestDirs::new();
        package(&dirs, "app", &["rc"]);
        run_apply_all(&dirs).await;
        let key = target(&dirs, "rc");
        assert_eq!(base_of(&dirs, &key), Some(BaseKind::PackageDirectory));
        let other = dirs.dotfiles_dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("rc"), "app rc").unwrap();
        create_package_with_dotfiles(&dirs.dotfiles_dir, "other", &[("other/rc", &key)]);

        let events = run_apply_all(&dirs).await;

        // The record is asserted before the count, so that a run without the
        // refusal fails on what it did to the record.
        let state = state_in(&dirs);
        let rc = state.get(&key).unwrap();
        assert_eq!(rc.base(), Some(BaseKind::PackageDirectory), "{events:#?}");
        assert_eq!(rc.source(), "app/rc");
        assert_eq!(refused_count(&events), 2, "{events:#?}");
    }

    // An apply of everything whose every write to the state file fails.
    async fn apply_refusing_state_writes(dirs: &TestDirs) -> Vec<PackageEvent> {
        let fs = StateWritesFailAfter {
            inner: RealFileSystem,
            state_file: dirs.state_dir.join("deploy-state.yml"),
            allowed: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        collect_events(
            dirs.service_with_fs(fs, FakeCommandRunner::new())
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await
    }

    // A named apply attributes only its own package's records.
    #[tokio::test]
    async fn a_named_apply_attributes_only_its_own_records() {
        let dirs = TestDirs::new();
        package(&dirs, "alpha", &["a"]);
        package(&dirs, "beta", &["b"]);
        run_apply_all(&dirs).await;
        let mut state = state_in(&dirs);
        for key in [target(&dirs, "a"), target(&dirs, "b")] {
            let entry = state.get(&key).unwrap().clone();
            state.record_deployment(&key, entry.source(), entry.checksum(), None, None);
        }
        std::fs::write(
            dirs.state_dir.join("deploy-state.yml"),
            selfie::yaml::serialize(&state).unwrap(),
        )
        .unwrap();

        run_apply(&dirs, "alpha").await;
        let state = state_in(&dirs);
        assert_eq!(
            state.get(&target(&dirs, "a")).unwrap().package(),
            Some("alpha")
        );
        assert_eq!(state.get(&target(&dirs, "b")).unwrap().package(), None);
    }

    // A run that stops part way neither reports nor drops anything.
    #[tokio::test]
    async fn a_canceled_run_reports_and_drops_nothing() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        seed(&dirs, &target(&dirs, "present"), "app/present", Some("app"));
        seed(&dirs, &target(&dirs, "gone"), "app/gone", Some("app"));
        leave_file(&dirs, "present");
        let source = dirs.package_dir.join("app/new");

        let token = CancellationToken::new();
        let service = dirs.service_canceling_on_read(&source, token.clone());
        let events = collect_events(service.check_drift().await).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, PackageEvent::Canceled { .. })),
            "{events:?}"
        );

        let token = CancellationToken::new();
        let service = dirs.service_canceling_on_read(&source, token.clone());
        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert!(recorded(&dirs, &target(&dirs, "gone")));
    }

    #[tokio::test]
    async fn a_run_stopped_by_stop_on_error_drops_nothing() {
        let dirs = TestDirs::new().stopping_on_error(true);
        package(&dirs, "app", &["missing"]);
        std::fs::remove_file(dirs.package_dir.join("app/missing")).unwrap();
        seed(&dirs, &target(&dirs, "gone"), "app/gone", Some("app"));

        let events = run_apply_all(&dirs).await;
        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Failure(_))
            ),
            "{events:?}"
        );
        assert!(recorded(&dirs, &target(&dirs, "gone")));
    }

    // A failed tidy loses only the tidy: one warning, and the run's result as it
    // would otherwise be.
    #[tokio::test]
    async fn a_failed_tidy_warns_once_and_leaves_the_result_alone() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        std::fs::write(dirs.target_dir.join("new"), "app new").unwrap();
        seed(&dirs, &target(&dirs, "new"), "app/new", Some("app"));
        seed(&dirs, &target(&dirs, "gone"), "app/gone", Some("app"));

        let events = apply_refusing_state_writes(&dirs).await;
        let tidy = warning_messages(&events)
            .into_iter()
            .filter(|message| message.contains("Could not tidy the deploy state"))
            .count();
        assert_eq!(tidy, 1, "{events:?}");
        assert_eq!(refused_count(&events), 0, "{events:?}");
        assert!(recorded(&dirs, &target(&dirs, "gone")));
    }

    // The same file under another spelling is still deployed, so it is not
    // reported. A symlinked directory is one such spelling on every platform.
    #[tokio::test]
    async fn a_target_reached_through_a_symlinked_directory_is_not_an_orphan() {
        let dirs = TestDirs::new();
        let real = dirs.target_dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, dirs.target_dir.join("alias")).unwrap();
        std::fs::create_dir_all(dirs.package_dir.join("app")).unwrap();
        std::fs::write(dirs.package_dir.join("app/rc"), "rc").unwrap();
        let rc = real.join("rc").display().to_string();
        create_package_with_dotfiles(&dirs.package_dir, "app", &[("app/rc", &rc)]);
        std::fs::write(real.join("rc"), "rc").unwrap();
        let aliased = dirs.target_dir.join("alias/rc").display().to_string();
        seed(&dirs, &aliased, "app/rc", Some("app"));
        // A control: a real orphan in the same run is still reported.
        seed(&dirs, &target(&dirs, "old"), "app/old", Some("app"));
        leave_file(&dirs, "old");

        let events = run_apply_all(&dirs).await;
        assert_eq!(
            orphans(&events),
            vec![("app/old".to_string(), target(&dirs, "old"))]
        );
        assert!(recorded(&dirs, &aliased), "the record is kept");

        let events = run_drift(&dirs).await;
        assert_eq!(orphans(&events).len(), 1, "{events:?}");
    }

    // A case-only rename on a case-insensitive volume, the default on macOS.
    // Skipped where the temporary directory is case-sensitive, since there the
    // two spellings are two files.
    #[tokio::test]
    async fn a_case_only_rename_on_a_case_insensitive_volume_is_not_an_orphan() {
        let dirs = TestDirs::new();
        std::fs::write(dirs.target_dir.join("Probe"), "").unwrap();
        if !dirs.target_dir.join("probe").exists() {
            eprintln!("skipped: {} is case-sensitive", dirs.target_dir.display());
            return;
        }
        std::fs::create_dir_all(dirs.package_dir.join("app")).unwrap();
        std::fs::write(dirs.package_dir.join("app/rc"), "rc").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "app",
            &[("app/rc", &target(&dirs, "rc"))],
        );
        std::fs::write(dirs.target_dir.join("Rc"), "rc").unwrap();
        seed(&dirs, &target(&dirs, "Rc"), "app/rc", Some("app"));

        let events = run_apply_all(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert!(recorded(&dirs, &target(&dirs, "Rc")), "the record is kept");
    }

    // A package directory with nothing in it for this environment looks the same
    // as a mistyped one, so nothing is judged, and no record is dropped.
    #[tokio::test]
    async fn no_package_deploying_anything_stops_the_check() {
        let dirs = TestDirs::new();
        write_package_yaml(
            &dirs.package_dir,
            "tool",
            "name: tool\nenvironments:\n  test:\n    install: \"true\"\n",
        );
        seed(&dirs, &target(&dirs, "present"), "app/present", Some("app"));
        seed(&dirs, &target(&dirs, "gone"), "app/gone", Some("app"));
        leave_file(&dirs, "present");

        let events = run_apply_all(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert_eq!(skipped_checks(&events), 1, "{events:?}");
        assert!(
            warning_messages(&events)
                .iter()
                .any(|message| message.contains("package_directory")),
            "{events:?}"
        );
        assert!(recorded(&dirs, &target(&dirs, "gone")));
    }

    // A dotfiles/ spec left unused because several packages/ specs claim its name
    // still names its targets; nothing collected stands in for it.
    #[tokio::test]
    async fn a_dotfiles_spec_set_aside_by_an_ambiguous_name_stops_the_check() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        for file in ["bat.yml", "bat.yaml"] {
            std::fs::write(
                dirs.package_dir.join(file),
                "name: bat\nenvironments:\n  test:\n    install: \"true\"\n",
            )
            .unwrap();
        }
        std::fs::create_dir_all(dirs.dotfiles_dir.join("bat")).unwrap();
        std::fs::write(dirs.dotfiles_dir.join("bat/config"), "c").unwrap();
        let config = target(&dirs, "config");
        std::fs::write(
            dirs.dotfiles_dir.join("bat.yml"),
            format!("name: bat\ndotfiles:\n  - source: bat/config\n    target: \"{config}\"\n"),
        )
        .unwrap();
        seed(&dirs, &config, "bat/config", Some("bat"));
        leave_file(&dirs, "config");

        let events = run_drift(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert!(
            warning_messages(&events)
                .iter()
                .any(|message| message.contains("for orphans") && message.contains("'bat'")),
            "{events:?}"
        );
    }

    // A record naming a package that no longer deploys its target is corrected to
    // the one package that does, by a named apply of that package too.
    #[tokio::test]
    async fn a_record_naming_a_stale_package_is_attributed_to_the_producer() {
        let dirs = TestDirs::new();
        package(&dirs, "alpha", &["a"]);
        std::fs::write(dirs.target_dir.join("a"), "alpha a").unwrap();
        let a = target(&dirs, "a");
        seed(&dirs, &a, "alpha/a", Some("renamed"));

        run_apply(&dirs, "alpha").await;
        assert_eq!(state_in(&dirs).get(&a).unwrap().package(), Some("alpha"));
    }

    // A cancel that lands while orphans are being reported stops the run before
    // it drops anything.
    #[tokio::test]
    async fn a_cancel_during_the_orphan_check_drops_nothing() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        seed(&dirs, &target(&dirs, "gone"), "app/gone", Some("app"));
        seed(&dirs, &target(&dirs, "present"), "app/present", Some("app"));
        leave_file(&dirs, "present");

        let token = CancellationToken::new();
        let service =
            dirs.service_canceling_on_read(&dirs.target_dir.join("present"), token.clone());
        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        assert_canceled_without_counts(&events, "Apply");
        assert!(recorded(&dirs, &target(&dirs, "gone")));

        // Drift writes nothing, but a cancel during its check still makes the
        // answer partial, so it must not report a completed check.
        let token = CancellationToken::new();
        let service =
            dirs.service_canceling_on_read(&dirs.target_dir.join("present"), token.clone());
        let events = collect_events(service.check_drift().await).await;
        assert_canceled_without_counts(&events, "Drift");
    }

    // A relative key names no one file, so it is never judged or dropped.
    #[tokio::test]
    async fn a_relative_key_is_never_judged() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        seed(&dirs, "relative/rc", "app/rc", Some("app"));

        let events = run_apply_all(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert!(recorded(&dirs, "relative/rc"));
    }

    // A dotfiles/ spec shadowed by a single packages/ spec of the same name is
    // unused, and nothing collected stands in for its entries.
    #[tokio::test]
    async fn a_dotfiles_spec_shadowed_by_a_package_stops_the_check() {
        let dirs = TestDirs::new();
        package(&dirs, "app", &["new"]);
        write_package_yaml(
            &dirs.package_dir,
            "git",
            "name: git\nenvironments:\n  test:\n    install: \"true\"\n",
        );
        std::fs::create_dir_all(dirs.dotfiles_dir.join("git")).unwrap();
        std::fs::write(dirs.dotfiles_dir.join("git/gitconfig"), "g").unwrap();
        let gitconfig = target(&dirs, "gitconfig");
        std::fs::write(
            dirs.dotfiles_dir.join("git.yml"),
            format!(
                "name: git\ndotfiles:\n  - source: git/gitconfig\n    target: \"{gitconfig}\"\n"
            ),
        )
        .unwrap();
        seed(&dirs, &gitconfig, "git/gitconfig", Some("git"));
        leave_file(&dirs, "gitconfig");
        seed(&dirs, &target(&dirs, "gone"), "git/gone", Some("git"));

        let events = run_apply_all(&dirs).await;
        assert!(orphans(&events).is_empty(), "{events:?}");
        assert!(
            warning_messages(&events)
                .iter()
                .any(|message| message.contains("for orphans") && message.contains("'git'")),
            "{events:?}"
        );
        assert!(recorded(&dirs, &target(&dirs, "gone")));
    }
}

// How apply's events name a dotfile's source: with the base directory it was
// read from, so no consumer has to guess which directory a relative path means.
mod event_sources {
    use super::*;
    use selfie::package::event::{BaseKind, DotfileSource};

    fn skipped_sources(events: &[PackageEvent]) -> Vec<DotfileSource> {
        events
            .iter()
            .filter_map(|e| match e {
                PackageEvent::DotfileSkipped { source, .. } => Some(source.clone()),
                _ => None,
            })
            .collect()
    }

    async fn dry_run(dirs: &TestDirs) -> Vec<PackageEvent> {
        let service = dirs.service_with_runner(FakeCommandRunner::new());
        collect_events(
            service
                .apply_all(ApplyOptions {
                    dry_run: true,
                    ..Default::default()
                })
                .await,
        )
        .await
    }

    #[tokio::test]
    async fn a_package_file_and_a_standalone_file_name_their_own_base() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("bat")).unwrap();
        std::fs::write(dirs.package_dir.join("bat/config"), "cfg\n").unwrap();
        std::fs::write(
            dirs.package_dir.join("bat.yml"),
            format!(
                "name: bat\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                 - source: bat/config\n    target: \"{}\"\n",
                dirs.target_dir.join("bat").display()
            ),
        )
        .unwrap();
        std::fs::create_dir_all(&dirs.dotfiles_dir).unwrap();
        std::fs::write(dirs.dotfiles_dir.join("zshrc"), "z\n").unwrap();
        std::fs::write(
            dirs.dotfiles_dir.join("zsh.yml"),
            format!(
                "name: zsh\ndotfiles:\n  - source: zshrc\n    target: \"{}\"\n",
                dirs.target_dir.join("zshrc").display()
            ),
        )
        .unwrap();

        let sources = skipped_sources(&dry_run(&dirs).await);

        let bases: Vec<(Option<BaseKind>, String)> = sources
            .iter()
            .map(|source| match source {
                DotfileSource::File(file) => (
                    file.base.as_ref().map(|base| base.kind),
                    file.path.display().to_string(),
                ),
                other => panic!("expected a file, got {other:?}"),
            })
            .collect();
        assert_eq!(
            bases,
            vec![
                (Some(BaseKind::PackageDirectory), "bat/config".to_string()),
                (Some(BaseKind::DotfilesDirectory), "zshrc".to_string()),
            ]
        );
    }

    // A template is reported as a template, carrying its var names beside the
    // path, not inside it.
    #[tokio::test]
    async fn a_template_names_its_vars_apart_from_its_path() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("git")).unwrap();
        std::fs::write(dirs.package_dir.join("git/config.tmpl"), "x\n").unwrap();
        std::fs::write(
            dirs.package_dir.join("git.yml"),
            format!(
                "name: git\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                 - source: git/config.tmpl\n    target: \"{}\"\n    vars:\n      email: \"echo e\"\n",
                dirs.target_dir.join("gitconfig").display()
            ),
        )
        .unwrap();

        let sources = skipped_sources(&dry_run(&dirs).await);

        assert_eq!(sources.len(), 1, "{sources:?}");
        let DotfileSource::Template { file, vars } = &sources[0] else {
            panic!("expected a template, got {:?}", sources[0]);
        };
        assert_eq!(
            file.base.as_ref().map(|b| b.kind),
            Some(BaseKind::PackageDirectory)
        );
        assert_eq!(file.path, std::path::PathBuf::from("git/config.tmpl"));
        assert_eq!(vars, &vec!["email".to_string()]);
    }

    // One directory configured as both is read once, as the package directory,
    // and its sources say so.
    #[tokio::test]
    async fn one_directory_for_both_reports_the_package_directory() {
        let mut dirs = TestDirs::new();
        dirs.dotfiles_dir = dirs.package_dir.clone();
        std::fs::create_dir_all(dirs.package_dir.join("bat")).unwrap();
        std::fs::write(dirs.package_dir.join("bat/config"), "cfg\n").unwrap();
        std::fs::write(
            dirs.package_dir.join("bat.yml"),
            format!(
                "name: bat\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                 - source: bat/config\n    target: \"{}\"\n",
                dirs.target_dir.join("bat").display()
            ),
        )
        .unwrap();

        let sources = skipped_sources(&dry_run(&dirs).await);

        let kinds: Vec<Option<BaseKind>> = sources
            .iter()
            .map(|source| match source {
                DotfileSource::File(file) => file.base.as_ref().map(|b| b.kind),
                _ => None,
            })
            .collect();
        assert_eq!(kinds, vec![Some(BaseKind::PackageDirectory)]);
    }

    // A command's source is the command, with no base.
    #[tokio::test]
    async fn a_provider_names_its_command() {
        let dirs = TestDirs::new();
        secret_bearing::provider_package(
            &dirs.package_dir,
            dirs.target_dir.join("creds").to_str().unwrap(),
            "op read x",
        );

        let sources = skipped_sources(&dry_run(&dirs).await);

        assert_eq!(
            sources,
            vec![DotfileSource::Command("op read x".to_string())]
        );
    }
}

// Packages refused whole for one reason arrive as one event naming every one,
// before any package is acted on.
mod refusals_grouped_by_reason {
    use super::*;
    use selfie::package::event::RefusalKind;

    // Three packages carry `version:`, one between them in sort order carries
    // `audt:`, and one deploys.
    fn fixture(dirs: &TestDirs) -> PathBuf {
        for (file, key) in [
            ("a.yml", "version"),
            ("b.yml", "audt"),
            ("c.yml", "version"),
            ("d.yml", "version"),
        ] {
            let name = file.trim_end_matches(".yml");
            std::fs::write(
                dirs.package_dir.join(file),
                format!(
                    "name: {name}\n{key}: 1\nenvironments:\n  test:\n    install: \"echo i\"\n"
                ),
            )
            .unwrap();
        }
        std::fs::write(dirs.package_dir.join("e.toml"), "E").unwrap();
        let target = dirs.target_dir.join("e.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "e",
            &[("e.toml", target.to_str().unwrap())],
        );
        target
    }

    // Returns each event's kind, reason and package names, in the order they
    // came.
    fn refused(events: &[PackageEvent]) -> Vec<(RefusalKind, String, Vec<String>)> {
        events
            .iter()
            .filter_map(|e| match e {
                PackageEvent::PackagesRefused {
                    kind,
                    reason,
                    packages,
                    ..
                } => Some((
                    *kind,
                    reason.to_string(),
                    packages.iter().map(|p| p.name.clone()).collect(),
                )),
                _ => None,
            })
            .collect()
    }

    fn assert_grouped(events: &[PackageEvent]) {
        let refused = refused(events);
        assert_eq!(refused.len(), 2, "{refused:#?}");
        assert_eq!(refused[0].0, RefusalKind::UnknownTopLevelKeys);
        assert!(refused[0].1.contains("version"), "{refused:#?}");
        assert_eq!(refused[0].2, ["a", "c", "d"]);
        assert!(refused[1].1.contains("audt"), "{refused:#?}");
        assert_eq!(refused[1].2, ["b"]);
        assert!(
            warning_messages(events)
                .iter()
                .filter(|w| w.contains("version"))
                .count()
                == 3,
            "each package is still reported: {events:#?}"
        );
    }

    #[tokio::test]
    async fn apply_reports_each_reason_once() {
        let dirs = TestDirs::new();
        let target = fixture(&dirs);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_grouped(&events);
        assert!(target.exists(), "the readable package still deploys");
        // Every refusal is reported before anything is deployed.
        let last_refusal = events
            .iter()
            .rposition(|e| matches!(e, PackageEvent::PackagesRefused { .. }))
            .unwrap();
        let first_deploy = events
            .iter()
            .position(|e| matches!(e, PackageEvent::DotfileDeploying { .. }))
            .unwrap();
        assert!(last_refusal < first_deploy, "{events:#?}");
        match get_operation_result(&events) {
            Some(OperationResult::Success(OperationSuccess::DotfilesApplied {
                refused_count,
                deployed_count,
                ..
            })) => {
                assert_eq!(*refused_count, 4);
                assert_eq!(*deployed_count, 1);
            }
            other => panic!("expected an apply result, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn drift_reports_each_reason_once() {
        let dirs = TestDirs::new();
        fixture(&dirs);

        let events = collect_events(dirs.service().check_drift().await).await;

        assert_grouped(&events);
        assert_eq!(drift_summary(&events).2, 4, "{events:#?}");
    }
}

// apply and track ask whether the state directory takes a new file before they
// write anything, so a deploy they could not record never happens.
#[cfg(unix)]
mod a_state_directory_that_refuses_new_files {
    use super::*;

    // Write one package that deploys to a target where nothing is yet, and return
    // that target.
    fn one_new_target(dirs: &TestDirs) -> PathBuf {
        let source_dir = dirs.package_dir.join("app");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("rc"), "rc = 1").unwrap();
        let target = dirs.target_dir.join("rc");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "app",
            &[("app/rc", target.to_str().unwrap())],
        );
        target
    }

    // Whether the run reported deploying anything.
    fn deployed_any(events: &[PackageEvent]) -> bool {
        events
            .iter()
            .any(|e| matches!(e, PackageEvent::DotfileDeployed { .. }))
    }

    async fn apply(dirs: &TestDirs, options: ApplyOptions) -> Vec<PackageEvent> {
        collect_events(dirs.service().apply_all(options).await).await
    }

    // The state directory is not there yet, and its parent will not take it.
    #[tokio::test]
    async fn apply_refuses_before_writing_when_the_state_directory_cannot_be_created() {
        let dirs = TestDirs::new();
        let target = one_new_target(&dirs);
        std::fs::remove_dir(&dirs.state_dir).unwrap();
        let parent = dirs.state_dir.parent().unwrap().to_path_buf();
        let Some(_restore) = made_unwritable(&parent) else {
            eprintln!("SKIP: mode bits ignored");
            return;
        };

        let events = apply(&dirs, ApplyOptions::default()).await;

        let failure = failure_message(&events);
        assert!(
            failure.contains("deploy state cannot be written"),
            "{failure}"
        );
        assert!(failure.contains("Permission denied"), "{failure}");
        assert!(
            failure.contains("Stopped with nothing written"),
            "{failure}"
        );
        assert!(!target.exists(), "the target was written: {failure}");
        assert!(!deployed_any(&events), "{events:?}");
        assert!(!dirs.state_dir.exists(), "the state directory was made");
    }

    // The state directory exists and holds a state, but will not take a new file.
    #[tokio::test]
    async fn apply_refuses_before_writing_when_the_state_directory_is_read_only() {
        let dirs = TestDirs::new();
        let target = one_new_target(&dirs);
        apply(&dirs, ApplyOptions::default()).await;
        let state_file = dirs.state_dir.join("deploy-state.yml");
        let before = std::fs::read(&state_file).expect("the first run recorded the target");
        std::fs::remove_file(&target).unwrap();
        let Some(_restore) = made_unwritable(&dirs.state_dir) else {
            eprintln!("SKIP: mode bits ignored");
            return;
        };

        let events = apply(&dirs, ApplyOptions::default()).await;

        let failure = failure_message(&events);
        assert!(
            failure.contains("deploy state cannot be written"),
            "{failure}"
        );
        assert!(!target.exists(), "the target was written: {failure}");
        assert!(!deployed_any(&events), "{events:?}");
        assert_eq!(std::fs::read(&state_file).unwrap(), before);
    }

    // The control: the first run, where nothing is there yet and the parent takes
    // it, deploys and records.
    #[tokio::test]
    async fn the_first_run_creates_the_state_directory_and_records() {
        let dirs = TestDirs::new();
        let target = one_new_target(&dirs);
        std::fs::remove_dir(&dirs.state_dir).unwrap();

        let events = apply(&dirs, ApplyOptions::default()).await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "{events:?}"
        );
        assert!(target.exists());
        assert!(dirs.state_dir.join("deploy-state.yml").exists());
    }

    // A dry run writes nothing, so it previews, and says a real run would stop.
    #[tokio::test]
    async fn a_dry_run_warns_that_a_real_run_would_stop() {
        let dirs = TestDirs::new();
        let target = one_new_target(&dirs);
        let Some(_restore) = made_unwritable(&dirs.state_dir) else {
            eprintln!("SKIP: mode bits ignored");
            return;
        };
        let options = ApplyOptions {
            dry_run: true,
            ..ApplyOptions::default()
        };

        let events = apply(&dirs, options).await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "{events:?}"
        );
        assert!(
            warning_messages(&events)
                .iter()
                .any(|w| w.contains("deploy state cannot be written")
                    && w.contains("A real run stops before its first write")),
            "{events:?}"
        );
        assert!(!target.exists());
    }

    // A run with nothing to record never writes the state back, so a state
    // directory it cannot write does not fail it.
    #[tokio::test]
    async fn a_run_with_nothing_to_record_does_not_need_the_state_written() {
        let dirs = TestDirs::new();
        let target = one_new_target(&dirs);
        apply(&dirs, ApplyOptions::default()).await;
        let Some(_restore) = made_unwritable(&dirs.state_dir) else {
            eprintln!("SKIP: mode bits ignored");
            return;
        };

        let events = apply(&dirs, ApplyOptions::default()).await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "{events:?}"
        );
        assert!(target.exists());
    }

    // A write-back that fails for a reason permissions do not show, as over an
    // immutable state file, still stops the run before the first deploy.
    #[tokio::test]
    async fn a_write_back_that_fails_stops_the_run_before_it_deploys() {
        let dirs = TestDirs::new();
        let target = one_new_target(&dirs);
        let fs = StateWritesFailAfter {
            inner: RealFileSystem,
            state_file: dirs.state_dir.join("deploy-state.yml"),
            allowed: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        let events = collect_events(
            dirs.service_with_fs(fs, FakeCommandRunner::new())
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        let failure = failure_message(&events);
        assert!(
            failure.contains("Stopped with nothing written"),
            "{failure}"
        );
        assert!(!target.exists(), "the target was written: {failure}");
        assert!(!deployed_any(&events), "{events:?}");
    }

    // A secret-bearing entry records nothing, but its write is a write, so the
    // state is written back before it: over a state that cannot be written, no
    // credential reaches the disk.
    #[tokio::test]
    async fn a_secret_is_not_written_when_the_state_cannot_be() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        secret_bearing::provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let Some(_restore) = made_unwritable(&dirs.state_dir) else {
            eprintln!("SKIP: mode bits ignored");
            return;
        };
        let runner = FakeCommandRunner::new().succeeding("op read x", b"s3cret");

        let events = collect_events(
            dirs.service_with_runner(runner)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        let failure = failure_message(&events);
        assert!(
            failure.contains("Stopped with nothing written"),
            "{failure}"
        );
        assert!(!target.exists(), "the secret was written: {failure}");
    }

    // Tightening the mode of a secret already in sync rewrites the file, which is a
    // write, so over a state that cannot be written the file is left exactly as it
    // was: same mode, same inode.
    #[tokio::test]
    async fn an_in_sync_secret_is_not_tightened_when_the_state_cannot_be_written() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        secret_bearing::provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        std::fs::write(&target, "s3cret").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let inode = std::fs::metadata(&target).unwrap().ino();
        let Some(_restore) = made_unwritable(&dirs.state_dir) else {
            eprintln!("SKIP: mode bits ignored");
            return;
        };
        let runner = FakeCommandRunner::new().succeeding("op read x", b"s3cret");

        let events = collect_events(
            dirs.service_with_runner(runner)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        let failure = failure_message(&events);
        assert!(
            failure.contains("Stopped with nothing written"),
            "{failure}"
        );
        let metadata = std::fs::metadata(&target).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o644, "{failure}");
        assert_eq!(metadata.ino(), inode, "the file was replaced: {failure}");
    }

    // A link at a secret target is replaced whatever is behind it, and that
    // replacement is a write, so over a state that cannot be written the link is
    // left as it is.
    #[tokio::test]
    async fn a_linked_secret_target_is_not_replaced_when_the_state_cannot_be_written() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        let elsewhere = dirs.target_dir.join("elsewhere");
        std::fs::write(&elsewhere, "not the secret").unwrap();
        std::os::unix::fs::symlink(&elsewhere, &target).unwrap();
        secret_bearing::provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let Some(_restore) = made_unwritable(&dirs.state_dir) else {
            eprintln!("SKIP: mode bits ignored");
            return;
        };
        let runner = FakeCommandRunner::new().succeeding("op read x", b"s3cret");

        let events = collect_events(
            dirs.service_with_runner(runner)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        let failure = failure_message(&events);
        assert!(
            failure.contains("Stopped with nothing written"),
            "{failure}"
        );
        assert!(
            std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link was replaced: {failure}"
        );
        assert_eq!(
            std::fs::read_to_string(&elsewhere).unwrap(),
            "not the secret"
        );
    }

    // The question about a conflict is asked only once the state has been written
    // back, so no answer is asked for a write that cannot happen.
    #[tokio::test]
    async fn a_conflict_is_not_asked_about_when_the_state_cannot_be_written() {
        let dirs = TestDirs::new();
        let target = one_new_target(&dirs);
        std::fs::write(&target, "the user's own").unwrap();
        let Some(_restore) = made_unwritable(&dirs.state_dir) else {
            eprintln!("SKIP: mode bits ignored");
            return;
        };
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let events = apply(&dirs, counting_resolver(&asked)).await;

        assert!(
            failure_message(&events).contains("Stopped with nothing written"),
            "{events:?}"
        );
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "the user's own");
    }

    // A track refused for its own reasons writes nothing, so a mistyped state
    // directory is not created by it.
    #[tokio::test]
    async fn a_refused_track_does_not_create_the_state_directory() {
        let dirs = TestDirs::new();
        std::fs::remove_dir(&dirs.state_dir).unwrap();
        let target = dirs.target_dir.join("starship.toml");
        std::fs::write(&target, "format = \"$all\"").unwrap();
        // The copy's path is taken, so track refuses before it writes.
        std::fs::create_dir_all(dirs.dotfiles_dir.join("starship")).unwrap();
        std::fs::write(dirs.dotfiles_dir.join("starship/starship.toml"), "x").unwrap();

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "starship",
            target.to_str().unwrap(),
        )
        .await;

        assert!(
            failure_message(&events).contains("already exists"),
            "{events:?}"
        );
        assert!(
            !dirs.state_dir.exists(),
            "the refused track created the state directory"
        );
    }

    // track writes a copy and a spec before it records, so it asks first too.
    #[tokio::test]
    async fn track_refuses_before_writing_the_copy_or_the_spec() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("starship.toml");
        std::fs::write(&target, "format = \"$all\"").unwrap();
        let Some(_restore) = made_unwritable(&dirs.state_dir) else {
            eprintln!("SKIP: mode bits ignored");
            return;
        };

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "starship",
            target.to_str().unwrap(),
        )
        .await;

        let failure = failure_message(&events);
        assert!(
            failure.contains("deploy state cannot be written"),
            "{failure}"
        );
        assert!(!dirs.dotfiles_dir.join("starship").exists(), "{failure}");
        assert!(
            !dirs.dotfiles_dir.join("starship.yml").exists(),
            "{failure}"
        );
    }
}

// Drift reports how each target moved as the type itself.
mod drift_reports_its_type {
    use super::*;
    use selfie::package::event::DriftType;

    fn drift_of(events: &[PackageEvent]) -> Vec<DriftType> {
        events
            .iter()
            .filter_map(|e| match e {
                PackageEvent::DotfileDriftDetected { drift_type, .. } => Some(drift_type.clone()),
                _ => None,
            })
            .collect()
    }

    // One deployed target, then the source, the target, or both edited. Each
    // edit gives its own type, so a check sending one type for every drift
    // fails at least two of them.
    #[tokio::test]
    async fn each_kind_of_edit_is_its_own_type() {
        for (edit_source, edit_target, expected) in [
            (true, false, DriftType::RepoChanged),
            (false, true, DriftType::TargetChanged),
            (true, true, DriftType::BothChanged),
        ] {
            let dirs = TestDirs::new();
            std::fs::write(dirs.package_dir.join("bat.conf"), "one").unwrap();
            let target = dirs.target_dir.join("bat.conf");
            create_package_with_dotfiles(
                &dirs.package_dir,
                "bat",
                &[("bat.conf", target.to_str().unwrap())],
            );
            collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
            assert!(target.exists(), "control: the target deployed");
            if edit_source {
                std::fs::write(dirs.package_dir.join("bat.conf"), "two").unwrap();
            }
            if edit_target {
                std::fs::write(&target, "three").unwrap();
            }

            let events = collect_events(dirs.service().check_drift().await).await;

            assert_eq!(
                drift_of(&events),
                std::slice::from_ref(&expected),
                "{expected:?}: {events:#?}"
            );
        }
    }
}

// A conflict says whether a resolver was shown it and declined, for a
// repository file and a secret-bearing entry alike, so a consumer whose prompt
// already showed it need not show it again.
mod a_conflict_says_whether_it_was_declined {
    use super::*;

    struct Declining;

    impl selfie::dotfile_service::port::ConflictResolver for Declining {
        fn resolve(
            &self,
            _target: &str,
            _detail: selfie::dotfile_service::port::ConflictDetail<'_>,
        ) -> selfie::dotfile_service::port::ConflictResolution {
            selfie::dotfile_service::port::ConflictResolution::Skip
        }
    }

    fn declining() -> ApplyOptions {
        ApplyOptions {
            conflict_resolver: Some(std::sync::Arc::new(Declining)),
            ..Default::default()
        }
    }

    // One repository file and one command entry, each with a target holding
    // something else, so both conflict.
    fn conflicting(dirs: &TestDirs) {
        std::fs::write(dirs.package_dir.join("repo.conf"), "from repo").unwrap();
        let repo_target = dirs.target_dir.join("repo.conf");
        let secret_target = dirs.target_dir.join("secret.conf");
        std::fs::write(&repo_target, "edited").unwrap();
        std::fs::write(&secret_target, "edited").unwrap();
        std::fs::write(
            dirs.package_dir.join("both.yml"),
            format!(
                "name: both\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                 - source: repo.conf\n    target: \"{}\"\n  \
                 - command: \"op read x\"\n    target: \"{}\"\n",
                repo_target.display(),
                secret_target.display()
            ),
        )
        .unwrap();
    }

    fn declined_flags(events: &[PackageEvent]) -> Vec<bool> {
        events
            .iter()
            .filter_map(|e| match e {
                PackageEvent::DotfileConflict { declined, .. } => Some(*declined),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_declined_conflict_says_so() {
        let dirs = TestDirs::new();
        conflicting(&dirs);
        let service =
            dirs.service_with_runner(FakeCommandRunner::new().succeeding("op read x", b"from op"));

        let events = collect_events(service.apply_all(declining()).await).await;

        assert_eq!(declined_flags(&events), [true, true], "{events:#?}");
    }

    struct Panicking;

    impl selfie::dotfile_service::port::ConflictResolver for Panicking {
        fn resolve(
            &self,
            _target: &str,
            _detail: selfie::dotfile_service::port::ConflictDetail<'_>,
        ) -> selfie::dotfile_service::port::ConflictResolution {
            panic!("the resolver failed before showing anything");
        }
    }

    // A resolver that gave no answer may never have shown the conflict, so the
    // conflict is not marked declined, and a consumer still shows it.
    #[tokio::test]
    async fn a_conflict_a_resolver_did_not_answer_is_not_declined() {
        let dirs = TestDirs::new();
        conflicting(&dirs);
        let service =
            dirs.service_with_runner(FakeCommandRunner::new().succeeding("op read x", b"from op"));
        let options = ApplyOptions {
            conflict_resolver: Some(std::sync::Arc::new(Panicking)),
            ..Default::default()
        };

        let events = collect_events(service.apply_all(options).await).await;

        assert_eq!(declined_flags(&events), [false, false], "{events:#?}");
    }

    #[tokio::test]
    async fn a_conflict_no_resolver_saw_says_so() {
        let dirs = TestDirs::new();
        conflicting(&dirs);
        let service =
            dirs.service_with_runner(FakeCommandRunner::new().succeeding("op read x", b"from op"));

        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;

        assert_eq!(declined_flags(&events), [false, false], "{events:#?}");
    }
}

// One state on disk is one condition, wherever selfie meets it: as a source, a
// template or a target, and whichever check finds it.
mod entry_conditions {
    use super::*;

    fn write_package(dirs: &TestDirs, yaml: &str) {
        std::fs::write(dirs.package_dir.join("myapp.yml"), yaml).unwrap();
    }

    fn make_fifo(path: &std::path::Path) {
        nix::unistd::mkfifo(path, nix::sys::stat::Mode::S_IRWXU).unwrap();
    }

    // A fifo is `irregular` as a source and as a template: the role changes only the
    // location. Each fixture is a fifo, so a template's could not be called
    // unreadable and a source's irregular, or the reverse, and still pass.
    #[tokio::test]
    async fn a_fifo_is_irregular_as_a_source_and_as_a_template() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        make_fifo(&dirs.package_dir.join("myapp/source.toml"));
        make_fifo(&dirs.package_dir.join("myapp/creds.tpl"));
        let file_target = dirs.target_dir.join("file.toml");
        let template_target = dirs.target_dir.join("creds");
        write_package(
            &dirs,
            &format!(
                "name: myapp\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                 - source: \"myapp/source.toml\"\n    target: \"{}\"\n  \
                 - source: \"myapp/creds.tpl\"\n    target: \"{}\"\n    vars:\n      \
                 v: \"op read x\"\n",
                file_target.display(),
                template_target.display()
            ),
        );
        let service = dirs.service_with_runner(FakeCommandRunner::new());

        let events = within_deadline(std::time::Duration::from_secs(20), move || async move {
            collect_events(service.apply_all(ApplyOptions::default()).await).await
        })
        .expect("no fifo may be opened");

        assert_eq!(
            refusals(&events),
            vec![
                (Condition::Irregular, Location::Source),
                (Condition::Irregular, Location::Template),
            ]
        );
    }

    // An escaping source and an escaping template differ only in where.
    #[tokio::test]
    async fn an_escaping_source_and_template_differ_only_in_location() {
        let dirs = TestDirs::new();
        let file_target = dirs.target_dir.join("file.toml");
        let template_target = dirs.target_dir.join("creds");
        write_package(
            &dirs,
            &format!(
                "name: myapp\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                 - source: \"../outside.toml\"\n    target: \"{}\"\n  \
                 - source: \"../outside.tpl\"\n    target: \"{}\"\n    vars:\n      \
                 v: \"op read x\"\n",
                file_target.display(),
                template_target.display()
            ),
        );

        for events in [
            collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await,
            collect_events(dirs.service().check_drift().await).await,
        ] {
            assert_eq!(
                refusals(&events),
                vec![
                    (Condition::Escapes, Location::Source),
                    (Condition::Escapes, Location::Template),
                ]
            );
        }
    }

    // A directory given as a source is the condition a directory at the target is,
    // found at the source. The guard skips directories, so it is the read that
    // meets it, and the read's error alone would say only that it failed.
    #[tokio::test]
    async fn a_directory_given_as_a_source_is_a_directory() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp/config.toml")).unwrap();
        let target = dirs.target_dir.join("config.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let applied = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let drifted = collect_events(dirs.service().check_drift().await).await;

        for events in [&applied, &drifted] {
            assert_eq!(
                refusals(events),
                vec![(Condition::Directory, Location::Source)],
                "{:?}",
                warning_messages(events)
            );
        }
        assert!(!target.exists());
    }

    // A secret-bearing entry replaces a link at its target, but not one to a fifo,
    // which the writer refuses: that is the fifo's condition, not the link's.
    #[tokio::test]
    async fn a_secret_target_linked_to_a_fifo_is_irregular() {
        let dirs = TestDirs::new();
        let fifo = dirs.target_dir.join("pipe");
        make_fifo(&fifo);
        let target = dirs.target_dir.join("creds");
        std::os::unix::fs::symlink(&fifo, &target).unwrap();
        write_package(
            &dirs,
            &format!(
                "name: myapp\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n  \
                 - command: \"op read x\"\n    target: \"{}\"\n",
                target.display()
            ),
        );
        let runner = FakeCommandRunner::new().succeeding("op read x", b"TOKEN");
        let service = dirs.service_with_runner(runner.clone());

        let events = within_deadline(std::time::Duration::from_secs(20), move || async move {
            collect_events(service.apply_all(ApplyOptions::default()).await).await
        })
        .expect("the fifo must not be opened");

        assert_eq!(
            refusals(&events),
            vec![(Condition::Irregular, Location::Target)]
        );
        assert_eq!(runner.call_count(), 0, "refused before any command");
        assert!(target.is_symlink(), "the link is left in place");
    }

    // A symlink whose destination is gone, above a repository-file target, is in the
    // way as a file there is: nothing can be written below it. Apply refuses the
    // entry before any write and drift refuses it rather than calling it untracked,
    // as both do for a secret entry, and both name the link.
    #[tokio::test]
    async fn a_target_below_a_dangling_link_is_refused_before_any_write() {
        let dirs = TestDirs::new();
        let link = dirs.target_dir.join("d");
        std::os::unix::fs::symlink(dirs.target_dir.join("nowhere"), &link).unwrap();
        let target = link.join("config.toml");
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let apply = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        let drift = collect_events(dirs.service().check_drift().await).await;

        let below = vec![(Condition::NotADirectory, Location::AboveTarget)];
        assert_eq!(refusals(&apply), below, "{:?}", warning_messages(&apply));
        assert!(
            !apply
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDeploying { .. })),
            "refused before any write: {apply:?}"
        );
        assert!(
            warning_messages(&apply)
                .iter()
                .any(|w| w.contains(&*link.to_string_lossy())),
            "the refusal names the link: {:?}",
            warning_messages(&apply)
        );
        assert_eq!(refusals(&drift), below, "{:?}", warning_messages(&drift));
        assert_eq!(
            drift_summary(&drift),
            (0, 0, 1),
            "(drifted, total, refused)"
        );
        assert!(!dirs.target_dir.join("nowhere").exists());
    }

    // A directory that takes the target's place after the checks is refused by the
    // writer as a directory, the condition the checks would have named. The read is
    // staged to find nothing, so only the writer's own error can name it.
    #[tokio::test]
    async fn the_writer_names_a_directory_at_the_target() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("inner"), "kept").unwrap();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let fs = RecordsTargetReads::new().staged_read(&target, selfie::fs::TargetRead::Absent);
        let events = collect_events(
            dirs.service_with_fs(fs, FakeCommandRunner::new())
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        // Control: the entry reached the writer, so the refusal is the writer's.
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDeploying { .. })),
            "the writer was not reached: {events:?}"
        );
        assert_eq!(
            refusals(&events),
            vec![(Condition::Directory, Location::Target)],
            "{:?}",
            warning_messages(&events)
        );
        assert_eq!(
            std::fs::read_to_string(target.join("inner")).unwrap(),
            "kept"
        );
    }

    // A parent that stops being a directory after the checks is refused by the
    // writer as the same condition the checks would have named. The read is staged
    // to find nothing, so only the writer's own error can name it.
    #[tokio::test]
    async fn the_writer_names_a_parent_that_is_not_a_directory() {
        let dirs = TestDirs::new();
        let file = dirs.target_dir.join("a-file");
        std::fs::write(&file, "PLAIN").unwrap();
        let target = file.join("config.toml");
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );

        let fs = RecordsTargetReads::new().staged_read(&target, selfie::fs::TargetRead::Absent);
        let events = collect_events(
            dirs.service_with_fs(fs, FakeCommandRunner::new())
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        // Control: the entry reached the writer, so the refusal is the writer's.
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PackageEvent::DotfileDeploying { .. })),
            "the writer was not reached: {events:?}"
        );
        assert_eq!(
            refusals(&events),
            vec![(Condition::NotADirectory, Location::AboveTarget)],
            "{:?}",
            warning_messages(&events)
        );
        assert!(
            warning_messages(&events)
                .iter()
                .all(|w| !w.contains("Failed to write")),
            "{events:?}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "PLAIN");
    }
}

// An entry selfie tried to deploy, where an operation it ran failed, is reported
// as failed and names the operation, never as a refusal of what is at the target.
mod entry_failures {
    use super::secret_bearing::provider_package;
    use super::*;

    // A new file in a directory selfie cannot write to: the write fails, and what
    // is at the target afterwards is nothing, which is no condition to refuse.
    #[tokio::test]
    async fn a_new_file_in_an_unwritable_directory_is_a_failed_write() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("myapp")).unwrap();
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), "REPO").unwrap();
        let locked = dirs.target_dir.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let target = locked.join("config.toml");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );
        let Some(_restore) = made_unwritable(&locked) else {
            eprintln!("SKIP a_new_file_in_an_unwritable_directory_is_a_failed_write: root");
            return;
        };

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(failures(&events), vec![EntryOperation::Write]);
        assert!(refusals(&events).is_empty(), "{:?}", refusals(&events));
        assert_eq!((refused_count(&events), failed_count(&events)), (0, 1));
        assert!(!target.exists());
    }

    // The secret writer replaces a link, so a write over a link to a directory that
    // fails on its parent's permissions failed: the directory is the link's
    // destination, which the write never touched, and refusing it as a directory
    // would send the user to remove the wrong thing.
    #[tokio::test]
    async fn a_write_over_a_link_to_a_directory_is_a_failed_write() {
        let dirs = TestDirs::new();
        let destination = dirs.target_dir.join("a-directory");
        std::fs::create_dir(&destination).unwrap();
        let locked = dirs.target_dir.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let target = locked.join("creds");
        std::os::unix::fs::symlink(&destination, &target).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let runner = FakeCommandRunner::new().succeeding("op read x", b"TOKEN");
        let Some(_restore) = made_unwritable(&locked) else {
            eprintln!("SKIP a_write_over_a_link_to_a_directory_is_a_failed_write: root");
            return;
        };

        let events = collect_events(
            dirs.service_with_runner(runner)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(failures(&events), vec![EntryOperation::Write], "{events:?}");
        assert!(refusals(&events).is_empty(), "{:?}", refusals(&events));
        assert!(target.is_symlink(), "the link is left in place");
        assert!(destination.is_dir(), "the destination is left alone");
    }

    // A secret target that already holds the right content but is readable by
    // others is rewritten owner-only. When that rewrite fails, the failure is the
    // permission fix, not a write of new content: the content was already right.
    #[tokio::test]
    async fn a_failed_permission_fix_is_named_as_one() {
        use std::os::unix::fs::PermissionsExt as _;

        let dirs = TestDirs::new();
        let locked = dirs.target_dir.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let target = locked.join("creds");
        std::fs::write(&target, "TOKEN").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let runner = FakeCommandRunner::new().succeeding("op read x", b"TOKEN");
        let Some(_restore) = made_unwritable(&locked) else {
            eprintln!("SKIP a_failed_permission_fix_is_named_as_one: root");
            return;
        };

        let events = collect_events(
            dirs.service_with_runner(runner)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        assert_eq!(failures(&events), vec![EntryOperation::PermissionFix]);
        let messages = warning_messages(&events);
        assert!(
            messages
                .iter()
                .any(|m| m.contains("Failed to tighten permissions")),
            "{messages:?}"
        );
        assert!(
            messages.iter().all(|m| !m.contains("Failed to write")),
            "the content was already right, so no write of it failed: {messages:?}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "TOKEN");
    }
}

// Something that appears at a target apply last read as absent, between that read
// and the rename, is never replaced: the write leaves it in place, and this run
// reports what is there without writing over it. The race is made deterministic
// by planting the thing immediately before the write reaches the real writer.
mod an_appearing_target_is_kept {
    use super::secret_bearing::{SECRET, assert_no_event_mentions, provider_package};
    use super::symlinked_targets::deploy_counts;
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::Ordering::SeqCst;
    use test_common::{PLANTED, Plant, PlantsBeforeWrite, Rewrite};

    fn package_targeting(dirs: &TestDirs, content: &str, target: &Path) {
        let source = dirs.package_dir.join("myapp/config.toml");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(source, content).unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "myapp",
            &[("myapp/config.toml", target.to_str().unwrap())],
        );
    }

    async fn apply(
        dirs: &TestDirs,
        fs: &PlantsBeforeWrite,
        options: ApplyOptions,
    ) -> Vec<PackageEvent> {
        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let events = collect_events(
            dirs.service_with_fs(fs.clone(), runner)
                .apply_all(options)
                .await,
        )
        .await;
        assert!(
            fs.planted(),
            "control: the write was reached and the plant made"
        );
        events
    }

    fn conflicts(events: &[PackageEvent]) -> Vec<&ConflictReport> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::DotfileConflict { detail, .. } => Some(detail),
                _ => None,
            })
            .collect()
    }

    fn appeared_warnings(events: &[PackageEvent], target: &Path) -> usize {
        left_in_place_warnings(
            events,
            &format!("Something appeared at '{}'", target.display()),
        )
    }

    // How many warnings start with `opening` and say what they name was left in place.
    // Counts only the event worded from parts, so a warning sent as a String
    // instead is not counted.
    fn left_in_place_warnings(events: &[PackageEvent], opening: &str) -> usize {
        test_common::events::count_events_of_type(events, |event| {
            matches!(event, PackageEvent::ComposedWarning { warning, .. }
                if warning.to_string().starts_with(opening)
                    && warning.to_string().contains("left in place"))
        })
    }

    fn recorded(dirs: &TestDirs, target: &Path) -> bool {
        std::fs::read_to_string(dirs.state_dir.join("deploy-state.yml"))
            .is_ok_and(|state| state.contains(target.to_str().unwrap()))
    }

    // A file that differs from the source: kept, reported as a conflict with its
    // diff and the warning, and neither recorded nor copied aside.
    #[tokio::test]
    async fn a_file_appearing_at_a_repository_target_is_kept_and_reported_as_a_conflict() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_targeting(&dirs, "FROM REPO\n", &target);
        let fs = PlantsBeforeWrite::new(&target, Plant::File("WRITTEN BY AN APP\n", 0o644));

        let events = apply(&dirs, &fs, ApplyOptions::default()).await;

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "WRITTEN BY AN APP\n"
        );
        assert_eq!(deploy_counts(&events), (0, 0, 1, 0), "{events:?}");
        let reports = conflicts(&events);
        assert_eq!(reports.len(), 1, "{events:?}");
        assert!(
            matches!(reports[0], ConflictReport::Diff(diff) if diff.as_str().contains("-WRITTEN BY AN APP")),
            "{reports:?}"
        );
        assert_eq!(appeared_warnings(&events, &target), 1, "{events:?}");
        assert!(
            !recorded(&dirs, &target),
            "an unwritten target was recorded"
        );
        assert!(
            !dirs.state_dir.join("backups").exists(),
            "nothing was overwritten to copy"
        );
    }

    // One only its owner can reach is reported as such, by the mode the second
    // read found: the first read found nothing, so there was no mode to keep.
    #[tokio::test]
    async fn an_owner_only_file_appearing_at_a_repository_target_is_reported_as_owner_only() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_targeting(&dirs, "FROM REPO\n", &target);
        let fs = PlantsBeforeWrite::new(&target, Plant::File("one\ntwo\n", 0o600));

        let events = apply(&dirs, &fs, ApplyOptions::default()).await;

        let reports = conflicts(&events);
        assert!(
            matches!(
                reports[..],
                [ConflictReport::OwnerOnly {
                    resolved_lines: 1,
                    current_lines: 2,
                    ..
                }]
            ),
            "{reports:?}"
        );
    }

    // `--yes` accepts a conflict the first read found. This one nobody has seen.
    #[tokio::test]
    async fn yes_does_not_overwrite_a_file_that_appeared() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_targeting(&dirs, "FROM REPO\n", &target);
        let fs = PlantsBeforeWrite::new(&target, Plant::File("WRITTEN BY AN APP\n", 0o644));
        let options = ApplyOptions {
            auto_accept: true,
            ..Default::default()
        };

        let events = apply(&dirs, &fs, options).await;

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "WRITTEN BY AN APP\n"
        );
        assert_eq!(deploy_counts(&events), (0, 0, 1, 0), "{events:?}");
    }

    #[tokio::test]
    async fn a_file_appearing_with_the_source_content_is_recorded_in_sync() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_targeting(&dirs, "FROM REPO\n", &target);
        let fs = PlantsBeforeWrite::new(&target, Plant::File("FROM REPO\n", 0o644));

        let events = apply(&dirs, &fs, ApplyOptions::default()).await;

        assert_eq!(deploy_counts(&events), (0, 1, 0, 0), "{events:?}");
        assert!(
            events.iter().any(|event| matches!(
                event,
                PackageEvent::DotfileSkipped {
                    reason: SkipReason::InSync,
                    ..
                }
            )),
            "{events:?}"
        );
        assert!(
            recorded(&dirs, &target),
            "the in-sync target was not recorded"
        );
        assert_eq!(
            appeared_warnings(&events, &target),
            0,
            "nothing is left to resolve"
        );
    }

    // A resolver standing in for a user who changes the target while the prompt
    // waits for them, then accepts. Counts each change that completed, so a change
    // that panicked, which the run sees as no answer, leaves the count short.
    struct ChangesThenAccepts {
        asked: Arc<std::sync::atomic::AtomicUsize>,
        change: Box<dyn Fn() + Send + Sync>,
    }

    impl ChangesThenAccepts {
        // Options whose resolver makes `change` and accepts, and the count of its
        // prompts.
        fn options(
            change: impl Fn() + Send + Sync + 'static,
        ) -> (ApplyOptions, Arc<std::sync::atomic::AtomicUsize>) {
            let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let resolver = ChangesThenAccepts {
                asked: Arc::clone(&asked),
                change: Box::new(change),
            };
            let options = ApplyOptions {
                conflict_resolver: Some(Arc::new(resolver)),
                ..Default::default()
            };
            (options, asked)
        }
    }

    impl selfie::dotfile_service::port::ConflictResolver for ChangesThenAccepts {
        fn resolve(
            &self,
            _target: &str,
            _detail: selfie::dotfile_service::port::ConflictDetail<'_>,
        ) -> selfie::dotfile_service::port::ConflictResolution {
            (self.change)();
            self.asked.fetch_add(1, SeqCst);
            selfie::dotfile_service::port::ConflictResolution::Accept
        }
    }

    // Options whose resolver removes `target` and accepts, and the count of its
    // prompts.
    fn removing(target: &Path) -> (ApplyOptions, Arc<std::sync::atomic::AtomicUsize>) {
        let path = target.to_path_buf();
        ChangesThenAccepts::options(move || std::fs::remove_file(&path).unwrap())
    }

    // An accepted conflict re-reads the target after the prompt. When the prompt
    // removed it, the write creates and so keeps what appears next.
    #[tokio::test]
    async fn a_file_appearing_after_a_prompt_that_removed_the_target_is_kept() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        std::fs::write(&target, "THE USER'S\n").unwrap();
        package_targeting(&dirs, "FROM REPO\n", &target);
        let fs = PlantsBeforeWrite::new(&target, Plant::File("WRITTEN BY AN APP\n", 0o644));

        let (options, asked) = removing(&target);

        let events = apply(&dirs, &fs, options).await;

        assert_eq!(asked.load(SeqCst), 1, "control: the conflict was put once");

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "WRITTEN BY AN APP\n"
        );
        assert_eq!(deploy_counts(&events), (0, 0, 1, 0), "{events:?}");
    }

    #[tokio::test]
    async fn a_directory_appearing_at_a_repository_target_is_refused() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_targeting(&dirs, "FROM REPO\n", &target);
        let fs = PlantsBeforeWrite::new(&target, Plant::Directory);

        let events = apply(&dirs, &fs, ApplyOptions::default()).await;

        assert!(target.is_dir());
        assert_eq!(
            refusals(&events),
            vec![(Condition::Directory, Location::Target)]
        );
        assert!(failures(&events).is_empty(), "{events:?}");
    }

    #[tokio::test]
    async fn a_file_that_appears_and_is_gone_again_fails_a_repository_entry() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_targeting(&dirs, "FROM REPO\n", &target);
        let fs =
            PlantsBeforeWrite::new(&target, Plant::File("WRITTEN BY AN APP\n", 0o644)).vanishing();

        let events = apply(&dirs, &fs, ApplyOptions::default()).await;

        assert_eq!(failures(&events), vec![EntryOperation::Write], "{events:?}");
        let failure = warning_messages(&events).join("\n");
        assert!(failure.contains("is gone again"), "{failure}");
        assert!(!failure.contains("Deployed"), "{failure}");
        assert!(!target.exists(), "something was written");
        assert!(!recorded(&dirs, &target));
    }

    // A secret entry's conflict shows no content, and neither the provider's value
    // nor what appeared reaches an event.
    #[tokio::test]
    async fn a_file_appearing_at_a_secret_target_is_kept_and_reported_as_a_conflict() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let fs = PlantsBeforeWrite::new(&target, Plant::File(PLANTED, 0o600));

        let events = apply(&dirs, &fs, ApplyOptions::default()).await;

        assert_eq!(std::fs::read_to_string(&target).unwrap(), PLANTED);
        assert_eq!(deploy_counts(&events), (0, 0, 1, 0), "{events:?}");
        // Control: the provider ran and its one line is what would have been written.
        assert!(
            matches!(
                conflicts(&events)[..],
                [ConflictReport::Hidden {
                    resolved_lines: 1,
                    current_lines: 1
                }]
            ),
            "{events:?}"
        );
        assert_eq!(appeared_warnings(&events, &target), 1, "{events:?}");
        assert_no_event_mentions(&events, SECRET);
        assert_no_event_mentions(&events, PLANTED);
    }

    // The only way past a secret conflict is a resolver's answer, and this
    // conflict is never put to one.
    #[tokio::test]
    async fn an_accepting_resolver_does_not_overwrite_a_file_that_appeared_at_a_secret_target() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let fs = PlantsBeforeWrite::new(&target, Plant::File(PLANTED, 0o600));
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let events = apply(&dirs, &fs, counting_resolver(&asked)).await;

        assert_eq!(std::fs::read_to_string(&target).unwrap(), PLANTED);
        assert_eq!(asked.load(SeqCst), 0, "the resolver was asked");
        assert_eq!(deploy_counts(&events), (0, 0, 1, 0), "{events:?}");
    }

    // Runs apply over `fs`, checking the rewrite it plants was reached. A secret
    // entry's provider command, `op read x`, answers with `SECRET`.
    async fn apply_rewritten(
        dirs: &TestDirs,
        fs: &PlantsBeforeWrite,
        options: ApplyOptions,
    ) -> Vec<PackageEvent> {
        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let events = collect_events(
            dirs.service_with_fs(fs.clone(), runner)
                .apply_all(options)
                .await,
        )
        .await;
        assert!(
            fs.rewritten(),
            "control: the write was reached and the rewrite made"
        );
        events
    }

    fn rewrite_warnings(events: &[PackageEvent], target: &Path) -> usize {
        left_in_place_warnings(
            events,
            &format!("'{}' changed while selfie was writing it", target.display()),
        )
    }

    // How an overwrite of a repository-file target comes to be decided: a changed
    // source over a target nobody touched, or a conflict accepted by `--yes` or at
    // the prompt.
    #[derive(Clone, Copy, Debug)]
    enum Overwrite {
        Refresh,
        Yes,
        Prompt,
    }

    impl Overwrite {
        const ALL: [Self; 3] = [Self::Refresh, Self::Yes, Self::Prompt];

        fn options(self) -> ApplyOptions {
            match self {
                Self::Refresh => ApplyOptions::default(),
                Self::Yes => ApplyOptions {
                    auto_accept: true,
                    ..Default::default()
                },
                Self::Prompt => counting_resolver(&Arc::default()),
            }
        }
    }

    const OLD: &str = "WAS THERE\n";
    const REPO: &str = "FROM REPO\n";

    // A target holding `OLD` whose source holds `REPO`, so that an apply overwrites
    // it for `overwrite`'s reason.
    async fn overwritten_target(overwrite: Overwrite) -> (TestDirs, PathBuf) {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_targeting(&dirs, OLD, &target);
        if matches!(overwrite, Overwrite::Refresh) {
            collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
            assert!(recorded(&dirs, &target), "control: the target is tracked");
        } else {
            std::fs::write(&target, OLD).unwrap();
        }
        std::fs::write(dirs.package_dir.join("myapp/config.toml"), REPO).unwrap();
        (dirs, target)
    }

    // The copy holds what the target held at the last read, so an edit saved after
    // it is in no copy. The write leaves it, whether the file was replaced or
    // written in place, and the next apply asks about it and copies it.
    #[tokio::test]
    async fn an_edit_saved_during_an_overwrite_is_kept_and_reported_as_a_conflict() {
        for overwrite in Overwrite::ALL {
            for (rewrite, edited) in [
                (Rewrite::File("EDITED\n"), "EDITED\n"),
                (Rewrite::Appended("EDITED\n"), "WAS THERE\nEDITED\n"),
            ] {
                let at = format!("{overwrite:?} {rewrite:?}");
                let (dirs, target) = overwritten_target(overwrite).await;
                let state = dirs.state_dir.join("deploy-state.yml");
                let before = std::fs::read_to_string(&state).ok();
                let fs = PlantsBeforeWrite::rewritten_before_write(&target, rewrite);

                let events = apply_rewritten(&dirs, &fs, overwrite.options()).await;

                assert_eq!(std::fs::read_to_string(&target).unwrap(), edited, "{at}");
                assert_eq!(deploy_counts(&events), (0, 0, 1, 0), "{at}: {events:?}");
                assert_eq!(rewrite_warnings(&events, &target), 1, "{at}: {events:?}");
                let reports = conflicts(&events);
                assert!(
                    matches!(&reports[..], [ConflictReport::Diff(diff)] if diff.as_str().contains("-EDITED")),
                    "{at}: {reports:?}"
                );
                if before.is_some() {
                    assert_eq!(std::fs::read_to_string(&state).ok(), before, "{at}");
                } else {
                    assert!(
                        !recorded(&dirs, &target),
                        "{at}: a kept target was recorded"
                    );
                }
                // The copy made ahead of the write stays, as after a failed one.
                let held = |dirs: &TestDirs| -> Vec<String> {
                    let copies = super::backups_before_overwrite::copies(&dirs.state_dir);
                    copies.into_iter().map(|(_, content)| content).collect()
                };
                assert_eq!(held(&dirs), [OLD], "{at}");

                // Accepted, the edit is copied aside. That copy replaces the first one
                // only where the target was tracked; content selfie had no record of
                // is kept for good, and here that is both.
                let events =
                    collect_events(dirs.service().apply_all(Overwrite::Yes.options()).await).await;
                assert_eq!(deploy_counts(&events), (1, 0, 0, 0), "{at}: {events:?}");
                assert_eq!(std::fs::read_to_string(&target).unwrap(), REPO, "{at}");
                if before.is_some() {
                    assert_eq!(held(&dirs), [edited], "{at}");
                } else {
                    let mut held = held(&dirs);
                    held.sort();
                    let mut both = [OLD, edited];
                    both.sort_unstable();
                    assert_eq!(held, both, "{at}");
                }
            }
        }
    }

    // An edit that arrives at the source's own content needs no write.
    #[tokio::test]
    async fn an_edit_to_the_sources_content_during_an_overwrite_is_in_sync() {
        for overwrite in Overwrite::ALL {
            let (dirs, target) = overwritten_target(overwrite).await;
            let fs = PlantsBeforeWrite::rewritten_before_write(&target, Rewrite::File(REPO));

            let events = apply_rewritten(&dirs, &fs, overwrite.options()).await;

            assert_eq!(deploy_counts(&events), (0, 1, 0, 0), "{overwrite:?}");
            assert_eq!(rewrite_warnings(&events, &target), 0, "{overwrite:?}");
            assert!(recorded(&dirs, &target), "{overwrite:?}");
        }
    }

    // A target removed during the write is not brought back: the entry fails and
    // says so, and the next apply creates it.
    #[tokio::test]
    async fn a_target_removed_during_an_overwrite_fails_the_entry() {
        for overwrite in Overwrite::ALL {
            let (dirs, target) = overwritten_target(overwrite).await;
            let fs = PlantsBeforeWrite::rewritten_before_write(&target, Rewrite::Removed);

            let events = apply_rewritten(&dirs, &fs, overwrite.options()).await;

            assert!(!target.exists(), "{overwrite:?}");
            assert_eq!(failures(&events), [EntryOperation::Write], "{overwrite:?}");
            assert!(
                warning_messages(&events)
                    .iter()
                    .any(|message| message.contains("it was removed while selfie was writing it")),
                "{overwrite:?}: {events:?}"
            );
        }
    }

    // A link, a directory or a fifo that takes the target's place during the write
    // is refused, as one found before it is, and left as it is.
    #[tokio::test]
    async fn what_is_no_file_by_the_time_an_overwrite_lands_is_refused_and_kept() {
        for overwrite in Overwrite::ALL {
            for rewrite in [Rewrite::Link, Rewrite::Directory, Rewrite::Fifo] {
                let at = format!("{overwrite:?} {rewrite:?}");
                let (dirs, target) = overwritten_target(overwrite).await;
                let fs = PlantsBeforeWrite::rewritten_before_write(&target, rewrite);

                let events = apply_rewritten(&dirs, &fs, overwrite.options()).await;

                assert_eq!(deploy_counts(&events), (0, 0, 0, 1), "{at}: {events:?}");
                let kind = std::fs::symlink_metadata(&target).unwrap().file_type();
                assert!(!kind.is_file(), "{at}: it was replaced");
                if kind.is_symlink() {
                    assert_eq!(std::fs::read_to_string(&target).unwrap(), OLD, "{at}");
                }
            }
        }
    }

    // The accepted answer was about the bytes the prompt showed. Bytes written
    // after the last read and before the write are nobody's answer, and a secret
    // target keeps no copy of them.
    #[tokio::test]
    async fn a_secret_target_rewritten_after_an_accepted_conflict_is_kept() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "SHOWN AT THE PROMPT\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let fs = PlantsBeforeWrite::rewritten_before_write(&target, Rewrite::File(PLANTED));
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let events = apply_rewritten(&dirs, &fs, counting_resolver(&asked)).await;

        assert_eq!(std::fs::read_to_string(&target).unwrap(), PLANTED);
        assert_eq!(asked.load(SeqCst), 1, "control: the conflict was accepted");
        assert_eq!(deploy_counts(&events), (0, 0, 1, 0), "{events:?}");
        assert_eq!(rewrite_warnings(&events, &target), 1, "{events:?}");
        assert_no_event_mentions(&events, SECRET);
        assert_no_event_mentions(&events, PLANTED);
    }

    // Tightening rewrites a file found in sync. Bytes that replaced it since are
    // another writer's, compared as any target's are, and not rewritten.
    #[tokio::test]
    async fn a_secret_target_rewritten_before_its_permissions_are_tightened_is_kept() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, SECRET).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let fs = PlantsBeforeWrite::rewritten_before_write(&target, Rewrite::File(PLANTED));

        let events = apply_rewritten(&dirs, &fs, ApplyOptions::default()).await;

        assert_eq!(std::fs::read_to_string(&target).unwrap(), PLANTED);
        assert!(
            !events.iter().any(|e| matches!(
                e,
                PackageEvent::DotfileSkipped { reason, .. } if *reason == SkipReason::PermissionsTightened
            )),
            "{events:?}"
        );
        assert_eq!(deploy_counts(&events), (0, 0, 1, 0), "{events:?}");
        assert_eq!(rewrite_warnings(&events, &target), 1, "{events:?}");
        assert_no_event_mentions(&events, SECRET);
        assert_no_event_mentions(&events, PLANTED);
    }

    // A link at a secret target is replaced whenever it is found, so one that
    // appears is too, with the same warning.
    #[tokio::test]
    async fn a_link_appearing_at_a_secret_target_is_replaced() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let fs = PlantsBeforeWrite::new(&target, Plant::DanglingLink);

        let events = apply(&dirs, &fs, ApplyOptions::default()).await;

        let metadata = std::fs::symlink_metadata(&target).unwrap();
        assert!(metadata.is_file(), "the link was not replaced");
        assert_eq!(metadata.permissions().mode() & 0o077, 0);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
        assert_eq!(deploy_counts(&events), (1, 0, 0, 0), "{events:?}");
        assert!(
            warning_messages(&events)
                .iter()
                .any(|warning| warning.contains("symlink")),
            "{events:?}"
        );
        assert!(
            !target.with_extension("nowhere").exists(),
            "wrote through the link"
        );
        assert_no_event_mentions(&events, SECRET);
    }

    // The same content at a laxer mode is left as it is, warned about, for the next
    // run's in-sync path to tighten: tightening is a replacing write, and whatever
    // wrote this file may write it again before that write lands.
    #[tokio::test]
    async fn a_file_appearing_with_the_secret_content_at_a_lax_mode_is_left_for_the_next_run() {
        use std::os::unix::fs::MetadataExt as _;

        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let fs = PlantsBeforeWrite::new(&target, Plant::File(SECRET, 0o644));

        let events = apply(&dirs, &fs, ApplyOptions::default()).await;

        let metadata = std::fs::metadata(&target).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), SECRET);
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            0o644,
            "the mode was changed"
        );
        assert_eq!(
            Some(metadata.ino()),
            fs.planted_inode(),
            "the file was replaced"
        );
        assert_eq!(deploy_counts(&events), (0, 1, 0, 0), "{events:?}");
        assert_eq!(appeared_warnings(&events, &target), 1, "{events:?}");
        assert!(
            !events.iter().any(|event| matches!(
                event,
                PackageEvent::DotfileSkipped {
                    reason: SkipReason::PermissionsTightened | SkipReason::InSync,
                    ..
                }
            )),
            "{events:?}"
        );
        assert!(!recorded(&dirs, &target));
        assert_no_event_mentions(&events, SECRET);
    }

    // Already owner-only, there is nothing to tighten, and the entry is in sync.
    #[tokio::test]
    async fn a_file_appearing_with_the_secret_content_owner_only_is_in_sync() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let fs = PlantsBeforeWrite::new(&target, Plant::File(SECRET, 0o600));

        let events = apply(&dirs, &fs, ApplyOptions::default()).await;

        assert_eq!(deploy_counts(&events), (0, 1, 0, 0), "{events:?}");
        assert!(
            events.iter().any(|event| matches!(
                event,
                PackageEvent::DotfileSkipped {
                    reason: SkipReason::InSync,
                    ..
                }
            )),
            "{events:?}"
        );
        assert_eq!(appeared_warnings(&events, &target), 0, "{events:?}");
        assert_no_event_mentions(&events, SECRET);
    }

    #[tokio::test]
    async fn a_directory_appearing_at_a_secret_target_is_refused() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let fs = PlantsBeforeWrite::new(&target, Plant::Directory);

        let events = apply(&dirs, &fs, ApplyOptions::default()).await;

        assert!(target.is_dir());
        assert_eq!(
            refusals(&events),
            vec![(Condition::Directory, Location::Target)]
        );
        assert!(failures(&events).is_empty(), "{events:?}");
        assert_no_event_mentions(&events, SECRET);
    }

    // A repository-file entry refuses a link at its target wherever it is found, so
    // one that appears is refused too, and the link is left alone.
    #[tokio::test]
    async fn a_link_appearing_at_a_repository_target_is_refused() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        package_targeting(&dirs, "FROM REPO\n", &target);
        let fs = PlantsBeforeWrite::new(&target, Plant::DanglingLink);

        let events = apply(&dirs, &fs, ApplyOptions::default()).await;

        assert!(std::fs::symlink_metadata(&target).unwrap().is_symlink());
        assert!(
            !target.with_extension("nowhere").exists(),
            "wrote through the link"
        );
        assert_eq!(
            refusals(&events),
            vec![(Condition::Symlink, Location::Target)]
        );
        assert!(!recorded(&dirs, &target));
    }

    // Track's copy into the dotfiles directory is checked absent first. A file that
    // appears there before the copy lands is the user's, refused as one the check
    // found, and no spec is written.
    #[tokio::test]
    async fn track_keeps_a_file_that_appears_where_its_copy_goes() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("gemrc");
        std::fs::write(&target, "gem: --no-document").unwrap();
        let source = dirs.dotfiles_dir.join("gemrc").join("gemrc");
        let fs = PlantsBeforeWrite::new(&source, Plant::File("SOMEONE ELSE'S\n", 0o644));

        let events = track_events(
            &dirs.service_with_fs(fs.clone(), FakeCommandRunner::new()),
            "gemrc",
            target.to_str().unwrap(),
        )
        .await;

        assert!(
            fs.planted(),
            "control: the copy was reached and the plant made"
        );
        let failure = failure_message(&events);
        assert!(
            failure.contains("Source file already exists at"),
            "{failure}"
        );
        assert_eq!(
            std::fs::read_to_string(&source).unwrap(),
            "SOMEONE ELSE'S\n"
        );
        assert!(
            !dirs.dotfiles_dir.join("gemrc.yml").exists(),
            "a refused copy still wrote the spec"
        );
    }

    // The spec a new standalone track writes is checked absent too. One that
    // appears before the spec lands is kept byte for byte, the track fails
    // saying something appeared there, and the copy stays, because the spec now in
    // place may use it.
    #[tokio::test]
    async fn track_keeps_a_spec_that_appears_where_its_spec_goes() {
        use std::os::unix::fs::MetadataExt as _;

        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("gemrc");
        std::fs::write(&target, "gem: --no-document").unwrap();
        let spec = dirs.dotfiles_dir.join("gemrc.yml");
        let fs = PlantsBeforeWrite::new(&spec, Plant::File("name: someone-elses\n", 0o644));

        let events = track_events(
            &dirs.service_with_repository_fs(fs.clone()),
            "gemrc",
            target.to_str().unwrap(),
        )
        .await;

        assert!(
            fs.planted(),
            "control: the spec write was reached and the plant made"
        );
        let failure = failure_message(&events);
        let named = format!(
            "Cannot save the spec: something appeared at {} while selfie was writing the spec \
             there; nothing was written over it. Run the command again to see what is there. ",
            spec.display()
        );
        assert!(failure.starts_with(&named), "{failure}");
        assert_eq!(
            failure.matches(spec.to_str().unwrap()).count(),
            1,
            "the spec must be named exactly once: {failure}"
        );
        // The occupant may be another track's spec for the same name, so the
        // refusal must not advise removing it.
        assert!(!failure.contains("Remove it first"), "{failure}");
        let copy = dirs.dotfiles_dir.join("gemrc").join("gemrc");
        assert!(failure.ends_with(&kept(&copy)), "{failure}");

        assert_eq!(
            std::fs::read_to_string(&spec).unwrap(),
            "name: someone-elses\n"
        );
        assert_eq!(
            fs.planted_inode(),
            Some(std::fs::symlink_metadata(&spec).unwrap().ino()),
            "the planted spec was replaced by a file with the same bytes"
        );
        assert!(copy.exists(), "a copy the spec in place may use is gone");
        assert!(!recorded(&dirs, &target), "a refused track was recorded");
    }

    // What a failed track says of a copy it leaves for a spec in place.
    fn kept(copy: &Path) -> String {
        format!(
            "The copy at '{}' was kept, because something else may use it. Remove it if \
             nothing does.",
            copy.display()
        )
    }

    // A link at the spec's path can name a spec that uses the copy, so the copy
    // stays for one as it does for a file.
    #[tokio::test]
    async fn track_keeps_its_copy_when_a_link_appears_where_its_spec_goes() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("gemrc");
        std::fs::write(&target, "gem: --no-document").unwrap();
        let spec = dirs.dotfiles_dir.join("gemrc.yml");
        let fs = PlantsBeforeWrite::new(&spec, Plant::DanglingLink);

        let service = dirs.service_with_repository_fs(fs);
        let events = track_events(&service, "gemrc", target.to_str().unwrap()).await;

        let copy = dirs.dotfiles_dir.join("gemrc").join("gemrc");
        let failure = failure_message(&events);
        assert!(failure.contains("it is a symlink"), "{failure}");
        assert!(failure.ends_with(&kept(&copy)), "{failure}");
        assert!(spec.is_symlink() && copy.exists());
    }

    // A spec for the same name under another spelling can appear while the track
    // writes its own. Nothing is taken back, whichever file sorts first, and the
    // failure names both. The other spec may use the copy, as this one does.
    #[tokio::test]
    async fn track_keeps_everything_when_another_file_claims_the_name() {
        const SIBLING: &str =
            "name: gemrc\ndotfiles:\n  - source: gemrc/gemrc\n    target: ~/.gemrc\n";
        for (name, listed) in [
            ("gemrc", "gemrc.yaml, gemrc.yml"),
            ("Gemrc", "Gemrc.yml, gemrc.yaml"),
        ] {
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("gemrc");
            std::fs::write(&target, "gem: --no-document").unwrap();
            let spec = dirs.dotfiles_dir.join(format!("{name}.yml"));
            let sibling = dirs.dotfiles_dir.join("gemrc.yaml");
            let fs =
                PlantsBeforeWrite::new(&spec, Plant::File(SIBLING, 0o644)).landing_at(&sibling);

            let service = dirs.service_with_repository_fs(fs);
            let events = track_events(&service, name, target.to_str().unwrap()).await;

            let copy = dirs.dotfiles_dir.join(name).join("gemrc");
            assert_eq!(
                failure_message(&events),
                format!(
                    "The spec was saved at {}, but another file claims its name: Multiple packages \
                     found with name `gemrc` in path {}: {listed}. Names are compared ignoring \
                     case, and `.yml` and `.yaml` name the same package, so these files all claim \
                     one name. Rename or remove all but one. {} The \
                     deployment was not recorded. Once one file claims the name, record the \
                     deployment with: selfie apply {name}",
                    spec.display(),
                    dirs.dotfiles_dir.display(),
                    kept(&copy)
                )
            );
            assert!(std::fs::read_to_string(&spec).unwrap().contains("source:"));
            assert_eq!(std::fs::read_to_string(&sibling).unwrap(), SIBLING);
            assert!(copy.exists(), "{name}: a copy a spec uses is gone");
            assert!(!recorded(&dirs, &target), "a failed track was recorded");

            // The apply it names records the deployment once one file is left.
            std::fs::remove_file(&sibling).unwrap();
            collect_events(
                dirs.service_with_fs(selfie::fs::RealFileSystem, FakeCommandRunner::new())
                    .apply_all(ApplyOptions::default())
                    .await,
            )
            .await;
            assert!(
                recorded(&dirs, &target),
                "{name}: the apply recorded nothing"
            );
        }
    }

    // The copy of a file only its owner can access is committed with the repository,
    // so a track that leaves one for another spec warns about it like any other.
    #[tokio::test]
    async fn an_owner_only_copy_kept_for_another_spec_is_warned_about() {
        const OTHER: &str = "name: gemrc\n";
        for (appears, says) in [
            ("gemrc.yml", "'. If its copy is still at '"),
            ("gemrc.yaml", "'. Its copy at '"),
        ] {
            for (mode, warnings) in [(0o600, 1), (0o644, 0)] {
                let dirs = TestDirs::new();
                let target = dirs.target_dir.join("gemrc");
                std::fs::write(&target, "gem: --no-document").unwrap();
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).unwrap();
                let spec = dirs.dotfiles_dir.join("gemrc.yml");
                let fs = PlantsBeforeWrite::new(&spec, Plant::File(OTHER, 0o644))
                    .landing_at(&dirs.dotfiles_dir.join(appears));

                let service = dirs.service_with_repository_fs(fs);
                let events = track_events(&service, "gemrc", target.to_str().unwrap()).await;

                let copy = dirs.dotfiles_dir.join("gemrc").join("gemrc");
                assert!(failure_message(&events).contains(&kept(&copy)));
                assert!(copy.exists());
                let expected = format!(
                    "Only you can access '{}{says}{}'",
                    target.display(),
                    copy.display()
                );
                let warned = warning_messages(&events)
                    .iter()
                    .filter(|message| message.starts_with(&expected))
                    .count();
                assert_eq!(warned, warnings, "{appears} {mode:o}: {events:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_file_that_appears_and_is_gone_again_fails_a_secret_entry() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let fs = PlantsBeforeWrite::new(&target, Plant::File(PLANTED, 0o600)).vanishing();

        let events = apply(&dirs, &fs, ApplyOptions::default()).await;

        assert_eq!(failures(&events), vec![EntryOperation::Write], "{events:?}");
        assert!(
            warning_messages(&events)
                .iter()
                .any(|message| message.contains("is gone again")),
            "{events:?}"
        );
        assert!(!target.exists(), "something was written");
        assert_no_event_mentions(&events, SECRET);
        assert_no_event_mentions(&events, PLANTED);
    }

    // What a secret target holds before the prompt. Two lines, where the provider's
    // value and `PLANTED` are one each, so a report counting two lines describes
    // this seed and not what replaced it.
    const SEED: &str = "seed-line-one\nseed-line-two\n";

    // A secret entry over `target` seeded with `SEED`, on the real file system, whose
    // conflict prompt makes `change` and then accepts. Asserts the prompt was put
    // once: the control that the run reached the window under test.
    async fn apply_changing(
        dirs: &TestDirs,
        target: &Path,
        change: impl Fn() + Send + Sync + 'static,
    ) -> Vec<PackageEvent> {
        std::fs::write(target, SEED).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let (options, asked) = ChangesThenAccepts::options(change);
        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let events =
            collect_events(dirs.service_with_runner(runner).apply_all(options).await).await;
        assert_eq!(asked.load(SeqCst), 1, "control: the conflict was put once");
        events
    }

    // How many warnings say `target` changed while its prompt was open and was left.
    fn changed_warnings(events: &[PackageEvent], target: &Path) -> usize {
        left_in_place_warnings(
            events,
            &format!(
                "'{}' changed while selfie was asking about it",
                target.display()
            ),
        )
    }

    // A secret target removed while the prompt was open is created rather than
    // replaced, and a file that appears just before it lands is kept and
    // reported, as on the repository-file path.
    #[tokio::test]
    async fn a_file_appearing_after_a_prompt_that_removed_a_secret_target_is_kept() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, SEED).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let fs = PlantsBeforeWrite::new(&target, Plant::File(PLANTED, 0o600));

        let (options, asked) = removing(&target);

        let events = apply(&dirs, &fs, options).await;

        assert_eq!(asked.load(SeqCst), 1, "control: the conflict was put once");

        assert_no_event_mentions(&events, SECRET);
        assert_no_event_mentions(&events, PLANTED);
        assert!(
            std::fs::read_to_string(&target).unwrap() == PLANTED,
            "the file that appeared after the prompt was replaced"
        );
        assert_eq!(deploy_counts(&events), (0, 0, 1, 0), "{events:?}");
        assert!(
            matches!(
                conflicts(&events)[..],
                [ConflictReport::Hidden {
                    resolved_lines: 1,
                    current_lines: 1
                }]
            ),
            "{events:?}"
        );
        assert_eq!(appeared_warnings(&events, &target), 1, "{events:?}");
        assert_eq!(changed_warnings(&events, &target), 0, "{events:?}");
    }

    // Accepting answered for the bytes the prompt showed. Different bytes put there
    // while it was open are a credential nobody was asked about, and a secret target
    // keeps no copy, so they are left and reported, and the next run asks.
    #[tokio::test]
    async fn a_secret_target_changed_during_the_prompt_is_left_and_reported() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        let path = target.clone();

        let events = apply_changing(&dirs, &target, move || {
            std::fs::write(&path, PLANTED).unwrap();
        })
        .await;

        assert_no_event_mentions(&events, SECRET);
        assert_no_event_mentions(&events, PLANTED);
        assert!(
            std::fs::read_to_string(&target).unwrap() == PLANTED,
            "the bytes put there during the prompt were replaced"
        );
        assert_eq!(deploy_counts(&events), (0, 0, 1, 0), "{events:?}");
        // One current line is what the prompt's change left, not the seed's two:
        // the report describes the bytes read after the prompt.
        assert!(
            matches!(
                conflicts(&events)[..],
                [ConflictReport::Hidden {
                    resolved_lines: 1,
                    current_lines: 1
                }]
            ),
            "{events:?}"
        );
        assert_eq!(changed_warnings(&events, &target), 1, "{events:?}");
        assert_eq!(appeared_warnings(&events, &target), 0, "{events:?}");
    }

    // The prompt's change put the provider's own value there, at a laxer mode. That
    // is settled as any target found in sync is, by tightening it to owner-only.
    #[tokio::test]
    async fn a_secret_target_changed_to_the_resolved_content_at_a_lax_mode_is_tightened() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        let path = target.clone();

        let events = apply_changing(&dirs, &target, move || {
            std::fs::write(&path, SECRET).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        })
        .await;

        assert_no_event_mentions(&events, SECRET);
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600,
            "the credential was left readable by others"
        );
        assert_eq!(deploy_counts(&events), (0, 1, 0, 0), "{events:?}");
        assert!(
            events.iter().any(|event| matches!(
                event,
                PackageEvent::DotfileSkipped {
                    reason: SkipReason::PermissionsTightened,
                    ..
                }
            )),
            "{events:?}"
        );
        assert_eq!(changed_warnings(&events, &target), 0, "{events:?}");
        assert_eq!(appeared_warnings(&events, &target), 0, "{events:?}");
    }

    // A secret entry over `target` seeded with `SEED`, on `RecordsTargetReads`, whose
    // conflict prompt makes `change` and then accepts. Runs on a thread of its own
    // under a deadline, since a fifo the run opened would block it. Asserts the
    // prompt was put once.
    fn apply_recorded(
        dirs: &TestDirs,
        target: &Path,
        fs: RecordsTargetReads,
        change: impl Fn() + Send + Sync + 'static,
    ) -> (Vec<PackageEvent>, RecordsTargetReads) {
        std::fs::write(target, SEED).unwrap();
        provider_package(&dirs.package_dir, target.to_str().unwrap(), "op read x");
        let (options, asked) = ChangesThenAccepts::options(change);
        let runner = FakeCommandRunner::new().succeeding("op read x", SECRET.as_bytes());
        let service = dirs.service_with_fs(fs.clone(), runner);
        let events = within_deadline(std::time::Duration::from_secs(10), move || async move {
            collect_events(service.apply_all(options).await).await
        })
        .expect("apply must not block on what was planted during the prompt");
        assert_eq!(asked.load(SeqCst), 1, "control: the conflict was put once");
        (events, fs)
    }

    // The look after the prompt refuses the fifo, so neither a read nor a write is
    // asked for. The writer refuses one too, so the refusal alone would not show
    // that the look was taken.
    #[test]
    fn a_fifo_planted_at_a_secret_target_during_the_prompt_is_refused() {
        use std::os::unix::fs::FileTypeExt as _;

        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        let path = target.clone();

        let (events, fs) = apply_recorded(&dirs, &target, RecordsTargetReads::new(), move || {
            std::fs::remove_file(&path).unwrap();
            nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();
        });

        assert_no_event_mentions(&events, SECRET);
        assert_eq!(
            refusals(&events),
            vec![(Condition::Irregular, Location::Target)]
        );
        let warnings = warning_messages(&events);
        assert!(
            warnings.iter().any(|w| w.contains("named pipe (fifo)")),
            "{warnings:?}"
        );
        assert_eq!(
            fs.reads_of(&target),
            1,
            "the target was opened after the prompt"
        );
        assert!(!fs.wrote(&target), "a write was attempted over the fifo");
        assert!(
            std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_fifo(),
            "the fifo is left in place"
        );
    }

    // A directory put there during the prompt is refused by the look after it, and
    // no write is asked for.
    #[test]
    fn a_directory_planted_at_a_secret_target_during_the_prompt_is_refused() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        let path = target.clone();

        let (events, fs) = apply_recorded(&dirs, &target, RecordsTargetReads::new(), move || {
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
        });

        assert_no_event_mentions(&events, SECRET);
        assert_eq!(
            refusals(&events),
            vec![(Condition::Directory, Location::Target)]
        );
        assert!(
            !fs.wrote(&target),
            "a write was attempted over the directory"
        );
        assert!(target.is_dir(), "the directory is left in place");
    }

    // The prompt's change put the provider's own value there, owner-only. That is
    // in sync, nothing is written, and nothing needs a warning.
    #[tokio::test]
    async fn a_secret_target_changed_to_the_resolved_content_owner_only_is_in_sync() {
        use std::os::unix::fs::MetadataExt as _;

        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        let path = target.clone();
        let changed_inode = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let recorded = Arc::clone(&changed_inode);

        let events = apply_changing(&dirs, &target, move || {
            std::fs::write(&path, SECRET).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            recorded.store(std::fs::metadata(&path).unwrap().ino(), SeqCst);
        })
        .await;

        assert_no_event_mentions(&events, SECRET);
        assert_eq!(
            std::fs::metadata(&target).unwrap().ino(),
            changed_inode.load(SeqCst),
            "the in-sync target was rewritten"
        );
        assert_eq!(deploy_counts(&events), (0, 1, 0, 0), "{events:?}");
        assert!(
            events.iter().any(|event| matches!(
                event,
                PackageEvent::DotfileSkipped {
                    reason: SkipReason::InSync,
                    ..
                }
            )),
            "{events:?}"
        );
        assert_eq!(changed_warnings(&events, &target), 0, "{events:?}");
        assert_eq!(appeared_warnings(&events, &target), 0, "{events:?}");
    }

    // The prompt's change put the provider's own value there, and a link takes its
    // place just before the mode check. The in-sync settlement replaces a link it
    // finds there, as it does before a prompt.
    #[test]
    fn a_link_swapped_in_after_the_prompt_before_the_mode_check_is_replaced() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        let destination = dirs.target_dir.join("elsewhere");
        std::fs::write(&destination, "THE LINK'S\n").unwrap();
        let fs = RecordsTargetReads::new().link_before_mode_check(&target, &destination);
        let path = target.clone();

        let (events, _) = apply_recorded(&dirs, &target, fs, move || {
            std::fs::write(&path, SECRET).unwrap();
        });

        assert_no_event_mentions(&events, SECRET);
        let metadata = std::fs::symlink_metadata(&target).unwrap();
        assert!(metadata.is_file(), "the link was not replaced");
        assert_eq!(metadata.permissions().mode() & 0o077, 0);
        assert_eq!(deploy_counts(&events), (1, 0, 0, 0), "{events:?}");
        assert!(
            warning_messages(&events)
                .iter()
                .any(|warning| warning.contains("which was a symlink")),
            "{events:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "THE LINK'S\n",
            "wrote through the link"
        );
        assert_eq!(changed_warnings(&events, &target), 0, "{events:?}");
    }

    // A link is replaced wherever the secret path finds one, and says so.
    #[tokio::test]
    async fn a_link_planted_at_a_secret_target_during_the_prompt_is_replaced() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        let path = target.clone();

        let events = apply_changing(&dirs, &target, move || {
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(path.with_extension("nowhere"), &path).unwrap();
        })
        .await;

        assert_no_event_mentions(&events, SECRET);
        let metadata = std::fs::symlink_metadata(&target).unwrap();
        assert!(metadata.is_file(), "the link was not replaced");
        assert_eq!(metadata.permissions().mode() & 0o077, 0);
        assert!(
            std::fs::read_to_string(&target).unwrap() == SECRET,
            "control: the provider's value was written"
        );
        assert_eq!(deploy_counts(&events), (1, 0, 0, 0), "{events:?}");
        assert!(
            warning_messages(&events)
                .iter()
                .any(|warning| warning.contains("which was a symlink")),
            "{events:?}"
        );
        assert!(
            !target.with_extension("nowhere").exists(),
            "wrote through the link"
        );
    }

    // A credential selfie cannot read is never overwritten, however late it became
    // unreadable. A rename would replace it without a look at what it held.
    #[tokio::test]
    async fn a_secret_target_made_unreadable_during_the_prompt_is_refused() {
        use std::os::unix::fs::MetadataExt as _;

        // Root reads through the mode bits, so there is nothing unreadable to refuse.
        if nix::unistd::Uid::effective().is_root() {
            eprintln!(
                "SKIP a_secret_target_made_unreadable_during_the_prompt_is_refused: running as root"
            );
            return;
        }
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        let _restore = RestoreMode(target.clone(), 0o600);
        let path = target.clone();

        let events = apply_changing(&dirs, &target, move || {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        })
        .await;

        assert_no_event_mentions(&events, SECRET);
        let metadata = std::fs::metadata(&target).unwrap();
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            0o000,
            "the unreadable target was replaced"
        );
        assert_eq!(
            refusals(&events),
            vec![(Condition::Unreadable, Location::Target)]
        );
        assert_eq!(deploy_counts(&events), (0, 0, 0, 1), "{events:?}");
        let inode = metadata.ino();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::metadata(&target).unwrap().ino(), inode);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), SEED);
    }
}

// Apply and drift carry on past a spec they could not read, and say that no
// target was compared with it.
mod collisions_with_unreadable_specs {
    use super::*;
    use selfie::package::event::{BaseKind, UncheckedSource};

    const APPLY: &str = "for an entry deploying to a target this apply deploys";

    // A package `bat` deploying `bat.conf`, beside the files to make unreadable.
    fn bat(dirs: &TestDirs) -> PathBuf {
        std::fs::write(dirs.package_dir.join("bat.conf"), "BAT").unwrap();
        let target = dirs.target_dir.join("bat.conf");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "bat",
            &[("bat.conf", target.to_str().unwrap())],
        );
        target
    }

    // A package `bat` with nothing to deploy here.
    fn bat_without_dotfiles(dirs: &TestDirs) {
        write_package_yaml(
            &dirs.package_dir,
            "bat",
            "name: bat\nenvironments:\n  test:\n    install: \"echo i\"\n",
        );
    }

    fn broken(directory: &std::path::Path, file: &str) {
        std::fs::write(directory.join(file), "environments: {oops\n").unwrap();
    }

    // The `Could not check` warnings, in order.
    fn unchecked_warnings(events: &[PackageEvent]) -> Vec<String> {
        warning_messages(events)
            .into_iter()
            .filter(|message| message.starts_with("Could not check"))
            .collect()
    }

    // Every `CollisionsUnchecked` event's sources, in order.
    fn unchecked_lines(events: &[PackageEvent]) -> Vec<Vec<UncheckedSource>> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::CollisionsUnchecked { sources, .. } => Some(sources.clone()),
                _ => None,
            })
            .collect()
    }

    fn spec_file(base: BaseKind, file: &str) -> UncheckedSource {
        UncheckedSource::SpecFile {
            base,
            file: file.to_string(),
        }
    }

    fn spec_skipped_count(events: &[PackageEvent]) -> usize {
        events
            .iter()
            .filter(|e| matches!(e, PackageEvent::SpecSkipped { .. }))
            .count()
    }

    // A named apply names the spec it could not read, by its directory, before
    // anything it deploys, and still deploys.
    #[tokio::test]
    async fn a_named_apply_names_an_unreadable_package_spec() {
        let dirs = TestDirs::new();
        let target = bat(&dirs);
        broken(&dirs.package_dir, "broken.yml");

        let events =
            collect_events(dirs.service().apply("bat", ApplyOptions::default()).await).await;

        assert_eq!(
            unchecked_warnings(&events),
            [format!(
                "Could not check packages/broken.yml {APPLY}: it could not be loaded"
            )],
            "{events:?}"
        );
        let warned_at = events
            .iter()
            .position(|e| {
                test_common::warning_text(e)
                    .is_some_and(|words| words.starts_with("Could not check"))
            })
            .unwrap();
        let deployed_at = events
            .iter()
            .position(|e| matches!(e, PackageEvent::DotfileDeployed { .. }))
            .unwrap_or_else(|| panic!("bat must still deploy: {events:?}"));
        assert!(warned_at < deployed_at, "{events:?}");
        assert!(target.exists(), "{events:?}");
        assert_eq!(
            get_operation_result(&events).map(OperationResult::outcome),
            Some(selfie::package::event::Outcome::Clean),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn a_named_apply_names_an_unreadable_dotfiles_spec() {
        let dirs = TestDirs::new();
        bat(&dirs);
        broken(&dirs.dotfiles_dir, "broken.yml");

        let events =
            collect_events(dirs.service().apply("bat", ApplyOptions::default()).await).await;

        assert_eq!(
            unchecked_warnings(&events),
            [format!(
                "Could not check dotfiles/broken.yml {APPLY}: it could not be loaded"
            )],
            "{events:?}"
        );
    }

    // One directory configured as both is read as the package directory, so a
    // file in it that does not parse is named as a packages/ file, by apply and
    // by the line over everything alike.
    #[tokio::test]
    async fn one_directory_configured_as_both_names_its_files_as_packages() {
        let mut dirs = TestDirs::new();
        dirs.dotfiles_dir = dirs.package_dir.clone();
        bat(&dirs);
        broken(&dirs.package_dir, "broken.yml");

        let named =
            collect_events(dirs.service().apply("bat", ApplyOptions::default()).await).await;
        let all = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            unchecked_warnings(&named),
            [format!(
                "Could not check packages/broken.yml {APPLY}: it could not be loaded"
            )],
            "{named:?}"
        );
        assert_eq!(
            unchecked_lines(&all),
            [vec![spec_file(BaseKind::PackageDirectory, "broken.yml")]],
            "{all:?}"
        );
    }

    // A file that fails to parse under a name another file claims is refused both
    // as unloadable and as ambiguous. A named apply names it once, for the first
    // reason, as the line over everything does.
    #[tokio::test]
    async fn a_named_apply_names_a_file_refused_twice_once() {
        let dirs = TestDirs::new();
        bat(&dirs);
        std::fs::write(dirs.package_dir.join("nv.conf"), "NV").unwrap();
        let nv = dirs.target_dir.join("nv.conf");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "nv",
            &[("nv.conf", nv.to_str().unwrap())],
        );
        std::fs::rename(
            dirs.package_dir.join("nv.yml"),
            dirs.package_dir.join("nv.yaml"),
        )
        .unwrap();
        broken(&dirs.package_dir, "nv.yml");

        let events =
            collect_events(dirs.service().apply("bat", ApplyOptions::default()).await).await;

        assert_eq!(
            unchecked_warnings(&events),
            [format!(
                "Could not check packages/nv.yaml and packages/nv.yml {APPLY}: they all claim the \
                 name 'nv', so none of them is used"
            )],
            "{events:?}"
        );
    }

    // A named apply canceled before it deploys anything says nothing about what
    // it could not check.
    #[tokio::test]
    async fn a_canceled_named_apply_names_nothing_unchecked() {
        let dirs = TestDirs::new();
        bat(&dirs);
        broken(&dirs.package_dir, "broken.yml");
        let token = CancellationToken::new();
        token.cancel();

        let events = collect_events(
            dirs.service_with_runner_and_token(FakeCommandRunner::new(), token)
                .apply("bat", ApplyOptions::default())
                .await,
        )
        .await;

        assert!(
            events
                .iter()
                .any(|e| matches!(e, PackageEvent::Canceled { .. })),
            "{events:?}"
        );
        assert!(unchecked_warnings(&events).is_empty(), "{events:?}");
    }

    // Nothing deployed here can collide, so there is nothing to warn about.
    #[tokio::test]
    async fn a_named_apply_deploying_nothing_names_nothing() {
        let dirs = TestDirs::new();
        bat_without_dotfiles(&dirs);
        broken(&dirs.package_dir, "broken.yml");

        let events =
            collect_events(dirs.service().apply("bat", ApplyOptions::default()).await).await;

        assert!(unchecked_warnings(&events).is_empty(), "{events:?}");
    }

    // A dotfiles copy of the named package that does not parse is set aside:
    // nothing would have deployed it, so nothing was left unchecked.
    #[tokio::test]
    async fn a_named_apply_says_nothing_of_a_shadowed_copy() {
        let dirs = TestDirs::new();
        bat(&dirs);
        broken(&dirs.dotfiles_dir, "bat.yml");

        let events =
            collect_events(dirs.service().apply("bat", ApplyOptions::default()).await).await;

        assert!(unchecked_warnings(&events).is_empty(), "{events:?}");
    }

    // A named apply that could not list the dotfiles directory says so, then
    // that it could not check it for a shared target.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_named_apply_names_an_unlistable_dotfiles_directory_twice() {
        use std::os::unix::fs::PermissionsExt;

        let dirs = TestDirs::new();
        bat(&dirs);
        std::fs::set_permissions(&dirs.dotfiles_dir, std::fs::Permissions::from_mode(0o000))
            .unwrap();
        if std::fs::read_dir(&dirs.dotfiles_dir).is_ok() {
            std::fs::set_permissions(&dirs.dotfiles_dir, std::fs::Permissions::from_mode(0o755))
                .unwrap();
            eprintln!("SKIP a_named_apply_names_an_unlistable_dotfiles_directory_twice");
            return;
        }

        let events =
            collect_events(dirs.service().apply("bat", ApplyOptions::default()).await).await;
        std::fs::set_permissions(&dirs.dotfiles_dir, std::fs::Permissions::from_mode(0o755))
            .unwrap();

        let about: Vec<String> = warning_messages(&events)
            .into_iter()
            .filter(|m| m.contains("standalone dotfiles"))
            .collect();
        assert_eq!(about.len(), 2, "{events:?}");
        assert!(
            about[0].starts_with("Failed to load standalone dotfiles: "),
            "{about:?}"
        );
        assert!(
            about[1].starts_with(&format!(
                "Could not check the standalone dotfiles {APPLY}: "
            )),
            "{about:?}"
        );
    }

    // Applying everything names every spec it could not read in one line, after
    // their own warnings, each by its directory.
    #[tokio::test]
    async fn applying_everything_names_every_unreadable_spec_in_one_line() {
        let dirs = TestDirs::new();
        bat(&dirs);
        broken(&dirs.package_dir, "broken.yml");
        broken(&dirs.dotfiles_dir, "loose.yml");

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(
            unchecked_lines(&events),
            [vec![
                spec_file(BaseKind::PackageDirectory, "broken.yml"),
                spec_file(BaseKind::DotfilesDirectory, "loose.yml"),
            ]],
            "{events:?}"
        );
        assert_eq!(spec_skipped_count(&events), 2, "{events:?}");
        let line_at = events
            .iter()
            .position(|e| matches!(e, PackageEvent::CollisionsUnchecked { .. }))
            .unwrap();
        let last_skip = events
            .iter()
            .rposition(|e| matches!(e, PackageEvent::SpecSkipped { .. }))
            .unwrap();
        assert!(last_skip < line_at, "{events:?}");
    }

    #[tokio::test]
    async fn applying_everything_deploying_nothing_names_nothing() {
        let dirs = TestDirs::new();
        bat_without_dotfiles(&dirs);
        broken(&dirs.package_dir, "broken.yml");

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert!(unchecked_lines(&events).is_empty(), "{events:?}");
    }

    // A run stopped by `stop_on_error` deploys nothing, so no target went
    // unchecked.
    #[tokio::test]
    async fn a_stopped_run_names_nothing_unchecked() {
        let dirs = TestDirs::new().stopping_on_error(true);
        let target = bat(&dirs);
        broken(&dirs.package_dir, "broken.yml");

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert!(
            failure_message(&events).starts_with("Stopped before applying anything"),
            "{events:?}"
        );
        assert!(!target.exists(), "{events:?}");
        assert!(unchecked_lines(&events).is_empty(), "{events:?}");
    }

    #[tokio::test]
    async fn drift_names_every_unreadable_spec_in_one_line() {
        let dirs = TestDirs::new();
        bat(&dirs);
        broken(&dirs.package_dir, "broken.yml");
        broken(&dirs.dotfiles_dir, "loose.yml");

        let events = collect_events(dirs.service().check_drift().await).await;

        assert_eq!(
            unchecked_lines(&events),
            [vec![
                spec_file(BaseKind::PackageDirectory, "broken.yml"),
                spec_file(BaseKind::DotfilesDirectory, "loose.yml"),
            ]],
            "{events:?}"
        );
        assert_eq!(spec_skipped_count(&events), 2, "{events:?}");
    }

    #[tokio::test]
    async fn drift_checking_nothing_names_nothing() {
        let dirs = TestDirs::new();
        bat_without_dotfiles(&dirs);
        broken(&dirs.package_dir, "broken.yml");

        let events = collect_events(dirs.service().check_drift().await).await;

        assert!(unchecked_lines(&events).is_empty(), "{events:?}");
    }

    // A package refused whole deploys nothing, so a run whose only entries are
    // its own has no target to compare, whether it applies everything or that
    // package by name, and whether it stops on the refusal or not.
    #[tokio::test]
    async fn a_package_refused_whole_names_nothing_unchecked() {
        for stop_on_error in [false, true] {
            let dirs = TestDirs::new().stopping_on_error(stop_on_error);
            std::fs::write(dirs.package_dir.join("bat.conf"), "BAT").unwrap();
            write_package_yaml(
                &dirs.package_dir,
                "bat",
                &format!(
                    "name: bat\nversion: 1\nenvironments:\n  test:\n    install: \"echo i\"\n\
                     dotfiles:\n  - source: bat.conf\n    target: {}\n",
                    dirs.target_dir.join("bat.conf").display()
                ),
            );
            broken(&dirs.package_dir, "broken.yml");

            let named =
                collect_events(dirs.service().apply("bat", ApplyOptions::default()).await).await;
            let all = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
            let drift = collect_events(dirs.service().check_drift().await).await;

            assert!(
                named
                    .iter()
                    .any(|e| matches!(e, PackageEvent::PackagesRefused { .. })),
                "bat must be refused whole: {named:?}"
            );
            assert!(unchecked_warnings(&named).is_empty(), "{named:?}");
            assert!(unchecked_lines(&all).is_empty(), "{all:?}");
            assert!(unchecked_lines(&drift).is_empty(), "{drift:?}");
        }
    }

    // A named apply that refuses to start over a deploy state it cannot read
    // deploys nothing, so it names nothing it could not check.
    #[tokio::test]
    async fn a_named_apply_refusing_an_unreadable_state_names_nothing() {
        let dirs = TestDirs::new();
        let target = bat(&dirs);
        broken(&dirs.package_dir, "broken.yml");
        std::fs::write(
            dirs.state_dir.join("deploy-state.yml"),
            "{{{{not valid yaml",
        )
        .unwrap();

        let events =
            collect_events(dirs.service().apply("bat", ApplyOptions::default()).await).await;

        assert!(
            failure_message(&events).contains("Cannot parse deploy state"),
            "{events:?}"
        );
        assert!(!target.exists(), "{events:?}");
        assert!(unchecked_warnings(&events).is_empty(), "{events:?}");
    }

    // Track names each place it could not check by full path, about the one file
    // it tracks.
    #[tokio::test]
    async fn track_names_what_it_could_not_check_by_full_path() {
        let dirs = TestDirs::new();
        for (name, body) in [
            (
                "nv.yml",
                "name: nv\nenvironments:\n  test:\n    install: \"echo i\"\n",
            ),
            (
                "nv.yaml",
                "name: nv\nenvironments:\n  test:\n    install: \"echo i\"\n",
            ),
        ] {
            std::fs::write(dirs.package_dir.join(name), body).unwrap();
        }
        broken(&dirs.package_dir, "broken.yml");
        let file = dirs.target_dir.join("tracked.conf");
        std::fs::write(&file, "T").unwrap();

        let events = track_events(&dirs.service(), "trk", file.to_str().unwrap()).await;

        let this = "for an entry deploying this file";
        assert_eq!(
            unchecked_warnings(&events),
            [
                format!(
                    "Could not check {} {this}: it could not be loaded",
                    dirs.package_dir.join("broken.yml").display()
                ),
                format!(
                    "Could not check {} and {} {this}: they all claim the name 'nv', so none of \
                     them is used",
                    dirs.package_dir.join("nv.yaml").display(),
                    dirs.package_dir.join("nv.yml").display()
                ),
            ],
            "{events:?}"
        );
    }
}

// The entries a run announces before walking them: what is listed, in which
// order, spelled how, and when nothing is announced at all.
mod entries_planned {
    use super::*;
    use selfie::dotfile_service::port::{ConflictDetail, ConflictResolution, ConflictResolver};
    use selfie::package::event::PlannedEntry;
    use std::sync::{Arc, Mutex};

    fn planned(events: &[PackageEvent]) -> Vec<Vec<PlannedEntry>> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::DotfileEntriesPlanned { entries, .. } => Some(entries.clone()),
                _ => None,
            })
            .collect()
    }

    // Each row event's source and target, in order.
    fn rows(events: &[PackageEvent]) -> Vec<PlannedEntry> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::DotfileDeployed { source, target, .. }
                | PackageEvent::DotfileSkipped { source, target, .. }
                | PackageEvent::DotfileDriftDetected { source, target, .. } => Some(PlannedEntry {
                    source: source.clone(),
                    target: target.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    fn position(events: &[PackageEvent], what: impl Fn(&PackageEvent) -> bool) -> usize {
        events
            .iter()
            .position(what)
            .unwrap_or_else(|| panic!("no such event in {events:?}"))
    }

    fn is_row(event: &PackageEvent) -> bool {
        matches!(
            event,
            PackageEvent::DotfileDeploying { .. }
                | PackageEvent::DotfileDeployed { .. }
                | PackageEvent::DotfileSkipped { .. }
                | PackageEvent::DotfileConflict { .. }
                | PackageEvent::DotfileDriftDetected { .. }
        )
    }

    fn is_planned(event: &PackageEvent) -> bool {
        matches!(event, PackageEvent::DotfileEntriesPlanned { .. })
    }

    // Two packages of two entries, so a list in the wrong order or missing a
    // package fails.
    fn two_packages(dirs: &TestDirs) {
        for name in ["aaa", "bbb"] {
            std::fs::create_dir_all(dirs.package_dir.join(name)).unwrap();
            let mut entries = Vec::new();
            for file in ["one.conf", "two.conf"] {
                std::fs::write(dirs.package_dir.join(name).join(file), file).unwrap();
                entries.push((
                    format!("{name}/{file}"),
                    dirs.target_dir
                        .join(format!("{name}-{file}"))
                        .display()
                        .to_string(),
                ));
            }
            let pairs: Vec<(&str, &str)> = entries
                .iter()
                .map(|(s, t)| (s.as_str(), t.as_str()))
                .collect();
            create_package_with_dotfiles(&dirs.package_dir, name, &pairs);
        }
    }

    #[tokio::test]
    async fn apply_announces_the_entries_it_walks_before_the_first() {
        let dirs = TestDirs::new();
        two_packages(&dirs);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        let announced = planned(&events);
        assert_eq!(announced.len(), 1, "announced once: {events:?}");
        assert!(position(&events, is_planned) < position(&events, is_row));
        assert_eq!(announced[0], rows(&events));
        assert_eq!(announced[0].len(), 4);
    }

    #[tokio::test]
    async fn drift_announces_the_entries_it_walks_before_the_first() {
        let dirs = TestDirs::new();
        two_packages(&dirs);
        let _ = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        std::fs::write(dirs.target_dir.join("aaa-one.conf"), "edited").unwrap();
        std::fs::write(dirs.target_dir.join("bbb-two.conf"), "edited").unwrap();

        let events = collect_events(dirs.service().check_drift().await).await;

        let announced = planned(&events);
        assert_eq!(announced.len(), 1, "announced once: {events:?}");
        assert!(position(&events, is_planned) < position(&events, is_row));
        let drifted = rows(&events);
        assert_eq!(drifted.len(), 2, "{events:?}");
        // Every entry is announced, the in-sync ones included, in walk order.
        assert_eq!(announced[0].len(), 4);
        assert_eq!(announced[0][0], drifted[0]);
        assert_eq!(announced[0][3], drifted[1]);
    }

    // Refused before anything is read, so each gets no row: a source escaping
    // the package, two entries sharing a target, and a relative target.
    #[tokio::test]
    async fn an_entry_refused_lexically_is_not_announced() {
        let dirs = TestDirs::new();
        std::fs::create_dir_all(dirs.package_dir.join("app")).unwrap();
        std::fs::write(dirs.package_dir.join("app/good.conf"), "g").unwrap();
        std::fs::write(dirs.package_dir.join("app/dup.conf"), "d").unwrap();
        let good = dirs.target_dir.join("good.conf").display().to_string();
        let shared = dirs.target_dir.join("shared.conf").display().to_string();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "app",
            &[
                ("app/good.conf", good.as_str()),
                (
                    "../../outside.conf",
                    dirs.target_dir.join("x").to_str().unwrap(),
                ),
                ("app/dup.conf", shared.as_str()),
                ("app/good.conf", shared.as_str()),
                ("app/good.conf", "relative/target"),
            ],
        );

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        let announced = planned(&events);
        assert_eq!(announced.len(), 1, "{events:?}");
        let targets: Vec<&str> = announced[0].iter().map(|e| e.target.as_str()).collect();
        assert_eq!(targets, vec![good.as_str()], "{events:?}");
    }

    // The target as its row will carry it, expanded against the home the run
    // resolves: a spec's `~//x` and `~/a/../b` are not what a row prints.
    #[tokio::test]
    async fn the_announced_target_is_the_expanded_one() {
        let dirs = TestDirs::new();
        let home = dirs.target_dir.join("home");
        std::fs::create_dir_all(home.join("a")).unwrap();
        std::fs::create_dir_all(dirs.package_dir.join("app")).unwrap();
        std::fs::write(dirs.package_dir.join("app/x.conf"), "x").unwrap();
        std::fs::write(dirs.package_dir.join("app/b.conf"), "b").unwrap();
        create_package_with_dotfiles(
            &dirs.package_dir,
            "app",
            &[("app/x.conf", "~//x.conf"), ("app/b.conf", "~/a/../b.conf")],
        );

        let events = collect_events(
            dirs.service_with_home(&home)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;

        let announced = planned(&events);
        assert_eq!(announced.len(), 1, "{events:?}");
        let rows = rows(&events);
        assert_eq!(rows.len(), 2, "{events:?}");
        assert_eq!(announced[0], rows);
        assert!(
            announced[0].iter().all(|e| !e.target.starts_with('~')),
            "{announced:?}"
        );
    }

    // A run that stops or is canceled before its first entry announces nothing:
    // collection refused a spec, or a package was refused whole, under
    // `stop_on_error`, or the run was canceled first.
    #[tokio::test]
    async fn a_stopped_run_announces_nothing() {
        // A spec that does not load.
        let dirs = TestDirs::new().stopping_on_error(true);
        two_packages(&dirs);
        std::fs::write(dirs.package_dir.join("aab.yml"), "environments: {oops\n").unwrap();
        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        assert!(
            failure_message(&events).starts_with("Stopped before applying anything"),
            "control: {events:?}"
        );
        assert!(
            planned(&events).is_empty(),
            "collection refused: {events:?}"
        );

        // A package refused whole.
        let dirs = TestDirs::new().stopping_on_error(true);
        two_packages(&dirs);
        write_package_yaml(
            &dirs.package_dir,
            "zzz",
            "name: zzz\nenvironments:\n  test:\n    install: \"echo i\"\nconfigs: []\n",
        );
        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        assert!(
            failure_message(&events).starts_with("Stopped before applying anything"),
            "control: {events:?}"
        );
        assert!(planned(&events).is_empty(), "package refused: {events:?}");

        // Canceled before the run.
        let dirs = TestDirs::new();
        two_packages(&dirs);
        let token = CancellationToken::new();
        token.cancel();
        let events = collect_events(
            dirs.service_with_runner_and_token(FakeCommandRunner::new(), token)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await;
        assert!(rows(&events).is_empty(), "control: {events:?}");
        assert!(planned(&events).is_empty(), "canceled: {events:?}");
    }

    // Records what it hears, in order.
    struct Recording(Mutex<Vec<String>>);

    impl ConflictResolver for Recording {
        fn resolve(&self, _target: &str, _detail: ConflictDetail<'_>) -> ConflictResolution {
            self.0.lock().unwrap().push("resolve".to_string());
            ConflictResolution::Skip
        }

        fn planned(&self, entries: &[PlannedEntry]) {
            self.0
                .lock()
                .unwrap()
                .push(format!("planned {}", entries.len()));
        }
    }

    // The resolver is told the plan on the run's own task, before the first
    // conflict is put to it, whatever a consumer of the events has seen.
    #[tokio::test]
    async fn the_resolver_hears_the_plan_before_the_first_conflict() {
        let dirs = TestDirs::new();
        two_packages(&dirs);
        // Content selfie did not write, so the first entry is a conflict.
        std::fs::write(dirs.target_dir.join("aaa-one.conf"), "mine").unwrap();
        let recording = Arc::new(Recording(Mutex::new(Vec::new())));
        let options = ApplyOptions {
            conflict_resolver: Some(recording.clone()),
            ..ApplyOptions::default()
        };

        let _ = collect_events(dirs.service().apply_all(options).await).await;

        assert_eq!(
            *recording.0.lock().unwrap(),
            vec!["planned 4".to_string(), "resolve".to_string()]
        );
    }
}

// A resolver that accepts while something else replaces the target with a link
// still gets the write it accepted.
mod accepted_secret_prompt {
    use super::*;
    use selfie::dotfile_service::port::{ConflictDetail, ConflictResolution, ConflictResolver};
    use std::sync::Arc;

    // Accepts, and while "the user decides" puts a symlink where the target
    // was, as something else on the machine could.
    struct AcceptAfterPlantingLink(std::path::PathBuf, std::path::PathBuf);

    impl ConflictResolver for AcceptAfterPlantingLink {
        fn resolve(&self, _target: &str, _detail: ConflictDetail<'_>) -> ConflictResolution {
            std::fs::remove_file(&self.0).unwrap();
            std::os::unix::fs::symlink(&self.1, &self.0).unwrap();
            ConflictResolution::Accept
        }
    }

    // The link is replaced after the accept with the resolved content, and
    // nothing is written through it to the file it pointed at.
    #[tokio::test]
    async fn a_link_planted_during_an_accepted_secret_prompt_is_still_replaced() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("credentials");
        std::fs::write(&target, "old").unwrap();
        let elsewhere = dirs.target_dir.join("elsewhere");
        std::fs::write(&elsewhere, "other").unwrap();
        super::secret_bearing::provider_package(
            &dirs.package_dir,
            target.to_str().unwrap(),
            "op read x",
        );
        let runner = FakeCommandRunner::new().succeeding("op read x", b"new");
        let options = ApplyOptions {
            conflict_resolver: Some(Arc::new(AcceptAfterPlantingLink(
                target.clone(),
                elsewhere.clone(),
            ))),
            ..ApplyOptions::default()
        };

        let events =
            collect_events(dirs.service_with_runner(runner).apply_all(options).await).await;

        assert!(
            !std::fs::symlink_metadata(&target).unwrap().is_symlink(),
            "control: the link was replaced"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(
            std::fs::read_to_string(&elsewhere).unwrap(),
            "other",
            "wrote through the link"
        );
        let deployed = events
            .iter()
            .filter(|event| matches!(event, PackageEvent::DotfileDeployed { .. }))
            .count();
        assert_eq!(deployed, 1, "{events:?}");
    }
}

// A track into an existing spec loads it, copies the file, adds an entry and
// writes the spec back. An edit that lands on the spec in between, here after the
// copy is written, is the user's, and the save refuses rather than writing over
// it.
mod a_spec_changed_after_it_was_loaded {
    use super::*;
    use test_common::{PlantsBeforeWrite, Rewrite};

    const LOADED: &str = "name: bat\nenvironments:\n  test:\n    install: \"true\"\n";
    const EDITED: &str =
        "name: bat\ndescription: edited by hand\nenvironments:\n  test:\n    install: \"true\"\n";

    #[tokio::test]
    async fn a_track_does_not_overwrite_a_spec_edited_after_it_was_loaded() {
        let dirs = TestDirs::new();
        let spec = dirs.package_dir.join("bat.yml");
        std::fs::write(&spec, LOADED).unwrap();
        let target = dirs.target_dir.join("config");
        std::fs::write(&target, "--theme=ansi").unwrap();
        let fs = PlantsBeforeWrite::rewritten_before_write(&spec, Rewrite::File(EDITED));

        let events = collect_events(
            dirs.service_with_repository_fs(fs.clone())
                .track_for_package("bat", target.to_str().unwrap())
                .await,
        )
        .await;

        assert!(
            fs.rewritten(),
            "control: the spec was edited after the load"
        );
        assert_eq!(
            std::fs::read_to_string(&spec).unwrap(),
            EDITED,
            "the edit made after the load was overwritten"
        );
        let failure = failure_message(&events);
        let named = format!(
            "Cannot save the spec: {} changed after selfie read it, so nothing was written to \
             it. Run the command again, which reads the file as it is now. ",
            spec.display()
        );
        assert!(failure.starts_with(&named), "{failure}");
        assert_eq!(
            failure.matches(spec.to_str().unwrap()).count(),
            1,
            "the spec must be named exactly once: {failure}"
        );
        let copy = dirs.package_dir.join("bat").join("config");
        assert!(
            failure.contains(&format!("The copy at '{}' was removed.", copy.display())),
            "{failure}"
        );
        assert!(!copy.exists(), "the copy track made was left behind");
        let state =
            std::fs::read_to_string(dirs.state_dir.join("deploy-state.yml")).unwrap_or_default();
        assert!(
            !state.contains(target.to_str().unwrap()),
            "a refused track was recorded: {state}"
        );
    }
}

// The whole sentence of every entry refusal and failure an apply can reach, so a
// change to how one is built cannot change a word of it unnoticed.
mod entry_sentences {
    use super::*;

    // The events of an apply over `dirs` whose commands `runner` answers.
    async fn applied(dirs: &TestDirs, runner: FakeCommandRunner) -> Vec<PackageEvent> {
        let service = dirs.service_with_runner(runner);
        collect_events(service.apply_all(ApplyOptions::default()).await).await
    }

    // Each refused entry's sentence, in the order refused.
    fn refused_sentences(events: &[PackageEvent]) -> Vec<String> {
        refused(events)
            .into_iter()
            .map(|refusal| refusal.message.to_string())
            .collect()
    }

    // Each failed entry's sentence and error, in the order they failed.
    fn failed_sentences(events: &[PackageEvent]) -> Vec<(String, String)> {
        failed(events)
            .into_iter()
            .map(|failure| (failure.message.to_string(), failure.error.to_string()))
            .collect()
    }

    // The target `name` under the test's target directory, as a sentence names it.
    fn target(dirs: &TestDirs, name: &str) -> String {
        dirs.target_dir.join(name).display().to_string()
    }

    fn package(dirs: &TestDirs, name: &str, entries: &str) {
        write_package_yaml(
            &dirs.package_dir,
            name,
            &format!(
                "name: {name}\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n{entries}"
            ),
        );
    }

    #[tokio::test]
    async fn a_collision_in_one_package_is_worded_whole() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("my rc");
        std::fs::write(dirs.package_dir.join("rc"), "x\n").unwrap();
        let entry = format!("  - source: rc\n    target: \"{}\"\n", target.display());
        package(&dirs, "dup", &entry.repeat(2));

        let target = target.display();
        let sentence = format!(
            "Skipping '{target}' in package 'dup': dotfiles[0] and dotfiles[1] both deploy to \
             '{target}', so none of them is applied. Keep one entry per target."
        );
        assert_eq!(
            refused_sentences(&applied(&dirs, FakeCommandRunner::new()).await),
            [sentence.clone(), sentence]
        );
    }

    #[tokio::test]
    async fn a_collision_across_specs_is_worded_whole() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("my rc");
        std::fs::write(dirs.package_dir.join("rc"), "x\n").unwrap();
        let entry = format!("  - source: rc\n    target: \"{}\"\n", target.display());
        package(&dirs, "alpha", &entry);
        package(&dirs, "beta", &entry);

        let target = target.display();
        let clause = format!(
            "package 'alpha' (dotfiles[0]) and package 'beta' (dotfiles[0]) both deploy to \
             '{target}', so none of them is applied. Keep one entry for this target, in one spec."
        );
        assert_eq!(
            refused_sentences(&applied(&dirs, FakeCommandRunner::new()).await),
            [
                format!("Skipping '{target}' in package 'alpha': {clause}"),
                format!("Skipping '{target}' in package 'beta': {clause}"),
            ]
        );
    }

    #[tokio::test]
    async fn an_invalid_or_escaping_entry_is_worded_whole() {
        let dirs = TestDirs::new();
        package(
            &dirs,
            "bad",
            &format!(
                "  - source: \"../out side\"\n    target: \"{}\"\n  \
                 - source: \"../my.tpl\"\n    target: \"{}\"\n    vars:\n      a: \"echo a\"\n  \
                 - source: rc\n    command: \"echo x\"\n    target: \"{}\"\n  \
                 - source: rc\n    target: \"my rc\"\n",
                target(&dirs, "a"),
                target(&dirs, "b"),
                target(&dirs, "c"),
            ),
        );

        assert_eq!(
            refused_sentences(&applied(&dirs, FakeCommandRunner::new()).await),
            [
                "Skipping '../out side': source path escapes YAML base directory".to_string(),
                format!(
                    "Skipping '{}': dotfile template '../my.tpl' escapes the package directory",
                    target(&dirs, "b")
                ),
                format!(
                    "Skipping '{}': set exactly one of 'source' or 'command', with 'vars' only \
                     alongside 'source'",
                    target(&dirs, "c")
                ),
                "Skipping 'my rc': target path is not absolute; it must be absolute or start \
                 with '~/'"
                    .to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn an_unreadable_source_is_worded_whole() {
        let dirs = TestDirs::new();
        let pipe = dirs.package_dir.join("my pipe");
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
        package(
            &dirs,
            "src",
            &format!(
                "  - source: \"my pipe\"\n    target: \"{}\"\n  \
                 - source: \"not here\"\n    target: \"{}\"\n",
                target(&dirs, "a"),
                target(&dirs, "b"),
            ),
        );

        assert_eq!(
            refused_sentences(&applied(&dirs, FakeCommandRunner::new()).await),
            [
                "Skipping 'my pipe': the repository file is a named pipe (fifo) and selfie will \
                 not read it. Replace it with a regular file."
                    .to_string(),
                format!(
                    "Cannot read source '{}': IO error: No such file or directory (os error 2)",
                    dirs.package_dir.join("not here").display()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn an_unreadable_template_is_worded_whole() {
        let dirs = TestDirs::new();
        package(
            &dirs,
            "tpl",
            &format!(
                "  - source: \"no tpl\"\n    target: \"{}\"\n    vars:\n      a: \"echo a\"\n",
                target(&dirs, "a"),
            ),
        );

        assert_eq!(
            refused_sentences(&applied(&dirs, FakeCommandRunner::new()).await),
            [format!(
                "Skipping '{}': dotfile template 'no tpl' cannot be read: IO error: No such file \
                 or directory (os error 2)",
                target(&dirs, "a")
            )]
        );
    }

    // The failed resolve's error keeps the line break its stderr ends in, in the
    // error and in the sentence, and the later entry running the same program
    // is held back.
    #[tokio::test]
    async fn a_failed_resolve_and_the_entry_it_holds_back_are_worded_whole() {
        let dirs = TestDirs::new();
        package(
            &dirs,
            "creds",
            &format!(
                "  - command: \"op read a\"\n    target: \"{}\"\n  \
                 - command: \"op read b\"\n    target: \"{}\"\n",
                target(&dirs, "my a"),
                target(&dirs, "my b"),
            ),
        );
        let runner = FakeCommandRunner::new().failing("op read a", b"vault is locked\n");

        let events = applied(&dirs, runner).await;

        let error = "dotfile command 'op read a' failed: vault is locked\n";
        assert_eq!(
            failed_sentences(&events),
            [(
                format!(
                    "'creds' dotfile '{}': Failed to resolve its content: {error}",
                    target(&dirs, "my a")
                ),
                error.to_string()
            )]
        );
        assert_eq!(
            refused_sentences(&events),
            [format!(
                "Skipping '{}': an earlier `op` command failed; no command was run",
                target(&dirs, "my b")
            )]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_write_is_worded_whole() {
        let dirs = TestDirs::new();
        let shut = dirs.target_dir.join("shut in");
        std::fs::create_dir_all(&shut).unwrap();
        std::fs::write(dirs.package_dir.join("rc"), "x\n").unwrap();
        package(
            &dirs,
            "w",
            &format!(
                "  - source: rc\n    target: \"{}\"\n",
                shut.join("rc").display()
            ),
        );
        let Some(_restore) = made_unwritable(&shut) else {
            return;
        };

        let sentences = failed_sentences(&applied(&dirs, FakeCommandRunner::new()).await);

        // The target and the directory that refused the temporary file, and
        // nothing else: the temporary file is not a path the user chose, so no
        // sentence names it.
        let error = format!(
            "IO error: {}: cannot create a temporary file in {}: Permission denied (os error \
             13)",
            shut.join("rc").display(),
            shut.display()
        );
        assert_eq!(
            sentences,
            [(
                format!(
                    "'w' dotfile '{}': Failed to write: {error}",
                    shut.join("rc").display()
                ),
                error
            )]
        );
    }

    // The values each refused entry's sentence names, in the order refused.
    fn refusal_values(events: &[PackageEvent]) -> Vec<Vec<String>> {
        refused(events)
            .into_iter()
            .map(|refusal| selfie::parts::values_of(&refusal.message))
            .collect()
    }

    // Every path and name an apply's refusal names is a part of its own kind:
    // the entry's target, source and template, the package's name, and the
    // labels and target of a collision.
    #[tokio::test]
    async fn every_value_in_an_entry_refusal_is_a_part() {
        let dirs = TestDirs::new();
        std::fs::write(dirs.package_dir.join("r\u{200B}c"), "x\n").unwrap();
        let pipe = dirs.package_dir.join("p\u{200B}ipe");
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let shared = target(&dirs, "c\u{200B}ol");
        let collide = format!("  - source: \"r\u{200B}c\"\n    target: \"{shared}\"\n");
        write_package_yaml(
            &dirs.package_dir,
            "dup",
            &format!(
                "name: \"d\u{200B}up\"\nenvironments:\n  test:\n    install: \"echo i\"\ndotfiles:\n{}",
                collide.repeat(2)
            ),
        );
        package(
            &dirs,
            "bad",
            &format!(
                "  - source: \"../o\u{200B}ut\"\n    target: \"{}\"\n  \
                 - source: \"../t\u{200B}.tpl\"\n    target: \"{}\"\n    vars:\n      a: \"echo a\"\n  \
                 - source: \"n\u{200B}o.tpl\"\n    target: \"{}\"\n    vars:\n      a: \"echo a\"\n  \
                 - source: \"r\u{200B}c\"\n    command: \"echo x\"\n    target: \"{}\"\n  \
                 - source: \"p\u{200B}ipe\"\n    target: \"{}\"\n  \
                 - source: \"m\u{200B}issing\"\n    target: \"{}\"\n  \
                 - source: \"r\u{200B}c\"\n    target: \"r\u{200B}el\"\n  \
                 - source: \"r\u{200B}c\"\n    target: \"{}\"\n    vars:\n      \"v\u{200B}ar\": \"echo a\"\n",
                target(&dirs, "a\u{200B}1"),
                target(&dirs, "a\u{200B}2"),
                target(&dirs, "a\u{200B}3"),
                target(&dirs, "a\u{200B}4"),
                target(&dirs, "a\u{200B}5"),
                target(&dirs, "a\u{200B}6"),
                target(&dirs, "a\u{200B}7"),
            ),
        );
        std::fs::create_dir_all(dirs.target_dir.join("d\u{200B}ir")).unwrap();
        package(
            &dirs,
            "taken",
            &format!(
                "  - source: \"r\u{200B}c\"\n    target: \"{}\"\n",
                target(&dirs, "d\u{200B}ir")
            ),
        );

        let service = dirs.service();
        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        let mut values = refusal_values(&events);
        values.sort();

        let mut expected = vec![
            vec!["../o\u{200B}ut".to_string()],
            vec![target(&dirs, "a\u{200B}2"), "../t\u{200B}.tpl".to_string()],
            vec![target(&dirs, "a\u{200B}3"), "n\u{200B}o.tpl".to_string()],
            vec![target(&dirs, "a\u{200B}4")],
            vec!["p\u{200B}ipe".to_string()],
            vec![
                dirs.package_dir
                    .join("m\u{200B}issing")
                    .display()
                    .to_string(),
            ],
            vec!["r\u{200B}el".to_string()],
            vec![target(&dirs, "a\u{200B}7"), "v\u{200B}ar".to_string()],
            vec!["r\u{200B}c".to_string(), target(&dirs, "d\u{200B}ir")],
        ];
        let collision = vec![shared.clone(), "d\u{200B}up".to_string(), shared.clone()];
        expected.push(collision.clone());
        expected.push(collision);
        expected.sort();
        assert_eq!(values, expected, "{events:?}");
    }

    // The program a failed command ran is a name in the refusal of a later entry
    // that runs it, so a U+200B in it shows escaped.
    #[tokio::test]
    async fn the_program_a_held_back_entry_names_is_a_part() {
        let dirs = TestDirs::new();
        package(
            &dirs,
            "creds",
            &format!(
                "  - command: \"o\u{200B}p read a\"\n    target: \"{}\"\n  \
                 - command: \"o\u{200B}p read b\"\n    target: \"{}\"\n",
                target(&dirs, "a"),
                target(&dirs, "b"),
            ),
        );
        let runner = FakeCommandRunner::new().failing("o\u{200B}p read a", b"locked");

        let events = applied(&dirs, runner).await;

        assert_eq!(
            refusal_values(&events),
            [vec![target(&dirs, "b"), "o\u{200B}p".to_string()]]
        );
    }

    // Every path a failed entry names is a part of the failure's sentence and
    // of its error: the resolved entry's target, and the target a write could
    // not write with the directory that refused its temporary file. The sentence
    // names the package and the entry's target too, and nothing else, the
    // temporary file included.
    #[cfg(unix)]
    #[tokio::test]
    async fn every_path_in_an_entry_failure_is_a_part() {
        let dirs = TestDirs::new();
        let shut = dirs.target_dir.join("s\u{200B}hut");
        std::fs::create_dir_all(&shut).unwrap();
        std::fs::write(dirs.package_dir.join("rc"), "x\n").unwrap();
        let resolved = target(&dirs, "c\u{200B}reds");
        let written = shut.join("rc").display().to_string();
        let refusing = shut.display().to_string();
        package(
            &dirs,
            "f",
            &format!(
                "  - command: \"op read a\"\n    target: \"{resolved}\"\n  \
                 - source: rc\n    target: \"{written}\"\n"
            ),
        );
        let Some(_restore) = made_unwritable(&shut) else {
            return;
        };
        let runner = FakeCommandRunner::new().failing("op read a", b"locked\n");

        let service = dirs.service_with_runner(runner);
        let events = collect_events(service.apply_all(ApplyOptions::default()).await).await;
        let values: Vec<(Vec<String>, Vec<String>)> = failed(&events)
            .into_iter()
            .map(|failure| {
                (
                    selfie::parts::values_of(&failure.message),
                    selfie::parts::values_of(&failure.error),
                )
            })
            .collect();

        let [
            (resolved_message, resolved_error),
            (written_message, written_error),
        ] = values.as_slice()
        else {
            panic!("two failures: {events:?}");
        };
        // The failed command is a part as well, in the sentence and its error.
        assert_eq!(
            (resolved_message, resolved_error),
            (
                &vec!["f".to_string(), resolved, "op read a".to_string()],
                &vec!["op read a".to_string()]
            )
        );
        assert_eq!(written_error, &vec![written.clone(), refusing.clone()]);
        assert_eq!(
            written_message,
            &vec![
                "f".to_string(),
                written.clone(),
                written.clone(),
                refusing.clone()
            ]
        );
        // Nor in its text, where a value that is not a part would hide.
        for failure in failed(&events) {
            let error = failure.error.to_string();
            assert!(!error.contains(".selfie-"), "{error}");
        }
    }
}

// The whole sentence of every track failure a track can reach, so a change to how
// one is built cannot change a word of it unnoticed.
mod track_sentences {
    use super::*;

    const ALL: &str = "environments:\n  test:\n    install: \"echo i\"\n";

    async fn standalone(dirs: &TestDirs, name: &str, target: &std::path::Path) -> String {
        failure_message(
            &track_events(
                &dirs.service_with_dotfiles(),
                name,
                target.to_str().unwrap(),
            )
            .await,
        )
    }

    // A target spelled relative is refused, with the rule's remedy, by either
    // entry point.
    #[tokio::test]
    async fn a_relative_target_is_worded_whole() {
        let dirs = TestDirs::new();
        write_package_yaml(&dirs.package_dir, "bat", &format!("name: bat\n{ALL}"));
        let sentence = "Cannot track 'my rc': target path is not absolute; it must be absolute or \
                        start with '~/'. Use '~/.config/file' for a path under your home \
                        directory, or an absolute path like '/etc/config'.";

        let package = failure_message(
            &collect_events(
                dirs.service_with_dotfiles()
                    .track_for_package("bat", "my rc")
                    .await,
            )
            .await,
        );

        assert_eq!(
            standalone(&dirs, "n", std::path::Path::new("my rc")).await,
            sentence
        );
        assert_eq!(package, sentence);
    }

    // A target one package already deploys is refused with the command that
    // tracks it there, and one two specs deploy with the remedy for both.
    #[tokio::test]
    async fn a_target_tracked_elsewhere_is_worded_whole() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("my rc");
        std::fs::write(&target, "x").unwrap();
        let entry = format!(
            "dotfiles:\n  - source: rc\n    target: \"{}\"\n",
            target.display()
        );
        write_package_yaml(
            &dirs.package_dir,
            "bat",
            &format!("name: bat\n{ALL}{entry}"),
        );
        let bat = dirs.package_dir.join("bat.yml");
        let t = target.display();

        let once = standalone(&dirs, "n", &target).await;
        write_package_yaml(&dirs.dotfiles_dir, "gem", &format!("name: gem\n{entry}"));
        let twice = standalone(&dirs, "n", &target).await;

        assert_eq!(
            once,
            format!(
                "Cannot track '{t}': package 'bat' ({}) already deploys it, and two specs \
                 deploying one file are both refused by apply. Remove that entry first, or \
                 track it there with: selfie package track-dotfile bat '{t}'",
                bat.display()
            )
        );
        assert_eq!(
            twice,
            format!(
                "Cannot track '{t}': package 'bat' ({}) and standalone dotfile 'gem' ({}) \
                 already deploys it, and two specs deploying one file are both refused by \
                 apply. Remove the entry from the spec that should not deploy it first.",
                bat.display(),
                dirs.dotfiles_dir.join("gem.yml").display()
            )
        );
    }

    // What is at the target, when it is not a readable regular file.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_target_track_cannot_copy_is_worded_whole() {
        use std::os::unix::fs::PermissionsExt as _;

        let dirs = TestDirs::new();
        let t = |name: &str| dirs.target_dir.join(name);
        std::fs::write(t("elsewhere"), "x").unwrap();
        std::os::unix::fs::symlink(t("elsewhere"), t("my link")).unwrap();
        nix::unistd::mkfifo(&t("my pipe"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        std::fs::write(t("my binary"), [0xff, 0xfe]).unwrap();
        std::fs::create_dir_all(t("my dir")).unwrap();
        std::fs::write(t("my shut"), "x").unwrap();
        std::fs::set_permissions(t("my shut"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::read(t("my shut")).is_ok();

        let mut sentences = Vec::new();
        for name in [
            "my link",
            "my pipe",
            "my binary",
            "my absent",
            "my dir",
            "my shut",
        ] {
            sentences.push(standalone(&dirs, "n", &t(name)).await);
        }
        std::fs::set_permissions(t("my shut"), std::fs::Permissions::from_mode(0o644)).unwrap();

        // The UTF-8 error's own words are std's, so only selfie's frame around
        // them is pinned whole.
        let binary = sentences.remove(2);
        assert!(
            binary.starts_with("Cannot read target file: it is not UTF-8 text (")
                && binary.ends_with(')'),
            "{binary}"
        );
        assert!(binary.contains("utf-8"), "{binary}");

        let p = |name: &str| t(name).display().to_string();
        let mut expected = vec![
            format!(
                "{}: target is a symlink to '{}' and selfie will not write through it. Replace \
                 the symlink with a regular file, or track the path it points to.",
                p("my link"),
                p("elsewhere")
            ),
            format!(
                "{}: target resolves to a named pipe (fifo) and selfie will not write to it. \
                 Point the entry at a regular file instead.",
                p("my pipe")
            ),
            format!("Target file does not exist: {}", p("my absent")),
            format!(
                "Cannot track the target: a directory is at the target '{}', and a file cannot \
                 replace a directory. Remove it or point the entry somewhere else.",
                p("my dir")
            ),
            "Cannot read target file: IO error: Permission denied (os error 13)".to_string(),
        ];
        // Root reads the file whatever its mode, so the last refusal is not there.
        if readable {
            sentences.pop();
            expected.pop();
        }
        assert_eq!(sentences, expected);
    }

    // A copy path something already holds, and a name that cannot be a spec's.
    #[tokio::test]
    async fn an_occupied_copy_path_or_an_invalid_name_is_worded_whole() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("cfg");
        std::fs::write(&target, "x").unwrap();
        std::fs::create_dir_all(dirs.dotfiles_dir.join("occ")).unwrap();
        std::fs::write(dirs.dotfiles_dir.join("occ").join("cfg"), "x").unwrap();

        assert_eq!(
            standalone(&dirs, "occ", &target).await,
            format!(
                "Source file already exists at {}. Remove it first, or track a different file.",
                dirs.dotfiles_dir.join("occ").join("cfg").display()
            )
        );
        assert_eq!(
            standalone(&dirs, "../x", &target).await,
            format!("Invalid name '../x': {}", selfie::package::SPEC_NAME_RULE)
        );
    }
}

// The whole sentence of each warning an entry or a collection sends that no other
// test pins whole, so a change to how one is built cannot change a word of it
// unnoticed.
mod warning_sentences {
    use super::*;

    const ALL: &str = "environments:\n  test:\n    install: \"echo i\"\n";

    async fn applied(dirs: &TestDirs, runner: FakeCommandRunner) -> Vec<PackageEvent> {
        collect_events(
            dirs.service_with_runner(runner)
                .apply_all(ApplyOptions::default())
                .await,
        )
        .await
    }

    // A name both directories claim, once with both specs loaded and once with the
    // packages/ spec unloadable.
    #[tokio::test]
    async fn a_name_both_directories_claim_is_worded_whole() {
        let loaded = TestDirs::new();
        write_package_yaml(&loaded.package_dir, "bat", &format!("name: bat\n{ALL}"));
        write_package_yaml(&loaded.dotfiles_dir, "bat", "name: bat\n");
        let broken = TestDirs::new();
        write_package_yaml(&broken.package_dir, "bat", "name: [unterminated\n");
        write_package_yaml(&broken.dotfiles_dir, "bat", "name: bat\n");

        let loaded_events = applied(&loaded, FakeCommandRunner::new()).await;
        let broken_events = applied(&broken, FakeCommandRunner::new()).await;
        // The name is a name part of the warning that says it.
        for events in [&loaded_events, &broken_events] {
            let named: Vec<Vec<String>> = events
                .iter()
                .filter_map(|event| match event {
                    PackageEvent::ComposedWarning {
                        warning: selfie::package::event::ComposedWarning::Message(message),
                        ..
                    } if message.to_string().contains("'bat'") => {
                        Some(selfie::parts::values_of(message))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(named, [["bat"]], "{events:?}");
        }
        let loaded = warning_messages(&loaded_events);
        let broken = warning_messages(&broken_events);

        assert!(
            loaded.contains(
                &"Duplicate name 'bat' found in both packages/ and dotfiles/ — using the \
                  packages/ version"
                    .to_string()
            ),
            "{loaded:?}"
        );
        assert!(
            broken.contains(
                &"Not using 'bat' from dotfiles/: packages/ has a spec by that name that could \
                  not be loaded"
                    .to_string()
            ),
            "{broken:?}"
        );
    }

    // A secret entry whose target is a symlink replaces the link and says so,
    // naming the link and where it pointed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_replaced_link_is_worded_whole() {
        let dirs = TestDirs::new();
        let vault = dirs.target_dir.join("my vault");
        std::fs::write(&vault, "old").unwrap();
        let link = dirs.target_dir.join("my creds");
        std::os::unix::fs::symlink(&vault, &link).unwrap();
        write_package_yaml(
            &dirs.package_dir,
            "creds",
            &format!(
                "name: creds\n{ALL}dotfiles:\n  - command: \"op read x\"\n    target: \"{}\"\n",
                link.display()
            ),
        );
        let runner = FakeCommandRunner::new().succeeding("op read x", b"secret-value");

        let warnings = warning_messages(&applied(&dirs, runner).await);

        assert!(
            warnings.contains(&format!(
                "Replaced '{}', which was a symlink to '{}', with a regular file readable only \
                 by you. The credential was not written through the link. Remove the link or \
                 point the entry somewhere else if you meant it to survive.",
                link.display(),
                vault.display()
            )),
            "{warnings:?}"
        );
    }

    // A backup prune that cannot remove an earlier copy warns as a warning worded
    // from parts, naming the copy as a path. A directory planted where the copies
    // are kept cannot be removed as a file.
    #[tokio::test]
    async fn a_failed_prune_is_sent_as_a_composed_warning() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("rc");
        std::fs::write(dirs.package_dir.join("rc"), "from the repo\n").unwrap();
        write_package_yaml(
            &dirs.package_dir,
            "pk",
            &format!(
                "name: pk\n{ALL}dotfiles:\n  - source: rc\n    target: \"{}\"\n",
                target.display()
            ),
        );
        let accept = || ApplyOptions {
            auto_accept: true,
            ..Default::default()
        };
        std::fs::write(&target, "edited\n").unwrap();
        // The directory the first overwrite kept its copy in, as the apply reports
        // it, so the planted directory sits beside the copies of this target.
        let first = collect_events(dirs.service().apply_all(accept()).await).await;
        let copy = first
            .iter()
            .find_map(|event| match event {
                PackageEvent::DotfileDeployed {
                    backup: Some(backup),
                    ..
                } => Some(std::path::PathBuf::from(backup)),
                _ => None,
            })
            .expect("the first overwrite kept a copy");
        let per_target = copy.parent().expect("a per-target backups directory");
        let planted = per_target.join("e\u{200B}arlier");
        std::fs::create_dir(&planted).unwrap();
        std::fs::write(&target, "edited again\n").unwrap();

        let events = collect_events(dirs.service().apply_all(accept()).await).await;

        let pruned: Vec<Vec<String>> = events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::ComposedWarning {
                    warning: selfie::package::event::ComposedWarning::Message(message),
                    ..
                } if message.to_string().starts_with("Kept a copy") => {
                    Some(selfie::parts::values_of(message))
                }
                _ => None,
            })
            .collect();
        assert_eq!(pruned.len(), 1, "{events:?}");
        assert_eq!(pruned[0][0], planted.display().to_string(), "{events:?}");
    }
}

// Answer a file's permission bits, setuid, setgid and sticky included.
#[cfg(unix)]
fn mode_of(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[cfg(unix)]
fn chmod(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

// Answer the mode a file created at `mode` gets under this process's umask.
#[cfg(unix)]
fn created_at(mode: u32) -> u32 {
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let control = dir.path().join(format!("control-{mode:o}"));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&control)
        .unwrap();
    mode_of(&control)
}

// A deployed target takes its execute bits from the source when apply creates
// it, and a tracked copy takes them from the target. An existing target keeps
// whatever mode it already has.
#[cfg(unix)]
mod execute_bits_follow_the_file {
    use super::*;

    fn script_package(dirs: &TestDirs) -> (PathBuf, PathBuf) {
        let source = dirs.package_dir.join("tools").join("hello.sh");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "#!/bin/sh\necho hello\n").unwrap();
        let target = dirs.target_dir.join("hello.sh");
        create_package_with_dotfiles(
            &dirs.package_dir,
            "tools",
            &[("tools/hello.sh", target.to_str().unwrap())],
        );
        (source, target)
    }

    #[tokio::test]
    async fn apply_creates_an_executable_source_as_executable() {
        let dirs = TestDirs::new();
        let (source, target) = script_package(&dirs);
        // The setuid bit is set as well, to show it never reaches the target.
        chmod(&source, 0o4755);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 0, "{:?}", warning_messages(&events));
        let expected = created_at(0o777);
        assert_ne!(
            expected & 0o100,
            0,
            "the umask strips the owner's execute bit"
        );
        assert_eq!(mode_of(&target), expected);
    }

    // A repository source kept as a link deploys with the mode of the file its
    // content is read from.
    #[tokio::test]
    async fn apply_takes_the_execute_bits_of_a_linked_sources_file() {
        let dirs = TestDirs::new();
        let (source, target) = script_package(&dirs);
        let real = dirs.package_dir.join("tools").join("real-hello.sh");
        std::fs::rename(&source, &real).unwrap();
        chmod(&real, 0o755);
        std::os::unix::fs::symlink("real-hello.sh", &source).unwrap();

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 0, "{:?}", warning_messages(&events));
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "#!/bin/sh\necho hello\n"
        );
        assert_eq!(mode_of(&target), created_at(0o777));
    }

    #[tokio::test]
    async fn apply_creates_an_ordinary_source_without_execute_bits() {
        let dirs = TestDirs::new();
        let (source, target) = script_package(&dirs);
        chmod(&source, 0o644);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 0, "{:?}", warning_messages(&events));
        assert_eq!(mode_of(&target), created_at(0o666));
    }

    // A source only its owner can access may hold a credential, so the target it
    // creates is owner-only as well, with the owner's execute bit and no other.
    #[tokio::test]
    async fn apply_creates_an_owner_only_source_as_owner_only() {
        for (mode, created) in [
            (0o600, 0o600),
            (0o400, 0o600),
            (0o700, 0o700),
            (0o640, created_at(0o666)),
        ] {
            let dirs = TestDirs::new();
            let (source, target) = script_package(&dirs);
            chmod(&source, mode);

            let events =
                collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                "#!/bin/sh\necho hello\n",
                "{events:?}"
            );
            assert_eq!(mode_of(&target), created, "{mode:o}");
        }
    }

    // Writing an owner-only source to a target others can reach makes it owner-only,
    // keeping its own owner's execute bit, and says so once. A target that is
    // owner-only already keeps its mode, and a shared source changes nothing.
    #[tokio::test]
    async fn an_owner_only_source_tightens_an_existing_shared_target() {
        for (source_mode, mode, left, said) in [
            (0o600, 0o644, 0o600, 1),
            (0o600, 0o755, 0o700, 1),
            (0o700, 0o640, 0o600, 1),
            (0o600, 0o400, 0o400, 0),
            (0o600, 0o700, 0o700, 0),
            (0o644, 0o644, 0o644, 0),
        ] {
            let dirs = TestDirs::new();
            let (source, target) = script_package(&dirs);
            chmod(&source, 0o644);
            collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
            chmod(&target, mode);

            std::fs::write(&source, "changed\n").unwrap();
            chmod(&source, source_mode);
            let events =
                collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                "changed\n",
                "{events:?}"
            );
            assert_eq!(mode_of(&target), left, "{source_mode:o} over {mode:o}");
            let warned = warning_messages(&events)
                .iter()
                .filter(|message| {
                    **message
                        == format!(
                            "Only you can access '{}' now, as only you can access its source. \
                             Others could before.",
                            target.display()
                        )
                })
                .count();
            assert_eq!(warned, said, "{source_mode:o} over {mode:o}: {events:?}");
        }
    }

    // A target that already matches is not written, so its mode stays.
    #[tokio::test]
    async fn an_owner_only_source_leaves_a_matching_target_alone() {
        let dirs = TestDirs::new();
        let (source, target) = script_package(&dirs);
        chmod(&source, 0o644);
        collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        chmod(&target, 0o644);
        chmod(&source, 0o600);

        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(mode_of(&target), 0o644, "{events:?}");
    }

    #[tokio::test]
    async fn apply_leaves_an_existing_targets_mode_alone() {
        let dirs = TestDirs::new();
        let (source, target) = script_package(&dirs);
        chmod(&source, 0o644);
        collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;
        chmod(&target, 0o640);

        std::fs::write(&source, "#!/bin/sh\necho changed\n").unwrap();
        chmod(&source, 0o755);
        let events = collect_events(dirs.service().apply_all(ApplyOptions::default()).await).await;

        assert_eq!(refused_count(&events), 0, "{:?}", warning_messages(&events));
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "#!/bin/sh\necho changed\n",
            "the second apply must have rewritten the target: {events:?}"
        );
        assert_eq!(mode_of(&target), 0o640);
    }

    #[tokio::test]
    async fn track_copies_an_executable_target_as_executable() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("hello.sh");
        std::fs::write(&target, "#!/bin/sh\necho hello\n").unwrap();
        chmod(&target, 0o755);

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "hello",
            target.to_str().unwrap(),
        )
        .await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(
                    OperationSuccess::DotfileTracked { .. }
                ))
            ),
            "{events:?}"
        );
        let copy = dirs.dotfiles_dir.join("hello").join("hello.sh");
        assert_eq!(mode_of(&copy), created_at(0o777));
    }

    #[tokio::test]
    async fn track_copies_an_ordinary_target_without_execute_bits() {
        let dirs = TestDirs::new();
        let target = dirs.target_dir.join("config.toml");
        std::fs::write(&target, "key = 1\n").unwrap();
        chmod(&target, 0o644);

        let events = track_events(
            &dirs.service_with_dotfiles(),
            "config",
            target.to_str().unwrap(),
        )
        .await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(
                    OperationSuccess::DotfileTracked { .. }
                ))
            ),
            "{events:?}"
        );
        let copy = dirs.dotfiles_dir.join("config").join("config.toml");
        assert_eq!(mode_of(&copy), created_at(0o666));
    }

    // Track the target at `from` while its mode changes to `to` right after the
    // read of its content, and answer the copy's mode.
    async fn track_while_chmodded(dirs: &TestDirs, from: u32, to: u32) -> u32 {
        let target = dirs.target_dir.join("hello.sh");
        std::fs::write(&target, "#!/bin/sh\necho hello\n").unwrap();
        chmod(&target, from);
        let fs = test_common::PlantsBeforeWrite::chmodded_after_first_read(&target, to);

        let events = track_events(
            &dirs.service_with_fs(fs.clone(), FakeCommandRunner::new()),
            "hello",
            target.to_str().unwrap(),
        )
        .await;

        assert!(fs.chmodded(), "the target was never read: {events:?}");
        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(
                    OperationSuccess::DotfileTracked { .. }
                ))
            ),
            "{events:?}"
        );
        let copy = dirs.dotfiles_dir.join("hello").join("hello.sh");
        assert_eq!(
            std::fs::read_to_string(&copy).unwrap(),
            "#!/bin/sh\necho hello\n"
        );
        mode_of(&copy)
    }

    // The copy's mode comes from the read that gave its content, so a chmod
    // landing after that read reaches neither.
    #[tokio::test]
    async fn track_takes_the_execute_bits_the_content_was_read_with() {
        let expected = created_at(0o777);
        assert_ne!(
            expected & 0o100,
            0,
            "this umask strips the owner execute bit"
        );

        let dirs = TestDirs::new();
        assert_eq!(track_while_chmodded(&dirs, 0o755, 0o644).await, expected);
    }

    // How many warnings say the copy of an owner-only file will be committed.
    fn committed_warnings(events: &[PackageEvent]) -> usize {
        warning_messages(events)
            .iter()
            .filter(|message| message.contains("will be committed with the repository"))
            .count()
    }

    // The copy of a file only its owner can access is owner-only, with the owner's
    // execute bit and no other, and the user is told once that it will be committed.
    // Any group or other bit makes it an ordinary file, copied without a word.
    #[tokio::test]
    async fn track_copies_an_owner_only_target_as_owner_only_and_warns() {
        for (mode, copied, warned) in [
            (0o600, 0o600, 1),
            (0o700, 0o700, 1),
            (0o400, 0o600, 1),
            (0o640, created_at(0o666), 0),
            (0o644, created_at(0o666), 0),
        ] {
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("creds");
            std::fs::write(&target, "token\n").unwrap();
            chmod(&target, mode);

            let events = track_events(
                &dirs.service_with_dotfiles(),
                "creds",
                target.to_str().unwrap(),
            )
            .await;

            assert!(
                matches!(
                    get_operation_result(&events),
                    Some(OperationResult::Success(
                        OperationSuccess::DotfileTracked { .. }
                    ))
                ),
                "{mode:o}: {events:?}"
            );
            let copy = dirs.dotfiles_dir.join("creds").join("creds");
            assert_eq!(std::fs::read_to_string(&copy).unwrap(), "token\n");
            assert_eq!(mode_of(&copy), copied, "{mode:o}");
            assert_eq!(committed_warnings(&events), warned, "{mode:o}: {events:?}");
        }
    }

    // A failed track that leaves its copy behind says the copy would be committed,
    // and one that removed it does not. The spec cannot be saved, since its directory
    // is not writable; the copy's directory is.
    #[tokio::test]
    async fn a_failed_track_warns_about_an_owner_only_copy_it_left() {
        use test_common::{PlantsBeforeWrite, Rewrite};

        for (mode, rewritten, warned) in [(0o600, true, 1), (0o600, false, 0), (0o644, true, 0)] {
            let dirs = TestDirs::new();
            let target = dirs.target_dir.join("creds");
            std::fs::write(&target, "token\n").unwrap();
            chmod(&target, mode);
            let copy = dirs.dotfiles_dir.join("creds").join("creds");
            std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
            let fs = if rewritten {
                PlantsBeforeWrite::rewritten_before_remove(&copy, Rewrite::File("mine\n"))
            } else {
                PlantsBeforeWrite::rewritten_before_remove(
                    &dirs.target_dir.join("unrelated"),
                    Rewrite::Removed,
                )
            };
            let locked = test_common::LockedDir::create(&dirs.dotfiles_dir, 0o500);
            if !locked.refuses_new_files() {
                eprintln!("SKIP: this user can write to a 0o500 directory");
                return;
            }

            let events = track_events(
                &dirs.service_with_fs(fs, FakeCommandRunner::new()),
                "creds",
                target.to_str().unwrap(),
            )
            .await;

            let failure = failure_message(&events);
            assert!(failure.contains("Cannot save the spec"), "{failure}");
            assert_eq!(copy.exists(), rewritten, "{failure}");
            assert_eq!(committed_warnings(&events), warned, "{mode:o}: {events:?}");
        }
    }

    // Tracking into a package takes the same path.
    #[tokio::test]
    async fn track_for_a_package_copies_an_owner_only_target_as_owner_only_and_warns() {
        let dirs = TestDirs::new();
        create_package_with_dotfiles(&dirs.package_dir, "npm", &[]);
        let target = dirs.target_dir.join(".npmrc");
        std::fs::write(&target, "token\n").unwrap();
        chmod(&target, 0o600);

        let stream = dirs
            .service()
            .track_for_package("npm", target.to_str().unwrap())
            .await;
        let events = collect_events(stream).await;

        assert_eq!(
            mode_of(&dirs.package_dir.join("npm").join(".npmrc")),
            0o600,
            "{events:?}"
        );
        assert_eq!(committed_warnings(&events), 1, "{events:?}");
    }

    // The mode is the one the content was read at, so a chmod after the read does
    // not widen the copy.
    #[tokio::test]
    async fn track_keeps_a_copy_owner_only_when_the_target_is_widened_after_the_read() {
        let dirs = TestDirs::new();
        assert_eq!(track_while_chmodded(&dirs, 0o600, 0o644).await, 0o600);
    }

    // The other direction: execute bits added after the read are not carried.
    #[tokio::test]
    async fn track_ignores_execute_bits_set_after_the_read() {
        let dirs = TestDirs::new();
        assert_eq!(
            track_while_chmodded(&dirs, 0o644, 0o755).await,
            created_at(0o666)
        );
    }
}
