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
        // R rejects this value, so it can't be set. It must not stop the
        // options after it from being set.
        (String::from("digits"), json!(100)),
        (String::from("ark.error_entrace"), json!(false)),
        (String::from("positron.show_last_value"), json!(true)),
        (String::from("ark.test.int"), json!(2)),
        (String::from("ark.test.dbl"), json!(1.5)),
        (String::from("ark.test.str"), json!("x")),
        (String::from("ark.test.chr"), json!(["fenced", "internal"])),
        (String::from("ark.test.chr_empty"), json!([])),
        // Whole numbers outside R's integer range, and R's integer `NA`
        // marker, must be set as doubles
        (String::from("ark.test.big"), json!(3_000_000_000_i64)),
        (String::from("ark.test.int_min"), json!(-2_147_483_648_i64)),
        // Ark overrides `max.print` after startup unless it is protected
        (String::from("max.print"), json!(5000)),
        (String::from("ark.protected_options"), json!(["max.print"])),
        // Repeated `--r-options` add up, so an option can appear twice. The
        // later value wins.
        (String::from("ark.test.repeated"), json!("first")),
        (String::from("ark.test.repeated"), json!("second")),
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
    frontend.execute_request("getOption('digits')", |result| {
        assert_eq!(result, "[1] 7");
    });
    frontend.execute_request("identical(getOption('ark.test.big'), 3e9)", |result| {
        assert_eq!(result, "[1] TRUE");
    });
    frontend.execute_request(
        "identical(getOption('ark.test.int_min'), -2147483648)",
        |result| {
            assert_eq!(result, "[1] TRUE");
        },
    );
    frontend.execute_request("getOption('max.print')", |result| {
        assert_eq!(result, "[1] 5000");
    });
    frontend.execute_request("getOption('ark.test.repeated')", |result| {
        assert_eq!(result, r#"[1] "second""#);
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
