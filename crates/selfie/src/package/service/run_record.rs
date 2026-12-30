//! What an install run knows about each package it covers.

use std::collections::HashMap;

use indexmap::IndexMap;

use crate::package::event::{NotDeployedReason, Settled};

/// Every package an install run came to know of, with the strongest thing it
/// learned about each, and the latest of two as strong.
///
/// The caller of an install owns it and the install fills it in as it goes, so it
/// is complete however the install ends.
// Keyed by the name in lower case, as lookup compares names, so that however a
// spec spells one package it is one entry. The name beside it is the one shown.
#[derive(Debug, Default)]
pub(crate) struct RunRecord {
    packages: IndexMap<String, (String, Known)>,
    /// The package whose failure stopped each one that failed or was not tried,
    /// which can be itself. Keyed as `packages` is.
    failures: HashMap<String, String>,
    /// Whether the run read a spec that made no package part of it.
    read_another_spec: bool,
}

/// What a run knows about one package.
#[derive(Debug)]
enum Known {
    /// It is part of the run.
    Covered,
    /// It has no check command, so a run over every package leaves it out.
    NoCheckCommand,
    /// Its check gave no answer, so a run over every package leaves it out.
    NoCheckAnswer,
    /// It failed, or was not tried because one it needs failed. No check has to have
    /// answered for it.
    NotInstalled,
    /// Its check found it missing.
    FoundMissing,
    /// Its check found it installed, and its turn to settle has not come.
    FoundInstalled,
    /// It is installed.
    Settled(Settled),
}

impl Known {
    /// How strong the observation is. One replaces another that is not stronger.
    fn strength(&self) -> u8 {
        match self {
            Known::Covered => 0,
            Known::NoCheckCommand | Known::NoCheckAnswer => 1,
            // Weaker than a check's answer, because a package can fail when its check
            // gives none, and an earlier check that found it installed still holds.
            Known::NotInstalled => 2,
            // As strong as each other, since a check run again for a later graph can
            // answer otherwise, and its answer is the one that holds.
            Known::FoundMissing | Known::FoundInstalled => 3,
            Known::Settled(_) => 4,
        }
    }

    /// Why the package's dotfiles are not deployed, or `None` when they are.
    fn left_out(&self) -> Option<NotDeployedReason> {
        match self {
            Known::Covered | Known::NotInstalled | Known::FoundMissing => {
                Some(NotDeployedReason::NotInstalled)
            }
            Known::NoCheckCommand => Some(NotDeployedReason::NoCheckCommand),
            Known::NoCheckAnswer => Some(NotDeployedReason::NoCheckAnswer),
            Known::FoundInstalled | Known::Settled(_) => None,
        }
    }
}

/// Which packages a deploy after an install covers.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Coverage {
    /// The packages that ended the run installed.
    pub(crate) installed: Vec<String>,
    /// Every other package of the run, by reason and then by name.
    pub(crate) left_out: Vec<(String, NotDeployedReason)>,
}

impl RunRecord {
    /// Record that `name` is part of the run.
    pub(super) fn covered(&mut self, name: &str) {
        self.observe(name, Known::Covered);
    }

    /// Record that `name` has no check command.
    pub(super) fn no_check_command(&mut self, name: &str) {
        self.observe(name, Known::NoCheckCommand);
    }

    /// Record that the check of `name` gave no answer.
    pub(super) fn no_check_answer(&mut self, name: &str) {
        self.observe(name, Known::NoCheckAnswer);
    }

    /// Record that `name` was not installed because `failed`, which can be `name`
    /// itself, failed. What a check answered for `name` still stands.
    pub(super) fn not_installed(&mut self, name: &str, failed: &str) {
        self.failures
            .insert(name.to_lowercase(), failed.to_string());
        self.observe(name, Known::NotInstalled);
    }

    /// Record that a check found `name` missing.
    pub(super) fn found_missing(&mut self, name: &str) {
        self.observe(name, Known::FoundMissing);
    }

    /// Record that a check found `name` installed ahead of its turn to settle.
    pub(super) fn found_installed(&mut self, name: &str) {
        self.observe(name, Known::FoundInstalled);
    }

    /// Record how `name` settled.
    pub(super) fn settled(&mut self, name: &str, how: Settled) {
        self.observe(name, Known::Settled(how));
    }

    /// How `name` settled, or `None` when it has not.
    pub(super) fn how_settled(&self, name: &str) -> Option<Settled> {
        match self.known(name) {
            Some(Known::Settled(how)) => Some(*how),
            _ => None,
        }
    }

    /// The package whose failure left `name` not installed, or `None` when nothing
    /// did.
    pub(super) fn failure_behind(&self, name: &str) -> Option<&str> {
        self.failures.get(&name.to_lowercase()).map(String::as_str)
    }

    /// Whether the run learned if `name` is installed, or reported that it failed or
    /// was not tried.
    pub(super) fn is_answered(&self, name: &str) -> bool {
        self.known(name)
            .is_some_and(|known| known.strength() > Known::NoCheckAnswer.strength())
    }

    /// Record that the run read a spec, for a run that may cover no package.
    pub(super) fn read_a_spec(&mut self) {
        self.read_another_spec = true;
    }

    /// Whether the run read any spec.
    pub(crate) fn has_read_a_spec(&self) -> bool {
        self.read_another_spec || !self.packages.is_empty()
    }

    /// The packages a deploy after the run covers, and those it leaves out.
    pub(crate) fn into_coverage(self) -> Coverage {
        let mut coverage = Coverage {
            installed: Vec::new(),
            left_out: Vec::new(),
        };
        for (package_name, known) in self.packages.into_values() {
            match known.left_out() {
                None => coverage.installed.push(package_name),
                Some(reason) => coverage.left_out.push((package_name, reason)),
            }
        }
        coverage
            .left_out
            .sort_by_cached_key(|(name, reason)| (*reason, name.to_lowercase()));
        coverage
    }

    fn known(&self, name: &str) -> Option<&Known> {
        self.packages
            .get(&name.to_lowercase())
            .map(|(_, known)| known)
    }

    /// Keep `known` for `name` unless something stronger is held.
    fn observe(&mut self, name: &str, known: Known) {
        if self
            .known(name)
            .is_none_or(|held| known.strength() >= held.strength())
        {
            self.packages
                .insert(name.to_lowercase(), (name.to_string(), known));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // One observation, as the run makes it.
    type Observe = fn(&mut RunRecord, &str);

    const COVERED: Observe = RunRecord::covered;
    const NO_COMMAND: Observe = RunRecord::no_check_command;
    const NO_ANSWER: Observe = RunRecord::no_check_answer;
    const FAILED: Observe = |record, name| record.not_installed(name, name);
    const MISSING: Observe = RunRecord::found_missing;
    const FOUND: Observe = RunRecord::found_installed;
    const SETTLED: Observe = |record, name| record.settled(name, Settled::Installed);

    fn coverage(record: RunRecord) -> (Vec<String>, Vec<(String, NotDeployedReason)>) {
        let Coverage {
            installed,
            left_out,
        } = record.into_coverage();
        (installed, left_out)
    }

    // Each observation alone, weakest first, and what a deploy makes of it. Of any
    // two, the stronger decides, whichever came first and however each spelled the
    // name. Two checks that answered are as strong, so the later decides.
    #[test]
    fn the_stronger_observation_decides_in_either_order() {
        use NotDeployedReason::{NoCheckAnswer, NoCheckCommand, NotInstalled};
        let chains: [[(Observe, Option<NotDeployedReason>); 5]; 2] =
            [(MISSING, Some(NotInstalled)), (FOUND, None)].map(|answered| {
                [
                    (COVERED, Some(NotInstalled)),
                    (NO_COMMAND, Some(NoCheckCommand)),
                    (FAILED, Some(NotInstalled)),
                    answered,
                    (SETTLED, None),
                ]
            });
        let decided = |observations: &[(Observe, &str)]| {
            let mut record = RunRecord::default();
            for (observe, name) in observations {
                observe(&mut record, name);
            }
            let (installed, left_out) = coverage(record);
            assert_eq!(installed.len() + left_out.len(), 1);
            left_out.first().map(|(_, reason)| *reason)
        };

        for weakest_first in chains {
            for (rank, (weaker, alone)) in weakest_first.iter().enumerate() {
                assert_eq!(decided(&[(*weaker, "lib")]), *alone, "{rank}");
                for (stronger, wins) in &weakest_first[rank + 1..] {
                    for other in ["lib", "Lib"] {
                        assert_eq!(decided(&[(*weaker, "lib"), (*stronger, other)]), *wins);
                        assert_eq!(decided(&[(*stronger, "lib"), (*weaker, other)]), *wins);
                    }
                }
            }
        }
        assert_eq!(
            decided(&[(FOUND, "lib"), (MISSING, "Lib")]),
            Some(NotInstalled)
        );
        assert_eq!(decided(&[(MISSING, "lib"), (FOUND, "Lib")]), None);
        assert_eq!(decided(&[(NO_ANSWER, "lib")]), Some(NoCheckAnswer));
        assert_eq!(
            decided(&[(NO_ANSWER, "lib"), (FAILED, "lib")]),
            Some(NotInstalled)
        );
        assert_eq!(decided(&[(NO_ANSWER, "lib"), (FOUND, "lib")]), None);
    }

    // Each package goes by its latest stronger name, and the ones left out are
    // grouped by reason.
    #[test]
    fn coverage_groups_what_it_leaves_out() {
        let mut record = RunRecord::default();
        for name in ["app", "bad", "LIB", "mute", "worse"] {
            record.covered(name);
        }
        record.no_check_answer("mute");
        record.settled("lib", Settled::Installed);
        record.not_installed("bad", "bad");

        let (installed, left_out) = coverage(record);

        assert_eq!(installed, ["lib"]);
        assert_eq!(
            left_out,
            [
                ("app".to_string(), NotDeployedReason::NotInstalled),
                ("bad".to_string(), NotDeployedReason::NotInstalled),
                ("worse".to_string(), NotDeployedReason::NotInstalled),
                ("mute".to_string(), NotDeployedReason::NoCheckAnswer),
            ]
        );
    }

    // A failure is remembered whatever a check answered, before it or after, so a run
    // of every package does not try the package again.
    #[test]
    fn a_failure_is_remembered_beside_a_check_s_answer() {
        for answer in [FOUND, MISSING] {
            for failed_first in [true, false] {
                let mut record = RunRecord::default();
                if failed_first {
                    record.not_installed("lib", "dep");
                }
                answer(&mut record, "lib");
                assert_eq!(record.failure_behind("lib"), failed_first.then_some("dep"));
                record.not_installed("lib", "dep");
                assert_eq!(record.failure_behind("Lib"), Some("dep"));
            }
        }
    }

    // Only a settled package is dropped from a later graph: one merely found
    // installed still takes its turn.
    #[test]
    fn a_package_found_installed_has_not_settled() {
        let mut record = RunRecord::default();
        record.found_installed("lib");
        assert_eq!(record.how_settled("lib"), None);
        assert!(record.is_answered("lib"));

        record.settled("lib", Settled::Unconfirmed);
        assert_eq!(record.how_settled("lib"), Some(Settled::Unconfirmed));
        assert_eq!(record.how_settled("Lib"), Some(Settled::Unconfirmed));
    }
}
