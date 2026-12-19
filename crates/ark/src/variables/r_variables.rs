//
// r_variables.rs
//
// Copyright (C) 2023-2026 by Posit Software, PBC
//
//

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use amalthea::comm::comm_channel::CommMsg;
use amalthea::comm::variables_comm::ClipboardFormatFormat;
use amalthea::comm::variables_comm::FormattedVariable;
use amalthea::comm::variables_comm::InspectedVariable;
use amalthea::comm::variables_comm::QueryTableSummaryResult;
use amalthea::comm::variables_comm::RefreshParams;
use amalthea::comm::variables_comm::UpdateParams;
use amalthea::comm::variables_comm::Variable;
use amalthea::comm::variables_comm::VariableList;
use amalthea::comm::variables_comm::VariableLoadState;
use amalthea::comm::variables_comm::VariablesBackendReply;
use amalthea::comm::variables_comm::VariablesBackendRequest;
use amalthea::comm::variables_comm::VariablesFrontendEvent;
use amalthea::socket::comm::CommOutgoingTx;
use amalthea::socket::comm::CommSocket;
use anyhow::anyhow;
use crossbeam::channel::select;
use crossbeam::channel::unbounded;
use harp::environment::Binding;
use harp::environment::Environment;
use harp::environment::EnvironmentFilter;
use harp::exec::RFunction;
use harp::exec::RFunctionExt;
use harp::get_option;
use harp::object::r_length;
use harp::object::RObject;
use harp::utils::r_assert_type;
use harp::utils::r_is_function;
use harp::vector::CharacterVector;
use harp::vector::Vector;
use harp::RSymbol;
use harp::R_ENVS;
use libr::R_GlobalEnv;
use libr::Rf_ScalarLogical;
use libr::ENVSXP;
use stdext::result::ResultExt;
use stdext::spawn;

use crate::console;
use crate::console::Console;
use crate::data_explorer::r_data_explorer::DataExplorerMode;
use crate::data_explorer::r_data_explorer::DataObjectEnvInfo;
use crate::data_explorer::r_data_explorer::RDataExplorer;
use crate::data_explorer::r_data_explorer::DATA_EXPLORER_COMM_NAME;
use crate::data_explorer::summary_stats::summary_stats;
use crate::lsp::events::EVENTS;
use crate::object_explorer::r_object_explorer::path_accessor;
use crate::object_explorer::r_object_explorer::RObjectExplorer;
use crate::object_explorer::r_object_explorer::OBJECT_EXPLORER_COMM_NAME;
use crate::r_task;
use crate::r_task::RTask;
use crate::suspend;
use crate::thread::RThreadSafe;
use crate::variables::pending;
use crate::variables::variable::is_explorable;
use crate::variables::variable::is_viewable_character;
use crate::variables::variable::try_dispatch_view;
use crate::variables::variable::PositronVariable;
use crate::view::view;

/**
 * The R Variables handler provides the server side of Positron's Variables panel, and is
 * responsible for creating and updating the list of variables.
 */
pub struct RVariables {
    comm: CommSocket,
    pub env: RThreadSafe<RObject>,
    /// `Binding` does not currently protect anything, and therefore doesn't
    /// implement `Drop`, which might use the R API. It assumes that R SYMSXPs
    /// protect themselves, and that the binding value is protected by the
    /// `env`. This seems to work fine, so technically we don't need
    /// `RThreadSafe` to ensure that the `drop()` runs on the R main thread.
    /// However, we do need to `Send` the underlying `SEXP` values between
    /// threads, so we still use `RThreadSafe` for that.
    ///
    /// NOTE: What if the bindings get out of sync with the environment?
    /// Outside of R tasks, R will run concurrently with the environment
    /// thread and the bindings might be updated concurrently. There is a risk
    /// that the thread is then holding onto dangling pointers. For safety we
    /// should probably store the bindings in a list owned by the environment
    /// thread. Tracked in https://github.com/posit-dev/positron/issues/1812
    current_bindings: RThreadSafe<Vec<Binding>>,
    /// Shared with the sender of loading updates, which runs on the R thread
    version: Arc<AtomicU64>,

    /// Whether `env` is the global environment, where pending objects live.
    /// Shared with the sender of loading updates.
    is_global: Arc<AtomicBool>,

    /// Whether the initial `Refresh` event, which is required for frontend
    /// initialization, has been sent. Set by the first `update()` call.
    refreshed: Arc<AtomicBool>,
}

impl RVariables {
    /**
     * Creates a new RVariables instance.
     *
     * - `env`: An R environment to scan for variables, typically R_GlobalEnv
     * - `comm`: A channel used to send messages to the frontend
     */
    pub fn start(env: RObject, comm: CommSocket) {
        // Validate that the RObject we were passed is actually an environment
        if let Err(err) = r_assert_type(env.sexp, &[ENVSXP]) {
            log::warn!(
                "Variables: Attempt to monitor or list non-environment object {env:?} ({err:?})"
            );
        }

        // To be able to `Send` the `env` to the thread, it needs to be made
        // thread safe. To create `current_bindings`, we need to be on the main
        // R thread.
        let is_global = Arc::new(AtomicBool::new(env.sexp == unsafe { R_GlobalEnv }));
        let env = RThreadSafe::new(env);
        let current_bindings = RThreadSafe::new(vec![]);

        // Start the execution thread and wait for requests from the frontend
        spawn!("ark-variables", move || {
            // When `env` and `current_bindings` are dropped, a `r_async_task()`
            // call unprotects them
            let environment = Self {
                comm,
                env,
                current_bindings,
                is_global,
                version: Arc::new(AtomicU64::new(0)),
                refreshed: Arc::new(AtomicBool::new(false)),
            };
            environment.execution_thread();
        });
    }

    pub fn execution_thread(mut self) {
        let (prompt_signal_tx, prompt_signal_rx) = unbounded::<()>();

        // Schedule the initial environment scan as an idle task. If R is
        // already idle this runs promptly, otherwise it runs at next idle.
        // This and the prompt-driven `update()` may arrive in either order,
        // which is safe: the first sends a `Refresh`, the second is a no-op.
        let initial_signal_tx = prompt_signal_tx.clone();
        r_task::spawn(RTask::send_idle(async move |_| {
            initial_signal_tx.send(()).log_err();
        }));

        // Register a handler for environment change events
        let listen_id = EVENTS.environment_changed.listen({
            move |_| {
                log::info!("Got environment changed signal.");
                prompt_signal_tx.send(()).log_err();
            }
        });

        // Pending objects that start loading, or go back to pending after an
        // interrupted load, are shown as such right away.
        // This runs on the R thread, which is busy loading them, so this
        // thread, possibly waiting on R, isn't involved.
        let loading_id = {
            let outgoing_tx = self.comm.outgoing_tx.clone();
            let version = Arc::clone(&self.version);
            let refreshed = Arc::clone(&self.refreshed);
            let is_global = Arc::clone(&self.is_global);
            EVENTS.pending_variables.listen(move |assigned| {
                if assigned.is_empty() ||
                    !refreshed.load(Ordering::Acquire) ||
                    !is_global.load(Ordering::Acquire)
                {
                    return;
                }
                let event = VariablesFrontendEvent::Update(UpdateParams {
                    assigned: assigned.clone(),
                    removed: vec![],
                    unevaluated: vec![],
                    version: version.load(Ordering::Acquire) as i64,
                });
                send_event(&outgoing_tx, event);
            })
        };

        // Flag initially set to false, but set to true if the user closes the
        // channel (i.e. the frontend is closed)
        let mut user_initiated_close = false;

        // Main message processing loop; we wait here for messages from the
        // frontend and loop as long as the channel is open
        loop {
            select! {
                recv(&prompt_signal_rx) -> msg => {
                    if let Ok(()) = msg {
                        self.update();
                    }
                },

                recv(&self.comm.incoming_rx) -> msg => {
                    let msg = match msg {
                        Ok(msg) => msg,
                        Err(err) => {
                            // We failed to receive a message from the frontend. This
                            // is usually not a transient issue and indicates that the
                            // channel is closed, so allowing the thread to exit is
                            // appropriate. Retrying is likely to just lead to a busy
                            // loop.
                            log::error!(
                                "Variables: Error receiving message from frontend: {err:?}"
                            );

                            break;
                        },
                    };
                    log::info!("Variables: Received message from frontend: {msg:?}");

                    // Break out of the loop if the frontend has closed the channel
                    if let CommMsg::Close = msg {
                        log::info!("Variables: Closing down after receiving comm_close from frontend.");

                        // Remember that the user initiated the close so that we can
                        // avoid sending a duplicate close message from the back end
                        user_initiated_close = true;
                        break;
                    }

                    let comm = self.comm.clone();
                    comm.handle_request(msg, |req| self.handle_rpc(req));
                }
            }
        }

        EVENTS.environment_changed.remove(listen_id);
        EVENTS.pending_variables.remove(loading_id);

        if !user_initiated_close {
            // Send a close message to the frontend if the frontend didn't
            // initiate the close
            self.comm.outgoing_tx.send(CommMsg::Close).unwrap();
        }
    }

    fn update_bindings(&mut self, new_bindings: RThreadSafe<Vec<Binding>>) -> u64 {
        // Updating will `drop()` the old `current_bindings` on the main R thread
        self.current_bindings = new_bindings;
        self.version.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn list_variables(&mut self) -> Vec<Variable> {
        let mut variables: Vec<Variable> = vec![];
        r_task(|| {
            for binding in self.current_bindings.get() {
                variables.push(PositronVariable::new(binding).var());
            }
        });

        variables
    }

    fn handle_rpc(
        &mut self,
        req: VariablesBackendRequest,
    ) -> anyhow::Result<VariablesBackendReply> {
        match req {
            VariablesBackendRequest::List => {
                // Code evaluated outside the console can change the environment
                // without an environment change event. This includes
                // `handle_evaluate_code()` (though it's possible we should force this
                // one to emit an environment change!), `later::later()` callbacks, and
                // Shiny handlers.
                self.update();
                let list = self.list_variables();
                let count = list.len() as i64;
                Ok(VariablesBackendReply::ListReply(VariableList {
                    variables: list,
                    length: count,
                    version: Some(self.version() as i64),
                }))
            },
            VariablesBackendRequest::Clear(params) => {
                self.clear(params.include_hidden_objects)?;
                self.update();
                Ok(VariablesBackendReply::ClearReply())
            },
            VariablesBackendRequest::Delete(params) => {
                self.delete(params.names.clone())?;
                self.update();
                Ok(VariablesBackendReply::DeleteReply(params.names))
            },
            VariablesBackendRequest::Inspect(params) => {
                if params.path.len() > 1 {
                    self.send_loading(&params.path);
                }
                let children = self.inspect(&params.path)?;
                let count = children.len() as i64;
                Ok(VariablesBackendReply::InspectReply(InspectedVariable {
                    children,
                    length: count,
                }))
            },
            VariablesBackendRequest::ClipboardFormat(params) => {
                self.send_loading(&params.path);
                let content = self.clipboard_format(&params.path, params.format.clone())?;
                Ok(VariablesBackendReply::ClipboardFormatReply(
                    FormattedVariable { content },
                ))
            },
            VariablesBackendRequest::View(params) => {
                self.send_loading(&params.path);
                let viewer_id = self.view(&params.path)?;
                Ok(VariablesBackendReply::ViewReply(viewer_id))
            },
            VariablesBackendRequest::QueryTableSummary(params) => {
                self.send_loading(&params.path);
                let result = self.query_table_summary(&params.path, &params.query_types)?;
                Ok(VariablesBackendReply::QueryTableSummaryReply(result))
            },
        }
    }

    /// Marks the variable at the root of `path` as loading if it is pending,
    /// before a request that loads it blocks this thread.
    fn send_loading(&mut self, path: &[String]) {
        let Some(name) = path.first() else {
            return;
        };
        let variable = r_task(|| {
            let env = self.env.get().sexp;
            let key = pending::binding_pending_key(env, name)?;
            pending::state_variable(name, &key, VariableLoadState::Loading)
        });
        let Some(variable) = variable else {
            return;
        };
        self.send_event(VariablesFrontendEvent::Update(UpdateParams {
            assigned: vec![variable],
            removed: vec![],
            unevaluated: vec![],
            version: self.version() as i64,
        }));
    }

    /**
     * Clear the environment. Uses rm(envir = <env>, list = ls(<env>, all.names = TRUE))
     */
    fn clear(&mut self, include_hidden_objects: bool) -> Result<(), harp::error::Error> {
        r_task(|| unsafe {
            let env = self.env.get().clone();

            let mut list = RFunction::new("base", "ls")
                .param("envir", *env)
                .param("all.names", Rf_ScalarLogical(include_hidden_objects as i32))
                .call()?;

            if *env == R_GlobalEnv {
                list = RFunction::new("base", "setdiff")
                    .add(list)
                    .add(RObject::from(".Random.seed"))
                    .call()?;
            }

            RFunction::new("base", "rm")
                .param("list", list)
                .param("envir", *env)
                .call()?;

            suspend::on_bindings_changed();
            Ok(())
        })
    }

    /**
     * Clear the environment. Uses rm(envir = <env>, list = ls(<env>, all.names = TRUE))
     */
    fn delete(&mut self, variables: Vec<String>) -> Result<(), harp::error::Error> {
        r_task(|| {
            let variables: Vec<&str> = variables.iter().map(|s| s as &str).collect();

            let env = self.env.get().clone();

            let result = RFunction::new("base", "rm")
                .param("list", CharacterVector::create(variables))
                .param("envir", env)
                .call();

            result?;
            suspend::on_bindings_changed();
            Ok(())
        })
    }

    fn clipboard_format(
        &mut self,
        path: &[String],
        format: ClipboardFormatFormat,
    ) -> anyhow::Result<String> {
        r_task(|| {
            let env = self.env.get().clone();
            PositronVariable::clip(env, path, &format)
        })
    }

    fn inspect(&mut self, path: &[String]) -> anyhow::Result<Vec<Variable>> {
        r_task(|| {
            let env = self.env.get().clone();
            PositronVariable::inspect(env, path)
        })
    }

    /// Open a data viewer for the given variable.
    ///
    /// - `path`: The path to the variable to view, as an array of access keys
    ///
    /// Returns the ID of the comm managing the view, if any.
    fn view(&mut self, path: &[String]) -> Result<Option<String>, harp::error::Error> {
        r_task(|| {
            let env = self.env.get().clone();
            let obj = PositronVariable::resolve_data_object(env.clone(), path)?;

            // Try custom view method first (e.g., for connections)
            if try_dispatch_view(obj.sexp).map_err(harp::Error::Anyhow)? {
                return Ok(None);
            }

            // Functions and single strings open in an editor
            if r_is_function(obj.sexp) ||
                (is_viewable_character(obj.sexp) && r_length(obj.sexp) == 1)
            {
                harp::as_result(view(&obj, path, &env))?;
                return Ok(None);
            }

            if is_explorable(obj.sexp) {
                return self.view_object(obj, path, env).map(Some);
            }

            let name = unsafe { path.get_unchecked(path.len() - 1) };

            let binding = DataObjectEnvInfo {
                name: name.to_string(),
                env,
            };

            let explorer =
                RDataExplorer::new(name.clone(), obj, Some(binding), DataExplorerMode::Full)
                    .map_err(harp::Error::Anyhow)?;
            let viewer_id = Console::get_mut()
                .comm_open_backend(DATA_EXPLORER_COMM_NAME, Box::new(explorer))
                .map_err(harp::Error::Anyhow)?;
            Ok(Some(viewer_id))
        })
    }

    /// Opens an object explorer on the object at `path`, watching the
    /// top-level variable it was read from for changes.
    fn view_object(
        &self,
        obj: RObject,
        path: &[String],
        env: RObject,
    ) -> Result<String, harp::error::Error> {
        let (name, path_in_binding) = match path.split_first() {
            Some(split) => split,
            None => return Err(harp::Error::Anyhow(anyhow!("Can't view an empty path"))),
        };
        let value = PositronVariable::resolve_data_object(env.clone(), std::slice::from_ref(name))?;
        let accessor = path_accessor(name, value, path_in_binding);
        let title = accessor.clone().unwrap_or_else(|| name.clone());
        let binding = DataObjectEnvInfo {
            name: name.clone(),
            env,
        };

        let explorer = RObjectExplorer::new(
            title,
            obj,
            accessor,
            Some((binding, path_in_binding.to_vec())),
            false,
        );
        Console::get_mut()
            .comm_open_backend(OBJECT_EXPLORER_COMM_NAME, Box::new(explorer))
            .map_err(harp::Error::Anyhow)
    }

    /// Query table summary for the given variable.
    ///
    /// - `path`: The path to the variable to summarize, as an array of access keys
    /// - `query_types`: A list of query types (e.g. "summary_stats")
    ///
    /// Returns summary information about the table including schemas and profiles.
    fn query_table_summary(
        &mut self,
        path: &[String],
        query_types: &[String],
    ) -> anyhow::Result<QueryTableSummaryResult> {
        r_task(|| {
            let env = self.env.get().clone();
            let table = PositronVariable::resolve_data_object(env, path)?;

            let kind = if harp::utils::r_is_data_frame(table.sexp) {
                harp::TableKind::Dataframe
            } else if harp::utils::r_is_matrix(table.sexp) {
                harp::TableKind::Matrix
            } else {
                return Err(anyhow!(
                    "Object is not a supported table type (data.frame or matrix)"
                ));
            };

            let num_cols = match kind {
                harp::TableKind::Dataframe => {
                    let ncol = harp::DataFrame::n_col(table.sexp)?;
                    ncol as i64
                },
                harp::TableKind::Matrix => {
                    let (_nrow, ncol) = harp::Matrix::dim(table.sexp)?;
                    ncol as i64
                },
            };

            let shapes = RDataExplorer::get_shape(table.clone())?;

            let column_schemas: Vec<String> = shapes
                .columns
                .iter()
                .map(serde_json::to_string)
                .collect::<Result<Vec<_>, _>>()?;

            let mut column_profiles: Vec<String> = vec![];

            if query_types.contains(&"summary_stats".to_string()) {
                let profiles: Vec<String> = shapes
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, schema)| -> anyhow::Result<String> {
                        let column = harp::tbl_get_column(table.sexp, i as i32, kind)?;

                        let format_options = amalthea::comm::data_explorer_comm::FormatOptions {
                            large_num_digits: 4,
                            small_num_digits: 6,
                            max_integral_digits: 7,
                            max_value_length: 1000,
                            thousands_sep: None,
                        };

                        let summary_stats =
                            summary_stats(column.sexp, schema.type_display, &format_options).map(
                                |stats| {
                                    serde_json::to_value(stats).unwrap_or(serde_json::Value::Null)
                                },
                            )?;

                        let profile = serde_json::json!({
                            "column_name": schema.column_name,
                            "type_display": format!("{:?}", schema.type_display).to_lowercase(),
                            "summary_stats": summary_stats,
                        })
                        .to_string();

                        Ok(profile)
                    })
                    .collect::<anyhow::Result<Vec<String>>>()?;

                column_profiles.extend(profiles);
            }

            Ok(QueryTableSummaryResult {
                num_rows: shapes.num_rows as i64,
                num_columns: num_cols,
                column_schemas,
                column_profiles,
            })
        })
    }

    fn send_event(&mut self, message: VariablesFrontendEvent) {
        send_event(&self.comm.outgoing_tx, message);
    }

    /// Determines whether or not we should be showing the special `.Last.value` object
    fn show_last_value(&self) -> bool {
        matches!(
            get_option("positron.show_last_value").get_bool(0),
            Ok(Some(true))
        )
    }

    fn last_value() -> harp::Result<Binding> {
        Binding::new(
            &Environment::view(R_ENVS.base),
            RSymbol::from(".Last.value"),
        )
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn update(&mut self) {
        r_task(|| {
            let needs_initial_refresh = !self.refreshed.load(Ordering::Acquire);

            let env_changed = self.update_env();

            // Send a full refresh if the environment changed (e.g. entered
            // or exited debug mode) or on the first update after startup.
            if env_changed || needs_initial_refresh {
                self.update_bindings(self.bindings());

                let mut variables: Vec<Variable> = vec![];

                for binding in self.current_bindings.get() {
                    variables.push(PositronVariable::new(binding).var());
                }

                let length = variables.len() as i64;
                self.send_event(VariablesFrontendEvent::Refresh(RefreshParams {
                    variables,
                    length,
                    version: self.version() as i64,
                }));
                self.refreshed.store(true, Ordering::Release);

                return;
            }

            // Incremental update: diff old vs new bindings
            let mut assigned: Vec<Variable> = vec![];
            let mut removed: Vec<String> = vec![];

            let new_bindings = self.bindings();

            let mut old_iter = self.current_bindings.get().iter();
            let mut old_next = old_iter.next();

            let mut new_iter = new_bindings.get().iter();
            let mut new_next = new_iter.next();

            loop {
                match (old_next, new_next) {
                    // nothing more to do
                    (None, None) => break,

                    // No more old, collect last new into added
                    (None, Some(mut new)) => {
                        loop {
                            assigned.push(PositronVariable::new(new).var());

                            match new_iter.next() {
                                Some(x) => {
                                    new = x;
                                },
                                None => break,
                            };
                        }
                        break;
                    },

                    // No more new, collect the last old into removed
                    (Some(mut old), None) => {
                        loop {
                            removed.push(old.name.to_string());

                            match old_iter.next() {
                                Some(x) => {
                                    old = x;
                                },
                                None => break,
                            };
                        }

                        break;
                    },

                    (Some(old), Some(new)) => {
                        if old.name == new.name {
                            if old.value.id() != new.value.id() {
                                assigned.push(PositronVariable::new(new).var());
                            }
                            old_next = old_iter.next();
                            new_next = new_iter.next();
                        } else if old.name < new.name {
                            removed.push(old.name.to_string());
                            old_next = old_iter.next();
                        } else {
                            assigned.push(PositronVariable::new(new).var());
                            new_next = new_iter.next();
                        }
                    },
                }
            }

            if !assigned.is_empty() || !removed.is_empty() {
                self.update_bindings(new_bindings);
                self.send_event(VariablesFrontendEvent::Update(UpdateParams {
                    assigned,
                    removed,
                    unevaluated: vec![],
                    version: self.version() as i64,
                }));
            }
        });
    }

    // SAFETY: The following methods must be called in an `r_task()`

    /// Updates `self.env` to the current effective environment if it changed
    /// (e.g. entering or exiting debug mode). Returns `true` if switched.
    fn update_env(&mut self) -> bool {
        if !Console::is_initialized() {
            return false;
        }

        let env = console::selected_env();

        if env.sexp == self.env.get().sexp {
            return false;
        }

        self.is_global
            .store(env.sexp == unsafe { R_GlobalEnv }, Ordering::Release);
        self.env = RThreadSafe::new(env);
        true
    }

    fn bindings(&self) -> RThreadSafe<Vec<Binding>> {
        let env = self.env.get().clone();
        let env = Environment::new_filtered(env, EnvironmentFilter::ExcludeHidden);

        let mut bindings: Vec<Binding> = env.iter().filter_map(|b| b.ok()).collect();

        if self.show_last_value() {
            if let Some(last_value) = Self::last_value().log_err() {
                bindings.push(last_value);
            }
        }

        bindings.sort_by_key(|a| a.name);

        RThreadSafe::new(bindings)
    }
}

fn send_event(outgoing_tx: &CommOutgoingTx, message: VariablesFrontendEvent) {
    match serde_json::to_value(message) {
        Ok(data) => {
            outgoing_tx.send(CommMsg::Data(data)).log_err();
        },
        Err(err) => {
            log::error!("Variables: Failed to serialize environment data: {err}");
        },
    }
}
