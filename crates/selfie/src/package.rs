mod builder;
pub(crate) mod collect;
pub mod event;
pub mod installer;
pub mod port;
pub(crate) mod refusal;
pub mod repository;
pub mod service;
mod spelled_path;
pub mod validate;

/// Re-export read-only git status types used by the package service layer.
pub mod git {
    pub use crate::git::{GitDirectoryStatus, GitFileStatus, GitStatusError, GitStatusProvider};

    #[cfg(any(test, feature = "with_mocks"))]
    pub use crate::git::MockGitStatusProvider;
}

/// Re-export the concrete git adapter under its package-layer name.
pub mod git_adapter {
    pub use crate::git::GixGitAdapter as GixGitStatusProvider;
}

pub use self::builder::{EnvironmentConfigBuilder, PackageBuilder};
pub use self::event::ListScope;
pub(crate) use self::refusal::{RefusalReason, SpecRefusal, UnknownEntryKey};
pub use self::service::{InstallOptions, PackageService, SpecService};
pub use self::spelled_path::SpelledPath;

// Core package entity and related types
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_saphyr::{Location, Spanned};

use crate::fs::mode::{FileMode, InvalidMode};
use crate::fs::target::{HomeDir, TargetPath, expand_target_path};
use crate::parts::{Message, Parts};

/// Package data for editing operations
///
/// Contains a package and its file metadata for editing workflows.
/// Can represent either an existing package loaded from the repository
/// or a new package template ready for creation.
#[derive(Debug, Clone)]
pub struct GetPackage {
    /// The package content (either loaded or template)
    pub(crate) package: Package,
    /// The file path where the package is/should be stored
    pub(crate) file_path: PathBuf,
    /// Whether this is a new package (true) or existing (false)
    pub(crate) is_new: bool,
}

impl GetPackage {
    /// Create a minimal package template to start a new package from.
    #[must_use]
    pub fn new(name: &str, packages_directory: &std::path::Path) -> Self {
        let file_path = packages_directory.join(format!("{name}.yml"));
        let package = Package::new_template(name);

        Self {
            package,
            file_path,
            is_new: true,
        }
    }

    /// Wrap a package already loaded from the repository, with the path it came
    /// from.
    #[must_use]
    pub fn from_existing(package: Package, file_path: PathBuf) -> Self {
        Self {
            package,
            file_path,
            is_new: false,
        }
    }

    /// Get a reference to the package content
    #[must_use]
    pub fn package(&self) -> &Package {
        &self.package
    }

    /// Get a mutable reference to the package content
    pub fn package_mut(&mut self) -> &mut Package {
        &mut self.package
    }

    /// Get the file path where the package is/should be stored
    #[must_use]
    pub fn file_path(&self) -> &std::path::Path {
        &self.file_path
    }

    /// Whether this is a new package (true) or existing (false)
    #[must_use]
    pub fn is_new(&self) -> bool {
        self.is_new
    }

    /// Consume the `GetPackage` and return the inner `Package`
    #[must_use]
    pub fn into_package(self) -> Package {
        self.package
    }
}

/// Where a dotfile's content comes from.
///
/// `Template` and `Provider` are secret-bearing: their content is produced by
/// running user-supplied commands at deploy time, is held only in memory, and is
/// never recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentSource<'a> {
    /// A file in the package repository, copied as-is.
    RepoFile(SpelledPath<'a>),
    /// A repository file rendered by substituting named values.
    Template {
        source: SpelledPath<'a>,
        vars: &'a BTreeMap<String, String>,
    },
    /// A command whose standard output is the entire content.
    Provider(&'a str),
}

impl ContentSource<'_> {
    /// Whether deploying this content runs commands and writes a credential.
    // Matched without a wildcard, so a new kind of content has to answer.
    #[must_use]
    pub fn is_secret_bearing(&self) -> bool {
        match self {
            Self::RepoFile(_) => false,
            Self::Template { .. } | Self::Provider(_) => true,
        }
    }
}

/// Where an entry's content comes from, as `selfie dotfiles list` and the MCP
/// server's human-readable fallback say it. Deploy's events carry a
/// [`DotfileSource`](event::DotfileSource), which words it the same way.
///
/// Renders references only — a repository path, a command string, var *names* —
/// never a resolved value. Nothing here runs a command or reads a template, so
/// describing an entry can neither leak a secret nor trigger an authentication
/// prompt.
impl std::fmt::Display for ContentSource<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RepoFile(source) => write_file_source(f, &source.as_written(), &[]),
            Self::Template { source, vars } => {
                let names: Vec<&str> = vars.keys().map(String::as_str).collect();
                write_file_source(f, &source.as_written(), &names)
            }
            Self::Provider(command) => write_command_source(f, command),
        }
    }
}

// The one wording for a file source and a command source, which every
// `Display` of a source uses so the forms cannot drift apart.
pub(crate) fn write_file_source(
    f: &mut std::fmt::Formatter<'_>,
    path: &dyn std::fmt::Display,
    vars: &[&str],
) -> std::fmt::Result {
    if vars.is_empty() {
        write!(f, "{path}")
    } else {
        write!(f, "{path} (vars: {})", vars.join(", "))
    }
}

pub(crate) fn write_command_source(
    f: &mut std::fmt::Formatter<'_>,
    command: &str,
) -> std::fmt::Result {
    write!(f, "command: {command}")
}

/// Why an entry has no content source, and therefore cannot be deployed.
///
/// A malformed entry reaches the deploy path intact, because **deploy does not run
/// validation**: package loading splits on parse failures alone
/// (`ListPackagesOutput::valid_packages` is `filter_map(Result::ok)`) and `selfie
/// spec validate` is a separate, advisory command.
///
/// Refusing is the caller's decision and nothing here can force it — `let Ok(x) = …
/// else { continue }` compiles — so **report the refusal**: dropping one leaves a
/// dotfile that never deploys and no diagnostic. Each consumer has a test for that.
///
/// Carries the reason, so a caller can name the key or var at fault. Borrows from
/// the entry, so the refusal itself costs no allocation; rendering it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidEntry<'a> {
    /// Neither `source` nor `command` is set, both are, or `command` is
    /// combined with `vars`.
    Shape,
    /// The entry carries keys this type does not model — a misspelling such as
    /// `var:` for `vars:`, or an anchor definition whose name collides with a
    /// real field.
    UnknownKeys(&'a [UnknownKey]),
    /// A `vars` name that [`template::render`](crate::dotfile_service) can never
    /// substitute, so the placeholder would deploy verbatim.
    VarName(&'a str),
    /// The value of `mode` is not a file mode.
    Mode(&'a InvalidMode),
    /// `mode` lets the group or others reach the file, on an entry whose content
    /// comes from commands and may therefore hold a credential.
    SharedSecret(FileMode),
}

impl InvalidEntry<'_> {
    /// Why the entry has no content source, without the anchor advice an
    /// unrecognized key may carry: for a narrow place, such as a table cell, where
    /// the full sentence is too long. The `Display` form carries the advice.
    #[must_use]
    pub fn brief(&self) -> String {
        match self {
            Self::UnknownKeys(keys) => unknown_key_messages(keys),
            Self::Shape | Self::VarName(_) | Self::Mode(_) | Self::SharedSecret(_) => {
                self.to_string()
            }
        }
    }
}

crate::parts::display_from_parts!(InvalidEntry<'_>);

// An unknown key enters as the parts that word it, shared with the other
// levels' refusals, with the key as a name; a var name is a name.
impl crate::parts::Composed for InvalidEntry<'_> {
    fn parts(&self) -> crate::parts::Parts<'_> {
        let parts = crate::parts::Parts::new();
        match self {
            Self::Shape => parts.text(
                "set exactly one of 'source' or 'command', with 'vars' only alongside 'source'",
            ),
            Self::UnknownKeys(keys) => parts.append(describe_unknown_keys::<DotfileField>(keys)),
            Self::VarName(name) => parts.text("dotfile var name '").name(*name).text(
                "' cannot be substituted, so the placeholder would deploy verbatim; names must \
                 match [A-Za-z_][A-Za-z0-9_]*",
            ),
            // `without_final`, since a refusal reason ends without a period.
            Self::Mode(invalid) => parts
                .append(crate::parts::Composed::parts(*invalid))
                .text(". ")
                .text(invalid.suggestion())
                .without_final('.'),
            Self::SharedSecret(mode) => parts.text("'mode' is '").word(mode).text(
                "', which lets the group or others reach a file that may hold a \
                 credential; an entry with 'command' or 'vars' takes a mode for its owner \
                 alone, such as \"0600\"",
            ),
        }
    }
}

/// Whether `key` is an underscore-prefixed anchor definition whose name
/// collides with a field of level `F`.
///
/// `_`-prefixed keys are otherwise legal anywhere — that is what lets a package
/// file define YAML anchors without `deny_unknown_fields` rejecting them
/// The collision is the exception: `_vars:` is indistinguishable
/// from a typo for `vars:`, and reading it as an anchor deploys the template
/// *unrendered* with the bindings silently absent.
///
/// Parameterized over the level rather than hard-coded, because the same rule
/// applies at three levels against **different** field sets, and which set is in
/// force is the entire reason a top-level `_target:` is legal while an entry's
/// `_target:` is not.
fn shadows_field<F: KnownFields>(key: &str) -> bool {
    shadowed_field::<F>(key).is_some()
}

// The field of `F` that `key` is an underscore away from.
fn shadowed_field<F: KnownFields>(key: &str) -> Option<&'static str> {
    let anchor = key.strip_prefix('_')?;
    F::NAMES.iter().copied().find(|name| *name == anchor)
}

/// The package name a spec file name claims, or `None` if it names no spec.
///
/// A name is the stem with case folded. The extension must be `.yml` or
/// `.yaml`, compared ignoring case, and never distinguishes one package from
/// another: `Neovim.YML`, `neovim.yml` and `neovim.yaml` all yield `neovim`.
pub(crate) fn spec_name_from_file_name(file_name: &str) -> Option<String> {
    // One definition of package identity, because every copy that drifted from
    // it became a defect: a case-sensitive extension test hid `Neovim.YML` from
    // the push guard while the loader still read it as a spec, and a
    // whole-file-name key let `neovim.yml` and `neovim.yaml` past that guard
    // while the loader called them ambiguous.
    //
    // The stem folds with `to_lowercase` rather than `eq_ignore_ascii_case`
    // because a name admits any Unicode alphanumeric, so `Ünicode` and
    // `ünicode` are one name. Extensions are a closed ASCII set, so they need
    // no allocation to compare.
    let (stem, extension) = file_name.rsplit_once('.')?;

    // An empty stem means a leading dot and nothing before it, so `.yml` is a
    // hidden file rather than a package whose name is the empty string.
    // `Path::extension` reports no extension for such a name, and a caller that
    // disagreed with it would start grouping every hidden YAML file in a
    // directory under one name.
    if stem.is_empty() {
        return None;
    }

    (extension.eq_ignore_ascii_case("yml") || extension.eq_ignore_ascii_case("yaml"))
        .then(|| stem.to_lowercase())
}

/// Whether `name` is usable as a package or dotfile spec name.
///
/// A name is letters, digits, `-`, `_`, `.`, `@` and `+`, neither starting nor
/// ending with a dot, and not ending in `.yml` or `.yaml` in any case. The
/// invisible Hangul fillers are not letters here, though Unicode counts them.
pub(crate) fn is_valid_spec_name(name: &str) -> bool {
    // One rule for a spec file's stem at load, the `name:` field at validation,
    // and the name `dotfiles track --name` is given, so no package loads that cannot
    // be tracked into, or tracks and never loads.
    //
    // No leading dot refuses `.`, `..` and hidden names, which would put a copy
    // directory at or above the package directory. No `.yml` suffix: a copy
    // directory `foo.yml` would list as the spec `foo`, since enumeration asks
    // only for a file name. `@` and `+` admit Homebrew-style names such as
    // `node@20` and `g++`.
    let lower = name.to_lowercase();
    !name.is_empty()
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !lower.ends_with(".yml")
        && !lower.ends_with(".yaml")
        && name.chars().all(|c| {
            (c.is_alphanumeric() && !is_hangul_filler(c))
                || matches!(c, '-' | '_' | '.' | '@' | '+')
        })
}

/// Whether `c` is one of the Hangul fillers, which show as nothing.
// They render as nothing yet pass `is_alphanumeric`, so `git` and `git` plus a
// filler would be two specs that read alike. They are the only such
// characters, which is what lets the CLI show every name the rule accepts as it
// is written.
fn is_hangul_filler(c: char) -> bool {
    matches!(c, '\u{115F}' | '\u{1160}' | '\u{3164}' | '\u{FFA0}')
}

/// Why a spec cannot be created under `name`, or `None` when it can: `name`
/// breaks the rule every spec's name follows. [`Uncreatable::refusal`]
/// words it.
///
/// [`Uncreatable::refusal`]: crate::package::event::Uncreatable::refusal
#[must_use]
pub fn spec_name_refusal(name: &str) -> Option<crate::package::event::Uncreatable> {
    (!is_valid_spec_name(name)).then_some(crate::package::event::Uncreatable::InvalidName)
}

/// The rule every spec's name follows, worded as a remedy for a refusal.
pub const SPEC_NAME_RULE: &str = "use only letters other than the invisible Hangul fillers, \
     digits, '-', '_', '.', '@' and '+', with no dot at the start or end and no '.yml' or '.yaml' \
     ending";

/// The package name a spec file's path claims, or `None` if it names no spec.
pub(crate) fn spec_name_of(path: &std::path::Path) -> Option<String> {
    path.file_name()
        .and_then(|file_name| file_name.to_str())
        .and_then(spec_name_from_file_name)
}

/// [`spec_name_of`] as the file spells it, before case is folded.
pub(crate) fn spec_name_as_spelled(path: &std::path::Path) -> Option<String> {
    spec_name_of(path)?;
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
}

/// `items` grouped by the package name each one's file name claims, each group
/// sorted. An item whose file name claims no name is left out.
///
/// The one grouping of files by package name, so every caller asking which files
/// claim one name gets the same answer.
pub(crate) fn group_by_spec_name<T, I, F>(
    items: I,
    file_name: F,
) -> std::collections::BTreeMap<String, Vec<T>>
where
    T: Ord,
    I: IntoIterator<Item = T>,
    F: Fn(&T) -> Option<&str>,
{
    let mut groups: std::collections::BTreeMap<String, Vec<T>> = std::collections::BTreeMap::new();
    for item in items {
        if let Some(name) = file_name(&item).and_then(spec_name_from_file_name) {
            groups.entry(name).or_default().push(item);
        }
    }
    // Sorted, because enumeration order differs between file systems and a caller
    // may name every item in a group.
    for group in groups.values_mut() {
        group.sort();
    }
    groups
}

/// A dotfile entry with the field path that names it in its package file.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScopedEntry<'a> {
    /// The environment whose `dotfiles` list holds it, or `None` for the shared
    /// list.
    pub(crate) environment: Option<&'a str>,
    /// Its position in that list.
    pub(crate) index: usize,
    pub(crate) entry: &'a DotfileEntry,
}

impl<'a> ScopedEntry<'a> {
    pub(crate) fn shared(index: usize, entry: &'a DotfileEntry) -> Self {
        Self {
            environment: None,
            index,
            entry,
        }
    }

    pub(crate) fn environment(environment: &'a str, index: usize, entry: &'a DotfileEntry) -> Self {
        Self {
            environment: Some(environment),
            index,
            entry,
        }
    }

    /// The path naming the entry, such as `dotfiles[0]` or
    /// `environments.work.dotfiles[1]`.
    pub(crate) fn field(&self) -> String {
        self.field_parts().to_string()
    }

    /// The same path as parts, with the environment as a name.
    pub(crate) fn field_parts(&self) -> crate::parts::Parts<'a> {
        let parts = crate::parts::Parts::new();
        match self.environment {
            None => parts,
            Some(environment) => parts.text("environments.").name(environment).text("."),
        }
        .text("dotfiles[")
        .word(self.index)
        .text("]")
    }

    /// Whether `self` and `other` are the same entry of the same list.
    pub(crate) fn is(&self, other: &ScopedEntry<'_>) -> bool {
        (self.environment, self.index) == (other.environment, other.index)
    }
}

/// Two or more dotfile entries that deploy to one target.
#[derive(Debug, Clone)]
pub(crate) struct TargetCollision<'a> {
    /// The target they share, as `expand_target_path` gives it.
    pub(crate) target: TargetPath,
    /// The entries: shared ones first, then each environment's, in list order.
    pub(crate) members: Vec<ScopedEntry<'a>>,
}

impl TargetCollision<'_> {
    /// Each entry's field path, in order.
    pub(crate) fn fields(&self) -> Vec<String> {
        self.members.iter().map(ScopedEntry::field).collect()
    }

    /// Whether `entry` is one of the entries.
    pub(crate) fn contains(&self, entry: &ScopedEntry<'_>) -> bool {
        self.members.iter().any(|member| member.is(entry))
    }

    /// The entries and the target, as a clause: `dotfiles[0] and dotfiles[1]
    /// both deploy to '/home/me/.x'`.
    pub(crate) fn describe(&self) -> crate::parts::Parts<'_> {
        let fields = self.members.iter().map(ScopedEntry::field_parts).collect();
        deploy_to_clause(fields, &self.target)
    }
}

/// `members` and the `target` they share, as a clause: `a and b both deploy to
/// '/home/me/.x'`, or `a, b and c all deploy to …`.
///
/// # Panics
///
/// If `members` is empty.
pub(crate) fn deploy_to_clause<'a>(
    mut members: Vec<crate::parts::Parts<'a>>,
    target: &'a TargetPath,
) -> crate::parts::Parts<'a> {
    let last = members.pop().expect("a collision has at least two entries");
    let quantifier = if members.len() == 1 { "both" } else { "all" };
    crate::parts::Parts::joined(members, ", ", |member| member)
        .text(" and ")
        .append(last)
        .text(" ")
        .text(quantifier)
        .text(" deploy to '")
        .path(target.path())
        .text("'")
}

/// What to do about a [`TargetCollision`].
pub(crate) const KEEP_ONE_ENTRY: &str = "Keep one entry per target.";

/// What to do about entries of several specs deploying to one target.
pub(crate) const KEEP_ONE_ENTRY_ACROSS_SPECS: &str = "Keep one entry for this target, in one spec.";

/// Every one of `found`, a value with the context it was found in, kept once per
/// `key`, in the order first found, with every context it was found in.
pub(crate) fn seen_in<E, C, K: Ord>(
    found: impl IntoIterator<Item = (E, C)>,
    key: impl Fn(&C) -> K,
) -> Vec<(C, Vec<E>)> {
    let mut index: BTreeMap<K, usize> = BTreeMap::new();
    let mut seen: Vec<(C, Vec<E>)> = Vec::new();
    for (context, value) in found {
        match index.entry(key(&value)) {
            std::collections::btree_map::Entry::Occupied(at) => seen[*at.get()].1.push(context),
            std::collections::btree_map::Entry::Vacant(at) => {
                at.insert(seen.len());
                seen.push((value, vec![context]));
            }
        }
    }
    seen
}

/// Whether an environment entry overrides a shared entry, from their targets
/// expanded against no home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Override {
    /// On every home: the two targets are one text.
    Always,
    /// Only on the machine whose home is this.
    OnHome(PathBuf),
    /// On no home.
    Never,
}

/// Whether the environment entry at `env_key` overrides the shared entry at
/// `shared_key`, both expanded against no home.
pub(crate) fn overrides(env_key: &TargetPath, shared_key: &TargetPath) -> Override {
    if env_key == shared_key {
        Override::Always
    } else {
        home_joining(env_key, shared_key).map_or(Override::Never, Override::OnHome)
    }
}

// The home on which `a` and `b`, keys from `expand_target_path` against no home,
// name one file: one is absolute and the other `~/` plus a path the absolute one
// ends with. A `~` key that climbs out of home with `..` is not judged.
fn home_joining(a: &TargetPath, b: &TargetPath) -> Option<PathBuf> {
    let (absolute, tilde) = match (a.path().is_absolute(), b.path().is_absolute()) {
        (true, false) => (a.path(), b.path()),
        (false, true) => (b.path(), a.path()),
        _ => return None,
    };
    let below_home = tilde.strip_prefix("~").ok()?;
    if below_home.as_os_str().is_empty()
        || below_home
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    let depth = below_home.components().count();
    let home: PathBuf = absolute
        .components()
        .take(absolute.components().count().checked_sub(depth)?)
        .collect();
    (absolute.ends_with(below_home) && is_conventional_home(&home)).then_some(home)
}

// Whether `home` is where a home directory conventionally is: `/root`, or a
// direct child of `/Users`, `/home` or `/var/home`. Elsewhere a `~` target the
// absolute path ends with is a coincidence of names, such as `/usr/local/bin/x`
// and `~/bin/x`, and a note about it would be noise.
fn is_conventional_home(home: &std::path::Path) -> bool {
    home == std::path::Path::new("/root")
        || home.parent().is_some_and(|parent| {
            ["/Users", "/home", "/var/home"]
                .iter()
                .any(|base| parent == std::path::Path::new(base))
        })
}

/// Every target two or more entries of any one of `lists` resolve to, once `~`
/// is expanded against `home`. Groups from different lists sharing a target are
/// merged into one, and an entry listed twice counts once.
// Expanded with `expand_target_path` and never canonicalized: a target must
// reach a writer unresolved, and comparing unresolved paths is the known cost
// of that. A symlinked parent directory therefore hides a collision.
pub(crate) fn target_collisions<'a, H: HomeDir + ?Sized>(
    home: &H,
    lists: &[Vec<ScopedEntry<'a>>],
) -> Vec<TargetCollision<'a>> {
    fn group_by_target<'g, 'a>(
        groups: &'g mut Vec<TargetCollision<'a>>,
        target: TargetPath,
    ) -> &'g mut TargetCollision<'a> {
        match groups.iter().position(|g| g.target == target) {
            Some(i) => &mut groups[i],
            None => {
                groups.push(TargetCollision {
                    target,
                    members: Vec::new(),
                });
                groups.last_mut().expect("just pushed")
            }
        }
    }

    // A list's own groups first: a target only collides where two entries of
    // one list share it. Then the colliding groups are merged by target.
    let mut merged: Vec<TargetCollision<'a>> = Vec::new();
    for list in lists {
        let mut groups: Vec<TargetCollision<'a>> = Vec::new();
        for scoped in list {
            let group = group_by_target(
                &mut groups,
                expand_target_path(home, scoped.entry.target().as_written()),
            );
            if !group.contains(scoped) {
                group.members.push(*scoped);
            }
        }
        for group in groups.into_iter().filter(|g| g.members.len() > 1) {
            let into = group_by_target(&mut merged, group.target);
            for member in group.members {
                if !into.contains(&member) {
                    into.members.push(member);
                }
            }
        }
    }
    // Sorted into the file's order, not the order the lists were searched in.
    for group in &mut merged {
        group.members.sort_by_key(|m| (m.environment, m.index));
    }
    merged
}

/// The dotted path naming `field` inside environment `environment`, such as
/// `environments.work.install`, as diagnostics name it.
pub(crate) fn environment_field(environment: &str, field: &str) -> String {
    format!("environments.{environment}.{field}")
}

/// The path segment naming the dotfile entry at `index` in a `dotfiles` list, such
/// as `dotfiles[0]`, as diagnostics name it.
pub(crate) fn dotfile_field(index: usize) -> String {
    format!("dotfiles[{index}]")
}

/// An unrecognized key, already judged and worded for the level it was found at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownKey {
    /// The key as the file spelled it, for a caller naming its path.
    pub(crate) key: String,
    /// What is wrong with it and what to do about it, naming the key as a name.
    pub(crate) message: crate::parts::Message,
    /// Whether the name collides with a real field of its level, which earns the
    /// level's [`KnownFields::ANCHOR_ADVICE`].
    pub(crate) shadows: bool,
}

impl UnknownKey {
    /// The key as the file spelled it.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// What is wrong with the key and what to do about it, without the anchor
    /// advice the whole refusal carries.
    #[must_use]
    pub fn message(&self) -> &crate::parts::Message {
        &self.message
    }
}

/// `keys` as [`describe_unknown_keys`] words them, without the anchor advice.
pub(crate) fn unknown_key_messages(keys: &[UnknownKey]) -> String {
    join_messages(keys).to_string()
}

fn join_messages<'a>(keys: impl IntoIterator<Item = &'a UnknownKey>) -> crate::parts::Parts<'a> {
    crate::parts::Parts::joined(keys, "; ", |key| {
        crate::parts::Composed::parts(&key.message)
    })
}

/// `keys`, found at level `F`: the keys named like a real field, then `F`'s anchor
/// advice, then the plain misspellings, so the advice sits beside the keys it is
/// about. Ends without a period, like every other reason selfie gives.
pub(crate) fn describe_unknown_keys<F: KnownFields>(
    keys: &[UnknownKey],
) -> crate::parts::Parts<'_> {
    let (shadowing, plain): (Vec<&UnknownKey>, Vec<&UnknownKey>) =
        keys.iter().partition(|key| key.shadows);
    let mut sentences = Vec::new();
    if !shadowing.is_empty() {
        sentences.push(join_messages(shadowing).text(". ").text(F::ANCHOR_ADVICE));
    }
    if !plain.is_empty() {
        sentences.push(join_messages(plain));
    }
    join_sentence_parts(sentences)
}

// Joins clauses into sentences with ". ", capitalizing every one after the
// first. Each clause starts lowercase, because the first follows a caller's
// colon, so only the later ones need a capital.
pub(crate) fn join_sentence_parts<'a>(
    clauses: impl IntoIterator<Item = crate::parts::Parts<'a>>,
) -> crate::parts::Parts<'a> {
    clauses
        .into_iter()
        .enumerate()
        .fold(crate::parts::Parts::new(), |joined, (i, clause)| {
            if i == 0 {
                joined.append(clause)
            } else {
                joined.text(". ").append(clause.capitalized())
            }
        })
}

// Asserts that `fragments` occur in `haystack` in this order, each after the
// end of the one before.
#[cfg(test)]
pub(crate) fn assert_in_order(haystack: &str, fragments: &[&str]) {
    let mut from = 0;
    for fragment in fragments {
        let at = haystack[from..]
            .find(fragment)
            .unwrap_or_else(|| panic!("{fragment:?} missing or out of order: {haystack}"));
        from += at + fragment.len();
    }
}

/// Judge one key against level `F`, returning `None` when it is accepted.
///
/// Membership and wording both come from `F`, so a caller cannot test a key
/// against one level and then explain it in terms of another. Ask this rather
/// than pairing a membership test with a separately chosen sentence.
///
/// `_`-prefixed keys are YAML anchor definitions and pass, unless the remainder
/// names a real field of this level — `_check:` cannot be told apart from a
/// misspelling of `check:`.
pub(crate) fn unknown_key<F: KnownFields>(key: &str) -> Option<UnknownKey> {
    let shadows = shadows_field::<F>(key);

    if (key.starts_with('_') && !shadows) || F::accepts(key) {
        return None;
    }

    Some(UnknownKey {
        key: key.to_string(),
        message: describe_unknown_key_in::<F>(key).into(),
        shadows,
    })
}

/// Say what is wrong with one unrecognized key at level `F`, and what to do about
/// it, naming `F`'s fields.
fn describe_unknown_key_in<F: KnownFields>(key: &str) -> crate::parts::Parts<'_> {
    // The one wording for an unrecognized key at a level, reached through
    // `unknown_key`, so no two surfaces describe the same key differently.
    //
    // The collision message must hold for both readings of the key, because selfie
    // cannot tell them apart; that ambiguity is why the key is refused. It must
    // not say the colliding field is unset: true of a misspelling, false of a
    // `_target: &t` anchor aliased by `target: *t`. So it names the ambiguity and
    // gives the remedy for each reading.
    if let Some(field) = shadowed_field::<F>(key) {
        crate::parts::Parts::new()
            .text("'")
            .name(key)
            .text("' cannot be told apart from a misspelling of the '")
            .text(field)
            .text("' field; rename it, or correct it to '")
            .text(field)
            .text("'")
    } else {
        crate::parts::Parts::new()
            .text("unknown field '")
            .name(key)
            .text("'; expected one of: ")
            .append(crate::parts::Parts::joined(F::NAMES, ", ", |name| {
                crate::parts::Parts::new().text(name)
            }))
    }
}

/// Re-read a package file's top level as a map of keys to opaque values.
///
/// The one parse behind every unknown-key check, so deploy and
/// `selfie spec validate` cannot disagree about whether a file could be read
/// back. Empty input is an empty map: a file with no content has no keys.
///
/// # Errors
///
/// Returns the parse failure. The package parsed once already, so a failure
/// here means the two views of the file disagree.
pub(crate) fn parse_top_level(
    raw_yaml: &str,
) -> Result<HashMap<String, serde::de::IgnoredAny>, crate::yaml::ParseFailure> {
    // Not a workaround: serde-saphyr answers an empty map for empty input today.
    // It does not document that, and the answer decides whether deploy warns about
    // an empty file, so it is pinned here rather than inherited.
    if raw_yaml.is_empty() {
        return Ok(HashMap::new());
    }

    // Only the keys are inspected, so the values are read as `IgnoredAny`, which
    // holds nothing. A type that holds values would refuse the ones it has no room
    // for, and so refuse the package: `serde_json::Value` cannot hold an integer
    // wider than 64 bits or a mapping keyed by a sequence. What still fails here
    // is a value serde-saphyr refuses to read without a type to read it as, such
    // as `description: !!timestamp zz`, which the package reads as text.
    crate::yaml::parse(raw_yaml)
}

/// What a package file's top level holds that a package does not accept.
#[derive(Debug, Clone, Default)]
pub(crate) enum TopLevelKeys {
    /// No file behind this package, so there is nothing a user could misspell.
    #[default]
    NoSource,
    /// The file was read back. Every top-level key a package does not accept,
    /// already worded for that level, sorted, and empty when there is none.
    Checked(Vec<UnknownKey>),
    /// The file could not be read back, so its top-level keys were never
    /// examined. Carries the parse failure for a caller to report.
    Unchecked(crate::yaml::ParseFailure),
}

/// The top-level keys of `raw_yaml` that a package file does not accept.
///
/// The same set `selfie spec validate` reports as errors: a misspelling such as
/// `configs:`, and an anchor whose name hides a real field. A `_`-prefixed
/// anchor that hides nothing is legal and absent from it.
///
/// YAML that cannot be read back is [`Unchecked`](TopLevelKeys::Unchecked)
/// rather than clean, because no key of it was ever looked at.
///
/// Sorted, because `serde_saphyr` hands back a `HashMap` and two runs over the
/// same file must name the keys in the same order — otherwise the warning text
/// varies between runs on Linux, where hash order is not insertion order.
fn top_level_keys(raw_yaml: &str) -> TopLevelKeys {
    let raw = match parse_top_level(raw_yaml) {
        Ok(raw) => raw,
        Err(error) => return TopLevelKeys::Unchecked(error),
    };

    let mut keys: Vec<String> = raw.into_keys().collect();
    keys.sort();

    // `unknown_key` decides membership and wording together, so the level is
    // named once here and what comes out is already worded for it. Handing a
    // consumer bare keys had it name a level again a call frame away, where
    // nothing tied the two choices together (selfie-vhw4). Nothing is filtered
    // out of what it returns, so no message is built and discarded -- do not add
    // a pre-filter, which would name the level twice again.
    TopLevelKeys::Checked(
        keys.iter()
            .filter_map(|key| unknown_key::<PackageField>(key))
            .collect(),
    )
}

/// Why selfie takes an entry's file for one that may hold a credential.
///
/// Converts to a label for an adapter: `"owner_only_file"`.
#[derive(Debug, Clone, PartialEq, Eq, strum::IntoStaticStr)]
pub enum PrivateBecause {
    /// The entry's `mode` gives the group and others nothing.
    #[strum(serialize = "private_entry")]
    OwnerOnlyMode,
    /// The entry has no `mode`, and its target or its repository file gives the group and
    /// others nothing.
    #[strum(serialize = "owner_only_file")]
    OwnerOnlyOnDisk,
    /// The entry's content comes from commands.
    #[strum(serialize = "secret_bearing_entry")]
    RunsCommands,
    /// Selfie refuses the entry for this reason, so what it was meant to say is unknown.
    /// The reason ends without a period.
    #[strum(serialize = "refused_entry")]
    Refused(Message),
}

/// The modes of an entry's files on this machine. `None` for one that is not there, or
/// that was not looked at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModesOnDisk {
    /// The target's mode.
    pub target: Option<FileMode>,
    /// The mode of the file in the repository.
    pub repository: Option<FileMode>,
}

/// The advice that goes with [`DotfileEntry::exposed_target`], for a repository file at
/// `found`.
pub(crate) fn protect_target_advice(found: FileMode) -> crate::parts::Parts<'static> {
    crate::parts::Parts::new()
        .text("To keep others out of the target, give the entry mode: \"")
        .word(found)
        .text("\".")
}

impl PrivateBecause {
    /// The reason as a clause that follows "since".
    #[must_use]
    pub fn clause(&self) -> &'static str {
        match self {
            Self::OwnerOnlyMode => "the entry's mode makes it private",
            Self::OwnerOnlyOnDisk => {
                "only you can access the target or the repository file, and the entry has no mode"
            }
            Self::RunsCommands => "its content comes from commands",
            Self::Refused(_) => "selfie refuses its entry",
        }
    }
}

/// A dotfile mapping from a content source to a deployment target.
///
/// Exactly one of `source` or `command` is valid, and `vars` accompanies only
/// `source`. [`content_source`](Self::content_source) is the abstraction over
/// them.
///
/// An unrecognized key is recorded rather than dropped, which makes
/// `content_source` report
/// [`InvalidEntry::UnknownKeys`] so deploy refuses the entry.
// The fields stay `Option`s rather than collapsing into an enum because `Package`
// is deserialized straight from YAML, and validation has to observe "both set"
// and "neither set" to report them.
//
// Recording unknown keys matters because every field bar `target` is optional, so
// a misspelled one is silently dropped. `var:` for `vars:` would deploy a
// template unrendered -- literal `{{ api_key }}` -- over a credentials target.
//
// `deny_unknown_fields` cannot do this: it rejects `_`-prefixed anchors, and a
// rejected key fails the whole package file to parse.
#[derive(Debug, Clone, Eq, Serialize)]
pub struct DotfileEntry {
    // No `#[serde(default)]`: `Deserialize` is hand-written below and supplies its
    // own defaults, so the attribute would be inert. `skip_serializing_if` still
    // applies — it is read by the derived `Serialize`.
    // `Spanned` so a diagnostic can name the line the user wrote, not just the
    // field path. It serializes as the bare value, so a rewrite is unaffected.
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<Spanned<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<Spanned<String>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    vars: BTreeMap<String, String>,
    target: Spanned<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<Spanned<ModeValue>>,

    /// Keys present in the YAML that are not fields of this struct, excluding
    /// `_`-prefixed anchor definitions. Not serialized: a saved package is
    /// written from the struct, so an unknown key is dropped rather than
    /// round-tripped back into the file.
    #[serde(skip)]
    unknown_keys: Vec<UnknownKey>,
}

/// What an entry's `mode` key holds.
// A value that is not a mode is kept rather than failing the parse, so it refuses
// its own entry and not the file, and `ParseFailure` cannot reduce its message to
// "the file is not valid YAML".
#[derive(Debug, Clone, PartialEq, Eq)]
enum ModeValue {
    Mode(FileMode),
    Invalid(InvalidMode),
}

impl Serialize for ModeValue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Mode(mode) => mode.serialize(serializer),
            // `write_package` refuses the file before serializing it. Failing here
            // keeps any other writer from dropping what the user wrote.
            Self::Invalid(invalid) => Err(serde::ser::Error::custom(invalid)),
        }
    }
}

impl<'de> Deserialize<'de> for ModeValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, IgnoredAny, MapAccess, SeqAccess, Visitor};

        const NUMBER: ModeValue = ModeValue::Invalid(InvalidMode::Number);
        const NOT_TEXT: ModeValue = ModeValue::Invalid(InvalidMode::NotText);

        struct ModeVisitor;

        impl<'de> Visitor<'de> for ModeVisitor {
            type Value = ModeValue;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a file mode")
            }

            fn visit_str<E: Error>(self, text: &str) -> Result<ModeValue, E> {
                Ok(text
                    .parse()
                    .map_or_else(ModeValue::Invalid, ModeValue::Mode))
            }

            fn visit_u64<E: Error>(self, _: u64) -> Result<ModeValue, E> {
                Ok(NUMBER)
            }

            fn visit_i64<E: Error>(self, _: i64) -> Result<ModeValue, E> {
                Ok(NUMBER)
            }

            fn visit_u128<E: Error>(self, _: u128) -> Result<ModeValue, E> {
                Ok(NUMBER)
            }

            fn visit_i128<E: Error>(self, _: i128) -> Result<ModeValue, E> {
                Ok(NUMBER)
            }

            fn visit_f64<E: Error>(self, _: f64) -> Result<ModeValue, E> {
                Ok(NUMBER)
            }

            fn visit_bool<E: Error>(self, _: bool) -> Result<ModeValue, E> {
                Ok(NOT_TEXT)
            }

            fn visit_unit<E: Error>(self) -> Result<ModeValue, E> {
                Ok(NOT_TEXT)
            }

            fn visit_none<E: Error>(self) -> Result<ModeValue, E> {
                Ok(NOT_TEXT)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<ModeValue, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(NOT_TEXT)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ModeValue, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(NOT_TEXT)
            }
        }

        // `deserialize_any`, because asking for a string reads an unquoted `0600` as
        // the text "0600" and hides that the quotes are missing.
        deserializer.deserialize_any(ModeVisitor)
    }
}

/// One level's set of accepted keys.
///
/// A type parameter rather than a `&[&str]` argument, so a caller cannot hand a
/// key from one level the field list of another: doing so told the user an
/// environment accepts `name, homepage, description, …` and compiled cleanly.
pub(crate) trait KnownFields: strum::VariantNames + std::str::FromStr {
    /// Every accepted key, in declaration order, for an "expected one of" list.
    const NAMES: &'static [&'static str] = Self::VARIANTS;

    /// Which anchors this level refuses, for a key named like one of its fields.
    /// A clause without a closing period, so a caller can join it.
    const ANCHOR_ADVICE: &'static str;

    /// Whether `key` is one of them.
    fn accepts(key: &str) -> bool {
        key.parse::<Self>().is_ok()
    }
}

/// The keys a dotfile entry accepts.
///
/// `target` is here and deliberately absent from [`PackageField`], which is what
/// keeps the documented top-level `_target: &target …` anchor legal.
// A parallel declaration to `DotfileEntry`'s serde field names, which serde
// exposes no way to read at runtime, and to the deserializer's match arms below.
// The match is exhaustive, so a new variant is a compile error there;
// `test_known_dotfile_fields_matches_struct` covers the serde side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumString, strum::VariantNames)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum DotfileField {
    Source,
    Command,
    Vars,
    Target,
    Mode,
}

/// The keys a package file accepts at its top level.
///
/// `target` is deliberately absent, which is what keeps the documented
/// `_target: &target …` anchor legal at this level.
// That absence is load-bearing: adding a `Target` variant refuses every package
// file using the documented pattern, `docs/package-files.md` included.
//
// Parallel to `Package`'s serde field names, for the reason given on
// `DotfileField`; `test_known_fields_matches_package_struct` checks both
// directions, so neither a new field nor a stale variant can drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumString, strum::VariantNames)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum PackageField {
    Name,
    Homepage,
    Description,
    Executables,
    Dotfiles,
    PostInstallNote,
    Environments,
}

/// The keys one `environments.<env>` mapping accepts.
///
/// A third set, distinct from the other two: `target` is not one, so `_target:`
/// is an ordinary anchor here as at the top level, and refused only inside a
/// dotfile entry.
///
/// `_dotfiles:` here costs that environment its overrides — the list reads as
/// empty, so the shared entry deploys instead of the one written for this
/// machine.
// `selfie spec validate` reports that `_dotfiles:`, and deploy refuses the
// package when the environment carrying it is the one in use.
//
// Parallel to `EnvironmentConfig`'s serde field names, for the reason given on
// `DotfileField`; `known_environment_fields_matches_the_struct` checks both
// directions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumString, strum::VariantNames)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum EnvironmentField {
    Install,
    Check,
    InstalledBy,
    Dependencies,
    Recommends,
    Dotfiles,
}

// `NAMES` and `accepts` have default bodies built from the strum supertraits, so a
// level is declared by naming its enum here with its anchor advice.
impl KnownFields for DotfileField {
    const ANCHOR_ADVICE: &'static str =
        "Anchors are legal here; only a name matching a field of this entry is refused";
}
impl KnownFields for PackageField {
    const ANCHOR_ADVICE: &'static str =
        "Anchors are legal here; only a name matching a top-level field is refused";
}
impl KnownFields for EnvironmentField {
    const ANCHOR_ADVICE: &'static str =
        "Anchors are legal here; only a name matching a field of this environment is refused";
}

/// Hand-written so unrecognized keys can be *recorded* rather than rejected.
///
/// A derived impl offers only "ignore silently" or `deny_unknown_fields`, and
/// both are wrong here — see the type's documentation. Written as a visitor
/// rather than `#[serde(flatten)]` into a catch-all map because flatten forces
/// serde's buffering path, which would foreclose putting `Spanned<T>` on these
/// fields to give dotfile diagnostics source locations; flatten on
/// `Package` had to be backed out for that exact reason in d96b82c.
impl<'de> Deserialize<'de> for DotfileEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{Error, IgnoredAny, MapAccess, Visitor};

        struct EntryVisitor;

        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = DotfileEntry;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a dotfile entry")
            }

            fn visit_map<M>(self, mut map: M) -> Result<DotfileEntry, M::Error>
            where
                M: MapAccess<'de>,
            {
                // Each slot's outer `Option` records only whether the key was
                // seen, so the inner type stays exactly what the field declares.
                // `source` and `command` are therefore `Option<Option<String>>`:
                // deserializing them as bare `String` would reject `source: ~`,
                // which the derived impl accepted as `None`.
                // `Spanned` on the slots is what carries the line into a
                // diagnostic. The outer `Option` still records only whether the
                // key was seen, so `source:` written as null stays distinct from
                // `source:` absent.
                let mut source: Option<Option<Spanned<String>>> = None;
                let mut command: Option<Option<Spanned<String>>> = None;
                let mut vars: Option<BTreeMap<String, String>> = None;
                let mut target: Option<Spanned<String>> = None;
                let mut mode: Option<Spanned<ModeValue>> = None;
                let mut unknown_keys = Vec::new();

                while let Some(key) = map.next_key::<String>()? {
                    /// Take a field, refusing a second occurrence.
                    ///
                    /// serde-saphyr rejects duplicate mapping keys in the parser
                    /// under its default `DuplicateKeyPolicy::Error`, so this
                    /// branch is unreachable today. It is kept because
                    /// `MapAccess` does not itself promise unique keys: were that
                    /// policy ever relaxed, silently taking the last value is the
                    /// one outcome a dotfile entry must not have.
                    macro_rules! once {
                        ($slot:ident, $name:literal) => {{
                            if $slot.is_some() {
                                return Err(M::Error::duplicate_field($name));
                            }
                            $slot = Some(map.next_value()?);
                        }};
                    }

                    // Matched through `DotfileField` rather than on the raw
                    // string, so the arms are exhaustive over the same enum the
                    // validators use: a variant added there without a slot here
                    // fails to compile instead of parsing as an unknown key,
                    // which would silently drop the field and refuse the entry.
                    match key.parse::<DotfileField>() {
                        Ok(DotfileField::Source) => once!(source, "source"),
                        Ok(DotfileField::Command) => once!(command, "command"),
                        Ok(DotfileField::Vars) => once!(vars, "vars"),
                        Ok(DotfileField::Target) => once!(target, "target"),
                        Ok(DotfileField::Mode) => once!(mode, "mode"),
                        Err(_) => {
                            map.next_value::<IgnoredAny>()?;
                            // `_`-prefixed keys are anchor definitions, not data,
                            // which is why this is not `deny_unknown_fields`. An
                            // anchor colliding with a field of this entry is the
                            // exception: `_vars:` cannot be told from a typo for
                            // `vars:`, and reading it as an anchor deploys the
                            // template unrendered.
                            //
                            // Asked of `unknown_key`. This arm is reached only when
                            // the key did not parse, so `accepts` is false and the
                            // answer turns on the anchor rule alone.
                            if let Some(unknown) = unknown_key::<DotfileField>(&key) {
                                unknown_keys.push(unknown);
                            }
                        }
                    }
                }

                Ok(DotfileEntry {
                    source: source.flatten(),
                    command: command.flatten(),
                    vars: vars.unwrap_or_default(),
                    target: target.ok_or_else(|| M::Error::missing_field("target"))?,
                    mode,
                    unknown_keys,
                })
            }
        }

        deserializer.deserialize_map(EntryVisitor)
    }
}

/// Compare only values, ignoring YAML source locations.
///
/// Same reason `Package` hand-writes this: an entry parsed from a file would
/// otherwise never equal one built in memory, because their spans differ. Every
/// round-trip test compares exactly those two.
impl PartialEq for DotfileEntry {
    fn eq(&self, other: &Self) -> bool {
        self.source.as_ref().map(|s| &s.value) == other.source.as_ref().map(|s| &s.value)
            && self.command.as_ref().map(|s| &s.value) == other.command.as_ref().map(|s| &s.value)
            && self.vars == other.vars
            && self.target.value == other.target.value
            && self.mode.as_ref().map(|m| &m.value) == other.mode.as_ref().map(|m| &m.value)
            && self.unknown_keys == other.unknown_keys
    }
}

impl DotfileEntry {
    /// Create a plain repository-file entry.
    pub fn new(source: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            source: Some(unspanned(source.into())),
            command: None,
            vars: BTreeMap::new(),
            target: unspanned(target.into()),
            mode: None,
            unknown_keys: Vec::new(),
        }
    }

    /// The same entry with `mode` as its `mode` key.
    #[must_use]
    pub fn with_mode(mut self, mode: FileMode) -> Self {
        self.mode = Some(unspanned(ModeValue::Mode(mode)));
        self
    }

    /// Keys the YAML carried that this type does not recognize.
    ///
    /// Empty for a programmatically built entry. `_`-prefixed anchor definitions
    /// are not included — they are legal — unless the name collides with a field
    /// of this entry, which is indistinguishable from a misspelling of it.
    pub(crate) fn unknown_keys(&self) -> &[UnknownKey] {
        &self.unknown_keys
    }

    /// Get the repository source path, if this entry has one.
    ///
    /// `None` for a provider entry, whose content comes from a command rather
    /// than from a file in the repository.
    pub fn source(&self) -> Option<SpelledPath<'_>> {
        self.source.as_ref().map(|s| SpelledPath::new(&s.value))
    }

    /// Where `source:` was written, for a diagnostic about it.
    #[must_use]
    pub fn source_location(&self) -> Option<&Location> {
        self.source.as_ref().map(|s| &s.defined)
    }

    /// Get the whole-file provider command, if this entry has one.
    pub fn command(&self) -> Option<&str> {
        self.command.as_ref().map(|s| s.value.as_str())
    }

    /// Where `command:` was written, for a diagnostic about it.
    #[must_use]
    pub fn command_location(&self) -> Option<&Location> {
        self.command.as_ref().map(|s| &s.defined)
    }

    /// Get the variable bindings (name to command). Empty unless this entry is a
    /// template.
    pub fn vars(&self) -> &BTreeMap<String, String> {
        &self.vars
    }

    /// Get the target path (deployment destination, may use `~` for home directory).
    pub fn target(&self) -> SpelledPath<'_> {
        SpelledPath::new(&self.target.value)
    }

    /// Where `target:` was written. Always present for a parsed entry, since the
    /// field is required; `Location::UNKNOWN` for one built in memory.
    #[must_use]
    pub fn target_location(&self) -> &Location {
        &self.target.defined
    }

    /// The mode the entry gives its target. `None` when it has no `mode` key, and
    /// when the key's value is not a mode, which refuses the entry.
    pub fn mode(&self) -> Option<FileMode> {
        match self.mode.as_ref().map(|mode| &mode.value) {
            Some(ModeValue::Mode(mode)) => Some(*mode),
            Some(ModeValue::Invalid(_)) | None => None,
        }
    }

    /// What is wrong with the value of `mode`, when it is not a mode.
    pub(crate) fn invalid_mode(&self) -> Option<&InvalidMode> {
        match self.mode.as_ref().map(|mode| &mode.value) {
            Some(ModeValue::Invalid(invalid)) => Some(invalid),
            Some(ModeValue::Mode(_)) | None => None,
        }
    }

    /// Where `mode:` was written, for a diagnostic about it.
    #[must_use]
    pub fn mode_location(&self) -> Option<&Location> {
        self.mode.as_ref().map(|mode| &mode.defined)
    }

    /// Why the entry's content is kept out of sight, when it is: a conflict of a private
    /// entry shows line counts and no diff, and is never accepted unasked.
    ///
    /// `on_disk` counts only for an entry without a `mode`, which is private when either
    /// file is owner-only. One that names a mode has said whether it is private.
    // The one answer every consumer asks. An entry selfie refuses, for a misspelled `mod`
    // as for a `mode` that is not one, may have meant to keep the file private, so it
    // counts as if it had.
    #[must_use]
    pub fn private_because(&self, on_disk: ModesOnDisk) -> Option<PrivateBecause> {
        if let Err(refusal) = self.content_source() {
            return Some(PrivateBecause::Refused(Message::of(&refusal)));
        }
        if self.runs_commands() {
            return Some(PrivateBecause::RunsCommands);
        }
        if let Some(mode) = self.mode() {
            return mode.is_private().then_some(PrivateBecause::OwnerOnlyMode);
        }
        // Either file counts, since a conflict's diff shows both, and since git writes the
        // repository's copy anew with the umask's mode.
        [on_disk.target, on_disk.repository]
            .into_iter()
            .flatten()
            .any(FileMode::is_private)
            .then_some(PrivateBecause::OwnerOnlyOnDisk)
    }

    /// What to say when the entry copies an owner-only file, has no `mode`, and so leaves
    /// others able to access its target. `None` when there is nothing to say.
    ///
    /// `file` is the repository file and `found` its mode. `target` is the mode of the
    /// target, or `None` when no file is there or the target was not looked at.
    // The mode of an entry with no key is never set, so a warning is all it gets. A target
    // that is owner-only keeps its mode when it is written, so it exposes nothing. That
    // also keeps deploy quiet under a umask of 077 once the target is there.
    //
    // Validation asks this too, so it reads the entry's fields and not `content_source`,
    // whose answer is whether a run may deploy the entry. Any unknown key may be the
    // `mode` misspelled, and then "has no mode" would be wrong.
    pub(crate) fn exposed_target(
        &self,
        file: &Path,
        found: FileMode,
        target: Option<FileMode>,
    ) -> Option<Message> {
        let may_have_mode = self.mode.is_some() || !self.unknown_keys.is_empty();
        if may_have_mode || self.runs_commands() || !found.is_private() {
            return None;
        }
        if target.is_some_and(FileMode::is_private) {
            return None;
        }
        let becomes = match target {
            Some(mode) => Parts::new()
                .text("the target stays at mode ")
                .word(mode)
                .text(", which gives others access."),
            None => Parts::new().text("your umask decides whether others can access a new target."),
        };
        Some(
            Parts::new()
                .text("Only you can access the repository file '")
                .path(file)
                .text("', but its entry has no mode, so ")
                .append(becomes)
                .into(),
        )
    }

    /// The repository file the entry copies, as the entry spells it, or may copy when
    /// selfie refuses the entry. `None` for an entry whose content comes from commands:
    /// its template holds no value.
    pub(crate) fn copied_file(&self) -> Option<SpelledPath<'_>> {
        let copies = match self.content_source() {
            Ok(ContentSource::RepoFile(_)) => true,
            Ok(ContentSource::Template { .. } | ContentSource::Provider(_)) => false,
            // Refused, so nothing says that the file is only a template.
            Err(_) => true,
        };
        self.source().filter(|_| copies)
    }

    // Whether commands produce the content. It reads the fields, so it answers for
    // an entry of an invalid shape too.
    fn runs_commands(&self) -> bool {
        self.command.is_some() || !self.vars.is_empty()
    }

    /// The entry's mode, when it gives a file that may hold a credential to more
    /// than its owner.
    pub(crate) fn shared_secret_mode(&self) -> Option<FileMode> {
        self.mode()
            .filter(|mode| self.runs_commands() && !mode.is_private())
    }

    /// Where this entry's content comes from, or why it has nowhere.
    ///
    /// The **only** accessor the deploy path uses, which is what makes one
    /// fallible constructor enough to put every consumer in front of the invalid
    /// case. See [`InvalidEntry`] for what that does and does not guarantee.
    ///
    /// `source()`, `command()` and `vars()` are not a way around it.
    /// `Package::validate_dotfile_entry` is their only production caller and it
    /// reads them deliberately: reporting "sets both" and "sets neither" needs to
    /// observe the fields separately, which is why they stay `Option`s rather
    /// than collapsing into an enum. Nothing that *deploys* an entry reads them.
    ///
    /// Every check here is offline: it reads the entry and nothing else. Asking
    /// where content comes from must never run a command or touch a file, or
    /// merely listing dotfiles could raise an authentication prompt.
    pub fn content_source(&self) -> Result<ContentSource<'_>, InvalidEntry<'_>> {
        // An unrecognized key means a field was meant and did not land: `var:`
        // for `vars:` leaves a template indistinguishable from a plain repository
        // file, so deploying it would write the *unrendered* template over the
        // target. Refuse the entry rather than deploy the wrong content.
        if !self.unknown_keys.is_empty() {
            return Err(InvalidEntry::UnknownKeys(&self.unknown_keys));
        }

        // A name the renderer cannot substitute makes the entry undeployable
        // whatever else is right about it: `template::render` copies the
        // placeholder verbatim, so the file lands with `{{ not-a-name }}` where
        // the credential belongs. Refusing here rather than in the deploy path
        // means the binding's command — which is a real credential fetch, and can
        // raise a biometric prompt — never runs for a value that provably cannot
        // be used. See selfie-3c5a.
        if let Some(name) = self
            .vars
            .keys()
            .find(|name| !crate::dotfile_service::template::is_valid_name(name))
        {
            return Err(InvalidEntry::VarName(name));
        }

        // Refused before any command runs, like the name above: a mode that is not
        // one leaves no safe guess, and a shared one would publish the credential.
        if let Some(invalid) = self.invalid_mode() {
            return Err(InvalidEntry::Mode(invalid));
        }
        if let Some(mode) = self.shared_secret_mode() {
            return Err(InvalidEntry::SharedSecret(mode));
        }

        match (self.source(), self.command()) {
            (Some(source), None) if !self.vars.is_empty() => Ok(ContentSource::Template {
                source,
                vars: &self.vars,
            }),
            (Some(source), None) => Ok(ContentSource::RepoFile(source)),
            // `vars` with `command` is rejected rather than ignored: silently
            // discarding bindings the user wrote would deploy a file they did not
            // ask for.
            (None, Some(command)) if self.vars.is_empty() => Ok(ContentSource::Provider(command)),
            _ => Err(InvalidEntry::Shape),
        }
    }

    /// How many commands `selfie dotfiles deploy` runs to produce this entry's content.
    ///
    /// Zero for a repository file. One for a provider. One per binding for a
    /// template. Used to report deploy-time execution and to say what a dry run is
    /// declining to do.
    pub fn command_count(&self) -> usize {
        match self.content_source() {
            Ok(ContentSource::Provider(_)) => 1,
            Ok(ContentSource::Template { vars, .. }) => vars.len(),
            Ok(ContentSource::RepoFile(_)) => 0,
            // An entry that cannot deploy runs nothing, so the advisory notice
            // counting deploy-time commands correctly omits it.
            Err(_) => 0,
        }
    }
}

/// A package's environments, by name, in the order the spec file gives them.
///
/// Writing a package back keeps that order, except that environments a mapping
/// brings in through a merge key (`<<:`) come after the ones it spells out.
pub type Environments = indexmap::IndexMap<String, EnvironmentConfig>;

/// The sort key that orders environment names for a listing: `current` first,
/// then the rest by name.
pub(crate) fn listing_key<'a>(name: &'a str, current: &str) -> (bool, &'a str) {
    (name != current, name)
}

/// Default value for environments field when missing from YAML.
fn default_environments() -> Spanned<Environments> {
    unspanned(Environments::new())
}

/// Deserialize `Spanned<Environments>` with a fallback to an empty map when the key is missing.
fn deserialize_environments<'de, D>(deserializer: D) -> Result<Spanned<Environments>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Spanned<Environments>>::deserialize(deserializer)
        .map(|opt| opt.unwrap_or_else(|| unspanned(Environments::new())))
}

/// Create a `Spanned<T>` with `Location::UNKNOWN` for programmatically created values.
pub(crate) fn unspanned<T>(value: T) -> Spanned<T> {
    Spanned {
        value,
        referenced: Location::UNKNOWN,
        defined: Location::UNKNOWN,
    }
}

/// Core package entity representing a package definition
///
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Package {
    /// Package name
    pub(crate) name: Spanned<String>,

    /// Optional homepage URL
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) homepage: Option<Spanned<String>>,

    /// Optional package description
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<Spanned<String>>,

    /// The programs the package installs, for finding where it was installed
    /// from. Without it, that is the package's own name; an empty list says that
    /// it installs none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) executables: Option<Vec<Spanned<String>>>,

    /// Dotfile mappings (source → target); applies regardless of environment
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) dotfiles: Vec<DotfileEntry>,

    /// Optional note displayed to the user after a fresh install
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) post_install_note: Option<Spanned<String>>,

    /// Map of environment configurations
    #[serde(
        deserialize_with = "deserialize_environments",
        default = "default_environments"
    )]
    pub(crate) environments: Spanned<Environments>,

    /// Path to the package file (not serialized/deserialized)
    #[serde(skip)]
    pub(crate) path: PathBuf,

    /// Raw YAML content for validation (e.g., unknown field detection).
    /// Set after deserialization, not serialized. Same pattern as `path`.
    ///
    /// Private rather than `pub(crate)` so a new site cannot assign it and skip
    /// [`set_source`](Self::set_source), which is what derives
    /// [`top_level_keys`](Self::top_level_keys) from it. Be precise about what
    /// that buys:
    /// Rust private fields are visible to this module **and its descendants**,
    /// so `package::repository::yaml` could still bypass it. It is a compile
    /// error for anything outside `package` — which is where the second
    /// assignment lived — not a guarantee.
    #[serde(skip)]
    raw_yaml: Option<String>,

    /// What this file's top level holds that a package does not accept.
    ///
    /// Derived from `raw_yaml` at load time rather than during deserialization,
    /// which would mean hand-writing `Deserialize` for this whole struct — its
    /// `Spanned` fields and custom environment deserializer included — for
    /// something only the refusal rules read.
    ///
    /// [`NoSource`](TopLevelKeys::NoSource) for a programmatically built
    /// package. Same limit `validate_unknown_fields` already has.
    #[serde(skip)]
    top_level_keys: TopLevelKeys,

    /// Which directory this spec was loaded from.
    ///
    /// A loader sets it through [`set_source`](Self::set_source) alongside the
    /// path, so recording where a file came from also says which kind of spec it
    /// is. Deserialization skips it, leaving
    /// [`Memory`](SpecOrigin::Memory) — the variant no rule keyed on origin
    /// applies to, so a package that names no origin of its own is never refused
    /// for where it did not come from.
    #[serde(skip)]
    origin: SpecOrigin,
}

/// Which directory a spec was loaded from.
///
/// Package specs and standalone dotfile specs are both [`Package`]s and are
/// deployed alike, but they are not required to be alike: a standalone dotfile
/// spec declares no environments, because it is deployed on every machine
/// whatever the environment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SpecOrigin {
    /// Built in memory, with no file behind it.
    #[default]
    Memory,
    /// A package spec, from the configured package directory.
    PackageDirectory,
    /// A standalone dotfile spec, from the configured dotfiles directory.
    DotfilesDirectory,
}

/// Compare only values, ignoring YAML source locations.
impl PartialEq for Package {
    fn eq(&self, other: &Self) -> bool {
        self.name.value == other.name.value
            && self.homepage.as_ref().map(|s| &s.value) == other.homepage.as_ref().map(|s| &s.value)
            && self.description.as_ref().map(|s| &s.value)
                == other.description.as_ref().map(|s| &s.value)
            && self.dotfiles == other.dotfiles
            && self.executables().eq(other.executables())
            && self.executables.is_some() == other.executables.is_some()
            && self.post_install_note.as_ref().map(|s| &s.value)
                == other.post_install_note.as_ref().map(|s| &s.value)
            && self.environments.value == other.environments.value
            && self.path == other.path
    }
}

/// Configuration for a specific environment
///
/// An unrecognized key is recorded rather than rejected, so one typo does not fail
/// the whole package file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EnvironmentConfig {
    /// Command to install the package
    pub(crate) install: String,

    /// Optional command to check if the package is already installed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) check: Option<String>,

    /// Optional command that prints where the package was installed from
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) installed_by: Option<String>,

    /// Dependencies that must be installed before this package
    #[serde(default)]
    pub(crate) dependencies: Vec<String>,

    /// Soft dependencies that are installed after this package but don't cascade failure
    ///
    /// Unlike `dependencies`, a failed recommend does not cause the parent package to fail.
    /// Recommends are installed sequentially after the parent succeeds, with individual
    /// success/failure reported via events.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) recommends: Vec<String>,

    /// Dotfiles deployed only in this environment. An entry whose `target`
    /// matches a shared (top-level) dotfile overrides it; one with a new
    /// `target` is added.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) dotfiles: Vec<DotfileEntry>,

    /// Keys this environment carried that it does not model.
    ///
    /// Read off the mapping at parse time rather than by re-reading the file, so
    /// it is available to `selfie dotfiles deploy` and to the writer, neither of which has
    /// the raw YAML in hand.
    #[serde(skip)]
    pub(crate) unknown_keys: Vec<UnknownKey>,
}

/// Whether `name` is a file's name alone, with no folder before it.
pub(crate) fn is_file_name(name: &str) -> bool {
    !name.contains('/') && !matches!(name, "" | "." | "..")
}

/// Whether `name` can name a program in a folder: a file name with no space at
/// either end.
pub(crate) fn is_program_name(name: &str) -> bool {
    is_file_name(name) && name.trim() == name
}

/// Whether `command` counts as no command: nothing in it shows once whitespace
/// and comments are set aside, such as `""`, `"  "`, `"# TODO"` or a lone
/// zero-width space.
///
/// install, check and installed-by treat a blank command as no command at all.
#[must_use]
pub fn is_blank_command(command: &str) -> bool {
    // Every shell selfie runs commands through treats `#` as a comment, so a
    // comment-only command is blank in any of them. One `shlex` cannot split (an
    // open quote) has words a non-POSIX shell may still run, so it is not blank,
    // and validation warns about it separately. A word of invisible characters
    // counts as no word: a shell would try to run it as a program, but the spec
    // looks empty to its reader. A quoted empty word shows its quotes in the spec,
    // so it is not blank.
    let mut words = shlex::Shlex::new(command);
    words.all(|word| !word.is_empty() && selfie_escape::shows_nothing(&word)) && !words.had_error
}

/// Returns `command`, or `None` when it is blank.
fn runnable(command: &str) -> Option<&str> {
    (!is_blank_command(command)).then_some(command)
}

impl<'de> Deserialize<'de> for EnvironmentConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{Error, IgnoredAny, MapAccess, Visitor};

        struct EnvVisitor;

        impl<'de> Visitor<'de> for EnvVisitor {
            type Value = EnvironmentConfig;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an environment configuration")
            }

            fn visit_map<M>(self, mut map: M) -> Result<EnvironmentConfig, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut install = None;
                let mut check = None;
                let mut installed_by = None;
                let mut dependencies = None;
                let mut recommends = None;
                let mut dotfiles = None;
                let mut unknown_keys = Vec::new();

                while let Some(key) = map.next_key::<String>()? {
                    // Refuses a second occurrence, for the reason `DotfileEntry`
                    // gives: `MapAccess` does not promise unique keys, and taking
                    // the last value silently is the one outcome to avoid.
                    macro_rules! once {
                        ($slot:ident, $name:literal) => {{
                            if $slot.is_some() {
                                return Err(M::Error::duplicate_field($name));
                            }
                            $slot = Some(map.next_value()?);
                        }};
                    }

                    match key.parse::<EnvironmentField>() {
                        Ok(EnvironmentField::Install) => once!(install, "install"),
                        Ok(EnvironmentField::Check) => once!(check, "check"),
                        Ok(EnvironmentField::InstalledBy) => once!(installed_by, "installed_by"),
                        Ok(EnvironmentField::Dependencies) => once!(dependencies, "dependencies"),
                        Ok(EnvironmentField::Recommends) => once!(recommends, "recommends"),
                        Ok(EnvironmentField::Dotfiles) => once!(dotfiles, "dotfiles"),
                        Err(_) => {
                            map.next_value::<IgnoredAny>()?;
                            if let Some(unknown) = unknown_key::<EnvironmentField>(&key) {
                                unknown_keys.push(unknown);
                            }
                        }
                    }
                }

                Ok(EnvironmentConfig {
                    install: install.ok_or_else(|| M::Error::missing_field("install"))?,
                    check: check.flatten(),
                    installed_by: installed_by.flatten(),
                    dependencies: dependencies.unwrap_or_default(),
                    recommends: recommends.unwrap_or_default(),
                    dotfiles: dotfiles.unwrap_or_default(),
                    unknown_keys,
                })
            }
        }

        deserializer.deserialize_map(EnvVisitor)
    }
}

impl EnvironmentConfig {
    /// Create a new environment configuration
    #[must_use]
    pub fn new(
        install: String,
        check: Option<String>,
        installed_by: Option<String>,
        dependencies: Vec<String>,
        recommends: Vec<String>,
    ) -> Self {
        Self {
            install,
            check,
            installed_by,
            dependencies,
            recommends,
            dotfiles: Vec::new(),
            unknown_keys: Vec::new(),
        }
    }

    /// Keys this environment carried that it does not model.
    ///
    /// Empty for a programmatically built environment, which has no text a user
    /// could misspell.
    #[must_use]
    pub(crate) fn unknown_keys(&self) -> &[UnknownKey] {
        &self.unknown_keys
    }

    /// The install command for this environment, or `None` when it is blank.
    ///
    /// A blank command is one in which nothing shows once whitespace and comments
    /// are set aside, such as `""` or `# TODO`, as [`is_blank_command`] decides.
    #[must_use]
    pub fn install(&self) -> Option<&str> {
        runnable(&self.install)
    }

    /// The check command for this environment, or `None` when there is none or
    /// it is blank, as [`install`](Self::install) defines blank.
    #[must_use]
    pub fn check(&self) -> Option<&str> {
        self.check.as_deref().and_then(runnable)
    }

    /// The installed-by command for this environment, or `None` when there is none or
    /// it is blank, as [`install`](Self::install) defines blank.
    #[must_use]
    pub fn installed_by(&self) -> Option<&str> {
        self.installed_by.as_deref().and_then(runnable)
    }

    /// Get the list of dependencies for this environment
    #[must_use]
    pub fn dependencies(&self) -> &[String] {
        &self.dependencies
    }

    /// Get the list of recommended (soft) dependencies for this environment
    #[must_use]
    pub fn recommends(&self) -> &[String] {
        &self.recommends
    }

    /// Get the environment-specific dotfile mappings
    #[must_use]
    pub fn dotfiles(&self) -> &[DotfileEntry] {
        &self.dotfiles
    }
}

impl Package {
    /// Create a new package with the specified attributes. See `PackageBuilder`.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: String,
        homepage: Option<String>,
        description: Option<String>,
        dotfiles: Vec<DotfileEntry>,
        post_install_note: Option<String>,
        environments: Environments,
        path: PathBuf,
    ) -> Self {
        Self {
            name: unspanned(name),
            homepage: homepage.map(unspanned),
            description: description.map(unspanned),
            executables: None,
            dotfiles,
            post_install_note: post_install_note.map(unspanned),
            environments: unspanned(environments),
            path,
            raw_yaml: None,
            top_level_keys: TopLevelKeys::NoSource,
            origin: SpecOrigin::Memory,
        }
    }

    /// Create a minimal package template: basic metadata and one placeholder
    /// environment.
    #[must_use]
    pub fn new_template(name: &str) -> Self {
        let mut environments = Environments::new();
        environments.insert(
            "default".to_string(),
            EnvironmentConfig {
                install: format!("# TODO: Add install command for {name}"),
                check: Some(format!("# TODO: Add check command for {name}")),
                installed_by: None,
                dependencies: Vec::new(),
                recommends: Vec::new(),
                dotfiles: Vec::new(),
                unknown_keys: Vec::new(),
            },
        );

        Self {
            name: unspanned(name.to_string()),
            homepage: None,
            description: None,
            executables: None,
            dotfiles: Vec::new(),
            post_install_note: None,
            environments: unspanned(environments),
            path: PathBuf::new(), // Will be set by GetPackage::new
            raw_yaml: None,
            top_level_keys: TopLevelKeys::NoSource,
            origin: SpecOrigin::Memory,
        }
    }

    /// Record where this package was loaded from, and what its raw YAML says.
    ///
    /// The one way to populate `raw_yaml`, so the derived
    /// [`top_level_keys`](Self::top_level_keys) cannot fall out of step with it.
    /// Both loaders — the YAML repository and sync's own parse — go through here.
    ///
    /// Deriving the keys here rather than on demand keeps the YAML parse at load
    /// time: `handle_deploy` consults them once per package inside its loop, and
    /// re-parsing the file there would repeat work the loader already did.
    pub(crate) fn set_source(&mut self, path: PathBuf, raw_yaml: String, origin: SpecOrigin) {
        self.top_level_keys = top_level_keys(&raw_yaml);
        self.path = path;
        self.raw_yaml = Some(raw_yaml);
        self.origin = origin;
    }

    // The builder calls this, for a package that was never loaded. A loader sets
    // the origin through `set_source`, which also carries the path and the raw
    // YAML the origin-keyed rules are read from -- so this cannot stand in for
    // it.
    pub(crate) fn set_origin(&mut self, origin: SpecOrigin) {
        self.origin = origin;
    }

    /// Which directory this spec was loaded from.
    #[must_use]
    pub fn origin(&self) -> SpecOrigin {
        self.origin
    }

    /// The YAML this package was parsed from, or `None` when it was built
    /// programmatically.
    ///
    /// `None` is the only case unknown-key detection may skip. A `String` that
    /// was empty stood for both, so the check could no-op on a real file and say
    /// nothing.
    // `Some("")` is not reachable today — `set_source` runs only after a parse
    // that requires `name` — and would report no keys anyway, since empty input
    // deserializes to an empty map. It is a distinct state rather than a second
    // spelling of `None`, which is the point of the `Option`.
    pub(crate) fn raw_yaml(&self) -> Option<&str> {
        self.raw_yaml.as_deref()
    }

    /// What this file's top level holds that a package does not accept.
    ///
    /// A non-empty [`Checked`](TopLevelKeys::Checked) means selfie refuses the
    /// whole package: the keys it does carry may not be the ones its author
    /// meant, and the unrecognized ones are dropped rather than applied.
    /// [`Unchecked`](TopLevelKeys::Unchecked) means nothing is known either
    /// way, and selfie refuses the package for that alone. A key that
    /// could not be ruled out is what decides whether the entries it did read
    /// are the ones to deploy, so having entries is not a reason to proceed.
    #[must_use]
    pub(crate) fn top_level_keys(&self) -> &TopLevelKeys {
        &self.top_level_keys
    }

    /// Get the package name
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name.value
    }

    /// Get the optional homepage URL
    #[must_use]
    pub fn homepage(&self) -> Option<&str> {
        self.homepage.as_ref().map(|s| s.value.as_str())
    }

    /// Get the optional package description
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.description.as_ref().map(|s| s.value.as_str())
    }

    /// Get the list of dotfile mappings for this package
    #[must_use]
    pub fn dotfiles(&self) -> &[DotfileEntry] {
        &self.dotfiles
    }

    /// Compute the effective dotfiles for `environment`: the shared (top-level)
    /// entries, with any whose target an environment-specific entry names
    /// replaced by it, plus environment-specific entries with new targets.
    ///
    /// Two targets are one when they are equal once `~` is expanded against
    /// `home` and `.` and `..` are resolved as text, however each is spelled.
    #[must_use]
    pub fn dotfiles_for_environment<H: HomeDir + ?Sized>(
        &self,
        home: &H,
        environment: &str,
    ) -> Vec<DotfileEntry> {
        self.effective_dotfiles(home, Some(environment))
            .into_iter()
            .map(|scoped| scoped.entry.clone())
            .collect()
    }

    /// The entries of `environment` that deploy on every home: what
    /// [`Self::effective_dotfiles`] deploys without a home, less each shared
    /// entry an environment entry may override on some home.
    pub(crate) fn dotfiles_on_every_home(&self, environment: &str) -> Vec<ScopedEntry<'_>> {
        let env_keys: Vec<TargetPath> = self
            .environments
            .value
            .get(environment)
            .map(|env| {
                env.dotfiles()
                    .iter()
                    .map(|entry| {
                        expand_target_path(&crate::fs::target::NoHome, entry.target().as_written())
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.effective_dotfiles(&crate::fs::target::NoHome, Some(environment))
            .into_iter()
            .filter(|scoped| {
                scoped.environment.is_some() || {
                    let key = expand_target_path(
                        &crate::fs::target::NoHome,
                        scoped.entry.target().as_written(),
                    );
                    env_keys
                        .iter()
                        .all(|env_key| overrides(env_key, &key) == Override::Never)
                }
            })
            .collect()
    }

    /// Whether the package deploys any dotfile in `environment`: an entry of its
    /// shared list, or of that environment's own.
    pub(crate) fn has_dotfiles_in(&self, environment: &str) -> bool {
        !self.dotfiles().is_empty()
            || self
                .environments()
                .get(environment)
                .is_some_and(|env| !env.dotfiles().is_empty())
    }

    /// Whether the package has a dotfile entry in any environment it declares: one
    /// of its shared list, or of any environment's own.
    pub(crate) fn has_dotfiles_in_any_environment(&self) -> bool {
        !self.dotfiles().is_empty()
            || self
                .environments()
                .values()
                .any(|env| !env.dotfiles().is_empty())
    }

    /// The entries [`Self::dotfiles_for_environment`] deploys, each with the
    /// field path naming it. `None` is the shared list alone, which is what an
    /// environment declaring no dotfiles deploys.
    pub(crate) fn effective_dotfiles<H: HomeDir + ?Sized>(
        &self,
        home: &H,
        environment: Option<&str>,
    ) -> Vec<ScopedEntry<'_>> {
        // An environment the package does not declare contributes no entries,
        // so its name is never read.
        let (env_name, env_dotfiles): (&str, &[DotfileEntry]) = environment
            .and_then(|name| self.environments.value.get_key_value(name))
            .map_or(("", &[]), |(name, env)| (name.as_str(), env.dotfiles()));
        let env_entry = |i: usize| ScopedEntry::environment(env_name, i, &env_dotfiles[i]);

        // Shared entries, each replaced by the first environment-specific entry
        // with the same expanded target (override) when one exists. Expanded, as
        // `target_collisions` compares, so no pair is one target to a collision and
        // two to an override.
        //
        // An override matching two shared entries replaces both and is listed
        // once: listed twice, it would be deployed twice and would run a provider
        // command twice.
        let key = |entry: &DotfileEntry| expand_target_path(home, entry.target().as_written());
        let env_keys: Vec<TargetPath> = env_dotfiles.iter().map(key).collect();
        let shared_keys: Vec<TargetPath> = self.dotfiles.iter().map(key).collect();
        let mut effective: Vec<ScopedEntry<'_>> = Vec::new();
        for (i, shared) in self.dotfiles.iter().enumerate() {
            let scoped = env_keys
                .iter()
                .position(|env| *env == shared_keys[i])
                .map_or_else(|| ScopedEntry::shared(i, shared), env_entry);
            if !effective.iter().any(|seen| seen.is(&scoped)) {
                effective.push(scoped);
            }
        }

        // Environment-specific entries introducing a new target (presence).
        for (i, env) in env_keys.iter().enumerate() {
            if !shared_keys.contains(env) {
                effective.push(env_entry(i));
            }
        }

        effective
    }

    /// The entries that concern `environment`: each of its own, and each shared one it
    /// does not override.
    // Not `effective_dotfiles`, which keeps the first of two entries of the environment that
    // override one shared entry. Deploy refuses both, and the file of the second is no less
    // private for that.
    pub(crate) fn entries_concerning<H: HomeDir + ?Sized>(
        &self,
        home: &H,
        environment: &str,
    ) -> Vec<ScopedEntry<'_>> {
        let effective = self.effective_dotfiles(home, Some(environment));
        self.scoped_entries()
            .filter(|scoped| {
                scoped.environment == Some(environment)
                    || effective.iter().any(|entry| entry.is(scoped))
            })
            .collect()
    }

    /// Every target that two or more of the entries for `environment` resolve
    /// to, compared after `~` is expanded against `home`. `None` is the shared
    /// list alone.
    pub(crate) fn target_collisions<H: HomeDir + ?Sized>(
        &self,
        home: &H,
        environment: Option<&str>,
    ) -> Vec<TargetCollision<'_>> {
        target_collisions(home, &self.collision_candidates(home, environment))
    }

    /// The lists [`target_collisions`] is asked about for `environment`: what it
    /// deploys and, for a declared environment, its own `dotfiles` as written.
    /// `None` is the shared list alone.
    pub(crate) fn collision_candidates<H: HomeDir + ?Sized>(
        &self,
        home: &H,
        environment: Option<&str>,
    ) -> Vec<Vec<ScopedEntry<'_>>> {
        // The environment's own list as well, because two of its entries
        // overriding one shared target leave only the first in the effective
        // set: it would deploy, and the second would vanish unreported.
        //
        // No group these lists produce mixes a shared and an environment entry:
        // an environment entry with a shared entry's target replaces it in the
        // effective set, and the second list holds environment entries only. So
        // one remedy, `KEEP_ONE_ENTRY`, fits every collision.
        let mut candidates = vec![self.effective_dotfiles(home, environment)];
        if let Some((name, env)) =
            environment.and_then(|name| self.environments.value.get_key_value(name))
        {
            candidates.push(
                env.dotfiles()
                    .iter()
                    .enumerate()
                    .map(|(i, entry)| ScopedEntry::environment(name, i, entry))
                    .collect(),
            );
        }
        candidates
    }

    /// Every dotfile entry this package defines, paired with its scope: `None`
    /// for a shared (top-level) entry, `Some(environment_name)` for an
    /// environment-specific one. Unlike [`Self::dotfiles_for_environment`], this
    /// lists all entries across every environment (overrides appear alongside the
    /// shared entry they override) — useful for inventory, listing, and cleanup.
    #[must_use]
    pub fn dotfiles_with_scope(&self) -> Vec<(Option<&str>, &DotfileEntry)> {
        let mut out: Vec<(Option<&str>, &DotfileEntry)> =
            self.dotfiles.iter().map(|d| (None, d)).collect();

        for (name, env) in self.environments_sorted() {
            for d in env.dotfiles() {
                out.push((Some(name), d));
            }
        }

        out
    }

    /// Every dotfile entry with its place in the file: the shared list first, then
    /// each environment's in name order.
    pub(crate) fn scoped_entries(&self) -> impl Iterator<Item = ScopedEntry<'_>> {
        let shared = self
            .dotfiles
            .iter()
            .enumerate()
            .map(|(i, entry)| ScopedEntry::shared(i, entry));
        let environments = self
            .environments_sorted()
            .into_iter()
            .flat_map(|(name, env)| {
                env.dotfiles()
                    .iter()
                    .enumerate()
                    .map(move |(i, entry)| ScopedEntry::environment(name, i, entry))
            });
        shared.chain(environments)
    }

    /// Every environment, in name order.
    ///
    /// Anything a caller renders in sequence, such as a diagnostic list or an
    /// inventory, reports in name order whatever order the file gives.
    pub(crate) fn environments_sorted(&self) -> Vec<(&str, &EnvironmentConfig)> {
        let mut envs: Vec<(&str, &EnvironmentConfig)> = self
            .environments
            .value
            .iter()
            .map(|(name, env)| (name.as_str(), env))
            .collect();
        envs.sort_by_key(|(name, _)| *name);
        envs
    }

    /// Every environment this package defines with its name, `current` first and
    /// the rest in name order: the order in which a command lists a spec's
    /// environments to a user.
    pub(crate) fn environments_listed(&self, current: &str) -> Vec<(&str, &EnvironmentConfig)> {
        let mut environments = self.environments_sorted();
        environments.sort_by_key(|(name, _)| listing_key(name, current));
        environments
    }

    /// The names of [`Self::environments_listed`].
    pub(crate) fn environment_names_listed(&self, current: &str) -> Vec<String> {
        self.environments_listed(current)
            .into_iter()
            .map(|(name, _)| name.to_string())
            .collect()
    }

    /// The entries of [`Self::dotfiles_with_scope`] in the order a listing shows
    /// them: the shared list first, then `current`'s entries, then each other
    /// environment's in name order.
    #[must_use]
    pub fn dotfiles_for_listing(&self, current: &str) -> Vec<(Option<&str>, &DotfileEntry)> {
        let mut entries = self.dotfiles_with_scope();
        // A stable sort, so one environment's entries keep the order the file
        // gives them.
        entries.sort_by_key(|(scope, _)| scope.map(|name| listing_key(name, current)));
        entries
    }

    /// Add a shared dotfile mapping to this package.
    ///
    /// Adds it whatever the package already holds; a caller that must not
    /// duplicate a target checks first.
    pub fn add_dotfile(&mut self, entry: DotfileEntry) {
        self.dotfiles.push(entry);
    }

    /// The programs the spec lists, in its order. Empty when it has no list, as
    /// when the list is empty.
    pub fn executables(&self) -> impl Iterator<Item = &str> {
        self.executables
            .iter()
            .flatten()
            .map(|name| name.value.as_str())
    }

    /// The programs to look for to tell where the package was installed from:
    /// those the spec lists, or the package's own name when it has no list. A spec
    /// can list a name that [`is_program_name`] refuses.
    pub(crate) fn programs(&self) -> Vec<String> {
        if self.executables.is_none() {
            return vec![self.name().to_string()];
        }
        self.executables().map(str::to_string).collect()
    }

    /// Get the optional post-install note for this package
    #[must_use]
    pub fn post_install_note(&self) -> Option<&str> {
        self.post_install_note.as_ref().map(|s| s.value.as_str())
    }

    /// Get the environment configurations
    #[must_use]
    pub fn environments(&self) -> &Environments {
        &self.environments.value
    }

    /// Get the package file path
    #[must_use]
    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    /// The name this package's file claims, the one package lookup resolves.
    ///
    /// `None` when the file name is not a spec's, as for a package built in
    /// memory with no file behind it.
    #[must_use]
    pub fn spec_name(&self) -> Option<String> {
        spec_name_of(&self.path)
    }

    /// [`Self::spec_name`] as the file spells it, before case is folded: the name a
    /// listing or a refusal shows. `None` when the file name is not a spec's.
    #[must_use]
    pub fn spec_name_as_spelled(&self) -> Option<String> {
        spec_name_as_spelled(&self.path)
    }

    /// The name to show for this package: [`Self::spec_name_as_spelled`], or the
    /// declared name for a package with no spec file.
    #[must_use]
    pub fn label(&self) -> String {
        self.spec_name_as_spelled()
            .unwrap_or_else(|| self.name().to_string())
    }
}

#[cfg(test)]
mod package_tests {

    // The spans have to come from the document, not be defaulted. Without this a
    // diagnostic would report `line 0` and read as "unknown" everywhere.
    #[test]
    fn a_parsed_dotfile_entry_carries_the_lines_its_fields_were_written_on() {
        let entry: DotfileEntry =
            crate::yaml::parse("source: creds.tpl\ncommand: \"true\"\ntarget: ~/.creds\n").unwrap();

        assert_eq!(entry.source_location().unwrap().line(), 1);
        assert_eq!(entry.command_location().unwrap().line(), 2);
        assert_eq!(entry.target_location().line(), 3);
    }

    // `Spanned` must serialize as the bare value. If it ever emitted its struct
    // shape instead, every `save_package` would write `source: {value: …,
    // defined: …}` into the user's file -- silent corruption that no span test
    // would notice. serde-saphyr moved 0.0.29 -> 1.1.0 during this work, so this
    // is a live dependency contract, not a hypothetical.
    #[test]
    fn spanned_fields_serialize_as_bare_scalars() {
        let entry: DotfileEntry =
            crate::yaml::parse("source: creds.tpl\ntarget: ~/.creds\n").unwrap();

        let yaml = crate::yaml::serialize(&entry).unwrap();

        assert!(yaml.contains("source: creds.tpl"), "got: {yaml}");
        assert!(yaml.contains("target: ~/.creds"), "got: {yaml}");
        for leaked in ["value:", "defined:", "referenced:", "span:", "source_id:"] {
            assert!(
                !yaml.contains(leaked),
                "`Spanned`'s internals reached the file: {leaked} in {yaml}"
            );
        }

        // And it parses back to the same entry, which is what a rewrite depends on.
        let round_tripped: DotfileEntry = crate::yaml::parse(&yaml).unwrap();
        assert_eq!(round_tripped, entry);
    }

    // A command with no words that show counts as none, so the accessors call it
    // absent. One with words keeps them, a trailing comment, an open quote and an
    // invisible character beside a visible one included.
    #[test]
    fn a_blank_command_is_no_command() {
        for (command, runs) in [
            ("", false),
            ("   ", false),
            ("\t\n", false),
            ("# TODO: x", false),
            ("\u{115f}\u{200b}", false),
            (" \u{a0} \u{3164}", false),
            ("\u{200b} # TODO", false),
            ("true", true),
            ("\u{200b}true", true),
            ("\u{200b} true", true),
            ("true \u{200b}", true),
            ("''", true),
            ("\u{200b} 'open", true),
            ("true # note", true),
            ("echo 'open", true),
            ("'open", true),
        ] {
            let env = EnvironmentConfig::new(
                command.to_string(),
                Some(command.to_string()),
                Some(command.to_string()),
                Vec::new(),
                Vec::new(),
            );
            let expected = runs.then_some(command);
            assert_eq!(env.install(), expected, "install {command:?}");
            assert_eq!(env.check(), expected, "check {command:?}");
            assert_eq!(env.installed_by(), expected, "installed_by {command:?}");
        }
    }

    // An entry built in memory has no file to point at, and must say so rather
    // than claiming line 0 is a real position.
    #[test]
    fn a_built_dotfile_entry_has_no_locations() {
        let entry = DotfileEntry::new("src", "~/.t");
        assert_eq!(*entry.target_location(), serde_saphyr::Location::UNKNOWN);
    }

    // The key is recorded rather than rejected, so one typo does not fail the
    // whole file, and it is available without the raw YAML -- which is what lets
    // deploy and the writer see it.
    #[test]
    fn an_environment_records_a_key_it_does_not_model() {
        let env: EnvironmentConfig =
            crate::yaml::parse("install: \"echo i\"\nsurces: \"echo a\"\n").unwrap();

        assert_eq!(key_names(env.unknown_keys()), ["surces"]);
        assert_eq!(env.install(), Some("echo i"));
    }

    // An anchor is legal here, as at the top level. Only a name colliding with a
    // real field is recorded, because it cannot be told apart from a misspelling.
    #[test]
    fn an_environment_anchor_is_recorded_only_when_it_shadows_a_field() {
        let plain: EnvironmentConfig =
            crate::yaml::parse("install: \"echo i\"\n_shared: \"x\"\n").unwrap();
        assert!(
            plain.unknown_keys().is_empty(),
            "got: {:?}",
            plain.unknown_keys()
        );

        let shadowing: EnvironmentConfig =
            crate::yaml::parse("install: \"echo i\"\n_check: \"x\"\n").unwrap();
        assert_eq!(key_names(shadowing.unknown_keys()), ["_check"]);
    }

    // A programmatically built environment has no text to misspell.
    #[test]
    fn a_built_environment_records_no_unknown_keys() {
        let env = EnvironmentConfig::new("echo i".to_string(), None, None, vec![], vec![]);
        assert!(env.unknown_keys().is_empty());
    }

    // Case matters: `EnumString` is exact unless `ascii_case_insensitive` is set,
    // and the deserializer's match now goes through it.
    #[test]
    fn field_names_are_matched_case_sensitively() {
        use super::{DotfileField, PackageField};
        assert!("source".parse::<DotfileField>().is_ok());
        assert!("Source".parse::<DotfileField>().is_err());
        assert!("SOURCE".parse::<DotfileField>().is_err());
        assert!("post_install_note".parse::<PackageField>().is_ok());
        assert!("postInstallNote".parse::<PackageField>().is_err());
    }

    use std::path::PathBuf;

    use builder::PackageBuilder;

    use crate::package::port::PackageError;

    use super::*;

    // Each level names its own fields in its anchor advice, so a top-level key is
    // not told it names a field of an environment.
    #[test]
    fn a_shadowing_key_s_advice_names_its_own_level() {
        fn advice<F: KnownFields>(key: &str) -> String {
            describe_unknown_keys::<F>(&[unknown_key::<F>(key).unwrap()]).to_string()
        }
        assert!(advice::<PackageField>("_dotfiles").contains("a top-level field"));
        assert!(advice::<EnvironmentField>("_check").contains("a field of this environment"));
        assert!(advice::<DotfileField>("_vars").contains("a field of this entry"));
    }

    // The names of `keys`, for comparing what a parse recorded.
    fn key_names(keys: &[UnknownKey]) -> Vec<&str> {
        keys.iter().map(UnknownKey::key).collect()
    }

    fn entry_from_yaml(yaml: &str) -> DotfileEntry {
        crate::yaml::parse(yaml).expect("dotfile entry should parse")
    }

    #[test]
    fn plain_source_entry_is_a_repo_file() {
        let entry = DotfileEntry::new("fnm/init.fish", "~/.config/fish/conf.d/fnm.fish");
        assert_eq!(
            entry.content_source(),
            Ok(ContentSource::RepoFile(SpelledPath::new("fnm/init.fish")))
        );
    }

    #[test]
    fn source_with_vars_is_a_template() {
        let entry = entry_from_yaml(
            r#"
source: rubygems/credentials.tpl
target: ~/.gem/credentials
vars:
  api_key: op read op://Private/rubygems/token
"#,
        );

        match entry.content_source() {
            Ok(ContentSource::Template { source, vars }) => {
                assert_eq!(source, SpelledPath::new("rubygems/credentials.tpl"));
                assert_eq!(vars["api_key"], "op read op://Private/rubygems/token");
            }
            other => panic!("expected Template, got {other:?}"),
        }
    }

    #[test]
    fn command_only_entry_is_a_provider() {
        let entry = entry_from_yaml(
            r#"
command: op read op://Private/ssh-key/private
target: ~/.ssh/id_ed25519
"#,
        );

        assert_eq!(
            entry.content_source(),
            Ok(ContentSource::Provider(
                "op read op://Private/ssh-key/private"
            ))
        );
    }

    #[test]
    fn entry_with_both_source_and_command_is_invalid() {
        let entry = entry_from_yaml(
            r#"
source: a.tpl
command: op read x
target: ~/.x
"#,
        );

        assert_eq!(entry.content_source(), Err(InvalidEntry::Shape));
    }

    #[test]
    fn entry_with_neither_source_nor_command_is_invalid() {
        let entry = entry_from_yaml("target: ~/.x");
        assert_eq!(entry.content_source(), Err(InvalidEntry::Shape));
    }

    #[test]
    fn command_combined_with_vars_is_invalid_rather_than_dropping_the_vars() {
        let entry = entry_from_yaml(
            r#"
command: op read x
target: ~/.x
vars:
  api_key: op read y
"#,
        );

        assert_eq!(
            entry.content_source(),
            Err(InvalidEntry::Shape),
            "bindings must not be silently discarded"
        );
    }

    #[test]
    fn empty_vars_map_leaves_an_entry_a_plain_repo_file() {
        let entry = entry_from_yaml(
            r#"
source: bat/config
target: ~/.config/bat/config
vars: {}
"#,
        );

        assert_eq!(
            entry.content_source(),
            Ok(ContentSource::RepoFile(SpelledPath::new("bat/config")))
        );
    }

    #[test]
    fn a_misspelled_dotfile_key_is_rejected_rather_than_silently_dropped() {
        // Every field but `target` is optional, so a dropped key leaves a valid-
        // looking entry: `var:` for `vars:` turns a template into a plain
        // repository file and deploys it *unrendered* — literal `{{ api_key }}` —
        // over a credentials target.
        //
        // The refusal has to live here, on the entry, rather than only in
        // `Package::validate`: deploy never runs validation, so a validation-only
        // check would let the unrendered template deploy.
        let entry = entry_from_yaml(
            "source: creds.tpl\ntarget: ~/.gem/credentials\nvar:\n  api_key: op read x\n",
        );

        assert_eq!(key_names(entry.unknown_keys()), ["var"]);
        assert_eq!(
            entry.content_source(),
            Err(InvalidEntry::UnknownKeys(std::slice::from_ref(
                &unknown_key::<DotfileField>("var").unwrap()
            ))),
            "a misspelled key must not leave a deployable-looking entry"
        );
    }

    #[test]
    fn an_underscore_prefixed_key_is_an_anchor_definition_not_a_misspelling() {
        // The control for the test above, differing only in the leading `_`:
        // `_anchor: &a …` is how a package defines a YAML anchor, and rejecting
        // it is the regression selfie-6lz4 records. Consuming the alias proves
        // the key was really parsed rather than merely tolerated.
        let entry =
            entry_from_yaml("_anchor: &a creds.tpl\nsource: *a\ntarget: ~/.gem/credentials\n");

        assert!(
            entry.unknown_keys().is_empty(),
            "got: {:?}",
            entry.unknown_keys()
        );
        assert_eq!(
            entry.content_source(),
            Ok(ContentSource::RepoFile(SpelledPath::new("creds.tpl"))),
            "the alias must resolve to the anchored value"
        );
    }

    #[test]
    fn an_anchor_named_like_a_dotfile_field_is_refused() {
        // `_vars:` cannot be told apart from a typo for `vars:`, and reading it as
        // an anchor leaves a template looking like a plain repository file — which
        // deploys it *unrendered*, placeholders and all, over the target. The
        // whole set of colliding names is checked rather than `_vars` alone: a
        // fix hard-coded to one of them passes a one-name test. See selfie-kj5y.
        for field in DotfileField::NAMES {
            let key = format!("_{field}");
            let entry = entry_from_yaml(&format!(
                "{key}: &a creds.tpl\nsource: creds.tpl\ntarget: ~/.gem/credentials\n"
            ));

            assert_eq!(key_names(entry.unknown_keys()), [key.as_str()], "for {key}");
            assert_eq!(
                entry.content_source(),
                Err(InvalidEntry::UnknownKeys(std::slice::from_ref(
                    &unknown_key::<DotfileField>(&key).unwrap()
                ))),
                "an anchor colliding with '{field}' must not leave a deployable entry"
            );
            assert!(
                entry
                    .content_source()
                    .unwrap_err()
                    .to_string()
                    .contains("cannot be told apart from a misspelling"),
                "the message must name the ambiguity, which is the one thing true of \
                 both readings of the key"
            );
            // A genuine anchor really does set the field it collides with, so a
            // message asserting otherwise would tell that user something false
            // about their own file.
            assert!(
                !entry
                    .content_source()
                    .unwrap_err()
                    .to_string()
                    .contains("is not set"),
                "the refusal must not claim the field is unset"
            );
        }
    }

    #[test]
    fn the_refusal_holds_for_a_genuine_anchor_that_really_does_set_its_field() {
        // The case that constitutes the behavior break, and the one a message
        // asserting "'target' is not set" got wrong: here `_target` is a real
        // anchor and `target: *t` really does set the field from it. Refusing is
        // still correct — nothing in the file distinguishes this from a typo —
        // but the diagnostic must not tell this user something false about their
        // own YAML, or every other diagnostic reads as guesswork.
        let entry = entry_from_yaml(
            "_target: &t \"~/.config/bat/config\"\nsource: bat/config\ntarget: *t\n",
        );

        assert_eq!(
            entry.target(),
            SpelledPath::new("~/.config/bat/config"),
            "the alias must have resolved — otherwise this fixture proves nothing"
        );

        let refusal = entry.content_source().unwrap_err().to_string();
        assert!(
            refusal.contains("cannot be told apart from a misspelling"),
            "got: {refusal}"
        );
        assert!(
            !refusal.contains("is not set"),
            "the field IS set here; claiming otherwise contradicts the user's file: {refusal}"
        );
    }

    #[test]
    fn an_underscore_key_not_named_like_a_dotfile_field_stays_legal() {
        // The control for the test above, and the one that keeps anchors working:
        // only a *collision* is refused. `__vars` is included because its
        // remainder is `_vars`, not `vars` — a rule that strips underscores
        // repeatedly, or matches on "contains", would wrongly refuse it.
        for key in ["_anchor", "_brew", "_targets", "__vars", "_"] {
            let entry = entry_from_yaml(&format!(
                "{key}: &a creds.tpl\nsource: *a\ntarget: ~/.gem/credentials\n"
            ));

            assert!(
                entry.unknown_keys().is_empty(),
                "'{key}' is an ordinary anchor, got: {:?}",
                entry.unknown_keys()
            );
            assert_eq!(
                entry.content_source(),
                Ok(ContentSource::RepoFile(SpelledPath::new("creds.tpl"))),
                "'{key}' must still deploy, and its alias must resolve"
            );
        }
    }

    #[test]
    fn a_var_name_that_cannot_be_substituted_is_refused() {
        // `template::render` copies a placeholder it cannot parse verbatim, so
        // this entry would deploy with `{{ not-a-name }}` where the credential
        // belongs — after running the binding's command to fetch a value that is
        // then discarded. Refused here so no command runs. See selfie-3c5a.
        let entry = entry_from_yaml(
            "source: creds.tpl\ntarget: ~/.gem/credentials\nvars:\n  not-a-name: op read x\n",
        );

        assert_eq!(
            entry.content_source(),
            Err(InvalidEntry::VarName("not-a-name"))
        );
        assert_eq!(
            entry.command_count(),
            0,
            "deploy runs nothing for it, so the advisory must not promise otherwise"
        );
    }

    #[test]
    fn a_valid_var_name_is_still_a_template() {
        // The control: same shape, one character different in the name. Without
        // it, the test above could pass because the fixture never reached the
        // var-name check at all.
        let entry = entry_from_yaml(
            "source: creds.tpl\ntarget: ~/.gem/credentials\nvars:\n  not_a_name: op read x\n",
        );

        assert!(matches!(
            entry.content_source(),
            Ok(ContentSource::Template { .. })
        ));
        assert_eq!(entry.command_count(), 1);
    }

    #[test]
    fn var_name_rule_matches_the_content_source_refusal() {
        // `Package::validate_dotfile_entry` reports a bad name and
        // `content_source` refuses it; both call `is_valid_name`, and the two must
        // agree or `selfie spec validate` and `selfie dotfiles deploy` would disagree about
        // which names are usable. Checks the *decision*, not the predicate, so
        // moving either check still holds them together.
        for name in ["ok", "_ok", "Ok9", "not-a-name", "1st", "", "a b", "a.b"] {
            let entry = entry_from_yaml(&format!(
                "source: creds.tpl\ntarget: ~/.x\nvars:\n  \"{name}\": op read x\n"
            ));
            let refused_by_deploy = matches!(entry.content_source(), Err(InvalidEntry::VarName(_)));

            let package: Package = crate::yaml::parse(&format!(
                "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
                 - source: creds.tpl\n    target: ~/.x\n    vars:\n      \"{name}\": op read x\n"
            ))
            .expect("fixture must parse");
            let reported_by_validate = package
                .validate("test")
                .issues()
                .all_issues()
                .iter()
                .any(|i| i.message().contains("is not valid"));

            assert_eq!(
                refused_by_deploy, reported_by_validate,
                "'{name}': deploy refuses={refused_by_deploy}, validate reports={reported_by_validate}"
            );
        }
    }

    #[test]
    fn a_plain_entry_round_trips_without_gaining_empty_fields() {
        let entry = DotfileEntry::new("bat/config", "~/.config/bat/config");
        let yaml = crate::yaml::serialize(&entry).unwrap();

        assert!(!yaml.contains("command"), "got: {yaml}");
        assert!(!yaml.contains("vars"), "got: {yaml}");
        assert_eq!(entry, crate::yaml::parse(&yaml).unwrap());
    }

    #[test]
    fn a_provider_entry_round_trips() {
        let entry = entry_from_yaml("command: op read x\ntarget: ~/.x");
        let yaml = crate::yaml::serialize(&entry).unwrap();

        assert!(!yaml.contains("source"), "got: {yaml}");
        assert_eq!(entry, crate::yaml::parse(&yaml).unwrap());
    }

    #[test]
    fn an_explicitly_null_source_parses_rather_than_failing_the_file() {
        // `source: ~` is degenerate but legal, and the derived impl accepted it
        // as `None`. Deserializing the slot as a bare `String` would reject it —
        // and because an entry lives inside a package, that rejection would fail
        // the *whole file*, which is the harm selfie-6lz4 is about.
        for yaml in [
            "source: ~\ntarget: ~/.x\n",
            "source:\ntarget: ~/.x\n",
            "command: ~\ntarget: ~/.x\n",
        ] {
            let entry = entry_from_yaml(yaml);
            assert_eq!(entry.source(), None, "got: {yaml}");
            assert_eq!(entry.command(), None, "got: {yaml}");
            assert_eq!(
                entry.content_source(),
                Err(InvalidEntry::Shape),
                "a null source is still not deployable, got: {yaml}"
            );
        }
    }

    #[test]
    fn a_null_target_is_still_rejected() {
        // The control for the test above: `target` is required and non-optional,
        // so relaxing `source`/`command` must not relax it too.
        assert!(
            crate::yaml::parse::<DotfileEntry>("source: a\ntarget: ~\n").is_err(),
            "a null target must not deserialize"
        );
    }

    #[test]
    fn an_unknown_key_is_not_written_back_when_an_entry_is_saved() {
        // `save_package` re-serializes from the struct, so an unrecognized key is
        // dropped rather than round-tripped into the user's file. Asserted so the
        // capture field cannot start leaking into saved packages unnoticed.
        let entry = entry_from_yaml("source: a\ntarget: ~/.x\nvar:\n  k: v\n");
        let yaml = crate::yaml::serialize(&entry).unwrap();

        assert!(!yaml.contains("var"), "got: {yaml}");
        assert!(
            !yaml.contains("unknown_keys"),
            "the capture field must never serialize, got: {yaml}"
        );
    }

    // `docs/package-files.md` documents `_target: &target …` as the way to share a
    // path between entries, and it stays legal only because `target` is not a
    // top-level field. Adding a `Target` variant to `PackageField` breaks every
    // such file.
    #[test]
    fn a_top_level_anchor_is_refused_only_when_it_shadows_a_package_field() {
        assert!(shadows_field::<PackageField>("_dotfiles"));
        assert!(shadows_field::<PackageField>("_environments"));
        assert!(shadows_field::<PackageField>("_name"));

        assert!(
            !shadows_field::<PackageField>("_target"),
            "the documented top-level `_target: &target` anchor must stay legal"
        );
        assert!(!shadows_field::<PackageField>("_brew"));
        assert!(
            !shadows_field::<PackageField>("dotfiles"),
            "a real field is not an anchor shadowing itself"
        );
    }

    // The two levels have different field lists, and each says which it means.
    //
    // `_target` shadows inside an entry and does not at the top level; the same
    // key, opposite answers. A single shared list would make one of the two
    // wrong.
    #[test]
    fn the_two_field_levels_answer_differently_for_the_same_key() {
        assert!(shadows_field::<DotfileField>("_target"));
        assert!(!shadows_field::<PackageField>("_target"));

        assert!(shadows_field::<PackageField>("_dotfiles"));
        assert!(!shadows_field::<DotfileField>("_dotfiles"));
    }

    // A shadowing key gets the ambiguity message; a plain one gets the field
    // list for its own level.
    #[test]
    fn an_unknown_key_is_described_against_the_list_in_force() {
        let shadowed = describe_unknown_key_in::<PackageField>("_dotfiles").to_string();
        assert!(
            shadowed.contains("cannot be told apart from a misspelling of the 'dotfiles' field"),
            "got: {shadowed}"
        );
        assert!(shadowed.contains("rename it"), "got: {shadowed}");

        let plain = describe_unknown_key_in::<PackageField>("configs").to_string();
        assert!(plain.contains("unknown field 'configs'"), "got: {plain}");
        assert!(
            plain.contains("dotfiles"),
            "the expected-keys list belongs in the message: {plain}"
        );
        assert!(
            !plain.contains("source, command"),
            "a top-level key must not be described against the dotfile field list: {plain}"
        );
    }

    // A package file whose top level parses as a package and not on the second
    // read. The package reads the tagged value as text, and the second read gives
    // serde-saphyr no type, so it refuses the tag.
    const YAML_THAT_CANNOT_BE_RE_READ: &str = r#"name: myapp
description: !!timestamp zz
environments:
  test:
    install: "echo hi"
"#;

    fn checked_keys(raw_yaml: &str) -> Vec<UnknownKey> {
        match top_level_keys(raw_yaml) {
            TopLevelKeys::Checked(keys) => keys,
            other => panic!("expected Checked, got {other:?}"),
        }
    }

    // A value the package reads as text must not cost it the key check, however
    // little of it a number could hold. Each fixture parses as a package first, so
    // a failure here is the second read refusing what the first accepted.
    #[test]
    fn a_value_too_wide_for_a_number_leaves_the_top_level_checked() {
        for wide in [
            "123456789012345678901",
            "-123456789012345678901",
            "0x0123456789abcdef0123",
        ] {
            for field in [
                format!("description: {wide}\n"),
                format!(
                    "dotfiles:\n  - source: a\n    target: ~/a\n    vars: {{account: {wide}}}\n"
                ),
                format!("_account: &account {wide}\n"),
            ] {
                let yaml = format!("name: myapp\n{field}");
                crate::yaml::parse::<Package>(&yaml).expect("fixture must parse as a package");

                assert!(checked_keys(&yaml).is_empty(), "{yaml}");
            }
        }
    }

    // A nested key that is not text is no reason to skip the top level's own keys.
    #[test]
    fn a_mapping_keyed_by_a_sequence_leaves_the_top_level_checked() {
        let keys = checked_keys("name: myapp\nextra:\n  ? [a, b]\n  : v\n");

        assert_eq!(keys.len(), 1, "{keys:?}");
        assert!(
            keys[0]
                .message
                .to_string()
                .contains("unknown field 'extra'"),
            "{keys:?}"
        );
    }

    // Derived from raw YAML, sorted, and already worded for the top level.
    //
    // Three shapes in one fixture, because what separates them is the whole rule:
    // a plain misspelling and an anchor hiding a field are both returned, and an
    // anchor hiding nothing is not.
    #[test]
    fn unrecognized_top_level_keys_are_read_from_the_raw_yaml() {
        let yaml = r#"name: myapp
_dotfiles:
  - source: "a"
    target: "~/a"
configs:
  - source: "b"
    target: "~/b"
_target: &t "~/b"
environments:
  test:
    install: "echo hi"
"#;
        let keys = checked_keys(yaml);
        let messages: Vec<String> = keys.iter().map(|key| key.message.to_string()).collect();

        assert_eq!(
            messages.len(),
            2,
            "the legal `_target` anchor must be left alone: {messages:?}"
        );
        // Sorted by key, so `_dotfiles` precedes `configs`.
        assert!(
            messages[0]
                .contains("'_dotfiles' cannot be told apart from a misspelling of the 'dotfiles'"),
            "got: {messages:?}"
        );
        assert!(
            messages[1].contains("unknown field 'configs'"),
            "got: {messages:?}"
        );
        assert!(
            !messages[1].contains("cannot be told apart"),
            "a key colliding with nothing must not be described as an anchor: {messages:?}"
        );
        assert!(
            !messages.iter().any(|m| m.contains("source, command")),
            "a top-level key must not be worded against the dotfile field list: {messages:?}"
        );

        assert!(checked_keys("").is_empty(), "an empty file has no keys");
    }

    // A file the check could not read back is not a clean file. Reporting no keys
    // here is what let a run deploy a package nothing had looked at (selfie-5j5j).
    #[test]
    fn a_file_that_cannot_be_re_read_is_unchecked_rather_than_clean() {
        assert!(
            crate::yaml::parse::<Package>(YAML_THAT_CANNOT_BE_RE_READ).is_ok(),
            "the fixture must parse as a package, or the two views never disagreed"
        );

        match top_level_keys(YAML_THAT_CANNOT_BE_RE_READ) {
            TopLevelKeys::Unchecked(error) => assert!(
                !error.to_string().is_empty(),
                "the failure must be carried, for a caller to report"
            ),
            other => panic!("expected Unchecked, got {other:?}"),
        }

        assert!(matches!(
            top_level_keys("name: [unclosed"),
            TopLevelKeys::Unchecked(_)
        ));
    }

    // A number too large for a float, or one spelled `.inf` or `.nan`, is text in
    // a text field and says nothing about the keys, so they are still checked.
    // The misspelled key is the control that the check ran.
    #[test]
    fn a_non_finite_number_does_not_stop_the_key_check() {
        for value in [".inf", "-.inf", ".nan", "1e999"] {
            let yaml = format!(
                "name: myapp\ndescription: {value}\nhomepag: {value}\nenvironments:\n  test:\n    \
                 install: \"echo hi\"\n"
            );

            let package: Package = crate::yaml::parse(&yaml).expect("the package loads");
            assert_eq!(package.description(), Some(value));

            let keys = checked_keys(&yaml);
            let names: Vec<&str> = keys.iter().map(|key| key.key.as_str()).collect();
            assert_eq!(names, ["homepag"], "{value}");
        }
    }

    // `set_source` keeps the derived keys in step with the YAML they came from.
    #[test]
    fn set_source_derives_the_shadowing_keys() {
        let mut package = Package::new_template("myapp");
        assert!(
            matches!(package.top_level_keys(), TopLevelKeys::NoSource),
            "a package built in memory has no file to check"
        );

        package.set_source(
            PathBuf::from("/packages/myapp.yml"),
            "name: myapp\n_dotfiles: []\n".to_string(),
            SpecOrigin::PackageDirectory,
        );

        let keys = match package.top_level_keys() {
            TopLevelKeys::Checked(keys) => keys,
            other => panic!("expected Checked, got {other:?}"),
        };
        assert_eq!(keys.len(), 1, "{keys:?}");
        assert!(
            keys[0].message.to_string().contains("_dotfiles"),
            "got: {}",
            keys[0].message
        );
        assert_eq!(package.path(), std::path::Path::new("/packages/myapp.yml"));
    }

    // The load-time derivation carries the unchecked state too, so deploy learns
    // about it without re-parsing the file inside its loop.
    #[test]
    fn set_source_carries_a_file_it_could_not_re_read() {
        let mut package = Package::new_template("myapp");
        package.set_source(
            PathBuf::from("/packages/myapp.yml"),
            YAML_THAT_CANNOT_BE_RE_READ.to_string(),
            SpecOrigin::PackageDirectory,
        );

        assert!(matches!(
            package.top_level_keys(),
            TopLevelKeys::Unchecked(_)
        ));
    }

    fn entry_with_mode(value: &str) -> DotfileEntry {
        entry_from_yaml(&format!("source: a\ntarget: ~/.a\nmode: {value}\n"))
    }

    #[test]
    fn a_quoted_mode_is_read_with_its_location() {
        for value in ["\"0600\"", "'600'"] {
            let entry = entry_with_mode(value);
            assert_eq!(entry.mode(), Some(FileMode::of_bits(0o600)), "{value}");
            assert_eq!(
                entry.content_source(),
                Ok(ContentSource::RepoFile(SpelledPath::new("a")))
            );
            assert_eq!(entry.mode_location().unwrap().line(), 3);
        }
        let entry = entry_from_yaml("source: a\ntarget: ~/.a\n");
        assert_eq!((entry.mode(), entry.invalid_mode()), (None, None));
    }

    // Every shape YAML can give the value, each refusing its own entry with a
    // reason. A value that failed the parse instead would refuse the whole file.
    #[test]
    fn a_value_that_is_not_a_quoted_mode_refuses_the_entry() {
        let malformed = |text: &str| InvalidMode::Malformed(text.to_string());
        for (value, expected) in [
            ("0600", InvalidMode::Number),
            ("600", InvalidMode::Number),
            ("0o600", InvalidMode::Number),
            ("0x180", InvalidMode::Number),
            ("-600", InvalidMode::Number),
            ("6.0", InvalidMode::Number),
            ("99999999999999999999999", InvalidMode::Number),
            ("true", InvalidMode::NotText),
            ("~", InvalidMode::NotText),
            ("", InvalidMode::NotText),
            ("[\"0600\", 1]", InvalidMode::NotText),
            ("{owner: rw}", InvalidMode::NotText),
            ("rw-------", malformed("rw-------")),
            ("\"0o600\"", malformed("0o600")),
            ("\"\"", malformed("")),
            ("\"4755\"", InvalidMode::SpecialBits("4755".to_string())),
        ] {
            let entry = entry_with_mode(value);
            assert_eq!(entry.invalid_mode(), Some(&expected), "{value:?}");
            assert_eq!(
                entry.content_source(),
                Err(InvalidEntry::Mode(&expected)),
                "{value:?}"
            );
            assert_eq!(entry.mode(), None, "{value:?}");
        }
    }

    #[test]
    fn an_unquoted_mode_says_to_quote_it() {
        assert_eq!(
            entry_with_mode("0600")
                .content_source()
                .unwrap_err()
                .to_string(),
            "'mode' is a number without quotes, which YAML does not read as octal digits. Put the \
             mode in quotes, as in mode: \"0600\""
        );
    }

    #[test]
    fn a_secret_bearing_entry_takes_only_a_private_mode() {
        for source in ["command: op read x", "source: a.tpl\nvars:\n  k: op read x"] {
            for (mode, accepted) in [
                ("0600", true),
                ("0400", true),
                ("0700", true),
                ("0640", false),
                ("0604", false),
                ("0755", false),
            ] {
                let entry = entry_from_yaml(&format!("{source}\ntarget: ~/.a\nmode: \"{mode}\"\n"));
                let shared = Err(InvalidEntry::SharedSecret(mode.parse().unwrap()));
                let found = entry.content_source();
                assert_eq!(found.is_ok(), accepted, "{source} {mode}");
                assert_eq!(found == shared, !accepted, "{source} {mode}");
            }
        }
    }

    // Commands, an owner-only mode or a refusal make an entry private whatever is on
    // disk. The file's own mode counts for an entry that names none.
    #[test]
    fn an_entry_is_private_by_its_commands_its_mode_or_its_file() {
        for (yaml, on_disk, because) in [
            ("source: a", None, None),
            ("source: a", Some(0o644), None),
            ("source: a", Some(0o640), None),
            ("source: a", Some(0o604), None),
            ("source: a", Some(0o600), Some("owner_only_file")),
            ("source: a", Some(0o700), Some("owner_only_file")),
            ("source: a", Some(0o400), Some("owner_only_file")),
            ("source: a\nmode: \"0644\"", Some(0o600), None),
            ("source: a\nmode: \"0640\"", Some(0o600), None),
            ("source: a\nmode: \"0604\"", Some(0o600), None),
            ("source: a\nmode: \"0600\"", None, Some("private_entry")),
            (
                "source: a\nmode: \"0600\"",
                Some(0o644),
                Some("private_entry"),
            ),
            (
                "source: a\nmode: \"0700\"",
                Some(0o600),
                Some("private_entry"),
            ),
            (
                "source: a\nmode: \"0400\"",
                Some(0o644),
                Some("private_entry"),
            ),
            ("source: a\nmode: 0644", Some(0o600), Some("refused_entry")),
            ("source: a\nmode: \"4755\"", None, Some("refused_entry")),
            ("source: a\nmod: \"0600\"", None, Some("refused_entry")),
            ("source: a\ncommand: op read x", None, Some("refused_entry")),
            ("command: op read x", None, Some("secret_bearing_entry")),
            (
                "source: a\nvars:\n  k: op read x",
                Some(0o644),
                Some("secret_bearing_entry"),
            ),
        ] {
            let entry = entry_from_yaml(&format!("target: ~/.a\n{yaml}\n"));
            // Either file decides, whatever the other's mode.
            let found = on_disk.map(FileMode::of_bits);
            let shared = Some(FileMode::of_bits(0o644));
            for other in [None, shared] {
                for on_disk in [
                    ModesOnDisk {
                        target: found,
                        repository: other,
                    },
                    ModesOnDisk {
                        target: other,
                        repository: found,
                    },
                ] {
                    let found = entry.private_because(on_disk);
                    assert_eq!(
                        found.as_ref().map(<&str>::from),
                        because,
                        "{yaml}, {on_disk:?}"
                    );
                }
            }
        }
    }

    // A target that exists is judged by its own mode, and one that does not by nothing.
    #[test]
    fn an_owner_only_file_without_a_mode_warns_unless_its_target_is_owner_only_too() {
        let new = "Only you can access the repository file 'a', but its entry has no mode, so \
                   your umask decides whether others can access a new target.";
        let stays = "Only you can access the repository file 'a', but its entry has no mode, so \
                     the target stays at mode 0644, which gives others access.";
        for (yaml, found, target, says) in [
            ("source: a", 0o600, None, Some(new)),
            ("source: a", 0o600, Some(0o644), Some(stays)),
            ("source: a", 0o600, Some(0o600), None),
            ("source: a", 0o600, Some(0o400), None),
            ("source: a", 0o644, None, None),
            ("source: a", 0o644, Some(0o644), None),
            ("source: a\nmode: \"0600\"", 0o600, None, None),
            ("source: a\nmode: \"0644\"", 0o600, Some(0o644), None),
            ("source: a\nmod: \"0600\"", 0o600, None, None),
            ("source: a\n_mode: \"0600\"", 0o600, None, None),
            ("source: a\nmode: 0600", 0o600, None, None),
            ("source: a\nmode: \"4600\"", 0o600, None, None),
            ("source: a\nvars:\n  k: op read x", 0o600, None, None),
        ] {
            let entry = entry_from_yaml(&format!("target: ~/.a\n{yaml}\n"));
            let said = entry.exposed_target(
                Path::new("a"),
                FileMode::of_bits(found),
                target.map(FileMode::of_bits),
            );
            assert_eq!(
                said.map(|message| message.to_string()).as_deref(),
                says,
                "{yaml}, {found:o}, {target:?}"
            );
        }
    }

    // A template is no copy of its file, unless its entry is refused.
    #[test]
    fn an_entry_copies_its_source_unless_commands_produce_the_content() {
        for (yaml, file) in [
            ("source: a", Some("a")),
            ("source: a\nmode: \"0600\"", Some("a")),
            ("source: a\nmod: \"0600\"", Some("a")),
            ("source: a\nvars:\n  not-a-name: op read x", Some("a")),
            ("source: a\nvars:\n  k: op read x", None),
            (
                "source: a\nvars:\n  k: op read x\nmode: \"0644\"",
                Some("a"),
            ),
            ("command: op read x", None),
            ("command: op read x\nmod: \"0600\"", None),
        ] {
            let entry = entry_from_yaml(&format!("target: ~/.a\n{yaml}\n"));
            assert_eq!(entry.copied_file(), file.map(SpelledPath::new), "{yaml}");
        }
    }

    // The mode is written as quoted text, which is the only form that reads back.
    #[test]
    fn a_mode_survives_a_rewrite() {
        let entry = DotfileEntry::new("a", "~/.a").with_mode(FileMode::of_bits(0o600));
        let yaml = crate::yaml::serialize(&entry).unwrap();
        assert_eq!(entry_from_yaml(&yaml), entry, "{yaml}");
        assert!(
            yaml.lines()
                .any(|line| line == "mode: \"0600\"" || line == "mode: '0600'"),
            "{yaml}"
        );
        assert!(crate::yaml::serialize(&entry_with_mode("0600")).is_err());
    }

    // Keeps `DotfileField` in sync with what `DotfileEntry` serializes.
    //
    // Two fixtures, not one: every field but `target` is `skip_serializing_if`, so
    // a single entry can never emit all five keys and a one-fixture version would
    // silently stop covering `command` or `vars`.
    #[test]
    fn test_known_dotfile_fields_matches_struct() {
        let template =
            entry_from_yaml("source: a.tpl\ntarget: ~/.a\nmode: \"0600\"\nvars:\n  k: op read x\n");
        let provider = entry_from_yaml("command: op read x\ntarget: ~/.b");

        let mut seen = std::collections::BTreeSet::new();
        for entry in [&template, &provider] {
            let yaml = crate::yaml::serialize(entry).unwrap();
            let raw: HashMap<String, serde_json::Value> = crate::yaml::parse(&yaml).unwrap();
            seen.extend(raw.into_keys());
        }

        for key in &seen {
            assert!(
                DotfileField::accepts(key),
                "DotfileEntry serialized '{key}', which is not in DotfileField — \
                 add the variant, and a match arm for it in the deserializer"
            );
        }
        for known in DotfileField::NAMES {
            assert!(
                seen.contains(*known),
                "DotfileField has '{known}' but no fixture emits it; \
                 the enum or the fixtures are stale"
            );
        }
    }

    #[test]
    fn dotfiles_for_environment_overrides_shared_and_adds_env_specific() {
        let package = PackageBuilder::default()
            .name("x")
            .dotfiles(vec![DotfileEntry::new(
                "bat/config",
                "~/.config/bat/config",
            )])
            .environment("work", |b| {
                b.install("brew install x").dotfiles(vec![
                    // same target as the shared entry -> overrides it (variant)
                    DotfileEntry::new("bat/work.config", "~/.config/bat/config"),
                    // new target -> added for this environment only (presence)
                    DotfileEntry::new("zscaler/work.conf", "~/.config/zscaler/config"),
                ])
            })
            .build();

        let effective = package.dotfiles_for_environment(&crate::fs::target::NoHome, "work");

        assert_eq!(
            effective.len(),
            2,
            "shared bat is overridden in place (not duplicated) and zscaler is added"
        );
        let bat = effective
            .iter()
            .find(|e| e.target() == SpelledPath::new("~/.config/bat/config"))
            .expect("bat entry present");
        assert_eq!(
            bat.source(),
            Some(SpelledPath::new("bat/work.config")),
            "environment-specific source overrides the shared one"
        );
        assert!(
            effective.iter().any(
                |e| e.target() == SpelledPath::new("~/.config/zscaler/config")
                    && e.source() == Some(SpelledPath::new("zscaler/work.conf"))
            ),
            "environment-only dotfile is added"
        );
    }

    // The names are declared out of order, so neither the file's order nor a
    // plain sort passes all three cases.
    #[test]
    fn environment_names_are_listed_current_first_then_by_name() {
        let package = PackageBuilder::default()
            .name("x")
            .environment("work", |b| b.install("echo i"))
            .environment("arch", |b| b.install("echo i"))
            .environment("mac", |b| b.install("echo i"))
            .build();

        assert_eq!(
            package.environment_names_listed("mac"),
            ["mac", "arch", "work"]
        );
        assert_eq!(
            package.environment_names_listed("other"),
            ["arch", "mac", "work"]
        );

        let only = PackageBuilder::default()
            .name("x")
            .environment("mac", |b| b.install("echo i"))
            .build();
        assert_eq!(only.environment_names_listed("mac"), ["mac"]);
    }

    #[test]
    fn dotfiles_are_listed_shared_then_current_then_by_name() {
        let entry = |source: &str| DotfileEntry::new(source, format!("~/{source}"));
        let package = PackageBuilder::default()
            .name("x")
            .dotfiles(vec![entry("shared")])
            .environment("work", |b| b.install("echo i").dotfiles(vec![entry("w")]))
            .environment("arch", |b| b.install("echo i").dotfiles(vec![entry("a")]))
            .environment("mac", |b| {
                b.install("echo i").dotfiles(vec![entry("m2"), entry("m1")])
            })
            .build();

        let listed: Vec<_> = package
            .dotfiles_for_listing("mac")
            .into_iter()
            .map(|(scope, entry)| (scope, entry.source().unwrap().as_written()))
            .collect();

        assert_eq!(
            listed,
            [
                (None, "shared"),
                (Some("mac"), "m2"),
                (Some("mac"), "m1"),
                (Some("arch"), "a"),
                (Some("work"), "w"),
            ]
        );
    }

    #[test]
    fn dotfiles_with_scope_lists_shared_and_environment_entries_labeled() {
        let package = PackageBuilder::default()
            .name("x")
            .dotfiles(vec![DotfileEntry::new(
                "bat/config",
                "~/.config/bat/config",
            )])
            .environment("work", |b| {
                b.install("echo i").dotfiles(vec![
                    // override of the shared target
                    DotfileEntry::new("bat/work.config", "~/.config/bat/config"),
                    // environment-only
                    DotfileEntry::new("zscaler/w.conf", "~/.config/zscaler/config"),
                ])
            })
            .build();

        let scoped = package.dotfiles_with_scope();

        // shared bat + work's override + work's zscaler = 3 entries, all listed
        assert_eq!(scoped.len(), 3);
        assert!(
            scoped
                .iter()
                .any(|(scope, e)| scope.is_none()
                    && e.source() == Some(SpelledPath::new("bat/config"))),
            "shared entry labeled as shared (None)"
        );
        assert!(
            scoped.iter().any(|(scope, e)| *scope == Some("work")
                && e.source() == Some(SpelledPath::new("bat/work.config"))),
            "environment override labeled with its environment"
        );
        assert!(
            scoped.iter().any(|(scope, e)| *scope == Some("work")
                && e.source() == Some(SpelledPath::new("zscaler/w.conf"))),
            "environment-only entry labeled with its environment"
        );
    }

    #[test]
    fn dotfiles_for_environment_unknown_env_returns_shared_only() {
        let package = PackageBuilder::default()
            .name("x")
            .dotfiles(vec![DotfileEntry::new(
                "bat/config",
                "~/.config/bat/config",
            )])
            .environment("home", |b| b.install("brew install x"))
            .build();

        let effective = package.dotfiles_for_environment(&crate::fs::target::NoHome, "nonexistent");

        assert_eq!(effective.len(), 1);
        assert_eq!(effective[0].source(), Some(SpelledPath::new("bat/config")));
    }

    #[test]
    fn test_create_package_node() {
        let package = PackageBuilder::default()
            .name("test-package")
            .environment("test-env", |b| b.install("test install"))
            .build();

        assert_eq!(package.name(), "test-package");
        assert_eq!(package.environments().len(), 1);
        assert_eq!(
            package.environments().get("test-env").unwrap().install,
            "test install"
        );
    }

    #[test]
    fn test_create_package_with_metadata() {
        let package = PackageBuilder::default()
            .name("test-package")
            .homepage("https://example.com")
            .description("Test package description")
            .environment("test-env", |b| b.install("test install"))
            .build();

        assert_eq!(package.name(), "test-package");
        assert_eq!(package.homepage(), Some("https://example.com"));
        assert_eq!(package.description(), Some("Test package description"));
        assert_eq!(package.environments().len(), 1);
    }

    #[test]
    fn test_package_not_found_error_contains_context() {
        let error = PackageError::PackageNotFound {
            name: "test-package".to_string(),
            packages_path: PathBuf::from("/home/user/.config/selfie/packages"),
            files_examined: 15,
            search_patterns: vec![
                "test-package.yml".to_string(),
                "test-package.yaml".to_string(),
            ],
            declared_by: Vec::new(),
        };

        // Test that the error message contains the package name and path
        let error_message = error.to_string();
        assert!(error_message.contains("test-package"));
        assert!(error_message.contains("/home/user/.config/selfie/packages"));

        // Test that context fields are accessible for debugging
        match error {
            PackageError::PackageNotFound {
                name,
                packages_path,
                files_examined,
                search_patterns,
                ..
            } => {
                assert_eq!(name, "test-package");
                assert_eq!(
                    packages_path,
                    PathBuf::from("/home/user/.config/selfie/packages")
                );
                assert_eq!(files_examined, 15);
                assert_eq!(
                    search_patterns,
                    vec!["test-package.yml", "test-package.yaml"]
                );
            }
            _ => panic!("Expected PackageNotFound error"),
        }
    }

    #[test]
    fn test_multiple_packages_found_error_contains_conflicting_paths() {
        let conflicting_paths = vec![
            PathBuf::from("/packages/test-package.yml"),
            PathBuf::from("/packages/test-package.yaml"),
        ];

        let error = PackageError::MultiplePackagesFound {
            name: "test-package".to_string(),
            packages_path: PathBuf::from("/packages"),
            conflicting_paths: conflicting_paths.clone(),
            files_examined: 10,
            search_patterns: vec![
                "test-package.yml".to_string(),
                "test-package.yaml".to_string(),
            ],
        };

        // Test that context information is preserved
        match error {
            PackageError::MultiplePackagesFound {
                name,
                conflicting_paths: paths,
                files_examined,
                search_patterns,
                ..
            } => {
                assert_eq!(name, "test-package");
                assert_eq!(paths, conflicting_paths);
                assert_eq!(paths.len(), 2);
                assert_eq!(files_examined, 10);
                assert_eq!(search_patterns.len(), 2);
            }
            _ => panic!("Expected MultiplePackagesFound error"),
        }
    }

    #[test]
    fn test_environment_not_found_error_provides_suggestions() {
        let available_environments = vec![
            "macos".to_string(),
            "linux".to_string(),
            "windows".to_string(),
        ];

        let error = PackageError::EnvironmentNotFound {
            package_name: "test-package".to_string(),
            environment: "freebsd".to_string(),
            available_environments: available_environments.clone(),
            package_file: PathBuf::from("/packages/test-package.yml"),
            required_by: None,
        };

        // Test error message content
        let error_message = error.to_string();
        assert!(error_message.contains("freebsd"));
        assert!(error_message.contains("test-package"));

        // Test that available environments are accessible for user suggestions
        match error {
            PackageError::EnvironmentNotFound {
                package_name,
                environment,
                available_environments: envs,
                package_file,
                ..
            } => {
                assert_eq!(package_name, "test-package");
                assert_eq!(environment, "freebsd");
                assert_eq!(envs, available_environments);
                assert!(envs.contains(&"macos".to_string()));
                assert!(envs.contains(&"linux".to_string()));
                assert!(envs.contains(&"windows".to_string()));
                assert_eq!(package_file, PathBuf::from("/packages/test-package.yml"));
            }
            _ => panic!("Expected EnvironmentNotFound error"),
        }
    }

    #[test]
    fn test_no_check_command_error_shows_alternatives() {
        let other_envs_with_check = vec!["linux".to_string(), "windows".to_string()];

        let error = PackageError::NoCheckCommand {
            package_name: "test-package".to_string(),
            environment: "macos".to_string(),
            package_file: PathBuf::from("/packages/test-package.yml"),
            other_envs_with_check: other_envs_with_check.clone(),
        };

        // Test error message
        let error_message = error.to_string();
        assert!(error_message.contains("macos"));
        assert!(error_message.contains("test-package"));

        // Test that alternative environments are available for suggestions
        match error {
            PackageError::NoCheckCommand {
                package_name,
                environment,
                package_file,
                other_envs_with_check: envs,
            } => {
                assert_eq!(package_name, "test-package");
                assert_eq!(environment, "macos");
                assert_eq!(package_file, PathBuf::from("/packages/test-package.yml"));
                assert_eq!(envs, other_envs_with_check);
                assert!(envs.contains(&"linux".to_string()));
                assert!(envs.contains(&"windows".to_string()));
            }
            _ => panic!("Expected NoCheckCommand error"),
        }
    }

    #[test]
    fn test_parse_error_contains_file_metadata() {
        use crate::package::port::PackageParseError;

        // Create a realistic parse error
        let parse_error = PackageParseError::new(
            PathBuf::from("/packages/broken.yml"),
            crate::package::port::PackageParseKind::Yaml {
                cause: crate::yaml::parse::<serde_json::Value>("invalid: yaml: [unclosed")
                    .unwrap_err(),
            },
        );

        let error = PackageError::ParseError {
            name: "broken-package".to_string(),
            packages_path: PathBuf::from("/packages"),
            failed_file: PathBuf::from("/packages/broken.yml"),
            cause: parse_error,
        };

        // Test that file context is available
        match error {
            PackageError::ParseError {
                name,
                packages_path,
                failed_file,
                cause: source,
            } => {
                assert_eq!(name, "broken-package");
                assert_eq!(packages_path, PathBuf::from("/packages"));
                assert_eq!(failed_file, PathBuf::from("/packages/broken.yml"));

                // Verify the parse error is preserved
                assert!(
                    matches!(
                        source.kind(),
                        crate::package::port::PackageParseKind::Yaml { .. }
                    ),
                    "expected a YAML parse failure, got: {source:?}"
                );
                assert_eq!(source.package_path(), PathBuf::from("/packages/broken.yml"));
            }
            _ => panic!("Expected ParseError"),
        }
    }

    #[test]
    fn test_error_context_can_be_extracted_for_debugging() {
        let error = PackageError::PackageNotFound {
            name: "debug-package".to_string(),
            packages_path: PathBuf::from("/debug/packages"),
            files_examined: 42,
            search_patterns: vec!["debug-package.yml".to_string()],
            declared_by: Vec::new(),
        };

        // Demonstrate how to extract context for debugging/logging
        let debug_info = match &error {
            PackageError::PackageNotFound {
                name,
                packages_path,
                files_examined,
                search_patterns,
                ..
            } => {
                format!(
                    "Package '{}' not found in '{}' after examining {} files with patterns: {:?}",
                    name,
                    packages_path.display(),
                    files_examined,
                    search_patterns
                )
            }
            _ => panic!("Expected PackageNotFound error"),
        };

        assert!(debug_info.contains("debug-package"));
        assert!(debug_info.contains("42 files"));
        assert!(debug_info.contains("debug-package.yml"));
    }

    #[test]
    fn test_error_debug_output_includes_all_context() {
        let error = PackageError::MultiplePackagesFound {
            name: "test-multi".to_string(),
            packages_path: PathBuf::from("/test"),
            conflicting_paths: vec![
                PathBuf::from("/test/test-multi.yml"),
                PathBuf::from("/test/test-multi.yaml"),
            ],
            files_examined: 5,
            search_patterns: vec!["test-multi.yml".to_string(), "test-multi.yaml".to_string()],
        };

        let debug_output = format!("{error:?}");

        // Verify that all context fields appear in debug output
        assert!(debug_output.contains("test-multi"));
        assert!(debug_output.contains("files_examined: 5"));
        assert!(debug_output.contains("search_patterns"));
        assert!(debug_output.contains("conflicting_paths"));
    }
}

#[cfg(test)]
mod spec_name_tests {
    use super::{
        DotfileEntry, ScopedEntry, TargetCollision, is_valid_spec_name, spec_name_from_file_name,
    };

    // Dots inside a name are ordinary: a versioned package is a common spec.
    #[test]
    fn the_name_rule_admits_dotted_and_unicode_names() {
        for name in [
            "neovim",
            "python3.11",
            "a..b",
            "my-tool_2",
            "\u{fc}nicode",
            "node@20",
            "python@3.11",
            "g++",
        ] {
            assert!(is_valid_spec_name(name), "{name} must be accepted");
        }
    }

    // `.` and `..` would put a copy directory at or above the package directory,
    // and a hidden name is not a package anyone asked for. Everything else here
    // is a character that is not in the rule, the four Hangul fillers included.
    #[test]
    fn the_name_rule_refuses_leading_dots_and_other_characters() {
        for name in [
            "",
            ".",
            "..",
            "...",
            ".hidden",
            "my tool",
            "a/b",
            "a\\b",
            "a:b",
            "a\tb",
            "a\nb",
            "a\0b",
            "a\u{7f}b",
            "a#b",
            "a\u{115f}",
            "a\u{1160}",
            "\u{3164}",
            "git\u{ffa0}",
        ] {
            assert!(!is_valid_spec_name(name), "{name:?} must be refused");
        }
    }

    // A copy directory is named after its package, and enumeration asks only for
    // a file name, so a directory `foo.yml` beside the specs would list as `foo`.
    #[test]
    fn the_name_rule_refuses_a_spec_extension_or_trailing_dot() {
        for name in ["foo.yml", "foo.yaml", "Foo.YML", "foo.YaMl", "foo."] {
            assert!(!is_valid_spec_name(name), "{name:?} must be refused");
        }
        assert!(is_valid_spec_name("foo.ymlx"));
    }

    // Every place that decides whether two files are one package now asks this
    // one function, so these cases are the contract the loader, the push guard
    // and the dotfile-source lookup all share.
    #[test]
    fn capitalization_and_extension_are_both_invisible() {
        let one = Some("neovim".to_string());

        assert_eq!(spec_name_from_file_name("neovim.yml"), one);
        assert_eq!(spec_name_from_file_name("Neovim.yml"), one);
        assert_eq!(spec_name_from_file_name("NEOVIM.YML"), one);
        assert_eq!(spec_name_from_file_name("neovim.yaml"), one);
        assert_eq!(spec_name_from_file_name("Neovim.YAML"), one);
    }

    // Matching the loader, which admits any Unicode alphanumeric in a name, so
    // an ASCII-only fold would call these two separate packages.
    #[test]
    fn the_stem_folds_beyond_ascii() {
        assert_eq!(
            spec_name_from_file_name("\u{dc}nicode.yml"),
            spec_name_from_file_name("\u{fc}nicode.yml")
        );
    }

    // A dotfile source sitting beside a spec must not be read as one, or every
    // `starship/starship.toml` would claim a package of its own.
    #[test]
    fn only_a_yaml_extension_names_a_spec() {
        assert_eq!(spec_name_from_file_name("neovim.toml"), None);
        assert_eq!(spec_name_from_file_name("neovim.yml.bak"), None);
        assert_eq!(spec_name_from_file_name("neovim"), None);
        assert_eq!(spec_name_from_file_name(""), None);
    }

    // A leading dot is the whole file name, not an empty stem with an
    // extension, so `.yml` is a hidden file rather than a package named "".
    // `Path::extension` says the same, and the push guard would otherwise
    // group every hidden YAML file in a directory as one colliding package.
    #[test]
    fn a_dotfile_named_for_the_extension_is_not_a_spec() {
        assert_eq!(spec_name_from_file_name(".yml"), None);
        assert_eq!(spec_name_from_file_name(".yaml"), None);
    }

    // A collision names each entry's environment as a name, so a U+200B or a line
    // feed in one shows escaped where the run's own lines show it escaped.
    #[test]
    fn a_collision_names_each_environment_as_a_name() {
        let entry = DotfileEntry::new("rc", "~/x");
        let collision = TargetCollision {
            target: crate::fs::target::repository_path(std::path::Path::new("/h/x")),
            members: vec![
                ScopedEntry::environment("w\u{200B}o\nrk", 0, &entry),
                ScopedEntry::environment("w\u{200B}o\nrk", 1, &entry),
            ],
        };

        let message = crate::parts::Message::from(collision.describe());

        assert_eq!(
            crate::parts::values_of(&message),
            ["w\u{200B}o\nrk", "w\u{200B}o\nrk", "/h/x"]
        );
        assert_eq!(
            message.to_string(),
            "environments.w\u{200B}o\nrk.dotfiles[0] and environments.w\u{200B}o\nrk.dotfiles[1] \
             both deploy to '/h/x'"
        );
    }
}
