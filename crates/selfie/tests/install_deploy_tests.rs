// An install that also deploys dotfiles: which packages' files it deploys, which
// it names as left out, and what each half's ending makes of the run.
//
// Install and check commands only touch files under the test's own directory.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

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
    install_deploy::{InstallDeployService, InstallDeployServiceImpl},
    package::{
        GetPackage, InstallOptions, Package, SpecOrigin,
        event::{
            Cancellation, DryRunCounts, InstallAndDeploy, NotDeployedReason, OperationFailure,
            OperationResult, OperationSuccess, Outcome, PackageEvent,
        },
        port::{
            Created, ListPackagesOutput, PackageListError, PackageParseError, PackageRepoError,
            PackageRepository, ReferencedFileError,
        },
        repository::YamlPackageRepository,
        service::PackageServiceImpl,
    },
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

    fn service_running<CR>(&self, runner: CR) -> impl InstallDeployService + use<CR>
    where
        CR: CommandRunner + Clone + std::fmt::Debug + 'static,
    {
        self.service_reading(runner, Listing::Succeeds)
    }

    // A service whose deploy half gets `listing` when it lists the specs.
    fn service_reading<CR>(
        &self,
        runner: CR,
        listing: Listing,
    ) -> impl InstallDeployService + use<CR>
    where
        CR: CommandRunner + Clone + std::fmt::Debug + 'static,
    {
        let config = self.config();
        let packages = |listing| Specs {
            inner: YamlPackageRepository::new(
                RealFileSystem,
                config.package_directory().clone(),
                SpecOrigin::PackageDirectory,
            ),
            listing,
        };
        let dotfiles = |listing| Specs {
            inner: YamlPackageRepository::new(
                RealFileSystem,
                config.dotfiles_directory(),
                SpecOrigin::DotfilesDirectory,
            ),
            listing,
        };
        InstallDeployServiceImpl::new(
            PackageServiceImpl::new(
                packages(Listing::Succeeds),
                dotfiles(Listing::Succeeds),
                runner.clone(),
                test_common::isolated_git_adapter(),
                config.clone(),
                self.token.clone(),
            ),
            DotfileServiceImpl::new(
                packages(listing),
                dotfiles(Listing::Succeeds),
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

    async fn install(&self, name: &str) -> Vec<PackageEvent> {
        collect_events(
            self.service()
                .install(name, InstallOptions::default(), None)
                .await,
        )
        .await
    }

    async fn install_all(&self, dry_run: bool) -> Vec<PackageEvent> {
        collect_events(self.service().install_all(dry_run, None).await).await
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

fn both(events: &[PackageEvent]) -> &InstallAndDeploy {
    match get_operation_result(events) {
        Some(OperationResult::InstallAndDeploy(both)) => both,
        other => panic!("the run must complete with both halves: {other:?}\n{events:?}"),
    }
}

fn outcome(events: &[PackageEvent]) -> Outcome {
    get_operation_result(events).unwrap().outcome()
}

// The deploy half's (deployed, up to date, conflicts, refused, failed).
fn counts(events: &[PackageEvent]) -> (usize, usize, usize, usize, usize) {
    match &both(events).deploy {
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

fn left_out(events: &[PackageEvent]) -> Vec<(&str, NotDeployedReason)> {
    both(events)
        .not_deployed
        .iter()
        .map(|left| (left.package_name.as_str(), left.reason))
        .collect()
}

// Each package the deploy half named, followed by the targets written under it.
fn deployed_under(events: &[PackageEvent]) -> Vec<(String, Vec<String>)> {
    let mut named: Vec<(String, Vec<String>)> = Vec::new();
    for event in events {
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

fn warnings(events: &[PackageEvent]) -> Vec<String> {
    events.iter().filter_map(warning_text).collect()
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

    let events = machine.install("app").await;

    let under = |name: &str| (name.to_string(), vec![name.to_string()]);
    assert_eq!(
        deployed_under(&events),
        [under("old"), under("new"), under("app"), under("extra")]
    );
    assert_eq!(machine.deployed("app").as_deref(), Some("app"));
    assert_eq!(machine.deployed("other"), None);
    assert_eq!(left_out(&events), []);
    assert_eq!(outcome(&events), Outcome::Clean);
    assert!(matches!(
        &both(&events).install,
        OperationResult::Success(OperationSuccess::PackageInstalled { package_name, .. })
            if package_name == "app"
    ));
    let count = |wanted: fn(&PackageEvent) -> bool| events.iter().filter(|e| wanted(e)).count();
    assert_eq!(count(|e| matches!(e, PackageEvent::Started { .. })), 1);
    assert_eq!(count(|e| matches!(e, PackageEvent::Completed { .. })), 1);
}

#[tokio::test]
async fn a_recommend_the_run_skips_is_neither_deployed_nor_named() {
    let machine = Machine::new();
    machine.missing("app", &list("recommends", &["extra"]));
    machine.missing("extra", "");

    let options = InstallOptions {
        skip_recommends: true,
    };
    let events = collect_events(machine.service().install("app", options, None).await).await;

    assert_eq!(machine.deployed("app").as_deref(), Some("app"));
    assert_eq!(machine.deployed("extra"), None);
    assert_eq!(left_out(&events), []);
}

// The dependency before the failure keeps its files, and the failed one and
// everything after it are named.
#[tokio::test]
async fn a_failed_install_still_deploys_what_installed_before_it() {
    let machine = Machine::new();
    machine.missing("app", &list("dependencies", &["first", "second"]));
    machine.missing("first", "");
    machine.broken("second", "");

    let events = machine.install("app").await;

    assert_eq!(machine.deployed("first").as_deref(), Some("first"));
    assert_eq!(machine.deployed("second"), None);
    assert_eq!(machine.deployed("app"), None);
    assert_eq!(
        left_out(&events),
        [
            ("app", NotDeployedReason::NotInstalled),
            ("second", NotDeployedReason::NotInstalled)
        ]
    );
    assert!(matches!(
        &both(&events).install,
        OperationResult::Failure(OperationFailure::CommandError(_))
    ));
    assert_eq!(counts(&events), (1, 0, 0, 0, 0));
    assert_eq!(outcome(&events), Outcome::Failed);
}

#[tokio::test]
async fn a_failed_recommend_is_named_and_leaves_the_run_clean() {
    let machine = Machine::new();
    machine.missing("app", &list("recommends", &["extra", "absent"]));
    machine.broken("extra", &list("dependencies", &["lib"]));
    machine.missing("lib", "");

    let events = machine.install("app").await;

    assert_eq!(machine.deployed("lib").as_deref(), Some("lib"));
    assert_eq!(
        left_out(&events),
        [("extra", NotDeployedReason::NotInstalled)]
    );
    assert_eq!(outcome(&events), Outcome::Clean);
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

    let events = machine.install("app").await;

    assert!(both(&events).deploy.is_none(), "{events:?}");
    assert_eq!(machine.deployed("old"), None);
    // `elsewhere` has no dotfiles, so the install half alone speaks of it.
    assert_eq!(
        left_out(&events),
        [
            ("app", NotDeployedReason::NotInstalled),
            ("old", NotDeployedReason::NotInstalled)
        ]
    );
    assert_eq!(machine.log(), Vec::<String>::new());
    assert_eq!(outcome(&events), Outcome::Failed);

    let events = machine.install("nosuch").await;

    assert!(both(&events).deploy.is_none());
    assert_eq!(left_out(&events), []);
}

// A package whose dependencies cannot be resolved did not install, so its dotfiles
// are named as left out like those of any package that failed. A name no package has
// is not, even when a standalone dotfile spec has it.
#[tokio::test]
async fn a_package_with_a_missing_dependency_is_named_as_left_out() {
    let machine = Machine::new();
    machine.missing("app", &list("dependencies", &["nosuch"]));
    machine.standalone("nosuch");

    let events = machine.install("app").await;

    assert!(both(&events).deploy.is_none(), "{events:?}");
    assert_eq!(
        left_out(&events),
        [("app", NotDeployedReason::NotInstalled)]
    );
    assert_eq!(outcome(&events), Outcome::Failed);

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

        let events = machine.install("app").await;

        let app_installs = needs == "recommends";
        let mut deployed = vec!["lib"];
        let mut left = vec!["bad", "needy"];
        if app_installs {
            deployed.insert(0, "app");
        } else {
            left.insert(0, "app");
        }
        let under = deployed_under(&events);
        let names: Vec<&str> = under.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, deployed, "{needs}");
        assert_eq!(machine.deployed("lib").as_deref(), Some("lib"));
        let left: Vec<_> = left
            .into_iter()
            .map(|name| (name, NotDeployedReason::NotInstalled))
            .collect();
        assert_eq!(left_out(&events), left, "{needs}");
        assert_eq!(
            both(&events).install.outcome() == Outcome::Clean,
            app_installs
        );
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

        let events = machine.install("app").await;

        assert_eq!(both(&events).install.outcome(), Outcome::Clean);
        assert_eq!(
            deployed_under(&events),
            [("app".to_string(), vec!["app".to_string()])]
        );
        assert_eq!(machine.deployed("standalone-lib"), None);
        assert_eq!(warnings(&events), ["No package named 'lib' was found"]);
        assert_eq!(counts(&events), (1, 0, 0, 1, 0));
        assert_eq!(outcome(&events), Outcome::Failed);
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

    let events = machine.install_all(false).await;
    assert_eq!(left_out(&events), []);
    assert_eq!(outcome(&events), Outcome::Failed);
    assert_eq!(machine.deployed("old").as_deref(), Some("old"));

    let events = machine.install("needy").await;
    assert_eq!(left_out(&events), []);
    assert_eq!(outcome(&events), Outcome::Failed);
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

    let events = machine.install("app").await;

    let under = |name: &str| (name.to_string(), vec![name.to_string()]);
    assert_eq!(deployed_under(&events), [under("lib"), under("app")]);
    assert_eq!(machine.deployed("outside").as_deref(), Some("outside"));
    assert_eq!(counts(&events), (2, 0, 0, 0, 0));
    assert!(!format!("{events:?}").contains("outside"), "{events:?}");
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

    let events = machine.install("app").await;

    assert_eq!(machine.deployed("app").as_deref(), Some("app"));
    assert_eq!(machine.deployed("repo").as_deref(), Some("newer"));
    assert_eq!(machine.deployed("theirs").as_deref(), Some("mine"));
    assert_eq!(counts(&events), (2, 1, 1, 0, 0));
    assert_eq!(outcome(&events), Outcome::Clean);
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
            .install("app", InstallOptions::default(), resolver(answer))
            .await;
        collect_events(stream).await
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

    let events = machine.install("app").await;

    assert_eq!(both(&events).install.outcome(), Outcome::Clean);
    assert_eq!(counts(&events), (0, 0, 0, 1, 0));
    assert_eq!(outcome(&events), Outcome::Failed);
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

    let events = machine.install_all(false).await;

    let names: Vec<String> = deployed_under(&events)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["fresh", "old"]);
    assert_eq!(
        left_out(&events),
        [
            ("bad", NotDeployedReason::NotInstalled),
            ("needy", NotDeployedReason::NotInstalled),
            ("unchecked", NotDeployedReason::NoCheckCommand)
        ]
    );
    assert_eq!(machine.deployed("unchecked"), None);
    assert_eq!(outcome(&events), Outcome::Failed);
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

    let events = machine.install_all(false).await;

    let names: Vec<String> = deployed_under(&events)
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

    let events = collect_events(
        machine
            .service_running(runner)
            .install_all(false, None)
            .await,
    )
    .await;

    assert_eq!(
        left_out(&events),
        [("mute", NotDeployedReason::NoCheckAnswer)]
    );
    assert_eq!(machine.deployed("already").as_deref(), Some("already"));
    assert_eq!(machine.deployed("mute"), None);
    assert_eq!(outcome(&events), Outcome::Found);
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

    let events = collect_events(
        machine
            .service_running(runner)
            .install_all(false, None)
            .await,
    )
    .await;

    assert_eq!(
        left_out(&events),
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

    let events = machine.install_all(false).await;

    assert_eq!(machine.deployed("unchecked").as_deref(), Some("unchecked"));
    assert_eq!(left_out(&events), []);
    assert_eq!(outcome(&events), Outcome::Clean);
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

        let events = run_asked(&machine, runner, exit.asked).await;

        let deployed: Vec<String> = deployed_under(&events)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(deployed, exit.deployed, "{what}");
        assert_eq!(left_out(&events), exit.left, "{what}");
        assert_eq!(
            both(&events).deploy.is_none(),
            deployed.is_empty(),
            "{what}"
        );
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

            let events = run_asked(&machine, runner, asked).await;

            let what = format!("{asked:?} canceled at {command}");
            assert_eq!(canceled(&events), Some(Cancellation::Operation), "{what}");
            assert!(get_operation_result(&events).is_none(), "{what}");
            assert_eq!(deployed_under(&events), [], "{what}");
        }
    }
}

async fn run_asked(
    machine: &Machine,
    runner: FakeCommandRunner,
    asked: Asked,
) -> Vec<PackageEvent> {
    let service = machine.service_running(runner);
    let stream = match asked {
        Asked::App => {
            service
                .install("app", InstallOptions::default(), None)
                .await
        }
        Asked::All => service.install_all(false, None).await,
        Asked::DryRunOfAll => service.install_all(true, None).await,
    };
    collect_events(stream).await
}

// A package whose check the scan got no answer from, and that a later check found
// installed, is deployed, and no half of the result says its check gave no answer.
#[tokio::test]
async fn a_later_answer_replaces_a_scan_that_got_none() {
    let machine = Machine::new();
    let mut runner = FakeCommandRunner::new();
    runner = write_kind(&machine, runner, "mute", Kind::FoundLater, "");
    runner = write_kind(&machine, runner, "gone", Kind::Absent, "");
    let fields = list("dependencies", &["mute", "gone"]);
    runner = write_kind(&machine, runner, "app", Kind::Fresh, &fields);

    let events = run_asked(&machine, runner, Asked::All).await;

    assert_eq!(machine.deployed("mute").as_deref(), Some("mute"));
    let OperationResult::Success(OperationSuccess::AllPackagesInstalled { gaps, failed, .. }) =
        &both(&events).install
    else {
        panic!("{events:?}");
    };
    assert!(gaps.is_empty(), "{gaps:?}");
    assert_eq!(failed, &["gone"]);
}

// With the specs unreadable the run cannot tell which packages have dotfiles, so the
// deploy half fails, whether or not a package ended the run installed.
#[tokio::test]
async fn specs_the_deploy_cannot_read_fail_the_run() {
    for kind in [Kind::Fresh, Kind::Unchecked] {
        let machine = Machine::new();
        let runner = write_kind(&machine, FakeCommandRunner::new(), "app", kind, "");

        let service = machine.service_reading(runner, Listing::Fails);
        let events = collect_events(service.install_all(false, None).await).await;

        assert_eq!(both(&events).install.outcome(), Outcome::Clean, "{kind:?}");
        assert!(
            matches!(
                &both(&events).deploy,
                Some(OperationResult::Failure(OperationFailure::PackageList(_)))
            ),
            "{kind:?}: {events:?}"
        );
        assert_eq!(left_out(&events), [], "{kind:?}");
        assert_eq!(outcome(&events), Outcome::Failed, "{kind:?}");
    }
}

#[tokio::test]
async fn a_dry_run_previews_both_halves_and_writes_nothing() {
    let machine = Machine::new();
    machine.present("already", "");
    machine.missing("fresh", "");
    std::fs::write(machine.target("already"), "mine").unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let resolver = Arc::new(Answering {
        answer: ConflictResolution::Accept,
        asked: Arc::clone(&asked),
    });

    let events = collect_events(machine.service().install_all(true, Some(resolver)).await).await;

    assert!(matches!(
        &both(&events).deploy,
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
        &both(&events).install,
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

    for events in [
        machine.install("app").await,
        machine.install_all(false).await,
        machine.install_all(true).await,
    ] {
        assert!(matches!(
            get_operation_result(&events),
            Some(OperationResult::Failure(OperationFailure::Privilege(_)))
        ));
    }
    assert_eq!(machine.log(), Vec::<String>::new());
    assert_eq!(machine.deployed("app"), None);

    machine.sudo_policy = machine.sudo_policy.allowing_sudo();
    machine.install("app").await;
    assert_eq!(machine.deployed("app").as_deref(), Some("app"));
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

    let events = collect_events(
        machine
            .service_running(runner)
            .install("app", InstallOptions::default(), None)
            .await,
    )
    .await;

    assert_eq!(canceled(&events), Some(Cancellation::Operation));
    assert_eq!(get_operation_result(&events).map(|_| ()), None);
    assert_eq!(machine.deployed("first"), None);
}

// Nothing is selected for the deploy, so no deploy is there to notice the cancel.
#[tokio::test]
async fn a_cancel_while_the_specs_are_read_ends_the_run_canceled() {
    let machine = Machine::new();
    machine.spec("unchecked", "true", None, "");

    let service = machine.service_reading(shell(), Listing::Cancels(machine.token.clone()));
    let events = collect_events(service.install_all(false, None).await).await;

    assert_eq!(canceled(&events), Some(Cancellation::DeployAfterInstall));
    assert!(get_operation_result(&events).is_none(), "{events:?}");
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
async fn a_cancel_during_the_deploy_says_the_install_had_ended() {
    let machine = Machine::new();
    provider_spec(&machine, "app", "vault read app");
    let runner = FakeCommandRunner::new()
        .succeeding("install-app", b"")
        .succeeding("vault read app", b"secret")
        .canceling("vault read app", &machine.token);

    let events = collect_events(
        machine
            .service_running(runner)
            .install("app", InstallOptions::default(), None)
            .await,
    )
    .await;

    assert_eq!(canceled(&events), Some(Cancellation::DeployAfterInstall));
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

    let events = collect_events(
        machine
            .service_running(runner.clone())
            .install("app", InstallOptions::default(), None)
            .await,
    )
    .await;

    assert_eq!(counts(&events), (0, 0, 0, 1, 1));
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

    let events = machine.install("app").await;

    assert!(matches!(
        &both(&events).deploy,
        Some(OperationResult::Failure(OperationFailure::Stopped(_)))
    ));
    assert_eq!(both(&events).install.outcome(), Outcome::Clean);
    assert_eq!(machine.deployed("app"), None);
    assert_eq!(outcome(&events), Outcome::Failed);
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

    let events = machine.install("app").await;

    assert_eq!(counts(&events), (2, 0, 0, 0, 0));
    let names: Vec<String> = deployed_under(&events)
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

    let events = machine.install("app").await;

    let orphans: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            PackageEvent::DotfileOrphaned { package, .. } => package.as_deref(),
            _ => None,
        })
        .collect();
    assert_eq!(orphans, ["lib"]);
}
