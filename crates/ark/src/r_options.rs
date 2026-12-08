//
// r_options.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

use anyhow::anyhow;
use anyhow::Context;
use harp::exec::RFunction;
use harp::exec::RFunctionExt;
use harp::RObject;
use serde_json::Value;
use stdext::result::ResultExt;

/// Parse the value of the `--r-options` argument: a JSON object that maps R
/// option names to scalar values (booleans, numbers, or strings).
pub fn parse_r_options(json: &str) -> anyhow::Result<Vec<(String, Value)>> {
    let value: Value = serde_json::from_str(json)
        .map_err(|err| anyhow!("`--r-options` must be valid JSON: {err}"))?;

    let Value::Object(map) = value else {
        return Err(anyhow!(
            "`--r-options` must be a JSON object, not `{value}`"
        ));
    };

    map.into_iter()
        .map(|(name, value)| match value {
            Value::Bool(_) | Value::Number(_) | Value::String(_) => Ok((name, value)),
            _ => Err(anyhow!(
                "`--r-options` value for '{name}' must be a boolean, number, or string, not `{value}`"
            )),
        })
        .collect()
}

/// Set R options from `--r-options`. Must run after R and harp are
/// initialized. Each option is set on its own, so one failure doesn't stop the
/// others or R startup.
pub(crate) fn apply_r_options(options: &[(String, Value)]) {
    for (name, value) in options {
        apply_r_option(name, value)
            .context(format!("Can't set R option '{name}' from `--r-options`"))
            .log_err();
    }
}

fn apply_r_option(name: &str, value: &Value) -> anyhow::Result<()> {
    let value = RObject::try_from(value.clone())?;
    RFunction::from("options").param(name, value).call()?;
    log::trace!("Set R option '{name}' from `--r-options`");
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn test_parse_r_options_scalars() {
        let options =
            parse_r_options(r#"{"ark.ragg": false, "a.num": 1.5, "a.str": "x"}"#).unwrap();
        // The workspace enables serde_json's `preserve_order`, so options keep
        // the order they were given in
        assert_eq!(options, vec![
            (String::from("ark.ragg"), json!(false)),
            (String::from("a.num"), json!(1.5)),
            (String::from("a.str"), json!("x")),
        ]);
    }

    #[test]
    fn test_parse_r_options_empty_object() {
        assert_eq!(parse_r_options("{}").unwrap(), vec![]);
    }

    #[test]
    fn test_parse_r_options_rejects_invalid_json() {
        assert!(parse_r_options("{ark.ragg: false").is_err());
    }

    #[test]
    fn test_parse_r_options_rejects_non_object() {
        assert!(parse_r_options("[true]").is_err());
    }

    #[test]
    fn test_parse_r_options_rejects_non_scalar_value() {
        assert!(parse_r_options(r#"{"a": [1, 2]}"#).is_err());
        assert!(parse_r_options(r#"{"a": {"b": 1}}"#).is_err());
        assert!(parse_r_options(r#"{"a": null}"#).is_err());
    }
}
