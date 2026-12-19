//
// console_repl.rs
//
// Copyright (C) 2023-2026 Posit Software, PBC. All rights reserved.
//
//

//! REPL implementation for the R console.
//!
//! This module contains `impl Console` with methods and functions related to
//! ReadConsole, WriteConsole, and R frontend callbacks.

use std::path::Path;
use std::rc::Rc;

use stdext::DebugRefCell;

use super::*;
use crate::dap::dap_notebook;
use crate::data_explorer::r_data_explorer::POSITRON_DATA_EXPLORER_MIME;
use crate::global_options::apply_global_options;
use crate::object_explorer::r_object_explorer::inline_explorer_title;
use crate::object_explorer::r_object_explorer::POSITRON_OBJECT_EXPLORER_MIME;
use crate::panic;
use crate::panic::Recovery;
use crate::r_task::QueuedRTask;
use crate::r_task::RTask;
use crate::r_task::TRY_TASKS;
use crate::request::DebugRequest;

static RE_DEBUG_PROMPT: Lazy<Regex> = Lazy::new(|| Regex::new(r"Browse\[\d+\]").unwrap());

/// All debug commands as documented in `?browser`
const DEBUG_COMMANDS: &[&str] = &["c", "cont", "f", "help", "n", "s", "where", "r", "Q"];

// Debug commands that exit the current browser: `n`, `f`, `c`, `cont` continue
// execution past the current prompt, `Q` exits all nested browsers entirely.
// These are not transient evals: they represent deliberate debugger navigation.
const DEBUG_COMMANDS_CONTINUE: &[&str] = &["n", "f", "c", "cont", "Q"];

/// Used to wait for complete R startup in `Console::wait_initialized()` or
/// check for it in `Console::is_initialized()`.
///
/// We use the `once_cell` crate for init synchronisation because the stdlib
/// equivalent `std::sync::Once` does not have a `wait()` method.
static R_INIT: once_cell::sync::OnceCell<()> = once_cell::sync::OnceCell::new();

/// An enum representing the different modes in which the R session can run.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum SessionMode {
    /// A session with an interactive console (REPL), such as in Positron.
    Console,

    /// A session in a Jupyter or Jupyter-like notebook.
    Notebook,

    /// A background session, typically not connected to any UI.
    Background,
}

/// Notifications from other components (e.g., LSP) to the Console
#[derive(Debug)]
pub(crate) enum ConsoleNotification {
    /// Notification that a document has changed, requiring breakpoint invalidation.
    DidChangeDocument(FilePath),
}

/// Stack of pending inputs
pub(super) struct PendingInputs {
    /// EXPRSXP vector of parsed expressions
    exprs: RObject,
    /// List of srcrefs if any, the same length as `exprs`
    srcrefs: Option<RObject>,
    /// Length of `exprs` and `srcrefs`
    len: isize,
    /// Index into the stack
    index: isize,
}

enum ParseResult<T> {
    Success(Option<T>),
    SyntaxError(String),
}

impl PendingInputs {
    fn read(
        code: &str,
        location: Option<CodeLocation>,
        breakpoints: Option<&mut [Breakpoint]>,
        notebook_cell: bool,
    ) -> anyhow::Result<ParseResult<PendingInputs>> {
        let input = if let Some(location) = location {
            // Annotate the code with breakpoint calls and `#line` directives. A
            // notebook cell with breakpoints needs special treatment: it is
            // evaluated as top-level input, where R can't stop at top-level
            // breakpoints (it only steps statement-by-statement within a single
            // braced evaluation). So we brace-wrap and instrument the whole cell
            // as one `{ ... }` block, which lets top-level breakpoints fire. This
            // mirrors how `source()` enables top-level breakpoints. Cells without
            // breakpoints fall through to the usual top-level input annotation.
            let annotated = match breakpoints {
                Some(breakpoints) if notebook_cell && !breakpoints.is_empty() => {
                    annotate_notebook(code, &location.uri, breakpoints).or_else(|err| {
                        // Fall back to plain annotation so the user still gets the
                        // normal R error for their code.
                        log::warn!(
                            "Notebook cell annotation failed, falling back to plain parse: {err:?}"
                        );
                        annotate_input(code, location, None)
                    })
                },
                breakpoints => annotate_input(code, location, breakpoints),
            };

            match annotated {
                Ok(annotated_code) => {
                    log::trace!("Annotated code: \n```\n{annotated_code}\n```");
                    harp::ParseInput::SrcFile(&SrcFile::new_virtual_empty_filename(
                        annotated_code.into(),
                    ))
                },
                Err(err) => {
                    log::warn!("{err:?}");
                    harp::ParseInput::Text(code)
                },
            }
        } else if harp::get_option_bool("keep.source") {
            harp::ParseInput::SrcFile(&SrcFile::new_virtual_empty_filename(code.into()))
        } else {
            harp::ParseInput::Text(code)
        };

        Self::from_parse_input(input)
    }

    /// Parse a prepared [`harp::ParseInput`] into pending expressions.
    fn from_parse_input(input: harp::ParseInput) -> anyhow::Result<ParseResult<PendingInputs>> {
        let status = match harp::parse_status(&input) {
            Err(err) => {
                // Failed to even attempt to parse the input, something is seriously wrong
                return Ok(ParseResult::SyntaxError(format!("{err}")));
            },
            Ok(status) => status,
        };

        // - Incomplete inputs put R into a state where it expects more input that will never come, so we
        //   immediately reject them. Positron should never send us these, but Jupyter Notebooks may.
        // - Complete statements are obviously fine.
        // - Syntax errors will get bubbled up as R errors via an `ConsoleResult::Error`.
        let exprs = match status {
            harp::ParseResult::Complete(exprs) => exprs,
            harp::ParseResult::Incomplete => {
                return Ok(ParseResult::SyntaxError(
                    "Can't parse incomplete input".to_string(),
                ));
            },
            harp::ParseResult::SyntaxError { message, .. } => {
                return Ok(ParseResult::SyntaxError(format!("Syntax error: {message}")));
            },
        };

        let srcrefs = get_srcref_list(exprs.sexp);

        let len = exprs.length();
        let index = 0;

        if len == 0 {
            return Ok(ParseResult::Success(None));
        }

        Ok(ParseResult::Success(Some(Self {
            exprs,
            srcrefs,
            len,
            index,
        })))
    }

    fn is_empty(&self) -> bool {
        self.index >= self.len
    }

    fn pop(&mut self) -> Option<PendingInput> {
        if self.is_empty() {
            return None;
        }

        let expr = RObject::new(harp::list_get(self.exprs.sexp, self.index));

        let srcref = self
            .srcrefs
            .as_ref()
            .map(|xs| srcref_list_get(xs.sexp, self.index))
            .unwrap_or(RObject::null());

        self.index += 1;
        Some(PendingInput { expr, srcref })
    }
}

#[derive(Debug)]
struct PendingInput {
    expr: RObject,
    srcref: RObject,
}

#[derive(Debug, Clone)]
enum ConsoleValue {
    Success(serde_json::Map<String, serde_json::Value>),
    Error(Exception),
}

enum WaitFor {
    InputReply,
    ExecuteRequest,
}

/// Represents the currently active execution request from the frontend. It
/// resolves at the next invocation of the `ReadConsole()` frontend method.
pub(super) struct ActiveReadConsoleRequest {
    exec_count: u32,
    request: ExecuteRequest,
    pub(super) originator: Originator,
    reply_tx: Sender<amalthea::Result<ExecuteReply>>,
}

/// Represents kernel metadata (available after the kernel has fully started)
#[derive(Debug, Clone)]
pub(crate) struct KernelInfo {
    pub(crate) version: String,
    pub(crate) banner: String,
    pub(crate) input_prompt: Option<String>,
    pub(crate) continuation_prompt: Option<String>,
    pub(crate) session_mode: SessionMode,
}

/// The kind of prompt we're handling in the REPL.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PromptKind {
    /// A top-level REPL prompt
    TopLevel,

    /// A `browser()` debugging prompt
    Browser,

    /// A user input request from code, e.g., via `readline()`
    InputRequest,
}

/// What the R thread is doing, readable from any thread without running R.
/// 0: busy, 1: top-level prompt, 2: browser prompt, 3: input request.
static PROMPT_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// The prompt R is waiting at, or `None` when R is busy.
pub(crate) fn prompt_state() -> Option<PromptKind> {
    match PROMPT_STATE.load(std::sync::atomic::Ordering::Acquire) {
        1 => Some(PromptKind::TopLevel),
        2 => Some(PromptKind::Browser),
        3 => Some(PromptKind::InputRequest),
        _ => None,
    }
}

/// Marks R as waiting at `kind` until dropped.
struct PromptStateGuard;

impl PromptStateGuard {
    fn new(kind: &PromptKind) -> Self {
        let value = match kind {
            PromptKind::TopLevel => 1,
            PromptKind::Browser => 2,
            PromptKind::InputRequest => 3,
        };
        PROMPT_STATE.store(value, std::sync::atomic::Ordering::Release);
        Self
    }
}

impl Drop for PromptStateGuard {
    fn drop(&mut self) {
        PROMPT_STATE.store(0, std::sync::atomic::Ordering::Release);
    }
}

impl PromptKind {
    /// Whether this prompt permits "idle any" tasks. Input requests are
    /// excluded to reduce reentrancy.
    fn serves_idle_any_tasks(&self) -> bool {
        matches!(self, PromptKind::TopLevel | PromptKind::Browser)
    }
}

/// This struct represents the data that we wish R would pass to
/// `ReadConsole()` methods. We need this information to determine what kind
/// of prompt we are dealing with.
#[derive(Clone)]
pub(super) struct PromptInfo {
    /// The prompt string to be presented to the user. This does not
    /// necessarily correspond to `getOption("prompt")`, for instance in
    /// case of a browser prompt or a readline prompt.
    pub(super) input_prompt: String,

    /// The kind of prompt we're handling.
    pub(super) kind: PromptKind,
}

enum ConsoleInput {
    EndOfFile,
    Input(String, Option<CodeLocation>),
}

#[derive(Debug)]
enum ConsoleResult {
    NewInput,
    NewPendingInput(PendingInput),
    Interrupt,
    Disconnected,
    Error(String),
}

/// Guard for capturing console output during idle tasks.
///
/// Created via `Console::start_capture()`, which sets `Console::captured_output`
/// to `Some` so that all `write_console` output goes there instead of IOPub.
/// When dropped, restores the previous state and logs any remaining output.
///
/// Use `take()` to retrieve captured output. Can be called multiple times to
/// get output accumulated since the last take.
pub(crate) struct ConsoleOutputCapture {
    previous_output: Option<String>,
    previous_warn: RObject,
    connected: bool,
}

/// Pending action to perform at the start of the next `r_read_console()` call.
/// This is used to implement multi-step operations that require returning
/// control to R between steps.
#[derive(Default)]
pub(super) enum ReadConsolePendingAction {
    /// No pending action, proceed with normal read-console logic.
    #[default]
    None,

    /// An error longjumped out of our eval. Give R one REPL iteration to
    /// restore internal state (`R_EvalDepth`, `R_PPStackTop`, etc.) before
    /// we do anything else.
    ///
    /// Technically this also resets time limits (see
    /// `base::setTimeLimit()`) but these aren't supported in Ark
    /// because they cause errors when we poll R events.
    ///
    /// References:
    /// - R_PPStackTop: https://github.com/r-devel/r-svn/blob/74cd0af4/src/main/main.c#L227
    /// - R_EvalDepth:  https://github.com/r-devel/r-svn/blob/74cd0af4/src/main/main.c#L260
    RecoverFromError,

    /// We just evaluated `.ark_capture_current_environment()` to capture the
    /// top-level environment into `.ark_current_env`. Now retrieve it and
    /// push onto the frame stack.
    CaptureEnv,

    /// Execute a saved input upon re-entering `r_read_console()`.
    ExecuteInput(String),
}

impl ConsoleOutputCapture {
    /// Create a dummy capture that doesn't interact with Console.
    /// Used in test contexts where Console is not initialized.
    pub(crate) fn dummy() -> Self {
        Self {
            previous_output: None,
            previous_warn: RObject::null(),
            connected: false,
        }
    }

    /// Take the captured output so far, clearing the buffer.
    /// Can be called multiple times; each call returns output accumulated since the last take.
    pub(crate) fn take(&mut self) -> String {
        if !self.connected {
            return String::new();
        }

        if let Some(captured) = Console::get_mut().captured_output.as_mut() {
            return std::mem::take(captured);
        }

        String::new()
    }
}

impl Drop for ConsoleOutputCapture {
    fn drop(&mut self) {
        if !self.connected {
            return;
        }

        let console = Console::get_mut();

        // Log any remaining output that wasn't taken
        if let Some(output) = console.captured_output.take() {
            if !output.trim().is_empty() {
                log::info!("[Captured idle output]\n{}", output.trim_end());
            }
        }

        // Restore previous capture state
        console.captured_output = self.previous_output.take();
        r_poke_option(r_symbol!("warn"), self.previous_warn.sexp);
    }
}

impl Console {
    /// Sets up the main R thread, initializes the `CONSOLE` singleton,
    /// and starts R. Does not return!
    /// SAFETY: Must be called only once. Enforced with a panic.
    pub(crate) fn start(
        r_home: PathBuf,
        r_args: Vec<String>,
        startup_file: Option<String>,
        comm_event_tx: Sender<CommEvent>,
        r_request_rx: Receiver<RRequest>,
        stdin_request_tx: Sender<StdInRequest>,
        stdin_reply_rx: Receiver<amalthea::Result<InputReply>>,
        iopub_tx: Sender<IOPubMessage>,
        kernel_init_tx: Bus<KernelInfo>,
        kernel_request_rx: Receiver<KernelRequest>,
        dap: Arc<Mutex<Dap>>,
        session_mode: SessionMode,
        default_repos: DefaultRepos,
        global_options: Vec<(String, serde_json::Value)>,
        console_notification_rx: AsyncUnboundedReceiver<ConsoleNotification>,
    ) {
        // Set the main thread ID.
        // Must happen before doing anything that checks `Console::on_main_thread()`,
        // like running an `r_task()` (posit-dev/positron#4973).
        unsafe {
            CONSOLE_THREAD_ID = match CONSOLE_THREAD_ID {
                None => Some(std::thread::current().id()),
                Some(id) => panic!("`start()` must be called exactly 1 time. It has already been called from thread {id:?}."),
            };
        }

        let (tasks_idle_rx, tasks_idle_any_rx, try_tasks_wake_rx) = r_task::take_receivers();

        CONSOLE.set(UnsafeCell::new(Console::new(
            r_home,
            tasks_idle_rx,
            tasks_idle_any_rx,
            try_tasks_wake_rx,
            comm_event_tx,
            r_request_rx,
            stdin_request_tx,
            stdin_reply_rx,
            iopub_tx,
            kernel_request_rx,
            dap,
            session_mode,
        )));

        let console = Console::get_mut();

        let mut r_args = r_args.clone();

        // Record if the user has requested that we don't load the site/user level R profiles
        let ignore_site_r_profile = startup::should_ignore_site_r_profile(&r_args);
        let ignore_user_r_profile = startup::should_ignore_user_r_profile(&r_args);

        // We always manually load site/user level R profiles rather than letting R do it
        // to ensure that ark is fully set up before running code that could potentially call
        // back into ark internals.
        if !ignore_site_r_profile {
            startup::push_ignore_site_r_profile(&mut r_args);
        }
        if !ignore_user_r_profile {
            startup::push_ignore_user_r_profile(&mut r_args);
        }

        // Let's discover the other important environment variables set by R's shell
        // script frontend.
        // https://github.com/posit-dev/positron/issues/3637
        match r_command(console.r_home(), |command| {
            // From https://github.com/rstudio/rstudio/blob/74696236/src/cpp/core/r_util/REnvironmentPosix.cpp#L506-L515
            command
                .arg("--vanilla")
                .arg("-s")
                .arg("-e")
                .arg(r#"cat(paste(R.home('share'), R.home('include'), R.home('doc'), sep=';'))"#);
        }) {
            Ok(output) => {
                if let Ok(vars) = String::from_utf8(output.stdout) {
                    let vars: Vec<&str> = vars.trim().split(';').collect();
                    if vars.len() == 3 {
                        // Set the R env vars as the R shell script frontend would
                        unsafe {
                            std::env::set_var("R_SHARE_DIR", vars[0]);
                            std::env::set_var("R_INCLUDE_DIR", vars[1]);
                            std::env::set_var("R_DOC_DIR", vars[2]);
                        };
                    } else {
                        log::warn!("Unexpected output for R envvars");
                    }
                } else {
                    log::warn!("Could not read stdout for R envvars");
                };
            },
            Err(err) => log::error!("Failed to discover R envvars: {err}"),
        };

        let libraries = RLibraries::from_r_home_path(console.r_home());
        libraries.initialize_pre_setup_r();

        crate::sys::console::setup_r(&r_args);

        libraries.initialize_post_setup_r();

        unsafe {
            // Register embedded routines
            r_register_routines();

            // Initialize harp (after routine registration)
            harp::initialize();

            // Set R options passed with `--global-options` (after harp init). This
            // runs before the site and user `.Rprofile` so that options set
            // there take precedence.
            apply_global_options(global_options);

            // Optionally run a frontend specified R startup script (after harp init)
            if let Some(file) = &startup_file {
                harp::source(file)
                    .context(format!("Failed to source startup file '{file}' due to"))
                    .log_err();
            }

            // Initialize support functions (after routine registration, after
            // r_task initialization). Intentionally panic if module loading
            // fails. Modules are critical for ark to function.
            match modules::initialize() {
                Err(err) => {
                    panic!("Failed to load R modules: {err:?}");
                },
                Ok(namespace) => {
                    console.positron_ns = Some(namespace);
                },
            }

            // Populate srcrefs for namespaces already loaded in the session.
            // Namespaces of future loaded packages will be populated on load.
            // (after r_task initialization)
            if do_resource_namespaces() {
                if let Err(err) = resource_loaded_namespaces() {
                    log::error!("Can't populate srcrefs for loaded packages: {err:?}");
                }
            }

            // Set default repositories
            if let Err(err) = apply_default_repos(default_repos) {
                log::error!("Error setting default repositories: {err:?}");
            }

            // Initialise Ark's last value
            libr::SETCDR(r_symbol!(".ark_last_value"), harp::r_null());
        }

        // Now that R has started (emitting any startup messages that we capture in the
        // banner), and now that we have set up all hooks and handlers, officially finish
        // the R initialization process.
        log::info!(
            "R has started and ark handlers have been registered, completing initialization."
        );
        Self::complete_initialization(console.banner.take(), console.session_mode, kernel_init_tx);

        // Spawn handler loop for async messages from other components (e.g., LSP).
        // Note that we do it after init is complete to avoid deadlocking
        // integration tests by spawning an async task. The deadlock is caused
        // by the `block_on()` behaviour in
        // https://github.com/posit-dev/ark/blob/bd827e73/crates/ark/src/r_task.rs#L261.
        //
        // Use idle-any so DAP breakpoint invalidation still fires when the LSP signals a
        // document change while R is paused at `browser()`. Run without capture because
        // this is a long running loop and we don't want capturing to permanently pin the
        // `warn` global option to `1` for the lifetime of the loop (posit-dev/ark#1322
        // would probably fix this). We don't emit any R output from this loop, so we
        // don't need capturing anyways.
        r_task::spawn(RTask::idle_any_prompt_without_capture({
            let dap_clone = console.debug_dap.clone();
            async move || {
                Console::process_console_notifications(console_notification_rx, dap_clone).await
            }
        }));

        // R-side graphics device initialization. The `DeviceContext`
        // itself is already created as part of `Console::new()`.
        graphics_device::init_graphics_device(console.session_mode);

        // Now that R has started and libr and ark have fully initialized, run site and user
        // level R profiles, in that order
        if !ignore_site_r_profile {
            startup::source_site_r_profile(console.r_home());
        }
        if !ignore_user_r_profile {
            startup::source_user_r_profile();
        }

        // Apply Positron's default options after profiles so that user-defined
        // options take precedence over our defaults. Then snapshot the session
        // state, so a suspend saves only what changed since startup.
        if let Some(ref ns) = console.positron_ns {
            modules::initialize_options(ns.sexp).log_err();
            modules::initialize_suspend(ns.sexp).log_err();
        }

        // Start the REPL. Does not return!
        crate::sys::console::run_r();
    }

    /// Build the argument list from the command line arguments. The default
    /// list is `--interactive` unless altered with the `--` passthrough
    /// argument.
    ///
    /// # Safety
    ///
    /// The R initialization routines `Rf_initialize_R()`, `cmdlineoptions()`, and
    /// `R_common_command_line()` all modify the underlying array of C strings directly,
    /// invalidating our pointers, so we can't actually free these by reclaiming them with
    /// [CString::from_raw()]. It should be a very small memory leak though.
    pub(crate) fn build_ark_c_args(args: &Vec<String>) -> Vec<*mut c_char> {
        let mut out = Vec::with_capacity(args.len() + 1);

        cfg_if::cfg_if! {
            if #[cfg(unix)] {
                out.push(CString::new("ark").unwrap().into_raw());
            } else if #[cfg(windows)] {
                out.push(CString::new("ark.exe").unwrap().into_raw());
            } else {
                unreachable!("Unsupported OS");
            }
        }

        for arg in args {
            out.push(CString::new(arg.as_str()).unwrap().into_raw());
        }

        out
    }

    /// Completes the kernel's initialization.
    ///
    /// This is a very important part of the startup procedure for timing reasons.
    ///
    /// - It broadcasts [KernelInfo] over `kernel_init_tx`, which has two side effects:
    ///
    ///   - It unblocks a kernel-info request on shell, freeing the client to begin
    ///     sending messages of their own. We need R to be fully started up before we
    ///     can field any requests.
    ///
    ///   - It unblocks the LSP startup procedure, allowing it to start. We again need
    ///     R to be fully started up before we can initialize the LSP and field requests.
    ///
    /// # Safety
    ///
    /// Can only be called from the R thread, and only once.
    fn complete_initialization(
        banner: Option<String>,
        session_mode: SessionMode,
        mut kernel_init_tx: Bus<KernelInfo>,
    ) {
        let version = unsafe {
            let version = Rf_findVarInFrame(R_BaseNamespace, r_symbol!("R.version.string"));
            RObject::new(version).to::<String>().unwrap()
        };

        // Initial input and continuation prompts
        let input_prompt = harp::get_input_prompt();
        let continuation_prompt = harp::get_continuation_prompt();

        let kernel_info = KernelInfo {
            version: version.clone(),
            banner: banner.unwrap_or_default(),
            input_prompt: Some(input_prompt),
            continuation_prompt: Some(continuation_prompt),
            session_mode,
        };

        // Set `R_INIT` before broadcasting so that threads unblocked by the
        // broadcast (the LSP in particular) see R as initialized.
        R_INIT.set(()).expect("`R_INIT` can only be set once");

        log::info!("Sending kernel info: {version}");
        kernel_init_tx.broadcast(kernel_info);
    }

    fn new(
        r_home: PathBuf,
        tasks_idle_rx: Receiver<QueuedRTask>,
        tasks_idle_any_rx: Receiver<QueuedRTask>,
        try_tasks_wake_rx: Receiver<()>,
        comm_event_tx: Sender<CommEvent>,
        r_request_rx: Receiver<RRequest>,
        stdin_request_tx: Sender<StdInRequest>,
        stdin_reply_rx: Receiver<amalthea::Result<InputReply>>,
        iopub_tx: Sender<IOPubMessage>,
        kernel_request_rx: Receiver<KernelRequest>,
        dap: Arc<Mutex<Dap>>,
        session_mode: SessionMode,
    ) -> Self {
        let device_context = Rc::new(DeviceContext::new(iopub_tx.clone()));

        Self {
            r_home,
            r_request_rx,
            comm_event_tx,
            stdin_request_tx,
            stdin_reply_rx,
            iopub_tx,
            kernel_request_rx,
            active_request: None,
            comm_msg_originator: None,
            execution_count: Cell::new(0),
            autoprint_output: String::new(),
            ui_comm_id: DebugRefCell::new(None),
            help_comm_id: DebugRefCell::new(None),
            last_error: None,
            help_ports: Cell::new(None),
            lsp_events_tx: None,
            lsp_virtual_documents: HashMap::new(),
            debug_dap: dap,
            debug_is_debugging: false,
            debug_stopped_reason: None,
            tasks_idle_rx,
            tasks_idle_any_rx,
            try_tasks_wake_rx,
            pending_futures: HashMap::new(),
            session_mode,
            is_positron: std::env::var("POSITRON").as_deref() == Ok("1"),
            positron_ns: None,
            banner: None,
            r_error_buffer: None,
            captured_output: None,
            debug_call_text: None,
            debug_last_line: None,
            debug_transient_eval: false,
            debug_last_stack: vec![],
            debug_session_index: 1,
            debug_current_frame_id: 0,
            debug_selected_frame_id: Cell::new(None),
            debug_jit_level: None,
            pending_inputs: None,
            read_console_depth: Cell::new(0),
            read_console_nested_return: Cell::new(false),
            read_console_threw_error: Cell::new(false),
            read_console_pending_action: Cell::new(ReadConsolePendingAction::None),
            read_console_env_stack: DebugRefCell::new(Vec::new()),
            read_console_shutdown: Cell::new(false),
            debug_filter: ConsoleFilter::new(),
            comms: DebugRefCell::new(HashMap::new()),
            device_context,
        }
    }

    /// Has the `Console` singleton completed initialization.
    ///
    /// This can return true when R might still not have finished starting up.
    /// See `wait_initialized()`.
    ///
    /// Thread-safe. But note you can only get access to the singleton on the R
    /// thread.
    pub(crate) fn is_initialized() -> bool {
        R_INIT.get().is_some()
    }

    pub(crate) fn execution_count(&self) -> u32 {
        self.execution_count.get()
    }

    pub(crate) fn set_execution_count(&self, count: u32) {
        self.execution_count.set(count);
    }

    /// Access a reference to the singleton instance of this struct
    ///
    /// SAFETY: Accesses must occur after `Console::start()` initializes it.
    pub fn get() -> &'static Self {
        Console::get_mut()
    }

    /// Run a closure with `&Console`, catching panics at the boundary.
    ///
    /// Intended for use in `#[ark::register]` entry points and C callbacks
    /// where a panic would unwind through R's C call stack. Panics are
    /// caught and converted to `anyhow::Error`, which `harp::register`'s
    /// `r_unwrap()` then surfaces as a clean R error.
    pub fn with<T>(f: impl FnOnce(&Console) -> anyhow::Result<T>) -> anyhow::Result<T> {
        match panic::catch_unwind(Recovery::ReleaseOnly, || f(Console::get())) {
            Ok(result) => result,
            Err(message) => Err(anyhow!("Panic in Console callback: {message}")),
        }
    }

    /// Install a minimal stopgap `Console` in the thread-local for unit tests
    /// that need a `&Console` (e.g. to pass to `CommHandler` methods) but
    /// don't go through the full `Console::start()` path.
    ///
    /// All internal channels are created with their counterpart immediately
    /// dropped, so the Console is inert: it never processes requests, tasks,
    /// or kernel messages. Any attempt to send to IOPub or other channels
    /// will return a disconnected error, which surfaces problems early
    /// rather than silently hanging.
    ///
    /// For tests that exercise real Console behaviour (execution, comms
    /// lifecycle, IOPub output), prefer full integration tests with
    /// `DummyArkFrontend` which spins up a real Console.
    ///
    /// Idempotent per thread. Does not set `R_INIT`, so the `r_task()` escape
    /// hatch for unit tests continues to work.
    #[cfg(feature = "testing")]
    pub fn test_init() {
        use std::cell::Cell;
        thread_local! {
            static INITIALIZED: Cell<bool> = const { Cell::new(false) };
        }

        INITIALIZED.with(|init| {
            if init.get() {
                return;
            }
            init.set(true);

            let (_, tasks_idle_rx) = crossbeam::channel::unbounded();
            let (_, tasks_idle_any_rx) = crossbeam::channel::unbounded();
            let (_, try_tasks_wake_rx) = crossbeam::channel::unbounded();
            let (comm_event_tx, _) = crossbeam::channel::unbounded();
            let (r_request_tx, r_request_rx) = crossbeam::channel::unbounded();
            let (stdin_request_tx, _) = crossbeam::channel::unbounded();
            let (_, stdin_reply_rx) = crossbeam::channel::unbounded();
            let (iopub_tx, _) = crossbeam::channel::unbounded();
            let (_, kernel_request_rx) = crossbeam::channel::unbounded();
            let dap = Dap::new_shared(r_request_tx);

            CONSOLE.set(UnsafeCell::new(Console::new(
                PathBuf::new(),
                tasks_idle_rx,
                tasks_idle_any_rx,
                try_tasks_wake_rx,
                comm_event_tx,
                r_request_rx,
                stdin_request_tx,
                stdin_reply_rx,
                iopub_tx,
                kernel_request_rx,
                dap,
                SessionMode::Console,
            )));
        });
    }

    /// Access a mutable reference to the singleton instance of this struct
    ///
    /// SAFETY: Accesses must occur after `Console::start()` initializes it.
    /// Be aware that we're bypassing the borrow checker. The only guarantee we
    /// have is that `CONSOLE` is only accessed from the R thread. If you're
    /// inspecting mutable state, or mutating state, you must reason the
    /// soundness by yourself.
    pub(crate) fn get_mut() -> &'static mut Self {
        CONSOLE.with_borrow_mut(|cell| {
            let console_ref = cell.get_mut();

            // We extend the lifetime to `'static` as `CONSOLE` is effectively static once initialized.
            // This allows us to return a `&mut` from the unsafe cell to the caller.
            unsafe { std::mem::transmute::<&mut Console, &'static mut Console>(console_ref) }
        })
    }

    pub(crate) fn on_main_thread() -> bool {
        let thread = std::thread::current();
        thread.id() == unsafe { CONSOLE_THREAD_ID.unwrap() }
    }

    pub(crate) fn r_home(&self) -> &Path {
        self.r_home.as_path()
    }

    pub(crate) fn iopub_tx(&self) -> &Sender<IOPubMessage> {
        &self.iopub_tx
    }

    pub(crate) fn comm_event_tx(&self) -> &Sender<CommEvent> {
        &self.comm_event_tx
    }

    pub(crate) fn device_context(&self) -> &Rc<DeviceContext> {
        &self.device_context
    }

    /// Run a closure while capturing console output.
    /// Returns the closure's result paired with any captured output.
    pub(crate) fn with_capture<T>(f: impl FnOnce() -> T) -> (T, String) {
        let mut capture = Console::get_mut().start_capture();
        let result = f();
        let output = capture.take();
        (result, output)
    }

    /// Start capturing console output.
    /// Returns a guard that saves and restores the previous capture state on drop.
    pub(crate) fn start_capture(&mut self) -> ConsoleOutputCapture {
        let previous_output = self.captured_output.replace(String::new());

        // Force immediate warning output so it gets captured instead of deferred
        let previous_warn =
            RObject::new(unsafe { r_poke_option(r_symbol!("warn"), Rf_ScalarInteger(1)) });

        ConsoleOutputCapture {
            previous_output,
            previous_warn,
            connected: true,
        }
    }

    /// Get the active execute request, if any.
    pub(crate) fn get_active_execute_request(&self) -> Option<&ExecuteRequest> {
        self.active_request.as_ref().map(|req| &req.request)
    }

    // Async messages for the Console. Polled at any idle prompt (top-level or
    // browser) so DAP `DidChangeDocument` handling continues during debug sessions.
    async fn process_console_notifications(
        mut console_notification_rx: AsyncUnboundedReceiver<ConsoleNotification>,
        dap: Arc<Mutex<Dap>>,
    ) {
        loop {
            while let Some(notification) = console_notification_rx.recv().await {
                match notification {
                    ConsoleNotification::DidChangeDocument(uri) => {
                        let mut dap = dap.lock().unwrap();
                        dap.did_change_document(&uri);
                    },
                }
            }
        }
    }

    fn init_execute_request(&mut self, req: &ExecuteRequest) -> (ConsoleInput, u32) {
        // Reset the autoprint buffer
        self.autoprint_output = String::new();

        // Increment counter if we are storing this execution in history
        if req.store_history {
            self.execution_count.update(|count| count + 1);
        }

        let execution_count = self.execution_count.get();

        // If the code is not to be executed silently, re-broadcast the
        // execution to all frontends
        if !req.silent {
            if let Err(err) = self.iopub_tx.send(IOPubMessage::ExecuteInput(ExecuteInput {
                code: req.code.clone(),
                execution_count,
            })) {
                log::warn!(
                    "Could not broadcast execution input {execution_count} to all frontends: {err}",
                );
            }
        }

        let loc = req.code_location().log_err().flatten();

        // Return the code to the R console to be evaluated and the corresponding exec count
        (ConsoleInput::Input(req.code.clone(), loc), execution_count)
    }

    /// Invoked by R to read console input from the user.
    ///
    /// * `prompt` - The prompt shown to the user
    /// * `buf`    - Pointer to buffer to receive the user's input (type `CONSOLE_BUFFER_CHAR`)
    /// * `buflen` - Size of the buffer to receiver user's input
    /// * `_hist`   - Whether to add the input to the history (1) or not (0)
    ///
    /// This does two things:
    /// - Move the Console state machine to the next state:
    ///   - Wait for input
    ///   - Set an active execute request and a list of pending expressions
    ///   - Set `self.debug_is_debugging` depending on presence or absence of debugger prompt
    ///   - Evaluate next pending expression
    ///   - Close active execute request if pending list is empty
    /// - Run an event loop while waiting for input
    fn read_console(
        &mut self,
        prompt: *const c_char,
        buf: *mut c_uchar,
        buflen: c_int,
        _hist: c_int,
    ) -> ConsoleResult {
        let info = self.prompt_info(prompt);
        log::trace!("R prompt: {}", info.input_prompt);

        // Continuation prompt for the frontend (i.e. `getOption("continue")`).
        // Passed along with the input prompt to `handle_active_request` and
        // forwarded to comm handlers via `EnvironmentChanged::Execution`.
        let continuation_prompt = harp::get_continuation_prompt();

        let is_browser = matches!(info.kind, PromptKind::Browser);

        let suppress = filter_debug_output();
        self.debug_filter.set_suppress(suppress);

        // Debug prefixes (`Called from:`, `debug at`, `debug:`) reach
        // autoprint when stepping in top-level braced expressions. We only
        // strip them at browser prompts (not top-level prompts) because at
        // top level these strings could be legitimate user output, and we only
        // take the risk of incorrectly stripping user output when we're in the
        // debugger.
        if is_browser && suppress {
            strip_step_lines(&mut self.autoprint_output);
        }

        // Flush the stream filter and finalize any pending debug capture.
        // A browser prompt means filtered content was real debug output (which
        // we suppress). Top-level prompt means it was user output matching a
        // prefix (which we emit).
        let (emit, debug_update) = self.debug_filter.on_read_console(is_browser);
        if let Some(text) = emit {
            self.emit_stdout(text);
        }
        if let Some(update) = debug_update {
            self.debug_call_text = Some(update);
        }

        // Invariant: If we detect a browser prompt, `self.debug_is_debugging`
        // is true. Otherwise it is false.
        if matches!(info.kind, PromptKind::Browser) {
            // Check for auto-stepping first. If we're going to auto-step, don't
            // emit start_debug/stop_debug messages and don't close active
            // request. These intermediate steps are still part of the ongoing
            // request.
            if let Some(result) = self.maybe_auto_step(buf, buflen) {
                return result;
            }

            // In notebook mode, `browser()` or `debug()` calls causing a
            // browser prompt outside of an active debugging session are routed
            // to stdin so the user can type debug commands in an input box.
            if self.session_mode == SessionMode::Notebook &&
                !self.debug_dap.lock().unwrap().is_connected
            {
                self.debug_dap.lock().unwrap().is_debugging_stdin = true;
                let result = self.handle_input_request(&info, buf, buflen);
                self.debug_dap.lock().unwrap().is_debugging_stdin = false;
                return result;
            }

            // As with auto-stepping above, if we have pending inputs we're
            // about to immediately continue with the next expression. Don't
            // emit debug notifications for these intermediate browser prompts.
            let has_pending = self.pending_inputs.as_ref().is_some_and(|p| !p.is_empty());

            // Only now that we know we're stopping for real, set state and
            // notify frontend. Note that for simplicity this state is reset on
            // exit via the cleanups registered in `r_read_console()`. Ideally
            // we'd clean from here for symmetry.
            self.debug_is_debugging = true;
            if !has_pending {
                let reason = self
                    .debug_stopped_reason
                    .clone()
                    .unwrap_or(DebugStoppedReason::Step);
                self.debug_start(self.debug_transient_eval, reason);
            }
        }

        // In notebook mode, don't complete the request while debugging.
        // The kernel must stay busy until the debug session ends.
        let can_complete_active_request =
            !(self.session_mode == SessionMode::Notebook && self.debug_is_debugging);

        if let Some(exception) = self.take_exception() {
            // We might get an input request if `readline()` or `menu()` is
            // called in `options(error = )`. We respond to this with an error
            // as this is not supported by Ark.
            if matches!(info.kind, PromptKind::InputRequest) {
                // Reset error so we can handle it when we recurse here after
                // the error aborts the readline. Note it's better to first emit
                // the R invalid input request error, and then handle
                // `exception` within the context of a new `ReadConsole`
                // instance, so that we emit the proper execution prompts as
                // part of the response, and not the readline prompt.
                self.last_error = Some(exception);
                return self.handle_invalid_input_request_after_error();
            }

            // Clear any pending inputs, if any
            self.pending_inputs = None;

            // Reply to active request with error, then fall through to event loop
            if can_complete_active_request {
                self.handle_active_request(
                    &info.input_prompt,
                    &continuation_prompt,
                    ConsoleValue::Error(exception),
                );
            }
        } else if matches!(info.kind, PromptKind::InputRequest) {
            // Request input from the frontend and return it to R
            return self.handle_input_request(&info, buf, buflen);
        } else if let Some(input) = self.pop_pending() {
            // Evaluate pending expression if there is any remaining
            return self.handle_pending_input(input, buf, buflen);
        } else if can_complete_active_request {
            // Otherwise reply to active request with accumulated result, then
            // fall through to event loop
            let result = self.take_result();
            self.handle_active_request(
                &info.input_prompt,
                &continuation_prompt,
                ConsoleValue::Success(result),
            );
        }

        // In the future we'll also send browser information, see
        // https://github.com/posit-dev/positron/issues/3001. Currently this is
        // a push model where we send the console inputs at each round. In the
        // future, a pull model would be better, this way the LSP can manage a
        // cache of inputs and we don't need to retraverse the environments as
        // often. We'd still push a `DidChangeConsoleInputs` notification from
        // here, but only containing high-level information such as `search()`
        // contents and `ls(rho)`.
        if !self.debug_is_debugging && !matches!(info.kind, PromptKind::InputRequest) {
            self.debug_dap.lock().unwrap().reset();
            self.refresh_lsp();
        }

        self.run_event_loop(&info, buf, buflen, WaitFor::ExecuteRequest)
    }

    /// Runs the ReadConsole event loop.
    /// This handles events for:
    /// - Reception of either input replies or execute requests (as determined
    ///   by `wait_for`)
    /// - Idle-time tasks
    /// - `try_r_task()`s, when waiting for execute requests
    /// - Requests from the frontend (currently only used for establishing UI comm)
    /// - R's activity handlers
    /// - R's `R_ProcessEvents()`
    fn run_event_loop(
        &mut self,
        info: &PromptInfo,
        buf: *mut c_uchar,
        buflen: c_int,
        wait_for: WaitFor,
    ) -> ConsoleResult {
        let _prompt_state = PromptStateGuard::new(&info.kind);
        let mut select = crossbeam::channel::Select::new();

        // Cloning is necessary to avoid a double mutable borrow error
        let r_request_rx = self.r_request_rx.clone();
        let stdin_reply_rx = self.stdin_reply_rx.clone();
        let kernel_request_rx = self.kernel_request_rx.clone();
        let tasks_idle_rx = self.tasks_idle_rx.clone();
        let tasks_idle_any_rx = self.tasks_idle_any_rx.clone();
        let try_tasks_wake_rx = self.try_tasks_wake_rx.clone();

        // Run activity handlers regularly while waiting for console input.
        // We used to poll every 200ms but that slowed down callbacks from the later
        // package. 50ms seems to be more in line with RStudio (posit-dev/positron#7235).
        let activity_handlers_rx = crossbeam::channel::tick(Duration::from_millis(50));

        // Runs `Console::run_process_events()` (and therefore
        // `Console::interrupt_events()`) regularly while waiting for console input. See
        // those for documentation. We poll every 50ms because `R_ProcessEvents()` may
        // involve GUI operations and should be responsive.
        let process_events_rx = crossbeam::channel::tick(Duration::from_millis(50));

        // This is the main kind of message from the frontend that we are
        // expecting. We either wait for `input_reply` messages on StdIn, or for
        // `execute_request` on Shell. We also listen for R requests, including
        // while waiting on StdIn. Such requests are only expected in Notebook
        // mode when debugging via StdIn. The interrupt handler may send us a
        // Quit command to terminate the debugging session. For simplicity we
        // listen for these requests unconditionally, including in Console sessions.
        let r_request_index = select.recv(&r_request_rx);
        let stdin_reply_index = match wait_for {
            WaitFor::ExecuteRequest => None,
            WaitFor::InputReply => Some(select.recv(&stdin_reply_rx)),
        };

        let kernel_request_index = select.recv(&kernel_request_rx);
        let activity_handlers_index = select.recv(&activity_handlers_rx);
        let process_events_index = select.recv(&process_events_rx);

        // Only process idle at top level. We currently don't want idle tasks
        // (e.g. for srcref generation) to run when the call stack is not empty.
        let tasks_idle_index = if matches!(info.kind, PromptKind::TopLevel) {
            Some(select.recv(&tasks_idle_rx))
        } else {
            None
        };

        // "Idle any" tasks run at both top-level and browser prompts
        let tasks_idle_any_index = if info.kind.serves_idle_any_tasks() {
            Some(select.recv(&tasks_idle_any_rx))
        } else {
            None
        };

        // Unlike "idle any" tasks, try tasks must not run at browser prompts
        // routed to stdin. Those prompts and input requests use
        // `WaitFor::InputReply`. Use `wait_for` rather than current
        // admission, which a nested prompt during preparation may have closed.
        // The loop reopens admission before taking a try task.
        let serves_try_tasks = matches!(wait_for, WaitFor::ExecuteRequest);
        let try_tasks_wake_index = if serves_try_tasks {
            Some(select.recv(&try_tasks_wake_rx))
        } else {
            None
        };

        loop {
            // If an interrupt was signaled and we are waiting for user
            // input (readline, or browser-as-stdin in notebook mode), we
            // need to propagate the interrupt to the R stack.
            //
            // This needs to happen before we `select()`, particularly for
            // `Console::run_process_events()` on Windows. It calls `R_ProcessEvents()`,
            // which will reset `UserBreak` and call `onintr()`, but `onintr()` won't
            // actually fire the interrupt at that time b/c we have them disabled while
            // inside `run_event_loop()`, so it would end up swallowing the user interrupt
            // request.
            if matches!(wait_for, WaitFor::InputReply) && interrupts_pending() {
                return ConsoleResult::Interrupt;
            }

            // Otherwise we are at top level and we can assume the
            // interrupt was 'handled' on the frontend side and so
            // reset the flag
            set_interrupts_pending(false);

            // First handle execute requests and kernel requests outside of
            // `select` to ensure they have priority over idle tasks. `select`
            // chooses at random among ready channels, including idle tasks,
            // which could include e.g. a lot of data explorer column profile
            // computations. The intent is for idle tasks to operate in the
            // background while R is idle and there is no user requests to
            // handle, so we should handle those with absolute priority.
            if let WaitFor::ExecuteRequest = wait_for {
                if let Ok(req) = r_request_rx.try_recv() {
                    if let Some(input) = self.handle_execute_request(req, info, buf, buflen) {
                        return input;
                    }
                }
                if let Ok(req) = kernel_request_rx.try_recv() {
                    self.handle_kernel_request(req);
                    continue;
                }
            }

            // Try tasks come next, before `select` can pick an idle task.
            // Their callers are blocked waiting, and give up if the task
            // doesn't start soon.
            //
            // A handler can enter a nested `ReadConsole()` call that closes
            // admission. Reopen on each iteration so try tasks can queue again
            // once the handler returns.
            if serves_try_tasks {
                TRY_TASKS.open();
                if let Some(task) = TRY_TASKS.pop() {
                    self.handle_task(task);
                    continue;
                }
            }

            // "Idle any" tasks, mostly `r_task()`s with a blocked caller,
            // run before idle tasks, which work in the background in steps
            if tasks_idle_any_index.is_some() {
                if let Ok(task) = tasks_idle_any_rx.try_recv() {
                    self.handle_task(task);
                    continue;
                }
            }

            let oper = select.select();

            match oper.index() {
                // We've got an execute request from the frontend
                i if i == r_request_index => {
                    let req = oper.recv(&r_request_rx);
                    let Ok(req) = req else {
                        // The channel is disconnected and empty
                        return ConsoleResult::Disconnected;
                    };

                    // When debugging via StdIn in notebook mode, waiting for
                    // input at a browser prompt, the interrupt handler may send
                    // a Quit command to exit the browser cleanly.
                    if matches!(wait_for, WaitFor::InputReply) {
                        if let RRequest::DebugCommand(DebugRequest::Quit) = req {
                            let input = String::from("Q");
                            Self::on_console_input(buf, buflen, input).unwrap();
                            return ConsoleResult::NewInput;
                        }
                        log::warn!("Unexpected R request while waiting for stdin input: {req:?}");
                        continue;
                    }

                    if let Some(input) = self.handle_execute_request(req, info, buf, buflen) {
                        return input;
                    }
                },

                // We've got a reply for readline
                i if Some(i) == stdin_reply_index => {
                    let reply = oper.recv(&stdin_reply_rx).unwrap();
                    return self.handle_input_reply(reply, buf, buflen);
                },

                // We've got a kernel request
                i if i == kernel_request_index => {
                    let req = oper.recv(&kernel_request_rx).unwrap();
                    self.handle_kernel_request(req);
                },

                // An idle task woke us up
                i if Some(i) == tasks_idle_index => {
                    let task = oper.recv(&tasks_idle_rx).unwrap();
                    self.handle_task(task);
                },

                // An "idle any" task woke us up
                i if Some(i) == tasks_idle_any_index => {
                    let task = oper.recv(&tasks_idle_any_rx).unwrap();
                    self.handle_task(task);
                },

                // A try task was queued. It's taken off the queue at the
                // top of the loop.
                i if Some(i) == try_tasks_wake_index => {
                    if let Err(err) = oper.recv(&try_tasks_wake_rx) {
                        log::error!("Try tasks wake-up channel disconnected: {err:?}");
                    }
                },

                // It's time to run activity handlers
                i if i == activity_handlers_index => {
                    let _ = oper.recv(&activity_handlers_rx).unwrap();
                    Self::run_activity_handlers();
                },

                // It's time to run R's `R_ProcessEvents()`
                i if i == process_events_index => {
                    let _ = oper.recv(&process_events_rx).unwrap();
                    Self::run_process_events();
                },

                i => log::error!("Unexpected index in Select: {i}"),
            }
        }
    }

    // We prefer to panic if there is an error while trying to determine the
    // prompt type because any confusion here is prone to put the frontend in a
    // bad state (e.g. causing freezes)
    fn prompt_info(&self, prompt_c: *const c_char) -> PromptInfo {
        let n_frame = harp::session::r_n_frame().unwrap();
        log::trace!("prompt_info(): n_frame = '{n_frame}'");

        let prompt_slice = unsafe { CStr::from_ptr(prompt_c) };
        let prompt = prompt_slice.to_string_lossy().into_owned();

        // Detect browser prompt by matching the prompt string
        // https://github.com/posit-dev/positron/issues/4742.
        // There are ways to break this detection, for instance setting
        // `options(prompt =, continue = ` to something that looks like
        // a browser prompt, or doing the same with `readline()`. We have
        // chosen to not support these edge cases.
        let browser = RE_DEBUG_PROMPT.is_match(&prompt);

        // Determine the prompt kind based on context
        let kind = if browser {
            PromptKind::Browser
        } else if n_frame > 0 {
            // If there are frames on the stack and we're not in a browser prompt,
            // this means some user code is requesting input, e.g. via `readline()`
            PromptKind::InputRequest
        } else {
            PromptKind::TopLevel
        };

        PromptInfo {
            input_prompt: prompt,
            kind,
        }
    }

    /// Take result from `self.autoprint_output` and R's `.Last.value` object
    fn take_result(&mut self) -> serde_json::Map<String, serde_json::Value> {
        // TODO: Implement rich printing of certain outputs.
        // Will we need something similar to the RStudio model,
        // where we implement custom print() methods? Or can
        // we make the stub below behave sensibly even when
        // streaming R output?
        let mut data = serde_json::Map::new();

        // The output generated by autoprint is emitted as an
        // `execute_result` message.
        let mut autoprint = std::mem::take(&mut self.autoprint_output);

        if autoprint.ends_with('\n') {
            // Remove the trailing newlines that R adds to outputs but that
            // Jupyter frontends are not expecting
            autoprint.pop();
        }
        if !autoprint.is_empty() {
            data.insert("text/plain".to_string(), json!(autoprint));
        }

        // Include HTML representation of data.frame and optionally open an
        // inline data explorer in Positron notebook mode. Only do this when
        // there is visible output (autoprint produced text/plain).
        let Ok(value) = harp::environment::last_value() else {
            return data;
        };

        // If there is no data, return early
        if data.is_empty() {
            return data;
        }

        // The inline data and object explorers are Positron-specific features
        // that require comm support. Other Jupyter frontends don't understand
        // their MIME types, so we gate on the POSITRON env var to avoid
        // sending them to vanilla Jupyter notebooks.
        if self.session_mode != SessionMode::Notebook || !self.is_positron {
            return data;
        }

        // Open an inline data explorer for a data frame, or an inline object
        // explorer for nested data.
        let (mime, result) = if r_is_data_frame(value.sexp) {
            (
                POSITRON_DATA_EXPLORER_MIME,
                self.open_inline_data_explorer(value.sexp),
            )
        } else if let Some(title) = inline_explorer_title(value.sexp) {
            (
                POSITRON_OBJECT_EXPLORER_MIME,
                self.open_inline_object_explorer(value, title),
            )
        } else {
            return data;
        };

        match result {
            Ok(mime_data) => {
                data.insert(mime.to_string(), mime_data);
            },
            Err(err) => log::error!("Failed to open inline explorer for {mime}: {err:?}"),
        }

        data
    }

    /// Reset debug flag on the global environment.
    ///
    /// This is a workaround for when a breakpoint was entered at top-level, in
    /// a `{}` block. In that case `browser()` marks the global environment as
    /// being debugged here:
    /// https://github.com/r-devel/r-svn/blob/476ffd4c/src/main/main.c#L1492-L1494.
    ///
    /// Only do it when the call stack is empty, as removing the flag prevents
    /// normal stepping with `source()`.
    fn reset_global_env_rdebug(&self) {
        if harp::r_n_frame().unwrap_or(0) == 0 {
            unsafe { libr::SET_RDEBUG(libr::R_GlobalEnv, 0) };
        }
    }

    fn take_exception(&mut self) -> Option<Exception> {
        let mut exception = if let Some(exception) = self.last_error.take() {
            exception
        } else if stack_overflow_occurred() {
            // Call `base::traceback()` since we don't have a handled error
            // object carrying a backtrace. This won't be formatted as a
            // tree which is just as well since the recursive calls would
            // push a tree too far to the right.
            let traceback = r_traceback();

            let exception = Exception {
                ename: String::from(""),
                evalue: r_peek_error_buffer(),
                traceback,
            };

            // Reset error buffer so we don't display this message again
            let _ = RFunction::new("base", "stop").call();

            exception
        } else {
            return None;
        };

        // Flush any accumulated output to StdOut. This can happen if
        // the last input errors out during autoprint.
        let autoprint = std::mem::take(&mut self.autoprint_output);
        if !autoprint.is_empty() {
            let message = IOPubMessage::Stream(StreamOutput {
                name: Stream::Stdout,
                text: autoprint,
            });
            self.iopub_tx.send(message).unwrap();
        }

        // Jupyter clients typically discard the `evalue` when a `traceback` is
        // present.  Jupyter-Console even disregards `evalue` in all cases. So
        // include it here if we are in Notebook mode. But should Positron
        // implement similar behaviour as the other frontends eventually? The
        // first component of `traceback` could be compared to `evalue` and
        // discarded from the traceback if the same.
        if let SessionMode::Notebook = self.session_mode {
            exception.traceback.insert(0, exception.evalue.clone());
        }

        Some(exception)
    }

    fn handle_active_request(
        &mut self,
        input_prompt: &str,
        continuation_prompt: &str,
        value: ConsoleValue,
    ) {
        self.reset_global_env_rdebug();

        // If we get here we finished evaluating all pending inputs. Check if we
        // have an active request from a previous `read_console()` iteration. If
        // so, we `take()` and clear the `active_request` as we're about to
        // complete it and send a reply to unblock the active Shell request.
        let Some(req) = std::mem::take(&mut self.active_request) else {
            log::info!("No active request to handle, discarding: {value:?}");
            return;
        };

        // Check for pending graphics updates
        // (Important that this occurs while in the "busy" state of this ExecuteRequest
        // so that the `parent` message is set correctly in any Jupyter messages)
        self.graphics_on_did_execute_request();

        let (reply, result) = Self::prepare_execute_reply(req.exec_count, value);

        // Send execute result/error on IOPub
        if let Some(result) = result {
            self.iopub_tx.send(result).unwrap();
        }

        // Notify comm handlers about environment changes. This must happen
        // after the execute result goes on IOPub but before the reply
        // unblocks Shell (which sends Idle). This ensures side effects like
        // data explorer updates and closes arrive within the Busy/Idle
        // window of the execute request that caused them.
        crate::suspend::on_bindings_changed();
        EVENTS.environment_changed.emit(());
        self.comm_notify_environment_changed(&EnvironmentChanged::Execution {
            input_prompt: input_prompt.to_string(),
            continuation_prompt: continuation_prompt.to_string(),
        });

        // Open before the execute reply unblocks Shell and lets it send Idle,
        // so try tasks submitted in response can queue before the event loop
        // serves them. Keep this immediately before the reply because graphics
        // and environment callbacks can run R and enter a nested `ReadConsole()`
        // call that closes admission. Input requests and stdin-routed browser
        // prompts return through `handle_input_request()` before reaching here.
        TRY_TASKS.open();

        // Now unblock Shell, which sends Idle
        log::trace!("Sending `execute_reply`: {reply:?}");
        req.reply_tx.send(reply).unwrap();
    }

    // Called from Ark's ReadConsole event loop when we get a new execute
    // request. It's not possible to get one while an active request is ongoing
    // because of Jupyter's queueing of Shell messages.
    fn handle_execute_request(
        &mut self,
        req: RRequest,
        info: &PromptInfo,
        buf: *mut c_uchar,
        buflen: c_int,
    ) -> Option<ConsoleResult> {
        if matches!(info.kind, PromptKind::InputRequest) {
            panic!("Unexpected `execute_request` while waiting for `input_reply`.");
        }

        let mut cell_id = None;

        let input = match req {
            RRequest::ExecuteCode(exec_req, originator, reply_tx) => {
                cell_id = originator
                    .metadata
                    .get("cellId")
                    .and_then(|v| v.as_str())
                    .map(String::from);

                // Extract input from request
                let (input, exec_count) = { self.init_execute_request(&exec_req) };

                // Save `ExecuteCode` request so we can respond to it at next prompt
                self.active_request = Some(ActiveReadConsoleRequest {
                    exec_count,
                    request: exec_req.clone(),
                    originator: originator.clone(),
                    reply_tx,
                });

                // Push execution context to graphics device for plot attribution
                // and optional sizing overrides from Quarto.
                let code_location = exec_req.code_location().log_err().flatten();
                let (render_settings, intrinsic_size, fig_size) = exec_req
                    .positron
                    .as_ref()
                    .map(graphics_device::compute_plot_overrides)
                    .unwrap_or_default();
                self.graphics_on_execute_request(
                    originator.header.msg_id.clone(),
                    exec_req.code.clone(),
                    code_location,
                    render_settings,
                    intrinsic_size,
                    fig_size,
                );

                input
            },

            RRequest::Shutdown(_) => ConsoleInput::EndOfFile,

            RRequest::DebugCommand(cmd) => {
                // Just ignore command in case we left the debugging state already
                if !self.debug_is_debugging {
                    return None;
                }

                // Translate requests from the debugger frontend to actual inputs for
                // the debug interpreter
                ConsoleInput::Input(debug_request_command(cmd), None)
            },
        };

        match input {
            ConsoleInput::Input(code, loc) => {
                // Parse input into pending expressions

                // Keep the DAP lock while we are updating breakpoints
                let mut dap_guard = self.debug_dap.lock().unwrap();

                let path = loc.as_ref().map(crate::url::file_path_from_code_location);

                // For notebook cells (`cellId` present in metadata), synthesize
                // a `CodeLocation` pointing to the temp file that `dumpCell`
                // wrote. This gives `annotate_input()` the file URI it needs
                // for the `#line` directive and breakpoint injection.
                let (path, loc) = if cell_id.is_some() {
                    match dap_notebook::notebook_code_location(&code) {
                        Some(notebook_loc) => {
                            let id = FilePath::from_url(&notebook_loc.uri);
                            (Some(id), Some(notebook_loc))
                        },
                        None => (path, loc),
                    }
                } else {
                    (path, loc)
                };

                let breakpoints = path
                    .as_ref()
                    .and_then(|path| dap_guard.breakpoints.get_mut(path))
                    .map(|entry| entry.breakpoints.as_mut_slice());

                let parse_result = PendingInputs::read(&code, loc, breakpoints, cell_id.is_some());

                match parse_result {
                    Ok(ParseResult::Success(inputs)) => {
                        self.pending_inputs = inputs;
                    },
                    Ok(ParseResult::SyntaxError(message)) => {
                        return Some(ConsoleResult::Error(message));
                    },
                    Err(err) => {
                        return Some(ConsoleResult::Error(format!(
                            "Error while parsing input: {err:?}"
                        )));
                    },
                }

                // Notify frontend about any breakpoints marked invalid during annotation.
                // Remove disabled breakpoints.
                if let Some(path) = &path {
                    dap_guard.notify_invalid_breakpoints(path);
                    dap_guard.remove_disabled_breakpoints(path);
                }

                drop(dap_guard);

                // Evaluate first expression if there is one
                if let Some(input) = self.pop_pending() {
                    Some(self.handle_pending_input(input, buf, buflen))
                } else if self.debug_is_debugging &&
                    !harp::options::get_option_bool("browserNLdisabled")
                {
                    // Empty input in the debugger counts as `n` unless
                    // `browserNLdisabled` is TRUE. This matches RStudio
                    // and base R behaviour.
                    // https://github.com/posit-dev/ark/issues/1006
                    Some(self.debug_forward_command(buf, buflen, String::from("n")))
                } else {
                    // Otherwise we got an empty input, e.g. `""` and there's
                    // nothing to do. Close active request.
                    self.handle_active_request(
                        &info.input_prompt,
                        &harp::get_continuation_prompt(),
                        ConsoleValue::Success(Default::default()),
                    );

                    // And return to event loop
                    None
                }
            },

            ConsoleInput::EndOfFile => Some(ConsoleResult::Disconnected),
        }
    }

    /// Handles user input requests (e.g., readline, menu) and special prompts.
    /// Runs the ReadConsole event loop until a reply comes in.
    fn handle_input_request(
        &mut self,
        info: &PromptInfo,
        buf: *mut c_uchar,
        buflen: c_int,
    ) -> ConsoleResult {
        let Some(originator) = self
            .active_request
            .as_ref()
            .map(|req| req.originator.clone())
        else {
            // Invalid input request, propagate error to R
            return self.handle_invalid_input_request(buf, buflen);
        };

        // Flush any buffered autoprint output as stream stdout so it
        // appears in the console before the input prompt. This happens
        // when `readline()` or `menu()` is called during auto-print of
        // an object (e.g. a print method that asks a question).
        let autoprint = std::mem::take(&mut self.autoprint_output);
        if !autoprint.is_empty() {
            self.emit_stdout(autoprint);
        }

        // Send pending plot changes before the prompt. The request is still
        // active, so they are parented to it.
        self.graphics_on_input_request();

        // Send request to frontend. We'll wait for an `input_reply`
        // from the frontend in the event loop in `read_console()`.
        // The active request remains active.
        self.request_input(originator, String::from(&info.input_prompt));

        // Run the event loop, waiting for stdin replies but not execute requests
        self.run_event_loop(info, buf, buflen, WaitFor::InputReply)
    }

    fn handle_pending_input(
        &mut self,
        input: PendingInput,
        buf: *mut c_uchar,
        buflen: c_int,
    ) -> ConsoleResult {
        // Default: Mark evaluation as transient.
        // This only has an effect if we're debugging.
        // https://github.com/posit-dev/positron/issues/3151
        self.debug_transient_eval = true;

        if self.debug_is_debugging {
            // Try to interpret this pending input as a symbol (debug commands
            // are entered as symbols).
            if let Ok(sym) = harp::RSymbol::new(input.expr.sexp) {
                let mut sym = String::from(sym);

                // When stopped at an exception breakpoint or pause, the top
                // frame is the hidden handler that called `browser()`. Remap
                // "step over" to "step out" so the user leaves the handler
                // frame instead of stepping through internal code.
                if sym == "n" &&
                    matches!(
                        self.debug_stopped_reason,
                        Some(DebugStoppedReason::Condition { .. } | DebugStoppedReason::Pause)
                    )
                {
                    sym = String::from("f");
                }

                if DEBUG_COMMANDS.contains(&&sym[..]) {
                    return self.debug_forward_command(buf, buflen, sym);
                }
            }
        }

        ConsoleResult::NewPendingInput(input)
    }

    /// Forward a debug command to R's base REPL.
    fn debug_forward_command(
        &mut self,
        buf: *mut c_uchar,
        buflen: c_int,
        cmd: String,
    ) -> ConsoleResult {
        debug_assert!(
            DEBUG_COMMANDS.contains(&&cmd[..]),
            "Expected a debug command, got: {cmd}"
        );

        if cmd == "s" {
            // Disable JIT before stepping in to prevent the confusing
            // experience of stepping into `compiler` internals.
            // https://github.com/posit-dev/positron/issues/11890
            match harp::parse_eval_base("compiler::enableJIT(0L)").and_then(i32::try_from) {
                Ok(old) => self.debug_jit_level = Some(old),
                Err(err) => log::error!("Failed to disable JIT: {err:?}"),
            }
        }

        if DEBUG_COMMANDS_CONTINUE.contains(&&cmd[..]) {
            // Navigation commands are not transient evals.
            self.debug_transient_eval = false;
        }

        // Forward the command to R's base REPL.
        // Unwrap safety: A debug command fits in the buffer.
        Self::on_console_input(buf, buflen, cmd).unwrap();
        ConsoleResult::NewInput
    }

    fn pop_pending(&mut self) -> Option<PendingInput> {
        let pending_inputs = self.pending_inputs.as_mut()?;

        let Some(input) = pending_inputs.pop() else {
            self.pending_inputs = None;
            return None;
        };

        if pending_inputs.is_empty() {
            self.pending_inputs = None;
        }

        Some(input)
    }

    // SAFETY: Call this from a POD frame. Inputs must be protected.
    unsafe fn eval(
        &self,
        expr: libr::SEXP,
        srcref: libr::SEXP,
        buf: *mut c_uchar,
        buflen: c_int,
        is_debugging: bool,
    ) {
        // SAFETY: This may jump in case of error, keep this POD
        unsafe {
            let frame = libr::Rf_protect(self.eval_frame().sexp);

            // The global source reference is stored in this global variable by
            // the R REPL before evaluation. We do the same here.
            let old_srcref = libr::Rf_protect(libr::get(libr::R_Srcref));
            libr::set(libr::R_Srcref, srcref);

            // Beware: this may throw an R longjump.
            let value = if is_debugging {
                // When debugging, install our error handler as a local calling
                // handler so it fires before R's own error handler. This ensures
                // proper backtrace capturing and, when error exception breakpoints
                // are enabled, correct stopped reason for the DAP event. We could
                // eventually set our error handler in this way for all evals, but
                // for now make it conditional on debugging as this is a new
                // approach.
                let mut body_data = EvalBodyData { expr, frame };
                with_calling_error_handler(
                    eval_body_callback,
                    &mut body_data as *mut _ as *mut c_void,
                    eval_error_callback,
                    std::ptr::null_mut(),
                )
            } else {
                libr::Rf_eval(expr, frame)
            };
            libr::Rf_protect(value);

            // Restore `R_Srcref`, necessary at least to avoid messing with
            // DAP's last frame info
            libr::set(libr::R_Srcref, old_srcref);

            // Store in the base environment for robust access from (almost) any
            // evaluation environment. We only require the presence of `::` so
            // we can reach into base. Note that unlike regular environments
            // which are stored in pairlists or hash tables, the base environment
            // is stored in the `value` field of symbols, i.e. their "CDR".
            libr::SETCDR(r_symbol!(".ark_last_value"), value);

            libr::Rf_unprotect(3);
            value
        };

        // Back in business, Rust away
        let code = if unsafe { libr::get(libr::R_Visible) == 1 } {
            String::from("base::.ark_last_value")
        } else {
            String::from("base::invisible(base::.ark_last_value)")
        };

        // Unwrap safety: The input always fits in the buffer
        Self::on_console_input(buf, buflen, code).unwrap();
    }

    /// Resolve the frame in which to evaluate the current expression.
    /// Uses the debug-selected frame if one has been set, otherwise the
    /// captured environment from `read_console_env_stack`.
    fn eval_frame(&self) -> harp::RObject {
        let Some(frame_id) = self.debug_selected_frame_id.get() else {
            return self.eval_env();
        };

        let state = self.debug_dap.lock().unwrap();
        match state.frame_env(Some(frame_id)) {
            Ok(env) => harp::RObject::view(env),
            Err(err) => {
                log::warn!("Failed to resolve selected frame {frame_id}: {err}");
                self.eval_env()
            },
        }
    }

    /// Handle an `input_request` received outside of an `execute_request` context
    ///
    /// We believe it is always invalid to receive an `input_request` that isn't
    /// nested within an `execute_request`. However, this can happen at R
    /// startup when sourcing an `.Rprofile` that calls `readline()` or `menu()`.
    /// Both of these are explicitly forbidden by `?Startup` in R as
    /// "interaction with the user during startup", so when we detect this
    /// invalid `input_request` case we throw an R error and assume that it
    /// came from a `readline()` or `menu()` call during startup.
    ///
    /// We make a single exception for renv `activate.R` scripts, because it is easy for
    /// them to get outdated, and we want them to at least be able to start up:
    /// - In renv >=1.0.9, renv never calls `readline()` from within `.Rprofile` and
    ///   everything works as it should.
    /// - In renv 1.0.2 to 1.0.8, renv calls `readline()` using `renv:::ask()`, and we
    ///   return `"n"` immediately rather than letting the user respond.
    /// - In renv <=1.0.1, renv calls `readline()` using `renv:::menu()`, and we
    ///   return `"Leave project library empty"` immediately rather than letting the user
    ///   respond.
    ///
    /// https://github.com/rstudio/renv/pull/1915
    /// https://github.com/posit-dev/positron/issues/2070
    /// https://github.com/rstudio/renv/blob/5d0d52c395e569f7f24df4288d949cef95efca4e/inst/resources/activate.R#L85-L87
    fn handle_invalid_input_request(&self, buf: *mut c_uchar, buflen: c_int) -> ConsoleResult {
        if let Some(input) = Self::renv_autoloader_reply() {
            log::warn!("Detected `readline()` call in renv autoloader. Returning `'{input}'`.");
            match Self::on_console_input(buf, buflen, input) {
                Ok(()) => return ConsoleResult::NewInput,
                Err(err) => return ConsoleResult::Error(format!("{err}")),
            }
        }

        log::warn!("Detected invalid `input_request` outside an `execute_request`. Preparing to throw an R error.");

        let message = ["Can't request input from the user at this time.",
            "Are you calling `readline()` or `menu()` from an `.Rprofile` or `.Rprofile.site` file? If so, that is the issue and you should remove that code."].join("\n");

        ConsoleResult::Error(message)
    }

    fn handle_invalid_input_request_after_error(&self) -> ConsoleResult {
        log::warn!("Detected invalid `input_request` after error (probably from `getOption('error')`). Preparing to throw an R error.");

        let message = [
            "Can't request input from the user at this time.",
            "Are you calling `readline()` or `menu()` from `options(error = )`?",
        ]
        .join("\n");

        ConsoleResult::Error(message)
    }

    /// Load `fallback_sources` with this stack's text sources
    /// @returns Map of `source` -> `source_reference` used for frames that don't have
    /// associated files (i.e. no `srcref` attribute). The `source` is the key to
    /// ensure that we don't insert the same function multiple times, which would result
    /// in duplicate virtual editors being opened on the client side.
    pub(super) fn load_fallback_sources(
        &mut self,
        stack: &[console_debug::FrameInfo],
    ) -> HashMap<String, String> {
        let mut sources = HashMap::new();

        for frame in stack.iter() {
            if let console_debug::FrameSource::Text(source) = &frame.source {
                let uri = Self::ark_debug_uri(self.debug_session_index, &frame.source_name, source);

                if self.has_virtual_document(&uri) {
                    continue;
                }

                self.insert_virtual_document(uri.clone(), source.clone());
                sources.insert(source.clone(), uri);
            }
        }

        sources
    }

    pub(super) fn clear_fallback_sources(&mut self) {
        // Find and close URIs associated with debug sessions. We go in two
        // steps here because we can't remove stuff from
        // `self.lsp_virtual_documents` while borrowing it to loop over it.
        let mut debug_uris = Vec::new();
        for uri in self.lsp_virtual_documents.keys() {
            if Self::is_ark_debug_path(uri) {
                debug_uris.push(uri.clone());
            }
        }

        for uri in debug_uris {
            self.remove_virtual_document(uri);
        }
    }

    fn renv_autoloader_reply() -> Option<String> {
        let is_autoloader_running = harp::get_option("renv.autoloader.running")
            .try_into()
            .unwrap_or(false);

        if !is_autoloader_running {
            return None;
        }

        if Self::is_renv_1_0_1_or_earlier()? {
            // Response to specific `renv:::menu()` call
            Some(String::from("Leave project library empty"))
        } else {
            // Response to `renv:::ask()` call
            Some(String::from("n"))
        }
    }

    fn is_renv_1_0_1_or_earlier() -> Option<bool> {
        let result = match RFunction::from("is_renv_1_0_1_or_earlier").call_in(ARK_ENVS.positron_ns)
        {
            Ok(result) => result,
            Err(error) => {
                log::error!("Failed to call `is_renv_1_0_1_or_earlier()`: {error:?}");
                return None;
            },
        };

        let result: bool = match result.try_into() {
            Ok(result) => result,
            Err(error) => {
                log::error!(
                    "Failed to convert result of `is_renv_1_0_1_or_earlier()` to bool: {error:?}"
                );
                return None;
            },
        };

        Some(result)
    }

    fn handle_input_reply(
        &self,
        reply: amalthea::Result<InputReply>,
        buf: *mut c_uchar,
        buflen: c_int,
    ) -> ConsoleResult {
        match reply {
            Ok(input) => {
                let input = convert_line_endings(&input.value, LineEnding::Posix);
                match Self::on_console_input(buf, buflen, input) {
                    Ok(()) => ConsoleResult::NewInput,
                    Err(err) => ConsoleResult::Error(format!("{err:?}")),
                }
            },
            Err(err) => ConsoleResult::Error(format!("{err:?}")),
        }
    }

    /// Handle a task
    ///
    /// The log message helps monitor excessively long-running tasks.
    fn handle_task(&mut self, mut task: QueuedRTask) {
        // For Sync tasks (i.e. only `r_task()`s), we want to log excessive waiting,
        // because we are blocking the calling thread
        if matches!(task, QueuedRTask::Sync(_)) {
            if let Some(start_info) = task.start_info_mut() {
                if start_info.start_time.elapsed() > std::time::Duration::from_millis(50) {
                    start_info.span.in_scope(|| {
                        tracing::info!(
                            "{} milliseconds wait before running task.",
                            start_info.start_time.elapsed().as_millis()
                        )
                    });
                }

                // Reset timer, next time we'll log how long the task took
                start_info.start_time = std::time::Instant::now();
            }
        }

        let finished_task_info = self.handle_task_inner(task);

        if let Some(info) = finished_task_info {
            if info.elapsed() > std::time::Duration::from_millis(50) {
                info.span.in_scope(|| {
                    log::info!("task took {} milliseconds.", info.elapsed().as_millis());
                })
            }
        }
    }

    /// Returns start information when the task has been completed
    fn handle_task_inner(&mut self, task: QueuedRTask) -> Option<RTaskStartInfo> {
        // Background tasks can't take any user input, so we set R_Interactive
        // to 0 to prevent `readline()` from blocking the task.
        let _interactive = harp::raii::RLocalInteractive::new(false);

        match task {
            QueuedRTask::Sync(task) => {
                // Immediately let caller know we have started so it can set up the
                // timeout
                if let Some(ref status_tx) = task.status_tx {
                    status_tx.send(RTaskStatus::Started).unwrap();
                }

                // When the caller recovers panics, `task.fun` enters a panic
                // boundary on this thread. An R error escaping it longjumps to
                // `r_sandbox()` over that boundary's guard, so restore the state
                // from this frame, which the jump doesn't cross.
                let _boundary = panic::preserve_boundary();
                let result = task.start_info.span.in_scope(|| r_sandbox(task.fun));

                // Unblock caller via the notification channel
                if let Some(ref status_tx) = task.status_tx {
                    status_tx.send(RTaskStatus::Finished(result)).unwrap()
                }

                Some(task.start_info)
            },

            QueuedRTask::Async(task) => {
                let id = Uuid::new_v4();
                let waker = Arc::new(r_task::RTaskWaker {
                    id,
                    tasks_tx: task.tasks_tx.clone(),
                    start_info: task.start_info,
                });
                self.poll_task(Some(task.fut), waker)
            },

            QueuedRTask::Parked(waker) => self.poll_task(None, waker),
        }
    }

    fn poll_task(
        &mut self,
        fut: Option<BoxFuture<'static, ()>>,
        waker: Arc<r_task::RTaskWaker>,
    ) -> Option<r_task::RTaskStartInfo> {
        let tick = std::time::Instant::now();

        let (mut fut, mut start_info) = match fut {
            Some(fut) => (fut, waker.start_info.clone()),
            None => {
                let (fut, start_info, suspended_capture) =
                    self.pending_futures.remove(&waker.id).unwrap();
                // Restore `captured_output` that was suspended when this
                // future last yielded, so the future's `ConsoleOutputCapture`
                // can continue accumulating into it.
                if suspended_capture.is_some() {
                    stdext::soft_assert!(self.captured_output.is_none());
                    self.captured_output = suspended_capture;
                }
                (fut, start_info)
            },
        };

        let awaker = waker.clone().into();
        let ctxt = &mut std::task::Context::from_waker(&awaker);

        match waker
            .start_info
            .span
            .in_scope(|| r_sandbox(|| fut.as_mut().poll(ctxt)).unwrap())
        {
            Poll::Ready(()) => {
                start_info.bump_elapsed(tick.elapsed());
                Some(start_info)
            },
            Poll::Pending => {
                start_info.bump_elapsed(tick.elapsed());
                // Suspend `captured_output` so that console output during
                // evaluation (e.g. debug messages) goes to IOPub instead of
                // being swallowed by a pending task's capture buffer.
                let suspended_capture = self.captured_output.take();
                self.pending_futures
                    .insert(waker.id, (fut, start_info, suspended_capture));
                None
            },
        }
    }

    fn handle_kernel_request(&mut self, req: KernelRequest) {
        log::trace!("Received kernel request {req:?}");

        match req {
            KernelRequest::CommOpen {
                comm_id,
                comm_name,
                outgoing_tx,
                handler,
                done_tx,
            } => {
                self.comm_open_frontend(comm_id, &comm_name, outgoing_tx, handler);
                done_tx.send(()).log_err();
            },
            KernelRequest::CommMsg {
                comm_id,
                msg,
                originator,
                done_tx,
            } => {
                self.comm_msg_originator = Some(*originator);
                self.comm_handle_msg(&comm_id, msg);
                self.comm_msg_originator = None;
                done_tx.send(()).log_err();
            },
            KernelRequest::CommClose { comm_id, done_tx } => {
                self.comm_handle_close(&comm_id);
                done_tx.send(()).log_err();
            },
        };
    }

    /// Copy console input into R's internal input buffer
    ///
    /// Supposedly `buflen` is "the maximum length, in bytes, including the
    /// terminator". In practice it seems like R adds 1 extra byte on top of
    /// this when allocating the buffer, but we don't abuse that.
    /// https://github.com/wch/r-source/blob/20c9590fd05c54dba6c9a1047fb0ba7822ba8ba2/src/include/Defn.h#L1863-L1865
    ///
    /// Due to `buffer_console_input()`, we should only ever write 1 line of
    /// console input to R's internal buffer at a time. R calls
    /// `read_console()` back if it needs more input, allowing us to provide
    /// the next line.
    ///
    /// In the case of receiving too much input within a SINGLE line, we
    /// propagate up an informative `amalthea::Error::InvalidConsoleInput`
    /// error, which is turned into an R error and thrown in a POD context.
    /// This is a fairly pathological case that we never expect to occur.
    fn on_console_input(
        buf: *mut c_uchar,
        buflen: c_int,
        mut input: String,
    ) -> amalthea::Result<()> {
        let buflen = buflen as usize;

        if buflen < 2 {
            // Pathological case. A user wouldn't be able to do anything useful anyways.
            panic!("Console input `buflen` must be >=2.");
        }

        // Leave room for final `\n` and `\0` terminator
        let buflen = buflen - 2;

        if input.len() > buflen {
            log::error!("Console input too large for buffer, throwing R error.");
            return Err(Self::buffer_overflow_error());
        }

        // Push `\n`
        input.push('\n');

        // Push `\0` (automatically, as it converts to a C string)
        let input = CString::new(input).unwrap();

        unsafe {
            libc::strcpy(buf as *mut c_char, input.as_ptr());
        }

        Ok(())
    }

    fn console_input(buf: *mut c_uchar, _buflen: c_int) -> String {
        unsafe {
            let cstr = CStr::from_ptr(buf as *const c_char);
            cstr.to_string_lossy().into_owned()
        }
    }

    // Hitting this means a SINGLE line from the user was longer than the buffer size (>4000 characters)
    fn buffer_overflow_error() -> amalthea::Error {
        Error::InvalidConsoleInput(String::from(
            "Can't pass console input on to R, a single line exceeds R's internal console buffer size."
        ))
    }

    fn prepare_execute_reply(
        exec_count: u32,
        value: ConsoleValue,
    ) -> (amalthea::Result<ExecuteReply>, Option<IOPubMessage>) {
        log::trace!("Completing execution after receiving prompt");

        match value {
            ConsoleValue::Success(data) => {
                let reply = Ok(ExecuteReply {
                    status: Status::Ok,
                    execution_count: exec_count,
                    user_expressions: json!({}),
                });

                let result = if !data.is_empty() {
                    Some(IOPubMessage::ExecuteResult(ExecuteResult {
                        execution_count: exec_count,
                        data: serde_json::Value::Object(data),
                        metadata: json!({}),
                    }))
                } else {
                    None
                };

                (reply, result)
            },

            ConsoleValue::Error(exception) => {
                let reply = Err(amalthea::Error::ShellErrorExecuteReply(
                    exception.clone(),
                    exec_count,
                ));
                let result = IOPubMessage::ExecuteError(ExecuteError { exception });

                (reply, Some(result))
            },
        }
    }

    /// Sends a `Wait` message to IOPub, which responds when the IOPub thread
    /// actually processes the message, implying that all other IOPub messages
    /// in front of this one have been forwarded on to the frontend.
    /// TODO: Remove this when we can, see `request_input()` for rationale.
    fn wait_for_empty_iopub(&self) {
        let (wait_tx, wait_rx) = bounded::<()>(1);

        let message = IOPubMessage::Wait(Wait { wait_tx });

        if let Err(error) = self.iopub_tx.send(message) {
            log::error!("Failed to send wait request to iopub: {error:?}");
            return;
        }

        if let Err(error) = wait_rx.recv() {
            log::error!("Failed to receive wait reply from iopub: {error:?}");
        }
    }

    /// Request input from frontend in case code like `readline()` is
    /// waiting for input
    fn request_input(&self, originator: Originator, prompt: String) {
        // TODO: We really should not have to wait on IOPub to be cleared, but
        // if an IOPub `'stream'` message arrives on the frontend while an input
        // request is being handled, it currently breaks the Console. We should
        // remove `wait_on_empty_iopub()` once this is fixed:
        // https://github.com/posit-dev/positron/issues/1700
        // https://github.com/posit-dev/amalthea/pull/131
        self.wait_for_empty_iopub();

        // TODO: Remove this too. Unfortunately even if we wait for the IOPub
        // queue to clear, that doesn't guarantee the frontend has processed
        // all of the messages in the queue, only that they have been send over.
        // So the input request (sent over the stdin socket) can STILL arrive
        // before all of the IOPub messages have been processed by the frontend.
        std::thread::sleep(std::time::Duration::from_millis(100));

        unwrap!(
            self.stdin_request_tx
            .send(StdInRequest::Input(ShellInputRequest {
                originator,
                request: InputRequest {
                    prompt,
                    password: false,
                },
            })),
            Err(err) => panic!("Could not send input request: {}", err)
        )
    }

    /// Check if we need to auto-step through injected code.
    ///
    /// If debugger is active, to prevent injected expressions from
    /// interfering with debug-stepping, we might need to automatically step
    /// over to the next statement by returning `n` to R. Two cases:
    /// - We've just stopped due to an injected breakpoint. In this case
    ///   we're in the `.ark_breakpoint()` function and can look at the current
    ///   `sys.function()` to detect this.
    /// - We've just stepped to another injected breakpoint. In this case we
    ///   look whether our sentinel `.ark_auto_step()` was emitted by R as part
    ///   of the `Debug at` output.
    ///
    /// Returns `Some(ConsoleResult::NewInput)` if auto-stepping, `None` otherwise.
    ///
    /// TODO: Should set a flag in the Console state to prevent WriteConsole
    /// emission during these intermediate states.
    fn maybe_auto_step(&mut self, buf: *mut c_uchar, buflen: c_int) -> Option<ConsoleResult> {
        // Did we just step onto an injected call (breakpoint or verify)?
        let at_auto_step = matches!(
            &self.debug_call_text,
            Some(DebugCallText::DebugAt(text))
                if text.trim_start().starts_with("base::.ark_auto_step")
        );

        // Are we stopped by an injected breakpoint
        let in_injected_breakpoint = harp::r_current_function().inherits("ark_breakpoint");

        if in_injected_breakpoint || at_auto_step {
            let kind = if in_injected_breakpoint { "in" } else { "at" };
            log::trace!("Auto-step expression reached ({kind}), moving to next expression");

            self.debug_transient_eval = false;

            Self::on_console_input(buf, buflen, String::from("n")).unwrap();
            return Some(ConsoleResult::NewInput);
        }

        None
    }

    /// Invoked by R to write output to the console.
    fn write_console(buf: *const c_char, _buflen: i32, otype: i32) {
        let console = Console::get_mut();

        if let Some(captured) = &mut console.captured_output {
            let content = console_to_utf8(buf).unwrap();
            captured.push_str(&content);
            return;
        }

        let content = match console_to_utf8(buf) {
            Ok(content) => content,
            Err(err) => panic!("Failed to read from R buffer: {err:?}"),
        };

        if !Console::is_initialized() {
            // During init, consider all output to be part of the startup banner
            match console.banner.as_mut() {
                Some(banner) => banner.push_str(&content),
                None => console.banner = Some(content),
            }
            return;
        }

        let stream = if otype == 0 {
            Stream::Stdout
        } else {
            Stream::Stderr
        };

        // If active execution request is silent don't broadcast
        // any output
        if let Some(ref req) = console.active_request {
            if req.request.silent {
                return;
            }
        }

        if stream == Stream::Stdout && is_auto_printing() {
            // If we are at top-level, we're handling visible output auto-printed by
            // the R REPL. We accumulate this output (it typically comes in multiple
            // parts) so we can emit it later on as part of the execution reply
            // message sent to Shell, as opposed to an Stdout message sent on IOPub.
            //
            // However, if autoprint is dealing with an intermediate expression
            // (i.e. `a` and `b` in `a\nb\nc`), we should emit it on IOPub. We
            // only accumulate autoprint output for the very last expression. The
            // way to distinguish between these cases is whether there are still
            // lines of input pending. In that case, that means we are on an
            // intermediate expression.
            //
            // Note that we implement this behaviour (streaming autoprint results of
            // intermediate expressions) specifically for Positron, and specifically
            // for versions that send multiple expressions selected by the user in
            // one request. Other Jupyter frontends do not want to see output for
            // these intermediate expressions. And future versions of Positron will
            // never send multiple expressions in one request
            // (https://github.com/posit-dev/positron/issues/1326).
            //
            // Note that warnings emitted lazily on stdout will appear to be part of
            // autoprint. We currently emit them on stderr, which allows us to
            // differentiate, but that could change in the future:
            // https://github.com/posit-dev/positron/issues/1881

            // Handle last expression. Accumulate for `execute_result` if any.
            // We don't filter here: debug messages that go through autoprint
            // (e.g., "Called from:" at top level) are cleared when we detect
            // a browser prompt at ReadConsole time. This avoids suppressing
            // user output from print methods that happen to match a prefix.
            if console.pending_inputs.is_none() {
                console.autoprint_output.push_str(&content);
                return;
            }

            // In notebooks, we don't emit results of intermediate expressions
            if console.session_mode == SessionMode::Notebook {
                return;
            }

            // In Positron, fall through if we have pending input. This allows
            // autoprint output for intermediate expressions to be emitted on
            // IOPub.
        }

        if stream == Stream::Stderr {
            // Flush any buffered stdout so it appears before this stderr
            if let Some(text) = console.debug_filter.flush() {
                console.emit_stdout(text);
            }

            // Now emit Stderr message
            let message = IOPubMessage::Stream(StreamOutput {
                name: stream,
                text: content,
            });
            console.iopub_tx.send(message).unwrap();
            return;
        }

        let emits = console.debug_filter.feed(&content);
        for text in emits {
            console.emit_stdout(text);
        }
    }

    fn emit_stdout(&mut self, text: String) {
        let message = IOPubMessage::Stream(StreamOutput {
            name: Stream::Stdout,
            text,
        });
        self.iopub_tx.send(message).unwrap();
    }

    /// Invoked by R to change busy state
    fn busy(&mut self, which: i32) {
        // Ensure signal handlers are initialized.
        //
        // Does nothing on Windows.
        //
        // We perform this awkward dance because R tries to set and reset
        // the interrupt signal handler here, using 'signal()':
        //
        // https://github.com/wch/r-source/blob/e7a21904029917a63b4717b53a173b01eeabcc7b/src/unix/sys-std.c#L171-L178
        //
        // However, it seems like this can cause the old interrupt handler to be
        // 'moved' to a separate thread, such that interrupts end up being handled
        // on a thread different from the R execution thread. At least, on macOS.
        initialize_signal_handlers();

        // Compute busy state
        let busy = which != 0;

        // Send updated state to the frontend over the UI comm
        if let Some(ui) = self.ui_comm() {
            ui.busy(busy);
        }
    }

    /// Invoked by R to show a message to the user.
    fn show_message(&self, buf: *const c_char) {
        let message = unsafe { CStr::from_ptr(buf) };
        let message = message.to_str().unwrap().to_string();

        if let Some(ui) = self.ui_comm() {
            ui.show_message(message);
        } else {
            // Should we emit the message in the Console?
            log::info!("`show_message`: {message}")
        }
    }

    fn run_activity_handlers() {
        crate::sys::console::run_activity_handlers();
    }

    /// Invoke `R_ProcessEvents()`
    ///
    /// Called at regular intervals while idling in the event loop for two reasons:
    /// - To invoke our [Self::interrupt_events()] hook (see below for how), which is
    ///   used for draining `debug_filter` for long computations, and for our timeout
    ///   check. This is the most important reason.
    /// - To invoke some additional tasks that `R_ProcessEvents()` calls for us, like
    ///   `R_Tcl_do()` (see below for full set of tasks).
    ///
    /// R itself will separately call `R_ProcessEvents()` at regular times. The most
    /// important is via `R_CheckUserInterrupt()`, which also causes
    /// [Self::interrupt_events()] to get called.
    ///
    /// Here is the platform specific call chain of `R_ProcessEvents()`, which shows how
    /// it eventually calls our [Self::interrupt_events()] hook:
    ///
    /// Unix <https://github.com/wch/r-source/blob/bcc8ef9/src/unix/sys-unix.c#L1168-L1181>:
    /// - Calls `ptr_R_ProcessEvents()`, we don't set this, but Quartz is known to
    /// - Calls `R_PolledEvents()`, bound to [Self::interrupt_events()]
    /// - Calls `R_CheckTimeLimits()`
    ///
    /// Windows <https://github.com/wch/r-source/blob/bcc8ef9/src/gnuwin32/system.c#L123-L158>:
    /// - Calls graphapp's `doevent()` (though this is for Rgui, so not useful for Ark)
    /// - Calls `R_CheckTimeLimits()`
    /// - If `UserBreak=true`, sets it to `false` and calls `onintr()`. Never the case
    ///   for us, since `run_event_loop()` always sets `set_interrupts_pending(false)`.
    /// - Calls `ptr_R_ProcessEvents()`, bound to [Self::interrupt_events()] via
    ///   `Rp->Callback`
    /// - Calls `R_Tcl_do()` (tcltk does seem to have basic functionality in Ark, i.e.
    ///   `tcltk::tkmessageBox()` seems to work correctly)
    fn run_process_events() {
        unsafe { R_ProcessEvents() };
    }

    /// Interrupt time event hook invoked by `R_ProcessEvents()` on Windows and
    /// `R_PolledEvents()` on Unix
    ///
    /// This hook is run at regular intervals in `run_event_loop()` via
    /// [Self::run_process_events()], see that for details.
    ///
    /// It is also called at interrupt time via `R_CheckUserInterrupt()` calling
    /// `R_ProcessEvents()`. This is the ONLY place we run our code at interrupt time
    /// (i.e. in the middle of an R evaluation), so we must be very careful about what we
    /// run here. Ideally we keep any R API access here to the absolute minimum, and it
    /// should be very carefully analyzed. We currently use this to flush buffered debug
    /// output from long running computations to avoid silently swallowing it for too
    /// long.
    /// https://github.com/wch/r-source/blob/fe64b85/src/main/errors.c#L141-L159
    ///
    /// Ideally we'd set the same hook on all platforms, but we have the following
    /// restrictions:
    /// - Can't use `R_PolledEvents()` on Windows, as it doesn't exist
    /// - Can't use `R_ProcessEvents()` on Unix, as `ptr_R_ProcessEvents` is taken over
    ///   by some packages instead, like Quartz, and we break them if we take this hook.
    ///
    /// So instead we are left with this non-ideal scenario where our interrupt time
    /// events run on slightly different hooks across OSes, but the most important thing
    /// is that `R_CheckUserInterrupt()` runs us regardless of OS.
    ///
    /// It's also worth noting that tcltk takes over `R_PolledEvents()` on Unix at
    /// initialization time, but does so in a way that it still calls the "old handler",
    /// i.e. us, after performing its own event tasks. It seems like this works, unlike
    /// the Quartz scenario.
    /// https://github.com/wch/r-source/blob/fe64b85/src/library/tcltk/src/tcltk_unix.c#L82-L102
    fn interrupt_events(&mut self) {
        // Check stream filter timeout to handle long computations between
        // WriteConsole calls. Timeout means we didn't reach ReadConsole to
        // confirm debug output within a reasonable amount of time, so
        // accumulated content is emitted. This allows user code to produce
        // output that looks like debug lines emitted by R without them getting
        // filtered out or held up too long.
        if let Some(text) = self.debug_filter.check_timeout() {
            self.emit_stdout(text);
        }

        // Interrupt any in-flight evaluation (e.g. a Watch pane expression) that
        // has outlived its timeout.
        crate::timeout::check_timeout();
    }

    pub(super) fn eval_env(&self) -> RObject {
        self.read_console_env_stack
            .borrow()
            .last()
            .cloned()
            .unwrap_or_else(|| R_ENVS.global.into())
    }

    fn read_console_enter(&mut self, env: RObject) {
        // Restore JIT level after a step-into command
        if let Some(level) = self.debug_jit_level.take() {
            if let Err(err) = harp::parse_eval_base(&format!("compiler::enableJIT({level}L)")) {
                log::error!("Failed to restore JIT level: {err:?}");
            }
        }

        // Track nesting depth of ReadConsole REPLs
        self.read_console_depth
            .set(self.read_console_depth.get() + 1);

        // Reset flag that helps us figure out when a nested REPL returns
        self.read_console_nested_return.set(false);

        // Reset flag that helps us figure out when an error occurred and needs
        // a reset of `R_EvalDepth` and friends
        self.read_console_threw_error.set(true);

        // Push current frame environment
        self.read_console_env_stack.borrow_mut().push(env);
    }

    fn read_console_exit(&mut self) {
        // If an error longjumped out of our eval, schedule a recovery
        // iteration so R can restore its internal state
        if self.last_error.is_some() && self.read_console_threw_error.get() {
            self.read_console_threw_error.set(false);
            self.read_console_pending_action
                .set(ReadConsolePendingAction::RecoverFromError);
        }

        // We're exiting, decrease depth of nested consoles
        self.read_console_depth
            .set(self.read_console_depth.get() - 1);

        // Restore current frame
        self.read_console_env_stack.borrow_mut().pop();

        // Set flag so that parent read console, if any, can detect that a
        // nested console returned (if it indeed returns instead of looping for
        // another iteration)
        self.read_console_nested_return.set(true);

        // Always stop debug session when yielding back to R. This prevents
        // the debug toolbar from lingering in situations like:
        //
        // ```r
        // { local(browser()); Sys.sleep(10) }
        // ```
        //
        // For a more practical example see Shiny app example in
        // https://github.com/rstudio/rstudio/pull/14848
        self.debug_stop();
    }

    pub(crate) fn set_debug_selected_frame_id(&mut self, frame_id: Option<i64>) {
        self.debug_selected_frame_id.set(frame_id);

        // Signal listeners (e.g. the Variables pane) that they can update state
        if frame_id.is_some() {
            EVENTS.environment_changed.emit(());
            self.comm_notify_environment_changed(&EnvironmentChanged::FrameSelected);
        }
    }

    fn is_browser_prompt(&self, prompt: *const c_char) -> bool {
        let prompt_str = unsafe { std::ffi::CStr::from_ptr(prompt) }.to_string_lossy();
        RE_DEBUG_PROMPT.is_match(&prompt_str)
    }
}

// LSP inputs generated by `ReadConsole`.
pub(crate) fn console_inputs() -> anyhow::Result<ConsoleInputs> {
    let installed_packages: Vec<String> = RFunction::new("base", ".packages")
        .param("all.available", true)
        .call()?
        .try_into()?;

    Ok(ConsoleInputs {
        console_scopes: console_scopes(),
        installed_packages,
    })
}

/// Returns global-environment names and one scope for each parent environment.
pub(crate) fn console_scopes() -> Vec<Vec<String>> {
    // TODO: Include the selected debug environment when debugging.
    // https://github.com/posit-dev/positron/issues/3001
    let env = Environment::new(R_ENVS.global.into());
    env.ancestors().map(|env| env.names()).collect()
}

#[cfg_attr(not(test), no_mangle)]
pub(crate) fn selected_env() -> RObject {
    if !Console::is_initialized() {
        return R_ENVS.global.into();
    }
    Console::get().eval_frame()
}

/// Data passed to the eval body callback via `R_withCallingErrorHandler`.
#[repr(C)]
struct EvalBodyData {
    expr: libr::SEXP,
    frame: libr::SEXP,
}

/// Body callback for `R_withCallingErrorHandler` in `Console::eval`.
/// Simply evaluates the expression in the given frame.
unsafe extern "C-unwind" fn eval_body_callback(data: *mut c_void) -> libr::SEXP {
    let data = unsafe { &*(data as *const EvalBodyData) };
    unsafe { libr::Rf_eval(data.expr, data.frame) }
}

/// Error handler callback for `R_withCallingErrorHandler` in `Console::eval`.
/// This fires when an error occurs during evaluation in a debug REPL.
///
/// Calls the R-side `local_error_handler` which delegates to
/// `globalErrorHandler`. If error exception breakpoints are enabled, that
/// enters the error browser first. In all cases it saves the traceback
/// and invokes the abort restart to jump to top level.
unsafe extern "C-unwind" fn eval_error_callback(err: libr::SEXP, _data: *mut c_void) -> libr::SEXP {
    // Call the R-side global error handler which sets the stopped reason,
    // calls `browser()`, saves the backtrace, and invokes the `abort` or
    // `browser` restart.
    unsafe {
        let call = libr::Rf_lang2(r_symbol!(".ps.errors.globalErrorHandler"), err);
        libr::Rf_protect(call);
        libr::Rf_eval(call, ARK_ENVS.positron_ns);
    }

    unreachable!("globalErrorHandler longjumps via invokeRestart")
}

// --- Frontend methods ---
// These functions are hooked up as R frontend methods. They call into our
// global `Console` singleton.

pub extern "C-unwind" fn r_read_console(
    prompt: *const c_char,
    buf: *mut c_uchar,
    buflen: c_int,
    hist: c_int,
) -> i32 {
    // In this entry point we handle two kinds of state:
    // - The number of nested REPLs `read_console_depth`
    // - A bunch of flags that help us reset the calling R REPL
    //
    // The second kind is unfortunate and due to us taking charge of parsing and
    // evaluation. Ideally R would extend their frontend API so that this would
    // only be necessary for backward compatibility with old versions of R.

    let console = Console::get_mut();

    // Propagate an EOF event (e.g. from a Shutdown request). We need to exit
    // from all consoles on the stack to let R shut down with an `exit()`.
    if console.read_console_shutdown.get() {
        return 0;
    }

    // Replaying the display list after a Plots pane resize runs R code at an
    // idle prompt (`recordGraphics()`, grid `makeContent()` methods). If that
    // code opens a nested prompt, for example with `browser()` or a breakpoint,
    // return EOF so the nested REPL exits without waiting for input that the
    // user never asked to give. `R_Interactive` is off during the replay, but
    // that doesn't stop `browser()`.
    //
    // We return EOF rather than a `c` command because the nested REPL runs
    // while the top-level REPL is waiting in `ReadConsole()`. R's REPLs share
    // the `R_ConsoleIob` parse buffer, and a browser command stays in it, so
    // the top-level REPL would then evaluate `c` before the user's next input.
    // On EOF, R's REPL returns before it writes to that buffer.
    if console.device_context().is_replaying() {
        return 0;
    }

    // Close admission before preparing this prompt, including the environment
    // capture round trip below. For a nested call, the enclosing event loop
    // cannot serve try tasks until R returns to its handler and that handler
    // returns to the loop. Admission reopens before an eligible prompt's
    // announcement or when its event loop is about to take a try task.
    TRY_TASKS.close();

    // Handle any pending action from a previous `r_read_console` call.
    // These are multi-step operations that required returning control to R.
    let env: RObject = match console.read_console_pending_action.take() {
        ReadConsolePendingAction::None => {
            // For browser prompts, capture the evaluation environment.
            // There is no way to reliably get this environment via regular
            // evaluation:
            //
            // - Evaluating requires supplying an environment, which
            //   interferes with approaches based on `parent.frame()`.
            // - Looking at the call stack via `sys.frames()` does not work
            //   when the browser is evaluating a promise or some other
            //   C-level `Rf_eval()`.
            //
            // Instead we return an expression to R that basically does
            // `parent.frame()` and stores it in a base symbol.
            if console.is_browser_prompt(prompt) {
                console
                    .read_console_pending_action
                    .set(ReadConsolePendingAction::CaptureEnv);

                let input = String::from("base::.ark_capture_current_environment()");
                Console::on_console_input(buf, buflen, input).unwrap();
                return 1;
            }

            // At top-level: Use global env
            R_ENVS.global.into()
        },

        ReadConsolePendingAction::RecoverFromError => {
            // Evaluate last value so that `base::.Last.value` remains the same
            // after the recovery process
            Console::on_console_input(
                buf,
                buflen,
                String::from("base::invisible(base::.Last.value)"),
            )
            .unwrap();
            return 1;
        },

        ReadConsolePendingAction::ExecuteInput(next_input) => {
            // We've finished evaluating a dummy value to reset state in R's REPL,
            // and are now ready to evaluate the actual input.
            Console::on_console_input(buf, buflen, next_input).unwrap();
            return 1;
        },

        ReadConsolePendingAction::CaptureEnv => {
            // We just evaluated `.ark_capture_current_environment()`.
            // Retrieve the captured environment from base namespace for entry
            // bookkeeping below.
            unsafe {
                let sym = r_symbol!(".ark_current_env");
                let env: RObject = libr::CDR(sym).into();

                // Allow R to GC the environment again
                libr::SETCDR(sym, libr::R_NilValue);

                if r_typeof(env.sexp) == libr::ENVSXP {
                    env
                } else {
                    log::warn!("Failed to capture browser environment, falling back");
                    harp::r_current_frame()
                }
            }
        },
    };

    // Entry bookkeeping: increment depth, set flags, push frame.
    // Cleanup happens in the exit branch of `exec_with_cleanup()`.
    console.read_console_enter(env);

    exec_with_cleanup(
        || {
            let console = Console::get_mut();
            let result = r_read_console_impl(console, prompt, buf, buflen, hist);

            // If we get here, there was no error
            console.read_console_threw_error.set(false);

            result
        },
        || {
            Console::get_mut().read_console_exit();
        },
    )
}

fn r_read_console_impl(
    console: &mut Console,
    prompt: *const c_char,
    buf: *mut c_uchar,
    buflen: c_int,
    hist: c_int,
) -> i32 {
    let result = r_sandbox(|| console.read_console(prompt, buf, buflen, hist));

    // Close before evaluating pending input or returning control to R, since
    // neither path serves try tasks. Use an explicit call rather than a guard
    // because this function must have no destructors when an interrupt
    // longjumps out of it.
    TRY_TASKS.close();

    let result = unwrap!(result, Err(err) => {
        panic!("Unexpected longjump while reading from console: {err:?}");
    });

    // NOTE: Keep this function a "Plain Old Frame" without any
    // destructors. We're longjumping from here in case of interrupt.

    match result {
        ConsoleResult::NewPendingInput(input) => {
            let PendingInput { expr, srcref } = input;

            unsafe {
                // The pointer protection stack is restored by `run_Consoleloop()`
                // after a longjump to top-level, so it's safe to protect here
                // even if the evaluation throws
                let expr = libr::Rf_protect(expr.into());
                let srcref = libr::Rf_protect(srcref.into());

                console.eval(expr, srcref, buf, buflen, console.debug_is_debugging);

                // Check if a nested read_console() just returned. If that's the
                // case, we need to reset the `R_ConsoleIob` by first returning
                // a dummy value causing a `PARSE_NULL` event.
                if console.read_console_nested_return.get() {
                    let next_input = Console::console_input(buf, buflen);
                    console
                        .read_console_pending_action
                        .set(ReadConsolePendingAction::ExecuteInput(next_input));

                    // Evaluating a space causes a `PARSE_NULL` event. Don't
                    // evaluate a newline, that would cause a parent debug REPL
                    // to interpret it as `n`, causing it to exit instead of
                    // being a no-op.
                    Console::on_console_input(buf, buflen, String::from(" ")).unwrap();
                    console.read_console_nested_return.set(false);
                }

                // We verify breakpoints _after_ evaluation is complete. An
                // error will prevent verification.
                console.verify_breakpoints(RObject::from(srcref));

                libr::Rf_unprotect(2);
                1
            }
        },

        ConsoleResult::NewInput => 1,

        ConsoleResult::Disconnected => {
            // Cause parent consoles to shutdown too
            console.read_console_shutdown.set(true);
            0
        },

        ConsoleResult::Interrupt => {
            log::trace!("Interrupting `ReadConsole()`");
            unsafe {
                Rf_onintr();
            }

            // This normally does not return
            log::error!("`Rf_onintr()` did not longjump");
            0
        },

        ConsoleResult::Error(message) => {
            // Save error message in `Console` to avoid leaking memory when
            // `Rf_error()` jumps. Some gymnastics are required to deal with the
            // possibility of `CString` conversion failure since the error
            // message comes from the frontend and might be corrupted.
            console.r_error_buffer = Some(new_cstring(message));
            unsafe { Rf_error(console.r_error_buffer.as_ref().unwrap().as_ptr()) }
        },
    }
}

fn new_cstring(x: String) -> CString {
    CString::new(x).unwrap_or(CString::new("Can't create CString").unwrap())
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C-unwind" fn r_write_console(buf: *const c_char, buflen: i32, otype: i32) {
    if let Err(err) = r_sandbox(|| Console::write_console(buf, buflen, otype)) {
        panic!("Unexpected longjump while writing to console: {err:?}");
    };
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C-unwind" fn r_show_message(buf: *const c_char) {
    Console::get().show_message(buf);
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C-unwind" fn r_busy(which: i32) {
    Console::get_mut().busy(which);
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C-unwind" fn r_suicide(buf: *const c_char) {
    let msg = unsafe { CStr::from_ptr(buf) };
    panic!("Suicide: {}", msg.to_str().unwrap());
}

// `R_PolledEvents()` on Unix and `R_ProcessEvents()` on Windows
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C-unwind" fn r_interrupt_events() {
    if let Err(err) = r_sandbox(|| Console::get_mut().interrupt_events()) {
        panic!("Unexpected longjump while processing events: {err:?}");
    };
}

// This hook is called like a user onLoad hook but for every package to be
// loaded in the session
#[harp::register]
unsafe extern "C-unwind" fn ps_onload_hook(pkg: SEXP, _path: SEXP) -> anyhow::Result<SEXP> {
    // NOTE: `_path` might be NULL for a compat reason, see comments on the R side

    let pkg: String = RObject::view(pkg).try_into()?;

    // Need to reset parent as this might run in the context of another thread's R task
    let _span = tracing::trace_span!(parent: None, "onload_hook", pkg = pkg).entered();

    // Populate fake source refs if needed
    if do_resource_namespaces() {
        r_task::spawn(RTask::idle(async move |_| {
            if let Err(err) = ns_populate_srcref(pkg.clone()).await {
                log::error!("Can't populate srcref for `{pkg}`: {err:?}");
            }
        }));
    }

    Ok(RObject::null().sexp)
}

fn filter_debug_output() -> bool {
    let opt: Option<bool> =
        r_null_or_try_into(harp::get_option("ark.debugger.filter_debug_output"))
            .ok()
            .flatten();
    opt.unwrap_or(true)
}

fn do_resource_namespaces() -> bool {
    // Don't slow down integration tests with srcref generation
    if stdext::IS_TESTING {
        return false;
    }

    let opt: Option<bool> = r_null_or_try_into(harp::get_option("ark.resource_namespaces"))
        .ok()
        .flatten();

    // By default we don't eagerly resource namespaces to avoid increased memory usage.
    // https://github.com/posit-dev/positron/issues/5050
    opt.unwrap_or(false)
}

/// Are we auto-printing?
///
/// We consider that we are auto-printing when the call stack is empty or when
/// the first frame on the stack is a call to `print()` with the function
/// inlined in CAR (it just so happens that this is how R constructs this call
/// for objects requiring dispatch - this heuristic can lead to unexpected
/// behaviour in edge cases). See:
/// https://github.com/wch/r-source/blob/bb7081cde24feeb59de9542018e31c14641e019e/src/main/print.c#L359-L38
///
/// We don't currently detect auto-printing in browser sessions as this is a bit
/// tricky.
///
/// Ideally R would pass this information as part of an extended
/// `WriteConsoleExt()` method so that we don't have to rely on these fragile
/// and incomplete inferences.
fn is_auto_printing() -> bool {
    let n_frame = harp::session::r_n_frame().unwrap();

    // The call-stack is empty so this must be R auto-printing an unclassed
    // object. Note that this might wrongly return true in debug REPLs. Ideally
    // we'd take note of the number of frames on the stack when we enter
    // `r_read_console()`, and compare against that.
    if n_frame == 0 {
        return true;
    }

    // Disabled for now because it might cause unexpected output behaviour in Positron
    // // Are we auto-printing in a browser session? Incomplete heuristic.
    // let last_frame = harp::session::r_sys_frame(n_frame).unwrap();
    // let browser = harp::session::r_env_is_browsed(last_frame.sexp).unwrap();

    // Detect the `print()` call generated by auto-print with classed objects.
    // In tat case the first frame of the stack is a call to `print()` with the
    // function inlined in CAR. This inlining disambiguates with the user typing
    // a `print()` call at top-level. (Similar logic for the S4 generic `show()`.)
    let call = harp::session::r_sys_call(1).unwrap();

    // For safety
    if r_typeof(call.sexp) != libr::LANGSXP {
        return false;
    }

    unsafe {
        let car = libr::CAR(call.sexp);

        let Ok(print_fun) = harp::try_eval(r_symbol!("print"), R_ENVS.base) else {
            return false;
        };
        if car == print_fun.sexp {
            return true;
        }

        let Ok(methods_ns) = r_ns_env("methods") else {
            return false;
        };
        let Ok(show_fun) = harp::try_eval(r_symbol!("show"), methods_ns.into()) else {
            return false;
        };
        car == show_fun.sexp
    }
}

#[harp::register]
unsafe extern "C-unwind" fn ps_insert_virtual_document(
    uri: SEXP,
    contents: SEXP,
) -> anyhow::Result<SEXP> {
    let uri: String = RObject::view(uri).try_into()?;
    let contents: String = RObject::view(contents).try_into()?;

    Console::get_mut().insert_virtual_document(uri, contents);

    Ok(RObject::null().sexp)
}

#[harp::register]
unsafe extern "C-unwind" fn ps_get_virtual_document(uri: SEXP) -> anyhow::Result<SEXP> {
    let uri: String = RObject::view(uri).try_into()?;

    let content = Console::get().get_virtual_document(&uri);

    match content {
        Some(content) => Ok(RObject::from(content).sexp),
        None => Ok(RObject::null().sexp),
    }
}

/// Returns the currently active execute request as an R named list,
/// or NULL if no execute request is in flight.
#[harp::register]
pub unsafe extern "C-unwind" fn ps_get_active_request() -> anyhow::Result<SEXP> {
    let Some(req) = Console::get().get_active_execute_request() else {
        return Ok(libr::R_NilValue);
    };

    let json = serde_json::to_value(req)?;
    let r_obj = RObject::try_from(json)?;
    Ok(r_obj.sexp)
}

/// Returns the current session mode as a length-1 character vector:
/// `"console"`, `"notebook"`, or `"background"`.
#[harp::register]
pub unsafe extern "C-unwind" fn ps_session_mode() -> anyhow::Result<SEXP> {
    let mode = match Console::get().session_mode() {
        SessionMode::Console => "console",
        SessionMode::Notebook => "notebook",
        SessionMode::Background => "background",
    };
    Ok(RObject::from(mode).sexp)
}
