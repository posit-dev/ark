//
// suspend.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//

//! The suspend protocol: `suspend_request` saves the global environment,
//! `restore_request` restores it lazily. Both run in one process here: after
//! a suspend the test clears the global environment and restores into it.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use amalthea::comm::variables_comm::Variable;
use amalthea::comm::variables_comm::VariableLoadState;
use amalthea::comm::variables_comm::VariablesFrontendEvent;
use amalthea::fixtures::dummy_frontend::ExecuteRequestOptions;
use amalthea::wire::comm_close::CommClose;
use amalthea::wire::comm_msg::CommWireMsg;
use amalthea::wire::comm_open::CommOpen;
use amalthea::wire::jupyter_message::Message;
use amalthea::wire::jupyter_message::Status;
use amalthea::wire::status::ExecutionState;
use amalthea::wire::suspend::RestoreAction;
use amalthea::wire::suspend::RestoreCompleteStatus;
use amalthea::wire::suspend::RestoreObjectState;
use amalthea::wire::suspend::RestoreReply;
use amalthea::wire::suspend::RestoreRequest;
use amalthea::wire::suspend::SuspendAction;
use amalthea::wire::suspend::SuspendBlocker;
use amalthea::wire::suspend::SuspendComplete;
use amalthea::wire::suspend::SuspendCompleteStatus;
use amalthea::wire::suspend::SuspendReply;
use amalthea::wire::suspend::SuspendRequest;
use amalthea::wire::suspend::Unserializable;
use ark::modules::ARK_ENVS;
use ark::r_task::r_task;
use ark::variables::pending;
use ark_test::DummyArkFrontend;
use serde_json::json;
use serde_json::Value;

const TIMEOUT: Duration = Duration::from_secs(60);

/// A suspend directory, deleted on drop, including when the test fails
struct TempDir(tempfile::TempDir);

impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        self.0.path()
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        self.0.path()
    }
}

fn tempdir() -> TempDir {
    TempDir(
        tempfile::Builder::new()
            .prefix("ark-suspend-")
            .tempdir()
            .unwrap(),
    )
}

fn suspend(
    frontend: &DummyArkFrontend,
    action: SuspendAction,
    dir: Option<&Path>,
    unserializable: Unserializable,
) -> (String, SuspendReply) {
    let id = frontend.send_control(SuspendRequest {
        version: 1,
        action,
        path: dir.map(|dir| dir.to_string_lossy().to_string()),
        max_bytes: None,
        unserializable,
    });
    match frontend.recv_control() {
        Message::SuspendReply(msg) => (id, msg.content),
        other => panic!("Expected suspend_reply, got {other:?}"),
    }
}

fn restore(
    frontend: &DummyArkFrontend,
    action: RestoreAction,
    dir: Option<&Path>,
    names: Option<Vec<&str>>,
) -> (String, RestoreReply) {
    let id = frontend.send_control(RestoreRequest {
        version: 1,
        action,
        path: dir.map(|dir| dir.to_string_lossy().to_string()),
        names: names.map(|names| names.into_iter().map(String::from).collect()),
    });
    match frontend.recv_control() {
        Message::RestoreReply(msg) => (id, msg.content),
        other => panic!("Expected restore_reply, got {other:?}"),
    }
}

/// Reads IOPub until `stop` matches, returning everything read
fn collect_until(
    frontend: &DummyArkFrontend,
    mut stop: impl FnMut(&Message) -> bool,
) -> Vec<Message> {
    let start = Instant::now();
    let mut out = vec![];
    while start.elapsed() < TIMEOUT {
        let Some(msg) = frontend.recv_iopub_with_timeout(Duration::from_millis(100)) else {
            continue;
        };
        let done = stop(&msg);
        out.push(msg);
        if done {
            return out;
        }
    }
    panic!("Timed out; collected: {out:#?}");
}

fn parent_id(msg: &Message) -> String {
    msg.parent_header()
        .map(|header| header.msg_id.clone())
        .unwrap_or_default()
}

/// Suspends the session into `dir` and returns the completion
fn suspend_session(frontend: &DummyArkFrontend, dir: &Path) -> SuspendComplete {
    let (id, reply) = suspend(
        frontend,
        SuspendAction::Start,
        Some(dir),
        Unserializable::Skip,
    );
    assert_eq!(reply.status, Status::Ok);

    let messages = collect_until(frontend, |msg| matches!(msg, Message::SuspendComplete(_)));
    let progress: Vec<_> = messages
        .iter()
        .filter(|msg| matches!(msg, Message::SuspendProgress(_)))
        .collect();
    assert!(!progress.is_empty());
    assert!(progress.iter().all(|msg| parent_id(msg) == id));

    let Some(Message::SuspendComplete(complete)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(parent_id(messages.last().unwrap()), id);
    complete.content.clone()
}

/// Discards IOPub messages left over from control requests and comms
fn drain(frontend: &DummyArkFrontend) {
    while frontend
        .recv_iopub_with_timeout(Duration::from_millis(200))
        .is_some()
    {}
}

/// Clears the global environment after a suspend, as a new process would
/// start
fn reset_session(frontend: &DummyArkFrontend) {
    ark::suspend::testing_unsuspend();
    drain(frontend);
    frontend.execute_request_invisibly("rm(list = ls(all.names = TRUE))");
}

/// Evaluates `code` and returns its printed result. Loads may emit restore
/// messages along the way.
fn eval(frontend: &DummyArkFrontend, code: &str) -> String {
    drain(frontend);
    let messages = frontend.execute_request_collect(code);
    for msg in messages {
        if let Message::ExecuteResult(result) = msg {
            return result.content.data["text/plain"]
                .as_str()
                .unwrap()
                .to_string();
        }
    }
    panic!("No result for `{code}`");
}

#[test]
fn test_suspend_round_trip() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        r#"
make_counter <- function() {
    n <- 0
    list(inc = function() n <<- n + 1, get = function() n)
}
counter <- make_counter()
inc <- counter$inc
x <- 1:10 + 0L
y <- x
df <- data.frame(a = 1:3, b = c("x", "y", "z"))
setClass("SuspendPoint", representation(x = "numeric"))
pt <- new("SuspendPoint", x = 1)
makeActiveBinding("ab", function() 42, globalenv())
con <- file(tempfile(), "w")
dt <- data.table::data.table(a = 1:3)
self_ref <- new.env()
self_ref$me <- self_ref
.hidden <- "h"
set.seed(1)
"#,
    );

    let (_, reply) = suspend(&frontend, SuspendAction::Check, None, Unserializable::Skip);
    assert_eq!(reply.status, Status::Ok);
    assert!(reply.estimate_bytes.unwrap() > 0);
    assert!(reply.object_count.unwrap() > 10);

    let complete = suspend_session(&frontend, &dir);
    assert_eq!(complete.status, SuspendCompleteStatus::Ok);
    assert_eq!(complete.skipped.len(), 1);
    assert_eq!(complete.skipped[0].name, "con");
    assert_eq!(complete.skipped[0].reason, "Connections cannot be saved");
    assert!(complete.bytes > 0);

    for file in [
        "manifest.json",
        "variables.json",
        "envs.rdb",
        "index.rds",
        "state.rds",
    ] {
        assert!(dir.join(file).exists());
    }

    // The kernel refuses execution once suspended
    frontend.send_execute_request("1", ExecuteRequestOptions::default());
    frontend.recv_shell_execute_reply_exception();

    reset_session(&frontend);
    frontend.execute_request_invisibly("set.seed(99)");

    let (prepare_id, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert!(reply.warnings.is_empty());
    let totals = reply.totals.unwrap();
    assert_eq!(totals.total_objects, totals.loaded_objects);

    // Everything is small, so `prepare` loaded it all
    let messages = collect_until(&frontend, |msg| matches!(msg, Message::RestoreComplete(_)));
    let Some(Message::RestoreComplete(complete)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(complete.content.status, RestoreCompleteStatus::Ok);
    assert_eq!(parent_id(messages.last().unwrap()), prepare_id);

    // Closures still share their environment
    assert_eq!(eval(&frontend, "inc(); inc(); counter$get()"), "[1] 2");

    // Aliases are one value
    assert_eq!(
        eval(
            &frontend,
            "data.table::address(x) == data.table::address(y)"
        ),
        "[1] TRUE"
    );
    assert_eq!(
        eval(&frontend, "identical(self_ref$me, self_ref)"),
        "[1] TRUE"
    );
    assert_eq!(eval(&frontend, "df$b[[3]]"), "[1] \"z\"");
    assert_eq!(eval(&frontend, "is(pt, \"SuspendPoint\")"), "[1] TRUE");
    assert_eq!(eval(&frontend, "ab"), "[1] 42");
    assert_eq!(
        eval(&frontend, "bindingIsActive(\"ab\", globalenv())"),
        "[1] TRUE"
    );
    assert_eq!(eval(&frontend, "exists(\"con\")"), "[1] FALSE");
    assert_eq!(eval(&frontend, ".hidden"), "[1] \"h\"");
    assert_eq!(eval(&frontend, "dt[, b := a * 2L]; dt$b"), "[1] 2 4 6");

    // The random number state is the one at suspend
    assert_eq!(
        eval(
            &frontend,
            "set.seed(1); r <- runif(1); identical(r, runif(1))"
        ),
        "[1] FALSE"
    );
}

#[test]
fn test_suspend_unserializable_block() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly("con <- file(tempfile(), \"w\"); ok <- 1");

    let (_, reply) = suspend(&frontend, SuspendAction::Check, None, Unserializable::Block);
    assert_eq!(reply.status, Status::Error);
    assert_eq!(reply.blockers[0].kind, "unserializable");
    assert_eq!(reply.blockers[0].objects, vec![String::from("con")]);
    assert!(reply.estimate_bytes.unwrap() > 0);

    let (_, reply) = suspend(
        &frontend,
        SuspendAction::Start,
        Some(&dir),
        Unserializable::Block,
    );
    assert_eq!(reply.status, Status::Ok);
    let messages = collect_until(&frontend, |msg| matches!(msg, Message::SuspendComplete(_)));
    let Some(Message::SuspendComplete(complete)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(complete.content.status, SuspendCompleteStatus::Error);
    assert_eq!(complete.content.blockers[0].objects, vec![String::from(
        "con"
    )]);

    // Nothing is left behind and the session carries on
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    frontend.execute_request("ok + 1", |result| assert_eq!(result, "[1] 2"));
}

/// Objects that can't be saved for what they contain get past the check, and
/// block the save with the reason
#[test]
fn test_suspend_unserializable_block_nested() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend
        .execute_request_invisibly("a <- list(stats:::C_rnorm$address); b <- list(a, 1); ok <- 1");

    let (_, reply) = suspend(&frontend, SuspendAction::Check, None, Unserializable::Block);
    assert_eq!(reply.status, Status::Ok);

    suspend(
        &frontend,
        SuspendAction::Start,
        Some(&dir),
        Unserializable::Block,
    );
    let messages = collect_until(&frontend, |msg| matches!(msg, Message::SuspendComplete(_)));
    let Some(Message::SuspendComplete(complete)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(complete.content.blockers, vec![SuspendBlocker {
        kind: String::from("unserializable"),
        message: String::from("Contains an external pointer, which cannot be saved"),
        objects: vec![String::from("a"), String::from("b")],
    }]);
    frontend.execute_request("ok + 1", |result| assert_eq!(result, "[1] 2"));
}

/// Data frames read by readr are saved without the pointer to their parsing
/// problems, wherever they are
#[test]
fn test_suspend_readr_problems() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        r#"
df <- structure(data.frame(a = 1:3), spec = "s", problems = stats:::C_rnorm$address)
nested <- list(list(df))
f <- local({ inner <- df; function() inner })
"#,
    );
    let complete = suspend_session(&frontend, &dir);
    assert_eq!(complete.status, SuspendCompleteStatus::Ok);
    assert!(complete.skipped.is_empty());

    // The live object keeps its pointer
    ark::suspend::testing_unsuspend();
    assert_eq!(
        eval(&frontend, "typeof(attr(df, 'problems'))"),
        "[1] \"externalptr\""
    );

    reset_session(&frontend);
    restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    collect_until(&frontend, |msg| matches!(msg, Message::RestoreComplete(_)));
    assert_eq!(
        eval(
            &frontend,
            "want <- structure(data.frame(a = 1:3), spec = 's'); \
             c(identical(df, want), identical(nested, list(list(want))), identical(f(), want))"
        ),
        "[1] TRUE TRUE TRUE"
    );
}

/// A value that is an error is not a failure to read it
#[test]
fn test_suspend_error_values() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        r#"
err <- tryCatch(stop("x"), error = identity)
delayedAssign("bad", stop("unreadable"))
"#,
    );

    let complete = suspend_session(&frontend, &dir);
    assert_eq!(complete.skipped.len(), 1);
    assert_eq!(complete.skipped[0].name, "bad");

    reset_session(&frontend);
    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(eval(&frontend, "conditionMessage(err)"), "[1] \"x\"");
}

/// Pointers that packages create again, or don't need, don't exclude the
/// objects that hold them. The same pointers elsewhere do.
#[test]
fn test_suspend_harmless_pointers() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        r#"
ptr <- stats:::C_rnorm$address
map <- fastmap::fastmap()
map$set("k", 2)
graph <- list(list2env(list(igraph = ptr, myid = "id")))
not_graph <- list(list2env(list(igraph = stats:::C_runif$address)))
response <- structure(
    list(content = "ok", handle = structure(ptr, class = "curl_handle")),
    class = "response"
)
handle <- list(handle = structure(ptr, class = "curl_handle"))
with_connection <- function(close) {
    con <- file(tempfile(), "w")
    if (close) close(con)
    function() "ok"
}
closed <- with_connection(TRUE)
open <- with_connection(FALSE)
closed_con <- textConnection("a")
close(closed_con)
"#,
    );

    let complete = suspend_session(&frontend, &dir);
    let mut skipped: Vec<_> = complete.skipped.iter().map(|skip| &skip.name).collect();
    skipped.sort();
    assert_eq!(skipped, vec![
        "closed_con",
        "handle",
        "not_graph",
        "open",
        "ptr"
    ]);

    reset_session(&frontend);
    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(eval(&frontend, "map$get(\"k\")"), "[1] 2");
    assert_eq!(eval(&frontend, "graph[[1]]$myid"), "[1] \"id\"");
    assert_eq!(eval(&frontend, "response$content"), "[1] \"ok\"");
    assert_eq!(eval(&frontend, "closed()"), "[1] \"ok\"");
}

/// Environments that only skipped objects reach are not written. Those a
/// saved object reaches too are, also when that shows only later.
#[test]
fn test_suspend_skipped_envs() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        r#"
env <- function(...) list2env(list(...))
shared <- env(inner = env(value = "shared"))
bad <- env(ptr = stats:::C_rnorm$address, big = env(x = rnorm(1e6)), shared = shared)
good <- env(a = env(b = env(shared = shared)))
rm(shared)
"#,
    );

    let complete = suspend_session(&frontend, &dir);
    assert_eq!(complete.skipped.len(), 1);
    assert_eq!(complete.skipped[0].name, "bad");
    let bytes = std::fs::metadata(dir.join("envs.rdb")).unwrap().len();
    assert!(bytes < 1_000_000);

    reset_session(&frontend);
    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(
        eval(&frontend, "good$a$b$shared$inner$value"),
        "[1] \"shared\""
    );
}

/// S4 methods for generics of other packages dispatch after a restore
#[test]
fn test_restore_s4_methods() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        r#"
setClass("SuspendNum", contains = "numeric")
setMethod("+", signature("SuspendNum", "SuspendNum"), function(e1, e2) "plus")
setMethod("summary", "SuspendNum", function(object, ...) "summary")
num <- new("SuspendNum", 1)
"#,
    );

    let complete = suspend_session(&frontend, &dir);
    assert!(complete.skipped.is_empty());

    // Take the methods out of the tables of their generics, as in a new
    // process
    ark::suspend::testing_unsuspend();
    drain(&frontend);
    frontend.execute_request_invisibly("methods::cacheMetaData(globalenv(), FALSE)");
    assert_eq!(eval(&frontend, "is.character(num + num)"), "[1] FALSE");
    reset_session(&frontend);

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert!(reply.warnings.is_empty());
    assert_eq!(eval(&frontend, "num + num"), "[1] \"plus\"");
    assert_eq!(eval(&frontend, "summary(num)"), "[1] \"summary\"");
}

#[test]
fn test_suspend_cancel() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly("x <- runif(10)");

    // A start accepted while R is busy waits for the prompt, and a cancel
    // abandons it
    frontend.send_execute_request("Sys.sleep(1)", ExecuteRequestOptions::default());
    frontend.recv_iopub_busy();
    frontend.recv_iopub_execute_input();

    let (id, reply) = suspend(
        &frontend,
        SuspendAction::Start,
        Some(&dir),
        Unserializable::Skip,
    );
    assert_eq!(reply.status, Status::Ok);
    let (_, reply) = suspend(&frontend, SuspendAction::Cancel, None, Unserializable::Skip);
    assert_eq!(reply.status, Status::Ok);

    let messages = collect_until(&frontend, |msg| matches!(msg, Message::SuspendComplete(_)));
    let Some(Message::SuspendComplete(complete)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(complete.content.status, SuspendCompleteStatus::Cancelled);
    assert_eq!(parent_id(messages.last().unwrap()), id);
    assert!(!messages
        .iter()
        .any(|msg| matches!(msg, Message::SuspendProgress(_))));

    frontend.recv_iopub_idle();
    frontend.recv_shell_execute_reply();
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

    // A later suspend still works
    let complete = suspend_session(&frontend, &dir);
    assert_eq!(complete.status, SuspendCompleteStatus::Ok);
}

/// A variables comm opened by hand, read alongside restore messages
struct Pane {
    comm_id: String,
}

impl Pane {
    fn open(frontend: &DummyArkFrontend) -> Self {
        let comm_id = uuid::Uuid::new_v4().to_string();
        frontend.send_shell(CommOpen {
            comm_id: comm_id.clone(),
            target_name: String::from("positron.variables"),
            data: serde_json::json!({}),
        });
        Self { comm_id }
    }

    fn event(&self, msg: &Message) -> Option<VariablesFrontendEvent> {
        let Message::CommMsg(msg) = msg else {
            return None;
        };
        if msg.content.comm_id != self.comm_id {
            return None;
        }
        serde_json::from_value(msg.content.data.clone()).ok()
    }

    fn assigned(&self, messages: &[Message], name: &str) -> Option<Variable> {
        messages
            .iter()
            .rev()
            .find_map(|msg| self.assigned_in(msg, name))
    }

    fn assigned_in(&self, msg: &Message, name: &str) -> Option<Variable> {
        let variables = match self.event(msg)? {
            VariablesFrontendEvent::Update(params) => params.assigned,
            VariablesFrontendEvent::Refresh(params) => params.variables,
        };
        variables.into_iter().find(|var| var.display_name == name)
    }

    fn rpc(&self, frontend: &DummyArkFrontend, method: &str, params: Value) -> Value {
        self.rpc_collect(frontend, method, params).0
    }

    /// Also returns the messages that came before the reply
    fn rpc_collect(
        &self,
        frontend: &DummyArkFrontend,
        method: &str,
        params: Value,
    ) -> (Value, Vec<Message>) {
        // Methods without parameters take none, not `null`
        let mut data = serde_json::json!({ "jsonrpc": "2.0", "id": "1", "method": method });
        if !params.is_null() {
            data["params"] = params;
        }
        frontend.send_shell(CommWireMsg {
            comm_id: self.comm_id.clone(),
            data,
        });
        let comm_id = self.comm_id.clone();
        let messages = collect_until(frontend, |msg| match msg {
            Message::CommMsg(msg) => {
                msg.content.comm_id == comm_id && msg.content.data.get("result").is_some()
            },
            _ => false,
        });
        let Some(Message::CommMsg(msg)) = messages.last() else {
            unreachable!()
        };
        let result = msg.content.data["result"].clone();
        (result, messages)
    }
}

fn restore_states(messages: &[Message]) -> Vec<(String, RestoreObjectState)> {
    messages
        .iter()
        .filter_map(|msg| match msg {
            Message::RestoreProgress(msg) => Some((msg.content.name.clone(), msg.content.state)),
            _ => None,
        })
        .collect()
}

#[test]
fn test_restore_pending() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    // Above the eager budget, so they stay pending
    frontend.execute_request_invisibly(
        r#"
options(ark.suspend.compress = TRUE)
big <- data.frame(a = runif(1e6), b = runif(1e6), c = runif(1e6))
big2 <- big
vec <- runif(3e6)
bad <- runif(3e6)
small <- 1
nrow_big <- local({
    d <- big
    function() nrow(d)
})
"#,
    );
    let complete = suspend_session(&frontend, &dir);
    assert_eq!(complete.status, SuspendCompleteStatus::Ok);
    reset_session(&frontend);

    // Corrupt one object
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let bad_key = manifest["objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|object| object["names"][0] == "bad")
        .unwrap()["key"]
        .as_str()
        .unwrap()
        .to_string();
    let bad_path = dir.join("objects").join(format!("{bad_key}.rds"));
    let bad_file = std::fs::read(&bad_path).unwrap();
    std::fs::write(&bad_path, &bad_file[..1000]).unwrap();

    let pane = Pane::open(&frontend);
    collect_until(&frontend, |msg| pane.event(msg).is_some());

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    let totals = reply.totals.unwrap();
    assert_eq!(totals.total_objects, 5);
    assert_eq!(totals.loaded_objects, 2);

    // The pane shows pending objects as they were
    let messages = collect_until(&frontend, |msg| pane.assigned_in(msg, "big").is_some());
    let big = pane.assigned(&messages, "big").unwrap();
    assert_eq!(big.display_type, "data.frame [1000000, 3]");
    assert_eq!(big.load_state, Some(VariableLoadState::Pending));

    // Expanding one level does not load it
    let children = pane.rpc(&frontend, "inspect", serde_json::json!({ "path": ["big"] }));
    assert_eq!(children["children"].as_array().unwrap().len(), 3);

    // Reassigning a pending name discards it
    drain(&frontend);
    let messages = frontend.execute_request_collect("vec <- 1");
    assert_eq!(restore_states(&messages), vec![(
        String::from("vec"),
        RestoreObjectState::Discarded
    )]);

    // Background loading loads the rest; one fails
    let (_, reply) = restore(&frontend, RestoreAction::Load, None, None);
    assert_eq!(reply.status, Status::Ok);
    let messages = collect_until(&frontend, |msg| matches!(msg, Message::RestoreComplete(_)));
    let states = restore_states(&messages);
    assert!(states.contains(&(String::from("big"), RestoreObjectState::Loaded)));
    assert!(states.contains(&(String::from("bad"), RestoreObjectState::Failed)));
    let Some(Message::RestoreComplete(complete)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(complete.content.status, RestoreCompleteStatus::Partial);
    assert_eq!(complete.content.failed[0].name, "bad");

    // Aliases load as one value
    assert_eq!(
        eval(
            &frontend,
            "data.table::address(big) == data.table::address(big2)"
        ),
        "[1] TRUE"
    );

    // A large value captured by a closure is the global object
    assert_eq!(eval(&frontend, "nrow_big()"), "[1] 1000000");
    assert_eq!(
        eval(
            &frontend,
            "data.table::address(environment(nrow_big)$d) == data.table::address(big)"
        ),
        "[1] TRUE"
    );

    // A failed object raises an error that says why
    drain(&frontend);
    frontend.execute_request_error("bad", |message| {
        assert!(message.contains("Can't restore `bad`"));
    });

    // Retrying after repair works
    std::fs::write(&bad_path, &bad_file).unwrap();
    let (_, reply) = restore(&frontend, RestoreAction::Load, None, Some(vec!["bad"]));
    assert_eq!(reply.status, Status::Ok);
    let messages = collect_until(
        &frontend,
        |msg| matches!(msg, Message::RestoreProgress(progress) if progress.content.state == RestoreObjectState::Loaded),
    );
    assert!(restore_states(&messages).contains(&(String::from("bad"), RestoreObjectState::Loaded)));
    assert_eq!(eval(&frontend, "length(bad)"), "[1] 3000000");
}

#[test]
fn test_restore_interrupt() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    // About 20 MB each in memory, which keeps them out of the eager budget,
    // and 5 MB on disk. Each load takes tens of milliseconds.
    frontend.execute_request_invisibly(
        "for (i in 1:20) assign(paste0(\"x\", i), paste0(\"s\", i * 1e6 + 1:3e5))",
    );
    suspend_session(&frontend, &dir);
    reset_session(&frontend);

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    let (_, reply) = restore(&frontend, RestoreAction::Load, None, None);
    assert_eq!(reply.status, Status::Ok);

    // Wait for the loader to start, then interrupt it
    collect_until(&frontend, |msg| matches!(msg, Message::RestoreProgress(_)));
    frontend.send_control(amalthea::wire::interrupt_request::InterruptRequest {});
    frontend.recv_control_interrupt_reply();

    // Loading pauses with objects still pending
    let start = Instant::now();
    let mut pending = u64::MAX;
    while start.elapsed() < Duration::from_secs(2) {
        let Some(msg) = frontend.recv_iopub_with_timeout(Duration::from_millis(100)) else {
            continue;
        };
        assert!(!matches!(msg, Message::RestoreComplete(_)));
        if let Message::RestoreProgress(progress) = msg {
            pending = progress.content.pending_objects;
        }
    }
    assert!(pending > 0);

    // Pending objects still load on use, and loading resumes on request
    assert_eq!(eval(&frontend, "length(x20)"), "[1] 300000");
    let (_, reply) = restore(&frontend, RestoreAction::Load, None, None);
    assert_eq!(reply.status, Status::Ok);
    let messages = collect_until(&frontend, |msg| matches!(msg, Message::RestoreComplete(_)));
    let Some(Message::RestoreComplete(complete)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(complete.content.status, RestoreCompleteStatus::Ok);
}

/// Variables requests are answered between two background loads, with the
/// objects still pending
/// Interrupts the load of a pending object, started by the background loader
/// or by user code. The object is pending again, in the variables pane too,
/// and loads without warnings on use.
fn interrupt_load(on_demand: bool) {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    // About 200 MB in memory, so loading takes a while
    frontend.execute_request_invisibly("big <- paste0(\"s\", 1e6 + 1:3e6)");
    suspend_session(&frontend, &dir);
    reset_session(&frontend);

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    let pane = Pane::open(&frontend);
    collect_until(&frontend, |msg| pane.event(msg).is_some());

    if on_demand {
        frontend.send_execute_request("invisible(big)", ExecuteRequestOptions::default());
    } else {
        let (_, reply) = restore(&frontend, RestoreAction::Load, None, None);
        assert_eq!(reply.status, Status::Ok);
    }
    let mut messages = collect_until(
        &frontend,
        |msg| matches!(msg, Message::RestoreProgress(progress) if progress.content.state == RestoreObjectState::Loading),
    );
    frontend.send_control(amalthea::wire::interrupt_request::InterruptRequest {});
    frontend.recv_control_interrupt_reply();
    if on_demand {
        messages.extend(collect_until(&frontend, |msg| {
            matches!(msg, Message::Status(status) if status.content.execution_state == ExecutionState::Idle)
        }));
        frontend.recv_shell();
    }

    let is_pending = |msg: &Message| {
        pane.assigned_in(msg, "big")
            .is_some_and(|var| var.load_state == Some(VariableLoadState::Pending))
    };
    if !messages.iter().any(is_pending) {
        messages.extend(collect_until(&frontend, is_pending));
    }
    assert_eq!(restore_states(&messages), vec![(
        String::from("big"),
        RestoreObjectState::Loading
    )]);
    assert_eq!(eval(&frontend, "length(big)"), "[1] 3000000");
}

#[test]
fn test_restore_interrupt_background_load() {
    interrupt_load(false);
}

#[test]
fn test_restore_interrupt_on_demand_load() {
    interrupt_load(true);
}

#[test]
fn test_restore_list_during_load() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    // About 20 MB each in memory, which keeps them out of the eager budget,
    // and 5 MB on disk. Each load takes tens of milliseconds.
    frontend.execute_request_invisibly(
        "for (i in 1:20) assign(paste0(\"x\", i), paste0(\"s\", i * 1e6 + 1:3e5))",
    );
    suspend_session(&frontend, &dir);
    reset_session(&frontend);

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    let (_, reply) = restore(&frontend, RestoreAction::Load, None, None);
    assert_eq!(reply.status, Status::Ok);
    collect_until(&frontend, |msg| matches!(msg, Message::RestoreProgress(_)));

    let is_complete = |msg: &Message| matches!(msg, Message::RestoreComplete(_));
    let pending = |variables: &Value| {
        variables
            .as_array()
            .unwrap()
            .iter()
            .filter(|var| var["load_state"] == "pending")
            .count()
    };

    // The pane opens and lists between loads, not after all of them
    let pane = Pane::open(&frontend);
    let mut messages = collect_until(&frontend, |msg| pane.event(msg).is_some());
    let (result, list_messages) = pane.rpc_collect(&frontend, "list", Value::Null);
    assert!(pending(&result["variables"]) >= 10);

    // Each background load that starts after the pane is ready shows as
    // loading in the pane before it is loaded
    messages.extend(list_messages);
    messages.extend(collect_until(&frontend, is_complete));
    let mut ready = false;
    let mut started = vec![];
    let mut shown = vec![];
    let mut checked = 0;
    let mut last_loaded = None;
    for msg in messages.iter() {
        if let Some(event) = pane.event(msg) {
            ready = true;
            if let VariablesFrontendEvent::Update(params) = event {
                shown.extend(
                    params
                        .assigned
                        .into_iter()
                        .filter(|var| var.load_state == Some(VariableLoadState::Loading))
                        .map(|var| var.display_name),
                );
            }
        }
        let Message::RestoreProgress(progress) = msg else {
            continue;
        };
        let name = &progress.content.name;
        if progress.content.state == RestoreObjectState::Loaded {
            last_loaded = Some(name.clone());
        }
        match progress.content.state {
            RestoreObjectState::Loading if ready => started.push(name.clone()),
            RestoreObjectState::Loaded if started.contains(name) => {
                assert!(shown.contains(name));
                checked += 1;
            },
            _ => {},
        }
    }
    assert!(checked >= 10);

    // The pane's update for the last load can come after `restore_complete`
    let last_loaded = last_loaded.unwrap();
    let is_shown_loaded = |var: Option<Variable>| var.is_some_and(|var| var.load_state.is_none());
    if !is_shown_loaded(pane.assigned(&messages, &last_loaded)) {
        collect_until(&frontend, |msg| {
            is_shown_loaded(pane.assigned_in(msg, &last_loaded))
        });
    }
    drain(&frontend);
}

#[test]
fn test_suspend_while_restoring() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();
    let dir2 = tempdir();

    frontend.execute_request_invisibly("big <- runif(4e6); big2 <- big; small <- 1");
    suspend_session(&frontend, &dir);
    reset_session(&frontend);

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(reply.totals.unwrap().loaded_objects, 1);

    // `big` is still pending. The new directory must not depend on the old.
    let complete = suspend_session(&frontend, &dir2);
    assert_eq!(complete.status, SuspendCompleteStatus::Ok);
    assert_eq!(complete.object_count, 2);
    std::fs::remove_dir_all(&dir).unwrap();

    reset_session(&frontend);
    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir2), None);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(eval(&frontend, "length(big)"), "[1] 4000000");
    assert_eq!(
        eval(
            &frontend,
            "data.table::address(big) == data.table::address(big2)"
        ),
        "[1] TRUE"
    );
}

#[test]
fn test_suspend_carries_failed() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();
    let dir2 = tempdir();

    // `bad` keeps its data in a captured environment, in `envs.rdb`
    frontend.execute_request_invisibly(
        "bad <- local({ e <- runif(1e6); function() length(e) }); bad2 <- bad; ok <- 1",
    );
    suspend_session(&frontend, &dir);
    reset_session(&frontend);

    let bad_path = object_path(&dir, "bad");
    let bad_file = std::fs::read(&bad_path).unwrap();
    std::fs::write(&bad_path, &bad_file[..bad_file.len() / 2]).unwrap();

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    let messages = collect_until(&frontend, |msg| matches!(msg, Message::RestoreComplete(_)));
    let Some(Message::RestoreComplete(complete)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(complete.content.status, RestoreCompleteStatus::Partial);

    // The failed object is carried over, not skipped, and the new directory
    // doesn't need the old one
    let complete = suspend_session(&frontend, &dir2);
    assert_eq!(complete.status, SuspendCompleteStatus::Ok);
    assert!(complete.skipped.is_empty());
    assert_eq!(complete.object_count, 2);
    std::fs::remove_dir_all(&dir).unwrap();
    reset_session(&frontend);

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir2), None);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(reply.totals.unwrap().total_objects, 2);
    let messages = collect_until(&frontend, |msg| matches!(msg, Message::RestoreComplete(_)));
    let Some(Message::RestoreComplete(complete)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(complete.content.status, RestoreCompleteStatus::Partial);
    assert_eq!(complete.content.failed[0].name, "bad");
    assert!(complete.content.failed[0]
        .error
        .contains("Can't restore `bad`"));
    assert_eq!(eval(&frontend, "ok"), "[1] 1");

    // Still retryable after repair
    std::fs::write(object_path(&dir2, "bad"), &bad_file).unwrap();
    let (_, reply) = restore(&frontend, RestoreAction::Load, None, Some(vec!["bad"]));
    assert_eq!(reply.status, Status::Ok);
    collect_until(
        &frontend,
        |msg| matches!(msg, Message::RestoreProgress(progress) if progress.content.state == RestoreObjectState::Loaded),
    );
    assert_eq!(eval(&frontend, "bad2()"), "[1] 1000000");
}

/// Restores `bad1`, `bad2`, `bad3` and `ok` with the first three corrupted,
/// up to the `partial` completion. Returns the `prepare` id and `bad2`'s good
/// file.
fn restore_failed(frontend: &DummyArkFrontend, dir: &Path) -> (String, Vec<u8>) {
    frontend.execute_request_invisibly(
        "bad1 <- runif(10); bad2 <- runif(20); bad3 <- runif(30); ok <- 1",
    );
    suspend_session(frontend, dir);
    reset_session(frontend);

    let mut bad2_file = vec![];
    for name in ["bad1", "bad2", "bad3"] {
        let path = object_path(dir, name);
        let file = std::fs::read(&path).unwrap();
        std::fs::write(&path, &file[..file.len() / 2]).unwrap();
        if name == "bad2" {
            bad2_file = file;
        }
    }

    let (prepare_id, reply) = restore(frontend, RestoreAction::Prepare, Some(dir), None);
    assert_eq!(reply.status, Status::Ok);
    let messages = collect_until(frontend, |msg| matches!(msg, Message::RestoreComplete(_)));
    let Some(Message::RestoreComplete(complete)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(complete.content.status, RestoreCompleteStatus::Partial);
    assert_eq!(complete.content.failed.len(), 3);
    (prepare_id, bad2_file)
}

/// A `partial` restore ends with a second `restore_complete{ok}` once each
/// failed object is discarded, replaced by user code or loaded by a retry
#[test]
fn test_restore_partial_ends() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();
    let (prepare_id, bad2_file) = restore_failed(&frontend, &dir);

    let (_, reply) = restore(&frontend, RestoreAction::Discard, None, Some(vec!["bad1"]));
    assert_eq!(reply.status, Status::Ok);
    let messages = collect_until(
        &frontend,
        |msg| matches!(msg, Message::RestoreProgress(progress) if progress.content.state == RestoreObjectState::Discarded),
    );
    assert_eq!(restore_states(&messages), vec![(
        String::from("bad1"),
        RestoreObjectState::Discarded
    )]);
    assert_eq!(eval(&frontend, "exists(\"bad1\")"), "[1] FALSE");

    let messages = frontend.execute_request_collect("bad3 <- 3");
    assert_eq!(restore_states(&messages), vec![(
        String::from("bad3"),
        RestoreObjectState::Discarded
    )]);
    assert!(!messages
        .iter()
        .any(|msg| matches!(msg, Message::RestoreComplete(_))));

    std::fs::write(object_path(&dir, "bad2"), &bad2_file).unwrap();
    let (_, reply) = restore(&frontend, RestoreAction::Load, None, Some(vec!["bad2"]));
    assert_eq!(reply.status, Status::Ok);
    let messages = collect_until(&frontend, |msg| matches!(msg, Message::RestoreComplete(_)));
    assert!(restore_states(&messages).contains(&(String::from("bad2"), RestoreObjectState::Loaded)));
    let complete = messages.last().unwrap();
    assert_eq!(parent_id(complete), prepare_id);
    let Message::RestoreComplete(complete) = complete else {
        unreachable!()
    };
    assert_eq!(complete.content.status, RestoreCompleteStatus::Ok);
    assert!(complete.content.failed.is_empty());
    assert_eq!(eval(&frontend, "length(bad2)"), "[1] 20");
}

/// `discard` without names drops every failed object, which leaves the
/// variables pane, and ends the restore
#[test]
fn test_restore_discard_failed() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();
    let (prepare_id, _) = restore_failed(&frontend, &dir);

    let pane = Pane::open(&frontend);
    collect_until(&frontend, |msg| pane.event(msg).is_some());

    let (_, reply) = restore(&frontend, RestoreAction::Discard, None, None);
    assert_eq!(reply.status, Status::Ok);
    let messages = collect_until(&frontend, |msg| matches!(msg, Message::RestoreComplete(_)));
    let mut states = restore_states(&messages);
    states.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(states, vec![
        (String::from("bad1"), RestoreObjectState::Discarded),
        (String::from("bad2"), RestoreObjectState::Discarded),
        (String::from("bad3"), RestoreObjectState::Discarded),
    ]);
    let complete = messages.last().unwrap();
    assert_eq!(parent_id(complete), prepare_id);
    let Message::RestoreComplete(complete) = complete else {
        unreachable!()
    };
    assert_eq!(complete.content.status, RestoreCompleteStatus::Ok);

    let result = pane.rpc(&frontend, "list", Value::Null);
    let names: Vec<&str> = result["variables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|var| var["display_name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["ok"]);
    drain(&frontend);
}

#[test]
fn test_restore_attached_env() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        r#"
attach(list(a = 1), name = "d1")
attach(list(b = 2), name = "d2")
f <- function() a
environment(f) <- as.environment("d1")
g <- function() b
"#,
    );
    suspend_session(&frontend, &dir);

    // Attached again with their contents, in the same order
    reset_session(&frontend);
    frontend.execute_request_invisibly("detach(\"d1\"); detach(\"d2\")");
    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert!(reply.warnings.is_empty());
    assert_eq!(eval(&frontend, "c(f(), g())"), "[1] 1 2");
    assert_eq!(
        eval(&frontend, "match(c(\"d2\", \"d1\"), search()) == 2:3"),
        "[1] TRUE TRUE"
    );
    assert_eq!(
        eval(
            &frontend,
            "identical(environment(f), as.environment(\"d1\"))"
        ),
        "[1] TRUE"
    );

    // An environment that can't be filled is not attached, and what needs it
    // fails
    reset_session(&frontend);
    frontend.execute_request_invisibly("detach(\"d1\"); detach(\"d2\")");
    let index = dir.join("index.rds").to_string_lossy().replace('\\', "/");
    frontend.execute_request_invisibly(&format!(
        "local({{ index <- readRDS('{index}'); index$env_index[[index$attached$d1]] <- c(0, 10); saveRDS(index, '{index}') }})"
    ));
    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(reply.warnings.len(), 1);
    assert!(reply.warnings[0].starts_with("Can't restore attached `d1`: "));
    let messages = collect_until(&frontend, |msg| matches!(msg, Message::RestoreComplete(_)));
    let Some(Message::RestoreComplete(complete)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(complete.content.status, RestoreCompleteStatus::Partial);
    assert_eq!(complete.content.failed[0].name, "f");
    assert_eq!(
        complete.content.failed[0].error,
        "Can't restore `f`: It needs `d1` on the search path, which is not attached."
    );
    drain(&frontend);
}

/// Large global objects inside lists of other global objects stay shared
#[test]
fn test_restore_shared_in_lists() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        r#"
big <- data.frame(a = runif(1e6), b = runif(1e6))
p <- list(data = big, mapping = "a")
nested <- list(x = list(y = big))
"#,
    );
    suspend_session(&frontend, &dir);
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let p = manifest["objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|object| object["names"][0] == "p")
        .unwrap();
    assert!(p["bytes"].as_u64().unwrap() < 1000);
    reset_session(&frontend);

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(eval(&frontend, "nrow(p$data)"), "[1] 1000000");
    assert_eq!(
        eval(
            &frontend,
            "addr <- data.table::address; c(addr(p$data), addr(nested$x$y)) == addr(big)"
        ),
        "[1] TRUE TRUE"
    );
    assert_eq!(
        eval(
            &frontend,
            "length(ls(.ps.internal(suspend_env)$restore$memo))"
        ),
        "[1] 0"
    );
}

/// The memo of an object loaded through an environment is released once
/// every reference is forced
#[test]
fn test_restore_memo_released() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        "big <- runif(3e6); f <- local({ d <- big; function() length(d) })",
    );
    suspend_session(&frontend, &dir);
    reset_session(&frontend);

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(eval(&frontend, "f()"), "[1] 3000000");
    assert_eq!(
        eval(
            &frontend,
            "length(ls(.ps.internal(suspend_env)$restore$memo))"
        ),
        "[1] 0"
    );
    assert_eq!(
        eval(
            &frontend,
            "data.table::address(environment(f)$d) == data.table::address(big)"
        ),
        "[1] TRUE"
    );
}

/// A second suspend saves the environment references of the first restore
/// with the keys of the second
#[test]
fn test_suspend_after_restore_aliases() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();
    let dir2 = tempdir();

    frontend.execute_request_invisibly(
        "big <- runif(3e6); f <- local({ d <- big; function() length(d) })",
    );
    suspend_session(&frontend, &dir);
    reset_session(&frontend);

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);

    // Sorts first, so the keys of `big` and `f` change
    drain(&frontend);
    frontend.execute_request_invisibly("a <- 1:10");
    suspend_session(&frontend, &dir2);
    reset_session(&frontend);

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir2), None);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(eval(&frontend, "f()"), "[1] 3000000");
    assert_eq!(
        eval(
            &frontend,
            "data.table::address(environment(f)$d) == data.table::address(big)"
        ),
        "[1] TRUE"
    );
}

/// Unforced promises in saved environments stay unforced
#[test]
fn test_suspend_keeps_promises() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        "g <- (function(x) function() x)(stop(\"boom\")); h <- (function(x) { x; function() x })(2)",
    );
    let complete = suspend_session(&frontend, &dir);
    assert_eq!(complete.status, SuspendCompleteStatus::Ok);
    assert_eq!(complete.object_count, 2);
    reset_session(&frontend);

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(
        eval(&frontend, "tryCatch(g(), error = conditionMessage)"),
        "[1] \"boom\""
    );
    assert_eq!(eval(&frontend, "h()"), "[1] 2");
}

/// Arguments that were not supplied stay missing in saved environments
#[test]
fn test_suspend_missing_args() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        "f <- (function(x, ...) environment())(); g <- (function(x, ...) environment())(, 1, 2)",
    );
    let complete = suspend_session(&frontend, &dir);
    assert_eq!(complete.error, None);
    assert_eq!(complete.status, SuspendCompleteStatus::Ok);
    assert_eq!(complete.object_count, 2);
    reset_session(&frontend);

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(
        eval(&frontend, "evalq(c(missing(x), ...length()), f)"),
        "[1] 1 0"
    );
    assert_eq!(
        eval(&frontend, "evalq(c(missing(x), ...length()), g)"),
        "[1] 1 2"
    );
}

/// An object that refers to an object that could not be written is skipped
/// too
#[test]
fn test_suspend_refers_to_failed() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly("big <- runif(1e6); lst <- list(big); ok <- 1");

    // Writing `big` fails: its file exists
    std::fs::create_dir(dir.join("objects")).unwrap();
    std::fs::write(dir.join("objects").join("o1.rds"), b"").unwrap();

    let complete = suspend_session(&frontend, &dir);
    assert_eq!(complete.status, SuspendCompleteStatus::Ok);
    assert_eq!(complete.object_count, 1);
    let skipped: Vec<(&str, &str)> = complete
        .skipped
        .iter()
        .map(|skip| (skip.name.as_str(), skip.reason.as_str()))
        .collect();
    assert_eq!(
        skipped[1],
        ("lst", "Refers to an object that could not be saved")
    );
    assert_eq!(skipped[0].0, "big");
    drain(&frontend);
}

/// Only the objects and attached environments that reach an environment that
/// could not be written are skipped
#[test]
fn test_suspend_failed_env() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        r#"
f <- local({ bad <- 1; function() bad })
lst <- list(f)
g <- local({ y <- 1; function() y })
x <- 42
attach(list(h = f), name = "d1")
attach(list(b = 2), name = "d2")
"#,
    );

    // Writing an environment that contains `bad` fails
    let eval_in_ns = |code: &str| {
        let code = String::from(code);
        r_task(move || {
            harp::parse_eval0(&code, ARK_ENVS.positron_ns).unwrap();
        })
    };
    eval_in_ns(
        r#"local({
    ns <- environment(suspend_env_contents)
    original <- suspend_env_contents
    unlockBinding("suspend_env_contents", ns)
    ns$suspend_env_contents <- function(st, env) {
        if (exists("bad", envir = env, inherits = FALSE)) stop("oh no")
        original(st, env)
    }
})"#,
    );
    let complete = suspend_session(&frontend, &dir);
    eval_in_ns(
        r#"local({
    ns <- environment(suspend_save_begin)
    ns$suspend_env_contents <- environment(suspend_env_contents)$original
    lockBinding("suspend_env_contents", ns)
})"#,
    );

    assert_eq!(complete.error, None);
    let skipped: Vec<(&str, &str)> = complete
        .skipped
        .iter()
        .map(|skip| (skip.name.as_str(), skip.reason.as_str()))
        .collect();
    let reason = "Refers to an object that could not be saved";
    assert_eq!(skipped, vec![
        ("f", reason),
        ("lst", reason),
        ("d1", reason)
    ]);

    reset_session(&frontend);
    frontend.execute_request_invisibly("detach(\"d1\"); detach(\"d2\")");
    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert!(reply.warnings.is_empty());
    assert_eq!(eval(&frontend, "c(x, g(), b)"), "[1] 42  1  2");
    assert_eq!(
        eval(&frontend, "c(exists(\"f\"), \"d1\" %in% search())"),
        "[1] FALSE FALSE"
    );
    frontend.execute_request_invisibly("detach(\"d2\")");
}

/// References from skipped objects don't keep an object for environments
#[test]
fn test_suspend_skipped_refs() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend
        .execute_request_invisibly("big <- runif(1e6); a <- list(big, file(tempfile(), \"w\"))");
    let complete = suspend_session(&frontend, &dir);
    assert_eq!(complete.skipped.len(), 1);
    assert_eq!(complete.skipped[0].name, "a");

    let manifest: Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let objects = manifest["objects"].as_array().unwrap();
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0]["names"][0], "big");
    assert_eq!(objects[0]["env_refs"], 0);
    drain(&frontend);
}

/// Removing failed objects from the variables pane discards them
#[test]
fn test_restore_pane_removes_failed() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();
    let (prepare_id, _) = restore_failed(&frontend, &dir);

    let pane = Pane::open(&frontend);
    collect_until(&frontend, |msg| pane.event(msg).is_some());

    let (_, messages) = pane.rpc_collect(&frontend, "delete", json!({ "names": ["bad1"] }));
    assert_eq!(restore_states(&messages), vec![(
        String::from("bad1"),
        RestoreObjectState::Discarded
    )]);

    let (_, messages) = pane.rpc_collect(
        &frontend,
        "clear",
        json!({ "include_hidden_objects": false }),
    );
    let complete = messages
        .iter()
        .find(|msg| matches!(msg, Message::RestoreComplete(_)))
        .unwrap();
    assert_eq!(parent_id(complete), prepare_id);
    let Message::RestoreComplete(complete) = complete else {
        unreachable!()
    };
    assert_eq!(complete.content.status, RestoreCompleteStatus::Ok);
    drain(&frontend);
}

#[test]
fn test_restore_prepare_error() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly("x <- 1");
    suspend_session(&frontend, &dir);
    reset_session(&frontend);
    std::fs::write(dir.join("state.rds"), b"not rds").unwrap();

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Error);
    let error = reply.error.unwrap();
    assert!(error.starts_with("Can't restore the session: "));
    assert!(!error.contains("backtrace"));

    // The supervisor can still discard what was bound, which ends the restore
    let (_, reply) = restore(&frontend, RestoreAction::Discard, None, None);
    assert_eq!(reply.status, Status::Ok);
    let messages = collect_until(&frontend, |msg| matches!(msg, Message::RestoreComplete(_)));
    let Some(Message::RestoreComplete(complete)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(complete.content.status, RestoreCompleteStatus::Ok);
    drain(&frontend);
}

/// The file of the object bound to `name`
fn object_path(dir: &Path, name: &str) -> PathBuf {
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let object = manifest["objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|object| object["names"][0] == name)
        .unwrap();
    let store = object["store"]
        .as_str()
        .map_or(dir.to_path_buf(), |store| dir.join(store));
    let key = object["key"].as_str().unwrap();
    store.join("objects").join(format!("{key}.rds"))
}

#[test]
fn test_restore_pending_access() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly("big <- data.frame(a = runif(1e6), b = runif(1e6), c = 1)");
    suspend_session(&frontend, &dir);
    reset_session(&frontend);

    let pane = Pane::open(&frontend);
    collect_until(&frontend, |msg| pane.event(msg).is_some());
    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);

    // Completions see the saved children without loading
    let names = r_task(|| pending::pending_child_names("big", unsafe { libr::R_GlobalEnv }));
    assert_eq!(
        names,
        Some(vec![
            String::from("a"),
            String::from("b"),
            String::from("c")
        ])
    );
    let global = || unsafe { libr::R_GlobalEnv };
    assert!(r_task(|| pending::references_pending("`big`", global())));
    assert!(r_task(|| pending::references_pending("big$a", global())));
    assert!(r_task(|| pending::references_pending("x[[big]]", global())));

    // Expanding past the first level shows the object loading, then loads it
    let children = pane.rpc(&frontend, "inspect", serde_json::json!({ "path": ["big"] }));
    let key = children["children"][0]["access_key"]
        .as_str()
        .unwrap()
        .to_string();
    let (_, mut messages) = pane.rpc_collect(
        &frontend,
        "inspect",
        serde_json::json!({ "path": ["big", key] }),
    );
    if !messages
        .iter()
        .any(|msg| matches!(msg, Message::RestoreComplete(_)))
    {
        messages.extend(collect_until(&frontend, |msg| {
            matches!(msg, Message::RestoreComplete(_))
        }));
    }
    assert!(restore_states(&messages).contains(&(String::from("big"), RestoreObjectState::Loaded)));
    assert!(!r_task(|| pending::references_pending("big$a", global())));

    let states: Vec<_> = messages
        .iter()
        .filter_map(|msg| pane.assigned_in(msg, "big"))
        .map(|var| var.load_state)
        .collect();
    assert_eq!(states.first(), Some(&Some(VariableLoadState::Loading)));
    drain(&frontend);
}

#[test]
fn test_restore_options() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        r#"
options(
    suspend_plain = 1,
    suspend_fn = function(x) x + 1,
    suspend_ptr = list(f = identity, ptr = attr(file(tempfile()), "conn_id")),
    plumber.docs.callback = NULL,
    width = 123
)
"#,
    );
    suspend_session(&frontend, &dir);

    // Ark's own options are unchanged since startup, so not saved
    let state = dir.join("state.rds").to_string_lossy().replace('\\', "/");
    reset_session(&frontend);
    assert_eq!(
        eval(
            &frontend,
            &format!("names(readRDS('{state}')$serialized_options)")
        ),
        "[1] \"suspend_fn\""
    );

    // As in a new process
    frontend.execute_request_invisibly(
        "options(suspend_plain = NULL, suspend_fn = NULL, suspend_ptr = NULL, plumber.docs.callback = identity, width = 80)",
    );
    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert!(reply.warnings.is_empty());

    assert_eq!(eval(&frontend, "getOption('suspend_plain')"), "[1] 1");
    assert_eq!(eval(&frontend, "getOption('suspend_fn')(1)"), "[1] 2");
    assert_eq!(
        eval(&frontend, "is.null(getOption('suspend_ptr'))"),
        "[1] TRUE"
    );
    assert_eq!(
        eval(&frontend, "is.null(getOption('plumber.docs.callback'))"),
        "[1] TRUE"
    );
    assert_eq!(eval(&frontend, "getOption('width')"), "[1] 80");
    drain(&frontend);
}

#[test]
fn test_restore_namespaces() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly("invisible(loadNamespace('R6')); x <- 1");
    suspend_session(&frontend, &dir);

    reset_session(&frontend);
    frontend.execute_request_invisibly("unloadNamespace('R6')");
    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert!(reply.warnings.is_empty());

    // Loaded, not attached
    assert_eq!(eval(&frontend, "isNamespaceLoaded('R6')"), "[1] TRUE");
    assert_eq!(eval(&frontend, "'package:R6' %in% search()"), "[1] FALSE");
    drain(&frontend);
}

/// Warnings from loading packages, like "built under R version", don't show up
/// in the user's next command
#[test]
fn test_restore_package_warnings() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly("invisible(loadNamespace('R6')); library(splines); x <- 1");
    suspend_session(&frontend, &dir);

    reset_session(&frontend);
    frontend.execute_request_invisibly(
        r#"
unloadNamespace("R6")
detach("package:splines", unload = TRUE)
setHook(packageEvent("R6", "onLoad"), function(...) warning("load warning"))
setHook(packageEvent("splines", "attach"), function(...) warning("attach warning"))
"#,
    );
    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert!(reply.warnings.is_empty());

    // Panics on stream output
    assert_eq!(eval(&frontend, "isNamespaceLoaded('R6')"), "[1] TRUE");
    assert_eq!(
        eval(&frontend, "'package:splines' %in% search()"),
        "[1] TRUE"
    );
}

#[test]
fn test_restore_other_r_version() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();

    frontend.execute_request_invisibly(
        "library(R6); invisible(loadNamespace('tibble')); .libPaths(c(tempdir(), .libPaths())); x <- 1",
    );
    suspend_session(&frontend, &dir);

    reset_session(&frontend);
    frontend.execute_request_invisibly(
        "detach('package:R6'); unloadNamespace('R6'); unloadNamespace('tibble'); .libPaths(.libPaths()[-1])",
    );
    let state = dir.join("state.rds").to_string_lossy().replace('\\', "/");
    frontend.execute_request_invisibly(&format!(
        "local({{ state <- readRDS('{state}'); state$r_version <- '3.0.0'; saveRDS(state, '{state}') }})"
    ));
    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(reply.warnings.len(), 1);
    assert!(
        reply.warnings[0].starts_with("Session was suspended with R 3.0.0 and is restored with R ")
    );

    // Objects are restored, packages and library paths are not
    assert_eq!(eval(&frontend, "x"), "[1] 1");
    assert_eq!(eval(&frontend, "'package:R6' %in% search()"), "[1] FALSE");
    assert_eq!(eval(&frontend, "isNamespaceLoaded('tibble')"), "[1] FALSE");
    assert_eq!(eval(&frontend, "tempdir() %in% .libPaths()"), "[1] FALSE");
    drain(&frontend);
}

/// The plot comms opened by running `code`
fn plot_opens(messages: &[Message]) -> Vec<CommOpen> {
    messages
        .iter()
        .filter_map(|msg| match msg {
            Message::CommOpen(data) if data.content.target_name == "positron.plot" => {
                Some(data.content.clone())
            },
            _ => None,
        })
        .collect()
}

#[test]
fn test_restore_plots() {
    let frontend = DummyArkFrontend::lock();
    let dir = tempdir();
    frontend.open_ui_comm();

    let mut comm_ids = vec![];
    for code in ["plot(1:10)", "plot(1:20)"] {
        let opens = plot_opens(&frontend.execute_request_collect(code));
        assert_eq!(opens.len(), 1);
        comm_ids.push(opens[0].comm_id.clone());
    }
    suspend_session(&frontend, &dir);
    assert!(dir.join("plots.json").exists());

    // As in a new process: no plot comms and no device. The UI comm sends
    // messages along with each execution, so they are collected.
    ark::suspend::testing_unsuspend();
    drain(&frontend);
    for comm_id in comm_ids {
        frontend.send_shell(CommClose { comm_id });
    }
    drain(&frontend);
    frontend.execute_request_collect("invisible(dev.off())");

    let (_, reply) = restore(&frontend, RestoreAction::Prepare, Some(&dir), None);
    assert_eq!(reply.status, Status::Ok);
    let messages = collect_until(&frontend, |msg| matches!(msg, Message::RestoreComplete(_)));

    // Reopened in order, without pre-renders
    let opens = plot_opens(&messages);
    assert_eq!(opens.len(), 2);
    let kind = opens[0].data["kind"].as_str().unwrap();
    assert_eq!(opens[0].data["name"], format!("{kind} 1"));
    assert_eq!(opens[1].data["name"], format!("{kind} 2"));
    assert!(opens[0].data.get("pre_render").is_none());

    // A restored plot renders
    let data = json!({
        "method": "render",
        "id": "render-rpc",
        "params": {
            "size": { "width": 400, "height": 300, "unit": "pixels" },
            "pixel_ratio": 1.0,
            "format": "png",
        },
    });
    frontend.send_shell_comm_msg(opens[0].comm_id.clone(), data);
    let messages = collect_until(&frontend, |msg| match msg {
        Message::CommMsg(data) => data.content.comm_id == opens[0].comm_id,
        _ => false,
    });
    let Some(Message::CommMsg(reply)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(reply.content.data["result"]["mime_type"], "image/png");
    drain(&frontend);

    // Drawing continues on the last plot, and a new plot is numbered after
    // the restored ones
    let messages = frontend.execute_request_collect("abline(h = 5)");
    assert!(plot_opens(&messages).is_empty());
    assert!(messages.iter().any(|msg| matches!(
        msg,
        Message::CommMsg(data)
            if data.content.comm_id == opens[1].comm_id && data.content.data["method"] == "update"
    )));

    let messages = frontend.execute_request_collect("plot(1:5)");
    let new = plot_opens(&messages);
    assert_eq!(new.len(), 1);
    drain(&frontend);
    let metadata = json!({ "method": "get_metadata", "id": "metadata-rpc" });
    frontend.send_shell_comm_msg(new[0].comm_id.clone(), metadata);
    let messages = collect_until(&frontend, |msg| match msg {
        Message::CommMsg(data) => data.content.comm_id == new[0].comm_id,
        _ => false,
    });
    let Some(Message::CommMsg(reply)) = messages.last() else {
        unreachable!()
    };
    assert_eq!(reply.content.data["result"]["name"], format!("{kind} 3"));
    drain(&frontend);
}
