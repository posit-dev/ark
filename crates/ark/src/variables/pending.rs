//
// pending.rs
//
// Copyright (C) 2026 by Posit Software, PBC
//
//

//! Variables restored from a suspended session that have not been loaded yet.
//!
//! A pending binding is a promise whose code is `.ps.suspend_fetch("<key>")`,
//! and a binding that failed to load is a promise to
//! `.ps.suspend_failed("<key>")`. Both are displayed from the record saved at
//! suspend time, so the variables pane shows them without loading them.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::Mutex;

use amalthea::comm::variables_comm::Variable;
use amalthea::comm::variables_comm::VariableLoadState;
use harp::utils::r_is_unbound;
use harp::utils::r_promise_expr;
use harp::utils::r_typeof;
use libr::*;

const FETCH_FUNCTIONS: [&str; 2] = [".ps.suspend_fetch", ".ps.suspend_failed"];

#[derive(Clone, Debug)]
pub struct PendingRecord {
    /// The variable as it was displayed at suspend time.
    pub variable: Variable,
    /// Its first-level children as they were displayed at suspend time, if
    /// their access keys are valid for this Ark.
    pub children: Option<Vec<Variable>>,
    pub state: VariableLoadState,
}

static RECORDS: LazyLock<Mutex<HashMap<String, PendingRecord>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn register(key: &str, record: PendingRecord) {
    RECORDS.lock().unwrap().insert(key.to_string(), record);
}

pub fn remove(key: &str) {
    RECORDS.lock().unwrap().remove(key);
}

pub fn set_state(key: &str, state: VariableLoadState) {
    if let Some(record) = RECORDS.lock().unwrap().get_mut(key) {
        record.state = state;
    }
}

pub fn clear() {
    RECORDS.lock().unwrap().clear();
}

/// Returns the key of `x` if it is an unforced pending or failed promise.
pub fn pending_key(x: SEXP) -> Option<String> {
    if r_typeof(x) != PROMSXP {
        return None;
    }

    unsafe {
        if !r_is_unbound(PRVALUE(x)) {
            return None;
        }

        let code = r_promise_expr(x);
        if r_typeof(code) != LANGSXP || r_typeof(CAR(code)) != SYMSXP {
            return None;
        }

        let fun = harp::symbol::RSymbol::new_unchecked(CAR(code));
        if !FETCH_FUNCTIONS.iter().any(|name| fun == *name) {
            return None;
        }

        let arg = CADR(code);
        if r_typeof(arg) != STRSXP || Rf_xlength(arg) != 1 {
            return None;
        }

        harp::object::RObject::view(arg).try_into().ok()
    }
}

/// The saved display record for the promise `x`, renamed to `name`.
pub fn pending_variable(name: &str, x: SEXP) -> Option<Variable> {
    let key = pending_key(x)?;
    let record = RECORDS.lock().unwrap().get(&key)?.clone();
    Some(record_variable(name, record.variable, record.state))
}

/// The saved display record of a pending object, as `state`. Failed objects
/// have none.
pub fn state_variable(name: &str, key: &str, state: VariableLoadState) -> Option<Variable> {
    let record = RECORDS.lock().unwrap().get(key)?.clone();
    if record.state == VariableLoadState::Failed {
        return None;
    }
    Some(record_variable(name, record.variable, state))
}

fn record_variable(name: &str, mut var: Variable, state: VariableLoadState) -> Variable {
    var.access_key = name.to_string();
    var.display_name = name.to_string();
    var.load_state = Some(state);
    var
}

/// The saved first-level children of the promise `x`.
pub fn pending_children(x: SEXP) -> Option<Vec<Variable>> {
    let key = pending_key(x)?;
    RECORDS.lock().unwrap().get(&key)?.children.clone()
}

/// Whether the code `text` refers to a pending binding in `env` or the
/// global environment. Evaluating it would load the object.
pub fn references_pending(text: &str, env: SEXP) -> bool {
    let Ok(exprs) = harp::parse_exprs(text) else {
        return false;
    };
    let envs = [env, unsafe { R_GlobalEnv }];
    (0..exprs.length()).any(|i| expr_references_pending(harp::list_get(exprs.sexp, i), &envs))
}

fn expr_references_pending(x: SEXP, envs: &[SEXP]) -> bool {
    unsafe {
        match r_typeof(x) {
            SYMSXP => {
                x != R_MissingArg && envs.iter().any(|env| symbol_pending_key(*env, x).is_some())
            },
            LANGSXP => {
                let mut node = x;
                while node != R_NilValue {
                    if expr_references_pending(CAR(node), envs) {
                        return true;
                    }
                    node = CDR(node);
                }
                false
            },
            _ => false,
        }
    }
}

/// The saved first-level child names of the pending binding `text`, for
/// completions without loading it.
pub fn pending_child_names(text: &str, env: SEXP) -> Option<Vec<String>> {
    let key = pending_symbol_key(text, env)?;
    let children = RECORDS
        .lock()
        .unwrap()
        .get(&key)
        .and_then(|record| record.children.clone())
        .unwrap_or_default();
    Some(
        children
            .into_iter()
            .map(|child| child.display_name)
            .filter(|name| !name.starts_with("[["))
            .collect(),
    )
}

fn pending_symbol_key(text: &str, env: SEXP) -> Option<String> {
    let text = text.trim();
    let name = text
        .strip_prefix('`')
        .and_then(|text| text.strip_suffix('`'))
        .unwrap_or(text);
    if name.is_empty() {
        return None;
    }

    let global = unsafe { R_GlobalEnv };
    [env, global]
        .into_iter()
        .find_map(|env| binding_pending_key(env, name))
}

/// The key of the pending or failed promise bound to `name` in the frame of
/// `env`. Active bindings are not called.
pub fn binding_pending_key(env: SEXP, name: &str) -> Option<String> {
    symbol_pending_key(env, harp::r_symbol!(name))
}

fn symbol_pending_key(env: SEXP, symbol: SEXP) -> Option<String> {
    unsafe {
        if R_existsVarInFrame(env, symbol) == 0 || R_BindingIsActive(symbol, env) != 0 {
            return None;
        }
        pending_key(Rf_findVarInFrame(env, symbol))
    }
}
