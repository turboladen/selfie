//! What `dotfiles drift` and `sync status` say about running `selfie dotfiles deploy`.

use selfie::{
    dotfile_service::DeployStateWarning,
    package::event::{PackageEvent, Warning},
};

use crate::received::deploy_command;
use crate::terminal_text::{Command, Shown, lit, noted, shown};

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
/// then to deploy that spec alone.
pub(crate) fn deploy_advice(found: ForDeploy, name: Option<&str>) -> Vec<Shown> {
    let deploy = match name {
        None => DeployCommand::All,
        // A name no shell word can carry has no command to suggest.
        Some(name) => match deploy_command(name) {
            Some(command) => DeployCommand::Spec(command),
            None => return Vec::new(),
        },
    };
    let write = match (found.new > 0, found.drifted > 0) {
        (true, true) => Some(shown!(
            "Run {} to deploy the new ones and redeploy the drifted ones; it asks \
             before it overwrites a file you changed.",
            deploy.quoted()
        )),
        (true, false) => Some(shown!("Run {} to deploy them.", deploy.quoted())),
        (false, true) => Some(shown!(
            "Run {} to redeploy; it asks before it overwrites a file you changed.",
            deploy.quoted()
        )),
        (false, false) => None,
    };
    let record = (found.matches_not_recorded > 0).then(|| {
        shown!(
            "{} records the ones that match, without changing those files.",
            deploy.quoted()
        )
    });
    write
        .into_iter()
        .chain(record)
        .map(|advice| deploy.noted(advice))
        .collect()
}

/// The deploy an advice names.
enum DeployCommand {
    All,
    /// A deploy of one spec.
    Spec(Command),
}

impl DeployCommand {
    /// The command set off from the sentence around it.
    // A spec's name can hold single quotes of its own once it is quoted for a
    // shell, so a command naming one stands between backticks.
    fn quoted(&self) -> Shown {
        match self {
            Self::All => lit!("'selfie dotfiles deploy'").into(),
            Self::Spec(command) => shown!("`{}`", command),
        }
    }

    /// `advice`, which holds this command, followed by the command's note if it
    /// has one.
    fn noted(&self, advice: Shown) -> Shown {
        match self {
            Self::All => advice,
            Self::Spec(command) => noted(advice, command),
        }
    }
}
