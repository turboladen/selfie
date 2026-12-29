//! What `dotfiles drift` and `sync status` say about running `selfie dotfiles deploy`.

use selfie::{
    dotfile_service::DeployStateWarning,
    package::event::{PackageEvent, Warning},
};

use crate::terminal_text::{Literal, lit};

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
pub(crate) fn deploy_advice(found: ForDeploy) -> impl Iterator<Item = Literal> {
    let write = match (found.new > 0, found.drifted > 0) {
        (true, true) => Some(lit!(
            "Run 'selfie dotfiles deploy' to deploy the new ones and redeploy the drifted ones; it asks \
             before it overwrites a file you changed."
        )),
        (true, false) => Some(lit!("Run 'selfie dotfiles deploy' to deploy them.")),
        (false, true) => Some(lit!(
            "Run 'selfie dotfiles deploy' to redeploy; it asks before it overwrites a file you changed."
        )),
        (false, false) => None,
    };
    let record = (found.matches_not_recorded > 0).then_some(lit!(
        "'selfie dotfiles deploy' records the ones that match, without changing those files."
    ));
    write.into_iter().chain(record)
}
