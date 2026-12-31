// An install that also deploys dotfiles: which packages' files it deploys, which
// it names as left out, and how the two endings score.
//
// Install and check commands only touch files under the test's own directory.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::StreamExt as _;
use selfie::{
    commands::{CommandRunner, ShellCommandRunner},
    config::{SelfieConfig, SelfieConfigBuilder},
    dotfile_service::{
        port::{ConflictDetail, ConflictResolution, ConflictResolver},
        service::DotfileServiceImpl,
    },
    fs::{
        DirectoryState, FileIdentity, FileMode, FileSystemError, RealFileSystem,
        RepositoryDirectories, RepositoryPlace, TargetPath,
    },
    git::GixGitAdapter,
    install_deploy::{InstallDeployService, InstallDeployServiceImpl, InstallThenDeploy},
    package::{
        GetPackage, InstallOptions, Package, SpecOrigin,
        event::{
            Cancellation, DryRunCounts, LeftOut, NotDeployedReason, OperationFailure,
            OperationResult, OperationSuccess, OperationType, Outcome, PackageEvent,
        },
        port::{
            Created, ListPackagesOutput, PackageListError, PackageParseError, PackageRepoError,
            PackageRepository, ReferencedFileError,
        },
        repository::YamlPackageRepository,
        service::{PackageService, PackageServiceImpl},
    },
    parts::{GlobalOptions, SuggestedCommand},
    privilege::{Elevation, Privilege, SudoPolicy},
};
use tempfile::TempDir;
use test_common::{FakeCommandRunner, collect_events, get_operation_result, warning_text};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug)]
struct RunningAs(Elevation);

impl Privilege for RunningAs {
    fn elevation(&self) -> Elevation {
        self.0
    }
}

// Answers every conflict with `answer`, recording each target asked about.
struct Answering {
    answer: ConflictResolution,
    asked: Arc<Mutex<Vec<String>>>,
}

impl ConflictResolver for Answering {
    fn resolve(&self, target: &str, _detail: ConflictDetail<'_>) -> ConflictResolution {
        self.asked.lock().unwrap().push(target.to_string());
        self.answer
    }
}

// What listing the specs does.
#[derive(Debug, Clone)]
enum Listing {
    Succeeds,
    // Cancels the token first, as a cancel that comes while they are read does.
    Cancels(CancellationToken),
    Fails,
}

// The specs in a directory.
#[derive(Debug, Clone)]
struct Specs {
    inner: YamlPackageRepository<RealFileSystem>,
    listing: Listing,
}

impl PackageRepository for Specs {
    fn directory_identity(&self) -> Option<FileIdentity> {
        self.inner.directory_identity()
    }

    fn locate_in_repository(
        &self,
        directories: &RepositoryDirectories,
        target: &TargetPath,
    ) -> RepositoryPlace {
        self.inner.locate_in_repository(directories, target)
    }

    fn home_directory(&self) -> Result<PathBuf, FileSystemError> {
        self.inner.home_directory()
    }

    fn new_files_are_owner_only(&self) -> bool {
        self.inner.new_files_are_owner_only()
    }

    fn referenced_mode(&self, package_path: &Path, relative_path: &str) -> Option<FileMode> {
        self.inner.referenced_mode(package_path, relative_path)
    }

    fn get_package(&self, name: &str) -> Result<GetPackage, PackageRepoError> {
        self.inner.get_package(name)
    }

    fn path_is_occupied(&self, path: &Path) -> bool {
        self.inner.path_is_occupied(path)
    }

    fn read_referenced_file(
        &self,
        package_path: &Path,
        relative_path: &str,
    ) -> Result<String, ReferencedFileError> {
        self.inner.read_referenced_file(package_path, relative_path)
    }

    fn list_packages(&self) -> Result<ListPackagesOutput, PackageListError> {
        match &self.listing {
            Listing::Succeeds => {}
            Listing::Cancels(token) => token.cancel(),
            Listing::Fails => {
                return Err(PackageListError::new(
                    "/unlisted".into(),
                    DirectoryState::Directory,
                ));
            }
        }
        self.inner.list_packages()
    }

    fn find_package_files(&self, name: &str) -> Result<Vec<PathBuf>, PackageListError> {
        self.inner.find_package_files(name)
    }

    fn save_package(&self, package: &Package, path: &Path) -> Result<(), PackageRepoError> {
        self.inner.save_package(package, path)
    }

    fn create_package(&self, package: &Package, path: &Path) -> Result<Created, PackageRepoError> {
        self.inner.create_package(package, path)
    }

    fn remove_package(&self, package: &Package) -> Result<(), PackageRepoError> {
        self.inner.remove_package(package)
    }

    fn find_dependent_packages(
        &self,
        target_package: &str,
    ) -> Result<(Vec<Package>, Vec<PackageParseError>), PackageRepoError> {
        self.inner.find_dependent_packages(target_package)
    }
}

struct Machine {
    temp: TempDir,
    sudo_policy: SudoPolicy<RunningAs>,
    stop_on_error: bool,
    token: CancellationToken,
}

impl Machine {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        for dir in ["packages", "dotfiles", "target", "state"] {
            std::fs::create_dir(temp.path().join(dir)).unwrap();
        }
        Self {
            temp,
            sudo_policy: SudoPolicy::new(RunningAs(Elevation::Unprivileged)),
            stop_on_error: false,
            token: CancellationToken::new(),
        }
    }

    fn packages(&self) -> PathBuf {
        self.temp.path().join("packages")
    }

    fn config(&self) -> SelfieConfig {
        SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(self.packages())
            .dotfiles_directory(self.temp.path().join("dotfiles"))
            .state_directory(self.temp.path().join("state"))
            .stop_on_error(self.stop_on_error)
            .build()
    }

    fn specs(&self, origin: SpecOrigin, listing: Listing) -> Specs {
        let config = self.config();
        let directory = match origin {
            SpecOrigin::DotfilesDirectory => config.dotfiles_directory(),
            _ => config.package_directory().clone(),
        };
        Specs {
            inner: YamlPackageRepository::new(RealFileSystem, directory, origin),
            listing,
        }
    }

    // The service of an install without a deploy.
    fn package_service<CR>(&self, runner: CR) -> PackageServiceImpl<Specs, CR, GixGitAdapter>
    where
        CR: CommandRunner + Clone + std::fmt::Debug + 'static,
    {
        PackageServiceImpl::new(
            self.specs(SpecOrigin::PackageDirectory, Listing::Succeeds),
            self.specs(SpecOrigin::DotfilesDirectory, Listing::Succeeds),
            runner,
            test_common::isolated_git_adapter(),
            self.config(),
            self.token.clone(),
        )
    }

    fn service_running<CR>(&self, runner: CR) -> impl InstallDeployService + use<CR>
    where
        CR: CommandRunner + Clone + std::fmt::Debug + 'static,
    {
        self.service_reading(runner, Listing::Succeeds)
    }

    // A service whose deploy gets `listing` when it lists the specs.
    fn service_reading<CR>(
        &self,
        runner: CR,
        listing: Listing,
    ) -> impl InstallDeployService + use<CR>
    where
        CR: CommandRunner + Clone + std::fmt::Debug + 'static,
    {
        let config = self.config();
        InstallDeployServiceImpl::new(
            self.package_service(runner.clone()),
            DotfileServiceImpl::new(
                self.specs(SpecOrigin::PackageDirectory, listing),
                self.specs(SpecOrigin::DotfilesDirectory, Listing::Succeeds),
                RealFileSystem,
                runner,
                config.clone(),
                self.token.clone(),
                self.sudo_policy,
            ),
        )
    }

    fn service(&self) -> impl InstallDeployService {
        self.service_running(shell())
    }

    async fn install(&self, name: &str) -> Run {
        let run = self
            .service()
            .install(name, InstallOptions::default())
            .await;
        Run::of(run, None).await
    }

    async fn install_all(&self, dry_run: bool) -> Run {
        Run::of(self.service().install_all(dry_run).await, None).await
    }

    // Writes `<name>.yml` with one dotfile, whose content is the package's name.
    fn spec(&self, name: &str, install: &str, check: Option<&str>, fields: &str) {
        self.spec_without_dotfiles(name, install, check, fields);
        self.write_source(name, name);
        let file = self.packages().join(format!("{name}.yml"));
        let spec = std::fs::read_to_string(&file).unwrap();
        let target = self.target(name);
        std::fs::write(
            file,
            format!(
                "{spec}dotfiles:\n  - source: {name}/conf\n    target: {}\n",
                target.display()
            ),
        )
        .unwrap();
    }

    fn spec_without_dotfiles(&self, name: &str, install: &str, check: Option<&str>, fields: &str) {
        let check = check.map_or_else(String::new, |check| format!("    check: '{check}'\n"));
        std::fs::write(
            self.packages().join(format!("{name}.yml")),
            format!(
                "name: {name}\nenvironments:\n  test:\n    install: '{install}'\n{check}{fields}"
            ),
        )
        .unwrap();
    }

    // Writes a standalone dotfile spec, which deploys to `standalone-<name>`.
    fn standalone(&self, name: &str) {
        let dir = self.temp.path().join("dotfiles");
        std::fs::write(dir.join(format!("{name}.conf")), "standalone").unwrap();
        std::fs::write(
            dir.join(format!("{name}.yml")),
            format!(
                "name: {name}\ndotfiles:\n  - source: {name}.conf\n    target: {}\n",
                self.target(&format!("standalone-{name}")).display()
            ),
        )
        .unwrap();
    }

    // A package that is not installed until its install command runs.
    fn missing(&self, name: &str, fields: &str) {
        self.spec(
            name,
            &format!("echo {name} >> log; touch {name}.ok"),
            Some(&format!("test -e {name}.ok")),
            fields,
        );
    }

    // A package whose check says it is installed.
    fn present(&self, name: &str, fields: &str) {
        self.spec(name, "echo present >> log", Some("true"), fields);
    }

    // A package that is not installed and whose install command fails.
    fn broken(&self, name: &str, fields: &str) {
        self.spec(name, "false", Some("false"), fields);
    }

    fn write_source(&self, name: &str, content: &str) {
        let dir = self.packages().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("conf"), content).unwrap();
    }

    fn target(&self, name: &str) -> PathBuf {
        self.temp.path().join("target").join(name)
    }

    fn deployed(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.target(name)).ok()
    }

    // The packages whose install command ran, in order.
    fn log(&self) -> Vec<String> {
        lines(&self.packages().join("log"))
    }
}

fn shell() -> ShellCommandRunner {
    ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30))
}

fn lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn list(field: &str, names: &[&str]) -> String {
    let names: String = names
        .iter()
        .map(|name| format!("      - {name}\n"))
        .collect();
    format!("    {field}:\n{names}")
}

// The events of an install, and those of the deploy after it if one started.
#[derive(Debug)]
struct Run {
    install: Vec<PackageEvent>,
    deploy: Option<Vec<PackageEvent>>,
}

impl Run {
    async fn of(run: InstallThenDeploy, resolver: Option<Arc<dyn ConflictResolver>>) -> Self {
        let install = collect_events(run.install).await;
        let deploy = match run.deploy.start(resolver) {
            Some(stream) => Some(collect_events(stream).await),
            None => None,
        };
        Self { install, deploy }
    }

    fn installed(&self) -> &OperationResult {
        get_operation_result(&self.install).unwrap_or_else(|| panic!("no result: {self:?}"))
    }

    fn deploy_events(&self) -> &[PackageEvent] {
        self.deploy.as_deref().unwrap_or_default()
    }

    fn deployed(&self) -> Option<&OperationResult> {
        get_operation_result(self.deploy_events())
    }

    // The worse of the two results.
    fn outcome(&self) -> Outcome {
        self.deployed()
            .map_or(Outcome::Clean, OperationResult::outcome)
            .max(self.installed().outcome())
    }

    // Whether the deploy ended saying that no package of the run is installed.
    fn covered_nothing(&self) -> bool {
        matches!(
            self.deployed(),
            Some(OperationResult::Success(
                OperationSuccess::NoPackageToDeploy { .. }
            ))
        )
    }
}

fn outcome(run: &Run) -> Outcome {
    run.outcome()
}

// The deploy's (deployed, up to date, conflicts, refused, failed).
fn counts(run: &Run) -> (usize, usize, usize, usize, usize) {
    match run.deployed() {
        Some(OperationResult::Success(OperationSuccess::DotfilesDeployed {
            deployed_count,
            up_to_date_count,
            conflict_count,
            refused_count,
            failed_count,
            ..
        })) => (
            *deployed_count,
            *up_to_date_count,
            *conflict_count,
            *refused_count,
            *failed_count,
        ),
        other => panic!("the deploy must complete: {other:?}"),
    }
}

// What the deploy says it leaves out, which it says before any entry.
fn left_out_packages(run: &Run) -> &[LeftOut] {
    let place = |wanted: fn(&PackageEvent) -> bool| run.deploy_events().iter().position(wanted);
    let Some(said) = place(|event| matches!(event, PackageEvent::DotfilesLeftOut { .. })) else {
        return &[];
    };
    let first = place(|event| matches!(event, PackageEvent::DotfilesOfPackage { .. }));
    assert!(first.is_none_or(|first| said < first), "{run:?}");
    match &run.deploy_events()[said] {
        PackageEvent::DotfilesLeftOut { packages, .. } => packages,
        _ => unreachable!(),
    }
}

fn left_out(run: &Run) -> Vec<(&str, NotDeployedReason)> {
    left_out_packages(run)
        .iter()
        .map(|left| (left.package_name.as_str(), left.reason))
        .collect()
}

// Each package the deploy named, followed by the targets written under it.
fn deployed_under(run: &Run) -> Vec<(String, Vec<String>)> {
    let mut named: Vec<(String, Vec<String>)> = Vec::new();
    for event in run.deploy_events() {
        match event {
            PackageEvent::DotfilesOfPackage { package_name, .. } => {
                named.push((package_name.clone(), Vec::new()));
            }
            PackageEvent::DotfileDeployed { target, .. } => {
                let file = Path::new(target).file_name().unwrap().to_str().unwrap();
                named.last_mut().unwrap().1.push(file.to_string());
            }
            _ => {}
        }
    }
    named
}

fn warnings(run: &Run) -> Vec<String> {
    run.install
        .iter()
        .chain(run.deploy_events())
        .filter_map(warning_text)
        .collect()
}

fn canceled(events: &[PackageEvent]) -> Option<Cancellation> {
    events.iter().find_map(|event| match event {
        PackageEvent::Canceled { reason, .. } => Some(*reason),
        _ => None,
    })
}

// The run covers the package asked for, a dependency already installed, one it
// installs and a recommend, each under its own name, dependencies first. A
// package of no part in the run is left alone.
#[tokio::test]
async fn every_package_that_ends_installed_gets_its_files() {
    let machine = Machine::new();
    machine.missing(
        "app",
        &(list("dependencies", &["old", "new"]) + &list("recommends", &["extra"])),
    );
    machine.present("old", "");
    machine.missing("new", "");
    machine.missing("extra", "");
    machine.present("other", "");

    let run = machine.install("app").await;

    let under = |name: &str| (name.to_string(), vec![name.to_string()]);
    assert_eq!(
        deployed_under(&run),
        [under("old"), under("new"), under("app"), under("extra")]
    );
    assert_eq!(machine.deployed("app").as_deref(), Some("app"));
    assert_eq!(machine.deployed("other"), None);
    assert_eq!(left_out(&run), []);
    assert_eq!(outcome(&run), Outcome::Clean);
    assert!(matches!(
        run.installed(),
        OperationResult::Success(OperationSuccess::PackageInstalled { package_name, .. })
            if package_name == "app"
    ));
    // Each operation starts and completes once, as itself.
    for (sent, operation) in [
        (run.install.as_slice(), OperationType::PackageInstall),
        (run.deploy_events(), OperationType::DotfileDeploy),
    ] {
        let ends: Vec<_> = sent
            .iter()
            .filter_map(|event| match event {
                PackageEvent::Started { operation_info }
                | PackageEvent::Completed { operation_info, .. } => {
                    Some(operation_info.operation_type.to_string())
                }
                _ => None,
            })
            .collect();
        assert_eq!(ends, [operation.to_string(), operation.to_string()]);
    }
}

#[tokio::test]
async fn a_recommend_the_run_skips_is_neither_deployed_nor_named() {
    let machine = Machine::new();
    machine.missing("app", &list("recommends", &["extra"]));
    machine.missing("extra", "");

    let options = InstallOptions {
        skip_recommends: true,
    };
    let run = Run::of(machine.service().install("app", options).await, None).await;

    assert_eq!(machine.deployed("app").as_deref(), Some("app"));
    assert_eq!(machine.deployed("extra"), None);
    assert_eq!(left_out(&run), []);
}

// The dependency before the failure keeps its files, and the failed one and
// everything after it are named.
#[tokio::test]
async fn a_failed_install_still_deploys_what_installed_before_it() {
    let machine = Machine::new();
    machine.missing("app", &list("dependencies", &["first", "second"]));
    machine.missing("first", "");
    machine.broken("second", "");

    let run = machine.install("app").await;

    assert_eq!(machine.deployed("first").as_deref(), Some("first"));
    assert_eq!(machine.deployed("second"), None);
    assert_eq!(machine.deployed("app"), None);
    assert_eq!(
        left_out(&run),
        [
            ("app", NotDeployedReason::NotInstalled),
            ("second", NotDeployedReason::NotInstalled)
        ]
    );
    assert!(matches!(
        run.installed(),
        OperationResult::Failure(OperationFailure::CommandError(_))
    ));
    assert_eq!(counts(&run), (1, 0, 0, 0, 0));
    assert_eq!(outcome(&run), Outcome::Failed);
}

#[tokio::test]
async fn a_failed_recommend_is_named_and_leaves_the_run_clean() {
    let machine = Machine::new();
    machine.missing("app", &list("recommends", &["extra", "absent"]));
    machine.broken("extra", &list("dependencies", &["lib"]));
    machine.missing("lib", "");

    let run = machine.install("app").await;

    assert_eq!(machine.deployed("lib").as_deref(), Some("lib"));
    assert_eq!(left_out(&run), [("extra", NotDeployedReason::NotInstalled)]);
    assert_eq!(outcome(&run), Outcome::Clean);
}

// An install refused before it ran anything deploys nothing, not even a package
// that happens to be installed.
#[tokio::test]
async fn an_install_that_never_began_deploys_nothing() {
    let machine = Machine::new();
    machine.missing("app", &list("dependencies", &["old", "elsewhere"]));
    machine.present("old", "");
    std::fs::write(
        machine.packages().join("elsewhere.yml"),
        "name: elsewhere\nenvironments:\n  other:\n    install: 'true'\n",
    )
    .unwrap();

    let run = machine.install("app").await;

    assert!(run.covered_nothing(), "{run:?}");
    assert_eq!(machine.deployed("old"), None);
    // `elsewhere` has no dotfiles, so the install half alone speaks of it.
    assert_eq!(
        left_out(&run),
        [
            ("app", NotDeployedReason::NotInstalled),
            ("old", NotDeployedReason::NotInstalled)
        ]
    );
    assert_eq!(machine.log(), Vec::<String>::new());
    assert_eq!(outcome(&run), Outcome::Failed);

    let run = machine.install("nosuch").await;

    // With no spec read there is no package to speak of, and no deploy starts.
    assert!(run.deploy.is_none(), "{run:?}");
}

// A package whose dependencies cannot be resolved did not install, so its dotfiles
// are named as left out like those of any package that failed. A name no package has
// is not, even when a standalone dotfile spec has it.
#[tokio::test]
async fn a_package_with_a_missing_dependency_is_named_as_left_out() {
    let machine = Machine::new();
    machine.missing("app", &list("dependencies", &["nosuch"]));
    machine.standalone("nosuch");

    let run = machine.install("app").await;

    assert!(run.covered_nothing(), "{run:?}");
    assert_eq!(left_out(&run), [("app", NotDeployedReason::NotInstalled)]);
    assert_eq!(outcome(&run), Outcome::Failed);

    assert_eq!(left_out(&machine.install("nosuch").await), []);
}

// A package with a blank install command is installed only if its check says so, and
// that check runs before anything installs. One whose check did is found installed,
// also when another package then ends the graph before its turn: by a check that
// refuses the graph, or by an install that fails.
#[tokio::test]
async fn a_package_found_installed_is_deployed_however_its_graph_ends() {
    for (needs, bad_installs, order) in [
        ("dependencies", "", ["lib", "bad"]),
        ("recommends", "", ["lib", "bad"]),
        ("dependencies", "false", ["bad", "lib"]),
        ("recommends", "false", ["bad", "lib"]),
    ] {
        let machine = Machine::new();
        machine.spec("lib", "", Some("true"), "");
        machine.spec("bad", bad_installs, Some("false"), "");
        machine.missing("needy", &list("dependencies", &order));
        machine.missing("app", &list(needs, &["needy"]));

        let run = machine.install("app").await;

        let app_installs = needs == "recommends";
        let mut deployed = vec!["lib"];
        let mut left = vec!["bad", "needy"];
        if app_installs {
            deployed.insert(0, "app");
        } else {
            left.insert(0, "app");
        }
        let under = deployed_under(&run);
        let names: Vec<&str> = under.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, deployed, "{needs}");
        assert_eq!(machine.deployed("lib").as_deref(), Some("lib"));
        let left: Vec<_> = left
            .into_iter()
            .map(|name| (name, NotDeployedReason::NotInstalled))
            .collect();
        assert_eq!(left_out(&run), left, "{needs}");
        assert_eq!(run.installed().outcome() == Outcome::Clean, app_installs);
    }
}

// An install deploys package specs alone. When a package's spec goes away while it
// installs, a standalone dotfile spec of the same name is not deployed in its place:
// the package is reported, and the run fails.
#[tokio::test]
async fn a_standalone_spec_never_stands_in_for_a_package() {
    for standalone in [false, true] {
        let machine = Machine::new();
        machine.missing("app", &list("dependencies", &["lib"]));
        machine.spec(
            "lib",
            "rm lib.yml; touch lib.ok",
            Some("test -e lib.ok"),
            "",
        );
        if standalone {
            machine.standalone("lib");
        }

        let run = machine.install("app").await;

        assert_eq!(run.installed().outcome(), Outcome::Clean);
        assert_eq!(
            deployed_under(&run),
            [("app".to_string(), vec!["app".to_string()])]
        );
        assert_eq!(machine.deployed("standalone-lib"), None);
        assert_eq!(warnings(&run), ["No package named 'lib' was found"]);
        assert_eq!(counts(&run), (1, 0, 0, 1, 0));
        assert_eq!(outcome(&run), Outcome::Failed);
    }
}

// A package with nothing to deploy here is not named, whatever kept it out.
#[tokio::test]
async fn a_package_with_no_dotfiles_is_never_named_as_left_out() {
    let machine = Machine::new();
    machine.present("old", "");
    machine.spec_without_dotfiles("bad", "false", Some("false"), "");
    machine.spec_without_dotfiles(
        "needy",
        "true",
        Some("false"),
        &list("dependencies", &["bad"]),
    );
    machine.spec_without_dotfiles("unchecked", "true", None, "");
    // Its one dotfile belongs to another environment.
    machine.spec_without_dotfiles(
        "foreign",
        "true",
        None,
        "  other:\n    install: 'true'\n    dotfiles:\n      - source: old/conf\n        target: ~/x\n",
    );

    let run = machine.install_all(false).await;
    assert_eq!(left_out(&run), []);
    assert_eq!(outcome(&run), Outcome::Failed);
    assert_eq!(machine.deployed("old").as_deref(), Some("old"));

    let run = machine.install("needy").await;
    assert_eq!(left_out(&run), []);
    assert_eq!(outcome(&run), Outcome::Failed);
}

// A package outside the run keeps its target even where a deploy of it would
// write without asking, and no row speaks of it.
#[tokio::test]
async fn a_package_outside_the_run_is_never_touched() {
    let machine = Machine::new();
    machine.missing("app", &list("dependencies", &["lib"]));
    machine.missing("lib", "");
    machine.present("outside", "");
    machine.install("outside").await;
    machine.write_source("outside", "newer");

    let run = machine.install("app").await;

    let under = |name: &str| (name.to_string(), vec![name.to_string()]);
    assert_eq!(deployed_under(&run), [under("lib"), under("app")]);
    assert_eq!(machine.deployed("outside").as_deref(), Some("outside"));
    assert_eq!(counts(&run), (2, 0, 0, 0, 0));
    assert!(!format!("{run:?}").contains("outside"), "{run:?}");
}

// The four things a target can hold, each settled as `dotfiles deploy` without
// `--yes` settles it.
#[tokio::test]
async fn a_target_is_settled_as_a_deploy_without_yes_settles_it() {
    let machine = Machine::new();
    machine.present("app", &list("dependencies", &["same", "repo", "theirs"]));
    machine.present("same", "");
    machine.present("repo", "");
    machine.present("theirs", "");
    std::fs::write(machine.target("same"), "same").unwrap();
    // Deployed once, then changed in the repository alone.
    machine.install("repo").await;
    machine.write_source("repo", "newer");
    std::fs::write(machine.target("theirs"), "mine").unwrap();

    let run = machine.install("app").await;

    assert_eq!(machine.deployed("app").as_deref(), Some("app"));
    assert_eq!(machine.deployed("repo").as_deref(), Some("newer"));
    assert_eq!(machine.deployed("theirs").as_deref(), Some("mine"));
    assert_eq!(counts(&run), (2, 1, 1, 0, 0));
    assert_eq!(outcome(&run), Outcome::Clean);
}

#[tokio::test]
async fn the_resolver_is_asked_about_each_conflict_and_nothing_else() {
    let machine = Machine::new();
    machine.present("app", &list("dependencies", &["one", "two"]));
    machine.present("one", "");
    machine.present("two", "");
    std::fs::write(machine.target("one"), "mine").unwrap();
    std::fs::write(machine.target("two"), "mine").unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let resolver = |answer| {
        Some(Arc::new(Answering {
            answer,
            asked: Arc::clone(&asked),
        }) as Arc<dyn ConflictResolver>)
    };
    let run = async |answer| {
        let stream = machine
            .service()
            .install("app", InstallOptions::default())
            .await;
        Run::of(stream, resolver(answer)).await
    };

    run(ConflictResolution::Skip).await;
    assert_eq!(machine.deployed("one").as_deref(), Some("mine"));
    let targets = [machine.target("one"), machine.target("two")].map(|t| t.display().to_string());
    assert_eq!(*asked.lock().unwrap(), targets);

    run(ConflictResolution::Accept).await;
    assert_eq!(machine.deployed("one").as_deref(), Some("one"));
    assert_eq!(machine.deployed("two").as_deref(), Some("two"));
}

// A refused entry fails a run whose install succeeded.
#[tokio::test]
async fn a_refused_entry_fails_the_run() {
    let machine = Machine::new();
    machine.missing("app", "");
    std::fs::remove_file(machine.packages().join("app/conf")).unwrap();

    let run = machine.install("app").await;

    assert_eq!(run.installed().outcome(), Outcome::Clean);
    assert_eq!(counts(&run), (0, 0, 0, 1, 0));
    assert_eq!(outcome(&run), Outcome::Failed);
}

// What the scan found installed deploys first, though the names sort the other
// way.
#[tokio::test]
async fn a_bulk_run_deploys_what_was_installed_and_what_it_installed() {
    let machine = Machine::new();
    machine.present("old", "");
    machine.missing("fresh", "");
    machine.broken("bad", "");
    machine.missing("needy", &list("dependencies", &["bad"]));
    machine.spec("unchecked", "echo unchecked >> log", None, "");

    let run = machine.install_all(false).await;

    let names: Vec<String> = deployed_under(&run)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["fresh", "old"]);
    assert_eq!(
        left_out(&run),
        [
            ("bad", NotDeployedReason::NotInstalled),
            ("needy", NotDeployedReason::NotInstalled),
            ("unchecked", NotDeployedReason::NoCheckCommand)
        ]
    );
    assert_eq!(machine.deployed("unchecked"), None);
    assert_eq!(outcome(&run), Outcome::Failed);
}

// A dependency's dotfiles deploy before those of the package that needs it, also
// when the scan found both installed and met them in the order of their names, and
// when the package between them has none to deploy.
#[tokio::test]
async fn a_dependency_s_files_deploy_first_whatever_the_scan_s_order() {
    let machine = Machine::new();
    machine.present("app", &list("dependencies", &["Middle"]));
    machine.spec_without_dotfiles("middle", "true", None, &list("dependencies", &["zlib"]));
    machine.present("zlib", "");
    machine.present("other", "");

    let run = machine.install_all(false).await;

    let names: Vec<String> = deployed_under(&run)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["zlib", "app", "other"]);
}

// A package whose check gives no answer is left out under a reason of its own,
// and the gap keeps the run Found when nothing failed.
#[tokio::test]
async fn a_package_whose_check_gives_no_answer_is_named_apart() {
    let machine = Machine::new();
    machine.present("already", "");
    machine.spec("mute", "true", Some("mute-check"), "");
    let runner = FakeCommandRunner::new().succeeding("true", b"").erroring(
        "mute-check",
        selfie::commands::runner::CommandError::StdoutSpawn {
            command: "mute-check".to_string(),
        },
    );

    let run = Run::of(
        machine.service_running(runner).install_all(false).await,
        None,
    )
    .await;

    assert_eq!(left_out(&run), [("mute", NotDeployedReason::NoCheckAnswer)]);
    assert_eq!(machine.deployed("already").as_deref(), Some("already"));
    assert_eq!(machine.deployed("mute"), None);
    assert_eq!(outcome(&run), Outcome::Found);
}

// A package whose check gave no answer in the scan, and that another package
// needs, is named for what became of it in the run and not for its check too.
#[tokio::test]
async fn a_package_the_run_reached_is_not_named_for_its_check() {
    let machine = Machine::new();
    machine.spec(
        "app",
        "true",
        Some("app-check"),
        &list("dependencies", &["mute"]),
    );
    machine.spec("mute", "true", Some("mute-check"), "");
    let runner = FakeCommandRunner::new()
        .succeeding("true", b"")
        .failing("app-check", b"")
        .erroring(
            "mute-check",
            selfie::commands::runner::CommandError::StdoutSpawn {
                command: "mute-check".to_string(),
            },
        );

    let run = Run::of(
        machine.service_running(runner).install_all(false).await,
        None,
    )
    .await;

    assert_eq!(
        left_out(&run),
        [
            ("app", NotDeployedReason::NotInstalled),
            ("mute", NotDeployedReason::NotInstalled)
        ]
    );
}

// A package with no check command that another needs is installed by the run, so
// it gets its files and is not named.
#[tokio::test]
async fn an_unchecked_package_installed_as_a_dependency_is_deployed() {
    let machine = Machine::new();
    machine.missing("app", &list("dependencies", &["Unchecked"]));
    machine.spec("unchecked", "echo unchecked >> log", None, "");

    let run = machine.install_all(false).await;

    assert_eq!(machine.deployed("unchecked").as_deref(), Some("unchecked"));
    assert_eq!(left_out(&run), []);
    assert_eq!(outcome(&run), Outcome::Clean);
}

// What a package of the exit-path table does when the run reaches it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    // Not installed until its install command runs.
    Fresh,
    // Not installed, and its install command fails.
    Bad,
    // It has an install command and no check.
    Unchecked,
    // It has a check and no install command, and the check says it is installed.
    Found,
    // As `Found`, but the first run of its check gives no answer.
    FoundLater,
    // As `Found`, but its check says it is not installed.
    Absent,
    // It has neither command.
    Blank,
}

fn write_kind(
    machine: &Machine,
    runner: FakeCommandRunner,
    name: &str,
    kind: Kind,
    fields: &str,
) -> FakeCommandRunner {
    let install = format!("install-{name}");
    let check = format!("check-{name}");
    let has_install = matches!(kind, Kind::Fresh | Kind::Bad | Kind::Unchecked);
    let has_check = !matches!(kind, Kind::Unchecked | Kind::Blank);
    machine.spec(
        name,
        if has_install { &install } else { "" },
        has_check.then_some(check.as_str()),
        fields,
    );
    match kind {
        Kind::Fresh => runner
            .succeeding(&install, b"")
            .succeeding(&check, b"")
            .failing_until(&check, &install),
        Kind::Bad => runner.failing(&install, b"").failing(&check, b""),
        Kind::Unchecked => runner.succeeding(&install, b""),
        Kind::Found => runner.succeeding(&check, b""),
        Kind::FoundLater => runner
            .succeeding(&check, b"")
            .erroring_once(&check, no_answer(&check)),
        Kind::Absent => runner.failing(&check, b""),
        Kind::Blank => runner,
    }
}

fn no_answer(command: &str) -> selfie::commands::runner::CommandError {
    selfie::commands::runner::CommandError::StdoutSpawn {
        command: command.to_string(),
    }
}

#[derive(Clone, Copy, Debug)]
enum Asked {
    App,
    All,
    DryRunOfAll,
}

// Every way a run can end, and what each knows of the packages it met: `deployed`
// ended it installed, and `left` did not. `app` needs `needs` in that order, and a
// `nosuch` among them has no spec.
//
// A run of every package takes them in the order of their names, so a package that
// has to fail while `app` is being installed sorts after it.
#[tokio::test]
async fn however_a_run_ends_it_accounts_for_every_package_it_met() {
    use Asked::{All, App, DryRunOfAll};
    use Kind::{Absent, Bad, Blank, Found, FoundLater, Fresh, Unchecked};
    use NotDeployedReason::{NoCheckCommand, NotInstalled};

    struct Exit {
        path: &'static str,
        asked: Asked,
        needs: &'static [(&'static str, Kind)],
        // Whether `app` recommends a package that needs `needs`, and needs none itself.
        recommended: bool,
        deployed: &'static [&'static str],
        left: &'static [(&'static str, NotDeployedReason)],
    }
    let exit = |path, asked, needs, deployed, left| Exit {
        path,
        asked,
        needs,
        recommended: false,
        deployed,
        left,
    };
    let recommended = |path, needs, deployed, left| Exit {
        recommended: true,
        ..exit(path, App, needs, deployed, left)
    };
    let exits = [
        exit(
            "success",
            App,
            &[("lib", Fresh), ("old", Found)],
            &["lib", "old", "app"],
            &[],
        ),
        exit(
            "resolution",
            App,
            &[("lib", Fresh), ("nosuch", Blank), ("late", Fresh)],
            &[],
            &[("app", NotInstalled), ("lib", NotInstalled)],
        ),
        exit(
            "refusal before any check",
            App,
            &[("old", Found), ("blank", Blank)],
            &[],
            &[
                ("app", NotInstalled),
                ("blank", NotInstalled),
                ("old", NotInstalled),
            ],
        ),
        exit(
            "preflight",
            App,
            &[("old", Found), ("gone", Absent), ("late", Fresh)],
            &["old"],
            &[
                ("app", NotInstalled),
                ("gone", NotInstalled),
                ("late", NotInstalled),
            ],
        ),
        exit(
            "install",
            App,
            &[
                ("lib", Fresh),
                ("bad", Bad),
                ("old", Found),
                ("late", Fresh),
            ],
            &["lib", "old"],
            &[
                ("app", NotInstalled),
                ("bad", NotInstalled),
                ("late", NotInstalled),
            ],
        ),
        recommended(
            "a recommend's resolution",
            &[("lib", Fresh), ("nosuch", Blank)],
            &["app"],
            &[("extra", NotInstalled), ("lib", NotInstalled)],
        ),
        recommended(
            "a recommend's preflight",
            &[("old", Found), ("gone", Absent)],
            &["app", "old"],
            &[("extra", NotInstalled), ("gone", NotInstalled)],
        ),
        recommended(
            "a recommend's install",
            &[("lib", Fresh), ("bad", Bad)],
            &["app", "lib"],
            &[("bad", NotInstalled), ("extra", NotInstalled)],
        ),
        exit(
            "success",
            All,
            &[("lib", Fresh), ("old", Found)],
            &["lib", "old", "app"],
            &[],
        ),
        // What only its check left out keeps that reason when nothing better was
        // learned of it.
        exit(
            "resolution",
            All,
            &[("free", Unchecked), ("nosuch", Blank), ("late", Fresh)],
            &["late"],
            &[("app", NotInstalled), ("free", NoCheckCommand)],
        ),
        exit(
            "refusal before any check",
            All,
            &[("old", Found), ("blank", Blank)],
            &["old"],
            &[("app", NotInstalled), ("blank", NotInstalled)],
        ),
        exit(
            "preflight",
            All,
            &[("later", FoundLater), ("gone", Absent), ("late", Fresh)],
            &["late", "later"],
            &[("app", NotInstalled), ("gone", NotInstalled)],
        ),
        exit(
            "install",
            All,
            &[("free", Unchecked), ("bad", Bad), ("late", Unchecked)],
            &["free"],
            &[
                ("app", NotInstalled),
                ("bad", NotInstalled),
                ("late", NoCheckCommand),
            ],
        ),
        exit(
            "resolution",
            DryRunOfAll,
            &[("free", Unchecked), ("nosuch", Blank)],
            &[],
            &[("app", NotInstalled), ("free", NoCheckCommand)],
        ),
        exit(
            "refusal",
            DryRunOfAll,
            &[("lib", Fresh), ("old", Found), ("gone", Absent)],
            &["lib", "old"],
            &[("app", NotInstalled), ("gone", NotInstalled)],
        ),
    ];

    for exit in exits {
        let what = format!("{} of {:?}", exit.path, exit.asked);
        let machine = Machine::new();
        let mut runner = FakeCommandRunner::new();
        for (name, kind) in exit.needs {
            if *name != "nosuch" {
                runner = write_kind(&machine, runner, name, *kind, "");
            }
        }
        let names: Vec<&str> = exit.needs.iter().map(|(name, _)| *name).collect();
        let mut fields = list("dependencies", &names);
        if exit.recommended {
            runner = write_kind(&machine, runner, "extra", Fresh, &fields);
            fields = list("recommends", &["extra"]);
        }
        runner = write_kind(&machine, runner, "app", Fresh, &fields);

        let run = run_asked(&machine, runner, exit.asked).await;

        let deployed: Vec<String> = deployed_under(&run)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(deployed, exit.deployed, "{what}");
        assert_eq!(left_out(&run), exit.left, "{what}");
        assert_eq!(run.covered_nothing(), deployed.is_empty(), "{what}");
    }

    // A canceled run accounts for nothing: it deploys nothing and has no result.
    for asked in [App, All] {
        for command in ["check-old", "install-lib", "install-app"] {
            let machine = Machine::new();
            let mut runner = FakeCommandRunner::new();
            runner = write_kind(&machine, runner, "old", Found, "");
            runner = write_kind(&machine, runner, "lib", Fresh, "");
            let fields = list("dependencies", &["old", "lib"]);
            runner = write_kind(&machine, runner, "app", Fresh, &fields);
            runner = runner.canceling(command, &machine.token);

            let run = run_asked(&machine, runner, asked).await;

            let what = format!("{asked:?} canceled at {command}");
            assert_eq!(
                canceled(&run.install),
                Some(Cancellation::Operation),
                "{what}"
            );
            assert!(get_operation_result(&run.install).is_none(), "{what}");
            assert!(run.deploy.is_none(), "{what}");
        }
    }
}

async fn run_asked(machine: &Machine, runner: FakeCommandRunner, asked: Asked) -> Run {
    let service = machine.service_running(runner);
    let run = match asked {
        Asked::App => service.install("app", InstallOptions::default()).await,
        Asked::All => service.install_all(false).await,
        Asked::DryRunOfAll => service.install_all(true).await,
    };
    Run::of(run, None).await
}

// A package whose check the scan got no answer from, and that a later check found
// installed, is deployed, and neither result says its check gave no answer.
#[tokio::test]
async fn a_later_answer_replaces_a_scan_that_got_none() {
    let machine = Machine::new();
    let mut runner = FakeCommandRunner::new();
    runner = write_kind(&machine, runner, "mute", Kind::FoundLater, "");
    runner = write_kind(&machine, runner, "gone", Kind::Absent, "");
    let fields = list("dependencies", &["mute", "gone"]);
    runner = write_kind(&machine, runner, "app", Kind::Fresh, &fields);

    let run = run_asked(&machine, runner, Asked::All).await;

    assert_eq!(machine.deployed("mute").as_deref(), Some("mute"));
    let OperationResult::Success(OperationSuccess::AllPackagesInstalled { gaps, failed, .. }) =
        run.installed()
    else {
        panic!("{run:?}");
    };
    assert!(gaps.is_empty(), "{gaps:?}");
    assert_eq!(failed, &["gone"]);
}

// A run of every package installs no recommends, and its events say so, so a command
// to install one package of the run leaves them out too.
#[tokio::test]
async fn a_run_of_every_package_says_it_skips_recommends() {
    let machine = Machine::new();
    machine.spec("free", "echo free >> log", None, "");
    machine.missing("app", &list("recommends", &["free"]));

    let run = machine.install_all(false).await;

    assert_eq!(machine.log(), ["app"]);
    let info = run
        .install
        .iter()
        .find_map(|event| match event {
            PackageEvent::BulkInstallOutcome { operation_info, .. } => Some(operation_info),
            _ => None,
        })
        .unwrap();
    let mut one = info.clone();
    one.package_name = "app".to_string();
    let command = |info| {
        SuggestedCommand::for_operation(&GlobalOptions::default(), info)
            .unwrap()
            .to_string()
    };
    assert_eq!(
        command(&one),
        "selfie package install --no-recommends --deploy-dotfiles app"
    );
    // The two flags do not go together, and the run needs no second one.
    assert_eq!(
        command(info),
        "selfie package install --deploy-dotfiles --all"
    );
}

// A run of every package that read a spec says what it deployed, also when none has an
// entry for this environment. With no spec to read, no deploy starts.
#[tokio::test]
async fn a_run_that_read_a_spec_for_another_environment_still_says_what_it_deployed() {
    let machine = Machine::new();
    assert!(machine.install_all(false).await.deploy.is_none());

    std::fs::write(
        machine.packages().join("elsewhere.yml"),
        "name: elsewhere\nenvironments:\n  other:\n    install: 'true'\n",
    )
    .unwrap();
    for dry_run in [false, true] {
        let run = machine.install_all(dry_run).await;
        assert!(run.covered_nothing(), "{run:?}");
        assert_eq!(outcome(&run), Outcome::Clean);
    }
}

// `tool` is found installed for `first`, which the check of `gone` then refuses. The
// check for `second` finds it missing, and that later answer stands: its dotfiles are
// not deployed. A run of every package does not check it again for `third`, while an
// install of one package tries a failed package again for each that needs it.
#[tokio::test]
async fn a_later_check_that_finds_a_package_missing_stands() {
    // `found` is the run of the check that finds it. The scan of a run of every
    // package makes the first.
    for (all, found, checked) in [(true, 2, 3), (false, 1, 3)] {
        let machine = Machine::new();
        let check = format!("echo run >> checks; test $(wc -l < checks) -eq {found}");
        machine.spec("tool", "", Some(&check), "");
        machine.spec("gone", "", Some("false"), "");
        machine.missing("first", &list("dependencies", &["tool", "gone"]));
        machine.missing("second", &list("dependencies", &["tool"]));
        machine.missing("third", &list("dependencies", &["tool"]));
        let run = if all {
            machine.install_all(false).await
        } else {
            let recommends = list("recommends", &["first", "second", "third"]);
            machine.missing("app", &recommends);
            machine.install("app").await
        };

        assert_eq!(machine.deployed("tool"), None, "{all}: {run:?}");
        assert_eq!(
            left_out(&run),
            ["first", "gone", "second", "third", "tool"]
                .map(|name| (name, NotDeployedReason::NotInstalled)),
            "{all}"
        );
        let checks = lines(&machine.packages().join("checks"));
        assert_eq!(checks.len(), checked, "{all}");
    }
}

// A check that finds a package installed is not undone by a later one that gives no
// answer: its files are deployed, although what needs it then fails.
#[tokio::test]
async fn a_later_check_that_gives_no_answer_replaces_nothing() {
    // `kind` is what the checks before the last one say. The scan of a run of every
    // package makes the first.
    for (asked, kind, answered) in [
        (Asked::All, Kind::FoundLater, 2),
        (Asked::App, Kind::Found, 1),
    ] {
        let machine = Machine::new();
        let mut runner = FakeCommandRunner::new();
        runner = write_kind(&machine, runner, "tool", kind, "");
        runner = write_kind(&machine, runner, "gone", Kind::Absent, "");
        for (name, needs) in [
            ("first", &["tool", "gone"][..]),
            ("second", &["tool"]),
            ("third", &["tool"]),
        ] {
            let fields = list("dependencies", needs);
            runner = write_kind(&machine, runner, name, Kind::Fresh, &fields);
        }
        if let Asked::App = asked {
            let fields = list("recommends", &["first", "second", "third"]);
            runner = write_kind(&machine, runner, "app", Kind::Fresh, &fields);
        }
        runner = runner.erroring_after("check-tool", answered, no_answer("check-tool"));

        let run = run_asked(&machine, runner.clone(), asked).await;

        assert_eq!(
            machine.deployed("tool").as_deref(),
            Some("tool"),
            "{asked:?}: {run:?}"
        );
        assert_eq!(
            left_out(&run),
            ["first", "gone", "second", "third"]
                .map(|name| (name, NotDeployedReason::NotInstalled)),
            "{asked:?}"
        );
        // A run of every package does not try a package again once it has failed.
        let calls = runner.calls();
        let checks = calls.iter().filter(|(ran, _)| ran == "check-tool");
        assert_eq!(checks.count(), 3, "{asked:?}");
    }
}

// With the specs unreadable the run cannot tell which packages have dotfiles, so the
// deploy fails, whether or not a package ended the run installed.
#[tokio::test]
async fn specs_the_deploy_cannot_read_fail_the_run() {
    for kind in [Kind::Fresh, Kind::Unchecked] {
        let machine = Machine::new();
        let runner = write_kind(&machine, FakeCommandRunner::new(), "app", kind, "");

        let service = machine.service_reading(runner, Listing::Fails);
        let run = Run::of(service.install_all(false).await, None).await;

        assert_eq!(run.installed().outcome(), Outcome::Clean, "{kind:?}");
        assert!(
            matches!(
                run.deployed(),
                Some(OperationResult::Failure(OperationFailure::PackageList(_)))
            ),
            "{kind:?}: {run:?}"
        );
        assert_eq!(left_out(&run), [], "{kind:?}");
        assert_eq!(outcome(&run), Outcome::Failed, "{kind:?}");
    }
}

#[tokio::test]
async fn a_dry_run_previews_both_and_writes_nothing() {
    let machine = Machine::new();
    machine.present("already", "");
    machine.missing("fresh", "");
    std::fs::write(machine.target("already"), "mine").unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let resolver = Arc::new(Answering {
        answer: ConflictResolution::Accept,
        asked: Arc::clone(&asked),
    });

    let run = Run::of(machine.service().install_all(true).await, Some(resolver)).await;

    assert!(matches!(
        run.deployed(),
        Some(OperationResult::Success(
            OperationSuccess::DotfilesDeployed {
                dry_run: Some(DryRunCounts {
                    would_deploy: 1,
                    ..
                }),
                conflict_count: 1,
                ..
            }
        ))
    ));
    assert!(matches!(
        run.installed(),
        OperationResult::Success(OperationSuccess::AllPackagesInstalled { dry_run: true, installed, .. })
            if installed == &["fresh"]
    ));
    assert_eq!(machine.log(), Vec::<String>::new());
    assert_eq!(machine.deployed("fresh"), None);
    assert_eq!(machine.deployed("already").as_deref(), Some("mine"));
    assert!(asked.lock().unwrap().is_empty());
    assert_eq!(
        std::fs::read_dir(machine.temp.path().join("state"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn under_sudo_nothing_installs() {
    let mut machine = Machine::new();
    machine.missing("app", "");
    machine.sudo_policy = SudoPolicy::new(RunningAs(Elevation::Sudo));

    for run in [
        machine.install("app").await,
        machine.install_all(false).await,
        machine.install_all(true).await,
    ] {
        assert!(matches!(
            run.installed(),
            OperationResult::Failure(OperationFailure::Privilege(_))
        ));
        assert!(run.deploy.is_none(), "{run:?}");
    }
    assert_eq!(machine.log(), Vec::<String>::new());
    assert_eq!(machine.deployed("app"), None);

    machine.sudo_policy = machine.sudo_policy.allowing_sudo();
    machine.install("app").await;
    assert_eq!(machine.deployed("app").as_deref(), Some("app"));
}

// A cancel that came first is what ends the run, as it ends a plain install.
#[tokio::test]
async fn a_cancel_before_the_start_comes_before_the_sudo_refusal() {
    let mut machine = Machine::new();
    machine.missing("app", "");
    machine.sudo_policy = SudoPolicy::new(RunningAs(Elevation::Sudo));
    machine.token.cancel();

    let run = machine.install("app").await;
    let plain = machine
        .package_service(shell())
        .install("app", InstallOptions::default())
        .await;

    for events in [run.install, collect_events(plain).await] {
        assert_eq!(canceled(&events), Some(Cancellation::BeforeStart));
        assert_eq!(events.len(), 1, "{events:?}");
    }
    assert!(run.deploy.is_none());
}

#[tokio::test]
async fn a_cancel_during_the_install_deploys_nothing() {
    let machine = Machine::new();
    machine.spec(
        "app",
        "install-app",
        None,
        &list("dependencies", &["first"]),
    );
    machine.spec("first", "install-first", None, "");
    let runner = FakeCommandRunner::new()
        .succeeding("install-first", b"")
        .succeeding("install-app", b"")
        .canceling("install-app", &machine.token);

    let run = Run::of(
        machine
            .service_running(runner)
            .install("app", InstallOptions::default())
            .await,
        None,
    )
    .await;

    assert_eq!(canceled(&run.install), Some(Cancellation::Operation));
    assert!(get_operation_result(&run.install).is_none());
    assert!(run.deploy.is_none(), "{run:?}");
    assert_eq!(machine.deployed("first"), None);
}

// No package is there to deploy, so no entry is there to notice the cancel.
#[tokio::test]
async fn a_cancel_while_the_specs_are_read_ends_the_deploy_canceled() {
    let machine = Machine::new();
    machine.spec("unchecked", "true", None, "");

    let service = machine.service_reading(shell(), Listing::Cancels(machine.token.clone()));
    let run = Run::of(service.install_all(false).await, None).await;

    assert_eq!(canceled(run.deploy_events()), Some(Cancellation::Deploy));
    assert!(run.deployed().is_none(), "{run:?}");
    assert_eq!(left_out(&run), []);
    assert_eq!(run.installed().outcome(), Outcome::Clean);
}

// A cancel that comes once the install has ended stops the deploy, and the install
// keeps its result.
#[tokio::test]
async fn a_cancel_between_the_two_stops_the_deploy_alone() {
    let machine = Machine::new();
    machine.missing("app", "");

    let run = machine
        .service()
        .install("app", InstallOptions::default())
        .await;
    let install = collect_events(run.install).await;
    machine.token.cancel();
    let deploy = collect_events(run.deploy.start(None).unwrap()).await;

    assert_eq!(
        get_operation_result(&install).unwrap().outcome(),
        Outcome::Clean
    );
    assert_eq!(canceled(&deploy), Some(Cancellation::Deploy));
    assert_eq!(machine.log(), ["app"]);
    assert_eq!(machine.deployed("app"), None);
}

// The step is ready as soon as the install's result arrives, for a consumer that
// reads no further.
#[tokio::test]
async fn a_step_is_ready_once_the_result_arrives() {
    let machine = Machine::new();
    machine.missing("app", "");

    let mut run = machine
        .service()
        .install("app", InstallOptions::default())
        .await;
    while let Some(event) = run.install.next().await {
        if matches!(event, PackageEvent::Completed { .. }) {
            break;
        }
    }
    collect_events(run.deploy.start(None).unwrap()).await;

    assert_eq!(machine.deployed("app").as_deref(), Some("app"));
}

// Nothing deploys from a step started before the install has ended.
#[tokio::test]
async fn a_step_started_too_early_deploys_nothing() {
    let machine = Machine::new();
    machine.missing("app", "");

    let run = machine
        .service()
        .install("app", InstallOptions::default())
        .await;

    assert!(run.deploy.start(None).is_none());
    assert_eq!(
        get_operation_result(&collect_events(run.install).await)
            .unwrap()
            .outcome(),
        Outcome::Clean
    );
    assert_eq!(machine.deployed("app"), None);
}

// What an event says apart from what differs between any two runs: when it was
// sent, the ids, and where the machine is. The context says that a deploy follows.
fn said(events: &[PackageEvent], machine: &Machine) -> Vec<String> {
    events
        .iter()
        .map(|event| {
            let text = format!("{event:?}").replace(machine.temp.path().to_str().unwrap(), "");
            let mut said = String::new();
            let mut rest = text.as_str();
            while let Some((before, after)) = rest.split_once("OperationInfo {") {
                said.push_str(before);
                let mut depth = 1;
                let end = after
                    .find(|c| {
                        depth += i32::from(c == '{') - i32::from(c == '}');
                        depth == 0
                    })
                    .unwrap();
                rest = &after[end + 1..];
            }
            said.push_str(rest);
            let mut parts = said.split("StepId(");
            let first = parts.next().unwrap().to_string();
            parts.fold(first, |said, part| {
                said + part.trim_start_matches(|c: char| c.is_ascii_digit())
            })
        })
        .collect()
}

// The install says event for event what the same install without a deploy says,
// however it ends.
#[tokio::test]
async fn an_install_says_the_same_whether_or_not_a_deploy_follows() {
    use Kind::{Bad, Found, Fresh};
    for asked in [Asked::App, Asked::All, Asked::DryRunOfAll] {
        for kind in [Fresh, Found, Bad] {
            let set_up = || {
                let machine = Machine::new();
                let runner = write_kind(&machine, FakeCommandRunner::new(), "lib", kind, "");
                let needs = list("dependencies", &["lib"]);
                let runner = write_kind(&machine, runner, "app", Fresh, &needs);
                (machine, runner)
            };

            let (machine, runner) = set_up();
            let followed = said(&run_asked(&machine, runner, asked).await.install, &machine);

            let (machine, runner) = set_up();
            let plain = machine.package_service(runner);
            let stream = match asked {
                Asked::App => plain.install("app", InstallOptions::default()).await,
                Asked::All => plain.install_all(false).await,
                Asked::DryRunOfAll => plain.install_all(true).await,
            };
            let alone = said(&collect_events(stream).await, &machine);

            assert!(alone.len() > 3, "{alone:?}");
            assert_eq!(followed, alone, "{asked:?} {kind:?}");
        }
    }
}

// Each package left out comes with a command that deploys its dotfiles. One that is
// not installed has the run itself, with the options it was given and without a dry
// run's flag.
#[tokio::test]
async fn a_package_left_out_comes_with_a_command_that_deploys_it() {
    let machine = Machine::new();
    machine.missing("app", &list("dependencies", &["bad"]));
    machine.broken("bad", "");
    machine.spec("unchecked", "true", None, "");
    let commands = |run: &Run| -> Vec<(String, String)> {
        left_out_packages(run)
            .iter()
            .map(|left| {
                let command = left.command.as_ref().expect("every name fits a word");
                (left.package_name.clone(), command.to_string())
            })
            .collect()
    };
    let same = |command: &str| ["app", "bad"].map(|name| (name.to_string(), command.to_string()));

    let options = InstallOptions {
        skip_recommends: true,
    };
    let run = Run::of(machine.service().install("app", options).await, None).await;
    assert_eq!(
        commands(&run),
        same("selfie package install --no-recommends --deploy-dotfiles app")
    );

    // Blank, so that a dry run finds it cannot be installed either.
    machine.spec("bad", "", None, "");
    let [app, bad] = same("selfie package install --deploy-dotfiles --all");
    let unchecked = ("unchecked", "selfie dotfiles deploy unchecked");
    let unchecked = (unchecked.0.to_string(), unchecked.1.to_string());
    let expected = [app, bad, unchecked];
    for dry_run in [false, true] {
        let run = machine.install_all(dry_run).await;
        assert_eq!(commands(&run), expected, "dry run: {dry_run}");
    }
}

// Writes a package whose one dotfile holds what `command` prints.
fn provider_spec(machine: &Machine, name: &str, command: &str) {
    std::fs::write(
        machine.packages().join(format!("{name}.yml")),
        format!(
            "name: {name}\nenvironments:\n  test:\n    install: 'install-{name}'\n\
             dotfiles:\n  - command: '{command}'\n    target: {}\n",
            machine.target(name).display()
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn a_cancel_during_the_deploy_leaves_the_install_its_result() {
    let machine = Machine::new();
    provider_spec(&machine, "app", "vault read app");
    let runner = FakeCommandRunner::new()
        .succeeding("install-app", b"")
        .succeeding("vault read app", b"secret")
        .canceling("vault read app", &machine.token);

    let run = Run::of(
        machine
            .service_running(runner)
            .install("app", InstallOptions::default())
            .await,
        None,
    )
    .await;

    assert_eq!(canceled(run.deploy_events()), Some(Cancellation::Deploy));
    assert_eq!(run.installed().outcome(), Outcome::Clean);
}

// The packages deploy in one run, so a provider program that failed for one is
// not run again for the next.
#[tokio::test]
async fn a_failed_provider_program_is_not_run_for_the_next_package() {
    let machine = Machine::new();
    provider_spec(&machine, "lib", "vault read lib");
    provider_spec(&machine, "app", "vault read app");
    let file = machine.packages().join("app.yml");
    let spec = std::fs::read_to_string(&file).unwrap();
    std::fs::write(
        &file,
        spec.replace("dotfiles:", &(list("dependencies", &["lib"]) + "dotfiles:")),
    )
    .unwrap();
    let runner = FakeCommandRunner::new()
        .succeeding("install-lib", b"")
        .succeeding("install-app", b"")
        .failing("vault read lib", b"locked")
        .succeeding("vault read app", b"secret");

    let run = Run::of(
        machine
            .service_running(runner.clone())
            .install("app", InstallOptions::default())
            .await,
        None,
    )
    .await;

    assert_eq!(counts(&run), (0, 0, 0, 1, 1));
    assert!(
        !runner
            .calls()
            .iter()
            .any(|(command, _)| command == "vault read app"),
        "{:?}",
        runner.calls()
    );
}

#[tokio::test]
async fn stop_on_error_stops_the_deploy_for_every_package() {
    let mut machine = Machine::new();
    machine.stop_on_error = true;
    machine.missing("app", &list("dependencies", &["lib"]));
    machine.missing("lib", "");
    std::fs::remove_file(machine.packages().join("lib/conf")).unwrap();

    let run = machine.install("app").await;

    assert!(matches!(
        run.deployed(),
        Some(OperationResult::Failure(OperationFailure::Stopped(_)))
    ));
    assert_eq!(run.installed().outcome(), Outcome::Clean);
    assert_eq!(machine.deployed("app"), None);
    assert_eq!(outcome(&run), Outcome::Failed);
}

// A dependency two specs spell differently is one package, deployed once.
#[tokio::test]
async fn two_spellings_of_a_package_deploy_once() {
    let machine = Machine::new();
    machine.missing(
        "app",
        &(list("dependencies", &["Lib"]) + &list("recommends", &["lib"])),
    );
    machine.missing("lib", "");

    let run = machine.install("app").await;

    assert_eq!(counts(&run), (2, 0, 0, 0, 0));
    let names: Vec<String> = deployed_under(&run)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["lib", "app"]);
}

// Having nothing to deploy is said once, and only when no package in the run has
// a dotfile.
#[tokio::test]
async fn a_run_with_no_dotfiles_says_so_once() {
    let machine = Machine::new();
    machine.spec_without_dotfiles("lib", "true", None, "");
    machine.spec_without_dotfiles("plain", "true", None, &list("dependencies", &["lib"]));
    machine.spec("app", "true", None, &list("dependencies", &["lib"]));

    assert_eq!(
        warnings(&machine.install("plain").await),
        ["No package in this run has dotfiles for environment 'test'; nothing to deploy"]
    );
    assert_eq!(
        warnings(&machine.install("app").await),
        Vec::<String>::new()
    );
}

// A record is judged for orphans only when its package is part of the run.
#[tokio::test]
async fn orphans_are_judged_for_the_runs_packages_alone() {
    let machine = Machine::new();
    machine.present("app", &list("dependencies", &["lib"]));
    machine.present("lib", "");
    machine.present("other", "");
    machine.install_all(false).await;
    // `lib` and `other` each stop deploying the target they had.
    for name in ["lib", "other"] {
        let file = machine.packages().join(format!("{name}.yml"));
        let spec = std::fs::read_to_string(&file).unwrap();
        let moved = machine.target(&format!("{name}-moved"));
        std::fs::write(
            &file,
            spec.replace(
                &machine.target(name).display().to_string(),
                &moved.display().to_string(),
            ),
        )
        .unwrap();
    }

    let run = machine.install("app").await;

    let orphans: Vec<&str> = run
        .deploy_events()
        .iter()
        .filter_map(|event| match event {
            PackageEvent::DotfileOrphaned { package, .. } => package.as_deref(),
            _ => None,
        })
        .collect();
    assert_eq!(orphans, ["lib"]);
}
