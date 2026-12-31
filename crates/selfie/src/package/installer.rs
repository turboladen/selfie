//! Works out which installer put a package's programs on this machine, and
//! whether that is the one its install command names.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use tokio_util::sync::CancellationToken;

use crate::{
    commands::{CommandRunner, ProgramCopy},
    package::{event::CheckFailure, is_program_name},
    parts::Parts,
};

/// An installer selfie can recognize from where a program is.
///
/// [`Display`](std::fmt::Display) gives its label, the variant's name in
/// lowercase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display, strum::IntoStaticStr)]
#[strum(serialize_all = "lowercase")]
pub enum Installer {
    Homebrew,
    /// `cargo install`, `cargo binstall` or rustup, which share a folder.
    Cargo,
    Bun,
    Uv,
    Fnm,
    Rv,
    Npm,
    Gem,
    Go,
    /// The operating system's own copy on a Mac.
    Macos,
    /// The operating system or its package manager, on any other system.
    System,
}

impl Installer {
    /// The installer's label.
    #[must_use]
    pub fn label(self) -> &'static str {
        self.into()
    }

    /// The installer that put a file at `path`, or `None` when the path does
    /// not say.
    // The order matters. A folder that belongs to one installer can hold
    // another's: a Linux distribution's packages keep Node and Ruby libraries
    // under `/usr/lib`, Homebrew's Cellar holds formulas built from npm packages, and
    // the Node versions fnm installs hold npm's global packages.
    fn of_path(path: &Path) -> Option<Self> {
        let parts: Vec<&str> = path
            .components()
            .filter_map(|part| part.as_os_str().to_str())
            .collect();
        let has = |run: &[&str]| parts.windows(run.len()).any(|window| window == run);

        let under = |folders: &[&str]| folders.iter().any(|folder| path.starts_with(folder));

        if under(&[
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
            "/usr/lib",
            "/usr/libexec",
            "/usr/share",
            "/System",
            "/Library/Apple",
        ]) {
            return Some(if cfg!(target_os = "macos") {
                Self::Macos
            } else {
                Self::System
            });
        }
        if has(&[".bun"]) {
            return Some(Self::Bun);
        }
        if has(&["Cellar"]) || has(&["Caskroom"]) {
            return Some(Self::Homebrew);
        }
        if has(&["uv", "tools"]) || has(&["uv", "python"]) {
            return Some(Self::Uv);
        }
        // npm's global packages are in `lib/node_modules`; any other
        // `node_modules` is a folder's own. npm and corepack come with Node, so
        // whatever installed Node installed them.
        let npm_package = parts
            .windows(3)
            .find(|window| window[..2] == ["lib", "node_modules"])
            .map(|window| &window[2]);
        if npm_package.is_some_and(|name| !["npm", "corepack"].contains(name)) {
            return Some(Self::Npm);
        }
        if has(&["lib", "ruby", "gems"]) || has(&["rv", "gems"]) || has(&[".gem"]) {
            return Some(Self::Gem);
        }
        if has(&["node-versions"]) {
            return Some(Self::Fnm);
        }
        if has(&["rv", "rubies"]) {
            return Some(Self::Rv);
        }
        if has(&[".cargo", "bin"]) || has(&[".rustup"]) {
            return Some(Self::Cargo);
        }
        if has(&["go", "bin"]) {
            return Some(Self::Go);
        }
        if under(&["/opt/homebrew", "/home/linuxbrew", "/usr/local/Homebrew"]) {
            return Some(Self::Homebrew);
        }
        None
    }

    /// The installers an install command names, each once. Empty when it names
    /// none selfie knows, such as a script piped from `curl`.
    fn named_by(install: &str) -> Vec<Self> {
        let mut named = Vec::new();
        for line in without_printed(install).lines() {
            // Quotes only group words, so `"$HOME/.bun/bin/bun" install` and
            // `bash -c 'brew install x'` read as their words do.
            let line: String = line
                .replace(['"', '\''], " ")
                .split_inclusive(char::is_whitespace)
                .take_while(|word| !word.starts_with('#'))
                .collect();
            for command in line.split([';', '|', '&', '(', ')']) {
                let words: Vec<&str> = command.split_whitespace().collect();
                for (at, word) in words.iter().enumerate() {
                    let program = word.rsplit('/').next().unwrap_or(word);
                    for installer in Self::run_by(program, &words[at + 1..]) {
                        if !named.contains(installer) {
                            named.push(*installer);
                        }
                    }
                }
            }
        }
        named
    }

    /// The installers that `program`, run with `arguments`, installs with.
    fn run_by(program: &str, arguments: &[&str]) -> &'static [Self] {
        // Anywhere among the arguments, since an option and its value can come
        // before the verb.
        let has = |verbs: &[&str]| arguments.iter().any(|word| verbs.contains(word));
        match program {
            "brew" if has(&["install", "reinstall"]) => &[Self::Homebrew],
            "cargo" if has(&["install", "binstall"]) => &[Self::Cargo],
            // A tool rustup adds is a link to rustup, which Homebrew also has.
            "rustup" if has(&["component", "toolchain", "install"]) => {
                &[Self::Cargo, Self::Homebrew]
            }
            "bun" if has(&["install", "add", "i"]) => &[Self::Bun],
            "npm" if has(&["install", "add", "i"]) => {
                // These two are read as part of Node, whatever installed it.
                let part_of_node = arguments
                    .iter()
                    .any(|word| matches!(word.split('@').next(), Some("npm" | "corepack")));
                if part_of_node {
                    &[Self::Npm, Self::Fnm, Self::Homebrew, Self::System]
                } else {
                    // A distribution's own npm installs into `/usr/lib`.
                    &[Self::Npm, Self::System]
                }
            }
            "uv" if has(&["tool", "python"]) && has(&["install"]) => &[Self::Uv],
            "fnm" if has(&["install"]) => &[Self::Fnm],
            "rv" if has(&["ruby"]) && has(&["install"]) => &[Self::Rv],
            // A gem's program can land beside the Ruby that installed it.
            "gem" if has(&["install"]) => &[Self::Gem, Self::Rv, Self::System],
            "go" if has(&["install"]) => &[Self::Go],
            "apt" | "apt-get" | "dnf" | "yum" | "zypper" if has(&["install"]) => &[Self::System],
            "apk" if has(&["add"]) => &[Self::System],
            "pacman" | "yay" | "paru" if arguments.iter().any(|word| word.starts_with("-S")) => {
                &[Self::System]
            }
            _ => &[],
        }
    }
}

/// `script` without what its `echo` and `printf` commands print, which can name
/// an installer that nothing runs.
// The quotes have to be read here. Text inside them can hold a `;`, a `(` or a
// line end, none of which starts a command there.
fn without_printed(script: &str) -> String {
    let mut kept = String::with_capacity(script.len());
    let mut rest = script;
    while !rest.is_empty() {
        let starts_word = kept
            .chars()
            .next_back()
            .is_none_or(|before| before.is_whitespace() || ";|&('\"".contains(before));
        let arguments = ["echo", "printf"]
            .iter()
            .filter(|_| starts_word)
            .find_map(|name| rest.strip_prefix(name))
            .filter(|after| after.starts_with([' ', '\t']));
        if let Some(arguments) = arguments {
            rest = after_arguments(arguments);
        } else {
            let end = rest.chars().next().map_or(0, char::len_utf8);
            kept.push_str(&rest[..end]);
            rest = &rest[end..];
        }
    }
    kept
}

/// What follows a command's arguments, given the text that starts with them.
// A quote right after a word closes one opened before the command, as in
// `bash -c 'echo done'`, so only one after a space opens an argument.
fn after_arguments(mut text: &str) -> &str {
    loop {
        let argument = text.trim_start_matches([' ', '\t']);
        let spaced = argument.len() < text.len();
        let end = match argument.chars().next() {
            Some(quote @ ('"' | '\'')) if spaced => closing(&argument[1..], quote).map(|at| at + 2),
            _ => argument.find(|c: char| c.is_whitespace() || ";|&()'\"".contains(c)),
        };
        match end {
            Some(0) => return argument,
            Some(end) => text = &argument[end..],
            // A quote nothing closes, or the last word.
            None if argument.starts_with(['"', '\'']) => return argument,
            None => return "",
        }
    }
}

/// Where the `quote` that ends a string is in `text`, which starts inside it.
fn closing(text: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    text.char_indices().find_map(|(at, c)| {
        if escaped {
            escaped = false;
            return None;
        }
        // Single quotes take a backslash as it is.
        escaped = c == '\\' && quote == '"';
        (c == quote).then_some(at)
    })
}

/// Where one copy of a program came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstalledFrom {
    /// An installer selfie recognizes.
    Installer(Installer),
    /// The folder of a program that no installer selfie knows puts there.
    Elsewhere(PathBuf),
}

impl From<&ProgramCopy> for InstalledFrom {
    // A cask links its app's program into Homebrew's folder, so the file is in
    // `/Applications` and only the link says who installed it.
    fn from(copy: &ProgramCopy) -> Self {
        std::iter::once(&copy.file)
            .chain(&copy.links)
            .find_map(|path| Installer::of_path(path))
            .map_or_else(
                || {
                    let found = copy.links.first().unwrap_or(&copy.file);
                    Self::Elsewhere(found.parent().unwrap_or(found).to_path_buf())
                },
                Self::Installer,
            )
    }
}

/// Whether `copy` is part of macOS or of an app, and so says nothing about how
/// the program was installed when there is another.
fn comes_along(copy: &ProgramCopy) -> bool {
    match InstalledFrom::from(copy) {
        InstalledFrom::Installer(installer) => installer == Installer::Macos,
        // Judged by the file, since an app can link its program into a folder.
        InstalledFrom::Elsewhere(_) => copy.file.components().any(|part| {
            Path::new(part.as_os_str())
                .extension()
                .is_some_and(|extension| extension == "app")
        }),
    }
}

/// One of a package's programs, and where each copy of it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledProgram {
    pub name: String,
    /// Each place once, in the order the login shell searches. Empty when there
    /// is no copy.
    pub from: Vec<InstalledFrom>,
}

/// Where a package's programs came from, and what its install command names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installation {
    programs: Vec<InstalledProgram>,
    expected: Vec<Installer>,
}

impl Installation {
    /// Each program the package lists, in the spec's order, found or not.
    #[must_use]
    pub fn programs(&self) -> &[InstalledProgram] {
        &self.programs
    }

    /// The installers the install command names. Empty when it names none
    /// selfie knows.
    #[must_use]
    pub fn expected(&self) -> &[Installer] {
        &self.expected
    }

    /// Where the package's programs came from, each place once.
    #[must_use]
    pub fn from(&self) -> Vec<&InstalledFrom> {
        let mut places = Vec::new();
        for place in self.programs.iter().flat_map(|program| &program.from) {
            if !places.contains(&place) {
                places.push(place);
            }
        }
        places
    }

    /// Whether something other than the one expected installer put a program of
    /// this package here: a program has copies from two places, or its installer
    /// is not one the install command names, or two programs have different
    /// installers.
    ///
    /// A single copy in a place selfie does not recognize is no conflict.
    #[must_use]
    pub fn is_conflict(&self) -> bool {
        let mut installers: Vec<Installer> = Vec::new();
        for program in &self.programs {
            if program.from.len() > 1 {
                return true;
            }
            if let Some(InstalledFrom::Installer(installer)) = program.from.first()
                && !installers.contains(installer)
            {
                installers.push(*installer);
            }
        }
        installers.len() > 1
            || (!self.expected.is_empty()
                && installers
                    .iter()
                    .any(|installer| !self.expected.contains(installer)))
    }
}

/// The copies found of every program a run asks about, or why none could be
/// looked for. Cheap to clone, for sharing one lookup between packages.
#[derive(Debug, Clone)]
pub(crate) struct Located(Result<Arc<HashMap<String, Vec<ProgramCopy>>>, CheckFailure>);

impl Located {
    /// Look for every copy of each of `programs`, running nothing when there are
    /// none.
    pub(crate) async fn find<CR: CommandRunner>(
        command_runner: &CR,
        programs: &[String],
        token: &CancellationToken,
    ) -> Self {
        // Joined to a folder, any other name would look outside it.
        let programs: Vec<String> = programs
            .iter()
            .filter(|name| is_program_name(name))
            .cloned()
            .collect();
        if programs.is_empty() {
            return Self(Ok(Arc::default()));
        }
        Self(
            command_runner
                .locate_programs(&programs, token)
                .await
                .map(Arc::new)
                .map_err(|error| CheckFailure::from(&error)),
        )
    }

    /// Why no program could be looked for, when that is so.
    pub(crate) fn failure(&self) -> Option<&CheckFailure> {
        self.0.as_ref().err()
    }

    /// Where a package that lists `programs` and is installed by `install` came
    /// from. Unknown when one of them is not a program's name.
    pub(crate) fn judge(&self, programs: &[String], install: Option<&str>) -> InstalledBy {
        match &self.0 {
            // A spec that lists no programs has nothing to look up.
            Err(_) if programs.is_empty() => InstalledBy::NothingFound,
            Err(failure) => InstalledBy::Unknown(failure.clone()),
            Ok(copies) => {
                if let Some(name) = programs.iter().find(|name| !is_program_name(name)) {
                    return InstalledBy::Unknown(CheckFailure::ResultUnreadable {
                        message: Parts::new()
                            .text("the spec lists '")
                            .name(name.as_str())
                            .text("', which is not a program's name")
                            .into(),
                    });
                }
                InstalledBy::judge(
                    programs.iter().map(|name| {
                        let copies = copies.get(name).map_or(&[][..], Vec::as_slice);
                        (name.as_str(), copies)
                    }),
                    install,
                )
            }
        }
    }
}

/// What selfie found out about where a package was installed from.
#[derive(Debug, Clone)]
pub enum InstalledBy {
    /// No program of the package was found. An app or a font has none.
    NothingFound,
    Found(Installation),
    /// selfie could not look for the package's programs.
    Unknown(CheckFailure),
}

impl InstalledBy {
    /// Judge `programs`, each a name with the copies found of it, against the
    /// package's `install` command.
    pub(crate) fn judge<'a>(
        programs: impl IntoIterator<Item = (&'a str, &'a [ProgramCopy])>,
        install: Option<&str>,
    ) -> Self {
        let programs: Vec<InstalledProgram> = programs
            .into_iter()
            .map(|(name, copies)| {
                let (unlinked, linked): (Vec<_>, Vec<_>) =
                    copies.iter().partition(|copy| copy.unlinked);
                let (along, chosen): (Vec<_>, Vec<_>) =
                    linked.into_iter().partition(|copy| comes_along(copy));
                // Apple ships a copy of many tools, and an app can put the copy
                // inside it on `PATH`, as Rex and VMware Fusion do. One installed
                // on purpose is found beside either.
                //
                // Homebrew leaves a formula that macOS also ships unlinked, so
                // nothing but its own folder shows that it is installed. Beside
                // another installer's copy it is a dependency's.
                let counted = if !chosen.is_empty() {
                    &chosen[..]
                } else if !unlinked.is_empty() {
                    &unlinked[..1]
                } else {
                    &along[..along.len().min(1)]
                };
                let mut from: Vec<InstalledFrom> = Vec::new();
                for place in counted.iter().map(|copy| InstalledFrom::from(*copy)) {
                    if !from.contains(&place) {
                        from.push(place);
                    }
                }
                InstalledProgram {
                    name: name.to_string(),
                    from,
                }
            })
            .collect();
        if programs.iter().all(|program| program.from.is_empty()) {
            return Self::NothingFound;
        }
        Self::Found(Installation {
            programs,
            expected: install.map(Installer::named_by).unwrap_or_default(),
        })
    }

    /// Whether the package's programs came from somewhere its spec does not
    /// expect; see [`Installation::is_conflict`].
    #[must_use]
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Found(installation) if installation.is_conflict())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: Installer = if cfg!(target_os = "macos") {
        Installer::Macos
    } else {
        Installer::System
    };

    fn copy(file: &str) -> ProgramCopy {
        ProgramCopy {
            file: file.into(),
            links: Vec::new(),
            unlinked: false,
        }
    }

    fn judge(programs: &[(&str, &[&str])], install: &str) -> InstalledBy {
        let copies: Vec<(&str, Vec<ProgramCopy>)> = programs
            .iter()
            .map(|(name, files)| (*name, files.iter().map(|file| copy(file)).collect()))
            .collect();
        InstalledBy::judge(
            copies.iter().map(|(name, copies)| (*name, &copies[..])),
            Some(install),
        )
    }

    fn found(installed_by: InstalledBy) -> Installation {
        match installed_by {
            InstalledBy::Found(installation) => installation,
            other => panic!("expected programs, got {other:?}"),
        }
    }

    #[test]
    fn a_path_names_its_installer() {
        use Installer::*;
        let cases = [
            ("/opt/homebrew/Cellar/ripgrep/15.1/bin/rg", Some(Homebrew)),
            ("/usr/local/Cellar/ripgrep/15.1/bin/rg", Some(Homebrew)),
            ("/opt/homebrew/bin/brew", Some(Homebrew)),
            ("/home/linuxbrew/.linuxbrew/bin/brew", Some(Homebrew)),
            ("/Users/u/.cargo/bin/rg", Some(Cargo)),
            ("/Users/u/.bun/bin/bun", Some(Bun)),
            (
                "/Users/u/.bun/install/global/node_modules/eslint/bin/eslint.js",
                Some(Bun),
            ),
            ("/Users/u/.local/share/uv/tools/ruff/bin/ruff", Some(Uv)),
            ("/Users/u/go/bin/lig", Some(Go)),
            ("/usr/bin/git", Some(OWN)),
            ("/bin/zsh", Some(OWN)),
            // A distribution's packages, whose folders look like go's and npm's.
            ("/usr/lib/go/bin/go", Some(OWN)),
            ("/usr/lib/node_modules/prettier/bin/prettier.cjs", Some(OWN)),
            // An npm package inside Homebrew's Cellar is Homebrew's formula, and
            // one in Homebrew's own node_modules was installed by npm.
            (
                "/opt/homebrew/Cellar/x/1/libexec/lib/node_modules/x/cli.js",
                Some(Homebrew),
            ),
            ("/opt/homebrew/lib/node_modules/x/cli.js", Some(Npm)),
            ("/Users/u/.local/share/x/node_modules/x/cli.js", None),
            // npm comes with Node, so it belongs to what installed Node.
            (
                "/Users/u/.local/share/fnm/node-versions/v24/installation/bin/node",
                Some(Fnm),
            ),
            (
                "/Users/u/.local/share/fnm/node-versions/v24/installation/lib/node_modules/npm/bin/npm-cli.js",
                Some(Fnm),
            ),
            (
                "/Users/u/.local/share/fnm/node-versions/v24/installation/lib/node_modules/x/cli.js",
                Some(Npm),
            ),
            (
                "/Users/u/.local/share/rv/rubies/ruby-4.0.10/bin/ruby",
                Some(Rv),
            ),
            (
                "/Users/u/.local/share/rv/gems/ruby/4.0.0/bin/ruby-lsp",
                Some(Gem),
            ),
            ("/Users/u/.local/bin/uv", None),
            ("/usr/local/bin/ollama", None),
        ];
        for (path, expected) in cases {
            assert_eq!(Installer::of_path(Path::new(path)), expected, "{path}");
        }
    }

    #[test]
    fn an_install_command_names_its_installers() {
        use Installer::*;
        let cases: [(&str, &[Installer]); 36] = [
            ("brew install ripgrep", &[Homebrew]),
            ("brew install --cask kitty", &[Homebrew]),
            ("cargo binstall --no-confirm zr", &[Cargo]),
            ("cargo +nightly install x", &[Cargo]),
            ("$HOME/.bun/bin/bun install --global eslint", &[Bun]),
            (r#""$HOME/.local/bin/uv" tool install ruff"#, &[Uv]),
            ("/bin/bash -c 'set -e\n  brew install fnm'", &[Homebrew]),
            ("sudo pacman -S --noconfirm fnm", &[System]),
            ("sudo apt-get install -y nodejs", &[System]),
            ("rv run -- gem install ruby-lsp", &[Gem, Rv, System]),
            ("rv -q ruby install 4.0", &[Rv]),
            ("brew install x || cargo install x", &[Homebrew, Cargo]),
            ("curl -LsSf https://astral.sh/uv/install.sh | sh", &[]),
            ("curl -fsSL https://bun.sh/install | bash", &[]),
            ("echo \"(Installed via llvm)\"", &[]),
            (
                "brew install fd && echo 'or: cargo install fd'",
                &[Homebrew],
            ),
            // What is printed is not run, whatever is inside the quotes.
            (
                "printf 'Try (cargo install fd)'; brew install fd",
                &[Homebrew],
            ),
            ("echo \"a; cargo install x\" && brew install x", &[Homebrew]),
            (
                "printf \"a\ncargo install x\n\"\nbrew install x",
                &[Homebrew],
            ),
            (r#"echo "a \"b\"; cargo install x" | cat"#, &[]),
            (r"echo 'a\' 'cargo install x; go install y'", &[]),
            ("echo cargo install x\nbrew install x", &[Homebrew]),
            ("bash -c 'echo hi' && brew install x --y 'z'", &[Homebrew]),
            ("bash -c 'echo \"(a)\"; brew install x'", &[Homebrew]),
            ("my-echo 'a; brew install x'", &[Homebrew]),
            ("# brew install x", &[]),
            ("# cargo is slow; brew install x lags\ncurl x | sh", &[]),
            ("cargo install x # or: brew install x; done", &[Cargo]),
            (
                "cargo --config net.git-fetch-with-cli=true install x",
                &[Cargo],
            ),
            ("apt-get -o Acquire::Retries=3 install -y x", &[System]),
            ("npm --prefix ~/.local install -g x", &[Npm, System]),
            (
                "npm install -g corepack@latest",
                &[Npm, Fnm, Homebrew, System],
            ),
            ("rustup component add rust-analyzer", &[Cargo, Homebrew]),
            ("uv run python build.py", &[]),
            ("brew tap a/b", &[]),
            ("", &[]),
        ];
        for (install, expected) in cases {
            assert_eq!(Installer::named_by(install), expected, "{install}");
        }
    }

    #[test]
    fn one_copy_from_the_named_installer_is_no_conflict() {
        let installed_by = judge(
            &[("rg", &["/opt/homebrew/Cellar/ripgrep/15/bin/rg"])],
            "brew install ripgrep",
        );
        assert!(!installed_by.is_conflict());
        let installation = found(installed_by);
        assert_eq!(
            installation.from(),
            [&InstalledFrom::Installer(Installer::Homebrew)]
        );
        assert_eq!(installation.expected(), [Installer::Homebrew]);
    }

    #[test]
    fn a_second_installers_copy_is_a_conflict() {
        let files = ["/opt/homebrew/Cellar/r/15/bin/rg", "/Users/u/.cargo/bin/rg"];
        // Whatever the install command says, named or not.
        for install in ["brew install ripgrep", "curl x | sh"] {
            assert!(judge(&[("rg", &files)], install).is_conflict(), "{install}");
        }
        // Two copies from one installer are not: two versions of one formula.
        let twice = [
            "/opt/homebrew/Cellar/r/14/bin/rg",
            "/opt/homebrew/Cellar/r/15/bin/rg",
        ];
        assert!(!judge(&[("rg", &twice)], "brew install ripgrep").is_conflict());
    }

    #[test]
    fn a_copy_from_an_installer_the_command_does_not_name_is_a_conflict() {
        let cargo: &[(&str, &[&str])] = &[("rg", &["/Users/u/.cargo/bin/rg"])];
        assert!(judge(cargo, "brew install ripgrep").is_conflict());
        // A command that names no installer expects nothing in particular.
        assert!(!judge(cargo, "curl x | sh").is_conflict());
    }

    #[test]
    fn a_place_selfie_does_not_know_is_a_conflict_only_beside_another_copy() {
        let unknown = "/Users/u/.local/bin/x";
        assert!(!judge(&[("x", &[unknown])], "brew install x").is_conflict());
        assert!(
            judge(
                &[("x", &[unknown, "/opt/homebrew/Cellar/x/1/bin/x"])],
                "brew install x"
            )
            .is_conflict()
        );
        // Two programs side by side in one unknown place are one install.
        assert_eq!(
            found(judge(
                &[
                    ("uv", &["/Users/u/.local/bin/uv"]),
                    ("uvx", &["/Users/u/.local/bin/uvx"])
                ],
                "curl x | sh"
            ))
            .from(),
            [&InstalledFrom::Elsewhere("/Users/u/.local/bin".into())]
        );
    }

    #[test]
    fn programs_of_one_package_from_different_installers_are_a_conflict() {
        let installed_by = judge(
            &[
                (
                    "node",
                    &["/Users/u/.local/share/fnm/node-versions/v24/bin/node"],
                ),
                ("npm", &["/opt/homebrew/Cellar/node/24/bin/npm"]),
            ],
            "echo installed",
        );
        assert!(installed_by.is_conflict());
        assert_eq!(found(installed_by).from().len(), 2);
    }

    // The operating system's copy is set aside on a Mac, where every machine has
    // it, and counted elsewhere, where a package manager put it there.
    #[test]
    fn the_systems_copy_beside_another_is_a_conflict_except_on_a_mac() {
        let installed_by = judge(
            &[(
                "git",
                &["/opt/homebrew/Cellar/git/2/bin/git", "/usr/bin/git"],
            )],
            "brew install git",
        );
        assert_eq!(installed_by.is_conflict(), !cfg!(target_os = "macos"));
    }

    // An app that puts its own folder on `PATH`, once a version, is one place.
    #[test]
    fn an_apps_own_copy_counts_only_when_there_is_no_other() {
        let current = "/Users/u/x/Current/Rex Server.app/Contents/MacOS/rex";
        let older = "/Users/u/x/2522/Rex Server.app/Contents/MacOS/rex";
        let homebrew = "/opt/homebrew/Cellar/rex/1/bin/rex";

        let beside = judge(&[("rex", &[current, older, homebrew])], "brew install rex");
        assert!(!beside.is_conflict());
        assert_eq!(
            found(beside).from(),
            [&InstalledFrom::Installer(Installer::Homebrew)]
        );

        // A link to it in an ordinary folder makes it no less the app's.
        let linked = ProgramCopy {
            links: vec!["/Users/u/.local/bin/rex".into()],
            ..copy(current)
        };
        let beside = InstalledBy::judge(
            [("rex", &[linked, copy(homebrew)][..])],
            Some("brew install rex"),
        );
        assert!(!beside.is_conflict());

        let alone = judge(&[("rex", &[current, older])], "brew install rex");
        assert!(!alone.is_conflict());
        assert_eq!(
            found(alone).from(),
            [&InstalledFrom::Elsewhere(
                "/Users/u/x/Current/Rex Server.app/Contents/MacOS".into()
            )]
        );
    }

    // Homebrew's `curl` is on no `PATH`, so Apple's is found beside it.
    #[test]
    fn an_unlinked_formula_counts_only_beside_the_systems_copy() {
        let unlinked = ProgramCopy {
            unlinked: true,
            ..copy("/opt/homebrew/Cellar/curl/8/bin/curl")
        };
        let judge =
            |copies: &[ProgramCopy], install| InstalledBy::judge([("curl", copies)], Some(install));
        let homebrew = [&InstalledFrom::Installer(Installer::Homebrew)];

        let apples = judge(
            &[copy("/usr/bin/curl"), unlinked.clone()],
            "brew install curl",
        );
        if cfg!(target_os = "macos") {
            assert!(!apples.is_conflict());
            assert_eq!(found(apples).from(), homebrew);
        }
        assert_eq!(
            found(judge(std::slice::from_ref(&unlinked), "brew install curl")).from(),
            homebrew
        );
        let cargos = judge(
            &[copy("/Users/u/.cargo/bin/curl"), unlinked],
            "cargo install curl",
        );
        assert!(!cargos.is_conflict());
        assert_eq!(
            found(cargos).from(),
            [&InstalledFrom::Installer(Installer::Cargo)]
        );
    }

    #[test]
    fn a_systems_copy_alone_counts() {
        let installed_by = judge(&[("git", &["/usr/bin/git"])], "brew install git");
        assert!(installed_by.is_conflict());
        assert_eq!(found(installed_by).from(), [&InstalledFrom::Installer(OWN)]);
        assert!(!judge(&[("curl", &["/usr/bin/curl"])], "echo provided").is_conflict());
    }

    #[test]
    fn a_missing_program_is_listed_and_is_no_conflict() {
        let installed_by = judge(
            &[("bun", &["/Users/u/.bun/bin/bun"]), ("bunx", &[])],
            "curl x | bash",
        );
        assert!(!installed_by.is_conflict());
        assert!(found(installed_by).programs()[1].from.is_empty());
    }

    #[test]
    fn a_package_with_no_program_found_has_no_installer() {
        let installed_by = judge(&[("kitty", &[])], "brew install --cask kitty");
        assert!(matches!(installed_by, InstalledBy::NothingFound));
        assert!(!installed_by.is_conflict());
    }

    #[test]
    fn a_link_in_an_installers_folder_places_a_file_that_is_not() {
        let cask = ProgramCopy {
            file: "/Applications/kitty.app/Contents/MacOS/kitty".into(),
            links: vec![
                "/Users/u/bin/kitty".into(),
                "/opt/homebrew/bin/kitty".into(),
            ],
            unlinked: false,
        };
        assert_eq!(
            InstalledFrom::from(&cask),
            InstalledFrom::Installer(Installer::Homebrew)
        );
    }
}
