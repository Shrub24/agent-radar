# Daemon operation contracts

Why the daemon's operation answers are typed Rust values and where JSON is still the contract.

## An operation answers with a typed value; JSON appears only at the wire and in storage

**Id:** d31a5131-62ba-4dd9-ad74-6909146accde
**Type:** decision
**Status:** active
**Evidence:** confirmed
**Source:** maintainer priority on typed contracts across the daemon, then the `typed-daemon-contracts` change, 2026-10-28
**Verification:** corroborated — the Rust control-plane, registry and lifecycle suites and 111 SDK checks pass through the typed paths; public recipe redaction is checked on creation and request reads. Two unchanged baseline tmux assertions remain excluded. Privacy corrections to previously exposed claim/recipe fields are listed in the change inventory.
**Revisit when:** a second consumer language needs the answers (pi-radar migration), or a persisted vocabulary must change incompatibly

`control_plane::answer` holds operation and read result shapes; `respond` renders `Result<T, Refusal>` at the wire edge. Recorded operations return `Reply = Result<Answer, Refusal>` and complete through `Settlement`. `PublicRequestRecord` is separate from the private durable record. The UI freezes a typed `command::Command`; its serialized copy is for retry identity, not execution. UI outcomes carry a public record or a coded error and target, retaining the existing answer envelope. Composed reads invoke typed services rather than encoding and decoding another handler's response.

**Reason:** the same meaning was kept in four places: the handler's `json!`, the UI's `outcome_status`, the socket client's `Settled::of`, and the app's `/error/code` probe. A renamed field or message changed behaviour silently, and the public projection of a record was made by serialising it and deleting keys. A closed vocabulary belongs to one Rust type that the compiler checks exhaustively; the wire is a rendering of it.

**Rejected alternative:** one universal `OpResult` envelope for every operation. The operations differ in what they add beside the record (a container, removed containers, a spawn edge, a close), and a union of them is the hand-built JSON again with an extra layer.

**Rejected alternative:** typing every string. `RequestRecord.method` preserves exact retry identity; effect messages and extension data remain free text, not machine-state selectors. The historical-category exception originally used here was removed in the current-model-only decision below.

## A refusal's group is stored as its wire word and read through `Category`

**Id:** 0f6a9c51-2d7e-4b83-9a14-6c3e8d5b7f20
**Type:** constraint
**Status:** superseded
**Superseded by:** 1652121e-ad7b-47df-a521-6e6a1959922a
**Evidence:** confirmed
**Source:** `typed-daemon-contracts` design, 2026-10-28
**Verification:** contradicted — the maintainer rejected legacy support in the final review; the category adapter and its legacy fixture were removed.

This decision preserved unknown category words through a string adapter so historical records could still load. It was superseded by the explicit rejection of legacy support below.

## Required subject identity and current category vocabulary

**Id:** 1652121e-ad7b-47df-a521-6e6a1959922a
**Type:** decision
**Status:** active
**Evidence:** confirmed
**Source:** maintainer final-review correction rejecting legacy support, 2026-10-29
**Verification:** corroborated — required identities and the closed enum pass all Rust targets with the two documented baseline tmux exclusions; the SDK generator/typecheck and all 111 tests pass without generated-file changes.

A lifecycle claim requires its actual `subject_id`; reads and public projections never substitute `claim_id`. `Category` is a closed snake-case enum without a historical-value catch-all. Current-format serialization stays the same. Unsupported old records fail validation; no automatic migration or store deletion is added.

**Reason:** subject and execution-attempt identity have different meanings. Treating one as the other hides invalid data, while preserving obsolete category forms adds a second supported model the maintainer does not want.

**Rejected alternative:** optional subject identity with a claim-ID fallback, plus an `Other(String)` category adapter for historical records. Rejected as legacy support, not a requirement of the current model. Unknown external error codes still establish uncertainty rather than safe non-execution; that is a transport safety rule, not legacy decoding.

## An agent row is a registration; a backend's agent record is not an agent

**Id:** f21f5aab-09e1-45df-b4fe-415baf53349b
**Type:** decision
**Status:** active
**Evidence:** confirmed
**Source:** maintainer instruction to remove the Herdr-era observation fields outright, 2026-11-01
**Verification:** corroborated — the Rust suites and the pi-radar contract, typecheck and tests pass with wire revision 17; the fields had no writer, so nothing observable changed but their absence.
**Revisit when:** a backend is again a source of agent identity in its own right, or a second producer of agent rows exists

`AgentObservation` carries `location`, `status`, `session`, `owner` facts and a required `registry: RegistryView`, and nothing else. The observation has no `metadata_agents`, and no `containment` map. An agent row is a registration the daemon read: its name is the registration's label, else the title's session provider, else the source it was registered under, and containment is "a pane holding an agent row is not closable by a generic unmanaged close". Nesting is the daemon's spawn edge alone.

**Reason:** the fields described a second producer of agent facts that had already stopped existing when the Herdr backend was removed. The registry projection became the only writer and filled them empty, so containment's name-based branch, the session-lineage nesting path and the "no registry view" branch were all unreachable — dead vocabulary a reader would have to reason about, and a shape that let a backend record become an agent without anyone deciding it should.

**Rejected alternative:** keep the fields and their branches as containment evidence for a pane whose agent Radar cannot name. Nothing produced such a pane: the backend's records arrive in the same observation the registry projection owns, so a pane with an occupant is either a registration or an ordinary pane. Keeping the branch meant keeping a rule that could never fire.

**Rejected alternative:** make the removal a separate change on its own branch. It was attempted once, reached about 120 fixture errors across `src/` test modules and four integration suites, and was reverted rather than left half-migrated; the fixtures that built an `AgentObservation` by hand now build a `RegistryView`, and the fixtures that nested by session lineage nested by spawn edge. The work is one mechanical change with a large test-shaped tail, which is why it waited for a pass that would carry the tail with it.

**Consequence:** removing fields from the observation changes the document a consumer decodes, so the wire revision moved to 17 rather than staying at 16. An exact-revision client refuses a daemon it cannot decode anyway, and letting the shape change under one revision number would have made that refusal happen at decode time instead.

## Radar records only the places it created, and a record ends when its place is verifiably gone

**Id:** 0a0b46b7-b48d-4680-80f6-ece2f9e3a27e
**Type:** decision
**Status:** active
**Evidence:** confirmed
**Source:** maintainer rulings after live `L` panes read "observed — not created by radar" and refused `R`, 2026-12-15
**Verification:** corroborated — the retirement tests in `src/control_plane/containers.rs` (one per cause: a closed tab, a pane killed outside Radar, a replaced server) each fail with the rule removed; `a_servers_own_places_are_not_recorded_as_containers` fails with adoption reintroduced
**Revisit when:** tmux reuses pane, window or session ids within one server, or a backend without stable ids is added

A container record exists only for a workspace or pane slot Radar created; places it did not make are read from the live tmux inventory and have no record. A tab is never recorded: `L` and add-tab ask tmux for a window, and Radar records the pane slot that window opened, holding the recipe. A record is retired when its serving tmux incarnation is replaced, or when a verified inventory of the same incarnation no longer reports its handle.

**Reason:** recording every observed place gave records two meanings ("made by Radar" and "seen by Radar") and the recipe landed on the tab while the agent's pane was adopted as observed, so the place that runs the agent looked unowned and could not be reloaded. Records of restarted servers were kept as unresolved and shared handles with live ones. tmux does not reuse ids within one server, so absence under the same verified incarnation is proof the place is gone.

**Rejected alternative:** retire the pane-slot records inside the fenced `mux.close` path when a tab close removes them. It is a special case per close path and misses panes killed outside Radar.

**Rejected alternative:** leave absent records as "missing" until something else retires them. That is the lingering unresolved state the change removes.

**Rejected alternative:** refuse a tab close while it holds Radar pane slots. It blocks an explicit operator action to protect bookkeeping.

**Consequence:** "created by radar" now means "has a record", so the provenance field is gone (wire 22). Closing a place Radar did not create goes through the target-and-fence close; workspace operations take the selected row's workspace from live inventory.
