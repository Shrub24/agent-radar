//! What a destructive command acts on, decided once and frozen.
//!
//! The session derives the target from the row the invoking view displayed, so a
//! different selection in another view can never retarget the operation. The
//! frozen plan carries the request identity and the exact envelope the daemon
//! dispatches: the same one a control-plane client sends, so a retried answer can
//! never become a second effect.
//!
//! Eligibility reads evidence, never the cursor: a stale inventory or a
//! disappeared target refuses before a question is asked. A managed row freezes
//! its exact subject and claim; the daemon owns execution and pane closure.

use crate::control_plane::command::{Action as DomainAction, Command, Execution, Subject};
use crate::control_plane::containers::{DeleteRequest, ReloadRequest};
use crate::runtime::CreateRequest;

use crate::control_plane::containers::Kind;
use crate::identity::RegistrationId;
use crate::lifecycle::{self, Containment};
use crate::model::{FleetObservation, Pane, ProcessIdentity};
use crate::observation::{ObservationState, SourceFreshness};
use crate::registry_observation::ManagedSubject;
use crate::runtime::CloseTarget;
use crate::tree::{AgentRow, ContainerRef, PaneRow, RowKind};

const REQUESTER: &str = "radar";

const UNSUBJECTED_EXIT: &str =
    "the agent has no lifecycle subject, so its exit is not verified through one";

/// The selected row as a lifecycle target, with what acting on it may lose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Selected {
    Agent {
        pane_id: String,
        /// The tab the row is the root of, when it is: ending that row ends the
        /// whole tab, because the row stands for it.
        tab: Option<String>,
        losses: Vec<String>,
        subject: Option<Box<ManagedSubject>>,
        /// The presenting registration and the process it showed, which name the
        /// execution a restart is fenced to when no subject holds it.
        execution: Option<(RegistrationId, ProcessIdentity)>,
    },
    Pane {
        pane_id: String,
        /// The tab this row stands for, when it is the row's root.
        tab: Option<String>,
        losses: Vec<String>,
    },
    Refused(&'static str),
}

/// One frozen effect: what the daemon dispatches, under which request identity,
/// and what the operator is asked before it happens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// What the effect does. A focus is a runtime command the daemon runs; a
    /// domain request goes through admission under `request_id`. The two are
    /// mutually exclusive, so they are one value rather than a method and a
    /// possible focus beside it.
    pub effect: Effect,
    pub request_id: String,
    /// The question, naming the exact target.
    pub prompt: String,
    pub losses: Vec<String>,
    /// Whether the operator must agree first. A deletion that would lose no work
    /// is the one control that goes ahead without asking.
    pub confirms: bool,
}

/// What a frozen effect does when it reaches the daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// A domain request, dispatched through admission under the plan's identity.
    Domain(Box<Command>),
    /// A runtime command that moves the client serving a location. Not a request
    /// record: nothing about it is durable, and the daemon is the only place the
    /// location is known.
    Focus(crate::runtime::Target),
}

/// Where a row is focused, from the tree and observation the session holds.
///
/// The map comes from the same derivation the dashboard used to run for itself:
/// focus is a decision about what the observation places, so it is taken where
/// that observation lives, and the frontend only asks for a row.
pub(crate) fn focus(
    tree: &crate::tree::FleetTree,
    state: &ObservationState,
    row: &crate::tree::RowId,
) -> Option<crate::runtime::Target> {
    // A task is not a location: what to focus is the pane its owner row names.
    let row = match row {
        crate::tree::RowId::Task(crate::tree::TaskId { owner, .. })
        | crate::tree::RowId::Tasks(owner) => &crate::tree::RowId::Agent(owner.clone()),
        other => other,
    };
    crate::focus::targets(tree, state).get(row).cloned()
}

/// The canonical row for the focused pane: its agent row when it has one, else
/// its pane row. `None` when the tree holds neither.
pub(crate) fn focused_row(
    nav: &super::navigation::Navigation,
    pane_id: &str,
) -> Option<crate::tree::RowId> {
    [
        crate::tree::RowId::Agent(pane_id.to_string()),
        crate::tree::RowId::Pane(pane_id.to_string()),
    ]
    .into_iter()
    .find(|id| {
        nav.node(id).is_some_and(|node| match &node.row.kind {
            RowKind::Agent(agent) => !agent.history() && agent.retained.is_none(),
            RowKind::Pane(_) => true,
            RowKind::Lifecycle(row) => row.pane_id.is_some(),
            _ => false,
        })
    })
}

/// What a row is, for a one-line message: `pane wA:p1`, `the tab wA:t1`.
pub(crate) fn describe(row: &crate::tree::RowId) -> String {
    match row {
        crate::tree::RowId::Workspace(id) => format!("workspace {id}"),
        crate::tree::RowId::Agent(pane) | crate::tree::RowId::Pane(pane) => format!("pane {pane}"),
        crate::tree::RowId::Registered(id) => format!("unresolved agent {id}"),
        crate::tree::RowId::Task(_) => "that task".to_string(),
        crate::tree::RowId::Tasks(_) => "those tasks".to_string(),
        crate::tree::RowId::Lifecycle(id) => format!("execution {id}"),
    }
}

/// The effect that focuses `target`: no question, because moving a terminal
/// takes nothing away.
pub(crate) fn focus_plan(target: crate::runtime::Target, request_id: String) -> Plan {
    Plan {
        effect: Effect::Focus(target.clone()),
        request_id,
        prompt: format!("Focus {}", target.description()),
        losses: Vec::new(),
        confirms: false,
    }
}

/// The selected row as an action target.
pub(crate) fn selection(kind: &RowKind, represents_tab: Option<&str>) -> Selected {
    match kind {
        RowKind::Agent(agent) if !agent.joined() => Selected::Refused(
            "an unresolved agent is not joined to a pane: its controls are refused",
        ),
        RowKind::Agent(agent) => Selected::Agent {
            pane_id: agent.pane_id.clone(),
            tab: represents_tab.map(str::to_string),
            losses: agent_losses(agent),
            subject: agent
                .registry
                .as_ref()
                .and_then(|view| view.managed.clone())
                .map(Box::new),
            execution: agent.registry.as_ref().and_then(|view| {
                Some((
                    view.agent.registration.registration_id.clone(),
                    view.agent.process.claim.clone()?,
                ))
            }),
        },
        RowKind::Pane(pane) => Selected::Pane {
            pane_id: pane.pane_id.clone(),
            tab: represents_tab.map(str::to_string),
            losses: pane_losses(pane),
        },
        RowKind::Workspace { .. } => {
            Selected::Refused("a workspace is not a close target: close a pane or its tab")
        }
        RowKind::Task(_) | RowKind::Tasks(_) => {
            Selected::Refused("a background task is not a close target")
        }
        // A launch that has not presented closes through its pane, fenced like any pane close.
        RowKind::Lifecycle(lifecycle) => match &lifecycle.pane_id {
            Some(pane_id) => Selected::Pane {
                pane_id: pane_id.clone(),
                tab: None,
                losses: vec![format!(
                    "execution {} ({})",
                    &lifecycle.execution.registration_id.as_str()[..8],
                    lifecycle.title
                )],
            },
            None => Selected::Refused("this execution occupies no pane to close"),
        },
    }
}

/// The container the selected row shows, when the daemon records one for it.
pub(crate) fn selected_container(kind: &RowKind) -> Option<&ContainerRef> {
    match kind {
        RowKind::Workspace { container, .. } => container.as_ref(),
        RowKind::Agent(agent) => agent.container.as_ref(),
        RowKind::Pane(pane) => pane.container.as_ref(),
        RowKind::Task(_) | RowKind::Tasks(_) | RowKind::Lifecycle(_) => None,
    }
}

/// The tab a row stands for, when it is that tab's own root row.
pub(crate) fn represents_tab(kind: &RowKind) -> Option<&str> {
    match kind {
        RowKind::Agent(agent) if agent.joined() && agent.represents_tab => Some(&agent.tab_id),
        RowKind::Pane(pane) if pane.represents_tab => Some(&pane.tab_id),
        _ => None,
    }
}

/// Freezes the effect `operation` has on `selected`, or explains why it cannot be
/// acted on. Nothing is dispatched here.
pub(crate) fn plan(
    operation: crate::app::Operation,
    selected: Selected,
    state: &ObservationState,
    container: Option<&ContainerRef>,
    request_id: &str,
) -> Result<Plan, String> {
    use crate::app::Operation;
    let inventory = current(state)?;
    // A row the daemon records a container for is acted on as a container; every
    // other row is the place it shows.
    if operation.is_container()
        || (operation == Operation::Close
            && !matches!(selected, Selected::Agent { .. })
            && container.is_some())
    {
        return container_plan(
            operation,
            container.ok_or("this row is not a container Radar records: nothing to act on")?,
            inventory,
            state,
            request_id,
        );
    }
    let described = match &selected {
        Selected::Agent { pane_id, .. } | Selected::Pane { pane_id, .. } => {
            CloseTarget::Pane(pane_id.clone()).description()
        }
        Selected::Refused(_) => String::new(),
    };
    match selected {
        Selected::Refused(reason) => Err(match operation {
            Operation::Restart => "restart is only for a managed worker".to_string(),
            _ => reason.to_string(),
        }),
        Selected::Agent {
            pane_id,
            tab,
            losses,
            subject,
            execution,
        } => {
            if operation == Operation::Restart {
                let mut losses = losses;
                let Some(subject) = subject else {
                    let (registration_id, process) =
                        execution.ok_or("this agent has no recorded execution to restart")?;
                    losses
                        .push("the verified process is stopped and relaunched in its pane".into());
                    let target = CloseTarget::Pane(pane_id);
                    let identity = lifecycle::identity(inventory, &target);
                    return Ok(Plan {
                        effect: Effect::Domain(Box::new(Command::new(
                            REQUESTER,
                            DomainAction::RestartExecution(Execution {
                                registration_id,
                                process,
                                identity,
                            }),
                        ))),
                        request_id: request_id.to_string(),
                        prompt: target.description(),
                        losses,
                        confirms: true,
                    });
                };
                if subject.state != crate::control_plane::lifecycle::State::Bound
                    || subject.session.is_none()
                {
                    return Err("this lifecycle subject is not restartable".into());
                }
                losses.push(
                    "the verified process is stopped and resumed in its recorded session".into(),
                );
                return subject_plan(
                    Operation::Restart,
                    CloseTarget::Pane(pane_id),
                    subject,
                    losses,
                    inventory,
                    request_id,
                );
            }
            // Without a subject the close is fenced to the pane alone, and its exit is
            // then not verified through a subject; that is said in the confirmation.
            let managed = containment_of(inventory, state, &CloseTarget::Pane(pane_id.clone()))
                == Containment::Managed;
            let target = match tab {
                Some(tab_id) if !managed => CloseTarget::Tab(tab_id),
                _ => CloseTarget::Pane(pane_id),
            };
            let mut losses = losses;
            if subject.is_none() {
                losses.push(UNSUBJECTED_EXIT.into());
            }
            close_plan(
                operation, target, losses, subject, inventory, state, request_id,
            )
        }
        Selected::Pane { .. } if operation == Operation::Restart => {
            Err("restart is only for a managed worker".to_string())
        }
        Selected::Pane {
            pane_id,
            tab,
            losses,
        } => {
            let managed = containment_of(inventory, state, &CloseTarget::Pane(pane_id.clone()))
                == Containment::Managed;
            let target = match tab {
                Some(tab_id) if !managed => CloseTarget::Tab(tab_id),
                _ => CloseTarget::Pane(pane_id),
            };
            if let Some(reason) =
                containment_refusal(containment_of(inventory, state, &target), &target)
            {
                return Err(reason);
            }
            close_plan(
                operation, target, losses, None, inventory, state, request_id,
            )
        }
    }
    .map(|plan| Plan {
        prompt: format!(
            "{}{}?",
            verb(operation),
            if described.is_empty() {
                String::new()
            } else {
                described
            }
        ),
        ..plan
    })
}

fn current(state: &ObservationState) -> Result<&FleetObservation, String> {
    if !matches!(state.source_freshness(), SourceFreshness::Current) {
        return Err("the fleet is stale: nothing was sent".into());
    }
    state
        .inventory()
        .ok_or_else(|| "no current inventory: nothing was sent".to_string())
}

fn verb(operation: crate::app::Operation) -> &'static str {
    use crate::app::Operation;
    match operation {
        Operation::Close => "Close ",
        Operation::Restart => "Restart ",
        Operation::ReloadContainer => "Reload ",
        Operation::PresenceStatus => "Set presence for ",
    }
}

fn close_plan(
    operation: crate::app::Operation,
    target: CloseTarget,
    mut losses: Vec<String>,
    subject: Option<Box<ManagedSubject>>,
    inventory: &FleetObservation,
    state: &ObservationState,
    request_id: &str,
) -> Result<Plan, String> {
    let described = target.description();
    if !target_present(inventory, &target) {
        return Err(format!("{described} is gone: nothing was sent"));
    }
    if let Some(subject) = subject {
        match containment_of(inventory, state, &target) {
            Containment::Managed => {}
            Containment::Unmanaged => {
                return Err(format!(
                    "{described} is no longer managed: nothing was requested"
                ));
            }
            Containment::Uncertain => {
                return Err(format!(
                    "{described} can no longer be verified as managed: nothing was requested"
                ));
            }
        }
        return subject_plan(operation, target, subject, losses, inventory, request_id);
    }
    losses.extend(losses_under(inventory, state, &target));
    let request = lifecycle::CloseRequest {
        execution: None,
        target: target.clone(),
        identity: lifecycle::identity(inventory, &target),
    };
    Ok(Plan {
        effect: Effect::Domain(Box::new(Command::new(
            REQUESTER,
            DomainAction::Close(request),
        ))),
        request_id: request_id.to_string(),
        prompt: described,
        losses,
        confirms: true,
    })
}

fn subject_plan(
    operation: crate::app::Operation,
    target: CloseTarget,
    subject: Box<ManagedSubject>,
    losses: Vec<String>,
    inventory: &FleetObservation,
    request_id: &str,
) -> Result<Plan, String> {
    let described = target.description();
    if !lifecycle::matches(inventory, &lifecycle::identity(inventory, &target)) {
        return Err(format!("{described} changed: nothing was sent"));
    }
    let subject = Subject {
        subject_id: subject.subject_id,
        claim_id: subject.claim_id,
    };
    let action = match operation {
        crate::app::Operation::Restart => DomainAction::Restart(subject),
        crate::app::Operation::Close => DomainAction::Close(lifecycle::CloseRequest {
            identity: lifecycle::identity(inventory, &target),
            target,
            execution: Some(subject),
        }),
        // A row that holds a lifecycle subject is never the target of a mutation
        // that does not act on an execution, so this is a caller bug, not a
        // default.
        crate::app::Operation::ReloadContainer | crate::app::Operation::PresenceStatus => {
            return Err(format!("{described} cannot be {operation:?}"));
        }
    };
    Ok(Plan {
        effect: Effect::Domain(Box::new(Command::new(REQUESTER, action))),
        request_id: request_id.to_string(),
        prompt: described,
        losses,
        confirms: true,
    })
}

fn container_plan(
    operation: crate::app::Operation,
    container: &ContainerRef,
    inventory: &FleetObservation,
    state: &ObservationState,
    request_id: &str,
) -> Result<Plan, String> {
    use crate::app::Operation;
    let described = container_name(inventory, container);
    // A container whose place cannot be verified has nothing to freeze, so every
    // control but a deletion is refused. Deleting it is the record going, and the
    // daemon accepts that only when it cannot verify the place is still served.
    if let Some(reason) = &container.unresolved {
        if operation != Operation::Close {
            return Err(format!(
                "{described} is unresolved ({reason}): nothing to act on"
            ));
        }
        return Ok(Plan {
            effect: Effect::Domain(Box::new(Command::new(
                REQUESTER,
                DomainAction::Delete(DeleteRequest {
                    container_id: container.container_id.clone(),
                    frozen: None,
                }),
            ))),
            request_id: request_id.to_string(),
            prompt: described,
            losses: Vec::new(),
            confirms: true,
        });
    }
    let target = container.kind.target(&container.handle);
    let running = losses_under(inventory, state, &target);
    let mut losses = vec![described.clone()];
    let request = match operation {
        Operation::Close => {
            if running.is_empty() {
                losses.push("nothing is running in it".to_string());
            } else {
                losses.extend(running.iter().cloned());
            }
            DomainAction::Delete(DeleteRequest {
                container_id: container.container_id.clone(),
                frozen: Some(lifecycle::CloseRequest {
                    execution: None,
                    target: target.clone(),
                    identity: lifecycle::identity(inventory, &target),
                }),
            })
        }
        Operation::ReloadContainer => {
            if container.kind != Kind::Pane {
                return Err("only a pane slot runs a recipe: select a pane".into());
            }
            if !container.recipe {
                return Err(format!(
                    "container {} records no recipe: nothing to reload",
                    container.container_id
                ));
            }
            losses.push("the recorded recipe runs again in this pane".to_string());
            losses.push("a command of its own that has not exited refuses the reload".to_string());
            DomainAction::Reload(ReloadRequest {
                container_id: container.container_id.clone(),
            })
        }
        _ => return Err("that is not a container control".into()),
    };
    Ok(Plan {
        effect: Effect::Domain(Box::new(Command::new(REQUESTER, request))),
        request_id: request_id.to_string(),
        prompt: described,
        // Only an action that can end work asks. A deletion nothing is running
        // in loses nothing.
        confirms: match operation {
            Operation::Close => !running.is_empty(),
            _ => true,
        },
        losses,
    })
}

/// The workspace a row lies in, read from the live inventory rather than from the
/// row's own record: a workspace row is its own, and any other row that shows a
/// pane lies in the workspace that pane is in. A task shows no place of its own.
pub(crate) fn enclosing_workspace(kind: &RowKind, inventory: &FleetObservation) -> Option<String> {
    let pane_id = match kind {
        RowKind::Workspace { workspace_id, .. } => return Some(workspace_id.clone()),
        RowKind::Agent(agent) => &agent.pane_id,
        RowKind::Pane(pane) => &pane.pane_id,
        RowKind::Lifecycle(lifecycle) => lifecycle.pane_id.as_ref()?,
        RowKind::Task(_) | RowKind::Tasks(_) => return None,
    };
    inventory
        .pane(pane_id)
        .map(|pane| pane.location.workspace_id.clone())
}

/// Adds a tab to `workspace_id`, which is where an addition goes whichever row the
/// operator was on. It loses no work, so it asks nothing.
pub(crate) fn add_tab_plan(
    state: &ObservationState,
    workspace_id: Option<String>,
    request_id: &str,
) -> Result<Plan, String> {
    current(state)?;
    let workspace_id = workspace_id.ok_or("no workspace is selected: nothing was sent")?;
    Ok(Plan {
        effect: Effect::Domain(Box::new(Command::new(
            REQUESTER,
            DomainAction::Create {
                request: CreateRequest::Tab {
                    workspace_id: workspace_id.clone(),
                    focus: None,
                },
                label: None,
                recipe: None,
            },
        ))),
        request_id: request_id.to_string(),
        prompt: format!("Add a tab in workspace {workspace_id}"),
        losses: Vec::new(),
        confirms: false,
    })
}

/// The launch a prepared spec asks for, in the workspace the selected row lies in.
///
/// The frontend supplies its own shell and `PATH`; the place and the directory come
/// from the shared inventory, so the launch lands in the workspace the invoking view
/// showed and starts in that workspace's directory. Radar records the pane the
/// launch opens and the recipe it runs there.
pub(crate) fn launch_plan(
    state: &ObservationState,
    workspace_id: Option<String>,
    spec: &crate::control_plane::public_contracts::ui_session::LaunchSpec,
    request_id: &str,
) -> Result<Plan, String> {
    let inventory = current(state)?;
    let workspace_id = workspace_id.ok_or("no workspace is selected: nothing was sent")?;
    let workspace = inventory
        .workspaces
        .iter()
        .find(|workspace| workspace.workspace_id == workspace_id)
        .ok_or("the selected workspace is not in the current inventory")?;
    let directory = workspace
        .session_path
        .clone()
        .ok_or("the selected workspace has no current directory: nothing was sent")?;
    if spec.shell.trim().is_empty() {
        return Err("SHELL is unset; set it to fish, bash, or zsh".into());
    }
    if spec
        .command
        .first()
        .is_none_or(|program| program.trim().is_empty())
    {
        return Err("the configured launch command is empty".into());
    }
    let path = spec.path.as_deref().map(std::ffi::OsStr::new);
    let shell = crate::topology::launch_shell(&spec.shell, path)?;
    Ok(Plan {
        effect: Effect::Domain(Box::new(Command::new(
            REQUESTER,
            DomainAction::Create {
                // No focus override: the daemon's `focus_created` decides, so a
                // launch lands focused unless the operator configured otherwise.
                request: CreateRequest::Tab {
                    workspace_id,
                    focus: None,
                },
                label: None,
                recipe: Some(crate::control_plane::containers::Recipe::Managed {
                    command: crate::control_plane::lifecycle::LaunchContext {
                        executable: spec.command[0].clone(),
                        argv: spec.command[1..].to_vec(),
                        cwd: Some(directory.clone()),
                        env: Default::default(),
                    },
                    shell,
                }),
            },
        ))),
        request_id: request_id.to_string(),
        prompt: format!("Launch in {directory}"),
        losses: Vec::new(),
        // A launch adds a place; it takes nothing away, so it is not a question.
        confirms: false,
    })
}

/// Whether the target still exists in this inventory.
pub(crate) fn target_present(inventory: &FleetObservation, target: &CloseTarget) -> bool {
    match target {
        CloseTarget::Pane(pane_id) => inventory.pane(pane_id).is_some(),
        CloseTarget::Tab(tab_id) => inventory.tabs.iter().any(|tab| tab.tab_id == *tab_id),
        CloseTarget::Workspace(workspace_id) => inventory
            .workspaces
            .iter()
            .any(|workspace| workspace.workspace_id == *workspace_id),
    }
}

/// A close target's containment in the current observation, retained
/// associations included.
pub(crate) fn containment_of(
    inventory: &FleetObservation,
    state: &ObservationState,
    target: &CloseTarget,
) -> Containment {
    match target {
        CloseTarget::Pane(pane_id) => lifecycle::pane(inventory, state.retained(), pane_id),
        CloseTarget::Tab(tab_id) => lifecycle::tab(inventory, state.retained(), tab_id),
        CloseTarget::Workspace(workspace_id) => {
            lifecycle::workspace(inventory, state.retained(), workspace_id)
        }
    }
}

/// The refusal a containment state gives a direct close, when it gives one.
pub(crate) fn containment_refusal(
    containment: Containment,
    target: &CloseTarget,
) -> Option<String> {
    let described = target.description();
    match containment {
        Containment::Unmanaged => None,
        Containment::Managed => Some(format!(
            "{described} holds an agent Radar does not manage: not closing"
        )),
        Containment::Uncertain => Some(format!(
            "{described} cannot be verified as unmanaged: not closing"
        )),
    }
}

/// A container named for a person: its label, or what the place is called. Its
/// record id is never shown, because it names nothing an operator recognises.
pub(crate) fn container_name(inventory: &FleetObservation, container: &ContainerRef) -> String {
    let kind = match container.kind {
        Kind::Workspace => "workspace",
        Kind::Pane => "pane",
    };
    let place = match container.kind {
        Kind::Workspace => inventory
            .workspaces
            .iter()
            .find(|workspace| workspace.workspace_id == container.handle)
            .and_then(|workspace| workspace.label.clone()),
        Kind::Pane => inventory
            .pane(&container.handle)
            .and_then(|pane| pane.display_name().map(str::to_string)),
    };
    match place.filter(|place| !place.is_empty()) {
        Some(place) => format!("{kind} {place}"),
        None => format!("this {kind}"),
    }
}

/// Everything ending this target would take with it, walked down from the level
/// asked about so one rule applies at every level. An agent mid-task, a non-shell
/// command in a pane, and a running background task are losses; idle shells,
/// idle agents and finished work are not.
pub(crate) fn losses_under(
    inventory: &FleetObservation,
    state: &ObservationState,
    target: &CloseTarget,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for pane in panes_in_scope(inventory, target) {
        let pane_id = pane.location.pane_id.as_str();
        if let Some(agent) = inventory
            .agents
            .iter()
            .find(|agent| agent.location.pane_id == pane_id)
        {
            if agent_busy(agent) {
                let name = agent
                    .registry
                    .agent
                    .registration
                    .label
                    .as_deref()
                    .unwrap_or("an agent");
                let state = agent
                    .status
                    .as_ref()
                    .map(|status| format!("{status:?}").to_lowercase())
                    .unwrap_or_else(|| "unknown".to_string());
                lines.push(format!("{name} is {state}"));
            }
            continue;
        }
        if let Some(crate::model::ForegroundEvidence::NonShell { name, command, .. }) =
            state.foreground(pane_id)
        {
            let what = name
                .as_deref()
                .or(command.as_deref())
                .unwrap_or("a command");
            lines.push(format!("{what} is running"));
        }
    }
    lines.extend(task_losses(inventory, target));
    lines.sort();
    lines.dedup();
    lines
}

/// Whether an agent is in the middle of work its row's end would lose. Only a
/// reported idle or finished agent holds nothing: a source that reported no state
/// has not said the work is done, so it is asked about.
fn agent_busy(agent: &crate::model::AgentObservation) -> bool {
    !matches!(
        agent.status,
        Some(crate::model::RuntimeStatus::Idle) | Some(crate::model::RuntimeStatus::Done)
    )
}

/// Background work still running in the target's panes: those processes go with
/// the place, so they are named in the same question.
fn task_losses(inventory: &FleetObservation, target: &CloseTarget) -> Vec<String> {
    let panes: Vec<&str> = panes_in_scope(inventory, target)
        .into_iter()
        .map(|pane| pane.location.pane_id.as_str())
        .collect();
    inventory
        .agents
        .iter()
        .filter(|agent| panes.contains(&agent.location.pane_id.as_str()))
        .filter_map(|agent| {
            let running = agent.facts.background_running.filter(|count| *count > 0)?;
            let name = agent
                .registry
                .agent
                .registration
                .label
                .as_deref()
                .unwrap_or("an agent");
            Some(format!("{name} has {running} background task(s) running"))
        })
        .collect()
}

/// The panes a target covers, at whatever depth they sit.
fn panes_in_scope<'a>(inventory: &'a FleetObservation, target: &CloseTarget) -> Vec<&'a Pane> {
    inventory
        .panes
        .iter()
        .filter(|pane| match target {
            CloseTarget::Pane(pane_id) => pane.location.pane_id == *pane_id,
            CloseTarget::Tab(tab_id) => pane.location.tab_id == *tab_id,
            CloseTarget::Workspace(workspace_id) => pane.location.workspace_id == *workspace_id,
        })
        .collect()
}

/// What closing an agent's pane may lose: the agent, its assignment and any
/// outstanding background work.
fn agent_losses(agent: &AgentRow) -> Vec<String> {
    let mut lines = vec![format!("agent: {} ({})", agent.title, agent.state.word())];
    if let Some(assignment) = agent.facts.assignment.as_deref() {
        lines.push(format!("assignment: {assignment}"));
    }
    if !agent.tasks.tasks.is_empty() {
        lines.push(format!(
            "outstanding: {} background task(s)",
            agent.tasks.tasks.len()
        ));
    }
    lines
}

/// What closing a pane row may lose: its foreground process or finished
/// session, as the row reports it.
fn pane_losses(pane: &PaneRow) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(exited) = &pane.exited {
        lines.push(format!("finished session: {}", exited.title));
    }
    match pane.command() {
        Some(command) => lines.push(format!("process: {command}")),
        None if pane.exited.is_none() => {
            lines.push("no process in the foreground".to_string());
        }
        None => {}
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane::command::Action;

    /// The daemon sees a plain guarded close: the operator's confirmation, not a
    /// flag on the request, is what authorises ending the agents inside.
    #[test]
    fn a_container_deletion_is_a_plain_close_with_no_consent_flag() {
        use crate::app::Operation;
        use crate::tree::ContainerRef;

        let mut state = ObservationState::new();
        state.apply_success(crate::model::testing::fleet());
        let container = ContainerRef {
            container_id: "c1".into(),
            kind: Kind::Workspace,
            handle: "wA".into(),
            recipe: false,
            unresolved: None,
        };
        let selected = Selected::Pane {
            pane_id: "wA:p1".into(),
            tab: None,
            losses: Vec::new(),
        };
        let delete = plan(Operation::Close, selected, &state, Some(&container), "r1")
            .expect("a container deletion is freezable");
        let Effect::Domain(command) = &delete.effect else {
            panic!("a deletion is a domain request");
        };
        let request = command.record_request(&delete.request_id);
        let params = &request.params;
        assert_eq!(request.method, "topology.delete");
        assert_eq!(
            params.pointer("/request/container_id"),
            Some(&serde_json::json!("c1"))
        );
        assert!(
            params.pointer("/request/force").is_none(),
            "consent is the confirmation the operator gave, never a request field"
        );
    }

    #[test]
    fn a_launch_closes_only_through_the_pane_it_occupies() {
        let execution: crate::model::ExecutionObservation = serde_json::from_value(serde_json::json!({
            "registration_id": "00000000-0000-4000-8000-0000000000d1",
            "phase": "pending", "origin": "spawned",
            "placement": {"location": {"backend": "tmux", "workspace": "wA", "tab": "wA:t1", "pane": "wA:p1"}}
        })).unwrap();
        let row = |pane_id: Option<&str>| {
            RowKind::Lifecycle(Box::new(crate::tree::LifecycleRow {
                execution: execution.clone(),
                title: "pending".into(),
                pane_id: pane_id.map(str::to_string),
            }))
        };
        match selection(&row(Some("wA:p1")), None) {
            Selected::Pane { pane_id, .. } => assert_eq!(pane_id, "wA:p1"),
            other => panic!("{other:?}"),
        }
        assert!(
            matches!(selection(&row(None), None), Selected::Refused(_)),
            "a recorded placement the pane does not name as its occupant closes nothing"
        );
    }

    /// An agent whose subject does not resolve is still closed, fenced to its pane:
    /// the operator is asked rather than refused as unmanaged.
    #[test]
    fn closing_an_agent_without_a_subject_offers_its_pane() {
        use crate::app::Operation;
        use crate::control_plane::command::Action;

        let mut state = ObservationState::new();
        let fleet = crate::model::testing::fleet();
        let pane_id = fleet.agents[0].location.pane_id.clone();
        state.apply_success(fleet);
        let selected = Selected::Agent {
            pane_id: pane_id.clone(),
            tab: None,
            losses: Vec::new(),
            subject: None,
            execution: None,
        };
        let close = plan(Operation::Close, selected, &state, None, "r1")
            .expect("an agent without a subject is closable");
        assert!(close.confirms);
        let Effect::Domain(command) = &close.effect else {
            panic!("a close is a domain request");
        };
        let Action::Close(request) = &command.action else {
            panic!("a close without a subject is a pane close");
        };
        assert_eq!(request.target, CloseTarget::Pane(pane_id));
        assert!(request.execution.is_none());
    }

    /// An agent whose subject does not resolve is restarted by its execution: the
    /// request names the registration and process the row showed, fenced to its pane.
    #[test]
    fn restarting_an_agent_without_a_subject_names_its_execution() {
        use crate::app::Operation;
        use crate::control_plane::command::Action;

        let mut state = ObservationState::new();
        let fleet = crate::model::testing::fleet();
        let pane_id = fleet.agents[0].location.pane_id.clone();
        state.apply_success(fleet);
        let registration = RegistrationId::random();
        let process = ProcessIdentity {
            boot_id: "boot".into(),
            pid: 4242,
            start_ticks: 9,
        };
        let selected = Selected::Agent {
            pane_id: pane_id.clone(),
            tab: None,
            losses: Vec::new(),
            subject: None,
            execution: Some((registration.clone(), process.clone())),
        };
        let restart = plan(Operation::Restart, selected, &state, None, "r1")
            .expect("an execution is restartable");
        assert!(restart.confirms);
        let Effect::Domain(command) = &restart.effect else {
            panic!("a restart is a domain request");
        };
        let Action::RestartExecution(execution) = &command.action else {
            panic!("a restart without a subject names its execution");
        };
        assert_eq!(execution.registration_id, registration);
        assert_eq!(execution.process, process);
        assert_eq!(
            execution.identity.target(),
            CloseTarget::Pane(pane_id.clone())
        );

        let unrecorded = Selected::Agent {
            pane_id,
            tab: None,
            losses: Vec::new(),
            subject: None,
            execution: None,
        };
        assert!(plan(Operation::Restart, unrecorded, &state, None, "r1").is_err());
    }

    #[test]
    fn restart_on_a_shell_pane_refuses_instead_of_closing_it() {
        let mut state = ObservationState::new();
        let fleet = crate::model::testing::fleet();
        let pane_id = fleet.panes[0].location.pane_id.clone();
        state.apply_success(fleet);
        let selected = Selected::Pane {
            pane_id,
            tab: None,
            losses: Vec::new(),
        };
        let refusal = plan(crate::app::Operation::Restart, selected, &state, None, "r1")
            .expect_err("a pane is not a managed worker");
        assert_eq!(refusal, "restart is only for a managed worker");
    }

    /// The rows the tree shows for a state, in tree order.
    fn rows_of(state: &ObservationState) -> Vec<RowKind> {
        fn walk(nodes: &[crate::tree::TreeNode], out: &mut Vec<RowKind>) {
            for node in nodes {
                out.push(node.row.kind.clone());
                walk(&node.children, out);
            }
        }
        let mut out = Vec::new();
        walk(&crate::tree::FleetTree::build(state).roots, &mut out);
        out
    }

    /// The rows of one place: its workspace row, and the pane or agent row on it.
    fn rows_in(state: &ObservationState, workspace: &str, pane: &str) -> Vec<RowKind> {
        rows_of(state)
            .into_iter()
            .filter(|kind| match kind {
                RowKind::Workspace { workspace_id, .. } => workspace_id == workspace,
                RowKind::Agent(agent) => agent.pane_id == pane,
                RowKind::Pane(row) => row.pane_id == pane,
                _ => false,
            })
            .collect()
    }

    /// Adding a tab goes to the workspace the selected row lies in, whichever row the
    /// operator was on. It loses no work, so it asks nothing and never splits a pane.
    #[test]
    fn adding_a_tab_from_any_row_targets_the_rows_workspace() {
        let mut state = ObservationState::new();
        state.apply_success(crate::model::testing::fleet());
        let rows = rows_in(&state, "wB", "wB:p1");
        assert!(
            rows.len() >= 2,
            "the workspace and its pane are both rows: {rows:?}"
        );
        for kind in &rows {
            let workspace = enclosing_workspace(kind, state.inventory().expect("an inventory"));
            let add = add_tab_plan(&state, workspace, "r1").expect("an addition is freezable");
            assert!(!add.confirms, "{kind:?} asks nothing");
            let Effect::Domain(command) = &add.effect else {
                panic!("an addition is a domain request");
            };
            let request = command.record_request(&add.request_id);
            assert_eq!(
                request.params.pointer("/request/kind"),
                Some(&serde_json::json!("tab")),
                "{kind:?} adds a tab, never a split"
            );
            assert_eq!(
                request.params.pointer("/request/workspace_id"),
                Some(&serde_json::json!("wB")),
                "{kind:?} adds to the workspace it lies in"
            );
            assert!(
                request.params.pointer("/request/focus").is_none(),
                "{kind:?} sends no focus field, so the daemon's focus_created applies"
            );
        }
    }

    /// A launch starts in the directory of the workspace the row lies in, read from
    /// the live inventory, so the same launch from any row in `wB` lands there.
    #[test]
    fn a_launch_from_any_row_starts_in_its_workspace_directory() {
        let mut state = ObservationState::new();
        let mut fleet = crate::model::testing::fleet();
        fleet.workspaces[1].session_path = Some("/srv/b".into());
        state.apply_success(fleet);
        // The shell is resolved on a PATH of its own: only its name and that it is
        // executable are checked, so an empty executable named `bash` will do.
        let shells = std::env::temp_dir().join(format!("radar-shell-{}", std::process::id()));
        std::fs::create_dir_all(&shells).expect("a shell directory");
        let bash = shells.join("bash");
        std::fs::write(&bash, "").expect("a shell");
        std::fs::set_permissions(&bash, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("an executable shell");
        let spec = crate::control_plane::public_contracts::ui_session::LaunchSpec {
            command: vec!["pi".into()],
            shell: "bash".into(),
            path: Some(shells.to_string_lossy().into_owned()),
        };
        let rows = rows_in(&state, "wB", "wB:p1");
        assert!(rows.len() >= 2, "{rows:?}");
        for kind in &rows {
            let workspace = state
                .inventory()
                .and_then(|inventory| enclosing_workspace(kind, inventory));
            let launch =
                launch_plan(&state, workspace, &spec, "r1").expect("a launch is freezable");
            let Effect::Domain(command) = &launch.effect else {
                panic!("a launch is a domain request");
            };
            let Action::Create {
                request, recipe, ..
            } = &command.action
            else {
                panic!("a launch creates a tab");
            };
            assert_eq!(
                request,
                &CreateRequest::Tab {
                    workspace_id: "wB".into(),
                    focus: None,
                },
                "{kind:?} launches into its workspace without a focus override"
            );
            let wire = command.record_request(&launch.request_id);
            assert!(
                wire.params.pointer("/request/focus").is_none(),
                "{kind:?} sends no focus field, so the daemon's focus_created applies"
            );
            let Some(crate::control_plane::containers::Recipe::Managed { command, .. }) = recipe
            else {
                panic!("a launch carries its recipe");
            };
            assert_eq!(command.cwd.as_deref(), Some("/srv/b"));
        }
        let _ = std::fs::remove_dir_all(&shells);
    }

    /// `R` runs a launched pane slot's recipe again; a slot Radar holds no recipe
    /// for refuses before anything is sent.
    #[test]
    fn reloading_a_launched_pane_slot_runs_its_recipe_and_one_without_refuses() {
        let mut state = ObservationState::new();
        state.apply_success(crate::model::testing::fleet());
        let slot = |recipe| ContainerRef {
            container_id: "c1".into(),
            kind: crate::control_plane::containers::Kind::Pane,
            handle: "wB:p1".into(),
            recipe,
            unresolved: None,
        };
        let pane = rows_in(&state, "wB", "wB:p1")
            .into_iter()
            .next()
            .expect("a row in the place");
        let reload = plan(
            crate::app::Operation::ReloadContainer,
            selection(&pane, None),
            &state,
            Some(&slot(true)),
            "r1",
        )
        .expect("a launched pane slot reloads");
        let Effect::Domain(command) = &reload.effect else {
            panic!("a reload is a domain request");
        };
        assert!(
            matches!(&command.action, Action::Reload(request) if request.container_id == "c1"),
            "{command:?}"
        );
        let refused = plan(
            crate::app::Operation::ReloadContainer,
            selection(&pane, None),
            &state,
            Some(&slot(false)),
            "r2",
        )
        .expect_err("a slot with no recipe refuses");
        assert!(refused.contains("records no recipe"), "{refused}");
    }
}
