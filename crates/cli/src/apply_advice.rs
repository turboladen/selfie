//! What `dotfiles drift` and `sync status` say about running `selfie apply`.

use selfie::{
    dotfile_service::DeployStateWarning,
    package::event::{ComposedWarning, PackageEvent},
};

use crate::terminal_text::{Literal, lit};

/// Whether `event` reports a deploy state that makes `selfie apply` refuse to
/// run, so that advice to run it would be wrong.
pub(crate) fn stops_apply(event: &PackageEvent) -> bool {
    matches!(
        event,
        PackageEvent::ComposedWarning {
            warning: ComposedWarning::DeployState(
                DeployStateWarning::ReadingPast(_)
                    | DeployStateWarning::NotThereYet {
                        cannot_create: Some(_),
                        ..
                    }
            ),
            ..
        }
    )
}

/// The advice for a check that found `new` entries never deployed and `drifted`
/// ones, or `None` when it found neither.
pub(crate) fn apply_advice(new: usize, drifted: usize) -> Option<Literal> {
    match (new > 0, drifted > 0) {
        (true, true) => Some(lit!(
            "Run 'selfie apply' to deploy the new ones and redeploy the drifted ones; it asks \
             before it overwrites a file you changed."
        )),
        (true, false) => Some(lit!("Run 'selfie apply' to deploy them.")),
        (false, true) => Some(lit!(
            "Run 'selfie apply' to redeploy; it asks before it overwrites a file you changed."
        )),
        (false, false) => None,
    }
}
