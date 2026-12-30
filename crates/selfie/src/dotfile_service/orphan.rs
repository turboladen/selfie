//! Deploy-state records whose target no entry deploys to any more.
//!
//! selfie never deletes or changes an orphaned file. It reports one that is
//! still there, and a run that writes drops the record of one that is gone.

use crate::config::SelfieConfig;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::{
    fs::{
        filesystem::{AbsentReason, DirectoryState, FileSystem},
        target::{HomeDir, TargetRejection, deploy_target},
    },
    package::{Package, event::EventSender},
    parts::{Composed, Message, Parts},
};

use super::state::{DeployEntry, DeployState};
use crate::package::collect::{
    Collected,
    warning::{CollectionRefusal, DeployWarning},
};

/// Why the targets the collected packages produce may not be all of them, so
/// that a record missing from them may still belong to an entry.
#[derive(Clone)]
pub(crate) enum Shortfall {
    /// Collection refused something, and this is the first thing it refused.
    Refused(CollectionRefusal),
    /// A dotfiles/ spec of this name was left unused because packages/ claims
    /// the name.
    SetAside(String),
    /// A configured dotfiles directory is not there.
    AbsentDotfilesDirectory,
    /// A package was refused whole, so its entries were never read.
    RefusedPackage(String),
    /// A `~` target could not be resolved, for this reason: there is no usable
    /// home directory.
    NoHome(Message),
    /// No collected package deploys anything in this environment.
    NothingProduced,
}

crate::parts::display_from_parts!(Shortfall);

impl Composed for Shortfall {
    fn parts(&self) -> Parts<'_> {
        let parts = Parts::new();
        match self {
            Self::Refused(CollectionRefusal::UnloadableSpec { error, .. }) => parts
                .text("spec '")
                .path(error.package_path())
                .text("' could not be loaded"),
            Self::Refused(CollectionRefusal::AmbiguousName { name, .. }) => parts
                .text("several spec files claim the name '")
                .name(name.as_str())
                .text("'"),
            Self::Refused(CollectionRefusal::UnreadableDotfilesDirectory(_)) => {
                parts.text("the dotfiles directory could not be read")
            }
            Self::SetAside(name) => parts
                .text("dotfiles/ spec '")
                .name(name.as_str())
                .text("' is unused because packages/ claims its name"),
            Self::AbsentDotfilesDirectory => parts.text("the dotfiles directory is not there"),
            Self::RefusedPackage(name) => parts
                .text("package '")
                .name(name.as_str())
                .text("' was refused"),
            Self::NoHome(cause) => parts
                .text("a '~/' target cannot be expanded (")
                .append(cause.parts())
                .text(")"),
            Self::NothingProduced => parts.text("no package deploys a dotfile in this environment"),
        }
    }
}

/// What `collected` knows to be missing from its packages, or `None` if it
/// holds every spec there is.
pub(super) fn shortfall(collected: &Collected) -> Option<Shortfall> {
    if let Some(refusal) = collected.refusals().next() {
        Some(Shortfall::Refused(refusal.clone()))
    } else if let Some(name) = collected.set_aside.first() {
        Some(Shortfall::SetAside(name.clone()))
    } else if collected
        .warnings()
        .any(|warning| matches!(warning, DeployWarning::AbsentDotfilesDirectory { .. }))
    {
        Some(Shortfall::AbsentDotfilesDirectory)
    } else {
        None
    }
}

/// Every package collection found, whatever the command covers, and what it
/// knows to be missing from them. Orphans are judged against all of them.
pub(super) struct Catalog<'a> {
    pub(super) packages: &'a [Package],
    pub(super) shortfall: Option<Shortfall>,
}

/// Every target the collected packages deploy to in one environment, with the
/// spec names of the packages that name it, and whether that is all of them.
struct Survey {
    produced: BTreeMap<String, BTreeSet<Option<String>>>,
    shortfall: Option<Shortfall>,
}

impl Survey {
    /// Survey `packages` for `environment`. `collection` is what collecting them
    /// already knows to be missing.
    fn of<H: HomeDir + ?Sized>(
        home: &H,
        packages: &[Package],
        environment: &str,
        collection: Option<Shortfall>,
    ) -> Self {
        let mut shortfall = collection;
        let mut produced: BTreeMap<String, BTreeSet<Option<String>>> = BTreeMap::new();
        for package in packages {
            // A package refused whole may hold entries that were never read, as
            // when a misspelled key swallows its `dotfiles` list.
            if package.spec_refusal(environment).is_some() {
                shortfall
                    .get_or_insert_with(|| Shortfall::RefusedPackage(package.name().to_string()));
                continue;
            }
            // Every entry, refused or secret-bearing alike: each still names a
            // target the user means selfie to manage.
            for scoped in package.effective_dotfiles(home, Some(environment)) {
                match deploy_target(home, scoped.entry.target().as_written()) {
                    Ok(target) => {
                        produced
                            .entry(target.state_key())
                            .or_default()
                            .insert(package.spec_name());
                    }
                    // This entry's target may be the one a record names, and
                    // nothing here can say which.
                    Err(TargetRejection::NoHome(cause)) => {
                        shortfall.get_or_insert(Shortfall::NoHome(cause));
                    }
                    // The target rule refuses this form, so no deploy recorded it.
                    Err(_) => {}
                }
            }
        }
        // An empty or mistyped package directory collects no package and refuses
        // nothing. Judged by it, every record would be orphaned and every gone
        // one dropped.
        if produced.is_empty() {
            shortfall.get_or_insert(Shortfall::NothingProduced);
        }
        Self {
            produced,
            shortfall,
        }
    }

    /// Records in `state` no entry produces, belonging to one of `owners` when
    /// they are given, sorted by target.
    fn unproduced<'s>(
        &self,
        state: &'s DeployState,
        owners: Option<&[String]>,
    ) -> Vec<(&'s str, &'s DeployEntry)> {
        let mut found: Vec<_> = state
            .entries()
            .iter()
            .filter(|(target, _)| !self.produced.contains_key(target.as_str()))
            // A relative key names no one file: resolved here, it would be
            // resolved against the working directory.
            .filter(|(target, _)| Path::new(target.as_str()).is_absolute())
            .filter(|(_, entry)| {
                owners.is_none_or(|owners| {
                    owners
                        .iter()
                        .any(|owner| entry.package() == Some(owner.as_str()))
                })
            })
            .map(|(target, entry)| (target.as_str(), entry))
            .collect();
        found.sort_by_key(|(target, _)| *target);
        found
    }

    /// Records in `state` whose package does not produce their target while
    /// exactly one package does, paired with that package's spec name. Limited
    /// to the targets of `only` when it is given.
    fn attributions(&self, state: &DeployState, only: Option<&[String]>) -> Vec<(String, String)> {
        let mut found: Vec<(String, String)> = state
            .entries()
            .iter()
            .filter_map(|(target, entry)| {
                let owners = self.produced.get(target)?;
                if owners
                    .iter()
                    .any(|owner| owner.as_deref() == entry.package())
                {
                    return None;
                }
                // A target two packages name could be either's, so it is left
                // as recorded rather than guessed.
                let (1, Some(Some(name))) = (owners.len(), owners.first()) else {
                    return None;
                };
                only.is_none_or(|only| only.contains(name))
                    .then(|| (target.clone(), name.clone()))
            })
            .collect();
        found.sort();
        found
    }

    /// Every produced target as the file system resolves it, for telling one
    /// file under two spellings apart from two files.
    fn resolved<F: FileSystem>(&self, filesystem: &F) -> BTreeSet<PathBuf> {
        self.produced
            .keys()
            .filter_map(|target| resolved_for_comparison(filesystem, target))
            .collect()
    }
}

/// What checking for orphans found and would change.
#[derive(Default)]
pub(super) struct Findings {
    /// How many orphans were reported, their files still there.
    pub(super) reported: usize,
    /// Orphans whose file is gone, whose records a run that writes drops.
    pub(super) gone: Vec<String>,
    /// Records to attribute, as `(target, package)`.
    pub(super) attributions: Vec<(String, String)>,
    /// Records left unjudged because something kept the check from seeing
    /// every entry. Zero when a check of every package found nothing deployable
    /// to judge against.
    pub(super) unjudged: usize,
}

impl Findings {
    /// Apply the drops and attributions to `state`. Returns whether it changed.
    pub(super) fn settle(&self, state: &mut DeployState) -> bool {
        let mut changed = false;
        for target in &self.gone {
            changed |= state.remove(target);
        }
        for (target, package) in &self.attributions {
            changed |= state.attribute(target, package);
        }
        changed
    }
}

/// Check `state` for orphans against every package in `catalog`, reporting each
/// one whose file is still there and, when the catalog may be short, warning
/// once instead.
///
/// `owners` limits the check to the records of the packages with those spec
/// names, for a run over those alone. Sends nothing when there is nothing to say,
/// and changes nothing: the caller decides whether to [`settle`](Findings::settle).
pub(super) async fn check<F: FileSystem>(
    filesystem: &F,
    catalog: Catalog<'_>,
    config: &SelfieConfig,
    state: &DeployState,
    owners: Option<&[String]>,
    sender: &EventSender,
) -> Findings {
    let survey = &Survey::of(
        filesystem,
        catalog.packages,
        config.environment(),
        catalog.shortfall,
    );
    let unproduced = survey.unproduced(state, owners);

    if let Some(shortfall) = &survey.shortfall {
        // Said only when some record is in question: with every record accounted
        // for, a short survey changes no answer.
        if !unproduced.is_empty() {
            sender
                .send_warning(shortfall_warning(shortfall, unproduced.len()))
                .await;
        }
        // With nothing deployable in this environment a run over every package has
        // nothing to judge by. A run for named packages found them, so a record of
        // theirs is one it could not judge, as after every other shortfall.
        let unjudged = match shortfall {
            Shortfall::NothingProduced if owners.is_none() => 0,
            _ => unproduced.len(),
        };
        return Findings {
            unjudged,
            ..Findings::default()
        };
    }

    let mut findings = Findings {
        attributions: survey.attributions(state, owners),
        ..Findings::default()
    };
    // The produced targets are resolved only once some orphan is still there to
    // report.
    let mut resolved: Option<BTreeSet<PathBuf>> = None;
    for (target, entry) in unproduced {
        let path = Path::new(target);
        if is_gone(filesystem, path) {
            findings.gone.push(target.to_string());
            continue;
        }
        // The same file under another spelling, such as a case-only rename on a
        // case-insensitive volume or a path through a symlinked directory, is
        // still deployed. Resolving here only silences a report: the record is
        // kept, and nothing is written or dropped by what this finds.
        let still_deployed = resolved_for_comparison(filesystem, target).is_some_and(|canonical| {
            resolved
                .get_or_insert_with(|| survey.resolved(filesystem))
                .contains(&canonical)
        });
        if !still_deployed {
            sender
                .send_dotfile_orphaned(&entry.event_source(config), target, entry.package())
                .await;
            findings.reported += 1;
        }
    }
    findings
}

/// `target` with every link and `.`/`..` resolved, or `None` if it cannot be.
// The port allows resolving a deploy target only to compare where it is, because a
// writer handed the result writes through the links it resolved. The result is
// compared and dropped: nothing written, read or removed may take its path from here.
fn resolved_for_comparison<F: FileSystem>(filesystem: &F, target: &str) -> Option<PathBuf> {
    filesystem.canonicalize(Path::new(target)).ok()
}

/// The warning for a check skipped because `shortfall` leaves `count` records
/// in question.
fn shortfall_warning(shortfall: &Shortfall, count: usize) -> Message {
    let skipped = Parts::new()
        .text("Not checking ")
        .word(count)
        .text(" deployed target(s) for orphans: ")
        .append(shortfall.parts());
    match shortfall {
        Shortfall::NothingProduced => skipped.text(
            ". If package_directory points at the wrong directory, correct it; otherwise remove \
             the files you no longer need yourself",
        ),
        _ => skipped.text(", so selfie cannot tell whether an entry still deploys to them"),
    }
    .into()
}

/// Whether nothing is at `target`.
// Only an empty path is gone. A path below a non-directory or a dangling link is
// what a link into an unmounted volume looks like, so it counts as present and
// keeps its record. Dropping a record by mistake costs little: an untracked
// target whose content differs is a conflict, never overwritten.
fn is_gone<F: FileSystem>(filesystem: &F, target: &Path) -> bool {
    matches!(
        filesystem.directory_state(target),
        DirectoryState::Absent(AbsentReason::Empty)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::event::BaseKind;

    // Each reason an orphan check is skipped, in the warning it is sent in, whole.
    #[test]
    fn a_skipped_orphan_check_is_worded_whole() {
        let warning = |shortfall: Shortfall| shortfall_warning(&shortfall, 2).to_string();
        let skipped = |why: &str| {
            format!(
                "Not checking 2 deployed target(s) for orphans: {why}, so selfie cannot tell \
                 whether an entry still deploys to them"
            )
        };

        assert_eq!(
            warning(Shortfall::Refused(CollectionRefusal::UnloadableSpec {
                error: crate::package::port::PackageParseError::new(
                    "/p/my broken.yml",
                    crate::package::port::PackageParseKind::Unreadable(
                        crate::package::port::UnreadableSpecFile::CannotCreateIn {
                            directory: "/packages".into(),
                            cause: std::sync::Arc::new(std::io::Error::from(
                                std::io::ErrorKind::PermissionDenied
                            )),
                        }
                    ),
                ),
                base: BaseKind::PackageDirectory,
            })),
            skipped("spec '/p/my broken.yml' could not be loaded")
        );
        assert_eq!(
            warning(Shortfall::Refused(CollectionRefusal::AmbiguousName {
                name: "nv".to_string(),
                paths: vec!["/p/nv.yaml".into(), "/p/nv.yml".into()],
                base: BaseKind::PackageDirectory,
            })),
            skipped("several spec files claim the name 'nv'")
        );
        assert_eq!(
            warning(Shortfall::SetAside("bat".to_string())),
            skipped("dotfiles/ spec 'bat' is unused because packages/ claims its name")
        );
        assert_eq!(
            warning(Shortfall::AbsentDotfilesDirectory),
            skipped("the dotfiles directory is not there")
        );
        assert_eq!(
            warning(Shortfall::RefusedPackage("my tool".to_string())),
            skipped("package 'my tool' was refused")
        );
        assert_eq!(
            warning(Shortfall::NoHome(
                Parts::new().text("Home directory not found").into()
            )),
            skipped("a '~/' target cannot be expanded (Home directory not found)")
        );
        assert_eq!(
            warning(Shortfall::NothingProduced),
            "Not checking 2 deployed target(s) for orphans: no package deploys a dotfile in this \
             environment. If package_directory points at the wrong directory, correct it; \
             otherwise remove the files you no longer need yourself"
        );
    }

    // An unloadable spec's path is a path part, and a set-aside spec's and a
    // refused package's names are name parts.
    #[test]
    fn a_skipped_orphan_check_names_its_values_as_parts() {
        let values =
            |shortfall: Shortfall| crate::parts::values_of(&shortfall_warning(&shortfall, 1));

        assert_eq!(
            values(Shortfall::Refused(CollectionRefusal::UnloadableSpec {
                error: crate::package::port::PackageParseError::new(
                    "/p/b\u{200B}roken.yml",
                    crate::package::port::PackageParseKind::Unreadable(
                        crate::package::port::UnreadableSpecFile::CannotCreateIn {
                            directory: "/packages".into(),
                            cause: std::sync::Arc::new(std::io::Error::from(
                                std::io::ErrorKind::PermissionDenied
                            )),
                        }
                    ),
                ),
                base: BaseKind::PackageDirectory,
            })),
            ["/p/b\u{200B}roken.yml"]
        );
        assert_eq!(
            values(Shortfall::RefusedPackage("t\u{200B}ool".to_string())),
            ["t\u{200B}ool"]
        );
        assert_eq!(
            values(Shortfall::SetAside("b\u{200B}at".to_string())),
            ["b\u{200B}at"]
        );
    }
}
