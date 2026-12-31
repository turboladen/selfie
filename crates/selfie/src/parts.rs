//! A library sentence as typed parts, so a caller can tell selfie's words from
//! the values they name.
//!
//! A [`Composed`] value's sentence is its [`parts`](Composed::parts), and its
//! `Display` writes those parts as they are. A caller that shows the sentence to
//! a person can instead render each part by what it is, such as escaping a name
//! as a name wherever it appears.

use std::borrow::Cow;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

/// One piece of a library sentence: selfie's words, or a value they name.
///
/// A part says what a value is, never how to show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part<'a> {
    /// selfie's words, a count it formats, or text from outside selfie read as
    /// a sentence, such as an I/O error's message.
    Text(Cow<'a, str>),
    /// An environment, package or spec name.
    Name(Cow<'a, str>),
    /// A path, including one spelled as a spec spells it, such as `~/.bashrc`.
    Path(Cow<'a, Path>),
    /// A command for the user to run.
    Command(SuggestedCommand),
    /// Text another program or library wrote, such as git's error, which can
    /// quote a path or a name selfie cannot pull out as a part of its own.
    Foreign(ForeignText<'a>),
    /// What a command a spec runs printed, quoted inside a sentence, such as a
    /// failed command's stderr. It keeps where its middle was cut.
    // The bounded text itself, so an adapter can clean the two kept ends apart.
    // Cleaned as one line, a carriage return after the cut would erase the
    // marker and the head's last line.
    Output(Cow<'a, crate::commands::BoundedText>),
    /// A command a spec's author wrote, such as an install or check command.
    SpecCommand(SpecCommandText),
}

/// A command a spec's author wrote, as a sentence carries it: shell text of any
/// shape, without the line breaks at its end, bounded to the length a
/// diagnostic keeps of it.
///
/// Built only inside `selfie`, and always bounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecCommandText(String);

impl SpecCommandText {
    // `command`, keeping both its ends and eliding its middle when it is longer
    // than a `BoundedText` keeps.
    pub(crate) fn of(command: &str) -> Self {
        Self::within(command, crate::commands::runner::MAX_BOUNDED_BYTES)
    }

    // `command`, bounded to its `share` of a sentence's bound.
    pub(crate) fn within(command: &str, share: usize) -> Self {
        let command = without_final_line_breaks(command);
        Self(crate::commands::runner::own_words_within(command, share))
    }

    /// `command`, bounded as selfie bounds a spec's command, for building
    /// messages in tests.
    #[cfg(any(test, feature = "with_mocks"))]
    #[must_use]
    pub fn for_tests(command: &str) -> Self {
        Self::of(command)
    }

    /// The command, as bounded.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// `command` without the line breaks at its end, `\n` or `\r\n`, which a YAML
/// block scalar leaves there. A `\r` that no `\n` follows is part of what runs,
/// so it stays.
#[must_use]
pub fn without_final_line_breaks(mut command: &str) -> &str {
    while let Some(rest) = command.strip_suffix('\n') {
        command = rest.strip_suffix('\r').unwrap_or(rest);
    }
    command
}

/// Text another program or library wrote, as a sentence carries it.
///
/// Built only by this module's builders, each from the one source that has
/// already guarded its text, such as a redacted git message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignText<'a>(Cow<'a, str>);

impl<'a> ForeignText<'a> {
    /// `text`, as another program's text, for building messages in tests.
    #[cfg(any(test, feature = "with_mocks"))]
    #[must_use]
    pub fn for_tests(text: impl Into<Cow<'a, str>>) -> Self {
        Self(text.into())
    }

    /// The text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn into_owned(self) -> ForeignText<'static> {
        ForeignText(Cow::Owned(self.0.into_owned()))
    }

    fn borrowed(&self) -> ForeignText<'_> {
        ForeignText(Cow::Borrowed(&self.0))
    }
}

impl fmt::Display for ForeignText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A `selfie` subcommand a sentence offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subcommand {
    /// `selfie dotfiles deploy`.
    DotfilesDeploy,
    /// `selfie dotfiles track`.
    DotfilesTrack,
    /// `selfie package check`.
    PackageCheck,
    /// `selfie package install`.
    PackageInstall,
}

impl Subcommand {
    // The subcommand as it is typed, such as `dotfiles deploy`.
    fn word(self) -> &'static str {
        match self {
            Self::DotfilesDeploy => "dotfiles deploy",
            Self::DotfilesTrack => "dotfiles track",
            Self::PackageCheck => "package check",
            Self::PackageInstall => "package install",
        }
    }
}

/// What a suggested command runs, before its operand or operands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    /// `selfie` and a subcommand.
    Selfie(Subcommand),
    /// `mkdir -p --`, which creates a directory and every directory above it.
    MakeDirectory,
    /// `git push -u`, which pushes a branch and makes it track where it went.
    GitPushUpstream,
    /// `git branch -u`, which makes the current branch track another.
    GitTrackUpstream,
    /// `git remote set-branches --add`, which adds a branch to those a remote
    /// fetches.
    GitFetchBranch,
    /// `git branch -dr`, which removes a remote-tracking branch and nothing on
    /// the remote.
    GitRemoveTrackingRef,
}

impl fmt::Display for Program {
    /// Writes the words before the operand or operands: `selfie dotfiles deploy`,
    /// `mkdir -p --`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Selfie(subcommand) => write!(f, "selfie {}", subcommand.word()),
            Self::MakeDirectory => f.write_str("mkdir -p --"),
            Self::GitPushUpstream => f.write_str("git push -u"),
            Self::GitTrackUpstream => f.write_str("git branch -u"),
            Self::GitFetchBranch => f.write_str("git remote set-branches --add"),
            Self::GitRemoveTrackingRef => f.write_str("git branch -dr"),
        }
    }
}

/// The global options a run was given on its command line that decide which
/// repository, state and environment it acts on, held as the shell words that
/// give them again.
///
/// Every `selfie` command a run suggests repeats them, so that the command acts
/// on what the run acted on. The default is a run that was given none.
// Shared, since every suggested command holds a copy and an event's result can
// hold a command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GlobalOptions(Arc<GivenOptions>);

#[derive(Debug, Default, PartialEq, Eq)]
struct GivenOptions {
    directories: String,
    environment: String,
    // The flags whose value is not text, so no command can repeat them.
    unwritable: Vec<&'static str>,
}

impl GlobalOptions {
    /// The options that give `given` again, each value quoted as one shell word.
    /// A blank value counts as not given. `None` when a value holds NUL, which no
    /// shell word can carry. An option whose value is not valid UTF-8 is left out,
    /// and [`unwritable`](Self::unwritable) names it.
    ///
    /// Pass each value as the user typed it, and none from a configuration file,
    /// which the suggested command reads for itself.
    #[must_use]
    pub fn repeating(given: &crate::config::Overrides) -> Option<Self> {
        // Named field by field, so an override added to the type does not compile
        // until it is repeated here.
        let crate::config::Overrides {
            environment,
            package_directory,
            dotfiles_directory,
            state_directory,
        } = given;
        let mut unwritable = Vec::new();
        let mut option = |flag: &'static str, value: Option<&std::ffi::OsStr>| match value {
            Some(value) if !crate::config::is_blank(value) => {
                // Its lossy text would name another path, and a command naming
                // another state directory acts as if nothing were deployed.
                let Some(text) = value.to_str() else {
                    unwritable.push(flag);
                    return Some(String::new());
                };
                crate::fs::shell_option(flag, text)
            }
            _ => Some(String::new()),
        };
        let directories = [
            ("--package-directory", package_directory),
            ("--dotfiles-directory", dotfiles_directory),
            ("--state-directory", state_directory),
        ]
        .into_iter()
        .map(|(flag, path)| option(flag, path.as_ref().map(|path| path.as_os_str())))
        .collect::<Option<Vec<_>>>()?;
        let environment = option("--environment", environment.as_ref().map(AsRef::as_ref))?;
        Some(Self(Arc::new(GivenOptions {
            directories: spaced(directories.iter().map(String::as_str)),
            environment,
            unwritable,
        })))
    }

    /// These options less `--environment`, for a command that names an environment
    /// of its own.
    #[must_use]
    pub fn without_environment(&self) -> Self {
        Self(Arc::new(GivenOptions {
            directories: self.0.directories.clone(),
            environment: String::new(),
            unwritable: self.0.unwritable.clone(),
        }))
    }

    /// The flags the run was given that are left out here, because their value is
    /// not valid UTF-8. Tell the user to repeat each by hand beside any command
    /// that holds these options, which otherwise acts on the configured directory.
    #[must_use]
    pub fn unwritable(&self) -> &[&'static str] {
        &self.0.unwritable
    }

    /// Whether these options add nothing to a command.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.directories.is_empty() && self.0.environment.is_empty()
    }
}

impl fmt::Display for GlobalOptions {
    /// Writes the options as a command line takes them, or nothing when there are
    /// none.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&spaced([&*self.0.directories, &*self.0.environment]))
    }
}

// `words` joined by spaces, less the empty ones.
fn spaced<'a>(words: impl IntoIterator<Item = &'a str>) -> String {
    let words: Vec<&str> = words.into_iter().filter(|word| !word.is_empty()).collect();
    words.join(" ")
}

/// A command a sentence suggests the user run: a [`Program`] and its operands,
/// such as a spec name or a path, held as the shell words that pass them. A
/// `selfie` command also holds the [`GlobalOptions`] of the run suggesting it.
///
/// Its operands always have those words, so the command can always be written
/// out to run as shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestedCommand {
    program: Program,
    // Empty for a program other than selfie.
    options: GlobalOptions,
    word: String,
}

impl SuggestedCommand {
    /// The command running `selfie dotfiles deploy` on `operand`, quoted as one shell word
    /// after `--` when it starts with a dash, or `None` when `operand` holds
    /// NUL, which no shell word can carry.
    #[must_use]
    pub fn deploy(options: &GlobalOptions, operand: &str) -> Option<Self> {
        crate::fs::shell_operand(operand)
            .map(|word| Self::selfie(options, Subcommand::DotfilesDeploy, word))
    }

    /// The command running `selfie dotfiles deploy` on every spec.
    #[must_use]
    pub fn deploy_all(options: &GlobalOptions) -> Self {
        Self::selfie(options, Subcommand::DotfilesDeploy, String::new())
    }

    fn selfie(options: &GlobalOptions, subcommand: Subcommand, word: String) -> Self {
        Self {
            program: Program::Selfie(subcommand),
            options: options.clone(),
            word,
        }
    }

    // A command of a program other than selfie, which takes none of its options.
    fn other(program: Program, word: String) -> Self {
        Self {
            program,
            options: GlobalOptions::default(),
            word,
        }
    }

    /// The command that runs `operation` again, for an install, with what it was
    /// asked for, and for the check of one package. An install that names no
    /// package is one of every package. `None` for any other operation, and when
    /// the package name holds NUL, which no shell word can carry. The name is
    /// quoted as one shell word, after `--` when it starts with a dash.
    ///
    /// The command of a dry run is the one without `--dry-run`.
    #[must_use]
    pub fn for_operation(
        options: &GlobalOptions,
        operation: &crate::package::event::OperationInfo,
    ) -> Option<Self> {
        use crate::package::event::OperationType;

        let name = operation.package_name.as_str();
        match operation.operation_type {
            OperationType::PackageInstall => {
                Self::install(options, name, operation.context.install)
            }
            OperationType::PackageCheck if !name.is_empty() => crate::fs::shell_operand(name)
                .map(|word| Self::selfie(options, Subcommand::PackageCheck, word)),
            _ => None,
        }
    }

    /// The command that installs the package `name` as `asked`, or every package
    /// when `name` is empty. `None` when `name` holds NUL.
    pub(crate) fn install(
        options: &GlobalOptions,
        name: &str,
        asked: crate::package::event::InstallAsked,
    ) -> Option<Self> {
        // Flags stand first, since everything after a `--` is read as an operand.
        // `--all` installs no recommends and refuses the flag that says so.
        let mut words: Vec<String> = [
            (asked.skip_recommends && !name.is_empty(), "--no-recommends"),
            (asked.deploy_dotfiles, "--deploy-dotfiles"),
            (name.is_empty(), "--all"),
        ]
        .into_iter()
        .filter(|(given, _)| *given)
        .map(|(_, flag)| flag.to_string())
        .collect();
        if !name.is_empty() {
            words.push(crate::fs::shell_operand(name)?);
        }
        Some(Self::selfie(
            options,
            Subcommand::PackageInstall,
            words.join(" "),
        ))
    }

    /// The command tracking `target` into the package `spec`, each quoted as one
    /// shell word, or `None` when either holds NUL. Neither is read as an option
    /// when it starts with a dash.
    #[must_use]
    pub fn track_for_package(options: &GlobalOptions, spec: &str, target: &str) -> Option<Self> {
        let package = crate::fs::shell_option("--package", spec)?;
        let target = crate::fs::shell_operand(target)?;
        Some(Self::selfie(
            options,
            Subcommand::DotfilesTrack,
            format!("{package} {target}"),
        ))
    }

    /// The command tracking a file into a package, with a placeholder for each,
    /// for a sentence that knows neither.
    #[must_use]
    pub fn track_some_file(options: &GlobalOptions) -> Self {
        Self::selfie(
            options,
            Subcommand::DotfilesTrack,
            "<file> --package <name>".to_string(),
        )
    }

    /// The command creating the directory at `path`, quoted as shell words
    /// that expand to it with a leading `~/` left outside the quotes, or `None`
    /// when `path` holds NUL or is not valid UTF-8.
    #[must_use]
    pub fn make_directory(path: &Path) -> Option<Self> {
        // `--` ends mkdir's option list. Without it a directory named `-p` or
        // `-foo` is read as options, so the command fails or creates something
        // the user did not ask for.
        crate::fs::shell_quote(path).map(|word| Self::other(Program::MakeDirectory, word))
    }

    /// The command pushing `branch` to `remote` and making that its upstream, or
    /// `None` when either holds NUL.
    #[must_use]
    pub fn push_upstream(remote: &str, branch: &str) -> Option<Self> {
        crate::fs::shell_operands(&[remote, branch])
            .map(|word| Self::other(Program::GitPushUpstream, word))
    }

    /// The command making the branch of the same name on `remote` the upstream
    /// of `branch`, which has to be checked out, or `None` when either holds
    /// NUL.
    #[must_use]
    pub fn track_upstream(remote: &str, branch: &str) -> Option<Self> {
        crate::fs::shell_operand(&format!("{remote}/{branch}"))
            .map(|word| Self::other(Program::GitTrackUpstream, word))
    }

    /// The command adding `branch` to those `git fetch` keeps a copy of from
    /// `remote`, or `None` when either holds NUL.
    #[must_use]
    pub fn fetch_branch(remote: &str, branch: &str) -> Option<Self> {
        crate::fs::shell_operands(&[remote, branch])
            .map(|word| Self::other(Program::GitFetchBranch, word))
    }

    /// The command removing the remote-tracking branch `name`, such as
    /// `origin/main`, or `None` when it holds NUL.
    #[must_use]
    pub fn remove_tracking_ref(name: &str) -> Option<Self> {
        crate::fs::shell_operand(name).map(|word| Self::other(Program::GitRemoveTrackingRef, word))
    }

    /// What it runs.
    #[must_use]
    pub fn program(&self) -> Program {
        self.program
    }

    /// The global options that follow `selfie`. None for another program.
    #[must_use]
    pub fn options(&self) -> &GlobalOptions {
        &self.options
    }

    /// The shell words that pass the operands, as a command line shows them.
    /// Empty when the command has none.
    #[must_use]
    pub fn word(&self) -> &str {
        &self.word
    }
}

impl fmt::Display for SuggestedCommand {
    /// Writes the program's words, with a `selfie` command's global options after
    /// `selfie`, then the words of its operands.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let options = self.options.to_string();
        let line = match self.program {
            Program::Selfie(subcommand) => {
                spaced(["selfie", &options, subcommand.word(), &self.word])
            }
            program => spaced([&*program.to_string(), &self.word]),
        };
        f.write_str(&line)
    }
}

// `Word` and `Cause` require this trait, which only this module can name, so
// each has all its implementations here.
mod sealed {
    pub trait Sealed {}
}

/// A value that is selfie's own words whatever it holds: a number, a file mode,
/// or an enum whose every variant has a fixed label.
#[diagnostic::on_unimplemented(
    message = "`{Self}` may hold a value a sentence has to name as a part",
    note = "use the builder for what it is: `name`, `path`, `spec_command`, `output` or `cause`"
)]
// A type that owns run-time text cannot be `Copy`, so one that gains a field for
// some no longer compiles as a `Word`, whatever its `Display` writes.
pub(crate) trait Word: fmt::Display + Copy + sealed::Sealed {}

/// An error whose text describes a failure and names no value, so a sentence
/// can quote it as words.
// An operating system's error, through std, is a description and a number.
// `ParseFailure` holds selfie's vocabulary and what its gate lets through of the
// parser's. Those two can own text, so they are listed apart, and the list holds
// every other one to `Copy`, which rules that out. An error that names a path or
// a name, or wraps one of these, is `Composed` instead, so the sentence takes its
// parts.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not known to name no value",
    note = "word it from parts and `append` those"
)]
pub(crate) trait Cause: fmt::Display + sealed::Sealed {}

// `owns_text` lists the types that can own text written at run time, each for a
// reason the trait gives. Any other has to be `Copy`, which such a type cannot be.
macro_rules! impl_sealed {
    ($trait:ident: $($type:ty),* $(,)? ; owns_text: $($audited:ty),* $(,)?) => {
        const _: () = {
            const fn owns_no_text<T: Copy>() {}
            $(owns_no_text::<$type>();)*
        };
        impl_sealed!($trait: $($type,)* $($audited,)*);
    };
    ($trait:ident: $($type:ty),* $(,)?) => {
        $(impl sealed::Sealed for $type {} impl $trait for $type {})*
        impl<T: $trait + ?Sized> $trait for &T {}
    };
}
impl<T: sealed::Sealed + ?Sized> sealed::Sealed for &T {}
impl_sealed!(
    Word:
    u32,
    u64,
    usize,
    i32,
    std::num::NonZero<usize>,
    crate::commands::OutputStream,
    crate::dotfile_service::Recorded,
    crate::fs::FileMode,
    crate::package::event::SpecStatus,
    crate::package::port::RefusedChange,
);
impl_sealed!(
    Cause:
    std::str::Utf8Error,
    crate::yaml::SerializeFailure,
    url::ParseError;
    owns_text:
    std::io::Error,
    crate::yaml::ParseFailure,
);

// A cause's own text, without the line breaks at its end, for a sentence that
// goes on after it.
pub(crate) fn cause_words(cause: &impl Cause) -> CauseWords {
    let mut text = cause.to_string();
    text.truncate(text.trim_end_matches(['\r', '\n']).len());
    CauseWords(text)
}

/// What [`cause_words`] took from a cause, to be measured and then bounded.
pub(crate) struct CauseWords(String);

impl CauseWords {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}

// Splits `budget` bytes among values of these lengths, for a sentence that
// names several unbounded values and is bounded as a whole. A value within an
// equal share of what the shorter ones left keeps its whole length, and the
// longer ones split the rest equally.
pub(crate) fn shares<const N: usize>(lengths: [usize; N], budget: usize) -> [usize; N] {
    let mut order: [usize; N] = std::array::from_fn(|index| index);
    order.sort_by_key(|&index| lengths[index]);
    let mut shares = lengths;
    let mut left = budget;
    for (done, &index) in order.iter().enumerate() {
        shares[index] = lengths[index].min(left / (N - done));
        left -= shares[index];
    }
    shares
}

/// A sentence, as its parts in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parts<'a>(Vec<Part<'a>>);

impl<'a> Parts<'a> {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    // selfie's words, which are in the source. A value a sentence is given at run
    // time enters through the builder for what it is, so the compiler refuses a
    // `String` here. This stops a value formatted in by accident. Text given a
    // static lifetime on purpose, as from a `static` cell, still passes.
    //
    // An empty text adds nothing, so a clause said only when it applies can be
    // appended unconditionally.
    pub(crate) fn text(mut self, text: &'static str) -> Self {
        if !text.is_empty() {
            self.0.push(Part::Text(Cow::Borrowed(text)));
        }
        self
    }

    // A count, a mode or one of a closed set of labels, which selfie words
    // itself but cannot spell out in the source.
    pub(crate) fn word(self, word: impl Word) -> Self {
        self.told(word.to_string())
    }

    // A cause's own text, embedded in a sentence, without the line breaks at
    // its end: the sentence goes on after it.
    pub(crate) fn cause(self, cause: impl Cause) -> Self {
        self.told(cause_words(&cause).0)
    }

    // Text composed at run time, by a builder that knows it names no value.
    // Private, so each such builder is in this file.
    fn told(mut self, text: String) -> Self {
        if !text.is_empty() {
            self.0.push(Part::Text(Cow::Owned(text)));
        }
        self
    }

    pub(crate) fn name(mut self, name: impl Into<Cow<'a, str>>) -> Self {
        self.0.push(Part::Name(name.into()));
        self
    }

    pub(crate) fn path(mut self, path: impl Into<Cow<'a, Path>>) -> Self {
        self.0.push(Part::Path(path.into()));
        self
    }

    // A command a spec's author wrote. It is bounded here, so a sentence that
    // names one stays a diagnostic's length however long the command is.
    pub(crate) fn spec_command(mut self, command: &str) -> Self {
        self.0.push(Part::SpecCommand(SpecCommandText::of(command)));
        self
    }

    // `spec_command`, `path` and `cause` for a sentence that names several
    // unbounded values, each bounded to the share of the sentence's bound
    // that `shares` gave it.
    pub(crate) fn spec_command_within(mut self, command: &str, share: usize) -> Self {
        self.0
            .push(Part::SpecCommand(SpecCommandText::within(command, share)));
        self
    }

    // A path that fits its share and is valid UTF-8 stays a path. One cut to
    // its share, or decoded lossily, names no file any more, so it enters as a
    // name, which claims nothing about the file system.
    pub(crate) fn path_within(self, path: &'a Path, share: usize) -> Self {
        match cut_path(path, share) {
            None => self.path(path),
            Some(cut) => self.name(cut),
        }
    }

    // `cause` was measured for its share as it is.
    pub(crate) fn cause_within(self, cause: &CauseWords, share: usize) -> Self {
        let bounded = crate::commands::BoundedText::text_within(&cause.0, share);
        self.told(bounded.into_string())
    }

    // Git's own text, which `BoundedText` has already redacted and bounded. It is
    // the one source of a foreign part from the git side, so a credential in
    // git's stderr cannot reach a part without passing through the redaction.
    pub(crate) fn git(mut self, text: &'a crate::commands::BoundedText) -> Self {
        self.0
            .push(Part::Foreign(ForeignText(Cow::Borrowed(text.as_str()))));
        self
    }

    // What a command a spec runs printed, which `BoundedText` has already
    // redacted and bounded. Taking no other type keeps a credential in it from
    // reaching a part without passing through the redaction.
    pub(crate) fn output(mut self, text: &'a crate::commands::BoundedText) -> Self {
        self.0.push(Part::Output(Cow::Borrowed(text)));
        self
    }

    // `output` for one of the values a sentence's bound is shared among. It
    // redacts and bounds `text` itself.
    pub(crate) fn output_within(mut self, text: &str, share: usize) -> Self {
        let bounded = crate::commands::BoundedText::text_within(text, share);
        self.0.push(Part::Output(Cow::Owned(bounded)));
        self
    }

    // The parts `part` gives for each of `items`, with `separator` between
    // two of them.
    pub(crate) fn joined<T>(
        items: impl IntoIterator<Item = T>,
        separator: &'static str,
        part: impl Fn(T) -> Parts<'a>,
    ) -> Self {
        items
            .into_iter()
            .enumerate()
            .fold(Self::new(), |joined, (index, item)| {
                let joined = if index == 0 {
                    joined
                } else {
                    joined.text(separator)
                };
                joined.append(part(item))
            })
    }

    pub(crate) fn command(mut self, command: SuggestedCommand) -> Self {
        self.0.push(Part::Command(command));
        self
    }

    // The same parts with one `suffix` taken off the end of the last part, when
    // that part is a text ending in it. A text left empty is dropped, as `text`
    // never adds one.
    pub(crate) fn without_final(mut self, suffix: char) -> Self {
        if let Some(Part::Text(text)) = self.0.last_mut()
            && let Some(kept) = text.strip_suffix(suffix)
        {
            if kept.is_empty() {
                self.0.pop();
            } else {
                *text = Cow::Owned(kept.to_string());
            }
        }
        self
    }

    pub(crate) fn append(mut self, other: Parts<'a>) -> Self {
        self.0.extend(other.0);
        self
    }

    // The same parts with the first letter upper case, when they start with
    // selfie's words. A sentence starting with a value keeps it as it is.
    pub(crate) fn capitalized(mut self) -> Self {
        if let Some(Part::Text(text)) = self.0.first_mut() {
            let mut chars = text.chars();
            if let Some(first) = chars.next() {
                *text = Cow::Owned(first.to_uppercase().chain(chars).collect());
            }
        }
        self
    }

    // The same parts, holding their own copies of every value, with each run
    // of adjacent texts merged into one.
    fn into_owned(self) -> Parts<'static> {
        let mut owned: Vec<Part<'static>> = Vec::with_capacity(self.0.len());
        for part in self.0 {
            match (owned.last_mut(), part) {
                (Some(Part::Text(before)), Part::Text(text)) => before.to_mut().push_str(&text),
                (_, part) => owned.push(match part {
                    Part::Text(text) => Part::Text(Cow::Owned(text.into_owned())),
                    Part::Name(name) => Part::Name(Cow::Owned(name.into_owned())),
                    Part::Path(path) => Part::Path(Cow::Owned(path.into_owned())),
                    Part::Command(command) => Part::Command(command),
                    Part::Foreign(text) => Part::Foreign(text.into_owned()),
                    Part::Output(text) => Part::Output(Cow::Owned(text.into_owned())),
                    Part::SpecCommand(command) => Part::SpecCommand(command),
                }),
            }
        }
        Parts(owned)
    }

    // The same parts, borrowing every value from these.
    fn borrowed(&self) -> Parts<'_> {
        Parts(
            self.0
                .iter()
                .map(|part| match part {
                    Part::Text(text) => Part::Text(Cow::Borrowed(text)),
                    Part::Name(name) => Part::Name(Cow::Borrowed(name)),
                    Part::Path(path) => Part::Path(Cow::Borrowed(path)),
                    Part::Command(command) => Part::Command(command.clone()),
                    Part::Foreign(text) => Part::Foreign(text.borrowed()),
                    Part::Output(text) => Part::Output(Cow::Borrowed(text)),
                    Part::SpecCommand(command) => Part::SpecCommand(command.clone()),
                })
                .collect(),
        )
    }
}

/// A sentence whose parts were fixed when it was built, holding its own copy
/// of every value it names.
// It exists for a sentence an event carries, such as an entry's refusal, which
// has to outlive the values it was built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message(Parts<'static>);

impl From<Parts<'_>> for Message {
    /// Copies every value `parts` names. Adjacent texts become one, so two
    /// messages with the same words and values are equal however each was
    /// built.
    fn from(parts: Parts<'_>) -> Self {
        Self(parts.into_owned())
    }
}

impl From<&'static str> for Message {
    /// `text`, a sentence of selfie's own words, as its one part.
    fn from(text: &'static str) -> Self {
        Parts::new().text(text).into()
    }
}

impl Message {
    /// The sentence `value` words, with its own copy of every value it names.
    #[must_use]
    pub fn of(value: &(impl Composed + ?Sized)) -> Self {
        value.parts().into()
    }
}

crate::parts::display_from_parts!(Message);

impl Composed for Message {
    fn parts(&self) -> Parts<'_> {
        self.0.borrowed()
    }
}

// Only tests collect parts: the CLI renders a library value's parts and never
// composes a sentence of its own from them.
#[cfg(any(test, feature = "with_mocks"))]
impl<'a> FromIterator<Part<'a>> for Parts<'a> {
    fn from_iter<I: IntoIterator<Item = Part<'a>>>(parts: I) -> Self {
        Self(parts.into_iter().collect())
    }
}

impl<'p, 'a> IntoIterator for &'p Parts<'a> {
    type Item = &'p Part<'a>;
    type IntoIter = std::slice::Iter<'p, Part<'a>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl fmt::Display for Parts<'_> {
    /// Writes each part as it is, a path through [`Path::display`], a
    /// command as [`SuggestedCommand`] writes it, and foreign text, a command's
    /// output and a spec's command raw.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for part in self {
            match part {
                Part::Text(text) => f.write_str(text)?,
                Part::Name(name) => f.write_str(name)?,
                Part::Path(path) => write!(f, "{}", path.display())?,
                Part::Command(command) => write!(f, "{command}")?,
                Part::Foreign(text) => f.write_str(text.as_str())?,
                Part::Output(text) => f.write_str(text.as_str())?,
                Part::SpecCommand(command) => f.write_str(command.as_str())?,
            }
        }
        Ok(())
    }
}

// Returns `path` as `path_within` shows it in `share` bytes: `None` when it fits
// and is valid UTF-8, so it stays a path, and otherwise the text it is cut to.
pub(crate) fn cut_path(path: &Path, share: usize) -> Option<String> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.len() <= share && path.to_str().is_some() {
        return None;
    }
    // Decoded before it is cut: each byte that is not UTF-8 decodes to a
    // three-byte U+FFFD, so cutting the bytes first would show up to three times
    // the share.
    let decoded = path.to_string_lossy();
    Some(crate::commands::runner::own_words_within(&decoded, share))
}

/// A library value whose sentence is built from [`Parts`].
///
/// Its `Display` writes [`parts`](Self::parts) and nothing else, so the two
/// always say the same words.
pub trait Composed: fmt::Display {
    /// This value's sentence, as parts.
    fn parts(&self) -> Parts<'_>;
}

// Implements `Display` for a `Composed` type as its parts written raw, so the
// type's sentence has no source but `parts`. A blanket
// `impl<T: Composed> Display for T` would hold every such type to it without
// a macro, but the orphan rule refuses a foreign trait implemented for an
// uncovered type parameter.
// `display_from_parts!(error T)` also implements `std::error::Error`, with no
// source, for a `Composed` type that is an error.
macro_rules! display_from_parts {
    (error $composed:ty) => {
        $crate::parts::display_from_parts!($composed);

        impl std::error::Error for $composed {}
    };
    ($composed:ty) => {
        impl std::fmt::Display for $composed {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                std::fmt::Display::fmt(&$crate::parts::Composed::parts(self), f)
            }
        }
    };
}
pub(crate) use display_from_parts;

/// The names, paths, foreign texts, command output and spec commands `message`
/// names, in order, each as its value's text.
///
/// # Panics
///
/// Panics when a text part of `message` holds U+200B.
// A test's hostile values each hold U+200B, which no word of selfie's does, so a
// value flattened into the sentence's text is not returned and fails the
// assertion instead.
#[cfg(any(test, feature = "with_mocks"))]
#[track_caller]
#[must_use]
pub fn values_of(message: &Message) -> Vec<String> {
    let parts = message.parts();
    parts
        .into_iter()
        .filter_map(|part| match part {
            Part::Text(text) => {
                assert!(!text.contains('\u{200B}'), "{text:?} in {parts:?}");
                None
            }
            Part::Name(name) => Some(name.to_string()),
            Part::Path(path) => Some(path.display().to_string()),
            Part::Foreign(text) => Some(text.to_string()),
            Part::Output(text) => Some(text.to_string()),
            Part::SpecCommand(command) => Some(command.as_str().to_string()),
            Part::Command(_) => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // The parts of `parts`, in order, for comparing.
    fn listed<'a>(parts: &Parts<'a>) -> Vec<Part<'a>> {
        parts.into_iter().cloned().collect()
    }

    // Text that can hold a value enters a sentence as neither a word nor a
    // cause, and an error that names a path or a name enters through its parts.
    static_assertions::assert_not_impl_any!(String: Word, Cause);
    static_assertions::assert_not_impl_any!(str: Word, Cause);
    static_assertions::assert_not_impl_any!(Cow<'static, str>: Word, Cause);
    static_assertions::assert_not_impl_any!(Message: Word, Cause);
    static_assertions::assert_not_impl_any!(crate::commands::BoundedText: Word, Cause);
    static_assertions::assert_not_impl_any!(crate::commands::CommandError: Word, Cause);
    static_assertions::assert_not_impl_any!(crate::fs::FileSystemError: Word, Cause);
    static_assertions::assert_not_impl_any!(crate::fs::IoFailure: Word, Cause);

    // Values within an equal share keep their length, and what they leave goes
    // to the longer ones, so the shares never pass the budget.
    #[test]
    fn short_values_leave_their_share_to_long_ones() {
        assert_eq!(shares([10, 5000, 20], 2000), [10, 1970, 20]);
        assert_eq!(shares([5000, 10, 5000], 2000), [995, 10, 995]);
        assert_eq!(shares([10, 20, 30], 2000), [10, 20, 30]);
    }

    // A command or a cause cut to its share is cut between two characters, so
    // a character straddling the cut is dropped whole rather than shown as
    // U+FFFD. The character sits across the head's cut in one value and across
    // the tail's in the other.
    #[test]
    fn a_cut_value_keeps_whole_characters_at_both_ends() {
        let straddling_head = format!("{}é{}", "a".repeat(9), "b".repeat(100));
        let straddling_tail = format!("{}é{}", "a".repeat(100), "b".repeat(9));
        for value in [&straddling_head, &straddling_tail] {
            let parts = Parts::new()
                .spec_command_within(value, 20)
                .cause_within(&CauseWords(value.clone()), 20);
            let written = parts.to_string();

            assert!(written.contains("bytes elided"), "{written}");
            assert!(!written.contains('\u{FFFD}'), "{written}");
        }
        let whole = Parts::new().spec_command(&format!("{}é{}", "a".repeat(999), "b".repeat(3000)));
        assert!(!whole.to_string().contains('\u{FFFD}'));
    }

    // A command loses every line break at its end before it is bounded, whole
    // or cut to a share, and keeps the ones inside it and a carriage return
    // that ends no line.
    #[test]
    fn a_spec_command_loses_its_final_line_breaks() {
        let shown = |command: &str| Parts::new().spec_command(command).to_string();

        assert_eq!(shown("false\n"), "false");
        assert_eq!(shown("false\r\n\n"), "false");
        assert_eq!(shown("a\n\nb\n"), "a\n\nb");
        assert_eq!(shown("false\r"), "false\r");

        // Five characters fit a share of six only without the line breaks, and
        // there are enough of those that a cut would save more than its marker.
        let ending = format!("false{}", "\n".repeat(200));
        let shared = Parts::new().spec_command_within(&ending, 6);
        assert_eq!(shared.to_string(), "false");
    }

    // Each part is written as it is, with nothing escaped and nothing between
    // two parts.
    #[test]
    fn parts_are_written_as_they_are() {
        let path = Path::new("/a\nb/c");
        let parts = Parts::new()
            .text("in '")
            .name("a\u{A0}b")
            .text("' at ")
            .path(path);

        assert_eq!(parts.to_string(), "in 'a\u{A0}b' at /a\nb/c");
    }

    // An appended value's parts keep their kinds and their place.
    #[test]
    fn appended_parts_keep_their_kinds_in_place() {
        let inner = Parts::new().text("at ").path(Path::new("/p"));
        let parts = Parts::new().text("x ").append(inner).text(".");

        assert_eq!(
            listed(&parts),
            [
                Part::Text("x ".into()),
                Part::Text("at ".into()),
                Part::Path(Path::new("/p").into()),
                Part::Text(".".into()),
            ]
        );
    }

    // The separator falls between two items and nowhere else, and no items
    // give no parts.
    #[test]
    fn joined_parts_separate_each_pair_of_items() {
        let joined = Parts::joined(["a", "b", "c"], ", ", |name| Parts::new().name(name));
        let none = Parts::joined(Vec::<&str>::new(), ", ", |name| Parts::new().name(name));

        assert_eq!(joined.to_string(), "a, b, c");
        assert_eq!(listed(&none), []);
    }

    // A directory's command quotes the path as the shell expands it, a
    // leading `~/` outside the quotes, after `--`, and a selfie command quotes
    // a name whole. Neither exists for an operand holding NUL.
    #[test]
    fn a_suggested_command_quotes_its_operand_for_its_program() {
        let mkdir = |path: &str| {
            SuggestedCommand::make_directory(Path::new(path)).map(|command| command.to_string())
        };
        let deploy = |name: &str| {
            SuggestedCommand::deploy(&GlobalOptions::default(), name)
                .map(|command| command.to_string())
        };
        let some = |text: &str| Some(text.to_string());

        assert_eq!(
            mkdir("/home/me/dotfiles"),
            some("mkdir -p -- /home/me/dotfiles")
        );
        assert_eq!(
            mkdir("/home/me/my dotfiles"),
            some("mkdir -p -- '/home/me/my dotfiles'")
        );
        assert_eq!(mkdir("~/my dir"), some("mkdir -p -- ~/'my dir'"));
        assert_eq!(mkdir("-foo"), some("mkdir -p -- -foo"));
        assert_eq!(mkdir("/a\0b"), None);
        assert_eq!(deploy("~tool"), some("selfie dotfiles deploy '~tool'"));
        assert_eq!(deploy("-x"), some("selfie dotfiles deploy -- -x"));
        assert_eq!(deploy("a\0b"), None);
    }

    // A track command quotes the package and the file as one word each. A dash
    // that starts the package joins it to its flag, one that starts the file puts
    // `--` ahead of it, and the command does not exist when either holds NUL.
    #[test]
    fn a_track_command_quotes_its_package_and_file_once() {
        let track = |spec: &str, target: &str| {
            SuggestedCommand::track_for_package(&GlobalOptions::default(), spec, target)
                .map(|command| command.to_string())
        };
        let some = |text: &str| Some(text.to_string());

        assert_eq!(
            track("bat", "/home/me/.batrc"),
            some("selfie dotfiles track --package bat /home/me/.batrc")
        );
        assert_eq!(
            track("bat", "/home/me/my rc"),
            some("selfie dotfiles track --package bat '/home/me/my rc'")
        );
        assert_eq!(
            track("-bat", "/x"),
            some("selfie dotfiles track --package=-bat /x")
        );
        assert_eq!(
            track("bat", "-x"),
            some("selfie dotfiles track --package bat -- -x")
        );
        assert_eq!(track("b\0at", "/x"), None);
        assert_eq!(track("bat", "/x\0"), None);
    }

    // Every selfie command repeats the options the run was given, right after
    // `selfie`, each value as typed and quoted as one word. Another program's
    // command never takes them.
    #[test]
    fn a_selfie_command_repeats_the_global_options() {
        use crate::package::event::InstallAsked;

        let options = GlobalOptions::repeating(&crate::config::Overrides {
            environment: Some("-prod".to_string()),
            package_directory: Some("../my specs".into()),
            dotfiles_directory: Some("~/dots".into()),
            state_directory: Some("/s".into()),
        })
        .expect("no NUL");
        let given = "--package-directory '../my specs' --dotfiles-directory '~/dots' \
                     --state-directory /s --environment=-prod";
        let asked = InstallAsked {
            skip_recommends: false,
            deploy_dotfiles: true,
        };

        for (command, rest) in [
            (
                SuggestedCommand::deploy(&options, "bat").unwrap(),
                "dotfiles deploy bat",
            ),
            (SuggestedCommand::deploy_all(&options), "dotfiles deploy"),
            (
                SuggestedCommand::track_for_package(&options, "bat", "/x").unwrap(),
                "dotfiles track --package bat /x",
            ),
            (
                SuggestedCommand::track_some_file(&options),
                "dotfiles track <file> --package <name>",
            ),
            (
                SuggestedCommand::install(&options, "", asked).unwrap(),
                "package install --deploy-dotfiles --all",
            ),
        ] {
            assert_eq!(command.to_string(), format!("selfie {given} {rest}"));
        }
        let mkdir = SuggestedCommand::make_directory(Path::new("/a")).unwrap();
        assert_eq!(mkdir.to_string(), "mkdir -p -- /a");
    }

    // An option the run was not given, or was given blank, is not repeated, and
    // none at all leaves no space behind. A command naming an environment of its
    // own keeps the directories alone.
    #[test]
    fn only_the_options_given_are_repeated() {
        use crate::config::Overrides;

        let deploy = |given: &Overrides| {
            SuggestedCommand::deploy_all(&GlobalOptions::repeating(given).unwrap()).to_string()
        };
        let both = Overrides {
            environment: Some("prod".to_string()),
            state_directory: Some("/s".into()),
            ..Overrides::default()
        };
        let blank = Overrides {
            environment: Some(" ".to_string()),
            package_directory: Some("".into()),
            ..Overrides::default()
        };
        let nul = Overrides {
            environment: Some("a\0b".to_string()),
            ..Overrides::default()
        };

        assert_eq!(
            deploy(&both),
            "selfie --state-directory /s --environment prod dotfiles deploy"
        );
        assert_eq!(deploy(&blank), "selfie dotfiles deploy");
        assert!(GlobalOptions::repeating(&blank).unwrap().is_empty());
        assert_eq!(GlobalOptions::repeating(&nul), None);
        let options = GlobalOptions::repeating(&both).unwrap();
        assert!(!options.is_empty());
        assert_eq!(
            options.without_environment().to_string(),
            "--state-directory /s"
        );
    }

    // A path that is not UTF-8 has no text that names it, so no command shows it:
    // an option is left out and named, and a directory's own command is not offered.
    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_text_is_never_written_into_a_command() {
        use std::os::unix::ffi::OsStrExt as _;

        let path = Path::new(std::ffi::OsStr::from_bytes(b"/s\xff"));
        let options = GlobalOptions::repeating(&crate::config::Overrides {
            environment: Some("prod".to_string()),
            state_directory: Some(path.to_path_buf()),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(options.to_string(), "--environment prod");
        assert_eq!(options.unwritable(), ["--state-directory"]);
        assert_eq!(
            options.without_environment().unwritable(),
            ["--state-directory"]
        );
        assert_eq!(SuggestedCommand::make_directory(path), None);
    }

    // An empty text adds no part, so an absent clause leaves no trace.
    #[test]
    fn an_empty_text_adds_no_part() {
        let parts = Parts::new().text("").name("n").text("");

        assert_eq!(listed(&parts), [Part::Name("n".into())]);
    }

    // A message keeps each value's kind and place, writes the same words, and
    // holds adjacent texts as one, so how a builder split its words does not
    // make two messages differ.
    #[test]
    fn a_message_owns_its_parts_and_merges_adjacent_texts() {
        let name = String::from("p\u{A0}k");
        let path = std::path::PathBuf::from("/h/t\u{200B}x\ny");
        let parts = Parts::new()
            .text("Skipping '")
            .path(path.as_path())
            .text("' in package '")
            .text("")
            .name(name.as_str())
            .text("'")
            .text(".");
        let written = parts.to_string();

        let message = Message::from(parts);
        drop((name, path));

        assert_eq!(
            listed(&message.parts()),
            [
                Part::Text("Skipping '".into()),
                Part::Path(Path::new("/h/t\u{200B}x\ny").into()),
                Part::Text("' in package '".into()),
                Part::Name("p\u{A0}k".into()),
                Part::Text("'.".into()),
            ]
        );
        assert_eq!(message.to_string(), written);
        assert_eq!(
            message,
            Message::from(
                Parts::new()
                    .text("Skipping '")
                    .path(Path::new("/h/t\u{200B}x\ny"))
                    .text("' in package '")
                    .name("p\u{A0}k")
                    .text("'.")
            )
        );
    }

    // One final stop comes off the last text, a text that held only the stop is
    // dropped rather than left empty, and a last part that is not a text is left
    // alone.
    #[test]
    fn without_final_takes_one_stop_off_the_last_text() {
        let path = Path::new("/p.");

        assert_eq!(
            listed(&Parts::new().text("done..").without_final('.')),
            [Part::Text("done.".into())]
        );
        assert_eq!(
            listed(&Parts::new().name("n").text(".").without_final('.')),
            [Part::Name("n".into())]
        );
        assert_eq!(
            listed(&Parts::new().path(path).without_final('.')),
            [Part::Path(path.into())]
        );
    }
}
