//! Logical containers: the workspaces and pane slots Radar created.
//!
//! A container is identified by its own durable id. The backend's name, the
//! verified incarnation of the process serving the handle, and the raw handle are
//! a binding — evidence that a container exists somewhere, never the container's
//! identity. A handle that reappears under a different serving incarnation is not
//! the recorded container.
//!
//! Private recipe data is deliberately absent from these records. A recipe lives
//! in owner-only storage and never enters a container record, a read or an event.

use serde::{Deserialize, Serialize};

use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::control_plane::events::{Log, Source, Transition};
use crate::control_plane::registry::Registry;
use crate::control_plane::registry::publication::write_atomic;
use crate::lifecycle::CloseRequest;
use crate::model::{FleetObservation, ProcessIdentity};
use crate::runtime::{BackendIdentity, CloseTarget, CreateRequest, CreatedLocation};

/// What a container is in the hierarchy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Workspace,
    Pane,
}

impl Kind {
    /// The close target a handle of this kind is deleted by.
    pub fn target(self, handle: &str) -> CloseTarget {
        match self {
            Self::Workspace => CloseTarget::Workspace(handle.to_string()),
            Self::Pane => CloseTarget::Pane(handle.to_string()),
        }
    }
}

/// The frozen request one container reload carries: the container whose slot runs
/// its recorded recipe again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReloadRequest {
    pub container_id: String,
}

/// The frozen request one container deletion carries.
///
/// The operator confirms a container and the location and occupant they saw it
/// hold, so a deletion acts on the container that was confirmed rather than on
/// whatever holds that place when the daemon gets to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteRequest {
    pub container_id: String,
    /// The target and occupant frozen at confirmation, revalidated before the
    /// effect as the generic close does.
    ///
    /// Absent when there was no place to freeze: a container whose handle no
    /// backend reports has nothing to close, so the deletion is only the record's
    /// removal. The daemon accepts that only for a container it cannot verify as
    /// still served, so a live place is never forgotten around.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen: Option<CloseRequest>,
}

/// Where a container's handle lives, and which incarnation answered for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub backend: String,
    /// The verified process incarnation serving the handle, when one was
    /// established. A handle alone cannot be told apart from a later server
    /// reusing it, so a binding that names no incarnation is never verified.
    pub incarnation: Option<ProcessIdentity>,
    pub handle: String,
}

/// One logical container.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Container {
    pub id: String,
    pub kind: Kind,
    pub parent: Option<String>,
    pub label: Option<String>,
    /// The operation that created it, so a replayed creation is answered with the
    /// same container instead of creating a second one.
    pub created_by: Option<String>,
    /// Whether a recipe is held for this container's pane, in owner-only storage.
    ///
    /// The record says only that one is held: a command and its environment are not
    /// public facts, and no read carries them.
    #[serde(default)]
    pub recipe: bool,
    /// Absent when creation could not establish it: the container is recorded
    /// unresolved rather than bound to a guessed handle.
    pub binding: Option<Binding>,
    pub created_at: String,
    pub observed_at: Option<String>,
    /// A source-labelled reason the binding cannot be trusted right now.
    pub unresolved: Option<String>,
    pub removed_at: Option<String>,
    pub recorded_at: String,
}

/// What a reconciliation read saw for a container's recorded binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Observed {
    /// The recorded instance still serves the recorded handle.
    Present,
    /// The place is verifiably gone: its serving server was replaced, or the
    /// current verified server no longer reports its handle. Tmux never reuses a
    /// pane, window or session id within one server, so absence under the same
    /// incarnation is proof. The record is retired, and no live record may name a
    /// handle a later server reuses.
    Gone,
    /// The incarnation serving the handle could not be verified, or the binding
    /// names another backend, so nothing is concluded.
    Unavailable,
}

/// One reconciliation result for one container.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerObservation {
    pub state: Observed,
}

impl ContainerObservation {
    /// The reason a container in this state carries, or `None` when the binding is
    /// trusted right now. A retired container carries none: it is removed instead.
    pub fn unresolved_reason(&self) -> Option<&'static str> {
        match self.state {
            Observed::Present | Observed::Gone => None,
            Observed::Unavailable => {
                Some("the incarnation serving this container's handle could not be verified")
            }
        }
    }

    /// Whether this container already records exactly this observation, so a fresh
    /// pass has nothing to write.
    ///
    /// Observation is edge-triggered like every other transition: looking again and
    /// seeing the same thing is not a change, and `observed_at` says when the
    /// binding was last observed *to change* rather than when it was last read.
    pub fn is_recorded_by(&self, container: &Container) -> bool {
        self.state != Observed::Gone
            && container.observed_at.is_some()
            && container.unresolved.as_deref() == self.unresolved_reason()
    }

    /// Applies one observation without rewriting identity or binding. A place
    /// verifiably gone is retired; anything else only reports drift.
    pub fn apply_to(&self, container: &mut Container, at: &str) {
        container.observed_at = Some(at.to_owned());
        container.unresolved = self.unresolved_reason().map(str::to_owned);
        if self.state == Observed::Gone {
            container.removed_at = Some(at.to_owned());
        }
    }
}

impl Container {
    /// What a fresh inventory says about this container's binding.
    ///
    /// A binding with no recorded incarnation, or a snapshot whose incarnation
    /// cannot be verified, is unavailable rather than present: an unfenced handle
    /// cannot be told apart from a later server reusing it. A snapshot served by a
    /// verified incarnation other than the recorded one, or one under the recorded
    /// incarnation that no longer reports the handle, shows the place gone.
    pub fn observed(&self, inventory: &Inventory) -> ContainerObservation {
        let state = match (self.binding.as_ref(), inventory.incarnation.as_ref()) {
            (Some(binding), Some(current)) => match binding.incarnation.as_ref() {
                Some(_) if binding.backend != inventory.backend => Observed::Unavailable,
                Some(recorded) if recorded != current => Observed::Gone,
                Some(_) if inventory.holds(self.kind, &binding.handle) => Observed::Present,
                Some(_) => Observed::Gone,
                None => Observed::Unavailable,
            },
            _ => Observed::Unavailable,
        };
        ContainerObservation { state }
    }

    /// The read a consumer sees: identity and binding as separate facts, and
    /// nothing private.
    pub fn public(&self) -> PublicContainer {
        PublicContainer {
            container_id: self.id.clone(),
            kind: self.kind,
            parent: self.parent.clone(),
            label: self.label.clone(),
            created_by: self.created_by.clone(),
            recipe: self.recipe,
            binding: self.binding.clone(),
            created_at: self.created_at.clone(),
            observed_at: self.observed_at.clone(),
            unresolved: self.unresolved.clone(),
            removed_at: self.removed_at.clone(),
        }
    }
}

/// One container as a consumer reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PublicContainer {
    pub container_id: String,
    pub kind: Kind,
    pub parent: Option<String>,
    pub label: Option<String>,
    /// The operation that created it, for a caller reconciling its own requests.
    pub created_by: Option<String>,
    /// Whether a recipe is held for this container's pane, so a caller knows the
    /// slot can be reloaded without reading private storage.
    pub recipe: bool,
    pub binding: Option<Binding>,
    pub created_at: String,
    pub observed_at: Option<String>,
    pub unresolved: Option<String>,
    pub removed_at: Option<String>,
}

/// A container's stored record, read back through the log's replay.
pub fn read(registry: &Registry, id: &str) -> Result<Option<Container>, String> {
    let log = registry.events.lock().unwrap_or_else(|e| e.into_inner());
    Ok(log.container(id).cloned())
}

/// The container one creation made, so a replay is answered with it rather than
/// with a second creation.
pub fn created_by(registry: &Registry, request_id: &str) -> Option<Container> {
    let log = registry.events.lock().unwrap_or_else(|e| e.into_inner());
    log.container_ids()
        .filter_map(|id| log.container(id))
        .find(|container| container.created_by.as_deref() == Some(request_id))
        .cloned()
}

/// One page of containers in id order, with `after` as the continuation.
pub fn list_after(
    registry: &Registry,
    after: Option<&str>,
    limit: usize,
) -> Result<Vec<Container>, String> {
    let log = registry.events.lock().unwrap_or_else(|e| e.into_inner());
    let mut ids: Vec<&String> = log
        .container_ids()
        .filter(|id| after.is_none_or(|after| id.as_str() > after))
        .collect();
    ids.sort();
    ids.truncate(limit);
    Ok(ids
        .into_iter()
        .filter_map(|id| log.container(id).cloned())
        .collect())
}

/// The creation a runtime confirmed, as the daemon records it.
pub struct Confirmed<'a> {
    /// The identity the container is recorded under. The caller states it, so a
    /// recipe can be held under it before the record that names it is written.
    pub id: String,
    /// Whether a recipe was held for this container's pane.
    pub recipe: bool,
    /// What the caller asked for. Only the identity named here is recorded.
    pub request: &'a CreateRequest,
    /// What the runtime said it made.
    pub created: &'a CreatedLocation,
    pub backend: &'a BackendIdentity,
    /// The verified incarnation serving the runtime, when one was established.
    pub incarnation: Option<ProcessIdentity>,
    /// Radar's own name for the container. The backend is never told it.
    pub label: Option<String>,
    /// The operation that made it.
    pub created_by: Option<String>,
}

/// Records the container a confirmed creation made.
///
/// Only the identity the request asked for is recorded. The other identities a
/// runtime reports are context, and recording them would duplicate a container
/// that already exists. A tab is the window a pane slot opens in, and Radar does
/// not record windows: the pane is the container. A pane's parent is the workspace
/// Radar records for it, when there is one; an unresolved parent stays absent
/// rather than being guessed.
pub fn record_created(
    registry: &Registry,
    confirmed: Confirmed<'_>,
    at: &str,
) -> Result<Vec<Container>, String> {
    let Confirmed {
        id,
        recipe,
        request,
        created,
        backend,
        incarnation,
        label,
        created_by,
    } = confirmed;
    let (kind, handle) = match request {
        CreateRequest::Workspace { .. } => (Kind::Workspace, created.workspace_id.as_deref()),
        CreateRequest::Tab { .. } | CreateRequest::PaneSplit { .. } => {
            (Kind::Pane, created.pane_id.as_deref())
        }
    };
    // The runtime did not name what it made, so there is no container to record:
    // a container is never invented from the request.
    let Some(handle) = handle else {
        return Ok(Vec::new());
    };
    let mut log = registry.events.lock().unwrap_or_else(|e| e.into_inner());
    let parent = match kind {
        Kind::Workspace => None,
        Kind::Pane => created.workspace_id.as_deref().and_then(|workspace| {
            recorded_container(
                &log,
                backend,
                incarnation.as_ref(),
                Kind::Workspace,
                workspace,
            )
        }),
    };
    let container = Container {
        id,
        kind,
        parent,
        label,
        created_by,
        recipe,
        binding: Some(Binding {
            backend: backend.name.clone(),
            incarnation,
            handle: handle.to_owned(),
        }),
        created_at: at.to_owned(),
        observed_at: None,
        unresolved: None,
        removed_at: None,
        recorded_at: at.to_owned(),
    };
    log.append(
        crate::control_plane::events::Stream::Container(&container.id),
        at,
        Source::TopologyControl,
        Transition::ContainerCreated(container.clone()),
    )?;
    Ok(vec![container])
}

/// The live container this daemon records for a handle of one kind under one serving
/// incarnation.
///
/// A handle under a different incarnation is a different container, and a removed
/// container is never matched again. A create that established no incarnation
/// resolves only a container that established none either.
fn recorded_container(
    log: &Log,
    backend: &BackendIdentity,
    incarnation: Option<&ProcessIdentity>,
    kind: Kind,
    handle: &str,
) -> Option<String> {
    log.container_ids()
        .filter_map(|id| log.container(id))
        .find(|container| {
            container.removed_at.is_none()
                && container.kind == kind
                && container.binding.as_ref().is_some_and(|binding| {
                    binding.backend == backend.name
                        && binding.handle == handle
                        && binding.incarnation.as_ref() == incarnation
                })
        })
        .map(|container| container.id.clone())
}

/// The handles one backend inventory reports, and the incarnation serving them.
///
/// The snapshot is the current server's own view, and every handle in it belongs
/// to the incarnation verified alongside it. A handle recorded under a previous
/// server is then a different container rather than a present one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inventory {
    pub backend: String,
    pub incarnation: Option<ProcessIdentity>,
    pub workspaces: Vec<String>,
    pub panes: Vec<String>,
}

impl Inventory {
    pub fn from_observation(
        observation: &FleetObservation,
        backend: &BackendIdentity,
        incarnation: Option<ProcessIdentity>,
    ) -> Self {
        Self {
            backend: backend.name.clone(),
            incarnation,
            workspaces: observation
                .workspaces
                .iter()
                .map(|workspace| workspace.workspace_id.clone())
                .collect(),
            panes: observation
                .panes
                .iter()
                .map(|pane| pane.location.pane_id.clone())
                .collect(),
        }
    }

    /// Whether this snapshot reports `handle` as a place of `kind`.
    pub fn holds(&self, kind: Kind, handle: &str) -> bool {
        let handles = match kind {
            Kind::Workspace => &self.workspaces,
            Kind::Pane => &self.panes,
        };
        handles.iter().any(|candidate| candidate == handle)
    }
}

/// The command a container's pane runs, held privately and never reported.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Recipe {
    Plain(crate::control_plane::lifecycle::LaunchContext),
    Managed {
        command: crate::control_plane::lifecycle::LaunchContext,
        shell: String,
    },
}

impl Recipe {
    pub fn command(&self) -> &crate::control_plane::lifecycle::LaunchContext {
        match self {
            Self::Plain(command) | Self::Managed { command, .. } => command,
        }
    }
}

/// The most one private recipe may occupy, as the private store's own bound.
const MAX_RECIPE_BYTES: usize = 8 * 1024;

/// Where one container's private recipe is held.
///
/// The private directory is the daemon's owner-only store: a recipe is described
/// by no record, returned by no read and written into no event.
fn recipe_path(registry: &Registry, id: &str) -> PathBuf {
    registry
        .subjects()
        .join("private")
        .join(format!("container-{id}.json"))
}

/// Holds one container's recipe privately, before the record that says so.
pub fn write_recipe(registry: &Registry, id: &str, recipe: &Recipe) -> Result<(), String> {
    let directory = registry.subjects().join("private");
    crate::control_plane::registry::prepare_directory(&directory)?;
    let bytes = serde_json::to_vec_pretty(recipe)
        .map_err(|_| "cannot encode a container recipe".to_string())?;
    write_atomic(
        &directory,
        &recipe_path(registry, id),
        &bytes,
        MAX_RECIPE_BYTES,
    )
}

/// The recipe this container's pane runs, when one is held.
pub fn read_recipe(registry: &Registry, id: &str) -> Result<Option<Recipe>, String> {
    let path = recipe_path(registry, id);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("container recipe {}: {error}", path.display())),
        Ok(_) => {}
    }
    let bytes = crate::control_plane::registry::read_record_file(&path, MAX_RECIPE_BYTES)?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("container recipe {}: {error}", path.display()))
}

/// A container and everything recorded inside it, in id order.
///
/// Deleting a container removes what it holds, so the caller marks the whole
/// subtree rather than leaving records of places that no longer exist.
pub fn subtree(registry: &Registry, id: &str) -> Result<Vec<String>, String> {
    let containers: Vec<Container> = {
        let log = registry.events.lock().unwrap_or_else(|e| e.into_inner());
        log.container_ids()
            .filter_map(|id| log.container(id).cloned())
            .collect()
    };
    if !containers.iter().any(|container| container.id == id) {
        return Err(format!("container {id} is not recorded"));
    }
    let mut members: BTreeSet<String> = BTreeSet::from([id.to_string()]);
    let mut frontier = vec![id.to_string()];
    while let Some(parent) = frontier.pop() {
        for container in &containers {
            if container.parent.as_deref() == Some(parent.as_str())
                && members.insert(container.id.clone())
            {
                frontier.push(container.id.clone());
            }
        }
    }
    Ok(members.into_iter().collect())
}

/// Records one container as removed by an operator's deletion.
///
/// The binding is kept: the record still says which handle it was, and a handle
/// reappearing under another serving instance is a different container. Nothing
/// here dispatches, and a container already recorded as removed is reported as it
/// stands rather than appended twice.
pub fn record_removed(registry: &Registry, id: &str, at: &str) -> Result<Container, String> {
    let previous = read(registry, id)?.ok_or_else(|| format!("container {id} is not recorded"))?;
    if previous.removed_at.is_some() {
        return Ok(previous);
    }
    let mut next = previous.clone();
    next.removed_at = Some(at.to_string());
    {
        let mut log = registry.events.lock().unwrap_or_else(|e| e.into_inner());
        log.append_container_checked(
            id,
            at,
            Source::TopologyControl,
            Transition::ContainerRemoved,
            &next,
        )?;
    }
    Ok(next)
}

/// What one reconciliation pass did, so a caller reads counts rather than prose.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconcileOutcome {
    pub present: usize,
    pub gone: usize,
    pub unavailable: usize,
    /// Containers whose record moved while the pass ran, so their observation was
    /// not written over the newer record.
    pub skipped: usize,
    /// Where the next pass continues, or `None` when this pass reached the end of
    /// the recorded containers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after: Option<String>,
}

impl ReconcileOutcome {
    /// Counts one observation, whether or not it changed the record.
    fn count(&mut self, state: Observed) {
        match state {
            Observed::Present => self.present += 1,
            Observed::Gone => self.gone += 1,
            Observed::Unavailable => self.unavailable += 1,
        }
    }
}

/// Reconciles recorded containers against one inventory snapshot.
///
/// Each observation is a recorded fact and the binding is never rewritten. A place
/// verifiably gone is retired, whether its server was replaced or its handle is no
/// longer reported under the verified server. Nothing is dispatched, so a
/// reconciliation cannot close, reload or create anything.
///
/// Paging is fair rather than a sorted prefix: the pass resumes after the last
/// container it examined and reports where to continue in `next_after`, so a
/// record set larger than one page is covered over successive passes.
///
/// `at` is when the inventory was listed, and stamps what this pass observed.
pub fn reconcile(
    registry: &Registry,
    inventory: &Inventory,
    after: Option<&str>,
    at: &str,
    limit: usize,
) -> Result<ReconcileOutcome, String> {
    let (ids, next_after) = {
        let log = registry.events.lock().unwrap_or_else(|e| e.into_inner());
        let mut ids: Vec<String> = log.container_ids().cloned().collect();
        ids.sort();
        crate::control_plane::store::page_after(&ids, after, limit)
    };
    let mut outcome = ReconcileOutcome {
        next_after,
        ..ReconcileOutcome::default()
    };
    for id in ids {
        let previous = read(registry, &id)?.ok_or("container is not recorded")?;
        // A removed container is history, and a container with no binding has
        // nothing to reconcile: neither is observed again.
        if previous.removed_at.is_some() || previous.binding.is_none() {
            outcome.skipped += 1;
            continue;
        }
        // A creation records its container only once the place exists, so a
        // listing read before the record says nothing about that place.
        if crate::timestamp::timestamp_millis(&previous.created_at)
            .zip(crate::timestamp::timestamp_millis(at))
            .is_some_and(|(created, listed)| created >= listed)
        {
            outcome.skipped += 1;
            continue;
        }
        let observation = previous.observed(inventory);
        // Looking again and seeing the same thing is not a change: the record is
        // counted and left as it stands, so a pass over a settled fleet appends
        // nothing and `observed_at` keeps saying when the binding last moved.
        if observation.is_recorded_by(&previous) {
            outcome.count(observation.state);
            continue;
        }
        // The check is against the state this observation should produce, so a
        // record another pass changed in the meantime is not written over.
        let mut next = previous.clone();
        observation.apply_to(&mut next, at);
        let appended = {
            let mut log = registry.events.lock().unwrap_or_else(|e| e.into_inner());
            log.append_container_checked(
                &id,
                at,
                Source::TopologyObservation,
                Transition::ContainerObserved(observation),
                &next,
            )
        };
        if let Err(error) = appended {
            // A record that moved under this pass keeps its newer observation;
            // anything else is a storage failure the caller must see.
            if read(registry, &id)?.as_ref() != Some(&previous) {
                outcome.skipped += 1;
                continue;
            }
            return Err(error);
        }
        outcome.count(observation.state);
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Location, Pane, Workspace};
    use crate::runtime::SplitDirection;

    /// A verified serving incarnation, told apart by the pid it names.
    fn incarnation(pid: i32) -> ProcessIdentity {
        ProcessIdentity {
            boot_id: "boot-1".into(),
            pid,
            start_ticks: 100,
        }
    }

    fn binding(handle: &str, pid: i32) -> Binding {
        Binding {
            backend: "fake".into(),
            incarnation: Some(incarnation(pid)),
            handle: handle.into(),
        }
    }

    fn backend() -> BackendIdentity {
        BackendIdentity::named("fake")
    }

    fn container(kind: Kind, binding: Option<Binding>) -> Container {
        Container {
            id: crate::control_plane::store::random_uuid(),
            kind,
            parent: None,
            label: None,
            created_by: None,
            recipe: false,
            binding,
            created_at: "1000".into(),
            observed_at: None,
            unresolved: None,
            removed_at: None,
            recorded_at: "1000".into(),
        }
    }

    /// One snapshot of the fake backend, served by the incarnation `pid` names.
    fn inventory(pid: i32, workspaces: &[&str], panes: &[&str]) -> Inventory {
        Inventory {
            backend: "fake".into(),
            incarnation: Some(incarnation(pid)),
            workspaces: workspaces.iter().map(|id| id.to_string()).collect(),
            panes: panes.iter().map(|id| id.to_string()).collect(),
        }
    }

    fn scratch_registry() -> (Registry, std::path::PathBuf) {
        let directory = std::env::temp_dir().join(format!(
            "radar-containers-{}",
            crate::control_plane::store::random_uuid()
        ));
        let registry = Registry::open_at(&directory, 1000).expect("a registry");
        (registry, directory)
    }

    fn record(registry: &Registry, request: CreateRequest, created: CreatedLocation) -> Container {
        record_created(
            registry,
            Confirmed {
                id: crate::control_plane::store::random_uuid(),
                recipe: false,
                request: &request,
                created: &created,
                backend: &backend(),
                incarnation: Some(incarnation(42)),
                label: None,
                created_by: None,
            },
            "1000",
        )
        .expect("a recorded container")
        .remove(0)
    }

    #[test]
    fn an_unfenced_binding_is_never_called_present() {
        let snapshot = inventory(42, &[], &["wA:p1"]);
        assert_eq!(
            container(Kind::Pane, None).observed(&snapshot).state,
            Observed::Unavailable
        );
        let unfenced = container(
            Kind::Pane,
            Some(Binding {
                backend: "fake".into(),
                incarnation: None,
                handle: "wA:p1".into(),
            }),
        );
        assert_eq!(unfenced.observed(&snapshot).state, Observed::Unavailable);
        // The record names its incarnation, but the snapshot's was not verified.
        let recorded = container(Kind::Pane, Some(binding("wA:p1", 42)));
        assert_eq!(
            recorded
                .observed(&Inventory {
                    incarnation: None,
                    ..snapshot
                })
                .state,
            Observed::Unavailable
        );
    }

    #[test]
    fn a_place_the_same_server_stops_reporting_is_gone() {
        let recorded = container(Kind::Pane, Some(binding("wA:p1", 42)));
        assert_eq!(
            recorded.observed(&inventory(42, &[], &["wA:p1"])).state,
            Observed::Present
        );
        assert_eq!(
            recorded.observed(&inventory(42, &[], &["wA:p9"])).state,
            Observed::Gone,
            "tmux never reuses a pane id within one server, so absence is proof"
        );
    }

    #[test]
    fn a_record_under_a_replaced_server_is_retired_whether_or_not_its_handle_is_reported() {
        let recorded = container(Kind::Pane, Some(binding("wA:p1", 42)));
        assert_eq!(
            recorded.observed(&inventory(43, &[], &["wA:p1"])).state,
            Observed::Gone,
            "a reused handle is the replaced server's, not this container"
        );
        assert_eq!(
            recorded.observed(&inventory(43, &[], &[])).state,
            Observed::Gone
        );
    }

    #[test]
    fn a_kind_is_matched_only_against_its_own_places() {
        let snapshot = inventory(42, &["wA"], &["wA:p1"]);
        assert!(snapshot.holds(Kind::Workspace, "wA"));
        assert!(!snapshot.holds(Kind::Pane, "wA"));
        assert_eq!(
            container(Kind::Pane, Some(binding("wA", 42)))
                .observed(&snapshot)
                .state,
            Observed::Gone,
            "a workspace handle is not a pane"
        );
    }

    #[test]
    fn an_observation_reports_drift_without_rewriting_the_binding() {
        let mut recorded = container(Kind::Pane, Some(binding("wA:p1", 42)));
        let before = recorded.binding.clone();
        ContainerObservation {
            state: Observed::Unavailable,
        }
        .apply_to(&mut recorded, "2000");
        assert_eq!(
            recorded.binding, before,
            "a reconciliation never rewrites a binding"
        );
        assert_eq!(recorded.observed_at.as_deref(), Some("2000"));
        assert!(recorded.unresolved.is_some());
        ContainerObservation {
            state: Observed::Present,
        }
        .apply_to(&mut recorded, "3000");
        assert!(recorded.unresolved.is_none());
        assert_eq!(recorded.observed_at.as_deref(), Some("3000"));
        assert!(recorded.removed_at.is_none());
    }

    #[test]
    fn a_retirement_removes_the_record_and_names_no_unresolved_reason() {
        let mut recorded = container(Kind::Pane, Some(binding("wA:p1", 42)));
        ContainerObservation {
            state: Observed::Gone,
        }
        .apply_to(&mut recorded, "2000");
        assert_eq!(recorded.removed_at.as_deref(), Some("2000"));
        assert!(recorded.unresolved.is_none());
    }

    #[test]
    fn a_removed_container_is_never_matched_by_handle_again() {
        let directory = std::env::temp_dir().join(format!(
            "radar-containers-{}",
            crate::control_plane::store::random_uuid()
        ));
        let mut log = Log::open(&directory).expect("a container log");
        let created = container(Kind::Pane, Some(binding("wA:p1", 42)));
        let id = created.id.clone();
        log.append(
            crate::control_plane::events::Stream::Container(&id),
            "1000",
            Source::TopologyControl,
            Transition::ContainerCreated(created),
        )
        .expect("a recorded container");
        assert_eq!(
            recorded_container(
                &log,
                &backend(),
                Some(&incarnation(42)),
                Kind::Pane,
                "wA:p1"
            )
            .as_deref(),
            Some(id.as_str())
        );
        assert_eq!(
            recorded_container(
                &log,
                &backend(),
                Some(&incarnation(43)),
                Kind::Pane,
                "wA:p1"
            ),
            None,
            "a handle under another incarnation is not this container"
        );
        log.append(
            crate::control_plane::events::Stream::Container(&id),
            "2000",
            Source::TopologyControl,
            Transition::ContainerRemoved,
        )
        .expect("a removal");
        assert_eq!(
            recorded_container(
                &log,
                &backend(),
                Some(&incarnation(42)),
                Kind::Pane,
                "wA:p1"
            ),
            None,
            "a removed container is not the container a handle names"
        );
        assert!(log.container(&id).expect("the record").removed_at.is_some());
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// A tab is the window a pane slot opens in: what is recorded is the pane, which
    /// carries the recipe, under the workspace Radar recorded for it.
    #[test]
    fn a_tab_creation_records_the_pane_slot_it_opened_under_its_workspace() {
        let (registry, directory) = scratch_registry();
        let workspace = record(
            &registry,
            CreateRequest::Workspace {
                focus: Some(false),
                directory: None,
            },
            CreatedLocation {
                workspace_id: Some("wA".into()),
                ..CreatedLocation::default()
            },
        );
        let pane = record(
            &registry,
            CreateRequest::Tab {
                workspace_id: "wA".into(),
                focus: Some(false),
            },
            CreatedLocation {
                workspace_id: Some("wA".into()),
                tab_id: Some("wA:t2".into()),
                pane_id: Some("wA:p2".into()),
            },
        );
        assert_eq!(pane.kind, Kind::Pane);
        assert_eq!(
            pane.binding.as_ref().map(|binding| binding.handle.as_str()),
            Some("wA:p2")
        );
        assert_eq!(pane.parent.as_deref(), Some(workspace.id.as_str()));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_creation_that_named_no_pane_records_no_container() {
        let (registry, directory) = scratch_registry();
        let recorded = record_created(
            &registry,
            Confirmed {
                id: crate::control_plane::store::random_uuid(),
                recipe: false,
                request: &CreateRequest::Tab {
                    workspace_id: "wA".into(),
                    focus: Some(false),
                },
                created: &CreatedLocation {
                    workspace_id: Some("wA".into()),
                    tab_id: Some("wA:t2".into()),
                    ..CreatedLocation::default()
                },
                backend: &backend(),
                incarnation: Some(incarnation(42)),
                label: None,
                created_by: None,
            },
            "1000",
        )
        .expect("a creation");
        assert!(recorded.is_empty(), "a window is never recorded as a place");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_inventory_carries_the_current_instance_for_every_place() {
        let observation = FleetObservation {
            focus: Default::default(),
            workspaces: vec![Workspace {
                workspace_id: "wA".into(),
                label: None,
                number: None,
                session_path: None,
            }],
            tabs: Vec::new(),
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
            containers: Vec::new(),
            executions: Vec::new(),
        };
        assert_eq!(
            Inventory::from_observation(&observation, &backend(), Some(incarnation(42))),
            inventory(42, &["wA"], &["wA:p1"])
        );
    }

    /// A listing taken before a creation was recorded does not show the place it
    /// made, so it is no evidence the place is gone; a later listing is.
    #[test]
    fn a_listing_older_than_a_record_does_not_retire_it() {
        let (registry, directory) = scratch_registry();
        let created_at = crate::control_plane::store::format_millis(10_000);
        let workspace = record_created(
            &registry,
            Confirmed {
                id: crate::control_plane::store::random_uuid(),
                recipe: false,
                request: &CreateRequest::Workspace {
                    directory: None,
                    focus: None,
                },
                created: &CreatedLocation {
                    workspace_id: Some("w8".into()),
                    ..CreatedLocation::default()
                },
                backend: &backend(),
                incarnation: Some(incarnation(42)),
                label: Some("nix-fleet".into()),
                created_by: None,
            },
            &created_at,
        )
        .expect("a recorded container")
        .remove(0);
        let without_it = inventory(42, &[], &[]);
        let at = |ms| crate::control_plane::store::format_millis(ms);

        let earlier = reconcile(&registry, &without_it, None, &at(9_950), 16).expect("a pass");
        assert_eq!(earlier.gone, 0, "{earlier:?}");
        let kept = read(&registry, &workspace.id)
            .expect("a read")
            .expect("a record");
        assert!(kept.removed_at.is_none(), "{kept:?}");

        let later = reconcile(&registry, &without_it, None, &at(10_050), 16).expect("a pass");
        assert_eq!(later.gone, 1, "{later:?}");
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// A server that replaces the one a pane was recorded under retires that
    /// record, so the same handle reused by the new server is not a live container.
    #[test]
    fn a_server_restart_retires_its_records() {
        let (registry, directory) = scratch_registry();
        let pane = record(
            &registry,
            CreateRequest::PaneSplit {
                pane_id: "wA:p1".into(),
                direction: SplitDirection::Right,
                focus: Some(false),
            },
            CreatedLocation {
                pane_id: Some("wA:p2".into()),
                ..CreatedLocation::default()
            },
        );

        let observed = reconcile(&registry, &inventory(42, &[], &["wA:p2"]), None, "2000", 16)
            .expect("a reconciliation");
        assert_eq!(
            observed,
            ReconcileOutcome {
                present: 1,
                ..ReconcileOutcome::default()
            }
        );
        assert!(
            read(&registry, &pane.id)
                .expect("a read")
                .expect("a pane")
                .removed_at
                .is_none()
        );

        let observed = reconcile(&registry, &inventory(43, &[], &["wA:p2"]), None, "3000", 16)
            .expect("a reconciliation");
        assert_eq!(
            observed,
            ReconcileOutcome {
                gone: 1,
                ..ReconcileOutcome::default()
            }
        );
        let retired = read(&registry, &pane.id).expect("a read").expect("a pane");
        assert_eq!(retired.removed_at.as_deref(), Some("3000"));
        assert!(retired.unresolved.is_none());
        assert_eq!(
            retired.binding, pane.binding,
            "a retirement keeps the binding"
        );

        let observed = reconcile(&registry, &inventory(43, &[], &["wA:p2"]), None, "4000", 16)
            .expect("a reconciliation");
        assert_eq!(
            observed,
            ReconcileOutcome {
                skipped: 1,
                ..ReconcileOutcome::default()
            },
            "a retired record is history and is not observed again"
        );
        // A place the server reports that Radar did not create is never recorded.
        reconcile(
            &registry,
            &inventory(43, &[], &["wA:p2", "wA:p9"]),
            None,
            "5000",
            16,
        )
        .expect("a reconciliation");
        assert_eq!(list_after(&registry, None, 16).expect("a page").len(), 1);
        let _ = std::fs::remove_dir_all(&directory);
    }

    fn removed(registry: &Registry, id: &str) -> bool {
        read(registry, id)
            .expect("a read")
            .expect("a recorded container")
            .removed_at
            .is_some()
    }

    /// Two pane slots under one workspace, each opened in its own tab.
    fn two_tabs(registry: &Registry) -> (Container, Container, Container) {
        let workspace = record(
            registry,
            CreateRequest::Workspace {
                focus: Some(false),
                directory: None,
            },
            CreatedLocation {
                workspace_id: Some("wA".into()),
                ..CreatedLocation::default()
            },
        );
        let slot = |pane: &str| {
            record(
                registry,
                CreateRequest::Tab {
                    workspace_id: "wA".into(),
                    focus: Some(false),
                },
                CreatedLocation {
                    workspace_id: Some("wA".into()),
                    tab_id: Some(format!("{pane}-tab")),
                    pane_id: Some(pane.into()),
                },
            )
        };
        let first = slot("wA:p2");
        let second = slot("wA:p3");
        (workspace, first, second)
    }

    /// Closing a tab removes the panes it held and leaves the workspace and the
    /// other tab's pane standing. The closed tab's slot is retired, and the rest are
    /// untouched.
    #[test]
    fn a_closed_tab_retires_only_the_pane_slots_it_held() {
        let (registry, directory) = scratch_registry();
        let (workspace, closed, kept) = two_tabs(&registry);
        reconcile(
            &registry,
            &inventory(42, &["wA"], &["wA:p2", "wA:p3"]),
            None,
            "2000",
            16,
        )
        .expect("a reconciliation");

        let outcome = reconcile(
            &registry,
            &inventory(42, &["wA"], &["wA:p3"]),
            None,
            "3000",
            16,
        )
        .expect("a reconciliation");
        assert_eq!(outcome.gone, 1);
        assert!(
            removed(&registry, &closed.id),
            "the closed tab's slot is retired"
        );
        assert!(!removed(&registry, &kept.id), "the other tab's slot stands");
        assert!(!removed(&registry, &workspace.id), "the workspace stands");
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// An operator killing one pane outside Radar takes only that pane: its window
    /// and the workspace remain, and the record for the killed pane is retired.
    #[test]
    fn a_pane_killed_outside_radar_retires_its_slot_alone() {
        let (registry, directory) = scratch_registry();
        let (_, killed, survivor) = two_tabs(&registry);
        reconcile(
            &registry,
            &inventory(42, &["wA"], &["wA:p2", "wA:p3"]),
            None,
            "2000",
            16,
        )
        .expect("a reconciliation");

        reconcile(
            &registry,
            &inventory(42, &["wA"], &["wA:p3"]),
            None,
            "3000",
            16,
        )
        .expect("a reconciliation");
        assert!(removed(&registry, &killed.id));
        assert!(!removed(&registry, &survivor.id));
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// A restarted tmux server that reuses a pane id under a new incarnation does not
    /// revive the record: it is retired on the first pass that sees the new server,
    /// and it is never matched by its handle again.
    #[test]
    fn a_restarted_server_reusing_a_pane_id_does_not_revive_its_slot() {
        let (registry, directory) = scratch_registry();
        let (_, slot, _) = two_tabs(&registry);
        reconcile(
            &registry,
            &inventory(42, &["wA"], &["wA:p2", "wA:p3"]),
            None,
            "2000",
            16,
        )
        .expect("a reconciliation");

        let outcome = reconcile(
            &registry,
            &inventory(43, &["wA"], &["wA:p2", "wA:p3"]),
            None,
            "3000",
            16,
        )
        .expect("a reconciliation");
        assert_eq!(
            outcome.gone, 3,
            "the workspace and both slots belonged to the replaced server"
        );
        assert!(removed(&registry, &slot.id));
        let _ = std::fs::remove_dir_all(&directory);
    }
}
