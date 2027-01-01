//! Shared text formatting utilities for consistent styling

use selfie::parts::GlobalOptions;

use crate::terminal_text::{Command, Literal, Shown, Word, lit, noted, shown};

/// Returns the selfie command of `subcommand` and `words`, repeating `options`, the
/// global options the run was given. Returns `None` when a word holds NUL, which no
/// shell word can carry.
pub(crate) fn selfie_command<'a>(
    options: &'a GlobalOptions,
    subcommand: Literal,
    words: impl IntoIterator<Item = Word<'a>>,
) -> Option<Command> {
    Command::composed(
        [
            Word::Literal(lit!("selfie")),
            Word::Given(options),
            Word::Literal(subcommand),
        ]
        .into_iter()
        .chain(words),
    )
}

/// Returns `sentence` of the selfie command of `subcommand` alone, which repeats
/// `options`, followed by the command's note if it has one. `sentence` gets the
/// command between single quotes, or between backticks when it repeats an option.
// An option's value can hold single quotes of its own once it is quoted for a shell.
pub(crate) fn with_quoted_command(
    options: &GlobalOptions,
    subcommand: Literal,
    sentence: impl FnOnce(Shown) -> Shown,
) -> Shown {
    let command = selfie_command(options, subcommand, []).expect("selfie's words hold no NUL");
    let quoted = if options.is_empty() {
        shown!("'{}'", command)
    } else {
        shown!("`{}`", command)
    };
    noted(sentence(quoted), &command)
}

/// `items`, each shown as it is, joined by commas.
pub(crate) fn comma_joined(items: impl IntoIterator<Item = impl Into<Shown>>) -> Shown {
    Shown::join(items, lit!(", "))
}

/// `one` when `count` is one, `many` otherwise.
pub(crate) fn plural(count: usize, one: Literal, many: Literal) -> Literal {
    if count == 1 { one } else { many }
}

/// `text`, a field's name, in key styling: bold and cyan.
pub(crate) fn format_key(text: Literal) -> Shown {
    Shown::from(text).painted(|s| s.bold().cyan())
}

#[cfg(test)]
mod tests {
    use super::*;

    // One takes the singular, and none or several the plural.
    #[test]
    fn plural_picks_by_count() {
        let pick = |count| plural(count, lit!("file"), lit!("files")).as_str();
        assert_eq!([pick(0), pick(1), pick(2)], ["files", "file", "files"]);
    }

    // A name is quoted where the shell would split it, and a leading dash is
    // ended as an option, so the command shown runs as shown.
    #[test]
    fn a_selfie_command_runs_as_shown() {
        let edit = |name| {
            selfie_command(
                &GlobalOptions::default(),
                lit!("spec edit"),
                [Word::Operand(name)],
            )
            .map(|command| command.to_string())
        };
        let some = |text: &str| Some(text.to_string());
        assert_eq!(edit("tool"), some("selfie spec edit tool"));
        assert_eq!(edit("café"), some("selfie spec edit 'café'"));
        assert_eq!(edit("-tool"), some("selfie spec edit -- -tool"));
        assert_eq!(edit("a\0b"), None);
    }
}
