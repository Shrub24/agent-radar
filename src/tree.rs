//! Workspace and ownership projection: normalized observations → display rows.
//!
//! [`FleetTree::build`] turns the observation surface into display-ready
//! rows: one group per workspace, agent rows nested under unambiguous
//! same-workspace owners (any tab), and at most one ordinary-pane row per
//! pane. Tabs stay location detail on the rows rather than a tree level.
//!
//! Ownership fallbacks (spec: *Workspace-grouped fleet tree*): a spawn edge that
//! is missing, ambiguous (two rows answering to one registration), cyclic, or
//! resolved outside the workspace leaves the affected agent visible at its
//! physical workspace root instead of nesting unsafely. Presentation reads the
//! projection's own rows and never a raw token.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::control_plane::containers::Kind;
use crate::model::{
    AgentObservation, FleetObservation, ForegroundEvidence, HerdsmanFacts, Pane, TerminalMode,
};
use crate::observation::{ObservationState, RetentionBasis};
use crate::registry_observation::{Binding, RegistryView};
use crate::tasks::{SessionTasks, Task, TaskBoard};

/// A finished session, as its title survives on a pane's label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitedSession {
    /// The session title as displayed: the runtime latched it, the provider's
    /// prefix is the mark's job, and the row draws the mark.
    pub title: String,
    /// The vendor mark that prefix carried, when Radar recognises the provider.
    pub mark: Option<&'static str>,
}

/// Where a projected task's facts came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskSource {
    /// A connected publisher's list: the authoritative facts for the session
    /// it named, and the only source with a command, a working directory, a
    /// process id, an age or an exit code.
    Bus,
    /// The pane's own published ids — the fallback for an agent no publisher
    /// matches. Unresolved ids and a phase word, and nothing else.
    Tokens,
}

/// Stable identity of a projected task row.
///
/// A task is scoped to the agent row that owns it and to the session its facts
/// were reported in: a publisher's id alone is not an identity, because ids are
/// reused between panes and between successive sessions in one pane. A row that
/// publishes no session UUID gets a pane-scoped identity instead of a wrong one.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct TaskId {
    /// The pane id of the agent row this task hangs under.
    pub owner: String,
    /// The exact session UUID these facts belong to, where one is known; `None`
    /// is the pane-scoped fallback of a row that publishes no session.
    pub session: Option<String>,
    /// The publisher's task id, `bg-<n>`.
    pub id: String,
}

/// One unresolved background task, normalized for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskRow {
    /// Owner, session and task id: what selection and folds are keyed by.
    pub id: TaskId,
    /// The phase word as published, in the publisher's own vocabulary. `None`
    /// only where the pane's tokens carried no phase for this id.
    pub phase: Option<String>,
    pub source: TaskSource,
    /// `true` for facts taken from a retained row's tokens: last-observed
    /// rather than current, so they are labelled and never animated.
    pub last_observed: bool,
    /// The publisher's own record, where the bus is the source. It is the only
    /// place this row's command, working directory, timestamps, output size and
    /// exit code exist.
    pub published: Option<Task>,
}

impl TaskRow {
    /// Whether this task's process is reported alive now, which is what a
    /// moving mark means. A last-observed fact never moves.
    pub fn is_running(&self) -> bool {
        !self.last_observed && self.phase.as_deref() == Some("running")
    }

    /// Whether this task's process has exited, as the publisher reports it:
    /// `flushing` while its last output settles, then `review` awaiting a
    /// reader. A phase Radar does not know is not finished by it.
    pub fn is_finished(&self) -> bool {
        matches!(self.phase.as_deref(), Some("review") | Some("flushing"))
    }

    /// Where these facts came from, in words, for a row or a detail line.
    pub fn basis(&self) -> &'static str {
        match (self.source, self.last_observed) {
            (TaskSource::Bus, _) => "bus",
            (TaskSource::Tokens, true) => "last-observed",
            (TaskSource::Tokens, false) => "tokens",
        }
    }
}

/// The unresolved tasks one agent row projects to, and where they came from.
///
/// This one projection feeds the row's task children, its badge and its
/// details, so those cannot disagree. `source` is `None` when nothing is
/// reported at all; a matched publisher's list that is *empty* is `Some(Bus)`
/// with no tasks — a publisher saying "nothing unresolved", which is a different
/// fact from a pane saying nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskProjection {
    pub source: Option<TaskSource>,
    pub tasks: Vec<TaskRow>,
}

impl TaskProjection {
    /// How many of these tasks are reported alive now: the count the pane's own
    /// running-token count is comparable with.
    pub fn running(&self) -> usize {
        self.tasks.iter().filter(|task| task.is_running()).count()
    }
}

/// Stable identity of a projected row.
///
/// Selection and fold state are keyed by this identity so refreshes that
/// change facts — or insert/remove rows elsewhere — preserve them wherever
/// the row survives.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum RowId {
    Workspace(String),
    /// A pane holding a registration. Keyed by pane, so it survives presence and restart.
    Agent(String),
    /// An unresolved registration's row, keyed by its agent id: it has no pane
    /// to key by, and two registrations may name the same reported pane.
    Registered(crate::identity::RegistrationId),
    /// Ordinary pane row, keyed by its connector-scoped pane id.
    Pane(String),
    /// Background-task row, keyed by owner, session and task id.
    Task(TaskId),
    /// The group an agent's background tasks fold into, keyed by the pane id of
    /// the agent row it hangs under.
    Tasks(String),
    /// An execution no pane names as occupant, keyed by registration.
    Lifecycle(crate::identity::RegistrationId),
}

/// A display-ready row: everything the tree needs to place it and the detail
/// panel needs to explain it. Carries normalized facts only — no source
/// shapes, no metadata tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRow {
    pub id: RowId,
    pub kind: RowKind,
}

impl TreeRow {
    /// Displayed label: workspace label → id, otherwise the row's own title.
    pub fn title(&self) -> &str {
        match &self.kind {
            RowKind::Workspace {
                workspace_id,
                label,
                ..
            } => label.as_deref().unwrap_or(workspace_id),
            RowKind::Agent(agent) => &agent.title,
            RowKind::Pane(pane) => &pane.title,
            RowKind::Lifecycle(lifecycle) => &lifecycle.title,
            RowKind::Tasks(_) => "background tasks",
            // A task's label says what it is for where its starter said so,
            // then what it runs, then its id: the id is the identity, the
            // purpose is what a human scans a list for.
            RowKind::Task(task) => task
                .published
                .as_ref()
                .and_then(|published| published.title.as_deref().or(published.command.as_deref()))
                .unwrap_or(&task.id.id),
        }
    }

    /// Whether `hit` accepts the displayed label or any available role,
    /// assignment or task-id text. The caller owns the matching rule.
    pub fn matches(&self, hit: impl FnMut(&str) -> bool) -> bool {
        let extra: [Option<&str>; 2] = match &self.kind {
            RowKind::Agent(agent) => [
                agent.facts.role.as_deref(),
                agent.facts.assignment.as_deref(),
            ],
            // A task's label may be its command, so its id is matched beside
            // it: the id is what a filter is usually typed from.
            RowKind::Task(task) => [Some(&task.id.id), None],
            RowKind::Lifecycle(lifecycle) => [
                lifecycle
                    .execution
                    .subject_id
                    .as_ref()
                    .map(|id| id.as_str()),
                Some(phase_label(lifecycle.execution.phase)),
            ],
            _ => [None, None],
        };
        std::iter::once(Some(self.title()))
            .chain(extra)
            .flatten()
            .any(hit)
    }
}

/// What to call a workspace the backend names nothing: the last segment of its
/// id, which is the backend's own name for the place. A whole handle such as
/// `tmux:radar:$0` names the adapter and the server as well, which says nothing
/// about the workspace, so it is never shown whole.
fn unlabelled_workspace_name(workspace_id: &str) -> Option<String> {
    let tail = workspace_id.rsplit(':').next().unwrap_or(workspace_id);
    (!tail.is_empty() && tail != workspace_id).then(|| tail.to_string())
}

/// The daemon's own identity for the place a row shows, when it records one.
///
/// The backend handle is evidence, never the identity itself: this is what a
/// control is addressed by, and a place with one is a place Radar made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerRef {
    pub container_id: String,
    pub kind: Kind,
    /// The handle the container's binding names, as its backend knows it.
    pub handle: String,
    /// Whether a recipe is held for this container's pane, which is what a reload
    /// needs before it can run one again.
    pub recipe: bool,
    /// A source-labelled reason the binding cannot be trusted right now.
    pub unresolved: Option<String>,
}

/// The labels and container identities one build resolves its rows from.
///
/// The workspace and pane maps are identities a control is addressed by. Tabs are
/// labelled from the live inventory only: Radar records no tab.
#[derive(Default)]
struct Places<'a> {
    workspaces: HashMap<&'a str, ContainerRef>,
    panes: HashMap<&'a str, ContainerRef>,
    workspace_labels: HashMap<&'a str, &'a str>,
    tab_labels: HashMap<&'a str, &'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKind {
    Workspace {
        workspace_id: String,
        label: Option<String>,
        number: Option<u32>,
        /// The workspace container Radar records for this place, when it records
        /// one: without it the group is a place this daemon does not own.
        container: Option<ContainerRef>,
    },
    /// Both row kinds that carry every published fact are boxed: an agent row
    /// carries everything the source said, a task row a publisher's whole
    /// record, and the tree moves rows by value.
    Agent(Box<AgentRow>),
    Pane(Box<PaneRow>),
    /// A background task, a leaf under its agent's task group.
    Task(Box<TaskRow>),
    /// An agent's background tasks as one folded group; its children are the
    /// tasks themselves.
    Tasks(Box<TaskProjection>),
    /// A daemon subject awaiting registration or a resolved physical join.
    Lifecycle(Box<LifecycleRow>),
}

/// A daemon lifecycle subject without a joined agent row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LifecycleRow {
    /// Its subject is absent until it presents.
    pub execution: crate::model::ExecutionObservation,
    pub title: String,
    /// Set only when the pane names this execution; a placement alone is not occupancy.
    pub pane_id: Option<String>,
}

impl LifecycleRow {
    /// Its process is recorded as ended, or it was revoked before it ran: a
    /// restart's reserved successor whose launch was withheld never runs.
    pub fn history(&self) -> bool {
        self.execution.phase.is_over()
    }

    /// Launched but not attached yet.
    pub fn unjoined(&self) -> bool {
        self.execution.subject_id.is_none()
    }
}

/// An agent row: current facts, or the last-observed facts of a retained
/// association (marked via `retained`, never presented as current).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRow {
    pub pane_id: String,
    /// Whether this row is the one its tab is drawn as. A tab is not a row of its
    /// own, so the root row stands for it and a control aimed at the tab arrives
    /// through this flag.
    pub represents_tab: bool,
    pub workspace_id: String,
    pub workspace_label: Option<String>,
    pub tab_id: String,
    pub tab_label: Option<String>,
    /// The pane container this agent occupies, when Radar records one.
    pub container: Option<ContainerRef>,
    /// The name the row shows: a managed worker's published runtime label, a
    /// lead's published session name, or the reported title when the source
    /// publishes neither.
    pub title: String,
    /// Reported agent name (for example `pi`), if any.
    pub name: Option<String>,
    /// Runtime lifecycle as reported; never a semantic control state.
    pub status: Option<crate::model::RuntimeStatus>,
    /// The state this row presents: the activity state derived from the
    /// pane's own facts, per Herdsman's contract.
    pub state: crate::model::AgentState,
    /// `Some` when this row shows retained last-observed facts; the basis
    /// records why the association is believed to be at rest (or not).
    pub retained: Option<RetentionBasis>,
    pub session: Option<crate::model::SessionIdentity>,
    /// The exact, fresh session UUID from this agent's daemon registry context.
    /// Publisher task snapshots join only through this identity, never through
    /// the publisher's pane field or legacy lineage.
    pub session_uuid: Option<String>,
    /// What Herdsman publishes about this agent, as decoded. Presentation
    /// draws these as they are: a fact the source does not publish is absent,
    /// never defaulted and never derived here.
    pub facts: crate::model::HerdsmanFacts,
    /// The unresolved tasks this row projects to, from the one source that can
    /// speak for it (see [`TaskProjection`]). The row's task children are this
    /// same list, so the badge, the details and the rows drawn cannot disagree.
    pub tasks: TaskProjection,
    /// What the source last reported about the pane's foreground, when a live
    /// process was queried for this pane. `None` for a retained row (no live
    /// process to compare) and until a refresh has asked about the pane.
    pub foreground: Option<ForegroundEvidence>,
    /// The registration this row presents, on the daemon path. Its binding says
    /// whether the pane is proven; its channels carry each authority's freshness.
    pub registry: Option<RegistryView>,
    /// The intended restart or continuation failed; see the execution's `failed_intent`.
    pub intent_failed: bool,
}

impl AgentRow {
    /// Whether the row's pane is proven by an exact registration join. An
    /// unresolved row keeps its reported location for display only: it names no
    /// pane to focus or control, and takes no pane's foreground or tasks.
    pub fn joined(&self) -> bool {
        self.registry
            .as_ref()
            .is_none_or(|view| view.binding == Binding::Joined)
    }

    /// Whether this row is history rather than fleet: its subject's process is
    /// recorded as ended, or it joins no pane at all. The class decides what the
    /// ordinary views list, so it is stated once, from the same evidence the row
    /// draws.
    pub fn history(&self) -> bool {
        self.registry.as_ref().is_some_and(RegistryView::is_history)
    }

    /// How the foreground executable compares with the program installed now,
    /// when a live process was queried for this pane. A shell, an inconclusive
    /// foreground or no query at all yields nothing to claim.
    pub fn binary(&self) -> Option<&crate::model::BinaryIdentity> {
        match self.foreground.as_ref()? {
            ForegroundEvidence::NonShell { local, .. } => Some(&local.binary),
            _ => None,
        }
    }
}

/// An ordinary (non-agent) pane row, shown only when the user toggles
/// ordinary panes on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneRow {
    pub pane_id: String,
    /// Whether this row is the one its tab is drawn as.
    pub represents_tab: bool,
    pub workspace_id: String,
    pub workspace_label: Option<String>,
    pub tab_id: String,
    pub tab_label: Option<String>,
    /// The pane container Radar records for this place, when it records one.
    pub container: Option<ContainerRef>,
    /// What the pane is now: its own label, or the terminal title when the
    /// label is a session that has gone. Falls back to the pane id when the
    /// title only repeats the workspace it already sits under.
    pub title: String,
    /// `Some` when the pane's own label is a finished session's title — a
    /// provider title on a pane the runtime reports no agent for. The row is
    /// that session, marked `exited`, because the name is the only thing
    /// linking the pane to the work that was done in it; `title` says what the
    /// pane is instead.
    pub exited: Option<ExitedSession>,
    /// What the source last reported about the pane's foreground. `None` until
    /// a refresh asked, which is why an absent command reads as unavailable
    /// rather than as "nothing is running".
    pub foreground: Option<ForegroundEvidence>,
}

impl PaneRow {
    /// The command occupying the pane, when one is: the difference between a
    /// pane someone is working in and a shell nobody is using.
    pub fn command(&self) -> Option<String> {
        self.foreground
            .as_ref()
            .and_then(ForegroundEvidence::command_line)
    }

    /// How long the foreground command has been running, when this machine knows.
    pub fn running_for(&self) -> Option<Duration> {
        self.foreground
            .as_ref()
            .and_then(|evidence| evidence.local().running_for)
    }

    /// Whether the foreground program has taken the terminal over.
    pub fn terminal(&self) -> TerminalMode {
        self.foreground
            .as_ref()
            .map_or(TerminalMode::Unknown, |evidence| evidence.local().terminal)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeNode {
    pub row: TreeRow,
    pub children: Vec<TreeNode>,
}

/// The projected fleet tree: workspace roots in source order, agent children
/// nested by unambiguous ownership, ordinary panes appended per workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FleetTree {
    pub roots: Vec<TreeNode>,
}

impl FleetTree {
    /// Projects the current observation surface into rows.
    ///
    /// Pending or unavailable sources (no inventory) project to an empty
    /// tree. Ordinary-pane rows are always projected here; hiding them by
    /// default is the presentation/interaction layer's decision.
    pub fn build(state: &ObservationState) -> FleetTree {
        let Some(inventory) = state.inventory() else {
            return FleetTree::default();
        };

        // Radar's own identity for a container it recorded, and radar's own name
        // for one it created: an operator who labelled a workspace named it. A
        // workspace Radar never created keeps the backend's own label, and a
        // backend that names nothing keeps its ids.
        let workspaces = container_refs(inventory, Kind::Workspace);
        let panes = container_refs(inventory, Kind::Pane);
        let mut workspace_labels: HashMap<&str, &str> = inventory
            .workspaces
            .iter()
            .filter_map(|w| Some((w.workspace_id.as_str(), w.label.as_deref()?)))
            .collect();
        workspace_labels.extend(container_labels(inventory, Kind::Workspace));
        let tab_labels: HashMap<&str, &str> = inventory
            .tabs
            .iter()
            .filter_map(|t| Some((t.tab_id.as_str(), t.label.as_deref()?)))
            .collect();
        let places = Places {
            workspaces,
            panes,
            workspace_labels,
            tab_labels,
        };
        let workspace_numbers: HashMap<&str, u32> = inventory
            .workspaces
            .iter()
            .filter_map(|w| Some((w.workspace_id.as_str(), w.number?)))
            .collect();

        // First agent record per pane wins, matching FleetObservation::agent_on_pane.
        let mut agent_by_pane: HashMap<&str, &AgentObservation> = HashMap::new();
        for agent in &inventory.agents {
            agent_by_pane
                .entry(agent.location.pane_id.as_str())
                .or_insert(agent);
        }

        // History places nothing: only current evidence makes a workspace.
        let workspace_ids = workspace_id_order(state);

        // Phase 1: workspace roots with their agent rows (current, then
        // retained). `claimed` is global so a pane yields exactly one row in
        // the whole tree, whatever workspace its facts place it in.
        // Occupancy is the collector's answer; never re-derive it here.
        let executions: HashMap<
            &crate::identity::RegistrationId,
            &crate::model::ExecutionObservation,
        > = inventory
            .executions
            .iter()
            .map(|e| (&e.registration_id, e))
            .collect();
        let intent_failed = |agent: &AgentObservation| {
            executions
                .get(&agent.registry.agent.registration.registration_id)
                .is_some_and(|execution| execution.failed_intent.is_some())
        };
        let mut claimed: HashSet<&str> = HashSet::new();
        // Executions already shown as agent rows.
        let mut represented: HashSet<&crate::identity::RegistrationId> = HashSet::new();
        let mut roots: Vec<TreeNode> = Vec::new();
        let mut workspace_index: HashMap<&str, usize> = HashMap::new();
        // The tab row of each window drawn as a tab, by workspace and tab id.
        let mut tab_rows: HashMap<(String, String), usize> = HashMap::new();

        for workspace_id in &workspace_ids {
            let label = places.workspace_labels.get(workspace_id.as_str()).copied();
            let mut agents: Vec<(Nestable, String)> = Vec::new();

            // Only a joined registration is current, and it owns its pane.
            for agent in &inventory.agents {
                if agent.location.workspace_id != *workspace_id || agent.registry.is_history() {
                    continue;
                }
                let pane_id = agent.location.pane_id.as_str();
                if !claimed.insert(pane_id) {
                    continue; // duplicate agent record for an already-rowed pane
                }
                represented.insert(&agent.registry.agent.registration.registration_id);
                let mut node = agent_node(
                    agent,
                    None,
                    inventory.pane(pane_id),
                    state.foreground(pane_id).cloned(),
                    &places,
                );
                if let RowKind::Agent(row) = &mut node.row.kind {
                    row.intent_failed = intent_failed(agent);
                }
                agents.push((
                    Nestable {
                        node,
                        parent: parent_claim(agent),
                        registration_id: claimed_registration_id(agent),
                    },
                    agent.location.tab_id.clone(),
                ));
            }

            for (pane_id, retained) in state.retained() {
                let agent = &retained.observation;
                if agent.location.workspace_id != *workspace_id {
                    continue;
                }
                // A pane another registration occupies now is that registration's row.
                if inventory.pane(pane_id).is_some_and(|pane| {
                    pane.registration_id.as_ref().is_some_and(|occupant| {
                        occupant != &agent.registry.agent.registration.registration_id
                    })
                }) || !claimed.insert(pane_id.as_str())
                {
                    continue; // a current row already represents this pane
                }
                represented.insert(&agent.registry.agent.registration.registration_id);
                let pane = inventory.pane(pane_id);
                agents.push((
                    Nestable {
                        node: agent_node(
                            agent,
                            Some(retained.basis.clone()),
                            pane,
                            // A retained row has no live process: it is not shown
                            // staleness at all, whatever evidence the pane holds.
                            None,
                            &places,
                        ),
                        parent: parent_claim(agent),
                        registration_id: claimed_registration_id(agent),
                    },
                    agent.location.tab_id.clone(),
                ));
            }

            let (mut children, tabs) = nest_by_window(agents);
            for (tab, position) in tabs {
                tab_rows.insert((workspace_id.clone(), tab), position);
                mark_tab_root(&mut children[position]);
            }
            workspace_index.insert(workspace_id.as_str(), roots.len());
            roots.push(TreeNode {
                row: TreeRow {
                    id: RowId::Workspace(workspace_id.clone()),
                    kind: RowKind::Workspace {
                        workspace_id: workspace_id.clone(),
                        label: label
                            .map(str::to_string)
                            .or_else(|| unlabelled_workspace_name(workspace_id)),
                        number: workspace_numbers.get(workspace_id.as_str()).copied(),
                        container: places.workspaces.get(workspace_id.as_str()).cloned(),
                    },
                },
                children,
            });
        }

        // Phase 2: one row per pane no agent row claimed; an occupied pane is its
        // execution's row.
        let mut pane_seen: HashSet<&str> = HashSet::new();
        for pane in &inventory.panes {
            let pane_id = pane.location.pane_id.as_str();
            if claimed.contains(pane_id) || !pane_seen.insert(pane_id) {
                continue;
            }
            let Some(&root_index) = workspace_index.get(pane.location.workspace_id.as_str()) else {
                continue; // workspace_id_order covers every pane workspace
            };
            if let Some(execution) = pane
                .registration_id
                .as_ref()
                .and_then(|registration| executions.get(registration).copied())
                .filter(|execution| !represented.contains(&execution.registration_id))
            {
                represented.insert(&execution.registration_id);
                let window = (
                    pane.location.workspace_id.clone(),
                    pane.location.tab_id.clone(),
                );
                let siblings = match tab_rows.get(&window) {
                    Some(&position) => &mut roots[root_index].children[position].children,
                    None => &mut roots[root_index].children,
                };
                siblings.push(TreeNode {
                    row: execution_row(execution, inventory, Some(pane_id), None),
                    children: Vec::new(),
                });
                continue;
            }
            let pane_node = TreeNode {
                row: TreeRow {
                    id: RowId::Pane(pane_id.to_string()),
                    kind: RowKind::Pane(Box::new(PaneRow {
                        pane_id: pane_id.to_string(),
                        represents_tab: false,
                        workspace_id: pane.location.workspace_id.clone(),
                        workspace_label: places
                            .workspace_labels
                            .get(pane.location.workspace_id.as_str())
                            .map(|label| (*label).to_string()),
                        tab_id: pane.location.tab_id.clone(),
                        tab_label: places
                            .tab_labels
                            .get(pane.location.tab_id.as_str())
                            .map(|label| (*label).to_string()),
                        container: places.panes.get(pane_id).cloned(),
                        // The backend keeps the last title an agent set as the pane's
                        // label. When the pane reports no agent, that label is a
                        // finished session, not what the pane is now.
                        exited: pane
                            .label
                            .as_deref()
                            .filter(|label| crate::title::has_provider_prefix(label))
                            .map(|label| ExitedSession {
                                title: crate::title::display(label, None),
                                mark: crate::title::session_vendor(label),
                            }),
                        title: crate::title::pane_title(
                            pane.label.as_deref(),
                            pane.title.as_deref(),
                            places
                                .workspace_labels
                                .get(pane.location.workspace_id.as_str())
                                .copied(),
                            pane_id,
                        ),
                        // The process view reads this; it is absent until the
                        // source has been asked about this pane.
                        foreground: state.foreground(pane_id).cloned(),
                    })),
                },
                children: Vec::new(),
            };
            let window = (
                pane.location.workspace_id.clone(),
                pane.location.tab_id.clone(),
            );
            let siblings = match tab_rows.get(&window) {
                Some(&position) => &mut roots[root_index].children[position].children,
                None => &mut roots[root_index].children,
            };
            siblings.push(pane_node);
        }

        // History follows the workspaces and places nothing. A registration whose
        // execution ended is its subject's history; any other one that is history
        // keeps its own row.
        for agent in inventory
            .agents
            .iter()
            .filter(|agent| agent.registry.is_history())
        {
            let registration = &agent.registry.agent.registration.registration_id;
            if executions
                .get(registration)
                .is_some_and(|execution| execution.phase.is_over())
            {
                continue;
            }
            represented.insert(registration);
            let mut node = agent_node(agent, None, None, None, &places);
            if let RowKind::Agent(row) = &mut node.row.kind {
                row.intent_failed = intent_failed(agent);
            }
            roots.push(node);
        }

        // Executions no row showed: a live one is its own row, and the attempts of
        // one subject that are over are one row between them.
        let names: HashMap<&crate::identity::SubjectId, String> = inventory
            .agents
            .iter()
            .filter_map(|agent| {
                let subject = executions
                    .get(&agent.registry.agent.registration.registration_id)?
                    .subject_id
                    .as_ref()?;
                let name = agent
                    .registry
                    .agent
                    .registration
                    .label
                    .clone()
                    .or_else(|| agent.registry.agent.last_session_name())?;
                Some((subject, name))
            })
            .collect();
        let mut subjects: Vec<Vec<&crate::model::ExecutionObservation>> = Vec::new();
        let mut subject_index: HashMap<&crate::identity::SubjectId, usize> = HashMap::new();
        for execution in &inventory.executions {
            if represented.contains(&execution.registration_id) || execution.is_withdrawn_launch() {
                continue;
            }
            if !execution.phase.is_over() {
                roots.push(TreeNode {
                    row: execution_row(execution, inventory, None, None),
                    children: Vec::new(),
                });
                continue;
            }
            match execution.subject_id.as_ref() {
                Some(subject) => match subject_index.get(subject) {
                    Some(&index) => subjects[index].push(execution),
                    None => {
                        subject_index.insert(subject, subjects.len());
                        subjects.push(vec![execution]);
                    }
                },
                None => subjects.push(vec![execution]),
            }
        }
        for attempts in &subjects {
            roots.push(TreeNode {
                row: history_row(attempts, inventory, &names),
                children: Vec::new(),
            });
        }

        FleetTree { roots }
    }

    /// Attaches every agent row's task children from the bus state.
    ///
    /// Task rows are the one thing the observation alone cannot produce: a
    /// publisher's list is true only while its connection is open. They are
    /// therefore (re)attached whenever the bus state or the inventory changes,
    /// which is why this is separate from [`Self::build`] and why the app calls
    /// it on a bus event as well as on a refresh. Nothing else is touched:
    /// folds and selection are keyed by [`RowId`] and survive either way.
    pub fn attach_tasks(&mut self, bus: &TaskBoard) {
        for node in &mut self.roots {
            attach_node_tasks(node, bus);
        }
    }
}

fn execution_row(
    execution: &crate::model::ExecutionObservation,
    inventory: &crate::model::FleetObservation,
    occupied: Option<&str>,
    name: Option<&str>,
) -> TreeRow {
    let state = phase_label(execution.phase);
    let who = name
        .map(str::to_string)
        .or_else(|| {
            execution
                .subject_id
                .as_ref()
                .map(|subject| format!("subject {}", &subject.as_str()[..8]))
        })
        .or_else(|| {
            execution
                .placement
                .as_ref()
                .and_then(|placement| placement.pane())
                .map(|pane| format!("pane {}", crate::title::pane_handle(pane)))
        })
        .unwrap_or_else(|| format!("execution {}", &execution.registration_id.as_str()[..8]));
    let where_ = occupied
        .and_then(|pane| {
            inventory
                .panes
                .iter()
                .find(|pane_row| pane_row.location.pane_id.as_str() == pane)
        })
        .and_then(|pane| pane.label.clone());
    let title = match where_ {
        Some(label) => format!("{state} · {who} · {}", crate::title::display(&label, None)),
        None => format!("{state} · {who}"),
    };
    let title = match &execution.failed_intent {
        Some(_) => format!("{title} · intent failed"),
        None => title,
    };
    TreeRow {
        // Keyed by pane, so the row survives presence and a pane-reusing restart.
        id: match occupied {
            Some(pane) => RowId::Agent(pane.to_string()),
            None => RowId::Lifecycle(execution.registration_id.clone()),
        },
        kind: RowKind::Lifecycle(Box::new(LifecycleRow {
            execution: execution.clone(),
            title,
            pane_id: occupied.map(str::to_string),
        })),
    }
}

/// One subject's history: the attempts of it that are over, as one row.
///
/// Executions carry no order of their own, so the row presents an ended attempt
/// where there is one. It is named by the subject's published name where an
/// attempt's registration carries one.
fn history_row(
    attempts: &[&crate::model::ExecutionObservation],
    inventory: &crate::model::FleetObservation,
    names: &HashMap<&crate::identity::SubjectId, String>,
) -> TreeRow {
    let shown = attempts
        .iter()
        .find(|attempt| attempt.phase == crate::model::ExecutionPhase::Ended)
        .unwrap_or(&attempts[0]);
    let name = shown
        .subject_id
        .as_ref()
        .and_then(|subject| names.get(subject).map(String::as_str));
    let mut row = execution_row(shown, inventory, None, name);
    if let RowKind::Lifecycle(lifecycle) = &mut row.kind
        && attempts.len() > 1
    {
        lifecycle.title = format!("{} · {} attempts", lifecycle.title, attempts.len());
    }
    row
}

fn phase_label(phase: crate::model::ExecutionPhase) -> &'static str {
    use crate::model::ExecutionPhase;
    match phase {
        ExecutionPhase::Pending => "pending",
        ExecutionPhase::Starting => "starting",
        // A running execution is a row of its own only when no pane joins it.
        ExecutionPhase::Running => "unresolved",
        ExecutionPhase::Revoked => "revoked",
        ExecutionPhase::Ended => "ended",
    }
}

/// Workspace groups in source order: reported workspaces first, then any
/// workspace id referenced only by panes, agents or retained observations.
fn workspace_id_order(state: &ObservationState) -> Vec<String> {
    let Some(inventory) = state.inventory() else {
        return Vec::new();
    };
    let mut order: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let push = |id: &str, order: &mut Vec<String>, seen: &mut HashSet<String>| {
        if seen.insert(id.to_string()) {
            order.push(id.to_string());
        }
    };
    for workspace in &inventory.workspaces {
        push(&workspace.workspace_id, &mut order, &mut seen);
    }
    for pane in &inventory.panes {
        push(&pane.location.workspace_id, &mut order, &mut seen);
    }
    for agent in inventory
        .agents
        .iter()
        .filter(|agent| !agent.registry.is_history())
    {
        push(&agent.location.workspace_id, &mut order, &mut seen);
    }
    for retained in state.retained().values() {
        push(
            &retained.observation.location.workspace_id,
            &mut order,
            &mut seen,
        );
    }
    order
}

fn agent_node(
    agent: &AgentObservation,
    retained: Option<RetentionBasis>,
    pane: Option<&Pane>,
    foreground: Option<ForegroundEvidence>,
    places: &Places<'_>,
) -> TreeNode {
    let location = &agent.location;
    let registry = &agent.registry;
    let id = match registry.binding {
        Binding::Joined => RowId::Agent(location.pane_id.clone()),
        _ => RowId::Registered(registry.agent.registration.registration_id.clone()),
    };
    // The name a row shows is what Herdsman publishes for this agent — a
    // managed worker's runtime label, a lead's session name — and only then
    // the reported title. A known vendor prefix supplies the identity when
    // the report has none; the prefix itself is stripped from the words.
    let fallback = match &id {
        RowId::Registered(registration_id) => registration_id.to_string(),
        _ => location.pane_id.clone(),
    };
    let raw = agent
        .registry
        .agent
        .registration
        .label
        .clone()
        .or_else(|| pane.and_then(|pane| pane.display_name().map(str::to_string)))
        .unwrap_or(fallback);
    let title_provider = crate::title::session_provider(&raw);
    // The mark a row draws names the program it was registered under, so the
    // registration's source stands in for the name a backend used to report.
    let name = title_provider.map(str::to_string).or_else(|| {
        let source = &agent.registry.agent.registration.source;
        crate::theme::logo(Some(source)).map(|_| source.clone())
    });
    let displayed = crate::title::display(&raw, name.as_deref());
    let title = crate::title::strip_workspace_suffix(
        &displayed,
        places
            .workspace_labels
            .get(location.workspace_id.as_str())
            .copied(),
    )
    .to_string();
    TreeNode {
        row: TreeRow {
            id,
            kind: RowKind::Agent(Box::new(AgentRow {
                intent_failed: false,
                pane_id: location.pane_id.clone(),
                represents_tab: false,
                workspace_id: location.workspace_id.clone(),
                workspace_label: places
                    .workspace_labels
                    .get(location.workspace_id.as_str())
                    .map(|label| (*label).to_string()),
                tab_id: location.tab_id.clone(),
                tab_label: places
                    .tab_labels
                    .get(location.tab_id.as_str())
                    .map(|label| (*label).to_string()),
                container: places.panes.get(location.pane_id.as_str()).cloned(),
                title,
                name,
                status: agent.status.clone(),
                state: agent.state(),
                retained,
                session: agent.session.clone(),
                session_uuid: registry
                    .agent
                    .current_session_uuid()
                    .map(|session| session.as_str().to_string()),
                facts: agent.facts.clone(),
                // Filled by `FleetTree::attach_tasks`: the observation cannot
                // say what a publisher is connected with.
                tasks: TaskProjection::default(),
                foreground,
                registry: Some(registry.clone()),
            })),
        },
        children: Vec::new(),
    }
}

/// Recomputes one node's task children and every node's beneath it.
fn attach_node_tasks(node: &mut TreeNode, bus: &TaskBoard) {
    // Children first: a worker agent nested under this row owns its own tasks.
    for child in &mut node.children {
        attach_node_tasks(child, bus);
    }
    let RowKind::Agent(agent) = &node.row.kind else {
        return;
    };
    // An unresolved row's pane is only where a registration reported it, so a
    // bus session or token on that pane is not this row's task.
    if !agent.joined() {
        return;
    }
    let projected = project_tasks(
        &agent.pane_id,
        agent.session_uuid.as_deref(),
        &agent.facts,
        agent.retained.is_some(),
        bus,
    );
    // The task group follows the agent's own children — nested workers keep
    // their place — and is replaced wholesale, so a resolved task leaves no row
    // behind.
    node.children
        .retain(|child| !matches!(child.row.kind, RowKind::Tasks(_)));
    if !projected.tasks.is_empty() {
        node.children.push(TreeNode {
            row: TreeRow {
                id: RowId::Tasks(agent.pane_id.clone()),
                kind: RowKind::Tasks(Box::new(projected.clone())),
            },
            children: projected.tasks.iter().cloned().map(task_node).collect(),
        });
    }
    if let RowKind::Agent(agent) = &mut node.row.kind {
        agent.tasks = projected;
    }
}

/// One task's node: a leaf under its agent's task group.
fn task_node(task: TaskRow) -> TreeNode {
    TreeNode {
        row: TreeRow {
            id: RowId::Task(task.id.clone()),
            kind: RowKind::Task(Box::new(task)),
        },
        children: Vec::new(),
    }
}

/// The unresolved tasks an agent row projects to, from the one source that can
/// speak for it.
///
/// The join is the exact `pi_herdsman_session` UUID the source published for
/// this row. A publisher's `hello` pane is the fallback for a row that
/// publishes no UUID at all, and only while exactly one connected session names
/// that pane: an ambiguous fallback is no join rather than whichever entry
/// happened to come first. A matched list is authoritative, an empty list
/// included, so the pane's token ids are never unioned into it — they are the
/// fallback for a row no publisher matches.
fn project_tasks(
    pane_id: &str,
    session_uuid: Option<&str>,
    facts: &HerdsmanFacts,
    last_observed: bool,
    bus: &TaskBoard,
) -> TaskProjection {
    if let Some((session, held)) = matched_session(session_uuid, bus) {
        return TaskProjection {
            source: Some(TaskSource::Bus),
            tasks: held
                .tasks
                .iter()
                .map(|task| TaskRow {
                    id: TaskId {
                        owner: pane_id.to_string(),
                        session: Some(session.to_string()),
                        id: task.id.clone(),
                    },
                    phase: Some(task.state.to_string()),
                    source: TaskSource::Bus,
                    // A connected publisher is live even when the agent row
                    // itself is only retained: the bus is not the observation.
                    last_observed: false,
                    published: Some(task.clone()),
                })
                .collect(),
        };
    }
    let tasks = token_tasks(pane_id, session_uuid, facts, last_observed);
    TaskProjection {
        source: (!tasks.is_empty()).then_some(TaskSource::Tokens),
        tasks,
    }
}

/// The connected session whose list this row publishes, and the session UUID it
/// published it under.
///
/// The exact UUID first; the `hello` pane only for a row that publishes none,
/// and only when one connected session names that pane — two publishers naming
/// one pane are an ambiguity, not a coin toss.
fn matched_session<'a>(
    session_uuid: Option<&'a str>,
    bus: &'a TaskBoard,
) -> Option<(&'a str, &'a SessionTasks)> {
    let session = session_uuid?;
    bus.get(session).map(|held| (session, held))
}

/// The token fallback for a row no publisher matches: the pane's own unresolved
/// ids, each once, with the phase it published for that id.
///
/// The id set comes from [`HerdsmanFacts::background_task_ids`], so the
/// fallback rows are exactly the set the activity derivation sees. A phase is
/// recovered here from the published `<id>:<phase>` entry, split at its last
/// colon like the model splits it: an id published without a phase has none,
/// and a phase word Radar does not know is kept as published.
fn token_tasks(
    pane_id: &str,
    session_uuid: Option<&str>,
    facts: &HerdsmanFacts,
    last_observed: bool,
) -> Vec<TaskRow> {
    facts
        .background_task_ids()
        .into_iter()
        .map(|id| TaskRow {
            id: TaskId {
                owner: pane_id.to_string(),
                session: session_uuid.map(str::to_string),
                id: id.to_string(),
            },
            phase: published_phase(&facts.background_tasks, id),
            source: TaskSource::Tokens,
            last_observed,
            // The tokens carry no detail: a token-only row has no command, no
            // age and no exit code to show, and nothing is invented here.
            published: None,
        })
        .collect()
}

/// The phase published for `id` in an `<id>:<phase>` entry, where there is one.
fn published_phase(entries: &[String], id: &str) -> Option<String> {
    entries
        .iter()
        .find_map(|entry| match entry.rsplit_once(':') {
            Some((entry_id, phase)) if entry_id == id => Some(phase.to_string()),
            _ => None,
        })
}

/// Nests one workspace's agents by window. A window whose agents have exactly one
/// root, an agent with no owner in that window, is drawn as a tab: that agent's row
/// is the tab and the window's other agents nest beneath it. Any other window keeps
/// its agents flat beneath the workspace, in original row order.
///
/// Returns the workspace's children and, for each tab row, its tab id and position.
fn nest_by_window(agents: Vec<(Nestable, String)>) -> (Vec<TreeNode>, Vec<(String, usize)>) {
    let mut slots: Vec<Option<Nestable>> = Vec::with_capacity(agents.len());
    let mut windows: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, (nestable, tab)) in agents.into_iter().enumerate() {
        match windows.iter_mut().find(|(window, _)| *window == tab) {
            Some((_, members)) => members.push(index),
            None => windows.push((tab, vec![index])),
        }
        slots.push(Some(nestable));
    }

    // Each entry: the position of the window's first agent, the tab id when the
    // node is a window's tab row, and the node.
    let mut placed: Vec<(usize, Option<String>, TreeNode)> = Vec::new();
    for (tab, members) in windows {
        let first = members[0];
        let group: Vec<Nestable> = members
            .iter()
            .map(|&index| slots[index].take().expect("each agent is grouped once"))
            .collect();
        let mut roots = nest(group);
        if roots.len() == 1 {
            placed.push((first, Some(tab), roots.remove(0)));
        } else {
            placed.extend(roots.into_iter().map(|node| (first, None, node)));
        }
    }
    placed.sort_by_key(|(first, _, _)| *first);

    let mut children = Vec::with_capacity(placed.len());
    let mut tabs = Vec::new();
    for (_, tab, node) in placed {
        if let Some(tab) = tab {
            tabs.push((tab, children.len()));
        }
        children.push(node);
    }
    (children, tabs)
}

/// Marks the row a tab is drawn as, once nesting has decided which row that is.
///
/// Only a window whose rows collapse to a single root is drawn as a tab, so this
/// is the only row that stands for one; every other pane is its own pane.
fn mark_tab_root(node: &mut TreeNode) {
    match &mut node.row.kind {
        RowKind::Agent(agent) => agent.represents_tab = true,
        RowKind::Pane(pane) => pane.represents_tab = true,
        RowKind::Workspace { .. }
        | RowKind::Task(_)
        | RowKind::Tasks(_)
        | RowKind::Lifecycle(_) => {}
    }
}

/// One agent row as nesting needs it: the node itself, the parent its spawn edge
/// names, and the registration id a child names it by. A row that is not the one
/// claimed must not be linked by accident.
struct Nestable {
    node: TreeNode,
    parent: Option<crate::identity::RegistrationId>,
    registration_id: crate::identity::RegistrationId,
}

/// What a row claims as its parent.
///
/// A managed child's parent is the daemon's own spawn edge: Radar recorded which
/// registration launched it, and that edge is the durable relationship. A
/// registration with no edge nests nowhere.
fn parent_claim(agent: &AgentObservation) -> Option<crate::identity::RegistrationId> {
    agent
        .registry
        .spawn
        .as_ref()
        .map(|spawn| spawn.parent.clone())
}

/// The registration id a row is addressed by.
fn claimed_registration_id(agent: &AgentObservation) -> crate::identity::RegistrationId {
    agent.registry.agent.registration.registration_id.clone()
}

/// Nests agent rows under unambiguous owners within the same group and returns the
/// rest as roots, in original row order.
///
/// A link is used only when exactly one agent in the group is the parent this row's
/// spawn edge names, and the link is not self-referential; cycles are then broken
/// by dropping every edge inside the cycle (all members stay visible as roots, per
/// the spec fallback).
fn nest(mut agents: Vec<Nestable>) -> Vec<TreeNode> {
    let count = agents.len();
    if count == 0 {
        return Vec::new();
    }

    let mut by_registration_id: HashMap<&crate::identity::RegistrationId, Vec<usize>> =
        HashMap::new();
    for (index, nestable) in agents.iter().enumerate() {
        by_registration_id
            .entry(&nestable.registration_id)
            .or_default()
            .push(index);
    }

    // Hidden history hides its subtree, so a live row never nests under it.
    let history: Vec<bool> = agents
        .iter()
        .map(|nestable| matches!(&nestable.node.row.kind, RowKind::Agent(agent) if agent.history()))
        .collect();
    let mut parent: Vec<Option<usize>> = vec![None; count];
    for (index, nestable) in agents.iter().enumerate() {
        let owners = nestable
            .parent
            .as_ref()
            .and_then(|registration_id| by_registration_id.get(registration_id));
        if let Some(owners) = owners
            && owners.len() == 1
            && owners[0] != index
            && (history[index] || !history[owners[0]])
        {
            parent[index] = Some(owners[0]);
        }
    }
    remove_cycles(&mut parent);

    let mut children_of: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut roots: Vec<usize> = Vec::new();
    for (index, owner) in parent.iter().enumerate() {
        match owner {
            Some(owner) => children_of[*owner].push(index),
            None => roots.push(index),
        }
    }

    let mut slots: Vec<Option<TreeNode>> = agents
        .drain(..)
        .map(|nestable| Some(nestable.node))
        .collect();
    fn assemble(
        index: usize,
        slots: &mut [Option<TreeNode>],
        children_of: &mut [Vec<usize>],
    ) -> TreeNode {
        let mut node = slots[index].take().expect("each node assembled once");
        for child in std::mem::take(&mut children_of[index]) {
            node.children.push(assemble(child, slots, children_of));
        }
        node
    }
    roots
        .into_iter()
        .map(|root| assemble(root, &mut slots, &mut children_of))
        .collect()
}

/// The container identities of one kind, keyed by the handle the backend knows it
/// by.
///
/// A container this daemon removed is not offered as an identity: its handle may
/// belong to a later backend instance that is not the container recorded here. One
/// with no binding has no handle to be keyed by.
fn container_refs(inventory: &FleetObservation, kind: Kind) -> HashMap<&str, ContainerRef> {
    inventory
        .containers
        .iter()
        .filter(|container| container.kind == kind && container.removed_at.is_none())
        .filter_map(|container| {
            let binding = container.binding.as_ref()?;
            Some((
                binding.handle.as_str(),
                ContainerRef {
                    container_id: container.container_id.clone(),
                    kind: container.kind,
                    handle: binding.handle.clone(),
                    recipe: container.recipe,
                    unresolved: container.unresolved.clone(),
                },
            ))
        })
        .collect()
}

/// The recorded label of every container of one kind, keyed by the handle the
/// backend knows it by.
///
/// A container this daemon removed names nothing: its handle may belong to a
/// later backend instance that is not the container recorded here. One with no
/// binding has no handle to be grouped by, and one with no label names nothing.
fn container_labels(inventory: &FleetObservation, kind: Kind) -> HashMap<&str, &str> {
    inventory
        .containers
        .iter()
        .filter(|container| container.kind == kind && container.removed_at.is_none())
        .filter_map(|container| {
            let binding = container.binding.as_ref()?;
            Some((binding.handle.as_str(), container.label.as_deref()?))
        })
        .collect()
}

/// Drops every parent edge that lies on a cycle (DFS gray-edge detection).
///
/// Iterative rather than recursive: a pathological source could report a very
/// long ownership chain.
fn remove_cycles(parent: &mut [Option<usize>]) {
    const UNVISITED: u8 = 0;
    const ON_WALK: u8 = 1;
    const DONE: u8 = 2;

    let mut color = vec![UNVISITED; parent.len()];
    let mut path: Vec<usize> = Vec::new();
    for start in 0..parent.len() {
        if color[start] != UNVISITED {
            continue;
        }
        // Walk the parent chain, colouring as we go.
        let mut node = start;
        loop {
            color[node] = ON_WALK;
            path.push(node);
            let Some(owner) = parent[node] else { break };
            match color[owner] {
                UNVISITED => node = owner,
                ON_WALK => {
                    // `owner` is on this walk: every edge from it back to here
                    // closes a cycle. Drop them so those members stay visible
                    // as flat rows instead of nesting unsafely.
                    let start = path
                        .iter()
                        .position(|&entry| entry == owner)
                        .expect("owner is on the walk");
                    for &member in &path[start..] {
                        parent[member] = None;
                    }
                    break;
                }
                _ => break,
            }
        }
        for &member in &path {
            color[member] = DONE;
        }
        path.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A workspace the backend names nothing shows its own id, never the whole
    /// handle, which would name the adapter and the server instead.
    #[test]
    fn a_workspace_the_backend_names_nothing_shows_its_own_id_not_a_handle() {
        assert_eq!(
            unlabelled_workspace_name("tmux:radar:$0").as_deref(),
            Some("$0")
        );
        assert_eq!(unlabelled_workspace_name("wA"), None);
        assert_eq!(unlabelled_workspace_name("tmux:radar:"), None);
    }
    use crate::control_plane::containers::{Binding as ContainerBinding, PublicContainer};
    use crate::model::{FleetObservation, Location, RuntimeStatus, Tab, Workspace};

    fn fixture_state() -> ObservationState {
        let mut state = ObservationState::new();
        state.apply_success(crate::model::testing::fleet());
        state
    }

    /// A container as the daemon reads one out: a workspace it created, with its
    /// own label for the handle the backend knows it by.
    fn workspace_container(
        id: &str,
        handle: &str,
        label: &str,
        removed: Option<&str>,
    ) -> PublicContainer {
        PublicContainer {
            container_id: id.to_string(),
            kind: Kind::Workspace,
            parent: None,
            label: Some(label.to_string()),
            created_by: None,
            recipe: false,
            binding: Some(ContainerBinding {
                backend: "fake".into(),
                incarnation: None,
                handle: handle.to_string(),
            }),
            created_at: "2026-01-01T00:00:00.000Z".into(),
            observed_at: None,
            unresolved: None,
            removed_at: removed.map(str::to_string),
        }
    }

    #[test]
    fn a_recorded_container_names_its_group_and_a_removed_one_names_nothing() {
        let mut observation = FleetObservation {
            focus: Default::default(),
            workspaces: vec![Workspace {
                workspace_id: "wA".into(),
                label: Some("backend-name".into()),
                number: Some(1),
                session_path: None,
            }],
            tabs: Vec::new(),
            panes: Vec::new(),
            agents: Vec::new(),
            containers: Vec::new(),
            executions: Vec::new(),
        };
        let mut state = ObservationState::new();
        state.apply_success(observation.clone());
        let named = |state: &ObservationState| {
            flatten(&FleetTree::build(state))
                .first()
                .expect("a workspace root")
                .2
                .clone()
        };
        assert_eq!(
            named(&state),
            "backend-name",
            "a workspace Radar never created keeps the backend's own name"
        );

        observation.containers = vec![workspace_container("c1", "wA", "work", None)];
        state.apply_success(observation.clone());
        assert_eq!(
            named(&state),
            "work",
            "the container Radar created names the group it binds"
        );

        observation.containers = vec![workspace_container(
            "c1",
            "wA",
            "work",
            Some("2026-01-01T00:00:01.000Z"),
        )];
        state.apply_success(observation);
        assert_eq!(
            named(&state),
            "backend-name",
            "a removed container's label does not name whatever holds its handle now"
        );
    }

    /// A pane container bound to the handle the backend knows the pane by.
    fn pane_container(id: &str, handle: &str, removed: Option<&str>) -> PublicContainer {
        PublicContainer {
            container_id: id.to_string(),
            kind: Kind::Pane,
            parent: None,
            label: None,
            created_by: None,
            recipe: false,
            binding: Some(ContainerBinding {
                backend: "fake".into(),
                incarnation: None,
                handle: handle.to_string(),
            }),
            created_at: "2026-01-01T00:00:00.000Z".into(),
            observed_at: None,
            unresolved: None,
            removed_at: removed.map(str::to_string),
        }
    }

    #[test]
    fn rows_carry_the_container_radar_records_for_their_place() {
        let mut observation = FleetObservation {
            focus: Default::default(),
            workspaces: vec![Workspace {
                workspace_id: "wA".into(),
                label: None,
                number: Some(1),
                session_path: None,
            }],
            tabs: vec![Tab {
                tab_id: "wA:t1".into(),
                workspace_id: "wA".into(),
                label: None,
                number: Some(1),
            }],
            panes: vec![Pane {
                location: Location {
                    workspace_id: "wA".into(),
                    tab_id: "wA:t1".into(),
                    pane_id: "wA:p1".into(),
                },
                label: None,
                title: None,
                current_path: None,
                registration_id: None,
            }],
            agents: Vec::new(),
            containers: vec![
                workspace_container("c1", "wA", "work", None),
                pane_container("c2", "wA:p1", None),
            ],
            executions: Vec::new(),
        };
        let mut state = ObservationState::new();
        state.apply_success(observation.clone());
        let tree = FleetTree::build(&state);

        match &node(&tree, &RowId::Workspace("wA".into())).row.kind {
            RowKind::Workspace { container, .. } => {
                let container = container.as_ref().expect("the workspace container");
                assert_eq!(container.container_id, "c1");
                assert_eq!(container.handle, "wA");
            }
            other => panic!("a workspace group: {other:?}"),
        }
        match &node(&tree, &RowId::Pane("wA:p1".into())).row.kind {
            RowKind::Pane(pane) => {
                let container = pane.container.as_ref().expect("the pane container");
                assert_eq!(container.container_id, "c2");
                assert_eq!(container.handle, "wA:p1");
                assert!(!container.recipe, "no recipe was held for this pane");
            }
            other => panic!("a pane row: {other:?}"),
        }

        // A container the daemon removed is not the identity of whatever holds its
        // handle now: the row shows a place this daemon records nothing for.
        observation.containers = vec![pane_container(
            "c2",
            "wA:p1",
            Some("2026-01-01T00:00:01.000Z"),
        )];
        state.apply_success(observation);
        let tree = FleetTree::build(&state);
        match &node(&tree, &RowId::Pane("wA:p1".into())).row.kind {
            RowKind::Pane(pane) => assert!(pane.container.is_none(), "{pane:?}"),
            other => panic!("a pane row: {other:?}"),
        }
    }

    /// (depth, row id, title) for every node in source order.
    fn flatten(tree: &FleetTree) -> Vec<(usize, RowId, String)> {
        fn walk(nodes: &[TreeNode], depth: usize, out: &mut Vec<(usize, RowId, String)>) {
            for node in nodes {
                out.push((depth, node.row.id.clone(), node.row.title().to_string()));
                walk(&node.children, depth + 1, out);
            }
        }
        let mut out = Vec::new();
        walk(&tree.roots, 0, &mut out);
        out
    }

    fn node<'a>(tree: &'a FleetTree, id: &RowId) -> &'a TreeNode {
        fn find<'a>(nodes: &'a [TreeNode], id: &RowId) -> Option<&'a TreeNode> {
            for node in nodes {
                if &node.row.id == id {
                    return Some(node);
                }
                if let Some(found) = find(&node.children, id) {
                    return Some(found);
                }
            }
            None
        }
        find(&tree.roots, id).expect("row present")
    }

    fn pane(pane_id: &str, tab_id: &str) -> Pane {
        Pane {
            location: Location {
                workspace_id: "wA".into(),
                tab_id: tab_id.into(),
                pane_id: pane_id.into(),
            },
            label: None,
            title: None,
            current_path: None,
            registration_id: None,
        }
    }

    /// A projected registration: a row joined to `pane`, carrying Radar's spawn
    /// edge when the daemon launched it as a child.
    fn registered_agent(
        registration_id: &str,
        pane_id: &str,
        tab_id: &str,
        spawn_parent: Option<&str>,
    ) -> AgentObservation {
        let registry: RegistryView = serde_json::from_value(serde_json::json!({
            "agent": {
                "registration": {
                    "version": 1,
                    "registration_id": registration_id,
                    "registered_at": "2026-01-01T00:00:00.000Z",
                    "source": "herdsman",
                    "incarnation": "11111111-1111-4111-8111-111111111111",
                    "location": {
                        "backend": "tmux",
                        "instance": "radar",
                        "workspace": "wA",
                        "tab": tab_id,
                        "pane": pane_id
                    },
                    "process_claimed": false,
                    "launch": {"available": false}
                },
                "process": {"claimed": false, "verification": "unavailable"},
                "execution": null,
                "assignment": null,
                "facts": null
            },
            "binding": "joined",
            "spawn": spawn_parent.map(|parent| serde_json::json!({
                "parent": parent,
                "request_id": "r1",
                "subject_id": null,
                "child_source": null,
                "child_incarnation": null,
                "state": "bound"
            })),
            "managed": null
        }))
        .expect("a projected registration fixture");
        AgentObservation {
            location: Location {
                workspace_id: "wA".into(),
                tab_id: tab_id.into(),
                pane_id: pane_id.into(),
            },
            status: Some(RuntimeStatus::Idle),
            session: None,
            facts: HerdsmanFacts::default(),
            registry,
        }
    }

    /// One workspace and one window holding two panes, so the only thing that
    /// decides nesting is what the two rows claim as a parent.
    fn two_agent_window(agents: Vec<AgentObservation>) -> ObservationState {
        let mut state = ObservationState::new();
        state.apply_success(FleetObservation {
            focus: Default::default(),
            workspaces: vec![Workspace {
                workspace_id: "wA".into(),
                label: Some("work".into()),
                number: Some(0),
                session_path: None,
            }],
            tabs: vec![Tab {
                tab_id: "wA:t1".into(),
                workspace_id: "wA".into(),
                label: None,
                number: Some(0),
            }],
            panes: vec![pane("wA:p1", "wA:t1"), pane("wA:p2", "wA:t1")],
            agents,
            containers: Vec::new(),
            executions: Vec::new(),
        });
        state
    }

    #[test]
    fn a_restarted_agent_is_its_window_row_beside_its_ended_predecessor() {
        const PREDECESSOR: &str = "00000000-0000-4000-8000-0000000000e1";
        const SUCCESSOR: &str = "00000000-0000-4000-8000-0000000000e2";
        let mut predecessor = registered_agent(PREDECESSOR, "wA:p1", "wA:t1", None);
        predecessor.registry.binding =
            Binding::Unjoined(crate::registry_observation::Unjoined::IdentityMismatch);
        let successor = registered_agent(SUCCESSOR, "wA:p1", "wA:t1", Some(PREDECESSOR));
        let tree = FleetTree::build(&two_agent_window(vec![predecessor, successor]));
        let workspace = &tree.roots[0];
        let row = workspace
            .children
            .iter()
            .find(|child| child.row.id == RowId::Agent("wA:p1".into()))
            .expect("the live successor is a row of the workspace, not hidden beneath its history");
        let RowKind::Agent(agent) = &row.row.kind else {
            panic!("an agent row");
        };
        assert!(
            agent.represents_tab,
            "an unresolved registration is no member of the window"
        );
        assert!(
            !row.children.iter().any(|child| matches!(
                &child.row.id,
                RowId::Registered(id) if id.as_str() == PREDECESSOR
            )),
            "the ended predecessor does not nest beneath it either"
        );
    }

    #[test]
    fn a_live_child_is_never_nested_under_a_parent_that_ended() {
        const PARENT: &str = "00000000-0000-4000-8000-0000000000e3";
        const CHILD: &str = "00000000-0000-4000-8000-0000000000e4";
        let mut parent = registered_agent(PARENT, "wA:p1", "wA:t1", None);
        parent.registry.managed = Some(crate::registry_observation::ManagedSubject {
            subject_id: crate::identity::SubjectId::random(),
            claim_id: crate::identity::ClaimId::random(),
            process: crate::model::ProcessIdentity {
                boot_id: "boot".into(),
                pid: 1,
                start_ticks: 1,
            },
            metadata: Default::default(),
            child_close: None,
            state: crate::control_plane::lifecycle::State::Bound,
            session: None,
            ended: true,
        });
        let child = registered_agent(CHILD, "wA:p2", "wA:t1", Some(PARENT));
        let tree = FleetTree::build(&two_agent_window(vec![parent, child]));
        assert!(
            tree.roots[0]
                .children
                .iter()
                .any(|row| row.row.id == RowId::Agent("wA:p2".into())),
            "the default view hides history with its subtree, so the live child stays a row of its own"
        );
    }

    #[test]
    fn a_bolt_title_selects_the_pi_bolt_row_identity() {
        let mut agent = registered_agent(
            "00000000-0000-4000-9df1-b3bfe1a3bd2a",
            "wA:p1",
            "wA:t1",
            None,
        );
        agent.registry.agent.registration.label = Some("Bolt - Inspect Bifrost".into());

        let tree = FleetTree::build(&two_agent_window(vec![agent]));
        let row = node(&tree, &RowId::Agent("wA:p1".into()));
        let RowKind::Agent(agent) = &row.row.kind else {
            panic!("expected agent row")
        };
        assert_eq!(agent.name.as_deref(), Some("pi-bolt"));
        assert_eq!(agent.title, "Inspect Bifrost");
    }

    #[test]
    fn a_managed_child_nests_under_the_registration_its_spawn_edge_names() {
        // Neither row publishes a lineage, which is the shape a managed launch
        // produces: the daemon's own spawn edge is the only parent relationship,
        // and the child must still nest under the parent it names.
        let state = two_agent_window(vec![
            registered_agent(
                "00000000-0000-4000-a867-8ccab8ecaaaa",
                "wA:p1",
                "wA:t1",
                None,
            ),
            registered_agent(
                "00000000-0000-4000-96a1-9730cb1b564c",
                "wA:p2",
                "wA:t1",
                Some("00000000-0000-4000-a867-8ccab8ecaaaa"),
            ),
        ]);
        let tree = FleetTree::build(&state);

        let parent = node(&tree, &RowId::Agent("wA:p1".into()));
        assert_eq!(
            parent
                .children
                .iter()
                .map(|child| child.row.id.clone())
                .collect::<Vec<_>>(),
            vec![RowId::Agent("wA:p2".into())],
            "the child nests under the parent its edge names"
        );
        // One root in the window: the parent's row is the window's tab.
        assert_eq!(tree.roots[0].children.len(), 1);
        assert_eq!(
            tree.roots[0].children[0].row.id,
            RowId::Agent("wA:p1".into())
        );
    }

    #[test]
    fn a_child_whose_parent_is_not_here_stays_flat() {
        // The edge names a registration this window does not hold: the child is
        // its own root rather than being hung on an unrelated row.
        let state = two_agent_window(vec![
            registered_agent(
                "00000000-0000-4000-a867-8ccab8ecaaaa",
                "wA:p1",
                "wA:t1",
                None,
            ),
            registered_agent(
                "00000000-0000-4000-96a1-9730cb1b564c",
                "wA:p2",
                "wA:t1",
                Some("00000000-0000-4000-963a-a494a7e4b63d"),
            ),
        ]);
        let tree = FleetTree::build(&state);

        let parent = node(&tree, &RowId::Agent("wA:p1".into()));
        assert!(parent.children.is_empty(), "no invented parent link");
        assert_eq!(tree.roots[0].children.len(), 2, "both rows stay visible");
    }

    #[test]
    fn nests_owner_across_tabs_and_keeps_tab_detail() {
        let tree = FleetTree::build(&fixture_state());

        let rows = flatten(&tree);
        // Two workspace roots.
        assert_eq!(
            rows.iter()
                .filter(|(depth, ..)| *depth == 0)
                .map(|(_, id, _)| id.clone())
                .collect::<Vec<_>>(),
            vec![RowId::Workspace("wA".into()), RowId::Workspace("wB".into())]
        );

        // An owner in another window is not used for nesting: the worker is
        // the only agent in its own window, so it is that window's tab.
        let owner = node(&tree, &RowId::Agent("wA:p1".into()));
        assert!(
            !owner
                .children
                .iter()
                .any(|child| child.row.id == RowId::Agent("wA:p2".into())),
            "worker does not nest under an owner in another window"
        );
        let worker = node(&tree, &RowId::Agent("wA:p2".into()));
        match &worker.row.kind {
            RowKind::Agent(agent) => {
                assert_eq!(agent.workspace_id, "wA");
                assert_eq!(agent.tab_id, "wA:t2");
                assert_eq!(agent.tab_label.as_deref(), Some("agent tab"));
            }
            other => panic!("expected agent row, got {other:?}"),
        }
        // The owner is not itself nested: its parent link is absent.
        assert_eq!(
            tree.roots[0].children[0].row.id,
            RowId::Agent("wA:p1".into())
        );
    }

    #[test]
    fn a_window_with_one_root_agent_is_a_tab_that_holds_its_other_agents() {
        // Move the worker into its owner's window: the owner has no owner in that
        // window, so it is the window's root and the tab, and the worker nests
        // beneath it.
        let mut observation = crate::model::testing::fleet();
        for agent in &mut observation.agents {
            if agent.location.pane_id == "wA:p2" {
                agent.location.tab_id = "wA:t1".into();
            }
        }
        let mut state = ObservationState::new();
        state.apply_success(observation);
        let tree = FleetTree::build(&state);

        let tab = node(&tree, &RowId::Agent("wA:p1".into()));
        assert!(
            tab.children
                .iter()
                .any(|child| child.row.id == RowId::Agent("wA:p2".into())),
            "the window's other agent nests beneath its tab"
        );
        assert!(
            tab.children
                .iter()
                .any(|child| child.row.id == RowId::Pane("wA:p3".into())),
            "an ordinary pane of the window nests beneath its tab"
        );
        let workspace = node(&tree, &RowId::Workspace("wA".into()));
        assert!(
            !workspace
                .children
                .iter()
                .any(|child| child.row.id == RowId::Agent("wA:p2".into())),
            "the nested agent is not also a workspace child"
        );
    }

    #[test]
    fn a_window_with_two_unowned_agents_stays_flat() {
        // Both agents are roots of the window and neither owns the other, so the
        // window has no single identity and its agents stay flat beneath the
        // workspace.
        let mut observation = crate::model::testing::fleet();
        for agent in &mut observation.agents {
            if agent.location.pane_id == "wA:p2" {
                agent.location.tab_id = "wA:t1".into();
                // Neither row claims the other: no edge, no nesting.
                agent.registry.spawn = None;
            }
        }
        let mut state = ObservationState::new();
        state.apply_success(observation);
        let tree = FleetTree::build(&state);

        let workspace = node(&tree, &RowId::Workspace("wA".into()));
        for id in ["wA:p1", "wA:p2"] {
            assert!(
                workspace
                    .children
                    .iter()
                    .any(|child| child.row.id == RowId::Agent(id.into())),
                "{id} stays a flat child of the workspace"
            );
        }
    }

    #[test]
    fn unavailable_ownership_stays_at_workspace_root() {
        let tree = FleetTree::build(&fixture_state());

        // The monitor agent reports no lineage: visible, flat, no fabrication.
        let monitor_parent = tree
            .roots
            .iter()
            .find_map(|root| {
                root.children
                    .iter()
                    .find(|child| child.row.id == RowId::Agent("wA:p5".into()))
            })
            .expect("monitor row exists");
        assert_eq!(monitor_parent.row.id, RowId::Agent("wA:p5".into()));
    }

    #[test]
    fn an_unsafe_spawn_edge_falls_back_to_a_flat_row() {
        // One workspace, four unsafe edges plus one valid one for contrast.
        let agent = |pane: &str, parent: Option<&str>| {
            // p3 and p4 both answer to "dup", which p2's edge names: two
            // possible parents, so that edge is left flat.
            AgentObservation {
                location: Location {
                    workspace_id: "wX".into(),
                    tab_id: "wX:t1".into(),
                    pane_id: pane.into(),
                },
                status: Some(RuntimeStatus::Idle),
                session: None,
                facts: crate::model::HerdsmanFacts::default(),
                registry: crate::registry_observation::RegistryView {
                    agent: registered_agent(
                        if matches!(pane, "wX:p3" | "wX:p4") {
                            crate::test_support::registration_id("dup")
                        } else {
                            crate::test_support::registration_id(&format!("reg-{pane}"))
                        }
                        .as_str(),
                        pane,
                        "wX:t1",
                        None,
                    )
                    .registry
                    .agent,
                    binding: crate::registry_observation::Binding::Joined,
                    spawn: parent.map(|parent| crate::registry_observation::SpawnBinding {
                        parent: crate::identity::RegistrationId::parse(
                            &crate::test_support::registration_id(parent),
                        )
                        .expect("fixture registration"),
                        request_id: format!("req-{pane}"),
                        registration_id: None,
                        child_source: None,
                        child_incarnation: None,
                        state: crate::control_plane::registry::SpawnState::Bound,
                    }),
                    managed: None,
                },
            }
        };
        let observation = FleetObservation {
            focus: Default::default(),
            containers: Vec::new(),
            executions: Vec::new(),
            workspaces: vec![Workspace {
                workspace_id: "wX".into(),
                label: Some("mixed".into()),
                number: None,
                session_path: None,
            }],
            tabs: vec![Tab {
                tab_id: "wX:t1".into(),
                workspace_id: "wX".into(),
                label: None,
                number: None,
            }],
            panes: ["p1", "p2", "p3", "p4", "p5", "p6", "p7"]
                .iter()
                .map(|pane| crate::model::Pane {
                    location: Location {
                        workspace_id: "wX".into(),
                        tab_id: "wX:t1".into(),
                        pane_id: format!("wX:{pane}"),
                    },
                    label: None,
                    title: None,
                    current_path: None,
                    registration_id: None,
                })
                .collect(),
            agents: vec![
                // p1: a parent no row claims (absent owner).
                agent("wX:p1", Some("reg-90")),
                // p2 names a registration two rows both answer to.
                agent("wX:p2", Some("dup")),
                agent("wX:p3", None),
                agent("wX:p4", None),
                // p5 <-> p6: ownership cycle.
                agent("wX:p5", Some("reg-wX:p6")),
                agent("wX:p6", Some("reg-wX:p5")),
                // p7: an unambiguous link onto p1, which no other row claims.
                agent("wX:p7", Some("reg-wX:p1")),
            ],
        };
        let mut state = ObservationState::new();
        state.apply_success(observation);
        let tree = FleetTree::build(&state);

        let root_ids: Vec<RowId> = tree.roots[0]
            .children
            .iter()
            .map(|child| child.row.id.clone())
            .collect();
        // Unsafe links stay visible without fabricated nesting…
        for flat in ["wX:p1", "wX:p2", "wX:p3", "wX:p4", "wX:p5", "wX:p6"] {
            assert!(
                root_ids.contains(&RowId::Agent(flat.into())),
                "{flat} must be a flat workspace-root row"
            );
        }
        // …while the one unambiguous link still nests (p7 under p1).
        let p1 = node(&tree, &RowId::Agent("wX:p1".into()));
        assert!(
            p1.children
                .iter()
                .any(|child| child.row.id == RowId::Agent("wX:p7".into()))
        );
    }

    #[test]
    fn owner_in_another_workspace_is_not_nested() {
        let mut state = fixture_state();
        // Move the worker's ownership link to a session owned in workspace wB
        // (the reviewer's), which must not nest across workspaces.
        let mut observation = crate::model::testing::fleet();
        // The reviewer in wB carries session 9999… as identity, not lineage;
        // give it lineage so an owner physically exists — in another workspace.
        let reviewer = observation
            .agents
            .iter_mut()
            .find(|agent| agent.location.pane_id == "wB:p1")
            .expect("reviewer");
        reviewer.registry.agent.registration.registration_id =
            crate::identity::RegistrationId::random();
        state.apply_success(observation);
        let tree = FleetTree::build(&state);

        let w_a = tree
            .roots
            .iter()
            .find(|root| root.row.id == RowId::Workspace("wA".into()))
            .expect("wA");
        assert!(
            w_a.children
                .iter()
                .any(|child| child.row.id == RowId::Agent("wA:p2".into())),
            "worker with an out-of-workspace owner stays flat in its own workspace"
        );
        let w_b = tree
            .roots
            .iter()
            .find(|root| root.row.id == RowId::Workspace("wB".into()))
            .expect("wB");
        assert!(
            !w_b.children
                .iter()
                .any(|child| child.row.id == RowId::Agent("wA:p2".into()))
        );
    }

    #[test]
    fn ordinary_panes_project_once_and_never_alongside_agent_rows() {
        let tree = FleetTree::build(&fixture_state());
        let rows = flatten(&tree);

        let pane_rows: Vec<&(usize, RowId, String)> = rows
            .iter()
            .filter(|(_, id, _)| matches!(id, RowId::Pane(_)))
            .collect();
        // Only p3, p4 and p6 lack agent associations.
        let mut pane_ids: Vec<String> = pane_rows
            .iter()
            .map(|(_, id, _)| match id {
                RowId::Pane(id) => id.clone(),
                _ => unreachable!(),
            })
            .collect();
        pane_ids.sort();
        assert_eq!(pane_ids, vec!["wA:p3", "wA:p4", "wA:p6"]);

        // Every pane-backed row in the whole tree is unique: no pane ever
        // yields both an agent row and an ordinary-pane row.
        let mut seen_panes: HashSet<&str> = HashSet::new();
        for (_, id, _) in &rows {
            let pane = match id {
                RowId::Agent(pane) | RowId::Pane(pane) => Some(pane.as_str()),
                RowId::Workspace(_)
                | RowId::Registered(_)
                | RowId::Task(_)
                | RowId::Tasks(_)
                | RowId::Lifecycle(_) => None,
            };
            if let Some(pane) = pane {
                assert!(seen_panes.insert(pane), "duplicate row for pane {pane}");
            }
        }
    }

    #[test]
    fn retained_association_projects_a_marked_agent_row_without_a_pane_duplicate() {
        let mut state = fixture_state();
        // The owner stops being reported while its pane stays.
        let mut without_owner = crate::model::testing::fleet();
        without_owner
            .agents
            .retain(|agent| agent.location.pane_id != "wA:p1");
        state.apply_success(without_owner);
        state.apply_evidence("wA:p1", crate::model::ForegroundEvidence::Shell);

        let tree = FleetTree::build(&state);
        let retained = node(&tree, &RowId::Agent("wA:p1".into()));
        match &retained.row.kind {
            RowKind::Agent(agent) => {
                assert_eq!(agent.retained, Some(RetentionBasis::ShellForeground));
                assert_eq!(agent.status, Some(RuntimeStatus::Idle));
                assert_eq!(agent.title, "fleet owner task");
            }
            other => panic!("expected agent row, got {other:?}"),
        }
        // The retained owner is still a window's tab: the worker sits in another
        // window, so it does not nest under it.
        assert!(
            !retained
                .children
                .iter()
                .any(|child| child.row.id == RowId::Agent("wA:p2".into()))
        );
        // And the pane yields no second, ordinary row.
        assert!(
            !flatten(&tree)
                .iter()
                .any(|(_, id, _)| *id == RowId::Pane("wA:p1".into()))
        );
    }

    #[test]
    fn a_retained_association_yields_its_pane_to_the_registration_occupying_it_now() {
        const R: &str = "00000000-0000-4000-8000-0000000000c8";
        let mut state = fixture_state();
        let mut without_owner = crate::model::testing::fleet();
        without_owner
            .agents
            .retain(|agent| agent.location.pane_id != "wA:p1");
        state.apply_success(without_owner.clone());
        state.apply_evidence("wA:p1", crate::model::ForegroundEvidence::Shell);
        let mut placement = execution_at(R, "wA:p1", false);
        placement.placement.as_mut().unwrap().location.workspace = Some("wA".into());
        without_owner.executions = vec![placement];
        without_owner.resolve_occupants(&crate::runtime::BackendIdentity::tmux("radar"));
        state.apply_success(without_owner);
        let tree = FleetTree::build(&state);
        assert!(
            matches!(
                node(&tree, &RowId::Agent("wA:p1".into())).row.kind,
                RowKind::Lifecycle(_)
            ),
            "the pane is its occupant's row, not the retained association's"
        );
        let targets = crate::focus::targets(&tree, &state);
        assert!(
            targets.contains_key(&RowId::Agent("wA:p1".into())),
            "an occupying execution's row focuses its pane"
        );
    }

    #[test]
    fn duplicate_source_records_yield_single_rows() {
        let mut state = fixture_state();
        let mut observation = crate::model::testing::fleet();
        // Duplicate pane record and duplicate agent record for the same pane.
        let pane = observation.panes[0].clone();
        observation.panes.push(pane);
        let agent = observation.agents[0].clone();
        observation.agents.push(agent);
        state.apply_success(observation);

        let rows = flatten(&FleetTree::build(&state));
        assert_eq!(
            rows.iter()
                .filter(|(_, id, _)| *id == RowId::Agent("wA:p1".into()))
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|(_, id, _)| *id == RowId::Pane("wA:p3".into()))
                .count(),
            1
        );
    }

    fn execution_at(
        registration: &str,
        pane: &str,
        ended: bool,
    ) -> crate::model::ExecutionObservation {
        crate::model::ExecutionObservation {
            registration_id: crate::identity::RegistrationId::parse(registration)
                .expect("registration"),
            phase: if ended {
                crate::model::ExecutionPhase::Ended
            } else {
                crate::model::ExecutionPhase::Running
            },
            origin: crate::model::ExecutionOrigin::Spawned,
            placement: serde_json::from_value(serde_json::json!({
                "location": {"backend": "tmux", "instance": "radar", "workspace": "wA", "tab": "wA:t1", "pane": pane}
            }))
            .expect("placement"),
            subject_id: None,
            claim_id: None,
            reserved_claim_id: None,
            process: None,
            bound_registration_id: None,
            session: None,
            failed_intent: None,
        }
    }

    #[test]
    fn a_failed_intent_is_named_on_the_execution_row() {
        let mut execution = execution_at("00000000-0000-4000-8000-0000000000c9", "wA:p1", false);
        execution.failed_intent = Some("the intended session did not present".into());
        let row = execution_row(&execution, &FleetObservation::default(), None, None);
        assert!(row.title().contains("intent failed"), "{}", row.title());
    }

    #[test]
    fn an_ended_execution_row_reads_ended_not_unresolved() {
        let execution = execution_at("00000000-0000-4000-8000-0000000000ca", "wA:p1", true);
        let row = execution_row(&execution, &FleetObservation::default(), None, None);
        assert!(row.title().starts_with("ended"), "{}", row.title());
    }

    #[test]
    fn the_pane_keeps_its_row_when_its_launch_presents() {
        const R: &str = "00000000-0000-4000-8000-0000000000c5";
        let before = {
            let mut state = two_agent_window(Vec::new());
            let mut inventory = state.inventory().expect("inventory").clone();
            inventory.executions = vec![execution_at(R, "wA:p1", false)];
            inventory.resolve_occupants(&crate::runtime::BackendIdentity::tmux("radar"));
            state.apply_success(inventory);
            FleetTree::build(&state)
        };
        let after = {
            let mut state = two_agent_window(vec![registered_agent(R, "wA:p1", "wA:t1", None)]);
            let mut inventory = state.inventory().expect("inventory").clone();
            inventory.executions = vec![execution_at(R, "wA:p1", false)];
            inventory.resolve_occupants(&crate::runtime::BackendIdentity::tmux("radar"));
            state.apply_success(inventory);
            FleetTree::build(&state)
        };
        let id = RowId::Agent("wA:p1".into());
        assert!(matches!(node(&before, &id).row.kind, RowKind::Lifecycle(_)));
        assert!(matches!(node(&after, &id).row.kind, RowKind::Agent(_)));
    }

    #[test]
    fn the_joined_agent_occupies_its_pane_and_carries_a_failed_intent() {
        const A: &str = "00000000-0000-4000-8000-0000000000c6";
        const B: &str = "00000000-0000-4000-8000-0000000000c7";
        let mut state = two_agent_window(vec![registered_agent(A, "wA:p1", "wA:t1", None)]);
        let mut inventory = state.inventory().expect("inventory").clone();
        let mut own = execution_at(A, "wA:p1", false);
        own.failed_intent = Some("the intended session did not present".into());
        inventory.executions = vec![own, execution_at(B, "wA:p1", false)];
        inventory.resolve_occupants(&crate::runtime::BackendIdentity::tmux("radar"));
        assert_eq!(
            inventory
                .pane("wA:p1")
                .and_then(|pane| pane.registration_id.as_ref())
                .map(|r| r.as_str()),
            Some(A),
            "the verified agent join decides who occupies the pane"
        );
        state.apply_success(inventory);
        let tree = FleetTree::build(&state);
        let RowKind::Agent(agent) = &node(&tree, &RowId::Agent("wA:p1".into())).row.kind else {
            panic!("the verified agent is the pane's row");
        };
        assert!(
            agent.intent_failed,
            "the failure stays visible once the agent attaches"
        );
        let other = node(
            &tree,
            &RowId::Lifecycle(crate::identity::RegistrationId::parse(B).unwrap()),
        );
        let RowKind::Lifecycle(other) = &other.row.kind else {
            panic!("the other execution is its own row");
        };
        assert_eq!(
            other.pane_id, None,
            "a placement the pane does not name occupies nothing"
        );
    }

    #[test]
    fn a_registration_with_an_agent_and_an_execution_is_one_row() {
        const R: &str = "00000000-0000-4000-8000-0000000000c1";
        let mut state = two_agent_window(vec![registered_agent(R, "wA:p1", "wA:t1", None)]);
        let mut inventory = state.inventory().expect("inventory").clone();
        inventory.executions = vec![execution_at(R, "wA:p1", false)];
        inventory.resolve_occupants(&crate::runtime::BackendIdentity::tmux("radar"));
        state.apply_success(inventory);
        let rows = flatten(&FleetTree::build(&state));
        let ours = rows
            .iter()
            .filter(|(_, id, _)| match id {
                RowId::Lifecycle(registration) => registration.as_str() == R,
                RowId::Agent(pane) => pane == "wA:p1",
                _ => false,
            })
            .count();
        assert_eq!(ours, 1, "one registration, one row: {rows:?}");
    }

    #[test]
    fn an_ended_execution_leaves_its_surviving_pane_an_ordinary_pane() {
        const R: &str = "00000000-0000-4000-8000-0000000000c2";
        let mut state = two_agent_window(Vec::new());
        let mut inventory = state.inventory().expect("inventory").clone();
        inventory.executions = vec![execution_at(R, "wA:p1", true)];
        inventory.resolve_occupants(&crate::runtime::BackendIdentity::tmux("radar"));
        state.apply_success(inventory);
        let rows = flatten(&FleetTree::build(&state));
        assert!(
            rows.iter()
                .any(|(_, id, _)| *id == RowId::Pane("wA:p1".into())),
            "{rows:?}"
        );
    }

    #[test]
    fn a_live_execution_sits_with_its_window_not_beside_the_workspace() {
        const R: &str = "00000000-0000-4000-8000-0000000000c3";
        let mut state = two_agent_window(vec![registered_agent(
            "00000000-0000-4000-8000-0000000000c4",
            "wA:p2",
            "wA:t1",
            None,
        )]);
        let mut inventory = state.inventory().expect("inventory").clone();
        inventory.executions = vec![execution_at(R, "wA:p1", false)];
        inventory.resolve_occupants(&crate::runtime::BackendIdentity::tmux("radar"));
        state.apply_success(inventory);
        let tree = FleetTree::build(&state);
        let rows = flatten(&tree);
        let depth = |wanted: &RowId| {
            rows.iter()
                .find(|(_, id, _)| id == wanted)
                .map(|(d, _, _)| *d)
        };
        assert!(
            matches!(
                node(&tree, &RowId::Agent("wA:p1".into())).row.kind,
                RowKind::Lifecycle(_)
            ),
            "the pane's occupant is its row before it presents: {rows:?}"
        );
        assert_eq!(
            depth(&RowId::Agent("wA:p1".into())),
            depth(&RowId::Agent("wA:p2".into())).map(|d| d + 1),
            "the window's only agent is its tab and the execution is one of its panes: {rows:?}"
        );
    }

    #[test]
    fn pending_source_projects_an_empty_tree() {
        let state = ObservationState::new();
        assert_eq!(FleetTree::build(&state), FleetTree::default());
    }

    #[test]
    fn executions_without_a_reported_pane_are_their_own_rows_and_revoked_ones_are_hidden() {
        use crate::identity::RegistrationId;
        fn registration(seed: u8) -> RegistrationId {
            RegistrationId::parse(&format!("00000000-0000-4000-8000-0000000000{seed:02x}"))
                .expect("a registration id")
        }
        let subjectless = crate::model::ExecutionObservation {
            registration_id: registration(0xa1),
            phase: crate::model::ExecutionPhase::Pending,
            origin: crate::model::ExecutionOrigin::Spawned,
            placement: None,
            subject_id: None,
            claim_id: None,
            reserved_claim_id: Some(crate::identity::ClaimId::random()),
            process: None,
            bound_registration_id: None,
            session: None,
            failed_intent: None,
        };
        let attached = crate::model::ExecutionObservation {
            registration_id: registration(0xa2),
            phase: crate::model::ExecutionPhase::Running,
            origin: crate::model::ExecutionOrigin::Spawned,
            placement: None,
            subject_id: Some(
                crate::identity::SubjectId::parse("00000000-0000-4000-8000-0000000000b2")
                    .expect("a subject id"),
            ),
            claim_id: Some(crate::identity::ClaimId::random()),
            reserved_claim_id: None,
            process: Some(crate::model::ProcessIdentity {
                boot_id: "boot".into(),
                pid: 42,
                start_ticks: 7,
            }),
            bound_registration_id: None,
            session: Some("session".into()),
            failed_intent: None,
        };
        let revoked = crate::model::ExecutionObservation {
            registration_id: registration(0xa3),
            phase: crate::model::ExecutionPhase::Revoked,
            origin: crate::model::ExecutionOrigin::Spawned,
            placement: None,
            subject_id: None,
            claim_id: None,
            reserved_claim_id: None,
            process: None,
            bound_registration_id: None,
            session: None,
            failed_intent: None,
        };
        let observation = FleetObservation {
            executions: vec![subjectless.clone(), attached.clone(), revoked],
            ..FleetObservation::default()
        };
        let mut state = ObservationState::new();
        state.apply_success(observation);
        let rows = flatten(&FleetTree::build(&state));
        assert_eq!(
            rows.len(),
            2,
            "a revoked execution that never presented is hidden"
        );
        assert_eq!(
            rows[0].1,
            RowId::Lifecycle(subjectless.registration_id.clone()),
            "an execution keyed by its registration, not by a subject it has not earned"
        );
        assert!(rows[0].2.contains("pending"), "{}", rows[0].2);
        assert_eq!(
            rows[1].1,
            RowId::Lifecycle(attached.registration_id.clone())
        );
        assert!(
            !rows.iter().any(|(_, id, _)| matches!(id, RowId::Pane(_))),
            "no pane is invented for an execution no pane reported"
        );

        // A restart's reserved successor is revoked when its launch is withheld.
        // It carries the subject it was reserved for, so it is listed, but it
        // never ran: it is history, as an ended execution is, not a live row.
        let withheld = LifecycleRow {
            execution: crate::model::ExecutionObservation {
                subject_id: attached.subject_id.clone(),
                session: attached.session.clone(),
                ..revoked_template()
            },
            title: String::new(),
            pane_id: None,
        };
        assert!(withheld.history(), "a withheld successor is history");
        let live = LifecycleRow {
            execution: attached,
            title: String::new(),
            pane_id: None,
        };
        assert!(!live.history());
    }

    fn revoked_template() -> crate::model::ExecutionObservation {
        crate::model::ExecutionObservation {
            registration_id: crate::identity::RegistrationId::parse(
                "00000000-0000-4000-8000-0000000000c1",
            )
            .expect("a registration id"),
            phase: crate::model::ExecutionPhase::Revoked,
            origin: crate::model::ExecutionOrigin::Spawned,
            placement: None,
            subject_id: None,
            claim_id: None,
            reserved_claim_id: None,
            process: None,
            bound_registration_id: None,
            session: None,
            failed_intent: None,
        }
    }
}
