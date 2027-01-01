//! What `dotfiles drift` and `sync status` say about running `selfie dotfiles deploy`.

use selfie::{
    dotfile_service::DeployStateWarning,
    package::event::{PackageEvent, Warning},
    parts::{GlobalOptions, SuggestedCommand},
};

use crate::received::{deploy_command, suggested};
use crate::terminal_text::{Shown, noted, shown};

/// Whether `event` reports a deploy state that makes `selfie dotfiles deploy` refuse to
/// run, so that advice to run it would be wrong.
pub(crate) fn stops_deploy(event: &PackageEvent) -> bool {
    matches!(
        event,
        PackageEvent::Warning {
            warning: Warning::DeployState(
                DeployStateWarning::ReadingPast(_)
                    | DeployStateWarning::DeployWouldStop(_)
                    | DeployStateWarning::NotThereYet {
                        cannot_create: Some(_),
                        ..
                    }
            ),
            ..
        }
    )
}

/// What a drift check counted that `selfie dotfiles deploy` acts on.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ForDeploy {
    /// Entries never deployed.
    pub(crate) new: usize,
    pub(crate) drifted: usize,
    /// Entries whose targets match with no record of a deploy.
    pub(crate) matches_not_recorded: usize,
}

/// The advice for what a check found, one sentence for what a deploy would write
/// and one for what it would only record. Empty when there is nothing to deploy.
///
/// `name` is the one spec the check covered, if it covered one, and the advice is
/// then to deploy that spec alone. The command repeats `options`.
pub(crate) fn deploy_advice(
    found: ForDeploy,
    name: Option<&str>,
    options: &GlobalOptions,
) -> Vec<Shown> {
    let command = match name {
        None => suggested(&SuggestedCommand::deploy_all(options)),
        // A name no shell word can carry has no command to suggest.
        Some(name) => match deploy_command(options, name) {
            Some(command) => command,
            None => return Vec::new(),
        },
    };
    // A name or an option's value can hold single quotes of its own once it is
    // quoted for a shell, so a command with either stands between backticks.
    let deploy = if name.is_none() && options.is_empty() {
        shown!("'{}'", command)
    } else {
        shown!("`{}`", command)
    };
    let write = match (found.new > 0, found.drifted > 0) {
        (true, true) => Some(shown!(
            "Run {} to deploy the new ones and redeploy the drifted ones; it asks \
             before it overwrites a file you changed.",
            deploy
        )),
        (true, false) => Some(shown!("Run {} to deploy them.", deploy)),
        (false, true) => Some(shown!(
            "Run {} to redeploy; it asks before it overwrites a file you changed.",
            deploy
        )),
        (false, false) => None,
    };
    let record = (found.matches_not_recorded > 0).then(|| {
        shown!(
            "{} records the ones that match, without changing those files.",
            deploy
        )
    });
    write
        .into_iter()
        .chain(record)
        .map(|advice| noted(advice, &command))
        .collect()
}
