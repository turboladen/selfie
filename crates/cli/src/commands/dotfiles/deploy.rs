//! Deploy command handler for deploying dotfiles
//!
//! This module handles the `selfie dotfiles deploy` CLI command, which deploys
//! dotfiles defined in package YAML files to their target
//! locations on the system.

use crate::terminal_text::{Literal, Prose, Shown, lit, noted, shown};
use std::sync::{Arc, Mutex};

use selfie::package::event::{ConflictReport, DotfileSource, ModeDifference, PlannedEntry};

use selfie::dotfile_service::diff::unified_diff;
use selfie::dotfile_service::port::{
    ConflictDetail, ConflictResolution, ConflictResolver, DeployOptions, DotfileService,
};
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::{
    cli::DeployArgs,
    commands::common::create_dotfile_service,
    config::CliConfig,
    display_manager::{Channel, Choice, Diff, DisplayManager, PromptFailure, shorten_path},
    entry_rows::{EntryOutcome, EntryRow},
    event_processor::{EventProcessor, Exit, PrivateDiffs},
    source_paths::{force_heading, head_package, relative_text},
};

/// What [`InteractiveConflictResolver::reveal`] displays.
enum RevealBody {
    /// A unified diff between the current target and the resolved output.
    Diff(String),
    /// Neither value can be rendered as text; their sizes, and nothing else.
    Binary { incoming: usize, current: usize },
}

/// Build what `reveal` shows for a secret-bearing conflict: a unified diff for
/// UTF-8 content, byte counts for anything else.
// A diff rather than both values in full. At context radius 3 only the changed
// hunks print, so a credentials file with one rotated token puts one line into
// scrollback instead of the whole file twice, and it answers the question the
// prompt poses -- "rotated or hand-edited?".
//
// A property of the reveal path, not the event path: events have no diff to
// carry, which is why the non-revealing summary exists.
//
// Non-UTF-8 content takes neither path -- raw bytes can emit control sequences
// and mangle the session. This makes revealing smaller, not safe.
fn reveal_body(incoming: &[u8], current: &[u8], target: &str) -> RevealBody {
    // Old is the target and new is the resolved output, matching the direction
    // the repository-file conflict path already uses.
    match (std::str::from_utf8(current), std::str::from_utf8(incoming)) {
        (Ok(current_text), Ok(incoming_text)) => RevealBody::Diff(unified_diff(
            current_text,
            incoming_text,
            target,
            "resolved output",
        )),
        _ => RevealBody::Binary {
            incoming: incoming.len(),
            current: current.len(),
        },
    }
}

/// Interactive conflict resolver that prompts the user via the terminal.
///
/// For an ordinary file this shows the diff and asks whether to overwrite the
/// target. For a private entry, it
/// shows a summary of each side's shape and additionally offers to reveal the
/// content.
pub(crate) struct InteractiveConflictResolver {
    display: DisplayManager,
    private_diffs: PrivateDiffs,
    // The conflicts skipped because there was no terminal to ask on.
    unasked: Arc<Mutex<Unasked>>,
}

/// Conflicts left as they are because there was no terminal to ask on, by what
/// would settle them.
#[derive(Debug, Default)]
pub(crate) struct Unasked {
    /// Repository-file conflicts, which `--yes` overwrites.
    files: usize,
    /// Conflicts of private entries that copy a repository file, which only a
    /// terminal can accept.
    private: usize,
    /// Secret-bearing conflicts, which only a terminal can accept.
    secrets: usize,
    /// How many conflicts of any kind each package of an install had, in the order
    /// the packages were deployed. A deploy, which names no package, has none.
    by_package: Vec<(String, usize)>,
}

impl Unasked {
    /// Count one more conflict of `package`.
    fn count_for(&mut self, package: String) {
        // An install deploys its packages one after another, so a package's
        // conflicts are counted together.
        match self.by_package.last_mut() {
            Some((last, count)) if *last == package => *count += 1,
            _ => self.by_package.push((package, 1)),
        }
    }

    /// Tell the user of `package install` how to settle what was left unasked, one
    /// package at a time.
    // One line for every kind: an install has no flag that settles any of them. Each
    // line's command names its package, since a deploy without a name would also
    // deploy packages that failed to install or had no part in the run.
    pub(crate) fn report_after_install(&self, display: &DisplayManager) {
        for (package, count) in &self.by_package {
            let count = *count;
            let line = shown!(
                "{} {} left as {} with no terminal to ask on.",
                count,
                crate::formatters::plural(count, lit!("conflict was"), lit!("conflicts were")),
                crate::formatters::plural(count, lit!("it is"), lit!("they are"))
            );
            display.print_suggestion(
                match crate::received::deploy_command(display.global_options(), package) {
                    Some(command) => noted(
                        shown!(
                            "{} Settle {} in a terminal with: {}",
                            line,
                            crate::formatters::plural(count, lit!("it"), lit!("them")),
                            command
                        ),
                        &command,
                    ),
                    None => line,
                },
            );
        }
    }

    /// Tell the user what settles each kind left unasked.
    fn report(&self, display: &DisplayManager) {
        let Self {
            files,
            private,
            secrets,
            by_package: _,
        } = *self;
        if files > 0 {
            display.print_suggestion(shown!(
                "{} {} left as {} with no terminal to ask on. Pass --yes to overwrite {}.",
                files,
                crate::formatters::plural(files, lit!("conflict was"), lit!("conflicts were")),
                crate::formatters::plural(files, lit!("it is"), lit!("they are")),
                crate::formatters::plural(files, lit!("it"), lit!("them"))
            ));
        }
        if private > 0 {
            display.print_suggestion(shown!(
                "{} {} a private file and {} left with no terminal to ask on. \
                 Only a terminal can accept one; --yes does not.",
                private,
                crate::formatters::plural(
                    private,
                    lit!("conflict involves"),
                    lit!("conflicts involve")
                ),
                crate::formatters::plural(private, lit!("was"), lit!("were"))
            ));
        }
        if secrets > 0 {
            display.print_suggestion(shown!(
                "{} secret-bearing {} left as {} with no terminal to ask on. Only a \
                 terminal can accept one; --yes does not.",
                secrets,
                crate::formatters::plural(secrets, lit!("conflict was"), lit!("conflicts were")),
                crate::formatters::plural(secrets, lit!("it is"), lit!("they are"))
            ));
        }
    }
}

/// Which conflict is being asked about, and so what accepting costs.
// A type rather than a flag: the two kinds make opposite promises about the
// target's current content, and one shared label cannot carry both.
#[derive(Clone, Copy)]
enum Prompt {
    /// A repository file. Content the write would destroy is copied aside first.
    RepositoryFile,
    /// The repository file of a private entry.
    /// The write copies aside what it would destroy, as for any other.
    PrivateFile {
        /// Whether to offer showing the diff, which is hidden.
        reveal: bool,
    },
    /// A secret-bearing entry. Nothing is copied aside, ever.
    Secret {
        /// Whether to offer showing the two values.
        reveal: bool,
    },
}

impl Prompt {
    /// What accepting does, including what becomes of the current content.
    fn accept_label(self) -> Literal {
        match self {
            // "anything it would destroy" rather than "the current content": the
            // target can come to hold the repository's content while the prompt is
            // open, and then there is nothing to copy.
            Self::RepositoryFile | Self::PrivateFile { .. } => {
                lit!("Accept (overwrite target; anything it would destroy is copied aside first)")
            }
            Self::Secret { .. } => {
                lit!("Accept (overwrite target; no copy of the current one is kept)")
            }
        }
    }
}

/// What the conflict prompt's answer asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Skip,
    Accept,
    Reveal,
}

impl InteractiveConflictResolver {
    /// A resolver asking on `display`, with the count of the conflicts it could
    /// not ask about, which it adds to as the run goes.
    pub(crate) fn new(
        display: &DisplayManager,
        private_diffs: PrivateDiffs,
    ) -> (Arc<Self>, Arc<Mutex<Unasked>>) {
        let unasked = Arc::new(Mutex::new(Unasked::default()));
        let resolver = Self {
            display: display.clone(),
            private_diffs,
            unasked: Arc::clone(&unasked),
        };
        (Arc::new(resolver), unasked)
    }

    /// Ask how to resolve, offering reveal only for a conflict that asked for it.
    ///
    /// Accept is never the default, and reveal is never reachable by accepting a
    /// default: both require a deliberate selection.
    fn prompt(&self, kind: Prompt) -> Option<Answer> {
        let mut choices = vec![
            Choice::labeled(lit!("Skip (keep target as-is)"), Answer::Skip),
            Choice::labeled(kind.accept_label(), Answer::Accept),
        ];
        let reveal = match kind {
            Prompt::RepositoryFile => None,
            Prompt::PrivateFile { reveal } => {
                reveal.then(|| lit!("Show the hidden diff, then choose"))
            }
            Prompt::Secret { reveal } => reveal.then(|| lit!("Reveal the two values, then choose")),
        };
        if let Some(label) = reveal {
            choices.push(Choice::labeled(label, Answer::Reveal));
        }

        self.answered(
            self.display
                .select(lit!("How should this conflict be resolved?"), &choices),
            |unasked| match kind {
                Prompt::RepositoryFile => unasked.files += 1,
                Prompt::PrivateFile { .. } => unasked.private += 1,
                Prompt::Secret { .. } => unasked.secrets += 1,
            },
        )
    }

    /// The answer a prompt got, or `None` when it got none. No terminal, or
    /// one too small, counts the conflict with `unasked`.
    fn answered<T>(
        &self,
        answer: Result<T, PromptFailure>,
        unasked: impl FnOnce(&mut Unasked),
    ) -> Option<T> {
        match answer {
            Ok(answer) => Some(answer),
            // The prompt has already canceled the run.
            Err(PromptFailure::Interrupted) => None,
            Err(PromptFailure::NoTerminal | PromptFailure::TooSmall) => {
                if let Ok(mut count) = self.unasked.lock() {
                    unasked(&mut count);
                    if let PrivateDiffs::HiddenByInstall(underway) = &self.private_diffs
                        && let Some(package) = underway.name()
                    {
                        count.count_for(package);
                    }
                }
                None
            }
            Err(PromptFailure::Unreadable(error)) => {
                self.display.print_error(shown!(
                    "Could not read the answer, so the conflict is left as it is: {}",
                    crate::received::sentence(error)
                ));
                None
            }
        }
    }

    /// Whether the user confirms a reveal, after `warning`, which names what stays
    /// behind once the content is shown.
    // Each warning names scrollback and session capture specifically: those persist
    // beyond selfie's control and are the actual residual risk of showing a
    // credential at all.
    fn confirms_reveal(&self, warning: Literal, question: Literal) -> bool {
        self.display.print_warning(warning);
        // Reveal is offered only on a terminal, so this prompt is never unasked.
        self.answered(self.display.confirm(question, false), |_| {})
            .unwrap_or(false)
    }

    /// Show the difference between the two values, after an explicit confirmation.
    ///
    /// Output goes through `DisplayManager`, which writes straight to the
    /// terminal. It must not be routed through `tracing`, which would put the
    /// values in the log file.
    fn reveal(&self, incoming: &[u8], current: &[u8], target: &str) {
        if !self.confirms_reveal(
            lit!(
                "This prints secret values to your terminal. They will remain in scrollback and \
                 in any session recording or shared screen."
            ),
            lit!("Show values?"),
        ) {
            return;
        }

        match reveal_body(incoming, current, target) {
            RevealBody::Diff(diff) => self.display.print_diff(Diff::new(&diff)),
            RevealBody::Binary { incoming, current } => self.display.println(shown!(
                "Content is not valid UTF-8, so it cannot be shown as a diff or printed \
                 safely.\n  resolved output : {} bytes\n  current target  : {} bytes",
                incoming,
                current
            )),
        }
    }

    /// Ask about a conflict whose content is hidden, letting the user see it with
    /// `reveal` and then asking again. `prompt` is the question, with or without the
    /// offer to reveal.
    fn ask_hidden(
        &self,
        prompt: impl Fn(bool) -> Prompt,
        reveal: impl FnOnce(),
    ) -> ConflictResolution {
        // Reveal is offered only when stdout is a terminal as well as stderr: the
        // content prints on stdout, and a redirected stdout would put it in a file.
        let mut answer = self.prompt(prompt(self.display.is_tty()));
        if answer == Some(Answer::Reveal) {
            reveal();
            if self.display.is_canceled() {
                return ConflictResolution::Skip;
            }
            // Ask again, without offering reveal a second time.
            answer = self.prompt(prompt(false));
        }
        match answer {
            Some(Answer::Accept) => ConflictResolution::Accept,
            _ => ConflictResolution::Skip,
        }
    }
}

impl InteractiveConflictResolver {
    /// Say what each answer does to the mode of `target`, before the question is asked.
    // With no terminal nothing is asked, and the event that follows says what became of
    // the mode. With stdout redirected, the line goes where the question does.
    fn print_pending_mode(&self, target: &str, mode: Option<ModeDifference>) {
        let Some(difference) = mode.filter(|_| self.display.can_prompt()) else {
            return;
        };
        let line = crate::received::mode_at_prompt(target, difference);
        if self.display.is_tty() {
            self.display.println(shown!("  {}", line));
        } else {
            self.display.print_warning(line);
        }
    }

    /// Print the conflict's row in the entry table, with its base directory
    /// named inside the block.
    // The heading is forced: the blank line and the diff set this block apart
    // from the rows above it, so the block names its own base directory.
    // `force_heading` records it as the stream's last heading, so the next row
    // under the same base prints none. The library calls the resolver only after
    // the processor has printed every earlier row.
    fn print_conflict_row(&self, source: &DotfileSource, target: &str) {
        let _block = self.display.hold_block();
        // A blank line first, so the block's diff and prompt do not read as part
        // of the row above.
        self.display.println(lit!(""));
        if let Some(base) = source.base() {
            force_heading(&self.display, Channel::Stdout, base.kind, &base.directory);
        }
        head_package(&self.display, Channel::Stdout);
        self.display.print_entry_row(
            Channel::Stdout,
            &EntryRow {
                outcome: EntryOutcome::Conflict,
                source: relative_text(source),
                target: shorten_path(target),
                detail: None,
            },
        );
        // The prompt asks on stderr. With stdout redirected, the row and the
        // diff land in the file, so the prompt's own stream names the target.
        if self.display.can_prompt() && !self.display.is_tty() {
            self.display
                .print_warning(shown!("Conflict: {}", shorten_path(target)));
        }
    }
}

impl ConflictResolver for InteractiveConflictResolver {
    fn planned(&self, entries: &[PlannedEntry]) {
        self.display.plan_entry_columns(entries);
    }

    fn resolve(&self, target: &str, detail: ConflictDetail<'_>) -> ConflictResolution {
        match detail {
            ConflictDetail::File {
                source,
                report,
                mode,
            } => {
                self.print_conflict_row(source, target);
                self.private_diffs.print_under_row(report, &self.display);
                self.print_pending_mode(target, mode);

                match report {
                    ConflictReport::Private { diff, .. }
                        if !matches!(self.private_diffs, PrivateDiffs::Shown) =>
                    {
                        self.ask_hidden(
                            |reveal| Prompt::PrivateFile { reveal },
                            || {
                                if self.confirms_reveal(
                                    lit!(
                                        "This prints a private file to your terminal. \
                                         It will remain in scrollback and in any session \
                                         recording or shared screen."
                                    ),
                                    lit!("Show the diff?"),
                                ) {
                                    self.display.print_diff(Diff::new(diff.as_str()));
                                }
                            },
                        )
                    }
                    _ => {
                        let prompt = match report {
                            ConflictReport::Private { .. } => Prompt::PrivateFile { reveal: false },
                            _ => Prompt::RepositoryFile,
                        };
                        match self.prompt(prompt) {
                            Some(Answer::Accept) => ConflictResolution::Accept,
                            _ => ConflictResolution::Skip,
                        }
                    }
                }
            }

            ConflictDetail::Secret {
                source,
                summary,
                incoming,
                current,
                mode,
            } => {
                self.print_conflict_row(source, target);
                self.display.println(Shown::from(Prose::new(summary)));
                self.print_pending_mode(target, mode);

                self.ask_hidden(
                    |reveal| Prompt::Secret { reveal },
                    || self.reveal(incoming, current, target),
                )
            }
        }
    }
}

/// The completion summary deploy renders itself, if it renders this one.
///
/// `Some` only for a clean success, which deploy prints as info (blue) rather
/// than success (green) so it does not blend with diff additions. Anything else
/// takes the default rendering, which prints it at the level of its verdict.
fn summary_to_render(
    result: &selfie::package::event::OperationResult,
) -> Option<&selfie::package::event::OperationSuccess> {
    match result {
        selfie::package::event::OperationResult::Success(success)
            if success.outcome() == selfie::package::event::Outcome::Clean =>
        {
            Some(success)
        }
        _ => None,
    }
}

/// Handle the deploy command
///
/// Creates a `DotfileServiceImpl` over the package and standalone dotfiles
/// repositories and delegates to `deploy_all` or `deploy` based on whether a
/// package name was given. Events are processed through the standard
/// `EventProcessor`.
pub(crate) async fn handle_deploy(
    args: &DeployArgs,
    config: &CliConfig,
    display: &DisplayManager,
    cancellation_token: CancellationToken,
) -> Exit {
    let private_diffs = if args.show_private_diffs {
        PrivateDiffs::Shown
    } else {
        PrivateDiffs::Hidden
    };
    let (resolver, unasked) = InteractiveConflictResolver::new(display, private_diffs.clone());
    let options = DeployOptions {
        dry_run: args.dry_run,
        auto_accept: args.yes,
        conflict_resolver: Some(resolver),
    };

    // The shared constructor, so deploy runs provider commands under the same
    // shell as install and check.
    let service = create_dotfile_service(config, cancellation_token);

    let event_stream = if let Some(name) = &args.name {
        info!("Deploying dotfiles for package: {}", name);
        service.deploy(name, options).await
    } else {
        info!("Deploying all dotfiles");
        service.deploy_all(options).await
    };

    let display_for_handler = display.clone();
    let processor = EventProcessor::new(display.clone()).with_private_diffs(private_diffs);
    let result = processor
        .process_events(event_stream, |event| match event {
            // The prompt already showed a conflict the resolver declined.
            selfie::package::event::PackageEvent::DotfileConflict { declined, .. } => *declined,

            selfie::package::event::PackageEvent::Completed { result, .. } => {
                match summary_to_render(result) {
                    Some(success) => {
                        display_for_handler.print_info(crate::received::success(success));
                        true
                    }
                    None => false,
                }
            }
            _ => false,
        })
        .await;

    // The summary counts every conflict; this says what settles the ones
    // nobody was asked about.
    if let Ok(unasked) = unasked.lock() {
        unasked.report(display);
    }

    result.exit
}

#[cfg(test)]
mod tests {
    use super::*;
    use selfie::package::event::{ConflictDiff, PrivateDiff};

    // Each label must say its own half and not the other's: accepting a
    // repository-file conflict is recoverable and accepting a secret one is not,
    // and a reader deciding has to be told which. Asserting what a label must
    // *not* say is what catches a copy-paste between the two arms, which a test
    // that only checks the prompt appeared cannot see.
    #[test]
    fn each_accept_label_says_what_happens_to_the_current_content() {
        let repository = Prompt::RepositoryFile.accept_label().as_str();
        let secret = Prompt::Secret { reveal: false }.accept_label().as_str();

        assert!(
            repository.contains("copied aside") && !repository.contains("no copy"),
            "{repository}"
        );
        assert!(
            !repository.contains("the current content"),
            "a conflict whose two sides already hold the same content keeps no copy, \
             so the label must not promise one: {repository}"
        );
        assert!(
            secret.contains("no copy") && !secret.contains("copied aside"),
            "{secret}"
        );
        assert_eq!(
            Prompt::Secret { reveal: true }.accept_label().as_str(),
            secret,
            "offering to reveal must not change what accepting costs"
        );
    }

    // The prompt names the conflicting file's base directory inside its own
    // block, since it cannot rely on a heading the event processor printed.
    #[test]
    fn the_prompt_names_the_base_directory_inside_its_block() {
        use selfie::package::event::{BaseKind, RepoPath, SourceBase};

        let display = DisplayManager::new(false);
        let resolver = InteractiveConflictResolver {
            display: display.clone(),
            private_diffs: PrivateDiffs::Hidden,
            unasked: Arc::default(),
        };
        let source = DotfileSource::File(RepoPath {
            base: Some(SourceBase {
                kind: BaseKind::PackageDirectory,
                directory: "/r/packages".into(),
            }),
            path: "bat/config".into(),
        });

        resolver.print_conflict_row(&source, "~/.config/bat/config");

        let lines: Vec<String> = display
            .printed()
            .into_iter()
            .map(|(_, line)| line)
            .collect();
        assert_eq!(
            lines,
            vec![
                String::new(),
                "Packages: /r/packages".to_string(),
                "conflict      bat/config → ~/.config/bat/config".to_string()
            ]
        );
    }

    // The row after the prompt is headed against the prompt's heading: under
    // the same base it prints none, and under another base it prints that one.
    #[test]
    fn the_row_after_the_prompt_is_headed_against_the_prompts_heading() {
        use selfie::package::event::{BaseKind, RepoPath, SourceBase};

        let under = |kind, directory: &str, path: &str| {
            DotfileSource::File(RepoPath {
                base: Some(SourceBase {
                    kind,
                    directory: directory.into(),
                }),
                path: path.into(),
            })
        };
        let display = DisplayManager::new(false);
        resolver(&display).print_conflict_row(
            &under(BaseKind::PackageDirectory, "/r/packages", "bat/config"),
            "~/.config/bat/config",
        );
        let printed = || display.printed().len();
        let after_prompt = printed();

        crate::source_paths::label(
            &display,
            Channel::Stdout,
            &under(BaseKind::PackageDirectory, "/r/packages", "fd/ignore"),
        );
        assert_eq!(printed(), after_prompt, "{:?}", display.printed());

        crate::source_paths::label(
            &display,
            Channel::Stdout,
            &under(BaseKind::DotfilesDirectory, "/r/dotfiles", "zshrc"),
        );
        assert_eq!(
            display.printed().last().map(|(_, line)| line.as_str()),
            Some("Dotfiles: /r/dotfiles"),
            "{:?}",
            display.printed()
        );
    }

    // The prompt's heading and source line wait for a block another printer
    // holds, so neither can land inside it.
    #[test]
    fn the_prompt_prints_its_source_as_one_block() {
        use selfie::package::event::{BaseKind, RepoPath, SourceBase};

        let display = DisplayManager::new(false);
        let resolver = InteractiveConflictResolver {
            display: display.clone(),
            private_diffs: PrivateDiffs::Hidden,
            unasked: Arc::default(),
        };
        let source = DotfileSource::File(RepoPath {
            base: Some(SourceBase {
                kind: BaseKind::DotfilesDirectory,
                directory: "/r/dotfiles".into(),
            }),
            path: "zshrc".into(),
        });

        let held = display.hold_block();
        let printer = std::thread::spawn(move || resolver.print_conflict_row(&source, "~/.zshrc"));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(display.printed().is_empty(), "{:?}", display.printed());
        drop(held);
        printer.join().unwrap();

        assert_eq!(display.printed().len(), 3, "{:?}", display.printed());
    }

    fn source() -> DotfileSource {
        DotfileSource::File(selfie::package::event::RepoPath {
            base: None,
            path: "creds.tpl".into(),
        })
    }

    fn resolver(display: &DisplayManager) -> InteractiveConflictResolver {
        InteractiveConflictResolver {
            display: display.clone(),
            private_diffs: PrivateDiffs::Hidden,
            unasked: Arc::default(),
        }
    }

    fn resolve_secret(resolver: &InteractiveConflictResolver) -> ConflictResolution {
        let source = source();
        resolver.resolve(
            "~/.creds",
            ConflictDetail::Secret {
                source: &source,
                summary: "1 field differs",
                incoming: b"new",
                current: b"old",
                mode: None,
            },
        )
    }

    // The resolver lays out its conflict row from the plan the library hands
    // it, before any event reaches the processor, so a conflict on the first
    // entry lines up with the rows after it.
    #[test]
    fn planned_sets_the_columns_before_any_event() {
        use selfie::package::event::PlannedEntry;

        let display = DisplayManager::new(false);
        let resolver = resolver(&display);
        resolver.planned(&[
            PlannedEntry {
                source: source(),
                target: "/h/.creds".to_string(),
            },
            PlannedEntry {
                source: DotfileSource::Command("echo a-longer-command".to_string()),
                target: "/h/.a-much-longer-target".to_string(),
            },
        ]);

        resolver.print_conflict_row(&source(), "/h/.creds");

        let lines: Vec<String> = display.printed().into_iter().map(|(_, l)| l).collect();
        // Padded to the planned command's width, 30 columns.
        assert_eq!(
            lines,
            vec![
                String::new(),
                format!("conflict      {:<30} → /h/.creds", "creds.tpl")
            ]
        );
    }

    // The prompt asks on stderr, so when stdout is not a terminal the target
    // is named there too; on a terminal the row already shows it.
    #[test]
    fn a_prompt_with_stdout_redirected_names_its_target_on_stderr() {
        use crate::display_manager::answer;

        let redirected = DisplayManager::new(false).answering(vec![answer(0_usize)]);
        resolver(&redirected).print_conflict_row(&source(), "/h/.creds");
        let on_stderr: Vec<String> = redirected
            .printed()
            .into_iter()
            .filter(|(channel, _)| *channel == Channel::Stderr)
            .map(|(_, line)| line)
            .collect();
        assert_eq!(on_stderr, vec!["Conflict: /h/.creds".to_string()]);

        let terminal = DisplayManager::new(false)
            .drawing_as_a_terminal()
            .answering(vec![answer(0_usize)]);
        resolver(&terminal).print_conflict_row(&source(), "/h/.creds");
        assert!(
            terminal
                .printed()
                .iter()
                .all(|(channel, _)| *channel == Channel::Stdout),
            "{:?}",
            terminal.printed()
        );
    }

    // Ctrl+C at the conflict prompt cancels the run and leaves the target.
    #[test]
    fn ctrl_c_at_the_conflict_prompt_cancels_the_run() {
        use crate::display_manager::ctrl_c;

        let token = CancellationToken::new();
        let display = DisplayManager::new(false)
            .with_cancellation(token.clone())
            .answering(vec![ctrl_c()]);
        let resolver = resolver(&display);
        let source = source();

        let resolution = resolver.resolve(
            "~/.creds",
            ConflictDetail::File {
                source: &source,
                report: &ConflictReport::Diff(ConflictDiff::new(String::new())),
                mode: None,
            },
        );

        assert!(matches!(resolution, ConflictResolution::Skip));
        assert!(token.is_cancelled());
    }

    // A terminal that fails mid-answer leaves the conflict, and says so.
    #[test]
    fn an_unreadable_answer_skips_the_conflict_and_says_why() {
        let failed = Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "gone").into());
        let token = CancellationToken::new();
        let display = DisplayManager::new(false)
            .with_cancellation(token.clone())
            .answering(vec![failed]);
        let resolver = resolver(&display);
        let source = source();

        let resolution = resolver.resolve(
            "~/.creds",
            ConflictDetail::File {
                source: &source,
                report: &ConflictReport::Diff(ConflictDiff::new(String::new())),
                mode: None,
            },
        );

        assert!(matches!(resolution, ConflictResolution::Skip));
        assert!(!token.is_cancelled());
        assert!(
            display
                .printed()
                .iter()
                .any(|(_, line)| line.starts_with("Could not read the answer")),
            "{:?}",
            display.printed()
        );
    }

    // Asks about a private entry's conflict, on a terminal
    // that gives `answers`, and returns the answer and everything printed.
    fn resolve_private(
        private_diffs: PrivateDiffs,
        display: DisplayManager,
    ) -> (ConflictResolution, String) {
        let resolver = InteractiveConflictResolver {
            private_diffs,
            ..resolver(&display)
        };
        let report = ConflictReport::Private {
            because: selfie::package::PrivateBecause::OwnerOnlyMode,
            diff: PrivateDiff::new("@@ -1 +1 @@\n-token\n+x\n".to_string()),
            resolved_lines: 1,
            current_lines: 1,
        };
        let resolution = resolver.resolve(
            "~/.npmrc",
            ConflictDetail::File {
                source: &source(),
                report: &report,
                mode: None,
            },
        );
        let printed: Vec<String> = display.printed().into_iter().map(|(_, l)| l).collect();
        (resolution, printed.join("\n"))
    }

    // The question comes with what each answer does to the mode, on the stream the
    // question is asked on. Nothing is said when nobody can be asked.
    #[test]
    fn a_conflict_is_asked_about_with_its_mode_change() {
        use crate::display_manager::answer;

        let mode = |found: &str, wanted: &str| ModeDifference {
            found: found.parse().unwrap(),
            wanted: wanted.parse().unwrap(),
        };
        let accepting = "accepting also changes the mode of /h/.creds from 0600 to 0644";
        for (mode, expected) in [
            (Some(mode("0600", "0644")), Some(accepting)),
            (
                Some(mode("0644", "0600")),
                Some("either choice changes the mode of /h/.creds from 0644 to 0600"),
            ),
            (
                Some(mode("0644", "0700")),
                Some(
                    "either choice changes the mode of /h/.creds from 0644 to 0600, and accepting \
                     makes it 0700",
                ),
            ),
            (None, None),
        ] {
            let answering = || DisplayManager::new(false).answering(vec![answer(0_usize)]);
            for secret in [false, true] {
                for (display, asked_on) in [
                    (answering().drawing_as_a_terminal(), Some(Channel::Stdout)),
                    (answering(), Some(Channel::Stderr)),
                    (DisplayManager::new(false), None),
                ] {
                    let source = source();
                    let report = ConflictReport::Diff(ConflictDiff::new(String::new()));
                    let detail = if secret {
                        ConflictDetail::Secret {
                            source: &source,
                            summary: "1 field differs",
                            incoming: b"new",
                            current: b"old",
                            mode,
                        }
                    } else {
                        ConflictDetail::File {
                            source: &source,
                            report: &report,
                            mode,
                        }
                    };
                    resolver(&display).resolve("/h/.creds", detail);

                    let printed = display.printed();
                    let said: Vec<_> = printed
                        .iter()
                        .filter(|(_, line)| line.contains("the mode of"))
                        .map(|(channel, line)| (*channel, line.trim()))
                        .collect();
                    let expected: Vec<_> = asked_on.into_iter().zip(expected).collect();
                    assert_eq!(said, expected, "secret: {secret}");
                }
            }
        }
    }

    // The content is printed only once the user picked the third choice and
    // confirmed it. The question is then asked again.
    #[test]
    fn a_hidden_diff_is_shown_only_when_asked_for_and_confirmed() {
        use crate::display_manager::answer;

        let terminal = || DisplayManager::new(false).drawing_as_a_terminal();
        for (answers, accepted, shown) in [
            (vec![answer(1_usize)], true, false),
            (
                vec![answer(2_usize), answer(false), answer(0_usize)],
                false,
                false,
            ),
            (
                vec![answer(2_usize), answer(true), answer(1_usize)],
                true,
                true,
            ),
        ] {
            let (resolution, printed) =
                resolve_private(PrivateDiffs::Hidden, terminal().answering(answers));

            assert_eq!(
                resolution == ConflictResolution::Accept,
                accepted,
                "{printed}"
            );
            assert_eq!(printed.contains("-token"), shown, "{printed}");
            assert!(printed.contains("--show-private-diffs"), "{printed}");
        }
    }

    // With the flag, the diff is there before the question, and nothing is left to
    // reveal.
    #[test]
    fn a_shown_private_diff_is_asked_about_like_any_other() {
        use crate::display_manager::answer;

        let display = DisplayManager::new(false)
            .drawing_as_a_terminal()
            .answering(vec![answer(1_usize)]);
        let (resolution, printed) = resolve_private(PrivateDiffs::Shown, display);

        assert_eq!(resolution, ConflictResolution::Accept);
        assert!(printed.contains("-token"), "{printed}");
        assert!(!printed.contains("--show-private-diffs"), "{printed}");
    }

    // Ctrl+C at "Show values?" cancels the run; it is not a "No".
    #[test]
    fn ctrl_c_at_the_reveal_confirmation_cancels_the_run() {
        use crate::display_manager::{answer, ctrl_c};

        let token = CancellationToken::new();
        let display = DisplayManager::new(false)
            .with_cancellation(token.clone())
            .drawing_as_a_terminal()
            .answering(vec![answer(2_usize), ctrl_c()]);
        let resolver = resolver(&display);

        assert!(matches!(
            resolve_secret(&resolver),
            ConflictResolution::Skip
        ));
        assert!(token.is_cancelled());
    }

    // Ctrl+C at the conflict prompt asked again after a reveal cancels the run.
    #[test]
    fn ctrl_c_at_the_prompt_after_a_reveal_cancels_the_run() {
        use crate::display_manager::{answer, ctrl_c};

        let token = CancellationToken::new();
        let display = DisplayManager::new(false)
            .with_cancellation(token.clone())
            .drawing_as_a_terminal()
            .answering(vec![answer(2_usize), answer(false), ctrl_c()]);
        let resolver = resolver(&display);

        assert!(matches!(
            resolve_secret(&resolver),
            ConflictResolution::Skip
        ));
        assert!(token.is_cancelled());
    }

    const SECRET: &str = "s3cr3t-rotated-token";

    // A credentials file with one changed field among many — the driving case.
    fn multi_field(token: &str) -> String {
        format!(
            "---\n\
             :rubygems_api_key: {token}\n\
             filler_two: unchanged-two\n\
             filler_three: unchanged-three\n\
             filler_four: unchanged-four\n\
             filler_five: unchanged-five\n\
             far_away_marker: UNCHANGED-AND-DISTANT\n"
        )
    }

    use selfie::package::event::{OperationResult, OperationSuccess, StepCount};

    fn deployed(refused_count: usize) -> OperationResult {
        OperationResult::Success(OperationSuccess::DotfilesDeployed {
            deployed_count: 0,
            up_to_date_count: 0,
            dry_run: None,
            conflict_count: 0,
            refused_count,
            failed_count: 0,
            orphan_count: 0,
            environment: "test".to_string(),
            steps_completed: StepCount::new(1, 1),
        })
    }

    // A clean success is rendered here and never reaches the default handler.
    #[test]
    fn a_clean_success_is_rendered_by_deploys_own_handler() {
        assert!(summary_to_render(&deployed(0)).is_some());
    }

    // A success carrying a refusal is handed on, so it prints as an error rather
    // than as deploy's informational summary.
    #[test]
    fn a_success_carrying_a_refusal_falls_through_to_the_default_handler() {
        assert!(summary_to_render(&deployed(1)).is_none());
    }

    // Control: failures were always handed on, and still are.
    #[test]
    fn a_failure_falls_through_to_the_default_handler() {
        let failure = OperationResult::Failure(test_common::worded_failure("boom"));
        assert!(summary_to_render(&failure).is_none());
    }

    #[test]
    fn revealing_a_rotated_field_shows_a_diff_not_both_files() {
        let current = multi_field("old-token");
        let incoming = multi_field(SECRET);

        let RevealBody::Diff(diff) = reveal_body(
            incoming.as_bytes(),
            current.as_bytes(),
            "~/.gem/credentials",
        ) else {
            panic!("expected a diff for UTF-8 content");
        };

        // The change itself is shown — that is the point of revealing.
        assert!(diff.contains(SECRET), "got: {diff}");
        assert!(diff.contains("old-token"), "got: {diff}");

        // But the untouched remainder is not. This is the whole saving: with two
        // full dumps, every line below would appear twice in scrollback.
        assert!(
            !diff.contains("UNCHANGED-AND-DISTANT"),
            "a line far from the change must not reach scrollback: {diff}"
        );
    }

    #[test]
    fn a_reveal_diff_is_labeled_with_the_target_and_the_resolved_output() {
        let current = multi_field("old-token");
        let incoming = multi_field(SECRET);

        let RevealBody::Diff(diff) = reveal_body(
            incoming.as_bytes(),
            current.as_bytes(),
            "~/.gem/credentials",
        ) else {
            panic!("expected a diff");
        };

        assert!(diff.contains("--- ~/.gem/credentials"), "got: {diff}");
        assert!(diff.contains("+++ resolved output"), "got: {diff}");
    }

    #[test]
    fn non_utf8_content_is_reported_by_size_rather_than_diffed_or_dumped() {
        // An SSH key blob or similar. Diffing the lossy form produces garbage and
        // dumping the bytes can emit terminal control sequences.
        let incoming = [0x00u8, 0xff, 0xfe, 0x1b, b'[', b'2', b'J'];
        let current = [0x00u8, 0xff];

        let body = reveal_body(&incoming, &current, "~/.ssh/id_ed25519");

        match body {
            RevealBody::Binary {
                incoming: i,
                current: c,
            } => {
                assert_eq!(i, 7);
                assert_eq!(c, 2);
            }
            RevealBody::Diff(diff) => {
                panic!("binary content must not be diffed, got: {diff}")
            }
        }
    }

    #[test]
    fn one_non_utf8_side_is_enough_to_refuse_the_diff() {
        // Rotating a text credential to a binary one, or the reverse.
        let incoming = [0xffu8, 0xfe];
        let current = "readable\n";

        assert!(matches!(
            reveal_body(&incoming, current.as_bytes(), "~/.x"),
            RevealBody::Binary { .. }
        ));
        assert!(matches!(
            reveal_body(current.as_bytes(), &incoming, "~/.x"),
            RevealBody::Binary { .. }
        ));
    }

    #[test]
    fn a_single_value_secret_still_reveals_both_values() {
        // Documented as no saving and no harm: a one-line secret's diff shows
        // both values in full. Asserted so the limitation stays visible.
        let RevealBody::Diff(diff) = reveal_body(b"new-token\n", b"old-token\n", "~/.token") else {
            panic!("expected a diff");
        };

        assert!(diff.contains("new-token"), "got: {diff}");
        assert!(diff.contains("old-token"), "got: {diff}");
    }
}
