//
// restore.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

//! `restore_request`: restores a suspended session lazily. `prepare` binds a
//! `.ps.suspend_fetch("<key>")` promise for every saved object, so the object
//! loads on first use. `load` starts a background loader that forces one
//! promise per step, between user requests.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use amalthea::comm::variables_comm::Variable;
use amalthea::comm::variables_comm::VariableLoadState;
use amalthea::socket::iopub::IOPubMessage;
use amalthea::wire::header::JupyterHeader;
use amalthea::wire::originator::Originator;
use amalthea::wire::suspend::FailedObject;
use amalthea::wire::suspend::RestoreAction;
use amalthea::wire::suspend::RestoreComplete;
use amalthea::wire::suspend::RestoreCompleteStatus;
use amalthea::wire::suspend::RestoreObjectState;
use amalthea::wire::suspend::RestoreProgress;
use amalthea::wire::suspend::RestoreReply;
use amalthea::wire::suspend::RestoreRequest;
use amalthea::wire::suspend::RestoreTotals;
use anyhow::anyhow;
use crossbeam::channel::Sender;
use harp::exec::RFunction;
use harp::exec::RFunctionExt;
use harp::raii::RLocalInterruptsSuspended;
use harp::utils::r_promise_force_with_rollback;
use harp::RObject;
use libr::*;
use stdext::result::ResultExt;

use crate::console::Console;
use crate::lsp::events::EVENTS;
use crate::modules::ARK_ENVS;
use crate::r_task;
use crate::r_task::RTask;
use crate::suspend::manifest;
use crate::suspend::manifest::Manifest;
use crate::suspend::manifest::SavedVariable;
use crate::suspend::manifest::VariablesFile;
use crate::suspend::plots;
use crate::suspend::stream;
use crate::suspend::ARK_VERSION;
use crate::variables::pending;
use crate::variables::pending::PendingRecord;

/// Budget for loading small objects during `prepare`
const EAGER_TIME: Duration = Duration::from_millis(250);
const EAGER_BYTES: u64 = 16 * 1024 * 1024;

/// `prepare` loads packages, which can take a while, but must not hang the
/// control thread forever if R never reaches its prompt.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(600);

static RESTORE: Mutex<Option<Restore>> = Mutex::new(None);

struct Restore {
    parent: JupyterHeader,
    iopub_tx: Sender<IOPubMessage>,
    objects: HashMap<String, Entry>,
    /// Keys in background loading order: smallest first
    order: Vec<String>,
    /// Keys requested by `load`, loaded first
    front: VecDeque<String>,
    loaded_bytes: u64,
    loaded_objects: u64,
    failed_objects: u64,
    /// Set while `prepare` loads small objects, which need no messages
    quiet: bool,
    loading: bool,
    paused: bool,
    /// Set once `restore_complete` is sent, `ok` or `partial`
    complete: bool,
    /// Whether the last `restore_complete` was `partial`. The restore ends
    /// with a second, `ok` one once no failed object remains.
    partial: bool,
}

struct Entry {
    names: Vec<String>,
    bytes: u64,
    /// Bytes loaded with the object, for ordering and the eager budget
    cost: u64,
    env_refs: u32,
    state: ObjectState,
}

#[derive(Clone, PartialEq)]
enum ObjectState {
    Pending,
    Loading,
    Loaded,
    Failed(String),
    Discarded,
}

/// Runs on the control thread.
pub(crate) fn handle_restore_request(
    originator: Originator,
    req: &RestoreRequest,
    iopub_tx: &Sender<IOPubMessage>,
) -> RestoreReply {
    if req.version != 1 {
        return RestoreReply::error("unsupported_version");
    }

    if req.action == RestoreAction::Prepare {
        let Some(path) = &req.path else {
            return RestoreReply::error("missing_path");
        };
        return prepare(originator.header, PathBuf::from(path), iopub_tx);
    }

    let mut guard = RESTORE.lock().unwrap();
    let Some(restore) = guard.as_mut() else {
        return RestoreReply::error("not_prepared");
    };
    let keys = req.names.as_ref().map(|names| restore.keys_of(names));

    match req.action {
        RestoreAction::Prepare => unreachable!(),
        RestoreAction::Load => {
            restore.paused = false;
            if let Some(keys) = keys {
                for key in keys.into_iter().rev() {
                    restore.front.push_front(key);
                }
            }
            if !restore.loading && (!restore.complete || !restore.front.is_empty()) {
                restore.loading = true;
                r_task::spawn(RTask::send_idle_without_capture(load));
            }
        },
        RestoreAction::Pause => restore.paused = true,
        RestoreAction::Discard => {
            let keys = keys.unwrap_or_else(|| restore.discardable_keys());
            r_task::spawn(RTask::send_idle_without_capture(async move || {
                discard(keys);
            }));
        },
    }

    RestoreReply::ok()
}

/// Pauses background loading. An interrupt during a background load aborts
/// the object being loaded and pauses, like a `pause` request.
pub(crate) fn on_interrupt() {
    if let Some(restore) = RESTORE.lock().unwrap().as_mut() {
        if restore.loading {
            restore.paused = true;
        }
    }
}

/// Runs on the R thread after user code or the variables pane changed the
/// global environment. Pending and failed objects the user reassigned or
/// removed are discarded.
pub(crate) fn on_bindings_changed() {
    let candidates: Vec<(String, Vec<String>, u32, ObjectState)> = {
        let guard = RESTORE.lock().unwrap();
        let Some(restore) = guard.as_ref() else {
            return;
        };
        if restore.complete && !restore.partial {
            return;
        }
        restore
            .objects
            .iter()
            .filter(|(_, entry)| {
                matches!(
                    entry.state,
                    ObjectState::Pending | ObjectState::Loading | ObjectState::Failed(_)
                )
            })
            .map(|(key, entry)| {
                (
                    key.clone(),
                    entry.names.clone(),
                    entry.env_refs,
                    entry.state.clone(),
                )
            })
            .collect()
    };

    for (key, names, env_refs, state) in candidates {
        let still_bound = names
            .iter()
            .any(|name| global_pending_key(name).as_deref() == Some(key.as_str()));

        // A load interrupted in user code leaves the object pending.
        // Objects environments refer to are left for the background loader.
        if let ObjectState::Failed(_) = state {
            if !still_bound {
                set_state(&key, ObjectState::Discarded);
            }
        } else if still_bound || env_refs > 0 {
            if state == ObjectState::Loading && still_bound {
                r_call("suspend_rebind", &key).log_err();
            }
            set_state(&key, ObjectState::Pending);
        } else {
            set_state(&key, ObjectState::Discarded);
        }
    }
}

#[cfg(any(test, feature = "testing"))]
pub(crate) fn testing_reset() {
    *RESTORE.lock().unwrap() = None;
    pending::clear();
}

/// Size on disk of a pending object, given its binding's promise
pub(crate) fn pending_bytes(x: SEXP) -> Option<u64> {
    let key = pending::pending_key(x)?;
    let guard = RESTORE.lock().unwrap();
    Some(guard.as_ref()?.objects.get(&key)?.bytes)
}

fn prepare(parent: JupyterHeader, dir: PathBuf, iopub_tx: &Sender<IOPubMessage>) -> RestoreReply {
    if RESTORE.lock().unwrap().is_some() {
        return RestoreReply::error("already_prepared");
    }

    let (manifest, variables) = match read_files(&dir) {
        Ok(files) => files,
        Err(err) => return RestoreReply::error(&format!("{err}")),
    };
    if manifest.version > manifest::FORMAT_VERSION {
        return RestoreReply::error("unsupported_format");
    }
    if manifest.endian != manifest::endian() {
        return RestoreReply::error("incompatible_format");
    }

    // Objects carried over as failed stay failed until retried
    let mut objects = HashMap::new();
    for object in manifest.objects.iter() {
        let state = match &object.error {
            Some(error) => ObjectState::Failed(error.clone()),
            None => ObjectState::Pending,
        };
        objects.insert(object.key.clone(), Entry {
            names: object.names.clone(),
            bytes: object.bytes,
            cost: object.bytes,
            env_refs: object.env_refs,
            state,
        });
    }
    // Loading an object loads the objects it refers to
    for object in manifest.objects.iter() {
        let deps = object.deps.iter().flatten();
        let extra: u64 = deps
            .filter_map(|key| objects.get(key))
            .map(|dep| dep.bytes)
            .sum();
        if let Some(entry) = objects.get_mut(&object.key) {
            entry.cost += extra;
        }
    }
    let failed_objects = manifest
        .objects
        .iter()
        .filter(|object| object.error.is_some())
        .count() as u64;
    let mut order: Vec<&String> = objects.keys().collect();
    order.sort_by_key(|key| (objects[*key].cost, (*key).clone()));
    let order = order.into_iter().cloned().collect();

    *RESTORE.lock().unwrap() = Some(Restore {
        parent,
        iopub_tx: iopub_tx.clone(),
        objects,
        order,
        front: VecDeque::new(),
        loaded_bytes: 0,
        loaded_objects: 0,
        failed_objects,
        quiet: true,
        loading: false,
        paused: false,
        complete: false,
        partial: false,
    });

    let (done_tx, done_rx) = crossbeam::channel::bounded(1);
    r_task::spawn(RTask::send_idle_without_capture(async move || {
        let result = prepare_r(dir, manifest, variables);
        done_tx.send(result).log_err();
    }));

    let result = match done_rx.recv_timeout(PREPARE_TIMEOUT) {
        Ok(result) => result,
        Err(err) => Err(anyhow!("R did not reach its prompt: {err}")),
    };

    let mut guard = RESTORE.lock().unwrap();
    let Some(restore) = guard.as_mut() else {
        return RestoreReply::error("not_prepared");
    };
    // Objects bound before the failure stay pending, for `discard`
    let warnings = match result {
        Ok(warnings) => warnings,
        Err(err) => {
            restore.quiet = false;
            return RestoreReply::error(&format!("{err}"));
        },
    };

    let reply = RestoreReply {
        warnings,
        totals: Some(RestoreTotals {
            total_bytes: restore.objects.values().map(|entry| entry.bytes).sum(),
            total_objects: restore.objects.len() as u64,
            loaded_bytes: restore.loaded_bytes,
            loaded_objects: restore.loaded_objects,
        }),
        ..RestoreReply::ok()
    };
    restore.quiet = false;
    restore.complete_if_done();
    reply
}

fn read_files(dir: &std::path::Path) -> anyhow::Result<(Manifest, VariablesFile)> {
    let manifest: Manifest = manifest::read_json(&dir.join(manifest::MANIFEST_FILE))?;
    let variables =
        manifest::read_json(&dir.join(manifest::VARIABLES_FILE)).unwrap_or(VariablesFile {
            version: manifest::FORMAT_VERSION,
            variables: vec![],
        });
    Ok((manifest, variables))
}

/// Runs on the R thread. Restores process state, binds the pending objects
/// and loads small ones. Returns warnings.
fn prepare_r(
    dir: PathBuf,
    manifest: Manifest,
    variables: VariablesFile,
) -> anyhow::Result<Vec<String>> {
    // Display records for pending objects. Saved children carry access keys
    // only valid for the Ark that wrote them.
    let same_ark = manifest.ark_version == ARK_VERSION;
    let mut records: HashMap<String, SavedVariable> = variables
        .variables
        .into_iter()
        .map(|saved| (saved.variable.access_key.clone(), saved))
        .collect();
    for object in manifest.objects.iter() {
        let Some(saved) = object.names.iter().find_map(|name| records.remove(name)) else {
            continue;
        };
        let state = match object.error {
            Some(_) => VariableLoadState::Failed,
            None => VariableLoadState::Pending,
        };
        pending::register(&object.key, PendingRecord {
            variable: saved.variable,
            children: same_ark.then_some(saved.children),
            state,
        });
    }

    let warnings: Vec<String> = RFunction::from("suspend_prepare")
        .add(dir.to_string_lossy().to_string())
        .call_in(ARK_ENVS.positron_ns)
        .map_err(|err| anyhow!("Can't restore the session: {}", stream::error_message(err)))?
        .try_into()?;

    // Active bindings were bound eagerly
    for object in manifest.objects.iter().filter(|object| object.active) {
        set_state(&object.key, ObjectState::Loaded);
    }

    Console::get_mut().set_execution_count(manifest.execution_count);
    plots::restore(&dir, &manifest.r_version).log_err();

    load_eagerly();
    EVENTS.environment_changed.emit(());

    Ok(warnings)
}

/// Loads the smallest objects within the eager budget
fn load_eagerly() {
    let start = Instant::now();
    let mut bytes = 0;

    loop {
        if start.elapsed() > EAGER_TIME {
            break;
        }
        let Some((key, size)) = next_key() else {
            break;
        };
        bytes += size;
        if bytes > EAGER_BYTES {
            break;
        }
        if let LoadOutcome::Interrupted = load_key(&key) {
            break;
        }
    }
}

/// The background loader, one object per step
async fn load() {
    loop {
        let next = {
            let mut guard = RESTORE.lock().unwrap();
            let Some(restore) = guard.as_mut() else {
                return;
            };
            if restore.paused {
                restore.loading = false;
                return;
            }
            restore.next_key()
        };
        let Some((key, _)) = next else {
            if let Some(restore) = RESTORE.lock().unwrap().as_mut() {
                restore.loading = false;
            }
            return;
        };

        // The event loop runs with interrupts suspended. An interrupt aborts
        // the object being loaded.
        let outcome = {
            let _interrupts = RLocalInterruptsSuspended::new(false);
            load_key(&key)
        };
        if let LoadOutcome::Interrupted = outcome {
            if let Some(restore) = RESTORE.lock().unwrap().as_mut() {
                restore.paused = true;
                restore.loading = false;
            }
            return;
        }

        tokio::task::yield_now().await;
    }
}

fn next_key() -> Option<(String, u64)> {
    RESTORE.lock().unwrap().as_mut()?.next_key()
}

enum LoadOutcome {
    Done,
    Interrupted,
}

/// Loads one object by forcing one of its pending bindings. The fetch
/// reports `loading`, `loaded` and `failed` itself.
fn load_key(key: &str) -> LoadOutcome {
    let Some((names, state)) = RESTORE.lock().unwrap().as_ref().and_then(|restore| {
        let entry = restore.objects.get(key)?;
        Some((entry.names.clone(), entry.state.clone()))
    }) else {
        return LoadOutcome::Done;
    };

    // A failed object requested by name is tried again
    if let ObjectState::Failed(_) = state {
        if let Err(err) = r_call("suspend_retry", key) {
            log::error!("Can't retry `{key}`: {err:?}");
            return LoadOutcome::Done;
        }
        set_state(key, ObjectState::Pending);
    }

    for name in names.iter() {
        if global_pending_key(name).as_deref() != Some(key) {
            continue;
        }
        let promise = unsafe { Rf_findVarInFrame(R_GlobalEnv, harp::r_symbol!(name)) };
        return match r_promise_force_with_rollback(promise) {
            Ok(_) => LoadOutcome::Done,
            Err(harp::Error::TryCatchError(err)) => {
                // The fetch reports its own failures; this catches the rest
                if is_loading(key) {
                    set_state(key, ObjectState::Failed(err.message));
                }
                LoadOutcome::Done
            },
            // Anything else jumping out is an interrupt
            Err(_) => {
                set_state(key, ObjectState::Pending);
                LoadOutcome::Interrupted
            },
        };
    }

    // No pending binding is left. Environments may still refer to the
    // object.
    match r_call("suspend_load_for_envs", key) {
        Ok(loaded) if bool::try_from(loaded.clone()).unwrap_or(false) => {},
        Ok(_) => set_state(key, ObjectState::Discarded),
        Err(harp::Error::TryCatchError(_)) => {},
        Err(_) => {
            set_state(key, ObjectState::Pending);
            return LoadOutcome::Interrupted;
        },
    }
    LoadOutcome::Done
}

/// Drops pending and failed objects
fn discard(keys: Vec<String>) {
    let state_of = |key: &str| {
        RESTORE
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|restore| Some(restore.objects.get(key)?.state.clone()))
    };

    for key in keys {
        let Some(state) = state_of(&key) else {
            continue;
        };
        if !matches!(state, ObjectState::Pending | ObjectState::Failed(_)) {
            continue;
        }

        r_call("suspend_discard", &key).log_err();

        // Unless environments needed it loaded
        if state_of(&key) == Some(state) {
            set_state(&key, ObjectState::Discarded);
        }
    }
    EVENTS.environment_changed.emit(());
}

fn is_loading(key: &str) -> bool {
    RESTORE.lock().unwrap().as_ref().is_some_and(|restore| {
        restore
            .objects
            .get(key)
            .is_some_and(|entry| entry.state == ObjectState::Loading)
    })
}

fn r_call(fun: &str, key: &str) -> harp::Result<RObject> {
    RFunction::from(fun).add(key).call_in(ARK_ENVS.positron_ns)
}

/// The key of the pending or failed promise bound to `name` in the global
/// environment.
fn global_pending_key(name: &str) -> Option<String> {
    pending::binding_pending_key(unsafe { R_GlobalEnv }, name)
}

fn set_state(key: &str, state: ObjectState) {
    let interrupted = {
        let mut guard = RESTORE.lock().unwrap();
        let Some(restore) = guard.as_mut() else {
            return;
        };
        let was_loading = restore
            .objects
            .get(key)
            .is_some_and(|entry| entry.state == ObjectState::Loading);
        let interrupted = was_loading && state == ObjectState::Pending;
        restore.set_state(key, state);
        interrupted
    };

    // The variables pane showed it as loading
    if interrupted {
        EVENTS
            .pending_variables
            .emit(state_variables(key, VariableLoadState::Pending));
    }
}

impl Restore {
    fn keys_of(&self, names: &[String]) -> Vec<String> {
        names
            .iter()
            .filter_map(|name| {
                self.objects
                    .iter()
                    .find(|(_, entry)| entry.names.contains(name))
                    .map(|(key, _)| key.clone())
            })
            .collect()
    }

    fn discardable_keys(&self) -> Vec<String> {
        self.order
            .iter()
            .filter(|key| {
                matches!(
                    self.objects[*key].state,
                    ObjectState::Pending | ObjectState::Failed(_)
                )
            })
            .cloned()
            .collect()
    }

    /// The next object to load: requested ones first, then smallest first.
    /// Failed objects are retried only when requested.
    fn next_key(&mut self) -> Option<(String, u64)> {
        while let Some(key) = self.front.pop_front() {
            let Some(entry) = self.objects.get(&key) else {
                continue;
            };
            if matches!(entry.state, ObjectState::Pending | ObjectState::Failed(_)) {
                return Some((key, entry.cost));
            }
        }
        self.order
            .iter()
            .find(|key| self.objects[*key].state == ObjectState::Pending)
            .map(|key| (key.clone(), self.objects[key].cost))
    }

    /// Records a state change and reports it
    fn set_state(&mut self, key: &str, state: ObjectState) {
        let Some(entry) = self.objects.get_mut(key) else {
            return;
        };
        if entry.state == state {
            return;
        }

        if let ObjectState::Failed(_) = entry.state {
            self.failed_objects -= 1;
        }
        match &state {
            ObjectState::Loaded => {
                self.loaded_bytes += entry.bytes;
                self.loaded_objects += 1;
                pending::remove(key);
            },
            ObjectState::Failed(_) => {
                self.failed_objects += 1;
                pending::set_state(key, VariableLoadState::Failed);
            },
            ObjectState::Discarded => pending::remove(key),
            ObjectState::Loading => pending::set_state(key, VariableLoadState::Loading),
            ObjectState::Pending => pending::set_state(key, VariableLoadState::Pending),
        }
        entry.state = state.clone();

        let (state, error) = match state {
            ObjectState::Loading => (RestoreObjectState::Loading, None),
            ObjectState::Loaded => (RestoreObjectState::Loaded, None),
            ObjectState::Failed(error) => (RestoreObjectState::Failed, Some(error)),
            ObjectState::Discarded => (RestoreObjectState::Discarded, None),
            // A load was interrupted. There is no message for this.
            ObjectState::Pending => return,
        };

        let progress = RestoreProgress {
            name: entry.names.first().cloned().unwrap_or_default(),
            state,
            bytes: entry.bytes,
            error,
            loaded_bytes: self.loaded_bytes,
            loaded_objects: self.loaded_objects,
            failed_objects: self.failed_objects,
            pending_objects: self.pending_count(),
        };

        if !self.quiet {
            self.iopub_tx
                .send(IOPubMessage::RestoreProgress(self.parent.clone(), progress))
                .log_err();
        }
        self.complete_if_done();
    }

    fn pending_count(&self) -> u64 {
        self.objects
            .values()
            .filter(|entry| matches!(entry.state, ObjectState::Pending | ObjectState::Loading))
            .count() as u64
    }

    /// Sends `restore_complete` once nothing is pending, and again with `ok`
    /// once no failed object remains after a `partial` one
    fn complete_if_done(&mut self) {
        if self.quiet || self.pending_count() > 0 || (self.complete && !self.partial) {
            return;
        }

        let failed: Vec<FailedObject> = self
            .objects
            .values()
            .filter_map(|entry| match &entry.state {
                ObjectState::Failed(error) => Some(FailedObject {
                    name: entry.names.first().cloned().unwrap_or_default(),
                    error: error.clone(),
                }),
                _ => None,
            })
            .collect();
        if self.complete && !failed.is_empty() {
            return;
        }
        self.complete = true;
        self.partial = !failed.is_empty();
        let status = if self.partial {
            RestoreCompleteStatus::Partial
        } else {
            RestoreCompleteStatus::Ok
        };

        self.iopub_tx
            .send(IOPubMessage::RestoreComplete(
                self.parent.clone(),
                RestoreComplete { status, failed },
            ))
            .log_err();
    }
}

/// Called by `.ps.suspend_fetch()` as an object loads.
#[harp::register]
unsafe extern "C-unwind" fn ps_suspend_restore_event(
    key: SEXP,
    state: SEXP,
    error: SEXP,
) -> anyhow::Result<SEXP> {
    let key: String = RObject::view(key).try_into()?;
    let state: String = RObject::view(state).try_into()?;

    let state = match state.as_str() {
        "loading" => ObjectState::Loading,
        "loaded" => ObjectState::Loaded,
        "failed" => ObjectState::Failed(RObject::view(error).try_into()?),
        _ => return Err(anyhow!("Unknown restore state `{state}`")),
    };
    let changed = matches!(state, ObjectState::Loaded | ObjectState::Failed(_));
    let loading = state == ObjectState::Loading;

    set_state(&key, state);

    if changed {
        EVENTS.environment_changed.emit(());
    }
    if loading {
        EVENTS
            .pending_variables
            .emit(state_variables(&key, VariableLoadState::Loading));
    }
    Ok(harp::r_null())
}

/// Records, as `state`, of the global names still bound to the pending
/// object `key`
fn state_variables(key: &str, state: VariableLoadState) -> Vec<Variable> {
    let names = RESTORE
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|restore| Some(restore.objects.get(key)?.names.clone()))
        .unwrap_or_default();
    names
        .iter()
        .filter(|name| global_pending_key(name).as_deref() == Some(key))
        .filter_map(|name| pending::state_variable(name, key, state.clone()))
        .collect()
}

/// The key of the pending promise bound to `name` in `env`, or `NULL`.
#[harp::register]
unsafe extern "C-unwind" fn ps_suspend_pending_key(env: SEXP, name: SEXP) -> anyhow::Result<SEXP> {
    let name: String = RObject::view(name).try_into()?;
    match pending::binding_pending_key(env, &name) {
        Some(key) => Ok(RObject::from(key).sexp),
        None => Ok(harp::r_null()),
    }
}
