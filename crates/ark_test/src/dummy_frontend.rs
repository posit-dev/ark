use std::cell::Cell;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Seek;
use std::io::Write;
use std::ops::Deref;
use std::ops::DerefMut;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use aether_path::FilePath;
use amalthea::comm::data_explorer_comm::DataExplorerFrontendEvent;
use amalthea::comm::variables_comm::RefreshParams;
use amalthea::comm::variables_comm::UpdateParams;
use amalthea::comm::variables_comm::VariablesFrontendEvent;
use amalthea::fixtures::dummy_frontend::DummyConnection;
use amalthea::fixtures::dummy_frontend::DummyFrontend;
use amalthea::fixtures::dummy_frontend::ExecuteRequestOptions;
use amalthea::wire::comm_open::CommOpen;
use amalthea::wire::execute_request::ExecuteRequestPositron;
use amalthea::wire::execute_request::JupyterPositronLocation;
use amalthea::wire::execute_request::JupyterPositronPosition;
use amalthea::wire::execute_request::JupyterPositronRange;
use amalthea::wire::jupyter_message::Message;
use amalthea::wire::stream::Stream;
use ark::console::SessionMode;
use ark::repos::DefaultRepos;
use regex::Regex;
use serde_json::Value;
use tempfile::NamedTempFile;
use url::Url;

use crate::comm::RECV_TIMEOUT;
use crate::tracing::trace_iopub_msg;
use crate::tracing::trace_separator;
use crate::tracing::trace_shell_reply;
use crate::tracing::trace_shell_request;
use crate::DapClient;
use crate::LspClient;

// There can be only one frontend per process. Needs to be in a mutex because
// the frontend wraps zmq sockets which are unsafe to send across threads.
//
// This is using `OnceLock` because it provides a way of checking whether the
// value has been initialized already. Also we'll need to parameterize
// initialization in the future.
static FRONTEND: OnceLock<Arc<Mutex<DummyFrontend>>> = OnceLock::new();

/// Wrapper around `DummyFrontend` that checks sockets are empty on drop.
///
/// This wrapper automatically buffers Stream messages when receiving from IOPub,
/// allowing tests to assert on streams separately from the main message flow.
/// This handles the non-deterministic interleaving of streams (due to arbitrary
/// batching and splitting of messages by R) with other messages.
pub struct DummyArkFrontend {
    guard: MutexGuard<'static, DummyFrontend>,
    /// Accumulated stdout stream content
    stream_stdout: RefCell<String>,
    /// Accumulated stderr stream content
    stream_stderr: RefCell<String>,
    /// Ordered list of stream messages for proper interleaving
    stream_messages: RefCell<Vec<(Stream, String)>>,
    /// Put-back queue for non-stream IOPub messages encountered during stream assertions
    pending_iopub_messages: RefCell<VecDeque<Message>>,
    /// Tracks whether any stream assertion was made (for Drop validation).
    /// If stream is emitted during a test, there must be at least one stream
    /// assertion.
    streams_handled: Cell<bool>,
    /// Whether we're currently in a debug context (between start_debug and stop_debug)
    in_debug: Cell<bool>,
    /// Comm ID of the open UI comm, if any. Set by `open_ui_comm()` so
    /// that `recv_iopub_ui_busy()` and `recv_iopub_prompt_state()` can
    /// identify UI comm messages.
    ui_comm_id: RefCell<Option<String>>,
    /// When true (the default), UI comm `busy` events are silently
    /// skipped by `recv_iopub_next()`. R fires busy(true)/busy(false)
    /// per expression in multi-line requests, producing a variable
    /// number of events that most tests don't care about.
    ignore_ui_busy: Cell<bool>,
    /// Comm ID of the open variables comm, if any.
    variables_comm_id: RefCell<Option<String>>,
    /// Buffered variables comm events, auto-collected by `recv_iopub_next()`.
    /// Buffering is needed because variables events can race with Idle on
    /// IOPub. Once variables are migrated to the blocking `CommHandler` path
    /// (https://github.com/posit-dev/ark/issues/689), we should be able to
    /// assert these deterministically in the message sequence instead.
    variables_events: RefCell<VecDeque<VariablesFrontendEvent>>,
}

/// Stream messages captured by `drain_streams()`, preserving wire order.
pub struct DrainedStreams {
    pub messages: Vec<(Stream, String)>,
}

impl DrainedStreams {
    pub fn stdout(&self) -> String {
        self.messages
            .iter()
            .filter(|(s, _)| *s == Stream::Stdout)
            .map(|(_, t)| t.as_str())
            .collect()
    }

    pub fn stderr(&self) -> String {
        self.messages
            .iter()
            .filter(|(s, _)| *s == Stream::Stderr)
            .map(|(_, t)| t.as_str())
            .collect()
    }
}

/// CI-aware timeout for draining streams.
/// Shorter locally for fast iteration, longer on CI where things are slower.
fn default_drain_timeout() -> Duration {
    if std::env::var("CI").is_ok() {
        Duration::from_millis(200)
    } else {
        Duration::from_millis(50)
    }
}

struct DummyArkFrontendOptions {
    interactive: bool,
    site_r_profile: bool,
    user_r_profile: bool,
    r_environ: bool,
    capture_streams: bool,
    session_mode: SessionMode,
    default_repos: DefaultRepos,
    startup_file: Option<String>,
    global_options: Vec<(String, Value)>,
}

/// Wrapper around `DummyArkFrontend` that uses `SessionMode::Notebook`
///
/// Only one of `DummyArkFrontend` or `DummyArkFrontendNotebook` can be used in
/// a given process. Just don't import both and you should be fine as Rust will
/// let you know about a missing symbol if you happen to copy paste `lock()`
/// calls of different kernel types between files.
pub struct DummyArkFrontendNotebook {
    inner: DummyArkFrontend,
}

/// Wrapper around `DummyArkFrontend` that allows an `.Rprofile` to run
pub struct DummyArkFrontendRprofile {
    inner: DummyArkFrontend,
}

/// Wrapper around `DummyArkFrontend` that allows setting default repos
/// for the frontend
pub struct DummyArkFrontendDefaultRepos {
    inner: DummyArkFrontend,
}

/// Wrapper around `DummyArkFrontend` that passes `--global-options` to the kernel.
/// It also runs the user `.Rprofile`, so tests can check which one wins.
pub struct DummyArkFrontendGlobalOptions {
    inner: DummyArkFrontend,
}

/// Expected IOPub message type for use with `recv_iopub_interleaved`.
///
/// Variants without a suffix match any message of that type. The `_control`
/// and `_shell` suffixed variants additionally check that the message's parent
/// header `msg_type` originated from the corresponding channel.
#[derive(Debug, Clone)]
pub enum IopubExpectation {
    /// Any `Status(Busy)` message.
    Busy,
    /// `Status(Busy)` whose parent is a control-channel message
    /// (`debug_request` or `interrupt_request`).
    BusyControl,
    /// Any `Status(Idle)` message.
    Idle,
    /// `Status(Idle)` whose parent is a control-channel message.
    IdleControl,
    /// `Status(Idle)` whose parent is a shell-channel message
    /// (`execute_request`).
    IdleShell,
    /// A `DebugEvent` message.
    DebugEvent,
    /// An `ExecuteInput` message.
    ExecuteInput,
    /// An `ExecuteResult` message.
    ExecuteResult,
    /// Any `CommMsg` message.
    CommMsg,
}

fn matches_expectation(msg: &Message, expected: &IopubExpectation) -> bool {
    use amalthea::wire::status::ExecutionState;

    let parent_msg_type = msg.parent_header().map(|h| h.msg_type.as_str());

    let is_control_parent = matches!(
        parent_msg_type,
        Some("debug_request") | Some("interrupt_request") | Some("shutdown_request")
    );
    let is_shell_parent = matches!(
        parent_msg_type,
        Some("execute_request") | Some("comm_open") | Some("comm_msg")
    );

    match expected {
        IopubExpectation::Busy => matches!(
            msg,
            Message::Status(data) if data.content.execution_state == ExecutionState::Busy
        ),
        IopubExpectation::BusyControl => {
            matches!(
                msg,
                Message::Status(data) if data.content.execution_state == ExecutionState::Busy
            ) && is_control_parent
        },
        IopubExpectation::Idle => matches!(
            msg,
            Message::Status(data) if data.content.execution_state == ExecutionState::Idle
        ),
        IopubExpectation::IdleControl => {
            matches!(
                msg,
                Message::Status(data) if data.content.execution_state == ExecutionState::Idle
            ) && is_control_parent
        },
        IopubExpectation::IdleShell => {
            matches!(
                msg,
                Message::Status(data) if data.content.execution_state == ExecutionState::Idle
            ) && is_shell_parent
        },
        IopubExpectation::DebugEvent => matches!(msg, Message::DebugEvent(_)),
        IopubExpectation::ExecuteInput => matches!(msg, Message::ExecuteInput(_)),
        IopubExpectation::ExecuteResult => matches!(msg, Message::ExecuteResult(_)),
        IopubExpectation::CommMsg => matches!(msg, Message::CommMsg(_)),
    }
}

impl DummyArkFrontend {
    pub fn lock() -> Self {
        Self {
            guard: Self::get_frontend().lock().unwrap(),
            stream_stdout: RefCell::new(String::new()),
            stream_stderr: RefCell::new(String::new()),
            stream_messages: RefCell::new(Vec::new()),
            pending_iopub_messages: RefCell::new(VecDeque::new()),
            streams_handled: Cell::new(false),
            in_debug: Cell::new(false),
            ui_comm_id: RefCell::new(None),
            ignore_ui_busy: Cell::new(true),
            variables_comm_id: RefCell::new(None),
            variables_events: RefCell::new(VecDeque::new()),
        }
    }

    /// Buffer a stream message into the appropriate accumulator.
    fn buffer_stream(&self, data: &amalthea::wire::stream::StreamOutput) {
        // Store in both the concatenated buffers (for assertions) and the ordered list
        match data.name {
            Stream::Stdout => self.stream_stdout.borrow_mut().push_str(&data.text),
            Stream::Stderr => self.stream_stderr.borrow_mut().push_str(&data.text),
        }
        self.stream_messages
            .borrow_mut()
            .push((data.name, data.text.clone()));
    }

    /// Receive from IOPub with a timeout.
    /// Returns `None` if the timeout expires before a message arrives.
    pub fn recv_iopub_with_timeout(&self, timeout: Duration) -> Option<Message> {
        let timeout_ms = timeout.as_millis() as i64;
        if self.guard.iopub_socket.poll_incoming(timeout_ms).unwrap() {
            Some(Message::read_from_socket(&self.guard.iopub_socket).unwrap())
        } else {
            None
        }
    }

    /// Core primitive: receive the next non-stream, non-variables-comm message
    /// from IOPub.
    ///
    /// This automatically buffers any Stream messages and variables comm
    /// messages encountered while waiting. All `recv_iopub_*` methods for
    /// non-stream messages should use this instead of calling `recv_iopub()`
    /// directly.
    fn recv_iopub_next(&self) -> Message {
        // Check put-back buffer first
        if let Some(msg) = self.pending_iopub_messages.borrow_mut().pop_front() {
            trace_iopub_msg(&msg);
            return msg;
        }
        // Read from socket, auto-buffering streams and comm messages
        loop {
            let msg = self.recv_iopub();
            if !self.try_buffer_msg(&msg) {
                trace_iopub_msg(&msg);
                return msg;
            }
        }
    }

    /// Try to buffer a known message (stream, UI comm refresh, or variables comm).
    /// Traces the message if it was buffered. Returns `true` if the message was consumed.
    ///
    /// Variables comm events still race with Idle (not yet migrated to
    /// blocking `CommHandler` path).
    fn try_buffer_msg(&self, msg: &Message) -> bool {
        match msg {
            Message::Stream(ref data) => {
                trace_iopub_msg(msg);
                self.buffer_stream(&data.content);
                true
            },
            Message::CommMsg(ref data)
                if self.ignore_ui_busy.get() &&
                    self.is_ui_comm(&data.content.comm_id) &&
                    data.content.data.get("method").and_then(|v| v.as_str()) == Some("busy") =>
            {
                trace_iopub_msg(msg);
                true
            },
            Message::CommMsg(ref data) if self.is_variables_comm(&data.content.comm_id) => {
                trace_iopub_msg(msg);
                self.buffer_variables_event(&data.content.data);
                true
            },
            _ => false,
        }
    }

    fn is_ui_comm(&self, comm_id: &str) -> bool {
        self.ui_comm_id
            .borrow()
            .as_deref()
            .is_some_and(|id| id == comm_id)
    }

    /// Ignore UI comm `busy` events in `recv_iopub_next()`.
    ///
    /// R fires `busy(true)`/`busy(false)` for each top-level expression
    /// in a multi-line request, so the number of events depends on how
    /// many expressions the code contains. Enable this in tests that
    /// don't care about busy transitions (e.g. plot tests).
    pub fn set_ignore_ui_busy(&self, ignore: bool) {
        self.ignore_ui_busy.set(ignore);
    }

    /// Receive from IOPub and assert a UI comm `busy` event.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_ui_busy(&self, expected: bool) {
        let msg = self.recv_iopub_next();
        match msg {
            Message::CommMsg(data) if self.is_ui_comm(&data.content.comm_id) => {
                assert_eq!(
                    data.content.data.get("method").and_then(|v| v.as_str()),
                    Some("busy")
                );
                assert_eq!(data.content.data["params"]["busy"], expected);
            },
            other => panic!("Expected UI busy={expected} CommMsg, got {other:?}"),
        }
    }

    /// Receive from IOPub and assert a UI comm `prompt_state` event.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_ui_prompt_state(&self) {
        let msg = self.recv_iopub_next();
        match msg {
            Message::CommMsg(data) if self.is_ui_comm(&data.content.comm_id) => {
                assert_eq!(
                    data.content.data.get("method").and_then(|v| v.as_str()),
                    Some("prompt_state")
                );
            },
            other => panic!("Expected prompt_state CommMsg on UI comm, got {other:?}"),
        }
    }

    fn is_variables_comm(&self, comm_id: &str) -> bool {
        self.variables_comm_id
            .borrow()
            .as_deref()
            .is_some_and(|id| id == comm_id)
    }

    fn buffer_variables_event(&self, data: &serde_json::Value) {
        let event: VariablesFrontendEvent = serde_json::from_value(data.clone()).unwrap();
        self.variables_events.borrow_mut().push_back(event);
    }

    /// Internal helper for stream assertions.
    #[track_caller]
    fn assert_stream_contains(&self, buffer: &RefCell<String>, stream_name: &str, expected: &str) {
        self.streams_handled.set(true);
        let deadline = Instant::now() + RECV_TIMEOUT;

        loop {
            // Check buffer
            {
                let mut buf = buffer.borrow_mut();
                if let Some(pos) = buf.find(expected) {
                    // Found it! Drain buffer up to the expected string
                    buf.drain(..pos + expected.len());
                    return;
                }
            }

            // Timeout check
            if Instant::now() >= deadline {
                panic!(
                    "Timeout waiting for {stream_name} containing {expected:?}\n\
                     Accumulated stdout: {:?}\n\
                     Accumulated stderr: {:?}",
                    self.stream_stdout.borrow(),
                    self.stream_stderr.borrow()
                );
            }

            // Read more (with short timeout to allow checking deadline)
            let remaining = deadline.saturating_duration_since(Instant::now());
            let poll_timeout = remaining.min(Duration::from_millis(100));

            if let Some(msg) = self.recv_iopub_with_timeout(poll_timeout) {
                if !self.try_buffer_msg(&msg) {
                    self.pending_iopub_messages.borrow_mut().push_back(msg);
                }
            }
        }
    }

    /// Assert that stdout contains the expected text.
    ///
    /// This checks the accumulated stream buffer first. If the expected text
    /// isn't found, it reads more messages from IOPub (buffering any non-stream
    /// messages for later) until the text is found or a timeout occurs.
    ///
    /// The buffer is drained up to and including the match point; any content
    /// after the match remains for future assertions. This means assertions are
    /// order-sensitive: assert in the order you expect the text to appear.
    #[track_caller]
    pub fn assert_stream_stdout_contains(&self, expected: &str) {
        self.assert_stream_contains(&self.stream_stdout, "stdout", expected);
    }

    /// Assert that stderr contains the expected text.
    ///
    /// This checks the accumulated stream buffer first. If the expected text
    /// isn't found, it reads more messages from IOPub (buffering any non-stream
    /// messages for later) until the text is found or a timeout occurs.
    ///
    /// The buffer is drained up to and including the match point; any content
    /// after the match remains for future assertions. This means assertions are
    /// order-sensitive: assert in the order you expect the text to appear.
    #[track_caller]
    pub fn assert_stream_stderr_contains(&self, expected: &str) {
        self.assert_stream_contains(&self.stream_stderr, "stderr", expected);
    }

    /// Assert that stdout matches the given regex pattern.
    ///
    /// Like `assert_stream_stdout_contains`, but uses regex matching.
    /// The buffer is drained up to and including the match.
    #[track_caller]
    pub fn assert_stream_stdout_matches(&self, pattern: &Regex) {
        self.assert_stream_matches_re(&self.stream_stdout, "stdout", pattern);
    }

    /// Assert that stderr matches the given regex pattern.
    ///
    /// Like `assert_stream_stderr_contains`, but uses regex matching.
    /// The buffer is drained up to and including the match.
    #[track_caller]
    pub fn assert_stream_stderr_matches(&self, pattern: &Regex) {
        self.assert_stream_matches_re(&self.stream_stderr, "stderr", pattern);
    }

    /// Internal helper for regex stream assertions.
    #[track_caller]
    fn assert_stream_matches_re(
        &self,
        buffer: &RefCell<String>,
        stream_name: &str,
        pattern: &Regex,
    ) {
        self.streams_handled.set(true);
        let deadline = Instant::now() + RECV_TIMEOUT;

        loop {
            // Check buffer
            {
                let mut buf = buffer.borrow_mut();
                if let Some(m) = pattern.find(&buf) {
                    // Found it! Drain buffer up to the end of the match
                    let end = m.end();
                    buf.drain(..end);
                    return;
                }
            }

            // Timeout check
            if Instant::now() >= deadline {
                panic!(
                    "Timeout waiting for {stream_name} matching {pattern:?}\n\
                     Accumulated stdout: {:?}\n\
                     Accumulated stderr: {:?}",
                    self.stream_stdout.borrow(),
                    self.stream_stderr.borrow()
                );
            }

            // Read more (with short timeout to allow checking deadline)
            let remaining = deadline.saturating_duration_since(Instant::now());
            let poll_timeout = remaining.min(Duration::from_millis(100));

            if let Some(msg) = self.recv_iopub_with_timeout(poll_timeout) {
                if !self.try_buffer_msg(&msg) {
                    self.pending_iopub_messages.borrow_mut().push_back(msg);
                }
            }
        }
    }

    /// Drain accumulated streams, waiting for any stragglers.
    ///
    /// Normally, streams are asserted with `assert_stream_*_contains()` and
    /// flushed automatically at idle boundaries via `recv_iopub_idle()`.
    /// Use this method only for edge cases like:
    /// - Streams that may arrive during another operation's idle boundary (race conditions)
    /// - Ordering assertions where you need to capture content at a specific point
    ///
    /// Note: `messages` only contains messages received during the drain
    /// itself, not messages previously buffered by `assert_stream_*` calls.
    /// Don't mix both in the same busy/idle window.
    pub fn drain_streams(&self) -> DrainedStreams {
        self.streams_handled.set(true);
        self.drain_streams_internal()
    }

    /// Internal drain that doesn't set `streams_handled` (for use in Drop).
    fn drain_streams_internal(&self) -> DrainedStreams {
        let deadline = Instant::now() + default_drain_timeout();
        let mut messages = Vec::new();

        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.recv_iopub_with_timeout(remaining) {
                Some(msg) => match &msg {
                    Message::Stream(data) => {
                        trace_iopub_msg(&msg);
                        messages.push((data.content.name, data.content.text.clone()));
                    },
                    _ => {
                        self.pending_iopub_messages.borrow_mut().push_back(msg);
                        break;
                    },
                },
                None => break,
            }
        }

        DrainedStreams { messages }
    }

    // Shadow DummyFrontend's stream methods to prevent bypassing the buffering layer.
    // These methods read directly from the IOPub socket, which breaks the stream
    // accumulation invariant. Use `assert_stream_*_contains()` instead.

    #[allow(unused)]
    pub fn recv_iopub_stream_stdout(&self, _expect: &str) {
        panic!("Use assert_stream_stdout_contains() instead of recv_iopub_stream_stdout()");
    }

    #[allow(unused)]
    pub fn recv_iopub_stream_stderr(&self, _expect: &str) {
        panic!("Use assert_stream_stderr_contains() instead of recv_iopub_stream_stderr()");
    }

    #[allow(unused)]
    pub fn recv_iopub_stream_stdout_with<F>(&self, _f: F)
    where
        F: FnMut(&str),
    {
        panic!(
            "Use assert_stream_stdout_contains() or assert_stream_stdout_matches() \
             instead of recv_iopub_stream_stdout_with()"
        );
    }

    #[allow(unused)]
    pub fn recv_iopub_stream_stderr_with<F>(&self, _f: F)
    where
        F: FnMut(&str),
    {
        panic!(
            "Use assert_stream_stderr_contains() or assert_stream_stderr_matches() \
             instead of recv_iopub_stream_stderr_with()"
        );
    }

    // Overriding methods for base DummyFrontend's `recv_iopub_` methods. These
    // use `recv_iopub_next()` to auto-skip streams. Question: Maybe this
    // behaviour should live in the base dummy frontend? The stream issues are
    // likely not R specific.

    /// Receive from IOPub and assert Busy status.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_busy(&self) {
        let msg = self.recv_iopub_next();
        match msg {
            Message::Status(data) => {
                assert_eq!(
                    data.content.execution_state,
                    amalthea::wire::status::ExecutionState::Busy,
                    "Expected Busy status"
                );
            },
            other => panic!("Expected Busy status, got {:?}", other),
        }
    }

    /// Receive from IOPub and assert Idle status.
    /// Automatically skips any Stream messages.
    ///
    /// This method acts as a synchronization point: after receiving Idle,
    /// it flushes stream buffers and panics if streams were received but not
    /// asserted. This enforces that stream assertions are made within their
    /// busy/idle window.
    #[track_caller]
    pub fn recv_iopub_idle(&self) {
        self.recv_iopub_idle_impl();
        self.flush_streams_at_boundary();
    }

    /// Receive Idle and return accumulated streams.
    ///
    /// Use this when you need to collect stream output from an execution rather
    /// than asserting on it. This is the "collect" counterpart to the "assert"
    /// pattern used by `recv_iopub_idle()` + `assert_stream_*_contains()`.
    #[track_caller]
    pub fn recv_iopub_idle_and_flush(&self) -> DrainedStreams {
        self.recv_iopub_idle_impl();
        self.streams_handled.set(true);

        // Take the ordered stream messages and clear the buffers
        let messages = std::mem::take(&mut *self.stream_messages.borrow_mut());

        // Also clear the concatenated buffers for consistency
        self.stream_stdout.borrow_mut().clear();
        self.stream_stderr.borrow_mut().clear();

        DrainedStreams { messages }
    }

    #[track_caller]
    fn recv_iopub_idle_impl(&self) {
        let msg = self.recv_iopub_next();
        match msg {
            Message::Status(data) => {
                assert_eq!(
                    data.content.execution_state,
                    amalthea::wire::status::ExecutionState::Idle,
                    "Expected Idle status"
                );
            },
            other => panic!("Expected Idle status, got {:?}", other),
        }
    }

    /// Flush stream buffers at an idle boundary.
    ///
    /// Panics if streams were received but not asserted since the last boundary.
    /// After flushing, resets the `streams_handled` flag for the next busy/idle cycle.
    #[track_caller]
    fn flush_streams_at_boundary(&self) {
        let has_streams =
            !self.stream_stdout.borrow().is_empty() || !self.stream_stderr.borrow().is_empty();

        if has_streams && !self.streams_handled.get() {
            panic!(
                "Streams were received but not asserted before idle boundary.\n\
                 stdout: {:?}\n\
                 stderr: {:?}",
                self.stream_stdout.borrow(),
                self.stream_stderr.borrow()
            );
        }

        // Clear buffers and reset flag for next operation
        self.stream_stdout.borrow_mut().clear();
        self.stream_stderr.borrow_mut().clear();
        self.stream_messages.borrow_mut().clear();
        self.streams_handled.set(false);
    }

    /// Receive from IOPub and assert ExecuteInput message.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_execute_input(&self) -> amalthea::wire::execute_input::ExecuteInput {
        let msg = self.recv_iopub_next();
        match msg {
            Message::ExecuteInput(data) => data.content,
            other => panic!("Expected ExecuteInput, got {:?}", other),
        }
    }

    /// Receive from IOPub and assert ExecuteResult message.
    /// Automatically skips any Stream messages.
    /// Returns the `text/plain` result.
    #[track_caller]
    pub fn recv_iopub_execute_result(&self) -> String {
        let msg = self.recv_iopub_next();
        match msg {
            Message::ExecuteResult(data) => match data.content.data {
                serde_json::Value::Object(map) => match &map["text/plain"] {
                    serde_json::Value::String(s) => s.clone(),
                    other => panic!("Expected text/plain to be String, got {:?}", other),
                },
                other => panic!("Expected ExecuteResult data to be Object, got {:?}", other),
            },
            other => panic!("Expected ExecuteResult, got {:?}", other),
        }
    }

    /// Receive from IOPub and assert ExecuteResult message.
    /// Returns the full data map.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_execute_result_data(&self) -> serde_json::Map<String, serde_json::Value> {
        let msg = self.recv_iopub_next();
        match msg {
            Message::ExecuteResult(data) => match data.content.data {
                serde_json::Value::Object(map) => map,
                other => panic!("Expected ExecuteResult data to be Object, got {:?}", other),
            },
            other => panic!("Expected ExecuteResult, got {:?}", other),
        }
    }

    /// Receive from IOPub and assert ExecuteError message.
    /// Automatically skips any Stream messages.
    /// Returns the `evalue` field.
    #[track_caller]
    pub fn recv_iopub_execute_error(&self) -> String {
        let msg = self.recv_iopub_next();
        match msg {
            Message::ExecuteError(data) => data.content.exception.evalue,
            other => panic!("Expected ExecuteError, got {:?}", other),
        }
    }

    /// Receive from IOPub and assert DisplayData message.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_display_data(&self) {
        let msg = self.recv_iopub_next();
        match msg {
            Message::DisplayData(_) => {},
            other => panic!("Expected DisplayData, got {:?}", other),
        }
    }

    /// Receive from IOPub and assert DisplayData message, returning the content.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_display_data_content(&self) -> amalthea::wire::display_data::DisplayData {
        let msg = self.recv_iopub_next();
        match msg {
            Message::DisplayData(data) => data.content,
            other => panic!("Expected DisplayData, got {:?}", other),
        }
    }

    /// Receive from IOPub and assert DisplayData message, returning the
    /// display_id from the transient field.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_display_data_id(&self) -> String {
        let msg = self.recv_iopub_next();
        match msg {
            Message::DisplayData(data) => data.content.transient["display_id"]
                .as_str()
                .expect("display_id should be a string")
                .to_string(),
            other => panic!("Expected DisplayData, got {:?}", other),
        }
    }

    /// Receive from IOPub and assert UpdateDisplayData message.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_update_display_data(&self) {
        let msg = self.recv_iopub_next();
        match msg {
            Message::UpdateDisplayData(_) => {},
            other => panic!("Expected UpdateDisplayData, got {:?}", other),
        }
    }

    /// Receive from IOPub and assert UpdateDisplayData message, returning the content.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_update_display_data_content(
        &self,
    ) -> amalthea::wire::update_display_data::UpdateDisplayData {
        let msg = self.recv_iopub_next();
        match msg {
            Message::UpdateDisplayData(data) => data.content,
            other => panic!("Expected UpdateDisplayData, got {:?}", other),
        }
    }

    /// Receive from IOPub and assert CommMsg message.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_comm_msg(&self) -> amalthea::wire::comm_msg::CommWireMsg {
        let msg = self.recv_iopub_next();
        match msg {
            Message::CommMsg(data) => data.content,
            other => panic!("Expected CommMsg, got {:?}", other),
        }
    }

    /// Receive from IOPub and assert CommOpen message.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_comm_open(&self) -> amalthea::wire::comm_open::CommOpen {
        let msg = self.recv_iopub_next();
        match msg {
            Message::CommOpen(data) => data.content,
            other => panic!("Expected CommOpen, got {:?}", other),
        }
    }

    /// Receive a `debug_event` from IOPub.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_debug_event(&self) -> serde_json::Value {
        let msg = self.recv_iopub_next();
        match msg {
            Message::DebugEvent(data) => data.content.content,
            other => panic!("Expected DebugEvent, got {:?}", other),
        }
    }

    /// Receive from IOPub and assert CommClose message for the given comm ID.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_comm_close(&self, comm_id: &str) {
        let msg = self.recv_iopub_next();
        match msg {
            Message::CommClose(data) => {
                assert_eq!(data.content.comm_id, comm_id);
            },
            other => panic!("Expected CommClose, got {:?}", other),
        }
    }

    /// Assert that no unexpected messages arrived on IOPub.
    /// Briefly drains the channel, buffering asynchronous events like streams,
    /// then puts back anything else for subsequent assertions.
    #[track_caller]
    pub fn assert_iopub_empty(&self) {
        let deadline = Instant::now() + default_drain_timeout();
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.recv_iopub_with_timeout(remaining) {
                Some(msg) => {
                    if !self.try_buffer_msg(&msg) {
                        self.pending_iopub_messages.borrow_mut().push_back(msg);
                        break;
                    }
                },
                None => break,
            }
        }
    }

    /// Wait for R cleanup to start (indicating shutdown has been initiated).
    /// Panics if cleanup doesn't start within the timeout.
    #[cfg(unix)]
    #[track_caller]
    pub fn wait_for_cleanup() {
        use ark::sys::console::CLEANUP_SIGNAL;

        let (lock, cvar) = &CLEANUP_SIGNAL;
        let result = cvar
            .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(3), |started| {
                !*started
            })
            .unwrap();

        if !*result.0 {
            panic!("Cleanup did not start within timeout");
        }
    }

    /// Start DAP server via comm protocol and return a connected client.
    ///
    /// This sends a `comm_open` message to start the DAP server, waits for
    /// the `server_started` response with the port, and connects a `DapClient`.
    #[track_caller]
    pub fn start_dap(&self) -> DapClient {
        let port = self.start_server("ark_dap");
        let mut client = DapClient::connect("127.0.0.1", port).unwrap();
        client.initialize();
        client.attach();
        client
    }

    /// Start LSP server via comm protocol and return a connected client.
    ///
    /// This sends a `comm_open` message to start the LSP server, waits for
    /// the `server_started` response with the port, and connects an `LspClient`.
    #[track_caller]
    pub fn start_lsp(&self) -> LspClient {
        let port = self.start_server("lsp");
        let mut client = LspClient::connect("127.0.0.1", port).unwrap();
        client.initialize();
        client
    }

    /// Open a server comm and wait for the `server_started` message with the port.
    #[track_caller]
    fn start_server(&self, target_name: &str) -> u16 {
        let comm_id = uuid::Uuid::new_v4().to_string();

        self.send_shell(CommOpen {
            comm_id: comm_id.clone(),
            target_name: String::from(target_name),
            data: serde_json::json!({ "ip_address": "127.0.0.1" }),
        });

        self.recv_iopub_busy();

        let comm_msg = self.recv_iopub_comm_msg();
        assert_eq!(comm_msg.comm_id, comm_id);

        let method = comm_msg.data["method"]
            .as_str()
            .expect("Expected method field");
        assert_eq!(method, "server_started");

        let port = comm_msg.data["params"]["port"]
            .as_u64()
            .expect("Expected port field") as u16;

        self.recv_iopub_idle();

        port
    }

    /// Open a `positron.variables` comm via the Shell socket.
    ///
    /// Returns the initial `RefreshParams` from the variables pane.
    /// After this call, variables comm messages are automatically buffered
    /// by `recv_iopub_next()` (parallel to how Stream messages are handled).
    #[track_caller]
    pub fn open_variables_comm(&self) -> RefreshParams {
        debug_assert!(
            self.variables_comm_id.borrow().is_none(),
            "Variables comm already open"
        );

        let comm_id = uuid::Uuid::new_v4().to_string();
        *self.variables_comm_id.borrow_mut() = Some(comm_id.clone());

        self.send_shell(CommOpen {
            comm_id: comm_id.clone(),
            target_name: String::from("positron.variables"),
            data: serde_json::json!({}),
        });

        // Busy + Idle from the comm_open handler. The initial Refresh from
        // the variables thread may arrive interleaved or shortly after;
        // `recv_iopub_next()` auto-buffers it.
        self.recv_iopub_busy();
        self.recv_iopub_idle();

        // The initial Refresh may already be buffered, or we need to wait.
        self.recv_variables_refresh()
    }

    /// Wait for the next variables `Refresh` event.
    ///
    /// Checks the internal buffer first (populated by `recv_iopub_next()`),
    /// then reads more IOPub messages if needed.
    #[track_caller]
    pub fn recv_variables_refresh(&self) -> RefreshParams {
        match self.recv_variables_event() {
            VariablesFrontendEvent::Refresh(params) => params,
            other => panic!("Expected variables Refresh, got {other:?}"),
        }
    }

    /// Wait for the next variables `Update` event.
    ///
    /// Checks the internal buffer first (populated by `recv_iopub_next()`),
    /// then reads more IOPub messages if needed.
    #[track_caller]
    pub fn recv_variables_update(&self) -> UpdateParams {
        match self.recv_variables_event() {
            VariablesFrontendEvent::Update(params) => params,
            other => panic!("Expected variables Update, got {other:?}"),
        }
    }

    /// Wait for the next variables comm event (Refresh or Update).
    /// This polling loop exists because variables events can race with Idle
    /// on IOPub. Once https://github.com/posit-dev/ark/issues/689 is
    /// resolved, this can be replaced by a direct `recv_iopub_next()` call.
    #[track_caller]
    fn recv_variables_event(&self) -> VariablesFrontendEvent {
        // Check buffer first
        if let Some(event) = self.variables_events.borrow_mut().pop_front() {
            return event;
        }

        // Read more IOPub messages until we get a variables event
        let deadline = Instant::now() + RECV_TIMEOUT;
        loop {
            if Instant::now() >= deadline {
                panic!("Timeout waiting for variables comm event");
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            let poll_timeout = remaining.min(Duration::from_millis(100));

            if let Some(msg) = self.recv_iopub_with_timeout(poll_timeout) {
                if self.try_buffer_msg(&msg) {
                    if let Some(event) = self.variables_events.borrow_mut().pop_front() {
                        return event;
                    }
                    continue;
                }
                // Idle can race with variables events (see #689)
                match msg {
                    Message::Status(_) => {
                        self.pending_iopub_messages.borrow_mut().push_back(msg);
                    },
                    other => {
                        panic!("Unexpected message while waiting for variables event: {other:?}")
                    },
                }
            }
        }
    }

    /// Execute `View(var_name)` and return the resulting data explorer comm ID.
    ///
    /// `CommOpen` for backend-initiated comms goes through Shell's
    /// `CommEvent` channel, so it arrives on IOPub after Idle.
    #[track_caller]
    pub fn open_data_explorer(&self, var_name: &str) -> String {
        self.send_execute_request(
            &format!("View({var_name})"),
            ExecuteRequestOptions::default(),
        );
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();

        // Shell drains comm events during execution, so CommOpen arrives
        // within the Busy/Idle window.
        let comm_open = self.recv_iopub_comm_open();
        assert_eq!(
            comm_open.target_name, "positron.dataExplorer",
            "Expected data explorer comm, got {:?}",
            comm_open.target_name
        );

        self.recv_iopub_idle();
        self.recv_shell_execute_reply();

        comm_open.comm_id
    }

    /// Receive a data explorer event from IOPub.
    ///
    /// With the blocking `CommHandler` path, data explorer events arrive
    /// deterministically in the IOPub message sequence (before Idle).
    #[track_caller]
    pub fn recv_data_explorer_event(&self) -> DataExplorerFrontendEvent {
        let msg = self.recv_iopub_comm_msg();
        serde_json::from_value(msg.data).unwrap()
    }

    /// Receive from IOPub and assert a `start_debug` comm message.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_start_debug(&self) {
        let msg = self.recv_iopub_next();
        match msg {
            Message::CommMsg(data) => {
                let method = data.content.data.get("method").and_then(|v| v.as_str());
                assert_eq!(
                    method,
                    Some("start_debug"),
                    "Expected start_debug comm message"
                );
            },
            other => panic!("Expected CommMsg with start_debug, got {:?}", other),
        }
        self.in_debug.set(true);
    }

    /// Receive from IOPub and assert a `stop_debug` comm message.
    /// Automatically skips any Stream messages.
    #[track_caller]
    pub fn recv_iopub_stop_debug(&self) {
        let msg = self.recv_iopub_next();
        match msg {
            Message::CommMsg(data) => {
                let method = data.content.data.get("method").and_then(|v| v.as_str());
                assert_eq!(
                    method,
                    Some("stop_debug"),
                    "Expected stop_debug comm message"
                );
            },
            other => panic!("Expected CommMsg with stop_debug, got {:?}", other),
        }
        self.in_debug.set(false);
    }

    /// Whether the frontend is currently in a debug context.
    pub fn in_debug(&self) -> bool {
        self.in_debug.get()
    }

    /// Sends an execute request and handles the standard message flow with a result:
    /// busy -> execute_input -> execute_result -> idle -> execute_reply.
    /// Asserts that the input code matches and passes the result to the callback.
    /// Returns the execution count.
    #[track_caller]
    pub fn execute_request<F>(&self, code: &str, result_check: F) -> u32
    where
        F: FnOnce(String),
    {
        self.execute_request_with_options(code, result_check, Default::default())
    }

    #[track_caller]
    pub fn execute_request_with_location<F>(
        &self,
        code: &str,
        result_check: F,
        code_location: JupyterPositronLocation,
    ) -> u32
    where
        F: FnOnce(String),
    {
        self.execute_request_with_options(code, result_check, ExecuteRequestOptions {
            positron: Some(ExecuteRequestPositron {
                code_location: Some(code_location),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    #[track_caller]
    pub fn execute_request_with_options<F>(
        &self,
        code: &str,
        result_check: F,
        options: ExecuteRequestOptions,
    ) -> u32
    where
        F: FnOnce(String),
    {
        self.send_execute_request(code, options);
        self.recv_iopub_busy();

        let input = self.recv_iopub_execute_input();
        assert_eq!(input.code, code);

        let result = self.recv_iopub_execute_result();
        result_check(result);

        self.recv_iopub_idle();

        let execution_count = self.recv_shell_execute_reply();
        assert_eq!(execution_count, input.execution_count);

        execution_count
    }

    /// Sends an execute request and handles the standard message flow:
    /// busy -> execute_input -> idle -> execute_reply.
    /// Asserts that the input code matches and returns the execution count.
    #[track_caller]
    pub fn execute_request_invisibly(&self, code: &str) -> u32 {
        self.send_execute_request(code, ExecuteRequestOptions::default());
        self.recv_iopub_busy();

        let input = self.recv_iopub_execute_input();
        assert_eq!(input.code, code);

        self.recv_iopub_idle();

        let execution_count = self.recv_shell_execute_reply();
        assert_eq!(execution_count, input.execution_count);

        execution_count
    }

    /// Sends an execute request that produces an error and handles the standard message flow:
    /// busy -> execute_input -> execute_error -> idle -> execute_reply_exception.
    /// Passes the error message to the callback for custom assertions.
    /// Returns the execution count.
    #[track_caller]
    pub fn execute_request_error<F>(&self, code: &str, error_check: F) -> u32
    where
        F: FnOnce(String),
    {
        self.send_execute_request(code, ExecuteRequestOptions::default());
        self.recv_iopub_busy();

        let input = self.recv_iopub_execute_input();
        assert_eq!(input.code, code);

        let error_msg = self.recv_iopub_execute_error();
        error_check(error_msg);

        self.recv_iopub_idle();

        let execution_count = self.recv_shell_execute_reply_exception();
        assert_eq!(execution_count, input.execution_count);

        execution_count
    }

    /// Send an execute request with tracing
    #[track_caller]
    pub fn send_execute_request_traced(&self, code: &str, options: ExecuteRequestOptions) {
        trace_shell_request("execute_request", Some(code));
        self.send_execute_request(code, options);
    }

    /// Receive shell execute reply with tracing
    #[track_caller]
    pub fn recv_shell_execute_reply_traced(&self) -> u32 {
        let result = self.recv_shell_execute_reply();
        trace_shell_reply("execute_reply", "ok");
        result
    }

    /// Open a UI comm to enable Positron mode (dynamic plots, etc.).
    ///
    /// This sends a `comm_open` for the "ui" target, waits for the kernel
    /// to establish the UI comm channel, and then runs a no-op execute
    /// request to synchronize. After this call,
    /// `should_use_dynamic_plots()` returns true.
    #[track_caller]
    pub fn open_ui_comm(&self) -> String {
        let comm_id = uuid::Uuid::new_v4().to_string();
        self.send_shell(CommOpen {
            comm_id: comm_id.clone(),
            target_name: String::from("positron.ui"),
            data: serde_json::json!({}),
        });

        // The UI comm runs on the R thread via CommHandler. The comm_open
        // blocks Shell while the handler's `handle_open()` runs, so events
        // arrive deterministically within the Busy/Idle window.
        //
        // `handle_open()` calls `refresh()` which sends prompt_state then
        // working_directory. Receive them explicitly here, before enabling
        // auto-buffering for subsequent UI comm events.
        self.recv_iopub_busy();

        let prompt_state = self.recv_iopub_comm_msg();
        assert_eq!(prompt_state.comm_id, comm_id);
        assert_eq!(
            prompt_state.data.get("method").and_then(|v| v.as_str()),
            Some("prompt_state")
        );

        let working_dir = self.recv_iopub_comm_msg();
        assert_eq!(working_dir.comm_id, comm_id);
        assert_eq!(
            working_dir.data.get("method").and_then(|v| v.as_str()),
            Some("working_directory")
        );

        self.recv_iopub_idle();

        // Store the UI comm ID so `recv_iopub_ui_busy()` and
        // `recv_iopub_prompt_state()` can identify UI comm messages.
        // `ignore_ui_busy` is on by default, so UI busy events are
        // auto-skipped. Tests that care (e.g. `ui-prompt-state`) can
        // call `set_ignore_ui_busy(false)` to receive them inline.
        *self.ui_comm_id.borrow_mut() = Some(comm_id.clone());

        comm_id
    }

    /// Send a `did_change_plots_render_settings` event on the UI comm and
    /// wait for the kernel to go idle.
    ///
    /// Panics if the kernel sends anything other than UI comm messages in the
    /// busy/idle window, so a resize that opens or updates a plot comm, or that
    /// writes to a stream, fails the test.
    #[track_caller]
    pub fn send_plot_render_settings(&self, ui_comm_id: &str, width: i64, height: i64) {
        let data = serde_json::json!({
            "method": "did_change_plots_render_settings",
            "params": { "settings": {
                "size": { "width": width, "height": height },
                "pixel_ratio": 2.0,
                "format": "png"
            }}
        });
        self.send_shell_comm_msg(String::from(ui_comm_id), data);
        self.recv_iopub_busy();

        let messages = self.recv_iopub_until_idle();
        for msg in messages {
            match msg {
                Message::CommMsg(ref data) if self.is_ui_comm(&data.content.comm_id) => {},
                other => panic!("Unexpected message while applying render settings: {other:?}"),
            }
        }
    }

    /// Execute `code` with a UI comm open and pass the `text/plain` result to
    /// `result_check`.
    ///
    /// Like [Self::execute_request], but skips UI comm events (such as
    /// `prompt_state`) that the kernel sends between the execute input and
    /// idle while a UI comm is open. Panics on any other message, in particular
    /// a `CommOpen`, so a test cannot open a plot comm without noticing.
    #[track_caller]
    pub fn execute_request_with_ui_comm<F>(&self, code: &str, result_check: F)
    where
        F: FnOnce(String),
    {
        let mut result = None;
        for msg in self.execute_request_collect(code) {
            match msg {
                Message::CommMsg(ref data) if self.is_ui_comm(&data.content.comm_id) => {},
                Message::ExecuteResult(data) if result.is_none() => {
                    let text = match &data.content.data["text/plain"] {
                        serde_json::Value::String(text) => text.clone(),
                        other => panic!("Expected text/plain to be String, got {other:?}"),
                    };
                    result = Some(text);
                },
                other => panic!("Unexpected message while executing `{code}`: {other:?}"),
            }
        }

        let Some(result) = result else {
            panic!("Expected an ExecuteResult while executing `{code}`");
        };
        result_check(result);
    }

    /// Execute `code` with a UI comm open and return its stdout.
    ///
    /// Use this at a browser prompt, where R prints results to stdout instead
    /// of sending an execute result. Skips UI comm events and panics on any
    /// other message.
    #[track_caller]
    pub fn execute_request_with_ui_comm_stdout(&self, code: &str) -> String {
        self.send_execute_request(code, ExecuteRequestOptions::default());
        self.recv_iopub_busy();

        let input = self.recv_iopub_execute_input();
        assert_eq!(input.code, code);

        let messages = self.recv_iopub_until_idle_impl();
        for msg in messages {
            match msg {
                Message::CommMsg(ref data) if self.is_ui_comm(&data.content.comm_id) => {},
                other => panic!("Unexpected message while executing `{code}`: {other:?}"),
            }
        }

        let stdout = self.stream_stdout.borrow().clone();
        self.streams_handled.set(true);
        self.flush_streams_at_boundary();

        let execution_count = self.recv_shell_execute_reply();
        assert_eq!(execution_count, input.execution_count);

        stdout
    }

    /// Execute `code` and return every non-stream IOPub message between the
    /// execute input and idle. Use this to inspect plot comm messages.
    ///
    /// Panics if the code writes to stdout or stderr.
    #[track_caller]
    pub fn execute_request_collect(&self, code: &str) -> Vec<Message> {
        self.send_execute_request(code, ExecuteRequestOptions::default());
        self.recv_iopub_busy();

        let input = self.recv_iopub_execute_input();
        assert_eq!(input.code, code);

        let messages = self.recv_iopub_until_idle();

        let execution_count = self.recv_shell_execute_reply();
        assert_eq!(execution_count, input.execution_count);

        messages
    }

    /// Receive IOPub messages until Idle and return the non-stream ones seen
    /// before it.
    ///
    /// Panics if any stream output was received in that window.
    #[track_caller]
    fn recv_iopub_until_idle(&self) -> Vec<Message> {
        let messages = self.recv_iopub_until_idle_impl();
        self.flush_streams_at_boundary();
        messages
    }

    /// Like [Self::recv_iopub_until_idle], but leaves the stream buffers for
    /// the caller to check and flush.
    fn recv_iopub_until_idle_impl(&self) -> Vec<Message> {
        let mut messages = Vec::new();
        loop {
            let msg = self.recv_iopub_next();
            if let Message::Status(ref data) = msg {
                if data.content.execution_state == amalthea::wire::status::ExecutionState::Idle {
                    break;
                }
            }
            messages.push(msg);
        }
        messages
    }

    /// Receive a UI comm event from IOPub and assert it is a `busy` event
    /// with the expected value.
    #[track_caller]
    pub fn recv_ui_busy(&self, comm_id: &str, expected: bool) {
        let msg = self.recv_iopub_comm_msg();
        assert_eq!(msg.comm_id, comm_id);
        assert_eq!(
            msg.data.get("method").and_then(|v| v.as_str()),
            Some("busy")
        );
        assert_eq!(msg.data["params"]["busy"], expected);
    }

    /// Receive a UI comm event from IOPub and assert it is a `prompt_state`
    /// event. Returns the parsed parameters for further assertions.
    #[track_caller]
    pub fn recv_ui_prompt_state(
        &self,
        comm_id: &str,
    ) -> amalthea::comm::ui_comm::PromptStateParams {
        let msg = self.recv_iopub_comm_msg();
        assert_eq!(msg.comm_id, comm_id);
        assert_eq!(
            msg.data.get("method").and_then(|v| v.as_str()),
            Some("prompt_state")
        );
        serde_json::from_value(msg.data["params"].clone())
            .expect("Failed to parse PromptStateParams")
    }

    /// Source a file that was created with `SourceFile::new()`.
    #[track_caller]
    pub fn source_file(&self, file: &SourceFile) {
        trace_separator(&format!("source({})", file.filename));
        self.send_execute_request(
            &format!("source('{}')", file.path),
            ExecuteRequestOptions::default(),
        );
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();
        // No execute result: source() returns invisibly
        self.recv_iopub_idle();
        self.recv_shell_execute_reply();
    }

    /// Execute code from a file with location information.
    ///
    /// This simulates running code from an editor where the frontend sends
    /// the file URI and position. Breakpoints in the code will be verified
    /// during execution.
    #[track_caller]
    pub fn execute_file(&self, file: &SourceFile) {
        let code = std::fs::read_to_string(&file.path).unwrap();
        self.send_execute_request(&code, ExecuteRequestOptions {
            positron: Some(ExecuteRequestPositron {
                code_location: Some(file.location()),
                ..Default::default()
            }),
            ..Default::default()
        });
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();
        self.recv_iopub_idle();
        self.recv_shell_execute_reply();
    }

    /// Source a file and stop at a breakpoint (set via DAP, not browser() in code).
    ///
    /// Source a file and wait until execution stops at an injected breakpoint.
    ///
    /// Use this when you've set breakpoints via `dap.set_breakpoints()` before sourcing.
    /// The caller must still receive the DAP events (see below) and should call
    /// `recv_shell_execute_reply()` after quitting the debugger.
    ///
    /// Due to the auto-stepping mechanism, hitting an injected breakpoint produces
    /// IOPub messages that may arrive in varying order and batching:
    /// - Stream output with "Called from:" and "debug at" (may be batched or separate)
    /// - start_debug / stop_debug comm messages
    /// - idle status
    ///
    /// **DAP events (caller must receive):**
    /// 1. Stopped (entering .ark_breakpoint)
    /// 2. Continued (auto-step triggered)
    /// 3. Continued (from stop_debug)
    /// 4. Stopped (at actual user expression)
    #[track_caller]
    pub fn source_file_and_hit_breakpoint(&self, file: &SourceFile) {
        trace_separator(&format!("source_and_hit_bp({}) START", file.filename));
        self.send_execute_request(
            &format!("source('{}')", file.path),
            ExecuteRequestOptions::default(),
        );
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();

        // Auto-stepping message flow when hitting an injected breakpoint.
        // Message count varies due to stream batching and timing. We collect
        // messages until we have evidence of all required events.
        self.recv_iopub_breakpoint_hit();
        trace_separator(&format!("source_and_hit_bp({}) END", file.filename));
    }

    /// Receive IOPub messages for a breakpoint hit with auto-stepping.
    ///
    /// Non-stream message sequence: start_debug, idle.
    /// Note: "Called from:" and "debug at" messages are filtered from console output.
    #[track_caller]
    pub fn recv_iopub_breakpoint_hit(&self) {
        trace_separator("recv_iopub_breakpoint_hit START");
        self.recv_iopub_start_debug();
        // "Called from:" and "debug at" are filtered from console output, drain any other streams
        self.drain_streams();
        self.recv_iopub_idle();
        trace_separator("recv_iopub_breakpoint_hit END");
    }

    /// Source a file that was created with `SourceFile::new()`.
    ///
    /// The code must contain `browser()` or a breakpoint to enter debug mode.
    /// The caller must still receive the DAP `Stopped` event.
    ///
    /// Non-stream message sequence: busy, execute_input, start_debug, idle, shell_reply.
    /// Note: "Called from:" is filtered from console output.
    #[track_caller]
    pub fn source_debug_file(&self, file: &SourceFile) {
        trace_separator(&format!("source_debug({})", file.filename));
        self.send_execute_request(
            &format!("source('{}')", file.path),
            ExecuteRequestOptions::default(),
        );
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();
        self.recv_iopub_start_debug();
        // "Called from:" is filtered from console output, drain any other streams
        self.drain_streams();
        self.recv_iopub_idle();
        self.recv_shell_execute_reply();
    }

    /// Source a file containing code that enters debug mode (e.g., via `browser()`).
    ///
    /// Returns a `SourceFile` containing the temp file (which must be kept alive)
    /// and the filename for use in assertions.
    ///
    /// The caller must still receive the DAP `Stopped` event.
    #[track_caller]
    pub fn send_source(&self, code: &str) -> SourceFile {
        let line_count = code.lines().count() as u32;
        let mut file = NamedTempFile::new().unwrap();
        write!(file, "{code}").unwrap();

        // Use forward slashes for R compatibility on Windows (backslashes would be
        // interpreted as escape sequences in R strings)
        let path = file.path().to_string_lossy().replace('\\', "/");

        // R side `path_to_file_uri()` applies `normalizePath()`, which resolves
        // symlinks (e.g. macOS `/var/...` -> `/private/var/...`). To match that
        // in tests, we also canonicalize here.
        let canonical = file.path().canonicalize().unwrap();
        let uri_id = FilePath::from_path_buf(canonical.clone())
            .unwrap()
            .to_string();
        let filename = file
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        self.send_execute_request(
            &format!("source('{path}')"),
            ExecuteRequestOptions::default(),
        );
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();

        self.recv_iopub_start_debug();
        // "Called from:" is filtered from console output, drain any other streams
        self.drain_streams();
        self.recv_iopub_idle();
        self.recv_shell_execute_reply();

        SourceFile {
            file,
            path,
            filename,
            uri_id,
            line_count,
        }
    }

    /// Execute `browser()` and receive all expected messages.
    /// Note: "Called from:" is filtered from console output, so there's no execute_result.
    #[track_caller]
    pub fn debug_send_browser(&self) -> u32 {
        self.send_execute_request("browser()", ExecuteRequestOptions::default());
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();
        self.recv_iopub_start_debug();
        // "Called from:" is filtered from console output
        self.drain_streams();
        self.recv_iopub_idle();
        self.recv_shell_execute_reply()
    }

    /// Execute `Q` to quit the browser and receive all expected messages.
    #[track_caller]
    pub fn debug_send_quit(&self) -> u32 {
        trace_separator("debug_send_quit START");
        self.send_execute_request("Q", ExecuteRequestOptions::default());
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();
        self.recv_iopub_stop_debug();
        self.recv_iopub_idle();
        let result = self.recv_shell_execute_reply();
        trace_separator("debug_send_quit END");
        result
    }

    /// Execute `c` (continue) to next browser() breakpoint in a sourced file.
    ///
    /// When continuing from one browser() to another, R outputs "Called from:"
    /// instead of "debug at", so this needs a different message pattern.
    ///
    /// Non-stream message sequence: busy, execute_input, stop_debug, start_debug, idle, shell_reply.
    /// Note: "Called from:" is filtered from console output.
    #[track_caller]
    pub fn debug_send_continue_to_breakpoint(&self) -> u32 {
        self.send_execute_request("c", ExecuteRequestOptions::default());
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();
        self.recv_iopub_stop_debug();
        self.recv_iopub_start_debug();
        // "Called from:" is filtered from console output, drain any other streams
        self.drain_streams();
        self.recv_iopub_idle();
        self.recv_shell_execute_reply()
    }

    /// Execute an expression while in debug mode and receive all expected messages.
    ///
    /// This is for evaluating expressions that don't advance the debugger (e.g., `1`, `x`).
    /// The caller must still receive the DAP `Invalidated` event to refresh variables.
    ///
    /// Transient evals skip the stop_debug/start_debug cycle to preserve frame selection
    /// and keep frame IDs valid. The message sequence is (in order):
    /// 1. execute_result (the evaluated expression result)
    /// 2. idle
    #[track_caller]
    pub fn debug_send_expr(&self, expr: &str) -> u32 {
        self.send_execute_request(expr, ExecuteRequestOptions::default());
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();
        self.recv_iopub_execute_result();
        self.recv_iopub_idle();
        self.recv_shell_execute_reply()
    }

    /// Execute an expression that causes an error while in debug mode.
    ///
    /// Unlike stepping to an error (which exits debug), evaluating an error
    /// from the console should keep us in debug mode.
    /// The caller must still receive the DAP `Invalidated` event to refresh variables.
    ///
    /// The `error_contains` parameter specifies what substring to expect in the error.
    #[track_caller]
    pub fn debug_send_error_expr(&self, expr: &str, error_contains: &str) -> u32 {
        self.send_execute_request(expr, ExecuteRequestOptions::default());
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();
        let evalue = self.recv_iopub_execute_error();
        assert!(
            evalue.contains(error_contains),
            "Expected error containing {error_contains:?}, got: {evalue:?}"
        );
        self.recv_iopub_idle();
        self.recv_shell_execute_reply_exception()
    }

    /// Execute a step command in a sourced file context.
    ///
    /// In sourced files with srcrefs, stepping produces additional messages compared
    /// to virtual document context: a `stop_debug` comm (debug session ends briefly).
    ///
    /// The caller must still consume DAP events (recv_continued, recv_stopped).
    #[track_caller]
    pub fn debug_send_step_command(&self, cmd: &str) -> u32 {
        trace_separator(&format!("debug_step({})", cmd));
        self.send_execute_request(cmd, ExecuteRequestOptions::default());
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();
        self.recv_iopub_stop_debug();
        self.recv_iopub_start_debug();
        // "debug at" is filtered from console output, drain any other streams
        // (e.g., function return values) that we don't need to assert on
        self.drain_streams();
        self.recv_iopub_idle();
        self.recv_shell_execute_reply()
    }

    /// Execute a step command in a virtual document debug context.
    ///
    /// Unlike `debug_send_step_command` (which expects "debug at" stream output for
    /// file-backed sources), this handles the vdoc case where stepping doesn't
    /// produce "debug at" output.
    ///
    /// The caller must still consume DAP events (recv_continued, recv_stopped).
    #[track_caller]
    pub fn debug_send_vdoc_step_command(&self, cmd: &str) -> u32 {
        self.send_execute_request(cmd, ExecuteRequestOptions::default());
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();
        self.recv_iopub_stop_debug();
        self.recv_iopub_start_debug();
        self.drain_streams();
        self.recv_iopub_idle();
        self.recv_shell_execute_reply()
    }

    /// Execute code that enters a `debugonce()` function.
    ///
    /// This handles the transition from the current debug context into a function
    /// marked with `debugonce()`.
    ///
    /// The caller must still consume DAP events (recv_continued, recv_stopped).
    #[track_caller]
    pub fn debug_enter_debugonce(&self, code: &str) -> u32 {
        self.send_execute_request(code, ExecuteRequestOptions::default());
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();
        if self.in_debug() {
            self.recv_iopub_stop_debug();
        }
        self.assert_stream_stdout_contains("debugging in:");
        self.recv_iopub_start_debug();
        self.recv_iopub_idle();
        self.recv_shell_execute_reply()
    }

    /// Step out of a vdoc function, returning to the parent debug context.
    ///
    /// When stepping out of a function, the return value appears as an `execute_result`.
    /// The caller must still consume DAP events (recv_continued, recv_stopped).
    #[track_caller]
    pub fn debug_send_vdoc_step_out(&self, cmd: &str) -> u32 {
        self.send_execute_request(cmd, ExecuteRequestOptions::default());
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();
        self.recv_iopub_stop_debug();
        self.recv_iopub_start_debug();
        self.recv_iopub_execute_result();
        self.drain_streams();
        self.recv_iopub_idle();
        self.recv_shell_execute_reply()
    }

    /// Finish execution of the current debug function when there is no parent
    /// debug context (i.e. debugonce was entered from top level, not from a browser).
    ///
    /// Unlike `debug_send_vdoc_step_out`, this does not expect a `start_debug`
    /// after `stop_debug`, since there is no parent debug session to return to.
    ///
    /// The caller must still consume the DAP `Continued` event (no `Stopped`).
    #[track_caller]
    pub fn debug_finish(&self, cmd: &str) -> u32 {
        self.send_execute_request(cmd, ExecuteRequestOptions::default());
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();
        self.recv_iopub_stop_debug();
        self.recv_iopub_execute_result();
        self.drain_streams();
        self.recv_iopub_idle();
        self.recv_shell_execute_reply()
    }

    /// Get the content of a virtual document by its URI.
    ///
    /// This queries the kernel's virtual document storage via an R function call.
    /// Returns `None` if the document is not found (or has empty content).
    ///
    /// Note: In debug mode, transient evals don't produce stop_debug/start_debug
    /// messages. The caller must receive the DAP `Invalidated` event separately.
    #[track_caller]
    pub fn get_virtual_document(&self, uri: &str) -> Option<String> {
        // Use cat() which handles NULL gracefully (outputs nothing)
        let code = format!(
            "cat(.ps.internal(.ps.Call(\"ps_get_virtual_document\", \"{}\")), sep = \"\\n\")",
            uri
        );
        self.send_execute_request(&code, ExecuteRequestOptions::default());
        self.recv_iopub_busy();
        self.recv_iopub_execute_input();

        // Wait for execution to complete. IOPub flushes streams before sending
        // Idle, so by collecting streams at Idle we ensure the output has arrived.
        let streams = self.recv_iopub_idle_and_flush();
        self.recv_shell_execute_reply();

        let content = streams.stdout();
        let content = content.trim_end();
        if content.is_empty() {
            None
        } else {
            Some(content.to_string())
        }
    }

    pub fn is_installed(&self, package: &str) -> bool {
        let code = format!(".ps.is_installed('{package}')");
        self.send_execute_request(&code, ExecuteRequestOptions::default());
        self.recv_iopub_busy();

        let input = self.recv_iopub_execute_input();
        assert_eq!(input.code, code);

        let result = self.recv_iopub_execute_result();

        let out = if result == "[1] TRUE" {
            true
        } else if result == "[1] FALSE" {
            false
        } else {
            panic!("Expected `TRUE` or `FALSE`, got '{result}'.");
        };

        self.recv_iopub_idle();

        assert_eq!(self.recv_shell_execute_reply(), input.execution_count);

        out
    }

    /// Receive IOPub messages produced by multiple threads racing on the
    /// IOPub channel. Each inner slice is an ordered sequence of expected
    /// messages from one thread. Messages from different sequences may
    /// interleave freely, but within each sequence the order is strict.
    ///
    /// Returns the collected messages in the order they were received.
    ///
    /// Streams and variables comm messages are auto-buffered (same as
    /// `recv_iopub_next`). Stream buffers are cleared at the end without
    /// requiring explicit assertions, since the interleaved window typically
    /// spans multiple busy/idle cycles.
    #[track_caller]
    pub fn recv_iopub_interleaved(&self, sequences: &[&[IopubExpectation]]) -> Vec<Message> {
        let mut cursors: Vec<usize> = vec![0; sequences.len()];
        let mut collected: Vec<Message> = Vec::new();

        let total_expected: usize = sequences.iter().map(|s| s.len()).sum();

        while collected.len() < total_expected {
            let pending = self.pending_iopub_messages.borrow_mut().pop_front();
            let msg = match pending.or_else(|| self.recv_iopub_with_timeout(RECV_TIMEOUT)) {
                Some(msg) => msg,
                None => {
                    let mut status = String::new();
                    for (i, seq) in sequences.iter().enumerate() {
                        let cursor = cursors[i];
                        if cursor < seq.len() {
                            status.push_str(&format!(
                                "\n  sequence {i}: waiting for {:?} ({cursor}/{})",
                                seq[cursor],
                                seq.len()
                            ));
                        } else {
                            status.push_str(&format!(
                                "\n  sequence {i}: complete ({}/{})",
                                seq.len(),
                                seq.len()
                            ));
                        }
                    }
                    panic!(
                        "recv_iopub_interleaved: timed out after receiving {}/{total_expected} messages{status}",
                        collected.len()
                    );
                },
            };

            if self.try_buffer_msg(&msg) {
                continue;
            }

            trace_iopub_msg(&msg);

            let mut matched = false;
            for (i, seq) in sequences.iter().enumerate() {
                let cursor = cursors[i];
                if cursor < seq.len() && matches_expectation(&msg, &seq[cursor]) {
                    cursors[i] += 1;
                    matched = true;
                    break;
                }
            }

            if !matched {
                let mut status = String::new();
                for (i, seq) in sequences.iter().enumerate() {
                    let cursor = cursors[i];
                    if cursor < seq.len() {
                        status.push_str(&format!(
                            "\n  sequence {i}: expecting {:?} ({cursor}/{})",
                            seq[cursor],
                            seq.len()
                        ));
                    } else {
                        status.push_str(&format!(
                            "\n  sequence {i}: complete ({}/{})",
                            seq.len(),
                            seq.len()
                        ));
                    }
                }
                panic!(
                    "recv_iopub_interleaved: unexpected message: {msg:?}\nSequence state:{status}"
                );
            }

            collected.push(msg);
        }

        self.flush_streams_at_boundary();

        collected
    }
}

/// Result of sourcing a file via `send_source()`.
///
/// The temp file is kept alive as long as this struct exists.
pub struct SourceFile {
    file: NamedTempFile,
    pub path: String,
    pub filename: String,
    pub uri_id: String,
    line_count: u32,
}

impl SourceFile {
    /// Create a temp file with the given code without sourcing it.
    ///
    /// Use this when you need to set breakpoints before sourcing.
    /// After setting breakpoints, call `frontend.source_file()` to run the file.
    pub fn new(code: &str) -> Self {
        // Count lines for the location range
        let line_count = code.lines().count() as u32;
        let mut file = NamedTempFile::new().unwrap();
        write!(file, "{code}").unwrap();

        // Use forward slashes for R compatibility on Windows (backslashes would be
        // interpreted as escape sequences in R strings)
        let path = file.path().to_string_lossy().replace('\\', "/");

        // R side `path_to_file_uri()` applies `normalizePath()`, which resolves
        // symlinks (e.g. macOS `/var/...` -> `/private/var/...`). To match that
        // in tests, we also canonicalize here.
        let canonical = file.path().canonicalize().unwrap();
        let file_path = FilePath::from_path_buf(canonical.clone()).unwrap();
        let uri_id = file_path.to_string();

        // Extract file name
        let filename = file
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        Self {
            file,
            path,
            filename,
            uri_id,
            line_count,
        }
    }

    /// Get a `JupyterPositronLocation` pointing to this file.
    ///
    /// Uses the raw (non-canonical) path to simulate what Positron sends.
    pub fn location(&self) -> JupyterPositronLocation {
        let uri = Url::from_file_path(&self.path).unwrap();
        JupyterPositronLocation {
            uri: uri.to_string(),
            range: JupyterPositronRange {
                start: JupyterPositronPosition {
                    line: 0,
                    character: 0,
                },
                end: JupyterPositronPosition {
                    line: self.line_count,
                    character: 0,
                },
            },
        }
    }

    /// Rewrite the file with new content.
    ///
    /// Use this for tests that need to modify the file after creation
    /// (e.g., testing hash change detection).
    pub fn rewrite(&mut self, code: &str) {
        self.file.rewind().unwrap();
        self.file.as_file_mut().set_len(0).unwrap();

        write!(self.file, "{code}").unwrap();

        self.file.flush().unwrap();
        self.line_count = code.lines().count() as u32;
    }
}
impl DummyArkFrontend {
    fn get_frontend() -> &'static Arc<Mutex<DummyFrontend>> {
        // These are the hard-coded defaults. Call `init()` explicitly to
        // override.
        let options = DummyArkFrontendOptions::default();
        FRONTEND.get_or_init(|| Arc::new(Mutex::new(DummyArkFrontend::init(options))))
    }

    fn init(options: DummyArkFrontendOptions) -> DummyFrontend {
        if FRONTEND.get().is_some() {
            panic!("Can't spawn Ark more than once");
        }

        // We don't want cli to try and restore the cursor, it breaks our tests
        // by adding unecessary ANSI escapes. We don't need this in Positron because
        // cli also checks `isatty(stdout())`, which is false in Positron because
        // we redirect stdout.
        // https://github.com/r-lib/cli/blob/1220ed092c03e167ff0062e9839c81d7258a4600/R/onload.R#L33-L40
        unsafe { std::env::set_var("R_CLI_HIDE_CURSOR", "false") };

        // On Linux, register an exit handler that calls `_exit()` to skip
        // library fini sections (`.fini_array` destructors). libgomp's
        // `.fini_array` destructor can trigger a re-initialization crash on
        // Ubuntu CI runners:
        //
        // ```
        // test test_dap_reconnect_basic ... ok
        // test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
        // dap_breakpoints_reconnect-abc123: ../../../src/libgomp/oacc-init.c:84:
        //   goacc_register: Assertion `!dispatchers[disp->type]' failed.
        // (test aborted with signal 6: SIGABRT)
        // ```
        //
        // In glibc, `_dl_fini()` (which runs `.fini_array` destructors for all
        // loaded shared objects) is itself an atexit handler, registered by the
        // dynamic linker at process startup. Since exit handlers run LIFO and
        // `_dl_fini` is registered before any user code, it executes after all
        // user-registered handlers. Our handler, registered here during test
        // init, executes before `_dl_fini` and calls `_exit()` to terminate
        // the process, preventing `_dl_fini` from ever running. Registering
        // early also means handlers registered later (by R, Rust runtime, etc.)
        // execute before ours, so normal cleanup still happens.
        //
        // From exit(3): "If one of these functions [from atexit] does not
        // return (e.g., it calls _exit(2)), then none of the remaining
        // functions is called, and further exit processing [...] is abandoned."
        //
        // We register with glibc's `on_exit()` rather than `atexit()` because
        // its handler receives the status passed to `exit()`, which we must
        // forward to `_exit()`. libtest exits with a non-zero status when a
        // test fails, and exiting with a hard-coded `0` would make nextest
        // report the failing test as passing. `on_exit()` and `atexit()`
        // handlers share the same LIFO list, so the ordering above still
        // holds. The `libc` crate doesn't bind `on_exit()`, so we declare it.
        #[cfg(target_os = "linux")]
        unsafe {
            unsafe extern "C" {
                fn on_exit(
                    function: extern "C" fn(libc::c_int, *mut libc::c_void),
                    arg: *mut libc::c_void,
                ) -> libc::c_int;
            }
            extern "C" fn skip_fini(status: libc::c_int, _arg: *mut libc::c_void) {
                unsafe { libc::_exit(status) };
            }
            on_exit(skip_fini, std::ptr::null_mut());
        }

        let connection = DummyConnection::new();
        let (connection_file, registration_file) = connection.get_connection_files();

        let mut r_args = vec![];

        // We aren't animals!
        r_args.push(String::from("--no-save"));
        r_args.push(String::from("--no-restore"));

        if options.interactive {
            r_args.push(String::from("--interactive"));
        }
        if !options.site_r_profile {
            r_args.push(String::from("--no-site-file"));
        }
        if !options.user_r_profile {
            r_args.push(String::from("--no-init-file"));
        }
        if !options.r_environ {
            r_args.push(String::from("--no-environ"));
        }

        // Start the kernel and REPL in a background thread, does not return and is never joined.
        // Must run `start_kernel()` in a background thread because it blocks until it receives
        // a `HandshakeReply`, which we send from `from_connection()` below.
        //
        // R runs on this thread, so give it the 8 MiB stack that the main
        // thread gets in production, rather than Rust's 2 MiB default.
        stdext::spawn_with_stack_size!("dummy_kernel", 8 * 1024 * 1024, move || {
            ark::start::start_kernel(
                connection_file,
                Some(registration_file),
                r_args,
                options.startup_file,
                options.session_mode,
                options.capture_streams,
                options.default_repos,
                options.global_options,
            );
        });

        DummyFrontend::from_connection(connection)
    }
}

// Check that we haven't left crumbs behind.
//
// Certain messages are allowed to remain because they can arrive asynchronously:
// - Stream messages: can interleave with other operations due to batching.
// - CommMsg with method "execute": `DapClient::drop()` calls `disconnect()` which
//   sends a Disconnect request. If ark is still debugging, `handle_disconnect()`
//   sends an `execute Q` comm message to quit the browser. Since `DapClient` is
//   dropped before `DummyArkFrontend` (reverse declaration order), this message
//   can arrive here after the test has otherwise completed cleanly.
impl Drop for DummyArkFrontend {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }

        // Drain any straggler streams
        let drained = self.drain_streams_internal();
        let has_streams = !drained.stdout().is_empty() || !drained.stderr().is_empty();

        // Fail if streams were received but no stream assertions were made
        if has_streams && !self.streams_handled.get() {
            panic!(
                "Test received stream output but made no stream assertions.\n\
                 stdout: {:?}\n\
                 stderr: {:?}",
                drained.stdout(),
                drained.stderr()
            );
        }

        // Fail if variables events were buffered but never consumed
        let buffered_variables = self.variables_events.borrow();
        if !buffered_variables.is_empty() {
            panic!(
                "Test has {} unconsumed variables event(s): {:?}",
                buffered_variables.len(),
                *buffered_variables
            );
        }
        drop(buffered_variables);

        // Helper to check if a message is exempt from "unexpected message" check
        let is_exempt = |msg: &Message| -> bool {
            match msg {
                Message::Stream(_) => true,
                Message::CommMsg(comm) => {
                    comm.content.data.get("method").and_then(|v| v.as_str()) == Some("execute") &&
                        comm.content
                            .data
                            .get("params")
                            .and_then(|p| p.get("command"))
                            .and_then(|c| c.as_str()) ==
                            Some("Q")
                },
                _ => false,
            }
        };

        // Drain any pending IOPub messages (including those in our put-back queue)
        let mut unexpected_messages: Vec<Message> = self
            .pending_iopub_messages
            .borrow_mut()
            .drain(..)
            .filter(|msg| !is_exempt(msg))
            .collect();

        while self.iopub_socket.has_incoming_data().unwrap() {
            let msg = Message::read_from_socket(&self.iopub_socket).unwrap();
            if !is_exempt(&msg) {
                unexpected_messages.push(msg);
            }
        }

        // Fail if any unexpected IOPub messages were left behind
        if !unexpected_messages.is_empty() {
            panic!(
                "IOPub socket has {} unexpected message(s) on exit:\n{:#?}",
                unexpected_messages.len(),
                unexpected_messages
            );
        }

        // Check other sockets strictly (no leniency for non-IOPub)
        let mut shell_messages: Vec<Message> = Vec::new();
        let mut stdin_messages: Vec<Message> = Vec::new();

        while self.shell_socket.has_incoming_data().unwrap() {
            if let Ok(msg) = Message::read_from_socket(&self.shell_socket) {
                shell_messages.push(msg);
            }
        }
        while self.stdin_socket.has_incoming_data().unwrap() {
            if let Ok(msg) = Message::read_from_socket(&self.stdin_socket) {
                stdin_messages.push(msg);
            }
        }

        if !shell_messages.is_empty() || !stdin_messages.is_empty() {
            panic!(
                "Non-IOPub sockets have unexpected messages on exit:\n\
                 Shell: {:#?}\n\
                 StdIn: {:#?}",
                shell_messages, stdin_messages
            );
        }
    }
}

// Allow method calls to be forwarded to inner type
impl Deref for DummyArkFrontend {
    type Target = DummyFrontend;

    fn deref(&self) -> &Self::Target {
        Deref::deref(&self.guard)
    }
}

impl DerefMut for DummyArkFrontend {
    fn deref_mut(&mut self) -> &mut Self::Target {
        DerefMut::deref_mut(&mut self.guard)
    }
}

impl DummyArkFrontendNotebook {
    /// Lock a notebook frontend.
    ///
    /// NOTE: Only one `DummyArkFrontend` variant should call `lock()` within
    /// a given process.
    pub fn lock() -> Self {
        Self::init();

        Self {
            inner: DummyArkFrontend::lock(),
        }
    }

    /// Initialize with Notebook session mode
    fn init() {
        let options = DummyArkFrontendOptions {
            session_mode: SessionMode::Notebook,
            ..Default::default()
        };
        FRONTEND.get_or_init(|| Arc::new(Mutex::new(DummyArkFrontend::init(options))));
    }
}

// Allow method calls to be forwarded to inner type
impl Deref for DummyArkFrontendNotebook {
    type Target = DummyArkFrontend;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for DummyArkFrontendNotebook {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

/// Wrapper around `DummyArkFrontend` that uses `SessionMode::Notebook` and
/// sets the `POSITRON` env var to simulate running inside Positron.
pub struct DummyArkPositronNotebook {
    inner: DummyArkFrontend,
}

impl DummyArkPositronNotebook {
    /// Lock a Positron notebook frontend.
    ///
    /// NOTE: Only one `DummyArkFrontend` variant should call `lock()` within
    /// a given process.
    pub fn lock() -> Self {
        Self::init();

        Self {
            inner: DummyArkFrontend::lock(),
        }
    }

    /// Initialize with Notebook session mode and `POSITRON=1`
    fn init() {
        unsafe { std::env::set_var("POSITRON", "1") };

        let options = DummyArkFrontendOptions {
            session_mode: SessionMode::Notebook,
            ..Default::default()
        };
        FRONTEND.get_or_init(|| Arc::new(Mutex::new(DummyArkFrontend::init(options))));
    }
}

// Allow method calls to be forwarded to inner type
impl Deref for DummyArkPositronNotebook {
    type Target = DummyArkFrontend;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for DummyArkPositronNotebook {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl DummyArkFrontendDefaultRepos {
    /// Lock a frontend with a default repos setting.
    ///
    /// NOTE: `startup_file` is required because you typically want
    /// to force `options(repos =)` to a fixed value for testing, regardless
    /// of what the caller's default `repos` are set as (i.e. rig typically
    /// sets it to a non-`@CRAN@` value).
    ///
    /// NOTE: Only one `DummyArkFrontend` variant should call `lock()` within
    /// a given process.
    pub fn lock(default_repos: DefaultRepos, startup_file: String) -> Self {
        Self::init(default_repos, startup_file);

        Self {
            inner: DummyArkFrontend::lock(),
        }
    }

    /// Initialize with given default repos
    fn init(default_repos: DefaultRepos, startup_file: String) {
        let options = DummyArkFrontendOptions {
            default_repos,
            startup_file: Some(startup_file),
            ..Default::default()
        };

        FRONTEND.get_or_init(|| Arc::new(Mutex::new(DummyArkFrontend::init(options))));
    }
}

// Allow method calls to be forwarded to inner type
impl Deref for DummyArkFrontendDefaultRepos {
    type Target = DummyArkFrontend;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl DummyArkFrontendGlobalOptions {
    /// Lock a frontend that starts R with the given `--global-options`.
    ///
    /// NOTE: Like `DummyArkFrontendRprofile`, this can only be called once per
    /// process, and only one `DummyArkFrontend` variant should call `lock()`
    /// within a given process.
    pub fn lock(global_options: Vec<(String, Value)>) -> Self {
        Self::init(global_options);

        Self {
            inner: DummyArkFrontend::lock(),
        }
    }

    fn init(global_options: Vec<(String, Value)>) {
        let options = DummyArkFrontendOptions {
            user_r_profile: true,
            global_options,
            ..Default::default()
        };

        FRONTEND.get_or_init(|| Arc::new(Mutex::new(DummyArkFrontend::init(options))));
    }
}

// Allow method calls to be forwarded to inner type
impl Deref for DummyArkFrontendGlobalOptions {
    type Target = DummyArkFrontend;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for DummyArkFrontendGlobalOptions {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl DummyArkFrontendRprofile {
    /// Lock a frontend that supports `.Rprofile`s.
    ///
    /// NOTE: This variant can only be called exactly once per process,
    /// because you can only load an `.Rprofile` one time. Additionally,
    /// only one `DummyArkFrontend` variant should call `lock()` within
    /// a given process. Practically, this ends up meaning you can only
    /// have 1 test block per integration test that uses a
    /// `DummyArkFrontendRprofile`.
    pub fn lock() -> Self {
        Self::init();

        Self {
            inner: DummyArkFrontend::lock(),
        }
    }

    /// Initialize with user level `.Rprofile` enabled
    fn init() {
        let options = DummyArkFrontendOptions {
            user_r_profile: true,
            ..Default::default()
        };
        let status = FRONTEND.set(Arc::new(Mutex::new(DummyArkFrontend::init(options))));

        if status.is_err() {
            panic!("You can only call `DummyArkFrontendRprofile::lock()` once per process.");
        }

        FRONTEND.get().unwrap();
    }
}

// Allow method calls to be forwarded to inner type
impl Deref for DummyArkFrontendRprofile {
    type Target = DummyArkFrontend;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for DummyArkFrontendRprofile {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

/// Wrapper around `DummyArkFrontend` with fd-level stream capture enabled.
///
/// This enables the `StreamCapture` thread that redirects the process's
/// stdout/stderr file descriptors into pipes, capturing output from child
/// processes (e.g. `system()` calls) that write directly to the inherited fds.
///
/// Because the redirect affects the global file descriptors, panic messages
/// and test framework output will also be captured and won't be visible in
/// test runner output.
#[cfg(unix)]
pub struct DummyArkFrontendStreamCapture {
    inner: DummyArkFrontend,
}

#[cfg(unix)]
impl DummyArkFrontendStreamCapture {
    /// NOTE: Only one `DummyArkFrontend` variant should call `lock()` within
    /// a given process.
    pub fn lock() -> Self {
        Self::init();

        Self {
            inner: DummyArkFrontend::lock(),
        }
    }

    fn init() {
        let options = DummyArkFrontendOptions {
            capture_streams: true,
            ..Default::default()
        };
        FRONTEND.get_or_init(|| Arc::new(Mutex::new(DummyArkFrontend::init(options))));
    }
}

#[cfg(unix)]
impl Deref for DummyArkFrontendStreamCapture {
    type Target = DummyArkFrontend;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[cfg(unix)]
impl DerefMut for DummyArkFrontendStreamCapture {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl Default for DummyArkFrontendOptions {
    fn default() -> Self {
        Self {
            interactive: true,
            site_r_profile: false,
            user_r_profile: false,
            r_environ: false,
            capture_streams: false,
            session_mode: SessionMode::Console,
            default_repos: DefaultRepos::Auto,
            startup_file: None,
            global_options: Vec::new(),
        }
    }
}
