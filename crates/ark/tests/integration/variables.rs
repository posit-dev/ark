//
// variables.rs
//
// Copyright (C) 2023-2026 Posit Software, PBC. All rights reserved.
//
//

use amalthea::comm::comm_channel::CommMsg;
use amalthea::comm::variables_comm::ClearParams;
use amalthea::comm::variables_comm::DeleteParams;
use amalthea::comm::variables_comm::QueryTableSummaryParams;
use amalthea::comm::variables_comm::VariablesBackendReply;
use amalthea::comm::variables_comm::VariablesBackendRequest;
use amalthea::comm::variables_comm::VariablesFrontendEvent;
use amalthea::socket::comm::CommInitiator;
use amalthea::socket::comm::CommSocket;
use amalthea::socket::iopub::IOPubMessage;
use ark::lsp::events::EVENTS;
use ark::r_task::r_task;
use ark::thread::RThreadSafe;
use ark::variables::r_variables::RVariables;
use ark_test::dummy_jupyter_header;
use ark_test::IOPubReceiverExt;
use crossbeam::channel::bounded;
use harp::environment::R_ENVS;
use harp::exec::RFunction;
use harp::exec::RFunctionExt;
use harp::object::RObject;
use harp::r_symbol;
use harp::utils::r_envir_remove;
use harp::utils::r_envir_set;
use libr::R_EmptyEnv;
use libr::R_lsInternal;
use libr::Rboolean_TRUE;
use libr::Rf_ScalarInteger;
use libr::Rf_defineVar;
use libr::Rf_xlength;

/**
 * Basic test for the R environment list. This test:
 *
 * 1. Starts the R interpreter
 * 2. Creates a new REnvironment
 * 3. Ensures that the environment list is empty
 * 4. Creates a variable in the R environment
 * 5. Ensures that the environment list contains the new variable
 */
#[test]
fn test_variables_list() {
    // Create a new environment for the test. We use a new, empty environment
    // (with the empty environment as its parent) so that each test in this
    // file can run independently.
    let test_env = r_task(|| unsafe {
        let env = RFunction::new("base", "new.env")
            .param("parent", R_EmptyEnv)
            .call()
            .unwrap();
        RThreadSafe::new(env)
    });

    // Create a dummy iopub channel to receive responses.
    let (iopub_tx, iopub_rx) = bounded::<IOPubMessage>(10);

    // Create a sender/receiver pair for the comm channel.
    let comm = CommSocket::new(
        CommInitiator::FrontEnd,
        String::from("test-environment-comm-id"),
        String::from("positron.environment"),
        iopub_tx.clone(),
    );

    // Create a new environment handler and give it the test
    // environment we created.
    let incoming_tx = comm.incoming_tx.clone();
    r_task(|| {
        let test_env = test_env.get().clone();
        RVariables::start(test_env, comm.clone());
    });

    // Ensure we get a list of variables after initialization
    let msg = iopub_rx.recv_comm_msg();
    let data = match msg {
        CommMsg::Data(data) => data,
        _ => panic!("Expected data message"),
    };

    // Ensure we got a list of variables by unmarshalling the JSON. The list
    // should be empty since we don't have any variables in the R environment.
    let evt: VariablesFrontendEvent = serde_json::from_value(data).unwrap();
    match evt {
        VariablesFrontendEvent::Refresh(params) => {
            assert!(params.variables.is_empty());
            assert_eq!(params.version, 1);
        },
        _ => panic!("Expected refresh event"),
    }

    // Now create a variable in the R environment and ensure we get a list of
    // variables with the new variable in it.
    r_task(|| unsafe {
        let test_env = test_env.get().clone();
        let sym = r_symbol!("everything");
        Rf_defineVar(sym, Rf_ScalarInteger(42), *test_env);
    });

    // Signal an environment change so `update()` picks up the new variable
    EVENTS.environment_changed.emit(());
    let msg = iopub_rx.recv_comm_msg();
    let data = match msg {
        CommMsg::Data(data) => data,
        _ => panic!("Expected data message"),
    };
    let evt: VariablesFrontendEvent = serde_json::from_value(data).unwrap();
    match evt {
        VariablesFrontendEvent::Update(params) => {
            assert_eq!(params.assigned.len(), 1);
            assert_eq!(params.assigned[0].display_name, "everything");
        },
        _ => panic!("Expected update event"),
    }

    // Request a list of variables
    let request = VariablesBackendRequest::List;
    let data = serde_json::to_value(request).unwrap();
    let request_id = String::from("refresh-id-1234");
    incoming_tx
        .send(CommMsg::Rpc {
            id: request_id.clone(),
            parent_header: dummy_jupyter_header(),
            data,
        })
        .unwrap();

    // The test might receive an update event before the RPC response; consume
    // any update events first
    let mut msg = iopub_rx.recv_comm_msg();
    while let CommMsg::Data(_) = msg {
        // Continue receiving until we get the RPC response
        msg = iopub_rx.recv_comm_msg();
    }

    let data = match msg {
        CommMsg::Rpc {
            id: reply_id, data, ..
        } => {
            // Ensure that the reply ID we received from then environment pane
            // matches the request ID we sent
            assert_eq!(request_id, reply_id);
            data
        },
        _ => panic!("Expected RPC message, got {:?}", msg),
    };

    // Unmarshal the list and check for the variable we created
    let reply: VariablesBackendReply = serde_json::from_value(data).unwrap();
    match reply {
        VariablesBackendReply::ListReply(list) => {
            // Now version can vary based on the threading
            println!("List version: {:?}", list.version);

            // Check that the "everything" variable is in the list
            let var = list
                .variables
                .iter()
                .find(|v| v.display_name == "everything");
            assert!(var.is_some(), "Couldn't find 'everything' variable");

            // No need to check the exact version number as it might vary
        },
        _ => panic!("Expected list reply"),
    }

    // Create another variable
    r_task(|| unsafe {
        let test_env = test_env.get().clone();
        r_envir_set("nothing", Rf_ScalarInteger(43), *test_env);
        r_envir_remove("everything", *test_env);
    });

    EVENTS.environment_changed.emit(());

    // Wait for the new list of variables to be delivered
    let msg = iopub_rx.recv_comm_msg();
    let data = match msg {
        CommMsg::Data(data) => data,
        _ => panic!("Expected data message, got {:?}", msg),
    };

    // Unmarshal the list and check for the variable we created
    let evt: VariablesFrontendEvent = serde_json::from_value(data).unwrap();
    match evt {
        VariablesFrontendEvent::Update(params) => {
            assert_eq!(params.assigned.len(), 1);
            assert_eq!(params.removed.len(), 1);
            assert_eq!(params.assigned[0].display_name, "nothing");
            assert_eq!(params.removed[0], "everything");
        },
        _ => panic!("Expected update event"),
    }

    // Request that the environment be cleared
    let clear = VariablesBackendRequest::Clear(ClearParams {
        include_hidden_objects: true,
    });
    let data = serde_json::to_value(clear).unwrap();
    let request_id = String::from("clear-id-1235");
    incoming_tx
        .send(CommMsg::Rpc {
            id: request_id.clone(),
            parent_header: dummy_jupyter_header(),
            data,
        })
        .unwrap();

    // Wait up to 1s for the comm to send us an update message
    let msg = iopub_rx
        .recv_comm_msg_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    let data = match msg {
        CommMsg::Data(data) => data,
        _ => panic!("Expected data message, got {:?}", msg),
    };

    // Ensure we get an event notifying us of the change
    let evt: VariablesFrontendEvent = serde_json::from_value(data).unwrap();
    match evt {
        VariablesFrontendEvent::Update(params) => {
            assert_eq!(params.assigned.len(), 0);
            assert_eq!(params.removed.len(), 1);
        },
        _ => panic!("Expected update event"),
    }

    // Wait for the success message to be delivered
    let data = match iopub_rx.recv_comm_msg() {
        CommMsg::Rpc {
            id: reply_id, data, ..
        } => {
            // Ensure that the reply ID we received from then environment pane
            // matches the request ID we sent
            assert_eq!(request_id, reply_id);

            data
        },
        _ => panic!("Expected RPC message"),
    };

    // Ensure we get a reply
    let reply: VariablesBackendReply = serde_json::from_value(data).unwrap();
    match reply {
        VariablesBackendReply::ClearReply() => {},
        _ => panic!("Expected clear reply"),
    }

    // test the env is now empty
    r_task(|| unsafe {
        let test_env = test_env.get().clone();
        let contents = RObject::new(R_lsInternal(*test_env, Rboolean_TRUE));
        assert_eq!(Rf_xlength(*contents), 0);
    });

    // Create some more variables
    r_task(|| unsafe {
        let test_env = test_env.get().clone();

        let sym = r_symbol!("a");
        Rf_defineVar(sym, Rf_ScalarInteger(42), *test_env);

        let sym = r_symbol!("b");
        Rf_defineVar(sym, Rf_ScalarInteger(43), *test_env);
    });

    EVENTS.environment_changed.emit(());

    let msg = iopub_rx.recv_comm_msg();
    let data = match msg {
        CommMsg::Data(data) => data,
        _ => panic!("Expected data message, got {:?}", msg),
    };

    let evt: VariablesFrontendEvent = serde_json::from_value(data).unwrap();
    match evt {
        VariablesFrontendEvent::Update(params) => {
            assert_eq!(params.assigned.len(), 2);
            assert_eq!(params.removed.len(), 0);
        },
        _ => panic!("Expected update event"),
    }

    // Request that a environment be deleted
    let delete = VariablesBackendRequest::Delete(DeleteParams {
        names: vec![String::from("a")],
    });
    let data = serde_json::to_value(delete).unwrap();
    let request_id = String::from("delete-id-1236");
    incoming_tx
        .send(CommMsg::Rpc {
            id: request_id.clone(),
            parent_header: dummy_jupyter_header(),
            data,
        })
        .unwrap();

    // The delete is reported as an update before the reply
    let CommMsg::Data(data) = iopub_rx.recv_comm_msg() else {
        panic!("Expected data message");
    };
    let evt: VariablesFrontendEvent = serde_json::from_value(data).unwrap();
    let VariablesFrontendEvent::Update(params) = evt else {
        panic!("Expected update event");
    };
    assert_eq!(params.removed, vec!["a"]);

    let data = match iopub_rx.recv_comm_msg() {
        CommMsg::Rpc {
            id: reply_id, data, ..
        } => {
            assert_eq!(request_id, reply_id);
            data
        },
        _ => panic!("Expected RPC message"),
    };

    let reply: VariablesBackendReply = serde_json::from_value(data).unwrap();

    match reply {
        VariablesBackendReply::DeleteReply(update) => {
            assert_eq!(update, ["a"]);
        },
        _ => panic!("Expected delete reply"),
    };

    // Close the comm. Otherwise the thread panics
    incoming_tx.send(CommMsg::Close).unwrap();
}

/// A `List` request must reflect the environment's current contents even when
/// no environment change event announced them, as with code evaluated outside
/// the console, and keep later incremental updates consistent with it.
#[test]
fn test_variables_list_rescans_environment() {
    let test_env = r_task(|| unsafe {
        let env = RFunction::new("base", "new.env")
            .param("parent", R_EmptyEnv)
            .call()
            .unwrap();
        RThreadSafe::new(env)
    });

    let (iopub_tx, iopub_rx) = bounded::<IOPubMessage>(10);
    let comm = CommSocket::new(
        CommInitiator::FrontEnd,
        String::from("test-list-rescan-comm-id"),
        String::from("positron.environment"),
        iopub_tx.clone(),
    );
    let incoming_tx = comm.incoming_tx.clone();
    r_task(|| {
        RVariables::start(test_env.get().clone(), comm.clone());
    });

    // Consume the initial refresh
    let CommMsg::Data(data) = iopub_rx.recv_comm_msg() else {
        panic!("Expected data message");
    };
    let evt: VariablesFrontendEvent = serde_json::from_value(data).unwrap();
    let VariablesFrontendEvent::Refresh(params) = evt else {
        panic!("Expected refresh event");
    };
    assert!(params.variables.is_empty());

    // Define a variable without emitting an environment change event
    r_task(|| unsafe {
        r_envir_set("x", Rf_ScalarInteger(123), *test_env.get().clone());
    });

    let request_id = String::from("list-rescan-id");
    incoming_tx
        .send(CommMsg::Rpc {
            id: request_id.clone(),
            parent_header: dummy_jupyter_header(),
            data: serde_json::to_value(VariablesBackendRequest::List).unwrap(),
        })
        .unwrap();

    // The change reaches every frontend as an update, ahead of the reply
    let CommMsg::Data(data) = iopub_rx.recv_comm_msg() else {
        panic!("Expected data message");
    };
    let evt: VariablesFrontendEvent = serde_json::from_value(data).unwrap();
    let VariablesFrontendEvent::Update(params) = evt else {
        panic!("Expected update event");
    };
    assert_eq!(params.assigned.len(), 1);
    assert_eq!(params.assigned[0].display_name, "x");
    assert_eq!(params.version, 2);

    let CommMsg::Rpc {
        id: reply_id, data, ..
    } = iopub_rx.recv_comm_msg()
    else {
        panic!("Expected RPC message");
    };
    assert_eq!(reply_id, request_id);

    let reply: VariablesBackendReply = serde_json::from_value(data).unwrap();
    let VariablesBackendReply::ListReply(list) = reply else {
        panic!("Expected list reply");
    };
    let names: Vec<&str> = list
        .variables
        .iter()
        .map(|variable| variable.display_name.as_str())
        .collect();
    assert_eq!(names, vec!["x"]);
    assert_eq!(list.version, Some(2));

    // Later updates are diffed against what the list returned, so removing
    // `x` is reported
    r_task(|| {
        r_envir_remove("x", *test_env.get().clone());
    });
    EVENTS.environment_changed.emit(());
    let CommMsg::Data(data) = iopub_rx.recv_comm_msg() else {
        panic!("Expected data message");
    };
    let evt: VariablesFrontendEvent = serde_json::from_value(data).unwrap();
    let VariablesFrontendEvent::Update(params) = evt else {
        panic!("Expected update event");
    };
    assert_eq!(params.removed, vec!["x"]);

    incoming_tx.send(CommMsg::Close).unwrap();
}

#[test]
fn test_query_table_summary() {
    // Create a dummy iopub channel to receive responses.
    let (iopub_tx, iopub_rx) = bounded::<IOPubMessage>(10);

    // Create a sender/receiver pair for the comm channel
    let comm = CommSocket::new(
        CommInitiator::FrontEnd,
        String::from("test-table-summary-comm-id"),
        String::from("positron.environment"),
        iopub_tx.clone(),
    );
    let incoming_tx = comm.incoming_tx.clone();

    r_task(|| {
        // Create a new variables comm
        RVariables::start(RObject::from(R_ENVS.global), comm.clone());

        // Create test datasets
        let code = r#"
        test_df <- data.frame(
            numeric_col = c(1.5, 2.5, 3.5, NA),
            integer_col = c(1L, 2L, 3L, 4L),
            character_col = c('a', 'b', 'c', ''),
            logical_col = c(TRUE, FALSE, TRUE, NA),
            stringsAsFactors = FALSE
        )
        "#;
        harp::parse_eval_global(code).unwrap();

        let code = r#"
        test_matrix <- matrix(
            1:12,
            nrow = 4,
            ncol = 3,
            dimnames = list(
                c('row1', 'row2', 'row3', 'row4'),
                c('col1', 'col2', 'col3')
            )
        )"#;

        harp::parse_eval_global(code).unwrap();
    });

    // Signal an environment change to refresh the variable list
    // and consume the update event
    EVENTS.environment_changed.emit(());
    let _ = iopub_rx.recv_comm_msg();

    // --- TEST 1: Query summary for data.frame with summary_stats query type ---

    // Request table summary for data.frame
    let query_df = VariablesBackendRequest::QueryTableSummary(QueryTableSummaryParams {
        path: vec![String::from("test_df")],
        query_types: vec![String::from("summary_stats")],
    });

    let data = serde_json::to_value(query_df).unwrap();
    let request_id = String::from("df-summary-id");

    incoming_tx
        .send(CommMsg::Rpc {
            id: request_id.clone(),
            parent_header: dummy_jupyter_header(),
            data,
        })
        .unwrap();

    // Get the response
    let data = match iopub_rx.recv_comm_msg() {
        CommMsg::Rpc {
            id: reply_id, data, ..
        } => {
            assert_eq!(request_id, reply_id);
            data
        },
        _ => panic!("Expected RPC message"),
    };

    // Verify the response
    let reply: VariablesBackendReply = serde_json::from_value(data).unwrap();
    match reply {
        VariablesBackendReply::QueryTableSummaryReply(result) => {
            assert_eq!(result.num_rows, 4);
            assert_eq!(result.num_columns, 4);
            assert_eq!(result.column_schemas.len(), 4);
            assert_eq!(result.column_profiles.len(), 4);

            let schemas: Vec<serde_json::Value> = result
                .column_schemas
                .iter()
                .map(|s| serde_json::from_str(s).unwrap())
                .collect();

            assert_eq!(schemas[0]["column_name"], "numeric_col");
            assert_eq!(schemas[1]["column_name"], "integer_col");
            assert_eq!(schemas[2]["column_name"], "character_col");
            assert_eq!(schemas[3]["column_name"], "logical_col");

            assert_eq!(schemas[0]["type_display"], "floating");
            assert_eq!(schemas[1]["type_display"], "integer");
            assert_eq!(schemas[2]["type_display"], "string");
            assert_eq!(schemas[3]["type_display"], "boolean");

            let profiles: Vec<serde_json::Value> = result
                .column_profiles
                .iter()
                .map(|p| serde_json::from_str(p).unwrap())
                .collect();

            // Check that summary stats exists for each column
            for profile in &profiles {
                assert!(profile["summary_stats"].is_object());
            }

            // Check numeric column stats
            let numeric_stats = &profiles[0]["summary_stats"];
            assert!(numeric_stats["number_stats"].is_object());

            // Check logical column stats
            let logical_stats = &profiles[3]["summary_stats"];
            assert!(logical_stats["boolean_stats"].is_object());
        },

        _ => panic!("Expected QueryTableSummaryReply"),
    }

    // --- TEST 2: Query summary for matrix with empty query type list ---

    // Request table summary for matrix without summary_stats
    let query_matrix = VariablesBackendRequest::QueryTableSummary(QueryTableSummaryParams {
        path: vec![String::from("test_matrix")],
        query_types: vec![], // Empty query types list
    });

    let data = serde_json::to_value(query_matrix).unwrap();
    let request_id = String::from("matrix-summary-id");

    incoming_tx
        .send(CommMsg::Rpc {
            id: request_id.clone(),
            parent_header: dummy_jupyter_header(),
            data,
        })
        .unwrap();

    // Get the response
    let data = match iopub_rx.recv_comm_msg() {
        CommMsg::Rpc {
            id: reply_id, data, ..
        } => {
            assert_eq!(request_id, reply_id);
            data
        },
        _ => panic!("Expected RPC message"),
    };

    // Verify the response
    let reply: VariablesBackendReply = serde_json::from_value(data).unwrap();
    match reply {
        VariablesBackendReply::QueryTableSummaryReply(result) => {
            // Check basic structure
            assert_eq!(result.num_rows, 4);
            assert_eq!(result.num_columns, 3);
            assert_eq!(result.column_schemas.len(), 3);

            // No profiles should be generated (empty query_types)
            assert_eq!(result.column_profiles.len(), 0);

            // Parse and check column schemas
            let schemas: Vec<serde_json::Value> = result
                .column_schemas
                .iter()
                .map(|s| serde_json::from_str(s).unwrap())
                .collect();

            // Check column names match the dimnames we set
            assert_eq!(schemas[0]["column_name"], "col1");
            assert_eq!(schemas[1]["column_name"], "col2");
            assert_eq!(schemas[2]["column_name"], "col3");

            // Matrix created with 1:12 has integer columns
            for schema in &schemas {
                assert_eq!(schema["type_display"], "integer");
            }
        },
        _ => panic!("Expected QueryTableSummaryReply"),
    }

    // --- TEST 3: Test query for an object that is not a table ---

    // Create a non-table object
    r_task(|| {
        let code = "non_table_obj <- list(a = 1, b = 2)";
        harp::parse_eval_global(code).unwrap();
    });

    // Signal an environment change to refresh the variable list
    // and consume the update event
    EVENTS.environment_changed.emit(());
    let _ = iopub_rx.recv_comm_msg();

    // Request table summary for non-table object
    let query_non_table = VariablesBackendRequest::QueryTableSummary(QueryTableSummaryParams {
        path: vec![String::from("non_table_obj")],
        query_types: vec![String::from("summary_stats")],
    });

    let data = serde_json::to_value(query_non_table).unwrap();
    let request_id = String::from("non-table-summary-id");

    incoming_tx
        .send(CommMsg::Rpc {
            id: request_id.clone(),
            parent_header: dummy_jupyter_header(),
            data,
        })
        .unwrap();

    // Get the error response
    let data = match iopub_rx.recv_comm_msg() {
        CommMsg::Rpc {
            id: reply_id, data, ..
        } => {
            assert_eq!(request_id, reply_id);
            data
        },
        _ => panic!("Expected RPC message"),
    };

    // Check if the response contains an error field (JSON-RPC error)
    if data.get("error").is_some() {
        let error_message = data["error"]["message"].as_str().unwrap();
        assert!(error_message.contains("not a supported table type"));
    } else {
        // If no error, it must be a successful reply which is unexpected
        panic!("Expected error response, but got successful reply");
    }

    // Close the comm
    incoming_tx.send(CommMsg::Close).unwrap();

    // Clean up
    r_task(|| {
        let code = "rm(test_df, test_matrix, non_table_obj)";
        harp::parse_eval_global(code).unwrap();
    });
}

/// `Delete` must `update()` ark's side of the bindings too, otherwise:
/// - if you rebind to the same name it might never be reported
/// - ark keeps that deleted object from being gc'd until the next `update()`
///
/// ```r
/// y <- 1:10
/// x <- y
///
/// # Delete `x` from the variables pane.
/// # Assume ark's bindings didn't `update()` to drop `x`
/// # on the ark side.
///
/// # Now do this. Ark's bindings already have `x` saved,
/// # so it doesn't report an `Update` and the frontend
/// # doesn't change! Bad!
/// x <- y
/// ```
#[test]
fn test_variables_delete_then_rebind_same_object() {
    let test_env = r_task(|| unsafe {
        let env = RFunction::new("base", "new.env")
            .param("parent", R_EmptyEnv)
            .call()
            .unwrap();
        RThreadSafe::new(env)
    });
    let value = r_task(|| unsafe { RThreadSafe::new(RObject::new(Rf_ScalarInteger(123))) });

    // Bind `x` and `y` to the same value
    r_task(|| {
        r_envir_set("x", value.get().sexp, test_env.get().sexp);
        r_envir_set("y", value.get().sexp, test_env.get().sexp);
    });

    let (iopub_tx, iopub_rx) = bounded::<IOPubMessage>(10);
    let comm = CommSocket::new(
        CommInitiator::FrontEnd,
        String::from("test-delete-rebind-comm-id"),
        String::from("positron.environment"),
        iopub_tx.clone(),
    );
    let incoming_tx = comm.incoming_tx.clone();
    r_task(|| {
        RVariables::start(test_env.get().clone(), comm.clone());
    });

    let CommMsg::Data(data) = iopub_rx.recv_comm_msg() else {
        panic!("Expected data message");
    };
    let evt: VariablesFrontendEvent = serde_json::from_value(data).unwrap();
    let VariablesFrontendEvent::Refresh(params) = evt else {
        panic!("Expected refresh event");
    };
    let names: Vec<&str> = params
        .variables
        .iter()
        .map(|variable| variable.display_name.as_str())
        .collect();
    assert_eq!(names, vec!["x", "y"]);

    // Frontend requests that `x` is deleted.
    // This is where ark must also `update()` to keep its list in sync.
    let request_id = String::from("delete-rebind-id");
    incoming_tx
        .send(CommMsg::Rpc {
            id: request_id.clone(),
            parent_header: dummy_jupyter_header(),
            data: serde_json::to_value(VariablesBackendRequest::Delete(DeleteParams {
                names: vec![String::from("x")],
            }))
            .unwrap(),
        })
        .unwrap();

    let CommMsg::Data(data) = iopub_rx.recv_comm_msg() else {
        panic!("Expected data message");
    };
    let evt: VariablesFrontendEvent = serde_json::from_value(data).unwrap();
    let VariablesFrontendEvent::Update(params) = evt else {
        panic!("Expected update event");
    };
    assert!(params.assigned.is_empty());
    assert_eq!(params.removed, vec!["x"]);

    let CommMsg::Rpc {
        id: reply_id, data, ..
    } = iopub_rx.recv_comm_msg()
    else {
        panic!("Expected RPC message");
    };
    assert_eq!(reply_id, request_id);
    let reply: VariablesBackendReply = serde_json::from_value(data).unwrap();
    let VariablesBackendReply::DeleteReply(deleted) = reply else {
        panic!("Expected delete reply");
    };
    assert_eq!(deleted, ["x"]);

    // Now bind `x` to the value again.
    // This should cause an `Update` event so the frontend will update.
    r_task(|| {
        r_envir_set("x", value.get().sexp, test_env.get().sexp);
    });
    EVENTS.environment_changed.emit(());

    let CommMsg::Data(data) = iopub_rx.recv_comm_msg() else {
        panic!("Expected data message");
    };
    let evt: VariablesFrontendEvent = serde_json::from_value(data).unwrap();
    let VariablesFrontendEvent::Update(params) = evt else {
        panic!("Expected update event");
    };
    assert_eq!(params.assigned.len(), 1);
    assert_eq!(params.assigned[0].display_name, "x");
    assert!(params.removed.is_empty());

    incoming_tx.send(CommMsg::Close).unwrap();
}
