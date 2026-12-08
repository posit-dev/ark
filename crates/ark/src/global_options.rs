//
// global_options.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

use anyhow::anyhow;
use anyhow::Context;
use harp::exec::RFunction;
use harp::exec::RFunctionExt;
use harp::RObject;
use serde_json::Number;
use serde_json::Value;
use stdext::result::ResultExt;

/// Parse the value of the `--global-options` argument: a JSON object that maps R
/// option names to booleans, numbers, strings, or arrays of strings.
///
/// Invalid input is logged and skipped, so it never stops R from starting:
/// an invalid entry is left out, and invalid JSON gives no options. Call this
/// after the logger is initialized.
pub fn parse_global_options(json: &str) -> Vec<(String, Value)> {
    let value: Value = match serde_json::from_str(json) {
        Ok(value) => value,
        Err(err) => {
            log::warn!("Ignoring `--global-options`, it is not valid JSON: {err}");
            return Vec::new();
        },
    };

    let Value::Object(map) = value else {
        log::warn!("Ignoring `--global-options`, it is not a JSON object: `{value}`");
        return Vec::new();
    };

    map.into_iter()
        .filter(|(name, value)| {
            let valid = match value {
                Value::Bool(_) | Value::Number(_) | Value::String(_) => true,
                Value::Array(items) => items.iter().all(Value::is_string),
                Value::Null | Value::Object(_) => false,
            };
            if !valid {
                log::warn!(
                    "Ignoring `--global-options` value for '{name}': it must be a boolean, number, string, or array of strings, not `{value}`"
                );
            }
            valid
        })
        .collect()
}

/// Set R options from `--global-options`. Must run after R and harp are
/// initialized. Each option is set on its own, so one failure doesn't stop the
/// others or R startup.
pub(crate) fn apply_global_options(options: Vec<(String, Value)>) {
    for (name, value) in options {
        apply_global_option(&name, value)
            .context(format!(
                "Can't set R option '{name}' from `--global-options`"
            ))
            .log_err();
    }
}

fn apply_global_option(name: &str, value: Value) -> anyhow::Result<()> {
    let value = global_option_value(value)?;
    RFunction::from("options").param(name, value).call()?;
    log::trace!("Set R option '{name}' from `--global-options`");
    Ok(())
}

/// Convert an option value to R. An array of strings becomes a character
/// vector, not the list that harp's general JSON conversion creates. A whole
/// number that R can't store as an integer becomes a double.
fn global_option_value(value: Value) -> anyhow::Result<RObject> {
    match value {
        Value::Array(items) => r_character_vector(items),
        Value::Number(number) if is_outside_r_integer_range(&number) => match number.as_f64() {
            Some(double) => Ok(RObject::from(double)),
            None => Err(anyhow!("Can't convert `{number}` to an R number")),
        },
        value => Ok(RObject::try_from(value)?),
    }
}

fn r_character_vector(items: Vec<Value>) -> anyhow::Result<RObject> {
    let strings = items
        .into_iter()
        .map(|item| match item {
            Value::String(string) => Ok(string),
            item => Err(anyhow!("Expected an array of strings, not `{item}`")),
        })
        .collect::<anyhow::Result<Vec<String>>>()?;

    Ok(RObject::from(strings))
}

/// Is this a whole number that R can't store as an integer? `i32::MIN` is R's
/// integer `NA` marker, so it is outside the range too.
fn is_outside_r_integer_range(number: &Number) -> bool {
    let Some(int) = number.as_i64() else {
        // Not a whole number, or larger than `i64`: harp already makes a double
        return false;
    };
    int <= i64::from(i32::MIN) || int > i64::from(i32::MAX)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn test_parse_global_options_scalars() {
        let options = parse_global_options(r#"{"ark.ragg": false, "a.num": 1.5, "a.str": "x"}"#);
        // The workspace enables serde_json's `preserve_order`, so options keep
        // the order they were given in
        assert_eq!(options, vec![
            (String::from("ark.ragg"), json!(false)),
            (String::from("a.num"), json!(1.5)),
            (String::from("a.str"), json!("x")),
        ]);
    }

    #[test]
    fn test_parse_global_options_empty_object() {
        assert_eq!(parse_global_options("{}"), vec![]);
    }

    #[test]
    fn test_parse_global_options_skips_invalid_json() {
        assert_eq!(parse_global_options("{ark.ragg: false"), vec![]);
    }

    #[test]
    fn test_parse_global_options_skips_non_object() {
        assert_eq!(parse_global_options("[true]"), vec![]);
    }

    #[test]
    fn test_parse_global_options_string_arrays() {
        let options = parse_global_options(r#"{"a.chr": ["x", "y"], "a.empty": []}"#);
        assert_eq!(options, vec![
            (String::from("a.chr"), json!(["x", "y"])),
            (String::from("a.empty"), json!([])),
        ]);
    }

    #[test]
    fn test_parse_global_options_skips_other_values_and_keeps_the_rest() {
        let options = parse_global_options(
            r#"{"a": [1, 2], "b": ["x", 1], "c": {"d": 1}, "e": null, "f": true}"#,
        );
        assert_eq!(options, vec![(String::from("f"), json!(true))]);
    }
}
