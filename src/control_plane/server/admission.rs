use super::*;

/// Records an operation this daemon cannot serve, without executing it.
///
/// The record is the answer either way: a client asking for a primitive this
/// backend does not implement gets a refusal it can read, not silence and not a
/// plausible-looking effect.
pub(super) fn execute_unsupported(
    operation: ops::Operation,
    request: &Request,
    message: &str,
    target: Option<String>,
    core: &Arc<Mutex<Core>>,
) -> Reply {
    let now = store::now_ms();
    let requester = request.optional_string("requester").ok().flatten();
    let core = locked(core);
    match core.store.get(&request.id) {
        Ok(Some(record))
            if record.method == operation.as_str()
                && record.params.as_ref() == Some(&request.params) =>
        {
            return Ok(Answer::of(record));
        }
        Ok(Some(_)) => {
            return Err(Refusal::new(
                Code::Refused,
                "request id already names different contents",
            ));
        }
        Ok(None) => {}
        Err(error) => return Err(Refusal::new(Code::Internal, error)),
    }
    match core.store.unresolved(target.as_deref(), now, |record| {
        crate::control_plane::reconcile::unknown_is_settled(&core.registry, record)
    }) {
        Ok(Some(held)) => {
            let message = held_message("request", &held);
            let record = RequestRecord::new(
                &request.id,
                operation.as_str(),
                requester.clone(),
                target.clone(),
                now,
            )
            .with_params(request.params.clone())
            .complete(Settlement::refused(Category::InFlight, &message), now);
            if let Err(error) = core.store.create(&record) {
                return Err(Refusal::new(Code::Internal, error));
            }
            return Err(Refusal::new(Code::Refused, message));
        }
        Ok(None) => {}
        Err(error) => {
            return Err(Refusal::new(Code::Internal, error));
        }
    }
    let record = RequestRecord::new(&request.id, operation.as_str(), requester, target, now)
        .with_params(request.params.clone())
        .complete(
            Settlement::refused(Category::BackendUnavailable, message),
            now,
        );
    if let Err(error) = core.store.create(&record) {
        return Err(Refusal::new(Code::Internal, error));
    }
    Ok(Answer::of(record))
}

/// Validates, records and dispatches one effectful operation without holding
/// the store lock over backend I/O.
pub(super) fn execute(
    operation: ops::Operation,
    request: &Request,
    core: &Arc<Mutex<Core>>,
    verification: &Arc<VerificationBudget>,
) -> Reply {
    match operation {
        ops::Operation::Focus => execute_focus(request, core),
        ops::Operation::Close => execute_close(request, core, verification),
        ops::Operation::Create => execute_create(request, core, verification),
        ops::Operation::CreateContainer => execute_container_create(request, core, verification),
        ops::Operation::DeleteContainer => execute_container_delete(request, core, verification),
        ops::Operation::ReloadContainer => execute_container_reload(request, core, verification),
        ops::Operation::Input => execute_input(request, core),
        ops::Operation::Report => execute_report(request, core),
        ops::Operation::Spawn => execute_spawn(request, core, verification),
        ops::Operation::Enroll => execute_enroll(request, core, verification),
        ops::Operation::Restart => execute_restart(request, core, verification),
        ops::Operation::Cancel | ops::Operation::Stop => {
            execute_subject_control(request, core, operation, verification)
        }
        ops::Operation::Abandon => execute_abandon(request, core),
    }
}

/// Ends one unresolved record's recovery obligation, releasing only the
/// administrative block it held.
///
/// The record is named in params rather than being the request's own target: the
/// record being abandoned is exactly the one holding that target, so admission
/// must not consult it. No backend is touched, no outcome is established, and no
/// effect is dispatched — every independent process and pane safety check is
/// unchanged and still refuses on its own evidence.
pub(super) fn execute_abandon(request: &Request, core: &Arc<Mutex<Core>>) -> Reply {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Params {
        request_id: String,
    }
    let params: Params = decode_params(request)?;
    if SessionUuid::parse(&params.request_id).is_none() {
        return Err(Refusal::new(
            Code::BadParams,
            "`request_id` must be a canonical UUID",
        ));
    }
    let requester = request.optional_string("requester")?;
    let now = store::now_ms();
    // The record being released is the target, not the daemon: naming it keeps the
    // in-flight check per record, so releasing one record does not refuse releasing
    // another, and the abandonment's own record says what it acted on.
    let released = params.request_id.clone();
    // `lifecycle.abandon` needs no backend primitive — it releases one of the
    // daemon's own records. `admit` refuses every operation when no backend is
    // wired, and a registry-only daemon still owns the record an operator needs
    // released, so that one verdict is not a refusal here. Every other verdict is
    // answered as usual: a replay, a content conflict, an in-flight refusal, a
    // store error, or a wired backend that cannot serve the operation.
    let wired = {
        let core = locked(core);
        core.backend.is_some()
    };
    match admit(
        ops::Operation::Abandon,
        request,
        Some(&released),
        &requester,
        now,
        core,
    ) {
        Admission::Answered(response) => return *response,
        Admission::Unsupported(message)
            if !wired && ops::Operation::Abandon.needs() == ops::Primitives::NONE =>
        {
            tracing::debug!(%message, %released, "abandoning a record with no backend wired");
        }
        Admission::Unsupported(message) => {
            return Err(Refusal::new(Code::BackendUnavailable, message));
        }
        Admission::Dispatch(_, _) => {}
    }
    let record = RequestRecord::new(
        &request.id,
        ops::Operation::Abandon.as_str(),
        requester,
        Some(released.clone()),
        now,
    )
    .with_params(request.params.clone());
    let abandoned = {
        let core = locked(core);
        core.store.abandon(&released, now)
    };
    // Nothing is dispatched, so a refusal here is a definite answer about the
    // record — there is no record, it was never claimed, or it is already settled.
    // A failed abandonment therefore settles with a definite outcome and never
    // leaves a record that blocks a later attempt.
    let done = match abandoned {
        Ok(abandoned) => record.complete(
            Settlement::new(
                RequestOutcome::Completed,
                None,
                Some(&format!(
                    "released the administrative block of `{}`; its effect remains unestablished",
                    abandoned.id
                )),
                vec!["abandon".into()],
            ),
            store::now_ms(),
        ),
        Err(error) => record.complete(
            Settlement::refused(Category::Refused, &error),
            store::now_ms(),
        ),
    };
    write_settled(done, core)
}

/// What the admission every effectful request shares decided.
pub(super) enum Admission {
    /// The request is already answered: a replay, a content conflict, an
    /// in-flight refusal, or a store error.
    Answered(Box<Reply>),
    /// The operation cannot be served: no backend is wired, or the wired backend
    /// does not provide the primitive it needs. The message says which.
    Unsupported(String),
    /// Admitted and recorded as started: dispatch to this backend.
    Dispatch(Arc<dyn RuntimeProvider>, Arc<AtomicBool>),
}

/// The admission every effectful request shares: exact same-ID replay, the
/// same-ID-different-contents conflict, conflicting unresolved targets across
/// methods, the primitive the operation needs, and the Started record written
/// before any dispatch. Never holds the store lock over backend I/O.
///
/// A request this backend cannot serve returns [`Admission::Unsupported`] before
/// any record claims to be started, so an unimplemented primitive is never
/// recorded as having been dispatched.
pub(super) fn replay_existing_operation(
    operation: ops::Operation,
    request: &Request,
    target: Option<&str>,
    requester: &Option<String>,
    core: &Arc<Mutex<Core>>,
) -> Option<Reply> {
    replay_existing(operation, request, Some(target), requester, core)
}

pub(super) fn replay_existing_operation_contents(
    operation: ops::Operation,
    request: &Request,
    requester: &Option<String>,
    core: &Arc<Mutex<Core>>,
) -> Option<Reply> {
    replay_existing(operation, request, None, requester, core)
}

/// The answer a request id already has, if it has one. `target` is compared only
/// when the caller names one.
fn replay_existing(
    operation: ops::Operation,
    request: &Request,
    target: Option<Option<&str>>,
    requester: &Option<String>,
    core: &Arc<Mutex<Core>>,
) -> Option<Reply> {
    let core = locked(core);
    match core.store.get(&request.id) {
        Ok(record) => {
            record.map(|record| replay(&core, record, operation, request, target, requester))
        }
        Err(error) => Some(Err(Refusal::new(Code::Internal, error))),
    }
}

/// An existing record, answered: the first answer again when the request repeats
/// it exactly, a conflict when the same id names different contents.
///
/// A replayed creation names the container its first answer named, so a caller
/// recovering from a lost answer reads the identity it already made instead of
/// searching the tree for it. No other operation's answer carries a container.
fn replay(
    core: &Core,
    record: RequestRecord,
    operation: ops::Operation,
    request: &Request,
    target: Option<Option<&str>>,
    requester: &Option<String>,
) -> Reply {
    let same = record.method == operation.as_str()
        && target.is_none_or(|target| record.target.as_deref() == target)
        && record.requester == *requester
        && record.params.as_ref() == Some(&request.params);
    if !same {
        return Err(Refusal::new(
            Code::Refused,
            "request id already names different contents",
        ));
    }
    let answer = Answer::of(record);
    Ok(if operation == ops::Operation::CreateContainer {
        let container = containers::created_by(&core.registry, &request.id);
        answer.with_container(container.map(|container| container.public()))
    } else {
        answer
    })
}

pub(super) fn admit(
    operation: ops::Operation,
    request: &Request,
    target: Option<&str>,
    requester: &Option<String>,
    now: i64,
    core: &Arc<Mutex<Core>>,
) -> Admission {
    let method = operation.as_str();
    let (held, backend, cancel) = {
        let core = locked(core);
        let existing = match core.store.get(&request.id) {
            Ok(record) => record,
            Err(error) => {
                return Admission::Answered(Box::new(Err(Refusal::new(Code::Internal, error))));
            }
        };
        if let Some(record) = existing {
            return Admission::Answered(Box::new(replay(
                &core,
                record,
                operation,
                request,
                Some(target),
                requester,
            )));
        }
        let held = match core.store.unresolved(target, now, |record| {
            crate::control_plane::reconcile::unknown_is_settled(&core.registry, record)
        }) {
            Ok(held) => held,
            Err(error) => {
                return Admission::Answered(Box::new(Err(Refusal::new(Code::Internal, error))));
            }
        };
        let backend = core.backend.clone();
        let capable = match backend.as_ref() {
            Some(backend) => operation.ready_for(backend.primitives()).is_ok(),
            // An operation that needs no primitive is served from the daemon's own
            // records rather than by a backend, so a daemon with none still serves
            // it and records it. `lifecycle.abandon` is the only such operation.
            None => operation.needs() == ops::Primitives::NONE,
        };
        // Only a request this daemon can serve is recorded as started: an
        // operation no backend can serve leaves no claim that it ran.
        if held.is_none() && capable {
            let pending = RequestRecord::new(
                &request.id,
                method,
                requester.clone(),
                target.map(str::to_string),
                now,
            )
            .with_params(request.params.clone());
            if let Err(error) = core.store.create(&pending) {
                return Admission::Answered(Box::new(Err(Refusal::new(Code::Internal, error))));
            }
            let started = pending.claim().start();
            if let Err(error) = core.store.write(&started) {
                return Admission::Answered(Box::new(Err(Refusal::new(Code::Internal, error))));
            }
        }
        (held, backend, Arc::clone(&core.stopping))
    };
    if let Some(held) = held {
        let message = held_message(method, &held);
        let record = RequestRecord::new(
            &request.id,
            method,
            requester.clone(),
            target.map(str::to_string),
            now,
        )
        .with_params(request.params.clone())
        .complete(Settlement::refused(Category::InFlight, &message), now);
        let core = locked(core);
        if let Err(error) = core.store.create(&record) {
            return Admission::Answered(Box::new(Err(Refusal::new(Code::Internal, error))));
        }
        return Admission::Answered(Box::new(Err(Refusal::new(Code::Refused, message))));
    }
    match backend {
        None => Admission::Unsupported(operation.unavailable_message()),
        Some(backend) => match operation.ready_for(backend.primitives()) {
            Ok(()) => Admission::Dispatch(backend, cancel),
            Err(message) => Admission::Unsupported(message),
        },
    }
}

/// The UI already has typed, frozen arguments. Only the retry record needs the
/// wire-shaped copy; execution never decodes it again.
pub(super) fn execute_command(
    id: &str,
    command: crate::control_plane::command::Command,
    core: &Arc<Mutex<Core>>,
    verification: &Arc<VerificationBudget>,
) -> Reply {
    use crate::control_plane::command::Action;
    let request = command.record_request(id);
    let requester = Some(command.requester);
    match command.action {
        Action::Close(close) => run_close(&request, close, requester, core, verification),
        Action::Cancel(subject) => run_subject_control(
            &request,
            SubjectParams {
                subject_id: Some(subject.subject_id),
                claim_id: Some(subject.claim_id),
                spawn_request_id: None,
            },
            requester,
            core,
            ops::Operation::Cancel,
            verification,
        ),
        Action::RestartExecution(execution) => {
            run_execution_restart(&request, execution, requester, core, verification)
        }
        Action::Restart(subject) => run_restart(
            &request,
            RestartParams {
                subject_id: Some(subject.subject_id),
                claim_id: Some(subject.claim_id),
                registration_id: None,
                process: None,
                identity: None,
                parent: None,
                executable: None,
                argv: Vec::new(),
                cwd: None,
                env: Default::default(),
            },
            requester,
            core,
            verification,
        ),
        Action::Delete(delete) => {
            run_container_delete(&request, delete, requester, core, verification)
        }
        Action::Reload(reload) => {
            run_container_reload(&request, reload, requester, core, verification)
        }
        Action::Create {
            request: create,
            label,
            recipe,
        } => {
            match run_creation(
                ops::Operation::CreateContainer,
                &request,
                CreateInput {
                    create,
                    label,
                    recipe,
                    requester,
                },
                core,
                verification,
            ) {
                Ok(creation) => write_created(creation, core),
                Err(reply) => *reply,
            }
        }
    }
}

/// Why `held` keeps a new operation off its target: one still running, or one
/// whose outcome is unknown and stays so until evidence settles it or an
/// operator abandons it.
fn held_message(method: &str, held: &RequestRecord) -> String {
    if held.state == crate::control_plane::store::RecordState::Completed {
        format!(
            "{method} is blocked: an earlier {} `{}` ended with an unknown outcome; once you have checked what it did, clear it with `radar lifecycle abandon {}`",
            held.method, held.id, held.id
        )
    } else {
        format!(
            "{method} for this target is already in flight as {}",
            held.id
        )
    }
}
