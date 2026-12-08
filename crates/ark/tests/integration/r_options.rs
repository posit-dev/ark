//
// r_options.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

use std::io::Write;

use ark_test::DummyArkFrontendROptions;
use serde_json::json;

// You must run these tests with `cargo nextest` because they initialise
// incompatible process singletons

#[test]
fn test_r_options_are_set_on_startup() {
    // Make sure no real `.Rprofile` interferes
    unsafe { std::env::set_var("R_PROFILE_USER", "~/does/not/exist") };

    let frontend = DummyArkFrontendROptions::lock(vec![
        // Out of R's integer range, so it can't be converted. It must not stop
        // the options after it from being set.
        (String::from("ark.test.too_big"), json!(3_000_000_000_i64)),
        (String::from("ark.error_entrace"), json!(false)),
        (String::from("positron.show_last_value"), json!(true)),
        (String::from("ark.test.int"), json!(2)),
        (String::from("ark.test.dbl"), json!(1.5)),
        (String::from("ark.test.str"), json!("x")),
        (String::from("ark.test.chr"), json!(["fenced", "internal"])),
        (String::from("ark.test.chr_empty"), json!([])),
    ]);

    frontend.execute_request("getOption('ark.error_entrace')", |result| {
        assert_eq!(result, "[1] FALSE");
    });
    frontend.execute_request("getOption('positron.show_last_value')", |result| {
        assert_eq!(result, "[1] TRUE");
    });
    frontend.execute_request("class(getOption('ark.test.int'))", |result| {
        assert_eq!(result, r#"[1] "integer""#);
    });
    frontend.execute_request("getOption('ark.test.dbl')", |result| {
        assert_eq!(result, "[1] 1.5");
    });
    frontend.execute_request("getOption('ark.test.str')", |result| {
        assert_eq!(result, r#"[1] "x""#);
    });
    frontend.execute_request("is.null(getOption('ark.test.too_big'))", |result| {
        assert_eq!(result, "[1] TRUE");
    });
    frontend.execute_request("getOption('ark.test.chr')", |result| {
        assert_eq!(result, r#"[1] "fenced"   "internal""#);
    });
    frontend.execute_request(
        "identical(getOption('ark.test.chr_empty'), character())",
        |result| {
            assert_eq!(result, "[1] TRUE");
        },
    );
}

#[test]
fn test_r_profile_wins_over_r_options() {
    // The trailing `\n` is critical, otherwise R's `source()` silently fails
    let mut file = tempfile::NamedTempFile::new().unwrap();
    writeln!(file, "options(ark.ragg = TRUE)").unwrap();
    let path = file.path().to_str().unwrap();
    unsafe { std::env::set_var("R_PROFILE_USER", path) };

    let frontend = DummyArkFrontendROptions::lock(vec![(String::from("ark.ragg"), json!(false))]);

    frontend.execute_request("getOption('ark.ragg')", |result| {
        assert_eq!(result, "[1] TRUE");
    });
}
