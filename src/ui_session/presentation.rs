//! Frontend-owned discovery and terminal hosting. Interaction state stays in the daemon.
use crate::control_plane::public_contracts::ui_session::{
    Blocking, InteractionKind, InteractionStage, UiAction,
};
use crate::ui_session::client::Wake;
use crate::{App, config::ProjectsConfig};
use std::process::ExitStatus;
use std::sync::mpsc;

#[derive(Default)]
pub struct Presentation {
    current: Option<LocalWork>,
}

struct LocalWork {
    interaction_id: String,
    progress: Progress,
}

enum Progress {
    New,
    Discovering(mpsc::Receiver<crate::project::Candidates>),
    ChoicesProvided,
    Hosting(mpsc::Receiver<Result<ExitStatus, String>>),
    Presented,
}

/// Whether this frontend presents a blocking interaction. Its owner's
/// interactions are its own to present, and a confirmation is any frontend's to
/// present: it needs nothing prepared by its owner, so the view the operator is
/// looking at may claim it — the sidebar presenting a question a one-shot
/// `radar act` opened, for instance. A project picker's choices are gathered
/// by its owner, so another frontend presenting one could never answer it.
fn presents(blocking: &Blocking, attachment_id: &str) -> bool {
    blocking.owner == attachment_id || blocking.kind == InteractionKind::Confirm
}

impl Presentation {
    pub fn poll(
        &mut self,
        app: &mut App,
        projects: &ProjectsConfig,
        detached: bool,
        wake: &Wake,
    ) -> bool {
        let Some(mirror) = app.session_mirror() else {
            return false;
        };
        let Some(blocking) = mirror
            .state
            .blocking
            .as_ref()
            .filter(|b| presents(b, &mirror.attachment_id))
        else {
            self.current = None;
            return false;
        };
        if self
            .current
            .as_ref()
            .is_none_or(|work| work.interaction_id != blocking.interaction_id)
        {
            self.current = Some(LocalWork {
                interaction_id: blocking.interaction_id.clone(),
                progress: Progress::New,
            });
        }
        let work = self.current.as_mut().expect("current interaction");
        match &work.progress {
            Progress::Discovering(rx) => {
                if let Ok(found) = rx.try_recv() {
                    app.submit_session(UiAction::ProvideChoices {
                        interaction_id: work.interaction_id.clone(),
                        choices: found
                            .directories
                            .into_iter()
                            .map(|p| p.to_string_lossy().into_owned())
                            .collect(),
                        note: found.note,
                    });
                    work.progress = Progress::ChoicesProvided;
                    return true;
                }
            }
            Progress::Hosting(rx) => {
                if let Ok(status) = rx.try_recv() {
                    app.submit_session(UiAction::PresentationFailed {
                        interaction_id: work.interaction_id.clone(),
                        message: match status {
                            Ok(status) => format!("popup closed before resolution ({status})"),
                            Err(error) => error,
                        },
                    });
                    work.progress = Progress::Presented;
                    return true;
                }
            }
            _ => {}
        }
        if blocking.stage == InteractionStage::Preparing && matches!(work.progress, Progress::New) {
            let projects = projects.clone();
            let wake = wake.clone();
            let (tx, rx) = mpsc::channel();
            work.progress = Progress::Discovering(rx);
            std::thread::spawn(move || {
                let base = projects
                    .base
                    .clone()
                    .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from))
                    .unwrap_or_default();
                let found = crate::project::candidates(projects.source.as_deref(), &base);
                let _ = tx.send(found);
                wake.notify();
            });
        }
        if blocking.stage == InteractionStage::AwaitingResult
            && matches!(work.progress, Progress::New | Progress::ChoicesProvided)
        {
            work.progress = Progress::Presented;
            if detached {
                let result = std::env::current_exe()
                    .map_err(|e| e.to_string())
                    .and_then(|exe| {
                        crate::workspace::presenter_command(
                            &exe.to_string_lossy(),
                            &work.interaction_id,
                        )
                        .ok_or_else(|| "workspace popup host is unavailable".to_string())
                    })
                    .and_then(|argv| {
                        std::process::Command::new(&argv[0])
                            .args(&argv[1..])
                            .spawn()
                            .map_err(|e| e.to_string())
                    });
                match result {
                    Ok(mut child) => {
                        let (tx, rx) = mpsc::channel();
                        work.progress = Progress::Hosting(rx);
                        let wake = wake.clone();
                        std::thread::spawn(move || {
                            let _ = tx.send(child.wait().map_err(|error| error.to_string()));
                            wake.notify();
                        });
                    }
                    Err(message) => {
                        app.submit_session(UiAction::PresentationFailed {
                            interaction_id: work.interaction_id.clone(),
                            message,
                        });
                    }
                }
            } else {
                app.submit_session(UiAction::ClaimPresentation {
                    interaction_id: work.interaction_id.clone(),
                });
            }
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane::public_contracts::ui_session::SharedCommand;

    fn blocking(owner: &str, kind: InteractionKind) -> Blocking {
        Blocking {
            interaction_id: "interaction".into(),
            command: SharedCommand::Restart,
            stage: InteractionStage::AwaitingResult,
            owner: owner.into(),
            presenter: None,
            choices: Vec::new(),
            note: None,
            kind,
            prompt: None,
            losses: Vec::new(),
        }
    }

    /// A frontend presents its own interactions of either kind, another
    /// frontend's confirmation, and never another frontend's project picker:
    /// only the owner gathered its choices, so only the owner can answer it.
    #[test]
    fn a_frontend_claims_foreign_confirmations_but_not_foreign_project_pickers() {
        for kind in [InteractionKind::Confirm, InteractionKind::Project] {
            assert!(presents(&blocking("me", kind), "me"), "its own {kind:?}");
        }
        assert!(presents(
            &blocking("act", InteractionKind::Confirm),
            "sidebar"
        ));
        assert!(!presents(
            &blocking("act", InteractionKind::Project),
            "sidebar"
        ));
    }
}
