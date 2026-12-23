//
// save.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

//! `suspend_request`: saves the global environment in an idle task, one
//! object per step, so a `cancel` lands between objects.

use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use amalthea::comm::variables_comm::Variable;
use amalthea::socket::iopub::IOPubMessage;
use amalthea::wire::header::JupyterHeader;
use amalthea::wire::originator::Originator;
use amalthea::wire::suspend::SkippedObject;
use amalthea::wire::suspend::SuspendAction;
use amalthea::wire::suspend::SuspendBlocker;
use amalthea::wire::suspend::SuspendComplete;
use amalthea::wire::suspend::SuspendCompleteStatus;
use amalthea::wire::suspend::SuspendProgress;
use amalthea::wire::suspend::SuspendReply;
use amalthea::wire::suspend::SuspendRequest;
use amalthea::wire::suspend::Unserializable;
use anyhow::anyhow;
use crossbeam::channel::RecvTimeoutError;
use crossbeam::channel::Sender;
use harp::environment::Binding;
use harp::environment::BindingValue;
use harp::environment::Environment;
use harp::exec::RFunction;
use harp::exec::RFunctionExt;
use harp::raii::RLocalInterruptsSuspended;
use harp::symbol::RSymbol;
use harp::RObject;
use libr::R_GlobalEnv;
use serde::Deserialize;
use serde_json::Value;
use stdext::result::ResultExt;

use crate::console::prompt_state;
use crate::console::Console;
use crate::console::PromptKind;
use crate::modules::ARK_ENVS;
use crate::panic;
use crate::panic::Recovery;
use crate::r_task;
use crate::r_task::try_r_task;
use crate::r_task::RTask;
use crate::suspend::manifest;
use crate::suspend::manifest::Manifest;
use crate::suspend::manifest::ManifestObject;
use crate::suspend::manifest::SavedVariable;
use crate::suspend::manifest::VariablesFile;
use crate::suspend::plots;
use crate::suspend::restore;
use crate::suspend::stream;
use crate::suspend::stream::BYTES_WRITTEN;
use crate::suspend::ARK_VERSION;
use crate::suspend::SUSPENDED;
use crate::variables::variable::PositronVariable;

/// Children saved per variable, for display before it is loaded
const MAX_SAVED_CHILDREN: usize = 100;

/// Environments written per step
const ENVS_PER_STEP: i32 = 500;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);

enum State {
    Idle,
    Queued { id: u64, parent: JupyterHeader },
    Running { cancel: Arc<AtomicBool> },
}

static STATE: Mutex<State> = Mutex::new(State::Idle);
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// Runs on the control thread. Never waits on R for long.
pub(crate) fn handle_suspend_request(
    originator: Originator,
    req: &SuspendRequest,
    iopub_tx: &Sender<IOPubMessage>,
) -> SuspendReply {
    if req.version != 1 {
        return SuspendReply::error("unsupported_version");
    }

    match req.action {
        SuspendAction::Check => check(req.unserializable),
        SuspendAction::Start => start(originator, req, iopub_tx),
        SuspendAction::Cancel => cancel(iopub_tx),
    }
}

fn check(unserializable: Unserializable) -> SuspendReply {
    let blockers = prompt_blockers();
    if !blockers.is_empty() {
        return SuspendReply::blocked(blockers);
    }

    // Size the session if R is at its prompt. A busy R gives no estimate.
    let survey = panic::catch_unwind(Recovery::Always, || try_r_task(survey))
        .ok()
        .flatten();
    let Some(survey) = survey else {
        return SuspendReply::ok();
    };

    // Report the size even when blocked, so the supervisor can check the space
    // for a suspend that skips the unserializable objects.
    let reply = if unserializable == Unserializable::Block && !survey.unserializable.is_empty() {
        SuspendReply::blocked(vec![unserializable_blocker(
            "Some objects cannot be saved",
            survey.unserializable,
        )])
    } else {
        SuspendReply::ok()
    };

    SuspendReply {
        estimate_bytes: Some(survey.bytes),
        object_count: Some(survey.objects),
        ..reply
    }
}

fn start(
    originator: Originator,
    req: &SuspendRequest,
    iopub_tx: &Sender<IOPubMessage>,
) -> SuspendReply {
    let Some(path) = &req.path else {
        return SuspendReply::error("missing_path");
    };
    let blockers = prompt_blockers();
    if !blockers.is_empty() {
        return SuspendReply::blocked(blockers);
    }

    let mut state = STATE.lock().unwrap();
    if !matches!(*state, State::Idle) {
        return SuspendReply::error("already_suspending");
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let parent = originator.header;
    *state = State::Queued {
        id,
        parent: parent.clone(),
    };
    drop(state);

    let task = SaveTask {
        id,
        parent,
        dir: PathBuf::from(path),
        max_bytes: req.max_bytes,
        unserializable: req.unserializable,
        iopub_tx: iopub_tx.clone(),
    };
    r_task::spawn(RTask::send_idle_without_capture(move || task.run()));

    SuspendReply::ok()
}

fn cancel(iopub_tx: &Sender<IOPubMessage>) -> SuspendReply {
    let mut state = STATE.lock().unwrap();
    match &*state {
        State::Queued { parent, .. } => {
            // The task is still in the idle queue. Abandon it: it finds the
            // state changed when it starts, and returns at once.
            let parent = parent.clone();
            *state = State::Idle;
            drop(state);
            send_complete(iopub_tx, &parent, SuspendComplete {
                status: SuspendCompleteStatus::Cancelled,
                ..empty_complete()
            });
        },
        State::Running { cancel } => cancel.store(true, Ordering::Release),
        State::Idle => {},
    }
    SuspendReply::ok()
}

fn prompt_blockers() -> Vec<SuspendBlocker> {
    let message = match prompt_state() {
        Some(PromptKind::Browser) => "R is stopped in the debugger",
        Some(PromptKind::InputRequest) => "R is waiting for input",
        Some(PromptKind::TopLevel) | None => return vec![],
    };
    vec![SuspendBlocker {
        kind: String::from("prompt"),
        message: String::from(message),
        objects: vec![],
    }]
}

fn unserializable_blocker(message: &str, objects: Vec<String>) -> SuspendBlocker {
    SuspendBlocker {
        kind: String::from("unserializable"),
        message: String::from(message),
        objects,
    }
}

/// One blocker for each reason objects were skipped
fn skipped_blockers(skipped: &[SkippedObject]) -> Vec<SuspendBlocker> {
    let mut blockers: Vec<SuspendBlocker> = vec![];
    for skip in skipped {
        match blockers.iter_mut().find(|b| b.message == skip.reason) {
            Some(blocker) => blocker.objects.push(skip.name.clone()),
            None => blockers.push(unserializable_blocker(&skip.reason, vec![skip
                .name
                .clone()])),
        }
    }
    blockers
}

struct Survey {
    bytes: u64,
    objects: u64,
    unserializable: Vec<String>,
}

/// In-memory size of the global environment, and the objects that are
/// unserializable by type. Pending objects count with their size on disk.
fn survey() -> Survey {
    let env = Environment::view(unsafe { R_GlobalEnv });
    let mut survey = Survey {
        bytes: 0,
        objects: 0,
        unserializable: vec![],
    };

    for binding in env.iter().filter_map(|binding| binding.ok()) {
        survey.objects += 1;
        match &binding.value {
            BindingValue::Standard { object } | BindingValue::Altrep { object, .. } => {
                survey.bytes += harp::size::r_size(object.sexp).unwrap_or(0) as u64;
                if is_unserializable(object) {
                    survey.unserializable.push(binding.name.to_string());
                }
            },
            BindingValue::Promise { promise } => {
                survey.bytes += restore::pending_bytes(promise.sexp).unwrap_or(0);
            },
            BindingValue::Active { .. } => {},
        }
    }

    survey
}

fn is_unserializable(object: &RObject) -> bool {
    let kind = harp::utils::r_typeof(object.sexp);
    kind == libr::EXTPTRSXP ||
        kind == libr::WEAKREFSXP ||
        harp::utils::r_inherits(object.sexp, "connection") ||
        harp::utils::r_inherits(object.sexp, "DBIConnection")
}

struct SaveTask {
    id: u64,
    parent: JupyterHeader,
    dir: PathBuf,
    max_bytes: Option<u64>,
    unserializable: Unserializable,
    iopub_tx: Sender<IOPubMessage>,
}

enum SaveError {
    Cancelled,
    Blocked(Vec<SuspendBlocker>),
    Failed(String),
}

impl From<anyhow::Error> for SaveError {
    fn from(err: anyhow::Error) -> Self {
        SaveError::Failed(format!("{err}"))
    }
}

impl From<harp::Error> for SaveError {
    fn from(err: harp::Error) -> Self {
        SaveError::Failed(format!("{}", stream::error_message(err)))
    }
}

/// Progress shared with the heartbeat thread
#[derive(Default)]
struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    current: Mutex<Option<String>>,
}

/// The result of the R side of the save
#[derive(Deserialize)]
struct Saved {
    objects: Vec<ManifestObject>,
    skipped: Vec<SkippedObject>,
}

impl SaveTask {
    /// Runs on the R thread, at a top-level prompt only.
    async fn run(self) {
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut state = STATE.lock().unwrap();
            match &*state {
                State::Queued { id, .. } if *id == self.id => {
                    *state = State::Running {
                        cancel: Arc::clone(&cancel),
                    };
                },
                // Cancelled before reaching the safe point
                _ => return,
            }
        }

        BYTES_WRITTEN.store(0, Ordering::Relaxed);
        let progress = Arc::new(Progress::default());

        // Safe point reached
        self.send_progress(&progress);

        // Heartbeat while R is inside one long `R_Serialize()`
        let (done_tx, done_rx) = crossbeam::channel::bounded::<()>(0);
        let heartbeat = {
            let parent = self.parent.clone();
            let iopub_tx = self.iopub_tx.clone();
            let progress = Arc::clone(&progress);
            std::thread::spawn(move || {
                while let Err(RecvTimeoutError::Timeout) = done_rx.recv_timeout(HEARTBEAT_INTERVAL)
                {
                    send_progress(&iopub_tx, &parent, &progress);
                }
            })
        };

        let result = self.save(&cancel, &progress).await;

        drop(done_tx);
        heartbeat.join().ok();
        stream::bundle_close().log_err();

        let complete = match result {
            Ok(saved) => {
                SUSPENDED.store(true, Ordering::Release);
                SuspendComplete {
                    status: SuspendCompleteStatus::Ok,
                    bytes: saved.objects.iter().map(|object| object.bytes).sum(),
                    object_count: saved.objects.len() as u64,
                    skipped: saved.skipped,
                    ..empty_complete()
                }
            },
            Err(err) => {
                clear_dir(&self.dir).log_err();
                match err {
                    SaveError::Cancelled => SuspendComplete {
                        status: SuspendCompleteStatus::Cancelled,
                        ..empty_complete()
                    },
                    SaveError::Blocked(blockers) => SuspendComplete {
                        status: SuspendCompleteStatus::Error,
                        error: Some(String::from("blocked")),
                        blockers,
                        ..empty_complete()
                    },
                    SaveError::Failed(error) => SuspendComplete {
                        status: SuspendCompleteStatus::Error,
                        error: Some(error),
                        ..empty_complete()
                    },
                }
            },
        };

        *STATE.lock().unwrap() = State::Idle;
        send_complete(&self.iopub_tx, &self.parent, complete);
    }

    async fn save(&self, cancel: &AtomicBool, progress: &Progress) -> Result<Saved, SaveError> {
        let ns = RObject::view(ARK_ENVS.positron_ns);
        let dir = self.dir.to_string_lossy().to_string();
        let compress = harp::get_option_bool("ark.suspend.compress");

        let st = r_call(
            RFunction::from("suspend_save_begin").add(dir).add(compress),
            &ns,
        )?;

        let names = RObject::view(Environment::view(st.sexp).find("names")?);
        let names: Vec<Vec<String>> = (0..names.length())
            .map(|i| RObject::view(harp::list_get(names.sexp, i)).try_into())
            .collect::<harp::Result<_>>()?;
        progress.total.store(names.len() as u64, Ordering::Relaxed);

        // One step per object
        for (i, names) in names.iter().enumerate() {
            self.check_step(cancel)?;
            *progress.current.lock().unwrap() = names.first().cloned();

            let index = (i + 1) as i32;
            let result = r_call(
                RFunction::from("suspend_save_object")
                    .add(st.clone())
                    .add(index),
                &ns,
            );
            if let Err(err) = result {
                let message = format!("Could not be saved: {}", stream::error_message(err));
                if self.unserializable == Unserializable::Block {
                    return Err(SaveError::Blocked(vec![unserializable_blocker(
                        &message,
                        names.clone(),
                    )]));
                }
                r_call(
                    RFunction::from("suspend_save_failed")
                        .add(st.clone())
                        .add(index)
                        .add(message),
                    &ns,
                )?;
            }

            progress.done.store(index as u64, Ordering::Relaxed);
            self.send_progress(progress);
            tokio::task::yield_now().await;
        }

        // Environments reached from the objects, in batches
        *progress.current.lock().unwrap() = None;
        stream::bundle_open(&self.dir.join("envs.rdb"), compress)?;
        loop {
            self.check_step(cancel)?;
            let done: bool = r_call(
                RFunction::from("suspend_save_envs")
                    .add(st.clone())
                    .add(ENVS_PER_STEP),
                &ns,
            )?
            .try_into()?;
            if done {
                break;
            }
            tokio::task::yield_now().await;
        }
        stream::bundle_close()?;

        let saved = r_call(RFunction::from("suspend_save_finish").add(st), &ns)?;
        let saved: Saved = serde_json::from_value(null_to_empty_arrays(Value::try_from(saved)?))
            .map_err(|err| anyhow!("Can't read saved objects: {err}"))?;

        if self.unserializable == Unserializable::Block && !saved.skipped.is_empty() {
            return Err(SaveError::Blocked(skipped_blockers(&saved.skipped)));
        }

        self.check_step(cancel)?;
        plots::save(&self.dir, self.max_bytes).log_err();
        self.write_variables(&saved.objects)?;
        self.write_manifest(&saved, compress)?;
        sync_dir(&self.dir).log_err();

        Ok(saved)
    }

    fn check_step(&self, cancel: &AtomicBool) -> Result<(), SaveError> {
        if cancel.load(Ordering::Acquire) {
            return Err(SaveError::Cancelled);
        }
        if let Some(max_bytes) = self.max_bytes {
            if BYTES_WRITTEN.load(Ordering::Relaxed) > max_bytes {
                return Err(SaveError::Failed(String::from("max_bytes_exceeded")));
            }
        }
        Ok(())
    }

    /// Display records of every visible saved variable, as the variables
    /// comm shows them now.
    fn write_variables(&self, objects: &[ManifestObject]) -> anyhow::Result<()> {
        let env = Environment::view(unsafe { R_GlobalEnv });
        let mut variables = vec![];

        for object in objects.iter().filter(|object| !object.active) {
            for name in object.names.iter().filter(|name| !name.starts_with('.')) {
                let binding = Binding::new(&env, RSymbol::from(name.as_str()))?;
                let variable = PositronVariable::new(&binding).var();
                let (children, total) = saved_children(&variable, name);
                variables.push(SavedVariable {
                    variable,
                    disk_bytes: object.bytes,
                    children,
                    children_truncated: total > MAX_SAVED_CHILDREN,
                });
            }
        }

        let file = VariablesFile {
            version: manifest::FORMAT_VERSION,
            variables,
        };
        manifest::write_json(&self.dir.join(manifest::VARIABLES_FILE), &file)
    }

    fn write_manifest(&self, saved: &Saved, compress: bool) -> anyhow::Result<()> {
        let r_version: String = harp::parse_eval_base("as.character(getRversion())")?.try_into()?;
        let manifest = Manifest {
            version: manifest::FORMAT_VERSION,
            ark_version: String::from(ARK_VERSION),
            r_version,
            endian: String::from(manifest::endian()),
            compress,
            execution_count: Console::get().execution_count(),
            objects: saved.objects.clone(),
            skipped: saved.skipped.clone(),
        };
        manifest::write_json(&self.dir.join(manifest::MANIFEST_FILE), &manifest)
    }

    fn send_progress(&self, progress: &Progress) {
        send_progress(&self.iopub_tx, &self.parent, progress);
    }
}

fn saved_children(variable: &Variable, name: &str) -> (Vec<Variable>, usize) {
    if !variable.has_children {
        return (vec![], 0);
    }
    let env = RObject::view(unsafe { R_GlobalEnv });
    let path = [String::from(name)];
    PositronVariable::inspect_children(env, &path, 0..MAX_SAVED_CHILDREN).unwrap_or_default()
}

/// Calls `fun` in Ark's namespace. Interrupts are deferred: the save stops
/// only on `cancel`.
fn r_call(fun: &mut RFunction, ns: &RObject) -> harp::Result<RObject> {
    let _interrupts = RLocalInterruptsSuspended::new(true);
    fun.call_in(ns.sexp)
}

/// R's empty lists convert to JSON `null`
fn null_to_empty_arrays(value: Value) -> Value {
    let Value::Object(mut map) = value else {
        return value;
    };
    for (_, field) in map.iter_mut() {
        if field.is_null() {
            *field = Value::Array(vec![]);
        }
    }
    Value::Object(map)
}

/// Removes everything written into `dir`, leaving `dir` itself.
fn clear_dir(dir: &Path) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> anyhow::Result<()> {
    std::fs::File::open(dir)?.sync_all()?;
    std::fs::File::open(dir.join("objects"))?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> anyhow::Result<()> {
    Ok(())
}

fn send_progress(iopub_tx: &Sender<IOPubMessage>, parent: &JupyterHeader, progress: &Progress) {
    let content = SuspendProgress {
        objects_done: progress.done.load(Ordering::Relaxed),
        objects_total: progress.total.load(Ordering::Relaxed),
        bytes_done: BYTES_WRITTEN.load(Ordering::Relaxed),
        current: progress.current.lock().unwrap().clone(),
    };
    iopub_tx
        .send(IOPubMessage::SuspendProgress(parent.clone(), content))
        .log_err();
}

fn send_complete(
    iopub_tx: &Sender<IOPubMessage>,
    parent: &JupyterHeader,
    content: SuspendComplete,
) {
    iopub_tx
        .send(IOPubMessage::SuspendComplete(parent.clone(), content))
        .log_err();
}

fn empty_complete() -> SuspendComplete {
    SuspendComplete {
        status: SuspendCompleteStatus::Ok,
        error: None,
        bytes: 0,
        object_count: 0,
        skipped: vec![],
        blockers: vec![],
    }
}
