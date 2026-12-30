// The sync tools' results as an assistant receives them, with a mock sync
// service behind the tool, and the live one where the token is the question.

use std::{path::PathBuf, sync::Arc, time::Duration};

use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolRequestParams, CallToolResult},
};
use selfie::{
    git::{ChangeType, GitSyncError, PathChange},
    package::event::{
        EventStream, OperationContext, OperationFailure, OperationInfo, OperationResult,
        OperationType, PackageEvent,
    },
    sync_service::{
        LeftOut, LeftOutReason, MockSyncService, PendingCommit, PrepareResult, PushMode,
        PushWarning, SyncError,
        port::{GitFailure, GitStep},
    },
};
use tokio_util::sync::CancellationToken;

use super::{
    SelfieServer, SyncPushParam,
    cancellation_tests::{connected, sh_runner},
    tests::{no_params, server_with, server_wrapping, tool_json},
};
use crate::services::{
    ConcreteDotfileService, ConcreteInstallDeployService, ConcreteService, LiveServices, Scoped,
    ServiceSet,
};

// The live package and dotfile services, with `sync` in place of the live
// sync service for every request.
pub(super) struct MockedSync {
    live: LiveServices,
    sync: Arc<MockSyncService>,
}

impl ServiceSet for MockedSync {
    type Package = ConcreteService;
    type Dotfile = ConcreteDotfileService;
    type InstallDeploy = ConcreteInstallDeployService;
    type Sync = MockSyncService;

    fn for_request(&self, ct: CancellationToken) -> Scoped<Self> {
        let live = self.live.for_request(ct);
        Scoped {
            package: live.package,
            dotfile: live.dotfile,
            install_deploy: live.install_deploy,
            sync: Arc::clone(&self.sync),
        }
    }

    fn shell_fallback(&self) -> Option<&selfie::commands::ShellFallback> {
        self.live.shell_fallback()
    }

    fn config(&self) -> &selfie::config::SelfieConfig {
        self.live.config()
    }
}

// A server over an empty package directory whose sync service is `sync`. The
// tempdir lives as long as the server is used.
pub(super) fn server_mocking(
    sync: MockSyncService,
) -> (tempfile::TempDir, SelfieServer<MockedSync>) {
    let temp = tempfile::TempDir::new().unwrap();
    let sync = Arc::new(sync);
    let server = server_wrapping(
        temp.path(),
        None,
        Some(&temp.path().join("state")),
        sh_runner,
        |live| MockedSync { live, sync },
    );
    (temp, server)
}

fn completed(operation_type: OperationType, result: OperationResult) -> EventStream {
    let event = PackageEvent::Completed {
        operation_info: OperationInfo {
            id: uuid::Uuid::new_v4(),
            operation_type,
            package_name: String::new(),
            environment: "test".to_string(),
            context: OperationContext::default(),
            timestamp: std::time::Instant::now(),
        },
        result,
    };
    Box::pin(futures::stream::iter(vec![event]))
}

fn git_failed(operation_type: OperationType, step: GitStep, error: GitSyncError) -> EventStream {
    completed(
        operation_type,
        OperationResult::Failure(OperationFailure::Git(GitFailure::at(step, error))),
    )
}

fn push(messages: &[(&str, &str)]) -> Parameters<SyncPushParam> {
    Parameters(SyncPushParam {
        batch: false,
        message: None,
        messages: messages
            .iter()
            .map(|(name, message)| ((*name).to_string(), (*message).to_string()))
            .collect(),
        include_ungrouped: false,
        push_waiting: false,
    })
}

fn pending(name: &str) -> PendingCommit {
    PendingCommit {
        name: name.to_string(),
        message: format!("chore({name}): update"),
        files: vec![PathChange::new(
            format!("packages/{name}.yml"),
            ChangeType::Modified,
            false,
        )],
    }
}

fn is_error(result: &CallToolResult) -> bool {
    result.is_error == Some(true)
}

// What the result says of `README.md`, which no package owns.
const UNGROUPED: &str = "1 changed path is not committed, because no package owns it. Use \
     --include-ungrouped to commit it";

fn left_out() -> serde_json::Value {
    serde_json::json!([{ "reason": "no_package", "count": 1, "paths": ["README.md"] }])
}

fn ungrouped() -> PushWarning {
    PushWarning::LeftOut(LeftOut {
        reason: LeftOutReason::NoPackage,
        paths: vec![PathBuf::from("README.md")],
    })
}

// The result holds the first paths left out for each reason, and how many there are.
#[test]
fn left_out_paths_are_capped_and_counted() {
    let names: Vec<String> = (100..125).map(|n| n.to_string()).collect();
    let many = PushWarning::LeftOut(LeftOut {
        reason: LeftOutReason::NestedRepository,
        paths: names.iter().map(PathBuf::from).collect(),
    });

    let replacing = PushWarning::LeftOut(LeftOut {
        reason: LeftOutReason::ReplacesUnowned,
        paths: vec![PathBuf::from("bat/config")],
    });

    let rows = super::left_out_rows(&[many, PushWarning::UnusedMessage, ungrouped(), replacing]);

    assert_eq!(
        serde_json::Value::from(rows),
        serde_json::json!([
            { "reason": "nested_repository", "count": 25, "paths": names[..20] },
            { "reason": "no_package", "count": 1, "paths": ["README.md"] },
            { "reason": "replaces_unowned", "count": 1, "paths": ["bat/config"] },
        ])
    );
}

// The next preparation proposes `pending_commits`, with `ahead` commits waiting.
fn prepares(
    sync: &mut MockSyncService,
    pending_commits: Vec<PendingCommit>,
    ahead: impl Into<Option<usize>>,
    warnings: &[PushWarning],
) {
    let (ahead, warnings) = (ahead.into(), warnings.to_vec());
    sync.expect_prepare_push()
        .times(1)
        .return_once(move |_, _| {
            Box::pin(async move {
                Ok(PrepareResult {
                    pending_commits,
                    ahead,
                    warnings,
                })
            })
        });
}

// A push whose preparation fails comes back as an error result in its own
// shape, which never passes through the event stream, and pushes nothing.
#[tokio::test]
async fn sync_push_reports_a_failed_preparation_with_its_git_label() {
    let mut sync = MockSyncService::new();
    sync.expect_prepare_push()
        .times(1)
        .returning(|_, _| Box::pin(async { Err(SyncError::GitError(GitSyncError::PushRejected)) }));
    sync.expect_execute_push().never();
    let (_temp, server) = server_mocking(sync);

    let result = server.selfie_sync_push(push(&[])).await.unwrap();

    assert!(is_error(&result), "{result:?}");
    assert_eq!(
        tool_json(&result),
        serde_json::json!({
            "status": "error",
            "message": SyncError::GitError(GitSyncError::PushRejected).to_string(),
            "kind": "push_rejected",
        })
    );
}

// A clean tree with nothing ahead pushes nothing and says so, with the
// preparation's warnings. A message changes nothing: no push goes out without it.
#[tokio::test]
async fn sync_push_with_nothing_to_push_runs_no_push() {
    let with_batch_message = Parameters(SyncPushParam {
        batch: true,
        message: Some("mine".to_string()),
        ..push(&[]).0
    });
    for params in [push(&[]), push(&[("bat", "mine")]), with_batch_message] {
        let mut sync = MockSyncService::new();
        prepares(&mut sync, Vec::new(), 0, &[ungrouped()]);
        sync.expect_execute_push().never();
        let (_temp, server) = server_mocking(sync);

        let result = server.selfie_sync_push(params).await.unwrap();

        assert!(!is_error(&result), "{result:?}");
        let json = tool_json(&result);
        assert_eq!(json["status"], "nothing_to_push", "{json}");
        assert_eq!(json["message"], "No package has changes — nothing to push");
        assert_eq!(json["warnings"], serde_json::json!([UNGROUPED]));
        assert_eq!(json["left_out"], left_out());
    }
}

// Commits already ahead of the remote are pushed even when nothing new is
// committed.
#[tokio::test]
async fn sync_push_pushes_commits_already_ahead() {
    let mut sync = MockSyncService::new();
    prepares(&mut sync, Vec::new(), 2, &[]);
    sync.expect_execute_push()
        .times(1)
        .withf(Vec::is_empty)
        .returning(|_| {
            Box::pin(async {
                git_failed(
                    OperationType::SyncPush,
                    GitStep::Push,
                    GitSyncError::PushRejected,
                )
            })
        });
    let (_temp, server) = server_mocking(sync);

    let json = tool_json(&server.selfie_sync_push(push(&[])).await.unwrap());

    assert_ne!(json["status"], "nothing_to_push", "{json}");
    assert_eq!(json["result"]["step"], "push", "{json}");
}

// A message given for one package replaces its generated one and leaves the
// other's alone. A failed push is an error result carrying the step and kind,
// with the preparation's warnings added.
#[tokio::test]
async fn sync_push_applies_the_given_messages_and_reports_a_failed_push() {
    let mut sync = MockSyncService::new();
    prepares(
        &mut sync,
        vec![pending("bat"), pending("fish")],
        0,
        &[ungrouped()],
    );
    sync.expect_execute_push()
        .times(1)
        .withf(|commits| {
            let messages: Vec<&str> = commits.iter().map(|c| c.message.as_str()).collect();
            messages == ["feat(bat): theme", "chore(fish): update"]
        })
        .returning(|_| {
            Box::pin(async {
                git_failed(
                    OperationType::SyncPush,
                    GitStep::Push,
                    GitSyncError::PushRejected,
                )
            })
        });
    let (_temp, server) = server_mocking(sync);

    let result = server
        .selfie_sync_push(push(&[("bat", "feat(bat): theme")]))
        .await
        .unwrap();

    assert!(is_error(&result), "{result:?}");
    let json = tool_json(&result);
    assert_eq!(json["result"]["status"], "failure", "{json}");
    assert_eq!(json["result"]["kind"], "push_rejected", "{json}");
    assert_eq!(json["warnings"], serde_json::json!([UNGROUPED]));
    assert_eq!(json["left_out"], left_out());
}

// A message no commit could take, judged from the arguments alone, is refused
// before the service is asked for anything: the mock expects no call. Each
// refusal names the argument at fault and why.
#[tokio::test]
async fn sync_push_refuses_a_message_it_could_not_use() {
    let given = |batch, message: Option<&str>, messages: &[(&str, &str)]| {
        let Parameters(params) = push(messages);
        Parameters(SyncPushParam {
            batch,
            message: message.map(str::to_string),
            ..params
        })
    };
    for (params, named) in [
        (
            given(false, Some("mine"), &[]),
            ["`message` ", "`batch` is true"],
        ),
        (
            given(true, None, &[("bat", "mine")]),
            ["`messages` ", "`batch` is true"],
        ),
        (given(true, Some(""), &[]), ["`message` ", "blank"]),
        (given(true, Some(" \n\t"), &[]), ["`message` ", "blank"]),
        (
            given(false, None, &[("ant", "mine"), ("bat", " ")]),
            ["`messages` ", "'bat' is blank"],
        ),
        (
            given(false, None, &[("Bat", "one"), ("bat", "two")]),
            ["`messages` ", "'Bat' and 'bat'"],
        ),
    ] {
        let (_temp, server) = server_mocking(MockSyncService::new());

        let result = server.selfie_sync_push(params).await.unwrap();

        assert!(is_error(&result), "{named:?}: {result:?}");
        let json = tool_json(&result);
        assert_eq!(json["status"], "error", "{json}");
        let message = json["message"].as_str().unwrap();
        for words in named {
            assert!(message.contains(words), "{words}: {message}");
        }
    }
}

// A message for a package with nothing to commit is refused before anything is
// committed, whatever else the push would have done, and the refusal lists the
// names that would have matched.
#[tokio::test]
async fn sync_push_refuses_a_message_that_matches_no_pending_commit() {
    for (pending_commits, ahead, listed) in [
        (vec![pending("bat"), pending("fish")], 0, "bat, fish"),
        (Vec::new(), 2, "nothing to commit"),
    ] {
        let mut sync = MockSyncService::new();
        prepares(&mut sync, pending_commits, ahead, &[ungrouped()]);
        sync.expect_execute_push().never();
        let (_temp, server) = server_mocking(sync);

        let result = server
            .selfie_sync_push(push(&[("bat ", "mine"), ("zz", "mine")]))
            .await
            .unwrap();

        assert!(is_error(&result), "{listed}: {result:?}");
        let json = tool_json(&result);
        assert_eq!(json["status"], "error", "{json}");
        let message = json["message"].as_str().unwrap();
        assert!(message.contains("`messages` "), "{message}");
        assert!(message.contains("'bat ', 'zz'"), "{message}");
        assert!(message.contains(listed), "{message}");
        // Why a file has no commit to match, such as one no package owns.
        assert_eq!(json["warnings"], serde_json::json!([UNGROUPED]));
        assert_eq!(json["left_out"], left_out());
    }
}

// The warning about private files says what a refused push did not do and what
// one that went ahead did.
#[tokio::test]
async fn sync_push_words_the_private_file_warning_by_what_the_push_did() {
    for (name, commits, refused) in [
        ("zz", "A push would commit", true),
        ("bat", "This push commits", false),
    ] {
        let mut sync = MockSyncService::new();
        let files = vec![PathBuf::from("bat/netrc")];
        prepares(
            &mut sync,
            vec![pending("bat")],
            0,
            &[PushWarning::Private {
                files,
                because: selfie::package::PrivateBecause::OwnerOnlyMode,
            }],
        );
        sync.expect_execute_push()
            .times(usize::from(!refused))
            .returning(|_| {
                Box::pin(async {
                    completed(
                        OperationType::SyncPush,
                        OperationResult::Success(test_common::plain_success()),
                    )
                })
            });
        let (_temp, server) = server_mocking(sync);

        let result = server
            .selfie_sync_push(push(&[(name, "mine")]))
            .await
            .unwrap();

        assert_eq!(is_error(&result), refused, "{result:?}");
        assert_eq!(
            tool_json(&result)["warnings"],
            serde_json::json!([format!(
                "{commits} the file of a private entry: 'bat/netrc'. Anyone who can read the \
                 remote can read what it pushes, so keep a file that holds a secret out of the \
                 repository."
            )])
        );
    }
}

// The library refuses a batch message with nothing to commit, and the tool words
// it with the argument's name and what pushes the commits already made.
#[tokio::test]
async fn sync_push_refuses_a_batch_message_with_nothing_to_commit() {
    for (ahead, waiting) in [
        (
            Some(1),
            "1 commit is already made and waiting; a call without `message`, or with \
             `push_waiting` true, pushes it",
        ),
        (
            Some(2),
            "2 commits are already made and waiting; a call without `message`, or with \
             `push_waiting` true, pushes them",
        ),
        (
            None,
            "Commits already made cannot be counted; a call without `message`, or with \
             `push_waiting` true, pushes any that are waiting",
        ),
    ] {
        let mut sync = MockSyncService::new();
        sync.expect_prepare_push()
            .times(1)
            .withf(|options, _| {
 matches!(&options.mode, PushMode::Batch { message: Some(m) } if m == "mine")
 })
            .returning(move |_, _| Box::pin(async move { Err(SyncError::UnusedMessage {
                        ahead,
                        warnings: vec![ungrouped()],
                    }) }));
        sync.expect_execute_push().never();
        let (_temp, server) = server_mocking(sync);
        let Parameters(params) = push(&[]);

        let result = server
            .selfie_sync_push(Parameters(SyncPushParam {
                batch: true,
                message: Some("mine".to_string()),
                ..params
            }))
            .await
            .unwrap();

        assert!(is_error(&result), "{result:?}");
        assert_eq!(
            tool_json(&result),
            serde_json::json!({
                "status": "error",
                "message": format!(
                    "`message` has no commit to go on: there is nothing to commit. {waiting}. \
                     Nothing was committed or pushed."
                ),
                "warnings": [UNGROUPED],
                "left_out": left_out(),
            })
        );
    }
}

// `push_waiting` reaches the library, whose answer is pushed as it is: no new
// commit, and its warning in the result. Left out, the option is off.
#[tokio::test]
async fn sync_push_waiting_pushes_and_reports_that_the_message_was_not_used() {
    for asked in [true, false] {
        let mut sync = MockSyncService::new();
        sync.expect_prepare_push()
            .times(1)
            .withf(move |options, _| options.push_waiting == asked)
            .returning(|_, _| {
                Box::pin(async {
                    Ok(PrepareResult {
                        pending_commits: Vec::new(),
                        ahead: Some(1),
                        warnings: vec![PushWarning::UnusedMessage],
                    })
                })
            });
        sync.expect_execute_push()
            .times(1)
            .withf(Vec::is_empty)
            .returning(|_| {
                Box::pin(async {
                    completed(
                        OperationType::SyncPush,
                        OperationResult::Success(test_common::plain_success()),
                    )
                })
            });
        let (_temp, server) = server_mocking(sync);
        let mut arguments = serde_json::json!({ "batch": true, "message": "nightly" });
        if asked {
            arguments["push_waiting"] = true.into();
        }

        let result = server
            .selfie_sync_push(Parameters(serde_json::from_value(arguments).unwrap()))
            .await
            .unwrap();

        assert!(!is_error(&result), "{result:?}");
        assert_eq!(
            tool_json(&result)["warnings"],
            serde_json::json!([
                "The commit message given was not used: there is nothing to commit, so only \
                 commits already made are pushed"
            ])
        );
    }
}

// A push that fails after its commits are made leaves them waiting. The same
// call again has nothing to commit, so its messages are refused, and the refusal
// says what pushes the commits: a call without those names, which then does.
#[tokio::test]
async fn sync_push_retried_after_a_failed_push_says_how_to_push_the_waiting_commits() {
    let mut sync = MockSyncService::new();
    // Each expectation answers one call, in the order they are given.
    prepares(
        &mut sync,
        vec![pending("bat"), pending("fish")],
        0,
        &[ungrouped()],
    );
    prepares(&mut sync, Vec::new(), 2, &[ungrouped()]);
    prepares(&mut sync, Vec::new(), 2, &[ungrouped()]);
    sync.expect_execute_push()
        .times(1)
        .withf(|commits| commits.len() == 2)
        .returning(|_| {
            Box::pin(async {
                git_failed(
                    OperationType::SyncPush,
                    GitStep::Push,
                    GitSyncError::PushRejected,
                )
            })
        });
    sync.expect_execute_push()
        .times(1)
        .withf(Vec::is_empty)
        .returning(|_| {
            Box::pin(async {
                completed(
                    OperationType::SyncPush,
                    OperationResult::Success(test_common::plain_success()),
                )
            })
        });
    let (_temp, server) = server_mocking(sync);
    let messages = [("bat", "mine"), ("fish", "mine too")];

    let failed = server.selfie_sync_push(push(&messages)).await.unwrap();
    assert_eq!(tool_json(&failed)["result"]["kind"], "push_rejected");

    let refused = server.selfie_sync_push(push(&messages)).await.unwrap();
    assert!(is_error(&refused), "{refused:?}");
    assert_eq!(
        tool_json(&refused),
        serde_json::json!({
            "status": "error",
            "message": "`messages` names what this push has no commit for: 'bat', 'fish'; there \
                        is nothing to commit. 2 commits are already made and waiting; a call \
                        without those names pushes them. Nothing was committed or pushed.",
            "warnings": [UNGROUPED],
            "left_out": left_out(),
        })
    );

    let pushed = server.selfie_sync_push(push(&[])).await.unwrap();
    assert!(!is_error(&pushed), "{pushed:?}");
}

// Package names are compared ignoring case, as every other tool compares them.
#[tokio::test]
async fn sync_push_matches_a_message_to_its_package_ignoring_case() {
    let mut sync = MockSyncService::new();
    prepares(
        &mut sync,
        vec![pending("bat"), pending("éclair")],
        0,
        &[ungrouped()],
    );
    sync.expect_execute_push()
        .times(1)
        .withf(|commits| {
            let messages: Vec<&str> = commits.iter().map(|c| c.message.as_str()).collect();
            messages == ["mine", "also mine"]
        })
        .returning(|_| {
            Box::pin(async {
                completed(
                    OperationType::SyncPush,
                    OperationResult::Success(test_common::plain_success()),
                )
            })
        });
    let (_temp, server) = server_mocking(sync);

    let result = server
        .selfie_sync_push(push(&[("BAT", "mine"), ("ÉCLAIR", "also mine")]))
        .await
        .unwrap();

    assert!(!is_error(&result), "{result:?}");
}

// A pull git refused is an error result naming the step and kind.
#[tokio::test]
async fn sync_pull_reports_the_step_and_kind_git_refused() {
    let mut sync = MockSyncService::new();
    sync.expect_pull().times(1).returning(|| {
        Box::pin(async {
            git_failed(
                OperationType::SyncPull,
                GitStep::FastForward,
                GitSyncError::Diverged,
            )
        })
    });
    let (_temp, server) = server_mocking(sync);

    let result = server.selfie_sync_pull(no_params()).await.unwrap();

    assert!(is_error(&result), "{result:?}");
    let json = tool_json(&result);
    assert_eq!(
        (&json["result"]["step"], &json["result"]["kind"]),
        (&"fast_forward".into(), &"diverged".into()),
        "{json}"
    );
}

// Over the protocol, a call reaches the service the server was given: the
// step and kind come from the mock alone.
#[tokio::test]
async fn a_sync_call_over_the_protocol_reaches_the_given_service() {
    let mut sync = MockSyncService::new();
    sync.expect_pull().times(1).returning(|| {
        Box::pin(async {
            git_failed(
                OperationType::SyncPull,
                GitStep::CheckStatus,
                GitSyncError::StagedChanges,
            )
        })
    });
    let (_temp, server) = server_mocking(sync);
    let limit = Duration::from_secs(10);

    let (client, serving) = connected(&server).await;
    let result = tokio::time::timeout(
        limit,
        client.call_tool(CallToolRequestParams::new("selfie_sync_pull")),
    )
    .await
    .expect("the call answered")
    .unwrap();
    let json = tool_json(&result);
    assert_eq!(
        (&json["result"]["step"], &json["result"]["kind"]),
        (&"check_status".into(), &"staged_changes".into()),
        "{json}"
    );

    // A panic in the serving task, such as a failed mock expectation, is
    // reported here rather than lost.
    client.cancel().await.unwrap();
    drop(server);
    tokio::time::timeout(limit, serving)
        .await
        .expect("the server stopped")
        .expect("the server did not panic");
}

// A branch with nothing to sync with is a refusal from pull and a state of its
// own from status, each naming the same condition. Push names it too when it has
// nowhere to go, and otherwise git's refusal, which commits nothing.
#[tokio::test]
async fn a_branch_without_an_upstream_is_named_by_every_sync_tool() {
    // Each state's setup and its label, which all three tools share.
    let states: [(&[&[&str]], &str); 3] = [
        (&[], "no_remote"),
        (&[&["remote", "add", "origin", "/dev/null"]], "no_upstream"),
        (&[&["checkout", "-q", "--detach"]], "detached_head"),
    ];
    for (setup, kind) in states {
        let temp = tempfile::TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        std::fs::create_dir(&packages).unwrap();
        let base: [&[&str]; 2] = [
            &["init", "-q", "-b", "main"],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.example",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        ];
        for args in base.iter().chain(setup) {
            let done = test_common::isolated_git()
                .args(*args)
                .current_dir(&packages)
                .status()
                .unwrap();
            assert!(done.success(), "git {args:?}");
        }
        std::fs::write(
            packages.join("bat.yml"),
            "name: bat\nenvironments:\n  test:\n    install: \"true\"\n",
        )
        .unwrap();
        let server = server_with(&packages, None, Some(&temp.path().join("state")));

        let pushed = server.selfie_sync_push(push(&[])).await.unwrap();
        assert!(is_error(&pushed), "{pushed:?}");
        let pushed = tool_json(&pushed);
        let refused_as = match kind {
            "no_upstream" => "push_refused",
            other => other,
        };
        assert_eq!(pushed["kind"], refused_as, "{pushed}");

        let pulled = server.selfie_sync_pull(no_params()).await.unwrap();
        assert!(is_error(&pulled), "{pulled:?}");
        let pulled = &tool_json(&pulled)["result"];
        assert_eq!(
            (&pulled["step"], &pulled["kind"]),
            (&"check_status".into(), &kind.into()),
        );
        if kind != "no_upstream" {
            assert_eq!(pulled["error"], pushed["message"]);
        }

        let status = server.selfie_sync_status(no_params()).await.unwrap();
        assert!(!is_error(&status), "{status:?}");
        let row = &tool_json(&status)["data"][0];
        assert_eq!(
            (&row["upstream"], &row["upstream_message"]),
            (&kind.into(), &pulled["error"]),
            "{row}"
        );
        assert!(
            row.get("ahead").is_none() && row.get("behind").is_none(),
            "{row}"
        );
    }
}

// With an upstream no fetch keeps a copy of, status gives no counts, and a push
// of a clean tree sends the commit rather than reporting nothing to push.
#[tokio::test]
async fn an_uncounted_upstream_is_named_by_status_and_pushed_to() {
    let temp = tempfile::TempDir::new().unwrap();
    let git = |args: &[&str]| {
        let done = test_common::isolated_git()
            .args(args)
            .current_dir(temp.path())
            .output()
            .unwrap();
        assert!(done.status.success(), "git {args:?}: {done:?}");
        String::from_utf8(done.stdout).unwrap()
    };
    git(&["init", "-q", "--bare", "remote.git"]);
    git(&["init", "-q", "-b", "main", "packages"]);
    let packages = temp.path().join("packages");
    for args in [
        &["config", "user.name", "t"][..],
        &["config", "user.email", "t@t.example"],
        &["config", "commit.gpgsign", "false"],
        &["commit", "-q", "--allow-empty", "-m", "init"],
        &["remote", "add", "-t", "other", "origin", "../remote.git"],
        &["config", "branch.main.remote", "origin"],
        &["config", "branch.main.merge", "refs/heads/main"],
    ] {
        git(&[&["-C", "packages"], args].concat());
    }
    let server = server_with(&packages, None, Some(&temp.path().join("state")));

    let status = tool_json(&server.selfie_sync_status(no_params()).await.unwrap());
    let row = &status["data"][0];
    assert_eq!(row["upstream"], "uncounted", "{row}");
    assert!(
        row["upstream_message"]
            .as_str()
            .is_some_and(|message| message.contains("git remote set-branches --add origin main")),
        "{row}"
    );
    assert!(
        row.get("ahead").is_none() && row.get("behind").is_none(),
        "{row}"
    );

    let pushed = server.selfie_sync_push(push(&[])).await.unwrap();
    assert!(!is_error(&pushed), "{pushed:?}");
    assert_eq!(
        git(&["-C", "remote.git", "rev-parse", "refs/heads/main"]),
        git(&["-C", "packages", "rev-parse", "HEAD"])
    );
}

// A tracking ref of another branch names every commit here, and the remote,
// made again since, has none of them.
#[tokio::test]
async fn a_push_to_a_remote_made_again_sends_what_is_committed() {
    let temp = tempfile::TempDir::new().unwrap();
    let git = |args: &[&str]| {
        let done = test_common::isolated_git()
            .args(args)
            .current_dir(temp.path())
            .output()
            .unwrap();
        assert!(done.status.success(), "git {args:?}: {done:?}");
        String::from_utf8(done.stdout).unwrap()
    };
    git(&["init", "-q", "--bare", "remote.git"]);
    git(&["init", "-q", "-b", "main", "packages"]);
    let packages = temp.path().join("packages");
    for args in [
        &["config", "user.name", "t"][..],
        &["config", "user.email", "t@t.example"],
        &["config", "commit.gpgsign", "false"],
        &["commit", "-q", "--allow-empty", "-m", "init"],
        &["remote", "add", "origin", "../remote.git"],
        &["config", "branch.main.remote", "origin"],
        &["config", "branch.main.merge", "refs/heads/main"],
    ] {
        git(&[&["-C", "packages"], args].concat());
    }
    git(&[
        "-C",
        "packages",
        "update-ref",
        "refs/remotes/origin/dev",
        "HEAD",
    ]);
    let server = server_with(&packages, None, Some(&temp.path().join("state")));

    let pushed = server.selfie_sync_push(push(&[])).await.unwrap();

    assert!(!is_error(&pushed), "{pushed:?}");
    let json = tool_json(&pushed);
    assert_eq!(json["result"]["status"], "success", "{json}");
    assert!(
        json["warnings"][0]
            .as_str()
            .is_some_and(|warning| warning.contains("so this push creates it")),
        "{json}"
    );
    assert_eq!(
        git(&["-C", "remote.git", "rev-parse", "refs/heads/main"]),
        git(&["-C", "packages", "rev-parse", "HEAD"])
    );
}

// With `push.default=current`, git pushes a branch that has no upstream, so the
// tool does too, and status goes on naming the missing upstream.
#[tokio::test]
async fn a_push_git_sends_without_an_upstream_is_not_refused() {
    let temp = tempfile::TempDir::new().unwrap();
    let git = |args: &[&str]| {
        let done = test_common::isolated_git()
            .args(args)
            .current_dir(temp.path())
            .output()
            .unwrap();
        assert!(done.status.success(), "git {args:?}: {done:?}");
        String::from_utf8(done.stdout).unwrap()
    };
    git(&["init", "-q", "--bare", "remote.git"]);
    git(&["init", "-q", "-b", "main", "packages"]);
    let packages = temp.path().join("packages");
    for args in [
        &["config", "user.name", "t"][..],
        &["config", "user.email", "t@t.example"],
        &["config", "commit.gpgsign", "false"],
        &["commit", "-q", "--allow-empty", "-m", "init"],
        &["remote", "add", "origin", "../remote.git"],
        &["config", "push.default", "current"],
    ] {
        git(&[&["-C", "packages"], args].concat());
    }
    let server = server_with(&packages, None, Some(&temp.path().join("state")));

    let pushed = server.selfie_sync_push(push(&[])).await.unwrap();

    assert!(!is_error(&pushed), "{pushed:?}");
    let json = tool_json(&pushed);
    assert_eq!(json["result"]["status"], "success", "{json}");
    assert_eq!(
        git(&["-C", "remote.git", "rev-parse", "refs/heads/main"]),
        git(&["-C", "packages", "rev-parse", "HEAD"])
    );
    let status = tool_json(&server.selfie_sync_status(no_params()).await.unwrap());
    assert_eq!(status["data"][0]["upstream"], "no_upstream", "{status}");
}

// With pushes going to another remote than the upstream's, `ahead` is about the
// push and `behind` about the upstream, and the row names both branches.
#[tokio::test]
async fn status_names_the_branch_each_count_is_about_when_pushes_go_elsewhere() {
    for key in ["remote.pushDefault", "branch.main.pushRemote"] {
        let temp = tempfile::TempDir::new().unwrap();
        let git = |args: &[&str]| {
            let done = test_common::isolated_git()
                .args(args)
                .current_dir(temp.path())
                .output()
                .unwrap();
            assert!(done.status.success(), "git {args:?}: {done:?}");
            String::from_utf8(done.stdout).unwrap()
        };
        git(&["init", "-q", "--bare", "remote.git"]);
        git(&["init", "-q", "--bare", "backup.git"]);
        git(&["init", "-q", "-b", "main", "packages"]);
        let packages = temp.path().join("packages");
        let in_packages = |args: &[&str]| git(&[&["-C", "packages"], args].concat());
        for args in [
            &["config", "user.name", "t"][..],
            &["config", "user.email", "t@t.example"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "-q", "--allow-empty", "-m", "init"],
            &["remote", "add", "origin", "../remote.git"],
            &["remote", "add", "backup", "../backup.git"],
            &["push", "-q", "-u", "origin", "main"],
        ] {
            in_packages(args);
        }
        let server = server_with(&packages, None, Some(&temp.path().join("state")));
        let row = async || {
            let status = server.selfie_sync_status(no_params()).await.unwrap();
            tool_json(&status)["data"][0].clone()
        };

        // One remote for both leaves the row as it is.
        let row_of_one = row().await;
        assert_eq!(row_of_one["ahead"], 0, "{row_of_one}");
        for field in ["push", "push_remote", "upstream_remote"] {
            assert!(row_of_one.get(field).is_none(), "{field}: {row_of_one}");
        }

        in_packages(&["config", key, "backup"]);
        let absent = row().await;
        assert_eq!(absent["push"], "not_there", "{absent}");
        assert!(absent.get("ahead").is_none(), "{absent}");
        assert_eq!(absent["behind"], 0, "{absent}");
        assert!(
            absent["push_message"]
                .as_str()
                .is_some_and(|message| message.contains("'main' on remote 'backup'")),
            "{absent}"
        );

        let pushed = server.selfie_sync_push(push(&[])).await.unwrap();
        assert!(!is_error(&pushed), "{pushed:?}");
        assert_eq!(
            git(&["-C", "backup.git", "rev-parse", "refs/heads/main"]),
            in_packages(&["rev-parse", "HEAD"])
        );
        let again = server.selfie_sync_push(push(&[])).await.unwrap();
        assert_eq!(tool_json(&again)["status"], "nothing_to_push");

        // Two commits wait for the backup, and the upstream has both and one more.
        for message in ["one", "two", "three"] {
            in_packages(&["commit", "-q", "--allow-empty", "-m", message]);
        }
        in_packages(&["push", "-q", "origin", "main"]);
        in_packages(&["reset", "-q", "--hard", "HEAD~1"]);
        let row = row().await;
        let fields = [
            "push",
            "ahead",
            "push_remote",
            "push_branch",
            "upstream",
            "behind",
            "upstream_remote",
            "upstream_branch",
        ];
        let found: Vec<_> = fields.iter().map(|field| row[field].clone()).collect();
        assert_eq!(
            serde_json::Value::from(found),
            serde_json::json!([
                "counted", 2, "backup", "main", "tracked", 1, "origin", "main"
            ]),
            "{key}"
        );
        assert!(row.get("push_message").is_none(), "{row}");
    }
}

// Sync status runs its drift check on the request's dotfile service, so a
// canceled request is reported as canceled rather than completing.
#[tokio::test]
async fn sync_status_stops_with_its_request() {
    let temp = tempfile::TempDir::new().unwrap();
    let packages = temp.path().join("packages");
    std::fs::create_dir(&packages).unwrap();
    let init = test_common::isolated_git()
        .args(["init", "--quiet"])
        .current_dir(&packages)
        .status()
        .unwrap();
    assert!(init.success());
    let server = server_with(&packages, None, Some(&temp.path().join("state")));

    // The control: the same repository, uncanceled, gives a status.
    let json = tool_json(
        &server
            .for_request(CancellationToken::new())
            .selfie_sync_status(no_params())
            .await
            .unwrap(),
    );
    assert_ne!(json["result"]["status"], "canceled", "{json}");
    assert!(
        json["data"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["type"] == "sync_repo_status")),
        "{json}"
    );

    let canceled = CancellationToken::new();
    canceled.cancel();
    let json = tool_json(
        &server
            .for_request(canceled)
            .selfie_sync_status(no_params())
            .await
            .unwrap(),
    );
    assert_eq!(json["result"]["status"], "canceled", "{json}");
}
