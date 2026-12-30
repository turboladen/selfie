// A dotfile entry's `mode` key, against a real file system: the claims are about
// the modes files end up with, which no mock can answer for.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt as _;
use tempfile::TempDir;
use test_common::secrets::{FIXTURE_TOKEN, assert_secret_free};
use test_common::{FakeCommandRunner, Plant, PlantsBeforeWrite, Rewrite};
use tokio_util::sync::CancellationToken;

use selfie::{
    config::SelfieConfigBuilder,
    dotfile_service::{
        port::{
            ConflictDetail, ConflictResolution, ConflictResolver, DeployOptions, DotfileService,
        },
        service::DotfileServiceImpl,
    },
    fs::{FileSystem, RealFileSystem},
    package::{
        SpecOrigin,
        event::{
            ConflictReport, ModeDifference, OperationResult, OperationSuccess, PackageEvent,
            PendingUntil,
        },
        repository::YamlPackageRepository,
    },
    privilege::{Elevation, Privilege, SudoPolicy},
};

const SECRET: &str = "printed by the command\n";

#[derive(Clone, Copy, Debug)]
struct Unprivileged;

impl Privilege for Unprivileged {
    fn elevation(&self) -> Elevation {
        Elevation::Unprivileged
    }
}

// Answers a conflict, and first gives its target a mode, as the user could while the
// question is open.
struct ChangesModeThenSkips(PathBuf, u32);

impl ConflictResolver for ChangesModeThenSkips {
    fn resolve(&self, _: &str, _: ConflictDetail<'_>) -> ConflictResolution {
        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1)).unwrap();
        ConflictResolution::Skip
    }
}

// Records the mode change a conflict is asked about with.
#[derive(Default)]
struct RecordsMode(std::sync::Mutex<Vec<Option<ModeDifference>>>);

impl ConflictResolver for RecordsMode {
    fn resolve(&self, _: &str, detail: ConflictDetail<'_>) -> ConflictResolution {
        let (ConflictDetail::File { mode, .. } | ConflictDetail::Secret { mode, .. }) = detail;
        self.0.lock().unwrap().push(mode);
        ConflictResolution::Skip
    }
}

struct Answers(ConflictResolution);

impl ConflictResolver for Answers {
    fn resolve(&self, _: &str, _: ConflictDetail<'_>) -> ConflictResolution {
        self.0
    }
}

fn mode_of(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn write(path: &Path, content: &str, mode: u32) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

// One package, `app`, with one entry.
struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    target: PathBuf,
}

impl Fixture {
    // An entry copying a repository file that holds "repo\n" at 0644.
    fn copying(mode: Option<&str>) -> Self {
        let fixture = Self::with_content("source: app/config", mode);
        write(&fixture.root.join("packages/app/config"), "repo\n", 0o644);
        fixture
    }

    // An entry whose content a command prints.
    fn printing(mode: Option<&str>) -> Self {
        Self::with_content("command: print-it", mode)
    }

    fn with_content(content: &str, mode: Option<&str>) -> Self {
        let temp = TempDir::new().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let target = root.join("home/config");
        for dir in ["packages", "dotfiles", "home", "state"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        let fixture = Self {
            _temp: temp,
            root,
            target,
        };
        fixture.spec(content, mode);
        fixture
    }

    fn spec(&self, content: &str, mode: Option<&str>) {
        let mode = mode.map_or(String::new(), |mode| format!("    mode: \"{mode}\"\n"));
        let spec = format!(
            "name: app\nenvironments:\n  test:\n    install: \"true\"\ndotfiles:\n  - {content}\n    \
             target: {}\n{mode}",
            self.target.display()
        );
        std::fs::write(self.root.join("packages/app.yml"), spec).unwrap();
    }

    fn at_target(&self, content: &str, mode: u32) -> &Self {
        write(&self.target, content, mode);
        self
    }

    fn service<F>(&self, fs: F) -> impl DotfileService + use<F>
    where
        F: FileSystem + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        let directory = |name: &str| self.root.join(name);
        let token = CancellationToken::new();
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(directory("packages"))
            .dotfiles_directory(directory("dotfiles"))
            .state_directory(directory("state"))
            .build();
        let repository =
            |name, origin| YamlPackageRepository::new(RealFileSystem, directory(name), origin);
        DotfileServiceImpl::new(
            repository("packages", SpecOrigin::PackageDirectory),
            repository("dotfiles", SpecOrigin::DotfilesDirectory),
            fs,
            FakeCommandRunner::new()
                .succeeding("print-it", SECRET.as_bytes())
                .failing("fail-it", b"locked")
                .failing("cancel-it", b"")
                .canceling("cancel-it", &token),
            config,
            token,
            SudoPolicy::new(Unprivileged),
        )
    }

    async fn deploy(&self) -> Vec<String> {
        self.deploy_with(DeployOptions::default()).await
    }

    async fn deploy_with(&self, options: DeployOptions) -> Vec<String> {
        self.deploy_over(RealFileSystem, options).await
    }

    async fn deploy_over<F>(&self, fs: F, options: DeployOptions) -> Vec<String>
    where
        F: FileSystem + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        lines(&self.events(fs, options).await)
    }

    async fn events<F>(&self, fs: F, options: DeployOptions) -> Vec<PackageEvent>
    where
        F: FileSystem + Clone + std::fmt::Debug + Send + Sync + 'static,
    {
        self.service(fs).deploy_all(options).await.collect().await
    }

    async fn drift(&self) -> Vec<String> {
        let events: Vec<_> = self
            .service(RealFileSystem)
            .check_drift()
            .await
            .collect()
            .await;
        lines(&events)
    }

    fn holds(&self) -> (String, u32) {
        (
            std::fs::read_to_string(&self.target).unwrap(),
            mode_of(&self.target),
        )
    }
}

// What a run said about its entries, one line per event, and its counts. Every
// event names the fixture's one target, so none repeats it.
fn lines(events: &[PackageEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            PackageEvent::DotfileDeployed { .. } => Some("deployed".to_string()),
            PackageEvent::DotfileSkipped { reason, .. } => Some(format!("skipped: {reason}")),
            PackageEvent::DotfileConflict { .. } => Some("conflict".to_string()),
            PackageEvent::DotfileModeSet {
                difference,
                dry_run,
                ..
            } => Some(format!(
                "{} {} to {}",
                if *dry_run { "would set" } else { "set" },
                difference.found,
                difference.wanted
            )),
            PackageEvent::DotfileModePending {
                difference, until, ..
            } => Some(format!(
                "left {}, not {}{}",
                difference.found,
                difference.wanted,
                match until {
                    PendingUntil::ConflictResolved => "",
                    PendingUntil::ContentSettled => " until settled",
                }
            )),
            PackageEvent::DotfileDriftDetected {
                drift_type, mode, ..
            } => Some(format!(
                "drifted: {}, {}",
                drift_type.as_ref().map_or("-".into(), ToString::to_string),
                mode.map_or("-".into(), |mode| format!(
                    "{} not {}",
                    mode.found, mode.wanted
                )),
            )),
            PackageEvent::DotfileRefused { refusal, .. } => {
                Some(format!("refused: {}", refusal.message))
            }
            PackageEvent::DotfileFailed { failure, .. } => {
                Some(format!("failed: {}", failure.message))
            }
            PackageEvent::Completed { result, .. } => Some(match result {
                OperationResult::Success(OperationSuccess::DotfilesDeployed {
                    deployed_count,
                    up_to_date_count,
                    conflict_count,
                    dry_run,
                    ..
                }) => {
                    let previewed = dry_run.map_or(String::new(), |counts| {
                        format!(
                            ", {} would deploy, {} unverified",
                            counts.would_deploy, counts.unverified
                        )
                    });
                    format!("{deployed_count}/{up_to_date_count}/{conflict_count}{previewed}")
                }
                OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                    drift_count,
                    total_count,
                    unverified_count,
                    ..
                }) => format!("{drift_count} of {total_count}, {unverified_count} unverified"),
                other => format!("{other:?}"),
            }),
            _ => None,
        })
        .collect()
}

// 0666 and 0777 are modes no usual umask leaves alone, so a new file has them only
// when the mode is set past it.
#[tokio::test]
async fn a_created_target_has_the_mode_its_entry_names() {
    for mode in ["0600", "0666", "0400", "777"] {
        let fixture = Fixture::copying(Some(mode));
        assert_eq!(fixture.deploy().await, ["deployed", "1/0/0"], "{mode}");
        let bits = u32::from_str_radix(mode, 8).unwrap();
        assert_eq!(fixture.holds(), ("repo\n".to_string(), bits));
    }
}

// The run that wrote the target is over, so only a mode set on every run fixes it.
// A third run finds nothing left to change.
#[tokio::test]
async fn an_in_sync_target_is_given_its_mode_and_the_run_says_so() {
    let fixture = Fixture::copying(Some("0600"));
    fixture.deploy().await;
    fixture.at_target("repo\n", 0o644);

    let dry_run = DeployOptions {
        dry_run: true,
        ..Default::default()
    };
    assert_eq!(
        fixture.deploy_with(dry_run).await,
        [
            "skipped: content already up to date",
            "would set 0644 to 0600",
            "0/1/0, 0 would deploy, 0 unverified"
        ]
    );
    assert_eq!(mode_of(&fixture.target), 0o644);

    assert_eq!(
        fixture.deploy().await,
        [
            "skipped: content already up to date",
            "set 0644 to 0600",
            "0/1/0"
        ]
    );
    assert_eq!(fixture.holds(), ("repo\n".to_string(), 0o600));
    assert_eq!(
        fixture.deploy().await,
        ["skipped: already up to date", "0/1/0"]
    );
}

// Both sides changed since the last deploy, to the same content. The target is no conflict,
// so it gets its mode in full, permissions it lacks included, and drift names the mode
// alone.
#[tokio::test]
async fn a_target_that_changed_to_match_its_source_is_given_its_whole_mode() {
    for (mode, found, change) in [
        ("0600", 0o644, "0644 to 0600"),
        ("0644", 0o600, "0600 to 0644"),
        ("0700", 0o644, "0644 to 0700"),
    ] {
        let fixture = Fixture::copying(Some(mode));
        fixture.deploy().await;
        write(&fixture.root.join("packages/app/config"), "both\n", 0o644);
        fixture.at_target("both\n", found);

        assert_eq!(
            fixture.drift().await[0],
            format!("drifted: -, {}", change.replace("to", "not"))
        );
        let row = "skipped: content already up to date";
        let dry_run = DeployOptions {
            dry_run: true,
            ..Default::default()
        };
        assert_eq!(
            fixture.deploy_with(dry_run).await[..2],
            [row.to_string(), format!("would set {change}")]
        );
        assert_eq!(
            fixture.deploy().await,
            [row.to_string(), format!("set {change}"), "0/1/0".into()]
        );
        let wanted = u32::from_str_radix(mode, 8).unwrap();
        assert_eq!(fixture.holds(), ("both\n".to_string(), wanted));
    }
}

// Without the key the mode is the user's, whatever it is.
#[tokio::test]
async fn a_target_whose_entry_names_no_mode_keeps_its_own() {
    for mode in [0o600, 0o640, 0o755] {
        let fixture = Fixture::copying(None);
        fixture.at_target("repo\n", mode);
        assert_eq!(
            fixture.deploy().await,
            ["skipped: already in sync", "0/1/0"]
        );
        assert_eq!(fixture.drift().await, ["0 of 1, 0 unverified"]);
        assert_eq!(mode_of(&fixture.target), mode);
    }
}

// New content over an existing target, which also had the wrong mode.
#[tokio::test]
async fn a_rewritten_target_is_given_its_mode_and_the_run_says_so() {
    let fixture = Fixture::copying(Some("0600"));
    fixture.deploy().await;
    write(&fixture.root.join("packages/app/config"), "newer\n", 0o644);
    fixture.at_target("repo\n", 0o644);

    let dry_run = DeployOptions {
        dry_run: true,
        ..Default::default()
    };
    assert_eq!(
        fixture.deploy_with(dry_run).await,
        [
            "skipped: dry run",
            "would set 0644 to 0600",
            "0/0/0, 1 would deploy, 0 unverified"
        ]
    );
    assert_eq!(
        fixture.deploy().await,
        ["deployed", "set 0644 to 0600", "1/0/0"]
    );
    assert_eq!(fixture.holds(), ("newer\n".to_string(), 0o600));
}

// A conflicting target loses the permissions its entry does not name, and is given none
// until the conflict is resolved: it may hold what the user locked down. A change that
// does both waits whole.
#[tokio::test]
async fn a_conflict_left_in_place_loses_permissions_and_is_given_none() {
    for (printed, wanted, found, says, left) in [
        (false, "0600", 0o644, &["set 0644 to 0600"][..], 0o600),
        (false, "0644", 0o600, &["left 0600, not 0644"], 0o600),
        (
            false,
            "0700",
            0o644,
            &["set 0644 to 0600", "left 0600, not 0700"],
            0o600,
        ),
        (true, "0400", 0o644, &["set 0644 to 0400"], 0o400),
        (true, "0600", 0o400, &["left 0400, not 0600"], 0o400),
        (
            true,
            "0700",
            0o644,
            &["set 0644 to 0600", "left 0600, not 0700"],
            0o600,
        ),
    ] {
        for resolver in [None, Some(ConflictResolution::Skip)] {
            let fixture = if printed {
                Fixture::printing(Some(wanted))
            } else {
                Fixture::copying(Some(wanted))
            };
            fixture.at_target("mine\n", found);
            let options = DeployOptions {
                conflict_resolver: resolver.map(|answer| Arc::new(Answers(answer)) as _),
                ..Default::default()
            };
            assert_eq!(
                fixture.deploy_with(options).await,
                [&["conflict"], says, &["0/0/1"]].concat(),
                "{wanted}"
            );
            assert_eq!(fixture.holds(), ("mine\n".to_string(), left), "{wanted}");
        }
    }
}

// Taking the repository's content takes its mode too, in either direction. Until then
// drift goes on reporting the mode.
#[tokio::test]
async fn an_accepted_conflict_is_given_its_mode() {
    for (wanted, found, says) in [
        ("0644", 0o600, "set 0600 to 0644"),
        ("0700", 0o644, "set 0644 to 0700"),
        ("0600", 0o644, "set 0644 to 0600"),
    ] {
        let fixture = Fixture::copying(Some(wanted));
        fixture.at_target("mine\n", found);
        if wanted == "0644" {
            fixture.deploy().await;
            let drift = fixture.drift().await;
            assert!(drift[0].contains("0600 not 0644"), "{drift:?}");
        }
        let options = DeployOptions {
            conflict_resolver: Some(Arc::new(Answers(ConflictResolution::Accept))),
            ..Default::default()
        };
        assert_eq!(
            fixture.deploy_with(options).await,
            ["deployed", says, "1/0/0"]
        );
        let bits = u32::from_str_radix(wanted, 8).unwrap();
        assert_eq!(fixture.holds(), ("repo\n".to_string(), bits));
    }
}

// A dry run says what a real run would take away and what it would withhold.
#[tokio::test]
async fn a_dry_run_previews_the_mode_of_a_conflict() {
    for (wanted, found, says) in [
        ("0600", 0o644, &["would set 0644 to 0600"][..]),
        ("0644", 0o600, &["left 0600, not 0644"]),
        (
            "0700",
            0o644,
            &["would set 0644 to 0600", "left 0600, not 0700"],
        ),
    ] {
        let fixture = Fixture::copying(Some(wanted));
        fixture.at_target("mine\n", found);
        let options = DeployOptions {
            dry_run: true,
            ..Default::default()
        };
        assert_eq!(
            fixture.deploy_with(options).await,
            [
                &["conflict"],
                says,
                &["0/0/1, 0 would deploy, 0 unverified"]
            ]
            .concat()
        );
        assert_eq!(mode_of(&fixture.target), found);
    }
}

// The mode is read after the answer: one the user tightened while the question was open is
// not loosened to the entry's, and one they opened up is tightened, whether or not it was
// the entry's when the question was asked.
#[tokio::test]
async fn a_mode_changed_while_a_conflict_is_asked_about_is_the_one_settled() {
    for (asked_at, answered_at, says, left) in [
        (0o644, 0o400, "left 0400, not 0600", 0o400),
        (0o400, 0o644, "set 0644 to 0600", 0o600),
        (0o600, 0o644, "set 0644 to 0600", 0o600),
    ] {
        for fixture in [
            Fixture::copying(Some("0600")),
            Fixture::printing(Some("0600")),
        ] {
            fixture.at_target("mine\n", asked_at);
            let options = DeployOptions {
                conflict_resolver: Some(Arc::new(ChangesModeThenSkips(
                    fixture.target.clone(),
                    answered_at,
                ))),
                ..Default::default()
            };
            assert_eq!(
                fixture.deploy_with(options).await,
                ["conflict", says, "0/0/1"]
            );
            assert_eq!(mode_of(&fixture.target), left);
        }
    }
}

// Whoever answers is told the mode change that comes with the answer.
#[tokio::test]
async fn a_resolver_is_told_the_mode_change() {
    for (wanted, change) in [(Some("0600"), Some("0644 to 0600")), (None, None)] {
        for fixture in [Fixture::copying(wanted), Fixture::printing(wanted)] {
            fixture.at_target("mine\n", 0o644);
            let resolver = Arc::new(RecordsMode::default());
            let options = DeployOptions {
                conflict_resolver: Some(resolver.clone()),
                ..Default::default()
            };
            fixture.deploy_with(options).await;

            let asked = resolver.0.lock().unwrap();
            let [mode] = asked[..] else {
                panic!("{asked:?}");
            };
            let mode = mode.map(|mode| format!("{} to {}", mode.found, mode.wanted));
            assert_eq!(mode.as_deref(), change);
        }
    }
}

// What appears between the read and the write keeps its content, and its mode is settled
// by the same run as for any target in sync or in conflict.
#[tokio::test]
async fn the_mode_of_a_file_that_appears_at_the_target_is_settled() {
    for (printed, content, planted, says, mode_says, left) in [
        (
            false,
            "repo\n",
            0o644,
            "skipped: content already up to date",
            "set 0644 to 0600",
            0o600,
        ),
        (
            false,
            "repo\n",
            0o400,
            "skipped: content already up to date",
            "set 0400 to 0600",
            0o600,
        ),
        (
            false,
            "theirs\n",
            0o644,
            "conflict",
            "set 0644 to 0600",
            0o600,
        ),
        (
            false,
            "theirs\n",
            0o400,
            "conflict",
            "left 0400, not 0600",
            0o400,
        ),
        (
            true,
            SECRET,
            0o644,
            "skipped: content already up to date",
            "set 0644 to 0600",
            0o600,
        ),
        (
            true,
            "theirs\n",
            0o644,
            "conflict",
            "set 0644 to 0600",
            0o600,
        ),
        (
            true,
            "theirs\n",
            0o400,
            "conflict",
            "left 0400, not 0600",
            0o400,
        ),
    ] {
        let fixture = if printed {
            Fixture::printing(Some("0600"))
        } else {
            Fixture::copying(Some("0600"))
        };
        let fs = PlantsBeforeWrite::new(&fixture.target, Plant::File(content, planted));
        let said = fixture.deploy_over(fs, DeployOptions::default()).await;
        assert_eq!(said[..2], [says, mode_says], "{content}");
        assert_eq!(fixture.holds(), (content.to_string(), left));
    }
}

// Another program puts its own private file at the target after deploy compared the target
// and before it sets the mode. The entry would open the mode up, and the file deploy did
// not compare is given nothing.
#[tokio::test]
async fn a_file_put_at_the_target_after_it_was_compared_is_given_no_permission() {
    for (printed, wanted, there, says) in [
        (false, "0644", 0o600, "left 0600, not 0644"),
        (true, "0700", 0o600, "left 0600, not 0700"),
    ] {
        for rewrite in [
            Rewrite::Private("token\n"),
            // The same length as the content compared.
            Rewrite::Private(if printed {
                "PRINTED by the command\n"
            } else {
                "tokn\n"
            }),
        ] {
            let fixture = if printed {
                Fixture::printing(Some(wanted))
            } else {
                Fixture::copying(Some(wanted))
            };
            fixture.deploy().await;
            fixture.at_target(if printed { SECRET } else { "repo\n" }, there);
            let fs = PlantsBeforeWrite::rewritten_before_write(&fixture.target, rewrite);

            let said = fixture
                .deploy_over(fs.clone(), DeployOptions::default())
                .await;

            assert!(fs.rewritten());
            assert_eq!(said, ["conflict", says, "0/0/1"], "{rewrite:?}");
            assert_eq!(mode_of(&fixture.target), 0o600, "{rewrite:?}");
        }
    }
}

// The same race once more, while what appeared at the target is being settled.
#[tokio::test]
async fn a_file_that_changes_again_while_it_is_settled_is_given_no_permission() {
    for (printed, wanted, planted, says) in [
        (false, "0644", "repo\n", "left 0600, not 0644"),
        (true, "0700", SECRET, "left 0600, not 0700"),
    ] {
        let fixture = if printed {
            Fixture::printing(Some(wanted))
        } else {
            Fixture::copying(Some(wanted))
        };
        let fs = PlantsBeforeWrite::new(&fixture.target, Plant::File(planted, 0o600))
            .then_rewritten(Rewrite::Private("token\n"));

        let events = fixture.events(fs.clone(), DeployOptions::default()).await;

        assert!(fs.rewritten());
        assert_eq!(lines(&events), [says, "0/0/1"]);
        let warned = events
            .iter()
            .filter(|event| matches!(event, PackageEvent::Warning { .. }))
            .count();
        assert_eq!(warned, 1, "{events:?}");
        assert_eq!(fixture.holds(), ("token\n".to_string(), 0o600));
    }
}

// An entry whose content comes from commands gets its mode in every state too. With
// no key its target is owner-only, and keeps an owner-only mode it already has.
#[tokio::test]
async fn an_entry_that_runs_commands_is_given_its_mode() {
    for (mode, there, says, left) in [
        (Some("0400"), None, &["deployed", "1/0/0"][..], 0o400),
        (
            Some("0400"),
            Some((SECRET, 0o600)),
            &[
                "skipped: content already up to date",
                "set 0600 to 0400",
                "0/1/0",
            ],
            0o400,
        ),
        (
            Some("0400"),
            Some(("mine\n", 0o644)),
            &["conflict", "set 0644 to 0400", "0/0/1"],
            0o400,
        ),
        (None, None, &["deployed", "1/0/0"], 0o600),
        (
            None,
            Some((SECRET, 0o400)),
            &["skipped: already in sync", "0/1/0"],
            0o400,
        ),
    ] {
        let fixture = Fixture::printing(mode);
        if let Some((content, mode)) = there {
            fixture.at_target(content, mode);
        }
        assert_eq!(fixture.deploy().await, says, "{mode:?} over {there:?}");
        assert_eq!(mode_of(&fixture.target), left);
    }
}

// A dry run runs no command, and still knows the mode.
#[tokio::test]
async fn a_dry_run_previews_the_mode_of_an_entry_that_runs_commands() {
    let fixture = Fixture::printing(Some("0600"));
    fixture.at_target(SECRET, 0o644);
    let options = DeployOptions {
        dry_run: true,
        ..Default::default()
    };
    let said = fixture.deploy_with(options).await;
    let counts = "0/0/0, 0 would deploy, 1 unverified";
    assert_eq!(said[1..], ["would set 0644 to 0600", counts], "{said:?}");
    assert_eq!(mode_of(&fixture.target), 0o644);
}

// A target whose content could not be produced loses the permissions its entry does not
// give and is given none, and a dry run says the same of the mode.
#[tokio::test]
async fn a_target_whose_content_cannot_be_produced_is_tightened() {
    for (mode, found, says, left) in [
        ("0600", 0o644, &["set 0644 to 0600"][..], 0o600),
        ("0600", 0o600, &[], 0o600),
        ("0600", 0o400, &["left 0400, not 0600 until settled"], 0o400),
        (
            "0700",
            0o644,
            &["set 0644 to 0600", "left 0600, not 0700 until settled"],
            0o600,
        ),
    ] {
        let fixture = Fixture::with_content("command: fail-it", Some(mode));
        fixture.at_target("mine\n", found);
        let modes = |said: &[String]| said[1..said.len() - 1].to_vec();

        let options = DeployOptions {
            dry_run: true,
            ..Default::default()
        };
        let previewed = fixture.deploy_with(options).await;
        assert_eq!(mode_of(&fixture.target), found);
        let would = says.iter().map(|line| line.replace("set ", "would set "));
        assert_eq!(
            modes(&previewed),
            would.collect::<Vec<_>>(),
            "{previewed:?}"
        );

        let said = fixture.deploy().await;
        assert!(said[0].starts_with("failed: "), "{said:?}");
        assert_eq!(modes(&said), says, "{said:?}");
        assert_eq!(fixture.holds(), ("mine\n".to_string(), left));
    }
}

// An entry whose command is not run, since the same program failed for an earlier one,
// has no content either.
#[tokio::test]
async fn a_target_whose_command_was_not_run_is_tightened() {
    let fixture = Fixture::with_content("command: fail-it", Some("0600"));
    let second = fixture.root.join("home/second");
    let spec = fixture.root.join("packages/app.yml");
    let mut entries = std::fs::read_to_string(&spec).unwrap();
    entries.push_str(&format!(
        "  - command: fail-it\n    target: {}\n    mode: \"0600\"\n",
        second.display()
    ));
    std::fs::write(&spec, entries).unwrap();
    write(&second, "mine\n", 0o644);

    let said = fixture.deploy().await;

    assert!(said[1].starts_with("refused: "), "{said:?}");
    assert_eq!(said[2], "set 0644 to 0600", "{said:?}");
    assert_eq!(mode_of(&second), 0o600);
}

// A cancel stops the run, which changes nothing more.
#[tokio::test]
async fn a_canceled_command_leaves_its_targets_mode() {
    let fixture = Fixture::with_content("command: cancel-it", Some("0600"));
    fixture.at_target("mine\n", 0o644);
    fixture.deploy().await;
    assert_eq!(fixture.holds(), ("mine\n".to_string(), 0o644));
}

// A target selfie has no record of matches only when its mode does too. Content that
// matches under another mode is drift, since a deploy would change the file.
#[tokio::test]
async fn an_unrecorded_target_matches_only_in_the_mode_its_entry_names() {
    for (mode, found, expected) in [
        (
            Some("0600"),
            0o600,
            ["drifted: matches, not recorded, -", "0 of 1, 0 unverified"],
        ),
        (
            None,
            0o600,
            ["drifted: matches, not recorded, -", "0 of 1, 0 unverified"],
        ),
        (
            Some("0600"),
            0o644,
            [
                "drifted: not tracked, 0644 not 0600",
                "1 of 1, 0 unverified",
            ],
        ),
    ] {
        let fixture = Fixture::copying(mode);
        fixture.at_target("repo\n", found);
        assert_eq!(fixture.drift().await, expected, "{mode:?} {found:o}");
    }
}

// An entry drifts once, however many ways it differs.
#[tokio::test]
async fn drift_reports_a_mode_that_differs() {
    let fixture = Fixture::copying(Some("0600"));
    fixture.deploy().await;
    assert_eq!(fixture.drift().await, ["0 of 1, 0 unverified"]);

    fixture.at_target("repo\n", 0o640);
    assert_eq!(
        fixture.drift().await,
        ["drifted: -, 0640 not 0600", "1 of 1, 0 unverified"]
    );
    fixture.at_target("mine\n", 0o640);
    assert_eq!(
        fixture.drift().await,
        [
            "drifted: target changed, 0640 not 0600",
            "1 of 1, 0 unverified"
        ]
    );
    assert_eq!(mode_of(&fixture.target), 0o640, "drift changes nothing");

    fixture.spec("source: app/config", None);
    fixture.at_target("repo\n", 0o640);
    assert_eq!(fixture.drift().await, ["0 of 1, 0 unverified"]);
}

// Only the mode of an entry that runs commands can be compared without running them.
#[tokio::test]
async fn drift_reports_the_mode_of_an_entry_that_runs_commands() {
    let fixture = Fixture::printing(Some("0600"));
    let unverified = fixture.drift().await;
    assert_eq!(unverified.last().unwrap(), "0 of 0, 1 unverified");

    fixture.at_target(SECRET, 0o600);
    assert_eq!(fixture.drift().await, unverified);

    fixture.at_target(SECRET, 0o644);
    assert_eq!(
        fixture.drift().await,
        ["drifted: -, 0644 not 0600", "1 of 1, 0 unverified"]
    );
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

// A mode in the spec says whether a conflict's content is shown, whatever the files' are.
// Without one either file hides it, since the diff holds lines of both.
#[tokio::test]
async fn a_conflicts_diff_is_hidden_by_the_mode_in_the_spec_or_else_by_either_file() {
    let in_spec = Some(selfie::package::PrivateBecause::OwnerOnlyMode);
    let by_file = Some(selfie::package::PrivateBecause::OwnerOnlyOnDisk);
    for (mode, in_repository, on_target, hidden) in [
        (None, 0o644, 0o644, None),
        (None, 0o640, 0o604, None),
        (None, 0o644, 0o600, by_file.clone()),
        (None, 0o644, 0o700, by_file.clone()),
        (None, 0o600, 0o644, by_file.clone()),
        (None, 0o700, 0o644, by_file.clone()),
        (None, 0o600, 0o600, by_file),
        (Some("0644"), 0o600, 0o600, None),
        (Some("0640"), 0o600, 0o600, None),
        (Some("0604"), 0o600, 0o600, None),
        (Some("0600"), 0o644, 0o644, in_spec.clone()),
        (Some("0700"), 0o644, 0o644, in_spec.clone()),
        (Some("0400"), 0o644, 0o644, in_spec),
    ] {
        for dry_run in [false, true] {
            let fixture = Fixture::copying(mode);
            let source = fixture.root.join("packages/app/config");
            write(&source, "repo\n", in_repository);
            fixture.at_target(&format!("one\n{FIXTURE_TOKEN}\n"), on_target);
            let options = DeployOptions {
                dry_run,
                ..Default::default()
            };

            let events = fixture.events(RealFileSystem, options).await;

            let reports = conflicts(&events);
            let [report] = reports[..] else {
                panic!("{mode:?}: {reports:?}");
            };
            let diff = match report {
                ConflictReport::Diff(diff) if hidden.is_none() => diff.as_str(),
                ConflictReport::Private {
                    because,
                    diff,
                    resolved_lines: 1,
                    current_lines: 2,
                } if hidden.as_ref() == Some(because) => {
                    // Rendered, or in a `Debug` a log could carry, it holds nothing.
                    assert_secret_free(&report.to_string(), FIXTURE_TOKEN, "the report");
                    assert_secret_free(&format!("{events:?}"), FIXTURE_TOKEN, "the events");
                    diff.as_str()
                }
                other => panic!("{mode:?}: {other:?}"),
            };
            assert!(diff.contains(FIXTURE_TOKEN), "control: {diff}");
        }
    }
}

// What nobody saw is not accepted unasked: `auto_accept` leaves a private entry's
// conflict, and only a resolver can accept it.
#[tokio::test]
async fn auto_accept_leaves_the_conflict_of_a_private_entry() {
    for (mode, in_repository, on_target, resolver, overwritten) in [
        (Some("0600"), 0o644, 0o644, None, false),
        (
            Some("0600"),
            0o644,
            0o644,
            Some(ConflictResolution::Skip),
            false,
        ),
        (
            Some("0600"),
            0o644,
            0o644,
            Some(ConflictResolution::Accept),
            true,
        ),
        (Some("0644"), 0o600, 0o600, None, true),
        (None, 0o644, 0o644, None, true),
        (None, 0o644, 0o600, None, false),
        (None, 0o600, 0o644, None, false),
        (None, 0o644, 0o600, Some(ConflictResolution::Accept), true),
        (None, 0o600, 0o644, Some(ConflictResolution::Accept), true),
    ] {
        let fixture = Fixture::copying(mode);
        let source = fixture.root.join("packages/app/config");
        write(&source, "repo\n", in_repository);
        fixture.at_target("mine\n", on_target);
        let options = DeployOptions {
            auto_accept: true,
            conflict_resolver: resolver.map(|answer| Arc::new(Answers(answer)) as _),
            ..Default::default()
        };

        let events = fixture.events(RealFileSystem, options).await;

        let left = if overwritten { "repo\n" } else { "mine\n" };
        assert_eq!(fixture.holds().0, left, "{mode:?}, {resolver:?}");
        assert_eq!(conflicts(&events).len(), usize::from(!overwritten));
    }
}

// The second read's report hides the content as the first one's does, by the mode of the
// file that is there now or the repository's.
#[tokio::test]
async fn a_file_that_appears_at_a_target_is_reported_without_its_content_when_private() {
    for (mode, in_repository, on_target, hidden) in [
        (Some("0600"), 0o644, 0o644, true),
        (None, 0o644, 0o600, true),
        (None, 0o600, 0o644, true),
        (None, 0o644, 0o644, false),
    ] {
        let fixture = Fixture::copying(mode);
        let source = fixture.root.join("packages/app/config");
        write(&source, "repo\n", in_repository);
        let fs = PlantsBeforeWrite::new(&fixture.target, Plant::File("theirs\n", on_target));

        let events = fixture.events(fs, DeployOptions::default()).await;

        let reports = conflicts(&events);
        let [report] = reports[..] else {
            panic!("{mode:?}, {in_repository:o}, {on_target:o}: {events:?}");
        };
        assert_eq!(
            matches!(report, ConflictReport::Private { .. }),
            hidden,
            "{mode:?}, {in_repository:o}, {on_target:o}"
        );
    }
}

// Without a `mode`, a source only its owner can read makes an ordinary target, as the
// umask decides, and changes nothing about one that is there.
#[tokio::test]
async fn an_owner_only_source_deploys_like_any_other() {
    let fixture = Fixture::copying(None);
    let source = fixture.root.join("packages/app/config");
    let ordinary = fixture.root.join("home/ordinary");
    std::fs::write(&ordinary, "x").unwrap();
    write(&source, "repo\n", 0o600);

    fixture.deploy().await;
    assert_eq!(mode_of(&fixture.target), mode_of(&ordinary));

    fixture.at_target("repo\n", 0o644);
    write(&source, "newer\n", 0o600);
    assert_eq!(fixture.deploy().await, ["deployed", "1/0/0"]);
    assert_eq!(fixture.holds(), ("newer\n".to_string(), 0o644));
}

fn warnings(events: &[PackageEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            PackageEvent::Warning { warning, .. } => Some(warning.to_string()),
            _ => None,
        })
        .collect()
}

// The key wins over the execute bit of the repository file, and every run says so while
// they disagree, one that writes nothing included. An entry with no key has nothing to
// disagree with.
#[tokio::test]
async fn a_mode_that_disagrees_with_the_files_execute_bit_wins_with_a_warning() {
    for (mode, in_repository, disagrees) in [
        (
            Some("0600"),
            0o755,
            Some("is executable, but its entry's mode 0600"),
        ),
        (
            Some("0755"),
            0o644,
            Some("is not executable, but its entry's mode 0755"),
        ),
        (Some("0700"), 0o755, None),
        (Some("0644"), 0o600, None),
        (None, 0o755, None),
    ] {
        let fixture = Fixture::copying(mode);
        let source = fixture.root.join("packages/app/config");
        write(&source, "repo\n", in_repository);

        for (run, dry_run) in [("preview", true), ("first", false), ("second", false)] {
            let options = DeployOptions {
                dry_run,
                ..Default::default()
            };
            let events = fixture.events(RealFileSystem, options).await;

            let about: Vec<String> = warnings(&events)
                .into_iter()
                .filter(|warning| warning.contains("The mode is used"))
                .collect();
            assert_eq!(
                about.len(),
                usize::from(disagrees.is_some()),
                "{run}: {about:?}"
            );
            if let Some(said) = disagrees {
                let named = source.canonicalize().unwrap().display().to_string();
                assert!(about[0].contains(said), "{run}: {about:?}");
                assert!(
                    about[0].contains(&named) || about[0].contains(&source.display().to_string()),
                    "{run}: {about:?}"
                );
            }
        }
        if let Some(mode) = mode {
            assert_eq!(format!("{:04o}", fixture.holds().1), mode);
        }
    }
}

// The write is the usual one, and a warning says what it leaves open. The mode to give is
// the repository file's own. `new_file` is the mode the umask gives a new file, which
// decides for a target that is not there yet.
#[tokio::test]
async fn an_owner_only_file_deployed_without_a_mode_warns_while_others_can_access_the_target() {
    for (mode, in_repository, new_file, on_target, says) in [
        (
            None,
            0o600,
            0o644,
            None,
            Some("your umask decides whether others can access a new target"),
        ),
        (None, 0o600, 0o600, None, None),
        (None, 0o600, 0o711, None, None),
        (None, 0o600, 0o644, Some(0o644), Some("stays at mode 0644")),
        (None, 0o600, 0o600, Some(0o644), Some("stays at mode 0644")),
        (
            None,
            0o700,
            0o644,
            Some(0o644),
            Some("give the entry mode: \"0700\""),
        ),
        (None, 0o600, 0o644, Some(0o600), None),
        (None, 0o644, 0o644, None, None),
        (Some("0600"), 0o600, 0o644, None, None),
        (Some("0644"), 0o600, 0o644, None, None),
    ] {
        for dry_run in [true, false] {
            let fixture = Fixture::copying(mode);
            let source = fixture.root.join("packages/app/config");
            write(&source, "repo\n", in_repository);
            if let Some(on_target) = on_target {
                fixture.at_target("repo\n", on_target);
            }
            let options = DeployOptions {
                dry_run,
                ..Default::default()
            };

            let fs = PlantsBeforeWrite::answering_new_file_mode(&fixture.target, new_file);

            let events = fixture.events(fs, options).await;

            let case =
                format!("{mode:?}, {in_repository:o}, {new_file:o}, {on_target:?}, {dry_run}");
            let about: Vec<String> = warnings(&events)
                .into_iter()
                .filter(|warning| warning.contains("Only you can access the repository file"))
                .collect();
            assert_eq!(
                about.len(),
                usize::from(says.is_some()),
                "{case}: {about:?}"
            );
            if let Some(says) = says {
                assert!(about[0].contains(says), "{case}: {about:?}");
            }
            if let Some(on_target) = on_target {
                assert_eq!(mode_of(&fixture.target), on_target, "{case}");
            }
        }
    }
}
