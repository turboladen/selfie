//! A sentence the library words, as the CLI shows it: [`Prose`], from one of
//! the library's own values or from a string the library hands over as a
//! sentence, or a [`Shown`] built from a library value's parts.

use std::fmt::Display;

use selfie::package::event::{OperationType, SpecStatus};
use selfie::parts::{Composed, GlobalOptions, Part, Parts, Program, Subcommand, SuggestedCommand};
use selfie::yaml::ParseFailure;

use crate::terminal_text::{
    Command, DisplayPath, Literal, Name, Output, Prose, Shown, all_noted, lit, shown,
};

/// A library value whose `Display` is a sentence the CLI shows as [`Prose`].
///
/// Implemented for the library's errors and outcomes, never for a string: a
/// string the library hands over as a sentence goes to [`message`], and a value
/// whose sentence is built from parts goes to [`composed`].
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not one of the library's values, so sentence() cannot take it",
    label = "a string the library hands over as a sentence goes to message(), and a value built from parts to composed()"
)]
pub(crate) trait Sentence: Display + sealed::Seal {}

mod sealed {
    pub trait Seal {}
}

macro_rules! sentences {
    ($($library:ty),+ $(,)?) => {
        $(
            impl sealed::Seal for $library {}
            impl Sentence for $library {}
        )+
    };
}

sentences!(
    OperationType,
    ParseFailure,
    SpecStatus,
    selfie::yaml::SerializeFailure,
    std::io::Error,
);

impl<T: Sentence + ?Sized> sealed::Seal for &T {}
impl<T: Sentence + ?Sized> Sentence for &T {}

/// `value`'s sentence, as the library words it, without a trailing line
/// break.
pub(crate) fn sentence(value: impl Sentence) -> Prose {
    message(value.to_string())
}

/// `text`, a sentence the library hands over as a string, such as a warning's
/// message or a refusal's suggestion, without a trailing line break.
pub(crate) fn message(text: impl AsRef<str>) -> Prose {
    Prose::new(text.as_ref().trim_end_matches(['\r', '\n']))
}

/// `value`'s sentence, as the library words it: its parts [`rendered`].
pub(crate) fn composed(value: &impl Composed) -> Shown {
    rendered(&value.parts())
}

/// `parts` as the CLI shows them: a name as a [`Name`], a path as a
/// [`DisplayPath`], another program's text one [`Name`] per line, what a
/// command printed as [`Output`], a command selfie suggests as [`suggested`] shows it, a spec's command on one line with
/// its line breaks and tabs escaped, and the words around them as [`Prose`].
/// Line breaks at the end of a sentence that ends in words are left out, as
/// [`message`] leaves them out; a name or a path shows its own line breaks
/// escaped.
///
/// A command that has a note is followed by it, under the line that holds the
/// command.
/// Show a value whose parts can hold a command at the end of its line, or the
/// last note lands under text that is not its own.
pub(crate) fn rendered(parts: &Parts) -> Shown {
    // The line that holds a command ends at the first line break in a clause
    // after it, or at the end of the sentence, and its notes go there.
    let mut parts = parts.into_iter().peekable();
    let mut line: Vec<Shown> = Vec::new();
    let mut commands: Vec<Command> = Vec::new();
    while let Some(part) = parts.next() {
        // No catch-all, so a part the library adds must choose here how it
        // is shown.
        match part {
            Part::Text(clause) => {
                // Trimmed before it is escaped, so a CR before the LF goes too.
                let clause: &str = if parts.peek().is_none() {
                    clause.trim_end_matches(['\r', '\n'])
                } else {
                    clause
                };
                match clause.split_once('\n') {
                    Some((head, rest)) if !commands.is_empty() => {
                        line.push(Prose::new(head).into());
                        let held = noted_line(std::mem::take(&mut line), &mut commands);
                        line.push(shown!("{}\n", held));
                        line.push(Prose::new(rest).into());
                    }
                    _ => line.push(Prose::new(clause).into()),
                }
            }
            Part::Name(name) => line.push(Name::new(name).into()),
            // Each line a name, so every character that reads as another shows
            // escaped, while the foreign text's own line breaks stay line
            // breaks. The line breaks at its end go, so blank lines it ended
            // with do not push the rest of the sentence onto a line of its own.
            Part::Foreign(text) => {
                let text = text.as_str().trim_end_matches(['\r', '\n']);
                line.push(Shown::join(text.lines().map(Name::new), lit!("\n")));
            }
            // Its first line ends the line that holds a command before it, so that
            // command's note goes under it.
            Part::Output(text) => {
                let mut shown = Output::reason(text).into_iter();
                line.extend(shown.next().map(Shown::from));
                let rest: Vec<Output> = shown.collect();
                if !rest.is_empty() {
                    let held = noted_line(std::mem::take(&mut line), &mut commands);
                    line.push(shown!("{}\n", held));
                    line.push(Shown::join(rest, lit!("\n")));
                }
            }
            Part::Path(path) => line.push(DisplayPath::of(path).into()),
            Part::Command(command) => {
                let shown = suggested(command);
                line.push(shown.clone().into());
                commands.push(shown);
            }
            // On one line inside a sentence, a line break or a tab shown as an
            // escape, so the sentence stays one line and its note follows it.
            Part::SpecCommand(command) => {
                let shown = Command::one_line(command.as_str());
                line.push(shown.clone().into());
                commands.push(shown);
            }
        }
    }
    noted_line(line, &mut commands)
}

// `line` joined, followed by the note of each of `commands`, which it holds,
// in order. Empties `commands`.
fn noted_line(line: Vec<Shown>, commands: &mut Vec<Command>) -> Shown {
    let noted = all_noted(
        Shown::join(line, lit!("")),
        &commands.iter().collect::<Vec<_>>(),
    );
    commands.clear();
    noted
}

/// The command that deploys the dotfiles of the spec `name` alone, repeating
/// `options`, or `None` when no shell word can carry the name.
pub(crate) fn deploy_command(options: &GlobalOptions, name: &str) -> Option<Command> {
    SuggestedCommand::deploy(options, name)
        .as_ref()
        .map(suggested)
}

/// `command`, a command the library suggests, as the CLI shows it: its
/// program's words, a selfie command's global options after the first, then the
/// words of its operands.
pub(crate) fn suggested(command: &SuggestedCommand) -> Command {
    // The library quoted the operand or operands when it built the command, so
    // the words are shown as they are and never quoted again.
    // No catch-all, so a program the library adds fails to compile here until
    // the CLI says how to show it.
    match command.program() {
        Program::Selfie(subcommand) => {
            Command::with_quoted(lit!("selfie"), selfie_words(subcommand), command)
        }
        Program::MakeDirectory => {
            Command::with_quoted(lit!("mkdir"), &[lit!("-p"), lit!("--")], command)
        }
        Program::GitPushUpstream => {
            Command::with_quoted(lit!("git"), &[lit!("push"), lit!("-u")], command)
        }
        Program::GitTrackUpstream => {
            Command::with_quoted(lit!("git"), &[lit!("branch"), lit!("-u")], command)
        }
        Program::GitRemoveTrackingRef => {
            Command::with_quoted(lit!("git"), &[lit!("branch"), lit!("-dr")], command)
        }
        Program::GitFetchBranch => Command::with_quoted(
            lit!("git"),
            &[lit!("remote"), lit!("set-branches"), lit!("--add")],
            command,
        ),
    }
}

// The words after `selfie` that run `subcommand` on a command line.
fn selfie_words(subcommand: Subcommand) -> &'static [Literal] {
    // `lit!` takes a literal token, so these words cannot be read from the
    // library's spelling; the parity test that every suggested command reads as
    // its Display is what keeps the two in step.
    const DEPLOY: &[Literal] = &[lit!("dotfiles"), lit!("deploy")];
    const CHECK: &[Literal] = &[lit!("package"), lit!("check")];
    const INSTALL: &[Literal] = &[lit!("package"), lit!("install")];
    const TRACK: &[Literal] = &[lit!("dotfiles"), lit!("track")];
    // No catch-all, so a subcommand the library adds fails to compile here
    // until the CLI says how to show it.
    match subcommand {
        Subcommand::DotfilesDeploy => DEPLOY,
        Subcommand::PackageCheck => CHECK,
        Subcommand::PackageInstall => INSTALL,
        Subcommand::DotfilesTrack => TRACK,
    }
}
