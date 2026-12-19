//
// variable.rs
//
// Copyright (C) 2023-2025 by Posit Software, PBC
//
//

use std::ops::Range;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use amalthea::comm::variables_comm::ClipboardFormatFormat;
use amalthea::comm::variables_comm::Variable;
use amalthea::comm::variables_comm::VariableKind;
use anyhow::anyhow;
use harp::call::RArgument;
use harp::environment::Binding;
use harp::environment::BindingValue;
use harp::environment::Environment;
use harp::environment::EnvironmentFilter;
use harp::error::Error;
use harp::exec::RFunction;
use harp::exec::RFunctionExt;
use harp::object::r_chr_get;
use harp::object::r_dim;
use harp::object::r_length;
use harp::object::r_str_na;
use harp::object::RObject;
use harp::r_null;
use harp::r_symbol;
use harp::symbol::RSymbol;
use harp::utils::pairlist_size;
use harp::utils::r_altrep_class;
use harp::utils::r_assert_type;
use harp::utils::r_classes;
use harp::utils::r_format_s4;
use harp::utils::r_inherits;
use harp::utils::r_is_altrep;
use harp::utils::r_is_data_frame;
use harp::utils::r_is_function;
use harp::utils::r_is_matrix;
use harp::utils::r_is_null;
use harp::utils::r_is_object;
use harp::utils::r_is_s4;
use harp::utils::r_is_s7;
use harp::utils::r_is_simple_vector;
use harp::utils::r_is_unbound;
use harp::utils::r_promise_force_with_rollback;
use harp::utils::r_type2char;
use harp::utils::r_typeof;
use harp::utils::r_vec_is_single_dimension_with_single_value;
use harp::utils::r_vec_shape;
use harp::utils::r_vec_type;
use harp::vector::formatted_vector::FormattedVector;
use harp::vector::names::Names;
use harp::vector::CharacterVector;
use harp::vector::IntegerVector;
use harp::vector::Vector;
use harp::List;
use harp::TableKind;
use itertools::Itertools;
use libr::*;
use stdext::local;
use stdext::result::ResultExt;
use stdext::unwrap;

use crate::methods::ArkGenerics;
use crate::modules::ARK_ENVS;
use crate::variables::pending;

// Constants.
const MAX_DISPLAY_VALUE_ENTRIES: usize = 1_000;
const MAX_DISPLAY_VALUE_LENGTH: usize = 100;

pub struct WorkspaceVariableDisplayValue {
    pub display_value: String,
    pub is_truncated: bool,
}

fn plural(text: &str, n: i32) -> String {
    if n == 1 {
        String::from(text)
    } else {
        format!("{}s", text)
    }
}

impl WorkspaceVariableDisplayValue {
    pub fn from(value: SEXP) -> Self {
        Self::try_from(value).unwrap_or_else(|err| Self::from_error(harp::Error::Anyhow(err)))
    }

    pub fn try_from(value: SEXP) -> anyhow::Result<Self> {
        // Try to use the display method if there's one available\
        if let Some(display_value) = Self::try_from_method(value) {
            return Ok(display_value);
        }

        let out = match r_typeof(value) {
            NILSXP => Self::new(String::from("NULL"), false),
            VECSXP if r_is_data_frame(value) => Self::from_data_frame(value)?,
            VECSXP if !r_inherits(value, "POSIXlt") => Self::from_list(value),
            LISTSXP => Self::empty(),
            SYMSXP if value == unsafe { R_MissingArg } => {
                Self::new(String::from("<missing>"), false)
            },
            CLOSXP => Self::from_closure(value),
            ENVSXP => Self::from_env(value),
            LANGSXP => Self::from_language(value),
            CHARSXP => Self::from_charsxp(value),
            _ if r_is_matrix(value) => Self::from_matrix(value)?,
            _ if is_s7_value(value) => Self::from_s7(value)?,
            RAWSXP | LGLSXP | INTSXP | REALSXP | STRSXP | CPLXSXP => Self::from_default(value)?,
            _ if r_is_s4(value) => Self::from_s4(value)?,
            _ => Self::from_error(Error::Anyhow(anyhow!(
                "Unexpected type {}",
                r_type2char(r_typeof(value))
            ))),
        };

        Ok(out)
    }

    fn new(display_value: String, is_truncated: bool) -> Self {
        WorkspaceVariableDisplayValue {
            display_value,
            is_truncated,
        }
    }

    fn empty() -> Self {
        Self::new(String::from(""), false)
    }

    fn from_language(value: SEXP) -> Self {
        if r_inherits(value, "formula") {
            return match Self::from_formula(value) {
                Ok(display_value) => display_value,
                Err(err) => Self::from_error(harp::Error::Anyhow(err)),
            };
        }

        Self::from_error(Error::Anyhow(anyhow!("Unexpected language object type")))
    }

    fn from_formula(value: SEXP) -> anyhow::Result<Self> {
        // `format` for formula will return a character vector, splitting the expressions within
        // the formula, for instance `~{x + y}` will be split into `~` and `["~{", "x", "}"]`.
        let formatted: Vec<String> = RFunction::new("base", "format")
            .add(value)
            .call_in(ARK_ENVS.positron_ns)?
            .try_into()?;

        if formatted.is_empty() {
            return Err(anyhow!("Failed to format formula"));
        }

        let (mut truncated, mut display_value) =
            truncate_chars(formatted[0].clone(), MAX_DISPLAY_VALUE_LENGTH);

        if formatted.len() > 1 {
            display_value.push_str(" ...");
            truncated = true;
        }

        Ok(Self::new(display_value, truncated))
    }

    fn from_data_frame(value: SEXP) -> anyhow::Result<Self> {
        // Classes should provide an `ark_positron_variable_display_value()` method
        // if they need to opt out of ALTREP materialization here.
        let n_row = harp::DataFrame::n_row(value)?;
        let n_col = harp::DataFrame::n_col(value)?;

        let row_word = plural("row", n_row);
        let col_word = plural("column", n_col);

        let n_row = n_row.to_string();
        let n_col = n_col.to_string();

        let class = match r_classes(value) {
            None => String::from(""),
            Some(classes) => match classes.get_unchecked(0) {
                Some(class) => format!(" <{}>", class),
                None => String::from(""),
            },
        };

        let value = format!("[{n_row} {row_word} x {n_col} {col_word}]{class}");

        Ok(Self::new(value, false))
    }

    fn from_list(value: SEXP) -> Self {
        let names = Names::new(value, |_i| String::from(""));
        let entries =
            (0..r_length(value)).map(|i| (names.get_unchecked(i), harp::list_get(value, i)));
        Self::from_entries(entries)
    }

    fn from_entries<N: AsRef<str>>(entries: impl Iterator<Item = (N, SEXP)>) -> Self {
        let mut display_value = String::from("[");
        let mut is_truncated = false;

        for (i, (name, value)) in entries.enumerate() {
            if i > 0 {
                display_value.push_str(", ");
            }
            let display_i = Self::from(value);
            let name = name.as_ref();
            if !name.is_empty() {
                display_value.push_str(name);
                display_value.push_str(" = ");
            }
            display_value.push_str(&display_i.display_value);

            if display_value.len() > MAX_DISPLAY_VALUE_LENGTH || display_i.is_truncated {
                is_truncated = true;
                break;
            }
        }

        if !is_truncated {
            display_value.push(']');
        }

        Self::new(display_value, is_truncated)
    }

    fn from_closure(value: SEXP) -> Self {
        unsafe {
            let args = RFunction::from("args").add(value).call().unwrap();
            let formatted = RFunction::from("format").add(args.sexp).call().unwrap();
            let formatted = CharacterVector::new_unchecked(formatted);
            let out = formatted
                .iter()
                .take(formatted.len() - 1)
                .map(|o| o.unwrap())
                .join("");
            Self::new(out, false)
        }
    }

    fn from_env(value: SEXP) -> Self {
        // Get the environment and its length (excluding hidden bindings)
        let environment =
            Environment::new_filtered(RObject::view(value), EnvironmentFilter::ExcludeHidden);
        let environment_length = environment.length();

        // If the environment is empty, return the empty display value. If the environment is
        // large, return the large display value (because it may be too expensive to sort the
        // bindings). Otherwise, return a detailed display value that shows some or all of the
        // bindings in the environment.
        if environment_length == 0 {
            return Self::new(String::from("Empty Environment [0 values]"), false);
        }

        if environment_length > MAX_DISPLAY_VALUE_ENTRIES {
            return Self::new(
                format!("Large Environment [{} values]", environment_length),
                true,
            );
        }

        // For environment we don't display values, only names. So we don't need to create a
        // Variable for each bindings as we used to, and which caused an infinite recursion since
        // environments may be self-referential (posit-dev/positron#1690).
        let names = environment.names();

        // Build the detailed display value
        let mut display_value = String::new();

        let env_name = environment.name();
        if let Some(env_name) = env_name {
            display_value.push_str(format!("{env_name}: ").as_str())
        }

        display_value.push('{');

        let mut is_truncated = false;
        for (i, name) in names
            .iter()
            .filter(|name| !name.starts_with("."))
            .sorted_by(|lhs, rhs| Ord::cmp(&lhs, &rhs))
            .enumerate()
        {
            // If this isn't the first entry, append a space separator.
            if i > 0 {
                display_value.push_str(", ");
            }

            // Append the variable display name.
            display_value.push_str(name);

            // When the display value becomes too long, mark it as truncated and stop
            // building it.
            if i == 10 || display_value.len() > MAX_DISPLAY_VALUE_LENGTH {
                // If there are remaining entries, set the is_truncated flag and append a
                // counter of how many more entries there are.
                let remaining_entries = environment_length - 1 - i;
                if remaining_entries > 0 {
                    is_truncated = true;
                    display_value.push_str(&format!(" [{} more]", remaining_entries));
                }

                // Stop building the display value.
                break;
            }
        }

        display_value.push('}');

        // Return the display value.
        Self::new(display_value, is_truncated)
    }

    fn from_matrix(value: SEXP) -> anyhow::Result<Self> {
        let (n_row, n_col) = harp::Matrix::dim(value)?;

        let class = match r_classes(value) {
            None => String::from(" <matrix>"),
            Some(classes) => match classes.get_unchecked(0) {
                Some(class) => format!(" <{}>", class),
                None => String::from(" <matrix>"),
            },
        };

        let value = format!(
            "[{} {} x {} {}]{}",
            n_row,
            plural("row", n_row),
            n_col,
            plural("column", n_col),
            class
        );

        Ok(Self::new(value, false))
    }

    fn from_s4(value: SEXP) -> anyhow::Result<Self> {
        let result: Vec<String> = RObject::from(r_format_s4(value)?).try_into()?;
        let mut display_value = String::from("");
        for val in result.iter() {
            for char in val.chars() {
                if display_value.len() >= MAX_DISPLAY_VALUE_LENGTH {
                    return Ok(Self::new(display_value, true));
                }
                display_value.push(char);
            }
        }
        Ok(Self::new(display_value, false))
    }

    fn from_s7(value: SEXP) -> anyhow::Result<Self> {
        if matches!(
            r_typeof(value),
            RAWSXP | LGLSXP | INTSXP | REALSXP | STRSXP | CPLXSXP
        ) {
            // `s7_data()` returns `None` for empty vectors
            let Some(data) = s7_data(value) else {
                return Ok(Self::empty());
            };
            return Self::from_default(data.sexp);
        }

        let properties = s7_properties(value);
        Ok(Self::from_entries(
            properties
                .iter()
                .map(|(name, property)| (name, property.sexp)),
        ))
    }

    fn from_charsxp(_: SEXP) -> Self {
        Self::new(String::from("<CHARSXP>"), false)
    }

    fn from_default(value: SEXP) -> anyhow::Result<Self> {
        let formatted = FormattedVector::new(RObject::from(value))?;

        let mut display_value = String::with_capacity(MAX_DISPLAY_VALUE_LENGTH);
        let mut is_truncated = false;

        // Performance: value is potentially a very large vector, so we need to be careful
        // to not format every element of value. Instead only format the necessary elements
        // to display the first MAX_DISPLAY_VALUE_LENGTH characters.
        'outer: for (i, elt) in formatted.iter_take(MAX_DISPLAY_VALUE_LENGTH)?.enumerate() {
            if i > 0 {
                display_value.push(' ');
            }
            for char in elt.chars() {
                if display_value.len() >= MAX_DISPLAY_VALUE_LENGTH {
                    is_truncated = true;
                    break 'outer;
                }
                display_value.push(char);
            }
        }

        Ok(Self::new(display_value, is_truncated))
    }

    fn from_error(err: Error) -> Self {
        log::trace!("Error while formatting variable: {err:?}");
        Self::new(String::from("??"), true)
    }

    fn from_untruncated_string(mut value: String) -> Self {
        let Some((index, _)) = value.char_indices().nth(MAX_DISPLAY_VALUE_LENGTH) else {
            return Self::new(value, false);
        };

        // If an index is found, truncate the string to that index
        value.truncate(index);
        Self::new(value, true)
    }

    fn try_from_method(value: SEXP) -> Option<Self> {
        let display_value =
            ArkGenerics::VariableDisplayValue.try_dispatch::<String>(value, vec![RArgument::new(
                "width",
                RObject::from(MAX_DISPLAY_VALUE_LENGTH as i32),
            )]);

        let display_value = unwrap!(display_value, Err(err) => {
            log::error!("Failed to apply '{}': {err:?}", ArkGenerics::VariableDisplayValue);
            return None;
        });

        display_value.map(Self::from_untruncated_string)
    }
}

pub struct WorkspaceVariableDisplayType {
    pub display_type: String,
    pub type_info: String,
}

impl WorkspaceVariableDisplayType {
    /// Create a new WorkspaceVariableDisplayType from an R object.
    ///
    /// Parameters:
    /// - value: The R object to create the display type and type info for.
    /// - include_length: Whether to include the length of the object in the
    ///   display type.
    pub fn from(value: SEXP, include_length: bool) -> Self {
        match Self::try_from_method(value, include_length) {
            Err(err) => log::error!(
                "Error from '{}' method: {err}",
                ArkGenerics::VariableDisplayType
            ),
            Ok(None) => {},
            Ok(Some(display_type)) => return display_type,
        }

        if r_is_null(value) {
            return Self::simple(String::from("NULL"));
        }

        if r_is_s4(value) {
            return Self::from_class(value, String::from("S4"));
        }

        // We can't check attributes of CHARSXP, so we just short-circuit here
        if r_typeof(value) == CHARSXP {
            return Self::simple(String::from("CHARSXP"));
        }

        if r_is_simple_vector(value) {
            let display_type = match include_length {
                true => match r_vec_is_single_dimension_with_single_value(value) {
                    true => r_vec_type(value),
                    false => format!("{} [{}]", r_vec_type(value), r_vec_shape(value)),
                },
                false => r_vec_type(value),
            };

            let mut type_info = display_type.clone();
            if r_is_altrep(value) {
                type_info.push_str(r_altrep_class(value).as_str())
            }

            return Self::new(display_type, type_info);
        }

        let rtype = r_typeof(value);
        match rtype {
            EXPRSXP => {
                let default = match include_length {
                    true => format!("expression [{}]", unsafe { Rf_xlength(value) }),
                    false => String::from("expression"),
                };
                Self::from_class(value, default)
            },
            LANGSXP => Self::from_class(value, String::from("language")),
            CLOSXP => Self::from_class(value, String::from("function")),
            ENVSXP => Self::from_class(value, String::from("environment")),
            SYMSXP => {
                if r_is_null(value) {
                    Self::simple(String::from("missing"))
                } else {
                    Self::simple(String::from("symbol"))
                }
            },

            LISTSXP => match include_length {
                true => match pairlist_size(value) {
                    Ok(n) => Self::simple(format!("pairlist [{}]", n)),
                    Err(_) => Self::simple(String::from("pairlist [?]")),
                },
                false => Self::simple(String::from("pairlist")),
            },

            VECSXP => unsafe {
                if r_is_data_frame(value) {
                    let classes = r_classes(value).unwrap();
                    let dfclass = classes.get_unchecked(0).unwrap();
                    match include_length {
                        true => {
                            // Classes should provide an `ark_positron_variable_display_type()` method
                            // if they need to opt out of ALTREP materialization here.
                            let n_row: String = match harp::DataFrame::n_row(value) {
                                Ok(n_row) => n_row.to_string(),
                                Err(error) => {
                                    log::error!("Can't compute number of rows: {error}");
                                    String::from("?")
                                },
                            };
                            let n_col = match harp::DataFrame::n_col(value) {
                                Ok(n_col) => n_col.to_string(),
                                Err(error) => {
                                    log::error!("Can't compute number of columns: {error}");
                                    String::from("?")
                                },
                            };
                            let shape = format!("{n_row}, {n_col}");
                            let display_type = format!("{} [{}]", dfclass, shape);
                            Self::simple(display_type)
                        },
                        false => Self::simple(dfclass),
                    }
                } else {
                    let default = match include_length {
                        true => format!("list [{}]", Rf_xlength(value)),
                        false => String::from("list"),
                    };
                    Self::from_class(value, default)
                }
            },
            _ => Self::from_class(value, String::from("???")),
        }
    }

    fn simple(display_type: String) -> Self {
        Self {
            display_type,
            type_info: String::from(""),
        }
    }

    fn from_class(value: SEXP, default: String) -> Self {
        match r_classes(value) {
            None => Self::simple(default),
            Some(classes) => Self::new(
                classes.get_unchecked(0).unwrap(),
                classes.iter().map(|s| s.unwrap()).join("/"),
            ),
        }
    }

    fn try_from_method(value: SEXP, include_length: bool) -> anyhow::Result<Option<Self>> {
        let args = vec![RArgument::new(
            "include_length",
            RObject::from(include_length),
        )];
        let result: Option<String> = ArkGenerics::VariableDisplayType.try_dispatch(value, args)?;
        Ok(result.map(Self::simple))
    }

    fn new(display_type: String, type_info: String) -> Self {
        Self {
            display_type,
            type_info,
        }
    }
}

fn has_children(value: SEXP) -> bool {
    match ArkGenerics::VariableHasChildren.try_dispatch(value, vec![]) {
        Err(err) => log::error!(
            "Error from '{}' method: {err}",
            ArkGenerics::VariableHasChildren
        ),
        Ok(None) => {},
        Ok(Some(answer)) => return answer,
    }

    if RObject::view(value).is_s4() {
        unsafe {
            let names = RFunction::new("methods", ".slotNames")
                .add(value)
                .call()
                .unwrap();
            let names = CharacterVector::new_unchecked(names);
            names.len() > 0
        }
    } else if is_s7_value(value) {
        s7_has_properties(value) || s7_data_has_children(value)
    } else {
        match r_typeof(value) {
            VECSXP | EXPRSXP => unsafe { Rf_xlength(value) != 0 },
            LISTSXP => true,
            ENVSXP => {
                !Environment::new_filtered(RObject::view(value), EnvironmentFilter::ExcludeHidden)
                    .is_empty()
            },
            LGLSXP | RAWSXP | STRSXP | INTSXP | REALSXP | CPLXSXP => unsafe {
                Rf_xlength(value) > 1
            },
            _ => false,
        }
    }
}

fn has_viewer(value: SEXP, has_children: bool) -> bool {
    if r_is_function(value) {
        return true;
    }

    // Dispatch to the has_viewer method for any object
    match ArkGenerics::VariableHasViewer.try_dispatch::<bool>(value, vec![]) {
        Err(err) => {
            log::error!(
                "Error from '{}' method: {err}",
                ArkGenerics::VariableHasViewer
            );
            // The viewer method exists, but failed
            false
        },
        // The viewer method was found, use its result
        Ok(Some(val)) => val,
        // No method found: data frames and matrices open in the Data Explorer,
        // and other containers with children open in the Object Explorer.
        Ok(None) => {
            r_is_data_frame(value) ||
                r_is_matrix(value) ||
                (is_explorable(value) &&
                    (is_s7_value(value) || !r_is_atomic(value)) &&
                    has_children) ||
                is_viewable_character(value)
        },
    }
}

/// Whether the Object Explorer can show an object: a list or atomic vector (but
/// not a data frame or matrix), an environment, an S4 object, an S7 object (but
/// not one that extends a function), a pairlist, or an expression vector.
pub(crate) fn is_explorable(value: SEXP) -> bool {
    if r_is_null(value) || r_is_data_frame(value) || r_is_matrix(value) {
        return false;
    }
    if is_s7_value(value) {
        return r_typeof(value) != CLOSXP;
    }
    r_is_s4(value) ||
        r_is_atomic(value) ||
        matches!(r_typeof(value), VECSXP | EXPRSXP | ENVSXP | LISTSXP)
}

fn r_is_atomic(value: SEXP) -> bool {
    matches!(
        r_typeof(value),
        LGLSXP | INTSXP | REALSXP | CPLXSXP | STRSXP | RAWSXP
    )
}

/// Whether a non-empty character vector gets a viewer button in the Variables
/// pane. Full text search makes the Object Explorer most useful for these,
/// unlike other atomic vectors. Classed vectors qualify only if they inherit
/// from `character` (e.g. `glue`, `fs_path`). A single string is viewable only
/// if it's too long to show in full as a display value.
pub(crate) fn is_viewable_character(value: SEXP) -> bool {
    r_typeof(value) == STRSXP &&
        (!r_is_object(value) || r_inherits(value, "character")) &&
        r_dim(value) == r_null() &&
        match r_length(value) {
            0 => false,
            1 => {
                let elt = r_chr_get(value, 0);
                elt != r_str_na() && r_length(elt) as usize > MAX_DISPLAY_VALUE_LENGTH
            },
            _ => true,
        }
}

/// Try to view an object using a custom view method.
/// This dispatches to the `ark_positron_variable_view` method.
/// Returns Ok(true) if a custom view was handled, Ok(false) if no method found,
/// or Err if the method failed.
pub fn try_dispatch_view(value: SEXP) -> anyhow::Result<bool> {
    match ArkGenerics::VariableView.try_dispatch::<bool>(value, vec![]) {
        Err(err) => Err(anyhow!("Error in custom view: {err}")),
        Ok(None) => {
            // No custom view method found
            Ok(false)
        },
        Ok(Some(false)) => Err(anyhow!("Custom view method failed")),
        Ok(Some(true)) => Ok(true),
    }
}

#[derive(Clone)]
pub(crate) enum EnvironmentVariableNode {
    Concrete {
        object: RObject,
    },
    R6Node {
        object: RObject,
        name: String,
    },
    S7EnvironmentData {
        object: RObject,
    },
    /// A dynamic S7 property. Its value is computed by a getter, which we
    /// don't run, so it has no value and no children.
    S7DynamicProperty,
    Matrixcolumn {
        object: RObject,
        index: isize,
    },
    AtomicVectorElement {
        object: RObject,
        index: isize,
    },
}

pub struct PositronVariable {
    var: Variable,
}

impl PositronVariable {
    /**
     * Create a new Variable from a Binding
     */
    pub fn new(binding: &Binding) -> Self {
        let display_name = binding.name.to_string();

        match &binding.value {
            BindingValue::Active { .. } => Self::from_active_binding(display_name),
            BindingValue::Promise { promise } => {
                match pending::pending_variable(&display_name, promise.sexp) {
                    Some(var) => Self { var },
                    None => Self::from_promise(display_name, promise.sexp),
                }
            },
            BindingValue::Altrep { object, .. } | BindingValue::Standard { object, .. } => {
                let mut variable = Self::from(display_name.clone(), display_name, object.sexp);

                let size = match object.size() {
                    Ok(size) => size as i64,
                    Err(err) => {
                        log::warn!("Can't compute size of object: {err}");
                        0
                    },
                };

                variable.var.size = size;
                variable
            },
        }
    }

    /**
     * Create a new Variable from an R object
     */
    pub fn from(access_key: String, display_name: String, x: SEXP) -> Self {
        let WorkspaceVariableDisplayValue {
            display_value,
            is_truncated,
        } = WorkspaceVariableDisplayValue::from(x);
        let WorkspaceVariableDisplayType {
            display_type,
            type_info,
        } = WorkspaceVariableDisplayType::from(x, true);

        let kind = Self::variable_kind(x);
        let has_children = has_children(x);

        Self {
            var: Variable {
                access_key,
                display_name,
                display_value,
                display_type,
                type_info,
                kind,
                length: Self::variable_length(x) as i64,
                size: 0, // It's up to the caller to set the size.
                has_children,
                is_truncated,
                has_viewer: has_viewer(x, has_children),
                updated_time: Self::update_timestamp(),
                load_state: None,
            },
        }
    }

    pub fn var(&self) -> Variable {
        self.var.clone()
    }

    fn from_promise(display_name: String, promise: SEXP) -> Self {
        let display_value = local! {
            unsafe {
                let code = PRCODE(promise);
                match r_typeof(code) {
                    SYMSXP => {
                        Ok(RSymbol::new_unchecked(code).to_string())
                    },
                    LANGSXP => {
                        let fun = RSymbol::new(CAR(code))?;
                        if fun == "lazyLoadDBfetch" {
                            return Ok(String::from("(unevaluated)"))
                        }
                        harp::call::expr_deparse_collapse(code)
                    },
                    _ => Err(Error::UnexpectedType(r_typeof(code), vec!(SYMSXP, LANGSXP)))
                }
            }
        };

        let display_value = match display_value {
            Ok(x) => x,
            Err(err) => {
                log::error!("{err}");
                String::from("(unevaluated)")
            },
        };

        Self {
            var: Variable {
                access_key: display_name.clone(),
                display_name,
                display_value,
                display_type: String::from("promise"),
                type_info: String::from("promise"),
                kind: VariableKind::Lazy,
                length: 0,
                size: 0,
                has_children: false,
                is_truncated: false,
                has_viewer: false,
                updated_time: Self::update_timestamp(),
                load_state: None,
            },
        }
    }

    fn from_active_binding(display_name: String) -> Self {
        Self::from_unevaluated(display_name.clone(), display_name, "active binding")
    }

    fn from_dynamic_property(access_key: String, display_name: String) -> Self {
        Self::from_unevaluated(access_key, display_name, "dynamic property")
    }

    /// A placeholder for a value that is computed by user code on access. We
    /// don't run that code, so the value is left empty.
    fn from_unevaluated(access_key: String, display_name: String, display_type: &str) -> Self {
        Self {
            var: Variable {
                access_key,
                display_name,
                display_value: String::from(""),
                display_type: String::from(display_type),
                type_info: String::from(display_type),
                kind: VariableKind::Other,
                length: 0,
                size: 0,
                has_children: false,
                is_truncated: false,
                has_viewer: false,
                updated_time: Self::update_timestamp(),
                load_state: None,
            },
        }
    }

    fn variable_length(x: SEXP) -> usize {
        // Check for tabular data
        // We don't currently provide an ark hook for variable length, so we are somewhat
        // careful to only query n-col and never n-row for data frames, to avoid duckplyr
        // query materialization.
        if let Some(kind) = harp::table_kind(x) {
            return match kind {
                TableKind::Dataframe => match harp::DataFrame::n_col(x) {
                    Ok(n_col) => n_col as usize,
                    Err(error) => {
                        log::error!("Can't compute number of data frame columns: {error}");
                        0
                    },
                },
                TableKind::Matrix => match harp::Matrix::dim(x) {
                    Ok((_n_row, n_col)) => n_col as usize,
                    Err(error) => {
                        log::error!("Can't compute matrix dimensions: {error}");
                        0
                    },
                },
            };
        }

        // Otherwise treat as vector
        let rtype = r_typeof(x);
        match rtype {
            LGLSXP | RAWSXP | INTSXP | REALSXP | CPLXSXP | STRSXP | LISTSXP => unsafe {
                Rf_xlength(x) as usize
            },
            VECSXP => unsafe {
                // TODO: Support vctrs types like record vectors
                if r_inherits(x, "POSIXlt") && r_typeof(x) == VECSXP && r_length(x) > 0 {
                    Rf_xlength(VECTOR_ELT(x, 0)) as usize
                } else {
                    Rf_xlength(x) as usize
                }
            },
            _ => 0,
        }
    }

    fn variable_kind(x: SEXP) -> VariableKind {
        if x == unsafe { R_NilValue } {
            return VariableKind::Empty;
        }

        match try_from_method_variable_kind(x) {
            Err(err) => log::error!("Error from '{}' method: {err}", ArkGenerics::VariableKind),
            Ok(None) => {},
            Ok(Some(kind)) => return kind,
        }

        let obj = RObject::view(x);

        if obj.is_s4() {
            return VariableKind::Map;
        }

        if r_is_data_frame(x) {
            return VariableKind::Table;
        }

        // Function-based S7 objects are still functions. This check comes
        // before the factor check so S7 objects that extend `class_factor`
        // are explorable like other S7 objects.
        if is_s7_value(x) && r_typeof(x) != CLOSXP {
            return VariableKind::Map;
        }

        if r_inherits(x, "factor") {
            return VariableKind::Other;
        }

        // TODO: generic S3 object, not sure what it should be

        match r_typeof(x) {
            CLOSXP => VariableKind::Function,

            ENVSXP => {
                // this includes R6 objects
                VariableKind::Map
            },

            VECSXP => unsafe {
                let dim = Rf_getAttrib(x, R_DimSymbol);
                if dim != R_NilValue && Rf_xlength(dim) == 2 {
                    VariableKind::Table
                } else {
                    VariableKind::Map
                }
            },

            LGLSXP => unsafe {
                let dim = Rf_getAttrib(x, R_DimSymbol);
                if dim != R_NilValue && Rf_xlength(dim) == 2 {
                    VariableKind::Table
                } else if Rf_xlength(x) == 1 {
                    if LOGICAL_ELT(x, 0) == R_NaInt {
                        VariableKind::Empty
                    } else {
                        VariableKind::Boolean
                    }
                } else {
                    VariableKind::Collection
                }
            },

            INTSXP => unsafe {
                let dim = Rf_getAttrib(x, R_DimSymbol);
                if dim != R_NilValue && Rf_xlength(dim) == 2 {
                    VariableKind::Table
                } else if Rf_xlength(x) == 1 {
                    if INTEGER_ELT(x, 0) == R_NaInt {
                        VariableKind::Empty
                    } else {
                        VariableKind::Number
                    }
                } else {
                    VariableKind::Collection
                }
            },

            REALSXP => unsafe {
                let dim = Rf_getAttrib(x, R_DimSymbol);
                if dim != R_NilValue && Rf_xlength(dim) == 2 {
                    VariableKind::Table
                } else if Rf_xlength(x) == 1 {
                    if R_IsNA(REAL_ELT(x, 0)) == 1 {
                        VariableKind::Empty
                    } else {
                        VariableKind::Number
                    }
                } else {
                    VariableKind::Collection
                }
            },

            CPLXSXP => unsafe {
                let dim = Rf_getAttrib(x, R_DimSymbol);
                if dim != R_NilValue && Rf_xlength(dim) == 2 {
                    VariableKind::Table
                } else if Rf_xlength(x) == 1 {
                    let value = COMPLEX_ELT(x, 0);
                    if R_IsNA(value.r) == 1 || R_IsNA(value.i) == 1 {
                        VariableKind::Empty
                    } else {
                        VariableKind::Number
                    }
                } else {
                    VariableKind::Collection
                }
            },

            STRSXP => unsafe {
                let dim = Rf_getAttrib(x, R_DimSymbol);
                if dim != R_NilValue && Rf_xlength(dim) == 2 {
                    VariableKind::Table
                } else if Rf_xlength(x) == 1 {
                    if STRING_ELT(x, 0) == R_NaString {
                        VariableKind::Empty
                    } else {
                        VariableKind::String
                    }
                } else {
                    VariableKind::Collection
                }
            },

            RAWSXP => VariableKind::Bytes,
            _ => VariableKind::Other,
        }
    }

    pub fn inspect(env: RObject, path: &[String]) -> anyhow::Result<Vec<Variable>> {
        Ok(Self::inspect_children(env, path, 0..MAX_DISPLAY_VALUE_ENTRIES)?.0)
    }

    /// Inspects the children of the object at `path` below `object`, returning
    /// those in `range` along with the total number of children.
    pub(crate) fn inspect_children(
        object: RObject,
        path: &[String],
        range: Range<usize>,
    ) -> anyhow::Result<(Vec<Variable>, usize)> {
        // The first level of a pending binding is answered from its saved
        // record, without loading it
        if let [name] = path {
            if r_typeof(object.sexp) == ENVSXP {
                let x = unsafe { Rf_findVarInFrame(object.sexp, r_symbol!(name)) };
                if let Some(children) = pending::pending_children(x) {
                    return Ok(take_range(children, range));
                }
            }
        }

        let node = Self::resolve_object_from_path(object, path)?;

        match node {
            EnvironmentVariableNode::R6Node { object, name } => match name.as_str() {
                "<private>" => {
                    let env = Environment::new(object);
                    let enclos = Environment::new(RObject::new(env.find(".__enclos_env__")?));
                    let private = RObject::new(enclos.find("private")?);

                    Ok(Self::inspect_environment(private, range)?)
                },

                "<methods>" => Ok(Self::inspect_r6_methods(object, range)?),

                _ => Err(anyhow!("Unexpected path {:?}", path)),
            },

            EnvironmentVariableNode::S7EnvironmentData { object } => {
                Ok(Self::inspect_environment(object, range)?)
            },

            EnvironmentVariableNode::S7DynamicProperty => Ok((vec![], 0)),

            EnvironmentVariableNode::Concrete { object } => {
                // First try to dispatch GetChildren method and construct
                // variables from it.
                match Self::try_inspect_custom_method(object.sexp, range.clone()) {
                    Err(err) => log::error!(
                        "Failed to inspect with {}: {err}",
                        ArkGenerics::VariableGetChildren
                    ),
                    Ok(None) => {},
                    Ok(Some(variables)) => return Ok(variables),
                }

                if object.is_s4() {
                    Ok(Self::inspect_s4(object.sexp, range)?)
                } else if is_s7_value(object.sexp) {
                    Ok(take_range(Self::inspect_s7(object.sexp), range))
                } else {
                    match r_typeof(object.sexp) {
                        VECSXP | EXPRSXP => Ok(Self::inspect_list(object.sexp, range)?),
                        LISTSXP => Ok(Self::inspect_pairlist(object.sexp, range)?),
                        ENVSXP => {
                            if r_inherits(object.sexp, "R6") {
                                Ok(Self::inspect_r6(object, range)?)
                            } else {
                                Ok(Self::inspect_environment(object, range)?)
                            }
                        },
                        LGLSXP | RAWSXP | STRSXP | INTSXP | REALSXP | CPLXSXP => {
                            if r_is_matrix(object.sexp) {
                                Self::inspect_matrix(object.sexp, range)
                            } else {
                                Self::inspect_vector(object.sexp, range)
                            }
                        },
                        _ => Ok((vec![], 0)),
                    }
                }
            },

            EnvironmentVariableNode::Matrixcolumn { object, index } => {
                Self::inspect_matrix_column(object.sexp, index, range)
            },
            EnvironmentVariableNode::AtomicVectorElement { .. } => Ok((vec![], 0)),
        }
    }

    pub fn clip(
        env: RObject,
        path: &[String],
        _format: &ClipboardFormatFormat,
    ) -> anyhow::Result<String> {
        let node = Self::resolve_object_from_path(env, path)?;

        match node {
            EnvironmentVariableNode::Concrete { object } => {
                if r_is_data_frame(object.sexp) {
                    let formatted = RFunction::from(".ps.environment.clipboardFormatDataFrame")
                        .add(object)
                        .call()?;

                    Ok(FormattedVector::new(formatted)?.iter()?.join("\n"))
                } else if r_typeof(object.sexp) == CLOSXP {
                    let deparsed: Vec<String> = RFunction::from("deparse")
                        .add(object.sexp)
                        .call()?
                        .try_into()?;

                    Ok(deparsed.join("\n"))
                } else {
                    Ok(FormattedVector::new(object)?.iter()?.join(" "))
                }
            },
            EnvironmentVariableNode::R6Node { .. } => Ok(String::from("")),
            EnvironmentVariableNode::S7EnvironmentData { .. } => Ok(String::from("")),
            EnvironmentVariableNode::S7DynamicProperty => Ok(String::from("")),
            EnvironmentVariableNode::AtomicVectorElement { object, index } => {
                let formatted = FormattedVector::new(object)?;
                Ok(formatted.format_elt(index)?)
            },
            EnvironmentVariableNode::Matrixcolumn { object, index } => {
                let clipped = FormattedVector::new(object)?.column_iter(index)?.join(" ");
                Ok(clipped)
            },
        }
    }

    pub fn resolve_data_object(
        env: RObject,
        path: &[String],
    ) -> Result<RObject, harp::error::Error> {
        let resolved = Self::resolve_object_from_path(env, path)?;

        match resolved {
            EnvironmentVariableNode::Concrete { object } => Ok(object),

            _ => Err(harp::error::Error::InspectError {
                path: path.to_vec(),
            }),
        }
    }

    fn get_envsxp_child_node_at(
        object: RObject,
        access_key: &String,
    ) -> harp::Result<EnvironmentVariableNode> {
        let symbol = r_symbol!(access_key);
        let mut x = unsafe { Rf_findVarInFrame(object.sexp, symbol) };

        // Anything past the first level of a pending binding needs the value
        if pending::pending_key(x).is_some() {
            x = r_promise_force_with_rollback(x)?.sexp;
        }

        if r_typeof(x) == PROMSXP {
            // if we are here, it means the promise is either evaluated
            // already, i.e. PRVALUE() is bound or it is a promise to
            // something that is not a call or a symbol because it would
            // have been handled in Binding::new()

            // Actual promises, i.e. unevaluated promises can't be
            // expanded in the variables pane so we would not get here.

            let value = unsafe { PRVALUE(x) };
            if r_is_unbound(value) {
                x = unsafe { PRCODE(x) };
            } else {
                x = value;
            }
        }

        Ok(EnvironmentVariableNode::Concrete {
            object: RObject::new(x),
        })
    }

    fn get_concrete_child_node(
        object: RObject,
        access_key: &String,
    ) -> harp::Result<EnvironmentVariableNode> {
        // Concrete nodes are objects that are treated as is. Accessing an element from them
        // might result in special node types.

        // Check for the special access key `.Last.value`; we can only get the
        // value for this object by evaluating it in R
        if access_key == ".Last.value" {
            let last_robj = harp::environment::last_value()?;
            return Ok(EnvironmentVariableNode::Concrete { object: last_robj });
        }

        // First try to get child using a generic method
        // When building the children list of nodes that use a custom `get_children` method, the access_key is
        // formatted as "custom-{index}-{length(name)}-{name}". If the access_key has this format, we call the custom `get_child_at`,
        // method, if there's one available:
        match parse_custom_access_key(access_key) {
            Ok(None) => {}, // Do nothing and proceed,
            Ok(Some((name, index))) => {
                let node =
                    ArkGenerics::VariableGetChildAt.try_dispatch::<RObject>(object.sexp, vec![
                        RArgument::new("index", RObject::from(index + 1)), // Index is 0-based, so we convert to 1-based for R.
                        RArgument::new("name", name),
                    ]);
                match node {
                    Ok(None) => {
                        // The object doesn't have a custom get_child_at method. We continue to built-in methods.
                    },
                    Ok(Some(child)) => {
                        return Ok(EnvironmentVariableNode::Concrete { object: child });
                    },
                    Err(err) => {
                        // It's not safe to apply default methods in this case, because we rely on custom
                        // access keys, which could indicate the access index depending on the node implementation.
                        // See for instance, how it's used to index lists and atomic vectors.
                        return Err(harp::Error::Anyhow(err));
                    },
                }
            },
            Err(err) => {
                return Err(harp::Error::Anyhow(err));
            },
        }

        // For S4 objects, we acess child nodes using R_do_slot.
        if object.is_s4() {
            let name = r_symbol!(access_key);
            let child: RObject =
                harp::try_catch(|| unsafe { R_do_slot(object.sexp, name) }.into())?;
            return Ok(EnvironmentVariableNode::Concrete { object: child });
        }

        // For S7 objects, child nodes are the underlying data or a property.
        if is_s7_value(object.sexp) {
            let child = if access_key == S7_DATA_ACCESS_KEY {
                if r_typeof(object.sexp) == ENVSXP {
                    return Ok(EnvironmentVariableNode::S7EnvironmentData { object });
                }
                s7_data(object.sexp)
            } else {
                let name = access_key.strip_prefix(S7_PROPERTY_ACCESS_KEY_PREFIX);
                if name.is_some_and(|name| s7_property_is_dynamic_by_name(object.sexp, name)) {
                    return Ok(EnvironmentVariableNode::S7DynamicProperty);
                }
                name.and_then(|name| s7_property(object.sexp, name))
            };
            let Some(child) = child else {
                return Err(harp::Error::Anyhow(anyhow!(
                    "Unexpected S7 child at {access_key}"
                )));
            };
            return Ok(EnvironmentVariableNode::Concrete { object: child });
        }

        // R6 objects may be accessed with special elements called <methods> and <private>.
        // For them, we'll have to build the next node artifically.
        if r_inherits(object.sexp, "R6") && access_key.starts_with("<") {
            return Ok(EnvironmentVariableNode::R6Node {
                object,
                name: access_key.clone(),
            });
        }

        match r_typeof(object.sexp) {
            ENVSXP => Self::get_envsxp_child_node_at(object, access_key),
            VECSXP | EXPRSXP => {
                let index = parse_index(access_key)?;
                Ok(EnvironmentVariableNode::Concrete {
                    object: RObject::new(harp::list_get(object.sexp, index)),
                })
            },
            LISTSXP => {
                let mut pairlist = object.sexp;
                let index = parse_index(access_key)?;
                for _i in 0..index {
                    pairlist = unsafe { CDR(pairlist) };
                }
                Ok(EnvironmentVariableNode::Concrete {
                    object: RObject::new(unsafe { CAR(pairlist) }),
                })
            },
            LGLSXP | RAWSXP | STRSXP | INTSXP | REALSXP | CPLXSXP => {
                if r_is_matrix(object.sexp) {
                    Ok(EnvironmentVariableNode::Matrixcolumn {
                        object,
                        index: parse_index(access_key)?,
                    })
                } else {
                    Ok(EnvironmentVariableNode::AtomicVectorElement {
                        object,
                        index: parse_index(access_key)?,
                    })
                }
            },
            _ => Err(harp::Error::Anyhow(anyhow!(
                "Unexpected child at {access_key}"
            ))),
        }
    }

    pub(crate) fn get_child_node_at(
        node: EnvironmentVariableNode,
        path_elt: &String,
    ) -> harp::Result<EnvironmentVariableNode> {
        match node {
            EnvironmentVariableNode::Concrete { object } => {
                Self::get_concrete_child_node(object, path_elt)
            },

            EnvironmentVariableNode::R6Node { object, name } => {
                match name.as_str() {
                    "<private>" => {
                        let env = Environment::new(object);
                        let enclos = Environment::new(RObject::new(env.find(".__enclos_env__")?));
                        let private = Environment::new(RObject::new(enclos.find("private")?));

                        // TODO: it seems unlikely that private would host active bindings
                        //       so find() is fine, we can assume this is concrete
                        Ok(EnvironmentVariableNode::Concrete {
                            object: RObject::new(private.find(path_elt)?),
                        })
                    },

                    _ => {
                        // Technically we'd also implement this for `<methods>`, but because `methods`
                        // are all functions which always `have_children=false` we don't need to.
                        Err(harp::Error::Anyhow(anyhow!(
                            "You can only get children from <private>, got {path_elt}"
                        )))
                    },
                }
            },

            EnvironmentVariableNode::S7EnvironmentData { object } => {
                Self::get_envsxp_child_node_at(object, path_elt)
            },

            EnvironmentVariableNode::S7DynamicProperty => Err(harp::Error::Anyhow(anyhow!(
                "Can't get children of a dynamic property, got {path_elt}"
            ))),

            EnvironmentVariableNode::AtomicVectorElement { .. } => Err(harp::Error::Anyhow(
                anyhow!("Can't subset an atomic vector even further, got {path_elt}"),
            )),

            EnvironmentVariableNode::Matrixcolumn { object, index } => unsafe {
                let dim = IntegerVector::new(Rf_getAttrib(object.sexp, R_DimSymbol))?;
                let n_row = dim.get_unchecked(0).unwrap() as isize;
                let row_index = parse_index(path_elt)?;

                Ok(EnvironmentVariableNode::AtomicVectorElement {
                    object,
                    index: n_row * index + row_index,
                })
            },
        }
    }

    pub(crate) fn resolve_object_from_path(
        object: RObject,
        path: &[String],
    ) -> harp::Result<EnvironmentVariableNode> {
        let mut node = EnvironmentVariableNode::Concrete { object };

        for path_elt in path {
            node = Self::get_child_node_at(node, path_elt)?
        }

        Ok(node)
    }

    /// Inspects a list or an expression vector.
    fn inspect_list(
        value: SEXP,
        range: Range<usize>,
    ) -> Result<(Vec<Variable>, usize), harp::error::Error> {
        let names = Names::new(value, |i| format!("[[{}]]", i + 1));
        let total = r_length(value) as usize;

        let variables: Vec<Variable> = (range.start..range.end.min(total))
            .map(|i| i as isize)
            .map(|i| {
                let (_, display_name) =
                    truncate_chars(names.get_unchecked(i), MAX_DISPLAY_VALUE_LENGTH);
                Self::from(i.to_string(), display_name, harp::list_get(value, i)).var()
            })
            .collect();

        Ok((variables, total))
    }

    fn inspect_matrix(matrix: SEXP, range: Range<usize>) -> anyhow::Result<(Vec<Variable>, usize)> {
        let matrix = RObject::new(matrix);
        let (_n_row, n_col) = harp::Matrix::dim(matrix.sexp)?;

        let make_variable = |access_key, display_name, display_value, is_truncated| Variable {
            access_key,
            display_name,
            display_value,
            display_type: String::from(""),
            type_info: String::from(""),
            kind: VariableKind::Collection,
            length: 1,
            size: 0,
            has_children: true,
            is_truncated,
            has_viewer: false,
            updated_time: Self::update_timestamp(),
            load_state: None,
        };

        let formatted = FormattedVector::new(matrix)?;
        let n_col = n_col as usize;
        let mut variables = Vec::with_capacity(range.len().min(n_col));

        for col in range.start..range.end.min(n_col) {
            // The display value of columns concatenates the column vector values into a
            // single string with maximum length of MAX_DISPLAY_VALUE_LENGTH.
            let mut is_truncated = false;
            let mut display_value = String::with_capacity(MAX_DISPLAY_VALUE_LENGTH);

            let iter = formatted
                // Even if each column element takes 0 characters, `MAX_DISPLAY_VALUE_LENGTH`
                // is enough to fill the display value because we need to account for the space
                // between elements.
                .column_iter_n(col as isize, MAX_DISPLAY_VALUE_LENGTH)?
                .enumerate();

            'outer: for (i, elt) in iter {
                if i > 0 {
                    display_value.push(' ');
                }
                for char in elt.chars() {
                    if display_value.len() >= MAX_DISPLAY_VALUE_LENGTH {
                        is_truncated = true;
                        // We break the outer loop to avoid adding more characters to the
                        // display value.
                        break 'outer;
                    }
                    display_value.push(char);
                }
            }

            variables.push(make_variable(
                format!("{}", col),
                format!("[, {}]", col + 1),
                display_value,
                is_truncated,
            ));
        }

        Ok((variables, n_col))
    }

    fn inspect_matrix_column(
        matrix: SEXP,
        index: isize,
        range: Range<usize>,
    ) -> anyhow::Result<(Vec<Variable>, usize)> {
        let column = harp::table::tbl_get_column(matrix, index as i32, harp::TableKind::Matrix)?;
        let start = range.start;
        let (variables, total) = Self::inspect_vector(column.sexp, range)?;

        let variables: Vec<Variable> = variables
            .into_iter()
            .enumerate()
            .map(|(row, mut var)| {
                var.display_name = format!("[{}, {}]", start + row + 1, index + 1);
                var
            })
            .collect();

        Ok((variables, total))
    }

    fn inspect_vector(vector: SEXP, range: Range<usize>) -> anyhow::Result<(Vec<Variable>, usize)> {
        let vector = RObject::new(vector);

        let r_type = r_typeof(vector.sexp);
        let kind = match r_type {
            STRSXP => VariableKind::String,
            RAWSXP => VariableKind::Bytes,
            LGLSXP => VariableKind::Boolean,
            INTSXP | REALSXP | CPLXSXP => VariableKind::Number,
            _ => {
                log::warn!("Unexpected vector type: {r_type}");
                VariableKind::Other
            },
        };

        let make_variable =
            |access_key, display_name, display_value, kind, is_truncated| Variable {
                access_key,
                display_name,
                display_value,
                display_type: String::from(""),
                type_info: String::from(""),
                kind,
                length: 1,
                size: 0,
                has_children: false,
                is_truncated,
                has_viewer: false,
                updated_time: Self::update_timestamp(),
                load_state: None,
            };

        let formatted = FormattedVector::new(vector.clone())?;
        let names = Names::new(vector.sexp, |i| format!("[{}]", i + 1));

        let variables: Vec<Variable> = formatted
            .iter_range(range.clone())?
            .zip(range)
            .map(|(value, i)| {
                let (is_truncated, display_value) = truncate_chars(value, MAX_DISPLAY_VALUE_LENGTH);
                // Names are arbitrarily set by users, so we add a safeguard to truncate them
                // to avoid massive names that could break communications with the frontend.
                let (_, display_name) =
                    truncate_chars(names.get_unchecked(i as isize), MAX_DISPLAY_VALUE_LENGTH);

                make_variable(
                    format!("{}", i),
                    display_name,
                    display_value,
                    kind.clone(),
                    is_truncated,
                )
            })
            .collect();

        Ok((variables, r_length(vector.sexp) as usize))
    }

    /// Creates an update timestamp for a variable
    fn update_timestamp() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    fn inspect_pairlist(
        value: SEXP,
        range: Range<usize>,
    ) -> Result<(Vec<Variable>, usize), harp::error::Error> {
        let mut out: Vec<Variable> = vec![];

        let mut pairlist = value;
        unsafe {
            let mut i = 0;
            while pairlist != R_NilValue {
                r_assert_type(pairlist, &[LISTSXP])?;

                if range.contains(&i) {
                    let tag = TAG(pairlist);
                    let display_name = if r_is_null(tag) {
                        format!("[[{}]]", i + 1)
                    } else {
                        String::from(RSymbol::new_unchecked(tag))
                    };

                    out.push(Self::from(i.to_string(), display_name, CAR(pairlist)).var());
                }

                pairlist = CDR(pairlist);
                i += 1;
            }

            Ok((out, i))
        }
    }

    fn inspect_r6(
        value: RObject,
        range: Range<usize>,
    ) -> Result<(Vec<Variable>, usize), harp::error::Error> {
        let mut has_private = false;
        let mut has_methods = false;

        let env = Environment::new(value);
        let mut childs: Vec<Variable> = env
            .iter()
            .filter_map(|b| b.ok())
            .filter(|b: &Binding| {
                if b.name == ".__enclos_env__" {
                    if let BindingValue::Standard { object, .. } = &b.value {
                        has_private =
                            Environment::new(RObject::view(object.sexp)).exists("private");
                    }

                    false
                } else if b.is_hidden() {
                    false
                } else {
                    match &b.value {
                        BindingValue::Standard { object, .. } |
                        BindingValue::Altrep { object, .. }
                            if r_typeof(object.sexp) == CLOSXP =>
                        {
                            has_methods = true;
                            false
                        },
                        BindingValue::Standard { .. } | BindingValue::Altrep { .. } => true,

                        // active bindings and promises
                        _ => true,
                    }
                }
            })
            .map(|b| Self::new(&b).var())
            .collect();

        childs.sort_by(|a, b| a.display_name.cmp(&b.display_name));

        if has_private {
            childs.push(Variable {
                access_key: String::from("<private>"),
                display_name: String::from("private"),
                display_value: String::from("Private fields and methods"),
                display_type: String::from(""),
                type_info: String::from(""),
                kind: VariableKind::Other,
                length: 0,
                size: 0,
                has_children: true,
                is_truncated: false,
                has_viewer: false,
                updated_time: Self::update_timestamp(),
                load_state: None,
            });
        }

        if has_methods {
            childs.push(Variable {
                access_key: String::from("<methods>"),
                display_name: String::from("methods"),
                display_value: String::from("Methods"),
                display_type: String::from(""),
                type_info: String::from(""),
                kind: VariableKind::Other,
                length: 0,
                size: 0,
                has_children: true,
                is_truncated: false,
                has_viewer: false,
                updated_time: Self::update_timestamp(),
                load_state: None,
            });
        }

        Ok(take_range(childs, range))
    }

    fn inspect_environment(
        value: RObject,
        range: Range<usize>,
    ) -> Result<(Vec<Variable>, usize), harp::error::Error> {
        let mut bindings: Vec<Binding> =
            Environment::new_filtered(value, EnvironmentFilter::ExcludeHidden)
                .iter()
                .filter_map(|b| b.ok())
                .collect();

        bindings.sort_by_cached_key(|b| b.name.to_string());
        let (bindings, total) = take_range(bindings, range);
        Ok((bindings.iter().map(|b| Self::new(b).var()).collect(), total))
    }

    fn inspect_s4(
        value: SEXP,
        range: Range<usize>,
    ) -> Result<(Vec<Variable>, usize), harp::error::Error> {
        let mut out: Vec<Variable> = vec![];

        unsafe {
            let slot_names = RFunction::new("methods", ".slotNames").add(value).call()?;

            let slot_names = CharacterVector::new_unchecked(slot_names.sexp);
            let total = slot_names.len();
            for display_name in slot_names
                .iter()
                .skip(range.start)
                .take(range.len())
                .flatten()
            {
                let slot_symbol = r_symbol!(display_name);
                let slot: RObject = harp::try_catch(|| R_do_slot(value, slot_symbol).into())?;
                let access_key = display_name.clone();
                out.push(PositronVariable::from(access_key, display_name, slot.sexp).var());
            }

            Ok((out, total))
        }
    }

    fn inspect_s7(value: SEXP) -> Vec<Variable> {
        let mut out: Vec<Variable> = vec![];

        if r_typeof(value) == ENVSXP {
            out.push(Self::s7_environment_data_var(value));
        } else if let Some(data) = s7_data(value) {
            let access_key = String::from(S7_DATA_ACCESS_KEY);
            let display_name = String::from(".data");
            out.push(PositronVariable::from(access_key, display_name, data.sexp).var());
        }

        for (name, property) in s7_property_entries(value) {
            let access_key = format!("{S7_PROPERTY_ACCESS_KEY_PREFIX}{name}");
            let variable = match property {
                Some(property) => PositronVariable::from(access_key, name, property.sexp),
                None => PositronVariable::from_dynamic_property(access_key, name),
            };
            out.push(variable.var());
        }

        out
    }

    /// The `.data` child of an S7 object that extends an environment. We can't
    /// remove the class and properties from a copy of an environment as we do
    /// for vectors, so we build the variable here and treat the object as a
    /// plain environment when inspecting it.
    fn s7_environment_data_var(value: SEXP) -> Variable {
        let WorkspaceVariableDisplayValue {
            display_value,
            is_truncated,
        } = WorkspaceVariableDisplayValue::from_env(value);
        let has_children =
            !Environment::new_filtered(RObject::view(value), EnvironmentFilter::ExcludeHidden)
                .is_empty();

        Variable {
            access_key: String::from(S7_DATA_ACCESS_KEY),
            display_name: String::from(".data"),
            display_value,
            display_type: String::from("environment"),
            type_info: String::from("environment"),
            kind: VariableKind::Map,
            length: 0,
            size: 0,
            has_children,
            is_truncated,
            has_viewer: false,
            updated_time: Self::update_timestamp(),
            load_state: None,
        }
    }

    fn inspect_r6_methods(
        value: RObject,
        range: Range<usize>,
    ) -> Result<(Vec<Variable>, usize), harp::error::Error> {
        let mut out: Vec<Variable> = Environment::new(value)
            .iter()
            .filter_map(|b| b.ok())
            .filter(|b: &Binding| match &b.value {
                BindingValue::Standard { object, .. } => r_typeof(object.sexp) == CLOSXP,

                _ => false,
            })
            .map(|b| Self::new(&b).var())
            .collect();

        out.sort_by(|a, b| a.display_name.cmp(&b.display_name));

        Ok(take_range(out, range))
    }

    fn try_inspect_custom_method(
        value: SEXP,
        range: Range<usize>,
    ) -> anyhow::Result<Option<(Vec<Variable>, usize)>> {
        let result: Option<RObject> = ArkGenerics::VariableGetChildren
            .try_dispatch(value, vec![])
            .map_err(harp::Error::Anyhow)?;

        match result {
            None => Ok(None),
            Some(value) => {
                // Make sure value is a list before using inspect_list
                if !r_typeof(value.sexp) == LISTSXP {
                    return Err(anyhow!(
                        "Expected `{}` to return a list.",
                        ArkGenerics::VariableGetChildren
                    ));
                }

                // This is essentially the same as Self::inspect_list but with modified `access_key`
                // that adds more information about the object:
                // 1. Provide the name and the index for the `get_child_at` method.
                // 2. (Not necessary) Given an access key, we can detect if we want to apply a custom get_child_method.
                let list = List::new(value.sexp)?;
                let n = list.len();

                let names = match value.names() {
                    None => vec![None; n],
                    Some(names) => names,
                };

                let variables = list
                    .iter()
                    .zip(names.iter())
                    .enumerate()
                    .skip(range.start)
                    .take(range.len())
                    .map(|(i, (x, name))| {
                        // The acess key is formatted as `custom-{index}-{length(name)}-{name}`
                        // where:
                        // - index: is the position of the element in children's list
                        // - length(name): the original length of the name, before truncation.
                        // - name: a possibly truncated name. Very large names could cause problems
                        //   when transfered to the UI.
                        let (access_name, name_len) = match name {
                            Some(nm) => {
                                let truncated_name: String =
                                    nm.chars().take(MAX_DISPLAY_VALUE_LENGTH).collect();
                                (truncated_name, nm.len())
                            },
                            None => (String::from(""), 0),
                        };

                        let access_key = format!("custom-{i}-{name_len}-{access_name}");

                        let display_name = name.clone().unwrap_or(format!("[[{}]]", i + 1));
                        Self::from(access_key, display_name, x).var()
                    })
                    .collect();

                Ok(Some((variables, n)))
            },
        }
    }
}

pub(crate) fn parse_custom_access_key(access_key: &str) -> anyhow::Result<Option<(RObject, i32)>> {
    let parsed_access_key: Vec<&str> = access_key.splitn(4, '-').collect();

    if parsed_access_key.len() != 4 {
        return Ok(None);
    };

    if parsed_access_key[0] != "custom" {
        return Ok(None);
    };

    let index = match parsed_access_key[1].parse::<i32>() {
        Err(_) => return Ok(None), // Not an access_key in the required format
        Ok(i) => i,
    };

    let name_len = match parsed_access_key[2].parse::<usize>() {
        Err(_) => return Ok(None), // Not an access_key in the required format
        Ok(name_len) => name_len,
    };

    let name: RObject = match parsed_access_key[3] {
        "" => RObject::from(r_null()), // Empty string, means a `NULL` name
        nm => {
            if nm.len() == name_len {
                RObject::from(nm)
            } else {
                // Name has been truncated, we pass it as `NULL`
                RObject::from(r_null())
            }
        },
    };

    Ok(Some((name, index)))
}

fn try_from_method_variable_kind(value: SEXP) -> anyhow::Result<Option<VariableKind>> {
    let kind: Option<String> = ArkGenerics::VariableKind.try_dispatch(value, vec![])?;
    match kind {
        None => Ok(None),
        // We want to parse a VariableKind from it's string representation.
        // We do that by reading from a json which is just `"{kind}"`.
        Some(kind) => Ok(serde_json::from_str(format!(r#""{kind}""#).as_str())?),
    }
}

pub fn is_binding_fancy(binding: &Binding) -> bool {
    matches!(
        &binding.value,
        BindingValue::Active { .. } | BindingValue::Altrep { .. }
    )
}

pub fn plain_binding_force_with_rollback(binding: &Binding) -> anyhow::Result<RObject> {
    match &binding.value {
        BindingValue::Standard { object, .. } => Ok(object.clone()),
        BindingValue::Promise { promise, .. } => Ok(r_promise_force_with_rollback(promise.sexp)?),
        _ => Err(anyhow!("Unexpected binding type")),
    }
}

/// Access key of the `.data` child of S7 objects that extend a base type.
pub(crate) const S7_DATA_ACCESS_KEY: &str = "<data>";

/// Prefix of the access keys of S7 properties. Property names can be any
/// string, so the prefix keeps them from clashing with `S7_DATA_ACCESS_KEY`
/// and other special keys such as `.Last.value`.
pub(crate) const S7_PROPERTY_ACCESS_KEY_PREFIX: &str = "@";

/// S7 classes, generics, and methods are themselves S7 objects. They are
/// shown as plain functions, so they don't get the S7 treatment.
pub(crate) fn is_s7_value(x: SEXP) -> bool {
    r_is_s7(x) && !is_s7_metaobject(x)
}

fn is_s7_metaobject(x: SEXP) -> bool {
    ["S7_class", "S7_generic", "S7_method"]
        .iter()
        .any(|class| r_inherits(x, class))
}

/// Returns the static properties of an S7 object, in declaration order.
fn s7_properties(x: SEXP) -> Vec<(String, RObject)> {
    s7_property_entries(x)
        .into_iter()
        .filter_map(|(name, value)| Some((name, value?)))
        .collect()
}

/// Returns all properties of an S7 object, in declaration order.
///
/// Property values are stored as attributes, so they are read directly. A
/// property set to `NULL` has no attribute and is returned as `NULL`. Dynamic
/// properties (those with a getter) have no value, because computing it would
/// run user code.
fn s7_property_entries(x: SEXP) -> Vec<(String, Option<RObject>)> {
    let Some(specs) = s7_property_specs(x) else {
        return vec![];
    };
    let Some(names) = specs.names() else {
        return vec![];
    };

    names
        .into_iter()
        .enumerate()
        .filter_map(|(i, name)| {
            let name = name?;
            let spec = RObject::view(harp::list_get(specs.sexp, i as isize));
            if s7_property_is_dynamic(&spec) {
                return Some((name, None));
            }
            let value = s7_property_value(x, &name);
            Some((name, Some(value)))
        })
        .collect()
}

/// Returns the value of a static property. Returns `None` for dynamic or
/// unknown properties.
fn s7_property(x: SEXP, name: &str) -> Option<RObject> {
    let spec = s7_property_spec(x, name)?;
    if s7_property_is_dynamic(&spec) {
        return None;
    }
    Some(s7_property_value(x, name))
}

/// Whether `name` is a dynamic property of `x`. False for unknown properties.
fn s7_property_is_dynamic_by_name(x: SEXP, name: &str) -> bool {
    s7_property_spec(x, name).is_some_and(|spec| s7_property_is_dynamic(&spec))
}

fn s7_property_spec(x: SEXP, name: &str) -> Option<RObject> {
    let specs = s7_property_specs(x)?;
    list_get_by_name(&specs, name)
}

fn s7_has_properties(x: SEXP) -> bool {
    s7_property_specs(x).is_some_and(|specs| r_length(specs.sexp) > 0)
}

fn s7_property_names(x: SEXP) -> Vec<String> {
    let Some(names) = s7_property_specs(x).and_then(|specs| specs.names()) else {
        return vec![];
    };
    names.into_iter().flatten().collect()
}

/// The property specifications are a named list stored in the `properties`
/// attribute of the class object (see [s7_class]).
fn s7_property_specs(x: SEXP) -> Option<RObject> {
    let class = s7_class(x)?;
    let specs = class.get_attribute("properties")?;
    (r_typeof(specs.sexp) == VECSXP).then_some(specs)
}

/// Returns the S7 class object of an S7 instance, like `S7::S7_class()`.
///
/// S7 1.0.0 stores the class in the `class` binding of an environment in the
/// `_S7_class` attribute. Earlier versions store the class itself in the
/// `S7_class` attribute.
fn s7_class(x: SEXP) -> Option<RObject> {
    let object = RObject::view(x);

    let Some(class_ref) = object.get_attribute(S7_CLASS_REF_ATTRIBUTE) else {
        return object.get_attribute(S7_CLASS_ATTRIBUTE_LEGACY);
    };
    if r_typeof(class_ref.sexp) != ENVSXP {
        return None;
    }
    Environment::view(class_ref.sexp).get("class").ok()
}

/// The instance attributes that S7 uses for bookkeeping rather than for
/// properties, in all supported S7 versions.
const S7_CLASS_REF_ATTRIBUTE: &str = "_S7_class";
const S7_CLASS_ATTRIBUTE_LEGACY: &str = "S7_class";
const S7_INTERNAL_ATTRIBUTES: [&str; 3] = [
    S7_CLASS_REF_ATTRIBUTE,
    "_S7_version",
    S7_CLASS_ATTRIBUTE_LEGACY,
];

fn s7_property_is_dynamic(spec: &RObject) -> bool {
    list_get_by_name(spec, "getter").is_some_and(|getter| !r_is_null(getter.sexp))
}

fn s7_property_value(x: SEXP, name: &str) -> RObject {
    RObject::view(x)
        .get_attribute(name)
        .unwrap_or_else(|| RObject::from(r_null()))
}

fn list_get_by_name(list: &RObject, name: &str) -> Option<RObject> {
    if r_typeof(list.sexp) != VECSXP {
        return None;
    }
    let index = list
        .names()?
        .iter()
        .position(|elt_name| elt_name.as_deref() == Some(name))?;
    Some(RObject::view(harp::list_get(list.sexp, index as isize)))
}

/// Whether the data of an S7 object has children of its own, by the same
/// rules as a plain vector, list, or environment. Without properties, a
/// `.data` child that can't be expanded would only repeat the summary row.
fn s7_data_has_children(x: SEXP) -> bool {
    match r_typeof(x) {
        VECSXP | EXPRSXP => r_length(x) > 0,
        LGLSXP | RAWSXP | STRSXP | INTSXP | REALSXP | CPLXSXP => r_length(x) > 1,
        ENVSXP => !Environment::new_filtered(RObject::view(x), EnvironmentFilter::ExcludeHidden)
            .is_empty(),
        _ => false,
    }
}

/// For an environment, removing attributes would modify the original object,
/// so only vector and list data can be extracted with `s7_data()`.
fn s7_has_vector_data(x: SEXP) -> bool {
    let is_vector = matches!(
        r_typeof(x),
        LGLSXP | INTSXP | REALSXP | CPLXSXP | STRSXP | RAWSXP | VECSXP | EXPRSXP
    );
    is_vector && r_length(x) > 0
}

/// Returns the data of an S7 object without its properties and S7 classes.
/// Other attributes, such as `names` and `dim`, are kept.
///
/// Unlike `S7::S7_data()`, the class of an S3 parent such as `class_factor`
/// or `class_Date` is kept, so the data is formatted as a factor or a date
/// instead of as raw codes or numbers.
///
/// `unclass()` returns a new object, so we can remove attributes from it
/// without affecting `x`. For large vectors that new object is an ALTREP
/// wrapper that shares the data of `x`, so we don't copy the data or
/// materialize ALTREP vectors.
fn s7_data(x: SEXP) -> Option<RObject> {
    if !s7_has_vector_data(x) {
        return None;
    }

    let data = RFunction::new("base", "unclass").add(x).call().log_err()?;
    for name in s7_property_names(x) {
        data.set_attribute(&name, r_null());
    }
    for name in S7_INTERNAL_ATTRIBUTES {
        data.set_attribute(name, r_null());
    }

    if let Some(class) = s7_s3_parent_class(x) {
        data.set_attribute("class", class.sexp);
    }

    Some(data)
}

/// Returns the S3 class vector of the S3 class that an S7 object extends,
/// such as `"factor"` or `c("POSIXct", "POSIXt")`. Returns `None` if the
/// object extends a base type or no parent at all.
///
/// The parent chain starts at the S7 class of the object (see [s7_class]) and
/// follows the `parent` attribute of each S7 class. An S3 parent is an
/// `S7_S3_class`, a list with the class vector in its `class` element.
fn s7_s3_parent_class(x: SEXP) -> Option<RObject> {
    let mut class = s7_class(x)?;
    while r_inherits(class.sexp, "S7_class") {
        class = class.get_attribute("parent")?;
    }

    if !r_inherits(class.sexp, "S7_S3_class") {
        return None;
    }
    list_get_by_name(&class, "class")
}

/// Takes the elements of `items` in `range`, returning them with the total
/// number of items.
fn take_range<T>(items: Vec<T>, range: Range<usize>) -> (Vec<T>, usize) {
    let total = items.len();
    let items = items
        .into_iter()
        .skip(range.start)
        .take(range.len())
        .collect();
    (items, total)
}

pub(crate) fn parse_index(x: &str) -> harp::Result<isize> {
    x.parse::<isize>().map_err(|err| {
        harp::Error::Anyhow(anyhow!("Expected to be able to parse into integer: {err}"))
    })
}

// We need to be careful when truncating the string, we don't want to return invalid
// UTF8 sequences. `chars` makes sure we are not splitting a UTF8 character in half.
// See also https://doc.rust-lang.org/book/ch08-02-strings.html#slicing-strings
fn truncate_chars(value: String, len: usize) -> (bool, String) {
    if value.len() > len {
        (true, value.chars().take(len).collect())
    } else {
        (false, value.clone())
    }
}

#[cfg(test)]
mod tests {
    use harp;

    use super::*;
    use crate::fixtures::package_is_installed;
    use crate::r_task;

    #[test]
    fn test_variable_with_methods() {
        r_task(|| {
            // Register the display value method
            harp::parse_eval_global(
                r#"
                .ark.register_method("ark_positron_variable_display_value", "foo", function(x, width) {
                    # We return a large string and make sure it gets truncated.
                    paste0(rep("a", length.out = 2*width), collapse="")
                })

                .ark.register_method("ark_positron_variable_display_type", "foo", function(x, include_length) {
                    paste0("foo (", length(x), ")")
                })

                .ark.register_method("ark_positron_variable_has_children", "foo", function(x) {
                    TRUE
                })

                .ark.register_method("ark_positron_variable_kind", "foo", function(x) {
                    "other"
                })

                .ark.register_method("ark_positron_variable_has_viewer", "foo", function(x) {
                    TRUE
                })

                .ark.register_method("ark_positron_variable_get_children", "foo", function(x) {
                    children <- list(
                        "hello" = list(a = 1, b = 2),
                        "bye" = "testing",
                        c(1, 2, 3),
                        c(1, 2, 3, 4)
                    )
                    # Make a very large name to test truncation
                    names(children)[4] <- paste0(rep(letters, 100), collapse = "")
                    children
                })

                .ark.register_method("ark_positron_variable_get_child_at", "foo", function(x, ..., index, name) {
                    if (!is.null(name) && name == "hello") {
                        list(a = 1, b = 2)
                    } else if (index == 2) {
                        "testing"
                    } else if (index == 3) {
                        c(1, 2, 3)
                    } else if (index == 4) {
                        # The fourth element name is very large, so it should
                        # be discarded by ark.
                        if (!is.null(name)) {
                            stop("Name should have been discarded")
                        }
                        c(1, 2, 3, 4)
                    } else {
                        stop("Unexpected")
                    }
                })
                "#,
            )
            .unwrap();

            // Create an object with that class in an env.
            let env = harp::parse_eval_base(
                r#"
            local({
                env <- new.env(parent = emptyenv())
                env$x <- structure(list(1,2,3), class = "foo")
                env
            })
            "#,
            )
            .unwrap();

            let path = vec![];
            let variables = PositronVariable::inspect(env.clone(), &path).unwrap();

            assert_eq!(variables.len(), 1);
            let variable = variables[0].clone();

            assert_eq!(variable.display_value, "a".repeat(MAX_DISPLAY_VALUE_LENGTH));

            assert_eq!(variable.display_type, String::from("foo (3)"));

            assert!(variable.has_children);

            assert_eq!(variable.kind, VariableKind::Other);

            // The has_viewer method returns TRUE, so the object has a viewer
            assert!(variable.has_viewer);

            // Now inspect `x`
            let path = vec![String::from("x")];
            let variables = PositronVariable::inspect(env.clone(), &path).unwrap();

            assert_eq!(variables.len(), 4);

            // Now inspect a list inside x
            let path = vec![String::from("x"), variables[0].access_key.clone()];
            let list = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(list.len(), 2);

            let path = vec![String::from("x"), variables[2].access_key.clone()];
            let vector = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(vector.len(), 3);

            let path = vec![String::from("x"), variables[3].access_key.clone()];
            let vector = PositronVariable::inspect(env, &path).unwrap();
            assert_eq!(vector.len(), 4);

            // avoid interference with other tests that might use a "foo" class
            harp::parse_eval_global(
                r#"
                .ark.unregister_method("ark_positron_variable_display_value", "foo")
                .ark.unregister_method("ark_positron_variable_display_type", "foo")
                .ark.unregister_method("ark_positron_variable_has_children", "foo")
                .ark.unregister_method("ark_positron_variable_has_viewer", "foo")
                .ark.unregister_method("ark_positron_variable_kind", "foo")
                .ark.unregister_method("ark_positron_variable_get_children", "foo")
                .ark.unregister_method("ark_positron_variable_get_child_at", "foo")
                "#,
            )
            .unwrap();
        })
    }

    #[test]
    fn test_has_viewer_data_frame_subclass() {
        r_task(|| {
            // Create an object with that class in an env.
            let env = harp::parse_eval_base(
                r#"
            local({
                env <- new.env(parent = emptyenv())
                env$x <- structure(data.frame(x = 1, y = 2), class = c("foo", "data.frame"))
                env
            })
            "#,
            )
            .unwrap();

            let has_viewer = || {
                let path = vec![];
                let variables = PositronVariable::inspect(env.clone(), &path).unwrap();

                assert_eq!(variables.len(), 1);
                let variable = variables[0].clone();
                variable.has_viewer
            };

            assert!(has_viewer());

            harp::parse_eval_global(
                r#"
                .ark.register_method("ark_positron_variable_has_viewer", "foo", function(x) {
                    FALSE
                })
                "#,
            )
            .unwrap();

            assert!(!has_viewer());

            harp::parse_eval_global(
                r#"
                .ark.unregister_method("ark_positron_variable_has_viewer", "foo")
                "#,
            )
            .unwrap();
        })
    }

    #[test]
    fn test_has_viewer_character() {
        r_task(|| {
            let viewable =
                |code: &str| is_viewable_character(harp::parse_eval_global(code).unwrap().sexp);
            assert!(!viewable("'walnuts'"));
            assert!(viewable("strrep('a', 101)"));
            assert!(!viewable("NA_character_"));
            assert!(viewable("c(a = 'a', b = 'b')"));
            assert!(viewable(
                "structure(c('a', 'b'), class = c('glue', 'character'))"
            ));
            assert!(!viewable("structure(c('a', 'b'), class = 'foo')"));
            assert!(!viewable("character()"));
            assert!(!viewable("matrix(letters[1:4], 2)"));
            assert!(!viewable("factor('a')"));
            assert!(!viewable("1:3"));
        })
    }

    #[test]
    fn test_inspect_r6() {
        r_task(|| {
            // Skip test if R6 is not installed
            if !package_is_installed("R6") {
                return;
            }

            // Create an environment that contains an R6 class and an instance
            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
            Person <- R6::R6Class("Person",
                public = list(
                    name = NULL,
                    friend = NULL,
                    initialize = function(name = NA, friend = NA) {
                        self$name <- name
                        self$friend <- friend
                    },
                    greet = function() {
                        cat(paste0("Hello, my name is ", self$name, ".\n"))
                    }
                ),
                private = list(
                    get_friend = function() {
                        self$friend
                    }
                ),
                active = list(
                    active_name = function() {
                        stop("Variables pane should not evaluate active bindings.")
                    }
                )
            )

            x = Person$new("ann", NA)
            "#,
                env.clone(),
            )
            .unwrap();

            // Inspect the class instance
            let path = vec![String::from("x")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();

            // Is the active binding correctly handled?
            assert_eq!(fields.len(), 5);
            let n_active_bindings = fields
                .iter()
                .filter(|v| v.display_name.eq("active_name"))
                .map(|v| {
                    assert_eq!(v.display_value, "");
                    assert_eq!(v.display_type, "active binding");
                })
                .count();
            assert_eq!(n_active_bindings, 1);

            // Can we inspect the list of methods?
            let path = vec![String::from("x"), String::from("<methods>")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(fields.len(), 3);
            let names: Vec<String> = fields.iter().map(|v| v.display_name.clone()).collect();
            assert_eq!(names, vec![
                String::from("clone"),
                String::from("greet"),
                String::from("initialize")
            ]);

            // Can we get a list of private methods?
            let path = vec![String::from("x"), String::from("<private>")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(fields.len(), 1);
            let names: Vec<String> = fields.iter().map(|v| v.display_name.clone()).collect();
            assert_eq!(names, vec![String::from("get_friend"),]);
        })
    }

    #[test]
    fn test_inspect_list() {
        r_task(|| {
            // Create an environment that contains an R6 class and an instance
            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                x <- list(
                    a = 123,
                    b = list(1,2,3),
                    1,
                    list(1,2,3)
                )
            "#,
                env.clone(),
            )
            .unwrap();

            // Inspect the list
            let path = vec![String::from("x")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();

            assert_eq!(fields.len(), 4);

            // Make sure we can see something with display_name a
            assert_eq!(fields.iter().filter(|v| v.display_name.eq("a")).count(), 1);

            // Check that the display value is correct for `a`
            assert_eq!(fields[0].display_value, "123");

            // Make sure empty named are formatted
            assert_eq!(
                fields.iter().filter(|v| v.display_name.eq("[[3]]")).count(),
                1
            );

            // Can we inspect list internals
            let path = vec![String::from("x"), String::from("1")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();

            assert_eq!(fields.len(), 3);
            fields.iter().enumerate().for_each(|(index, value)| {
                let index = index + 1; // R indexes start from 1
                assert_eq!(value.display_name, format!("[[{index}]]"));
            });
        })
    }

    fn inspect_from_expr(code: &str) -> Vec<Variable> {
        let env = Environment::new(harp::parse_eval_base("new.env(parent = emptyenv())").unwrap());
        let value = harp::parse_eval_base(code).unwrap();
        env.bind("x".into(), &value);
        // Inspect the S4 object
        let path = vec![String::from("x")];
        PositronVariable::inspect(env.into(), &path).unwrap()
    }

    #[test]
    fn test_inspect_s4() {
        r_task(|| {
            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                setClass("Person", representation(name = "character", age = "numeric", objects = "list"))
                x <- new("Person", name = "x", age = 31, objects = list(1,2,3))
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![];
            let vars = PositronVariable::inspect(env.clone(), &path).unwrap();

            assert_eq!(vars.len(), 1);
            // Matching equality is not nice because the default `format` method for S4 objects
            // uses different quoting characters on Windows vs Unix.
            // Unix: <S4 class ‘ddiMatrix’ [package “Matrix”] with 4 slots>
            // Windows: <S4 class 'ddiMatrix' [package "Matrix"] with 4 slots>
            assert!(vars[0].display_value.starts_with("<S4 class"));

            // Inspect the S4 object
            let path = vec![String::from("x")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();

            assert_eq!(fields.len(), 3);

            // Can we inspect `objects`?
            let path = vec![String::from("x"), String::from("objects")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();

            assert_eq!(fields.len(), 3);
            fields.iter().enumerate().for_each(|(index, value)| {
                let index = index + 1; // R indexes start from 1
                assert_eq!(value.display_name, format!("[[{index}]]"));
            });
        })
    }

    #[test]
    fn test_inspect_s7() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                Dog <- S7::new_class("Dog", properties = list(
                    name = S7::class_character,
                    age = S7::class_numeric,
                    toys = S7::class_list,
                    owner = S7::class_any,
                    age_months = S7::new_property(getter = function(self) {
                        stop("Variables pane should not evaluate dynamic properties.")
                    })
                ))
                x <- Dog(name = "Lola", age = 11, toys = list("ball", "rope"))
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![];
            let vars = PositronVariable::inspect(env.clone(), &path).unwrap();
            let x = vars.iter().find(|var| var.display_name == "x").unwrap();

            assert_eq!(
                x.display_value,
                r#"[name = "Lola", age = 11, toys = ["ball", "rope"], owner = NULL]"#
            );
            assert_eq!(x.display_type, "Dog");
            assert_eq!(x.type_info, "Dog/S7_object");
            assert_eq!(x.kind, VariableKind::Map);
            assert!(x.has_children);

            let path = vec![String::from("x")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            let names: Vec<&str> = fields
                .iter()
                .map(|field| field.display_name.as_str())
                .collect();
            assert_eq!(names, vec!["name", "age", "toys", "owner", "age_months"]);

            // Dynamic properties are listed but not evaluated
            assert_eq!(fields[4].display_value, "");
            assert_eq!(fields[4].display_type, "dynamic property");
            assert!(!fields[4].has_children);

            let path = vec![String::from("x"), fields[2].access_key.clone()];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[1].display_value, r#""rope""#);
        })
    }

    #[test]
    fn test_s7_dynamic_property_is_not_evaluated() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                Dog <- S7::new_class("Dog", properties = list(
                    name = S7::class_character,
                    age_months = S7::new_property(getter = function(self) {
                        stop("Variables pane should not evaluate dynamic properties.")
                    })
                ))
                x <- Dog(name = "Lola")
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![String::from("x")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(fields[1].display_name, "age_months");

            let path = vec![String::from("x"), fields[1].access_key.clone()];
            let clipped =
                PositronVariable::clip(env.clone(), &path, &ClipboardFormatFormat::TextPlain)
                    .unwrap();
            assert_eq!(clipped, "");
            let (children, total) =
                PositronVariable::inspect_children(env.clone(), &path, 0..10).unwrap();
            assert!(children.is_empty());
            assert_eq!(total, 0);

            // A property that doesn't exist is still an error
            let path = vec![
                String::from("x"),
                format!("{S7_PROPERTY_ACCESS_KEY_PREFIX}unknown"),
            ];
            assert!(PositronVariable::resolve_object_from_path(env.clone(), &path).is_err());
        })
    }

    #[test]
    fn test_inspect_s7_with_base_type() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                Tagged <- S7::new_class("Tagged", parent = S7::class_list, properties = list(
                    tag = S7::class_character
                ))
                x <- Tagged(list(a = 1, b = 2, c = 3), tag = "abc")
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![String::from("x")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            let names: Vec<&str> = fields
                .iter()
                .map(|field| field.display_name.as_str())
                .collect();
            assert_eq!(names, vec![".data", "tag"]);
            assert_eq!(fields[0].display_type, "list [3]");
            assert_eq!(fields[0].display_value, "[a = 1, b = 2, c = 3]");

            let path = vec![String::from("x"), fields[0].access_key.clone()];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            let names: Vec<&str> = fields
                .iter()
                .map(|field| field.display_name.as_str())
                .collect();
            assert_eq!(names, vec!["a", "b", "c"]);

            // The original object keeps its attributes
            let class: Vec<String> = harp::parse_eval0("class(x)", env.clone())
                .unwrap()
                .try_into()
                .unwrap();
            assert_eq!(class, vec!["Tagged", "list", "S7_object"]);
        })
    }

    #[test]
    fn test_s7_class_and_generic_are_functions() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                Dog <- S7::new_class("Dog", properties = list(name = S7::class_character))
                speak <- S7::new_generic("speak", "x")
                S7::method(speak, Dog) <- function(x) "woof"
                speak_dog <- S7::method(speak, Dog)
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![];
            let vars = PositronVariable::inspect(env.clone(), &path).unwrap();

            let names: Vec<&str> = vars.iter().map(|var| var.display_name.as_str()).collect();
            assert_eq!(names, vec!["Dog", "speak", "speak_dog"]);
            for var in vars {
                assert_eq!(var.kind, VariableKind::Function);
                assert!(!var.has_children);
            }
        })
    }

    #[test]
    fn test_inspect_s7_with_function_base_type() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                Labelled <- S7::new_class("Labelled", parent = S7::class_function, properties = list(
                    label = S7::class_character
                ))
                x <- Labelled(function(y) y + 1, label = "inc")
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![];
            let vars = PositronVariable::inspect(env.clone(), &path).unwrap();
            let x = vars.iter().find(|var| var.display_name == "x").unwrap();
            assert_eq!(x.kind, VariableKind::Function);
            assert_eq!(x.display_value, "function (y) ");
            assert!(x.has_children);

            let path = vec![String::from("x")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            let names: Vec<&str> = fields
                .iter()
                .map(|field| field.display_name.as_str())
                .collect();
            assert_eq!(names, vec!["label"]);
            assert_eq!(fields[0].display_value, r#""inc""#);
        })
    }

    #[test]
    fn test_inspect_s7_with_expression_base_type() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                Exprs <- S7::new_class("Exprs", parent = S7::class_expression, properties = list(
                    note = S7::class_character
                ))
                x <- Exprs(expression(a + b, c), note = "n")
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![String::from("x")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            let names: Vec<&str> = fields
                .iter()
                .map(|field| field.display_name.as_str())
                .collect();
            assert_eq!(names, vec![".data", "note"]);
            assert_eq!(fields[0].display_type, "expression [2]");

            let path = vec![String::from("x"), fields[0].access_key.clone()];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(fields.len(), 2);
        })
    }

    #[test]
    fn test_inspect_s7_property_names_do_not_collide() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            // Property names that match the `.Last.value` and `.data` access keys
            harp::parse_eval0(
                r#"
                Odd <- S7::new_class(
                    "Odd",
                    parent = S7::class_character,
                    properties = list(`.Last.value` = S7::class_list, `<data>` = S7::class_list)
                )
                x <- Odd(c("a", "b", "c", "d"), `.Last.value` = list(1, 2), `<data>` = list(1, 2, 3))
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![String::from("x")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            let names: Vec<&str> = fields
                .iter()
                .map(|field| field.display_name.as_str())
                .collect();
            assert_eq!(names, vec![".data", ".Last.value", "<data>"]);

            let n_children: Vec<usize> = fields
                .iter()
                .map(|field| {
                    let path = vec![String::from("x"), field.access_key.clone()];
                    PositronVariable::inspect(env.clone(), &path).unwrap().len()
                })
                .collect();
            assert_eq!(n_children, vec![4, 2, 3]);
        })
    }

    #[test]
    fn test_s7_empty_vector_has_no_children() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                Empty <- S7::new_class("Empty", parent = S7::class_character)
                x <- Empty()
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![];
            let vars = PositronVariable::inspect(env.clone(), &path).unwrap();
            let x = vars.iter().find(|var| var.display_name == "x").unwrap();
            assert_eq!(x.display_value, "");
            assert!(!x.has_children);

            let path = vec![String::from("x")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert!(fields.is_empty());
        })
    }

    #[test]
    fn test_s7_has_children_only_if_data_or_properties_do() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                Num <- S7::new_class("Num", parent = S7::class_double)
                Labeled <- S7::new_class("Labeled", parent = S7::class_double, properties = list(
                    label = S7::class_character
                ))
                Env <- S7::new_S3_class("Env", constructor = function(.data = new.env()) {
                    structure(.data, class = "Env")
                })
                Store <- S7::new_class("Store", parent = Env)
                scalar <- Num(1)
                pair <- Num(c(1, 2))
                labeled <- Labeled(1, label = "a")
                store <- Store()
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![];
            let vars = PositronVariable::inspect(env.clone(), &path).unwrap();
            let has_children = |name: &str| {
                let var = vars.iter().find(|var| var.display_name == name).unwrap();
                var.has_children
            };
            assert!(!has_children("scalar"));
            assert!(has_children("pair"));
            assert!(has_children("labeled"));
            assert!(!has_children("store"));
        })
    }

    #[test]
    fn test_s7_data_frame_is_table() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                Annotated <- S7::new_class("Annotated", parent = S7::class_data.frame, properties = list(
                    note = S7::class_character
                ))
                x <- Annotated(data.frame(a = 1:2, b = 3:4), note = "hi")
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![];
            let vars = PositronVariable::inspect(env.clone(), &path).unwrap();
            let x = vars.iter().find(|var| var.display_name == "x").unwrap();

            assert_eq!(x.kind, VariableKind::Table);
            assert_eq!(x.display_value, "[2 rows x 2 columns] <Annotated>");
            assert!(x.has_viewer);
        })
    }

    #[test]
    fn test_inspect_s7_with_environment_base_type() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            // S7 doesn't allow `class_environment` as a parent, but an S3 class
            // whose instances are environments is allowed
            harp::parse_eval0(
                r#"
                Env <- S7::new_S3_class("Env", constructor = function(.data = new.env()) {
                    structure(.data, class = "Env")
                })
                Store <- S7::new_class("Store", parent = Env, properties = list(
                    tag = S7::class_character
                ))
                x <- Store(tag = "abc")
                x$count <- 1
                x$items <- list("a", "b")
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![String::from("x")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            let names: Vec<&str> = fields
                .iter()
                .map(|field| field.display_name.as_str())
                .collect();
            assert_eq!(names, vec![".data", "tag"]);
            assert_eq!(fields[0].display_type, "environment");
            assert_eq!(fields[0].display_value, "{count, items}");
            assert_eq!(fields[0].kind, VariableKind::Map);
            assert!(fields[0].has_children);

            let path = vec![String::from("x"), fields[0].access_key.clone()];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            let names: Vec<&str> = fields
                .iter()
                .map(|field| field.display_name.as_str())
                .collect();
            assert_eq!(names, vec!["count", "items"]);

            let path = vec![
                String::from("x"),
                String::from(S7_DATA_ACCESS_KEY),
                String::from("items"),
            ];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[1].display_value, r#""b""#);

            // The original object keeps its attributes
            let class: Vec<String> = harp::parse_eval0("class(x)", env.clone())
                .unwrap()
                .try_into()
                .unwrap();
            assert_eq!(class, vec!["Store", "Env", "S7_object"]);
        })
    }

    #[test]
    fn test_s7_with_atomic_base_type_shows_data() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                Measure <- S7::new_class("Measure", parent = S7::class_double, properties = list(
                    units = S7::class_character
                ))
                x <- Measure(c(1.5, 2.5), units = "cm")
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![];
            let vars = PositronVariable::inspect(env.clone(), &path).unwrap();
            let x = vars.iter().find(|var| var.display_name == "x").unwrap();
            assert_eq!(x.display_value, "1.5 2.5");
            assert!(!x.is_truncated);
        })
    }

    #[test]
    fn test_s7_with_s3_parent_keeps_s3_class() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                Lvl <- S7::new_class("Lvl", parent = S7::class_factor)
                SubLvl <- S7::new_class("SubLvl", parent = Lvl, properties = list(
                    note = S7::class_character
                ))
                Day <- S7::new_class("Day", parent = S7::class_Date)
                lvl <- Lvl(factor(c("lo", "hi", "lo")))
                sub <- SubLvl(factor(c("a", "b")), note = "x")
                day <- Day(as.Date("2026-10-20"))
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![];
            let vars = PositronVariable::inspect(env.clone(), &path).unwrap();
            let display_value = |name: &str| {
                let var = vars.iter().find(|var| var.display_name == name).unwrap();
                var.display_value.clone()
            };
            assert_eq!(display_value("lvl"), r#""lo" "hi" "lo""#);
            assert_eq!(display_value("sub"), r#""a" "b""#);
            assert_eq!(display_value("day"), r#""2026-10-20""#);

            // The `.data` child keeps the S3 class too
            let path = vec![String::from("sub")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(fields[0].display_name, ".data");
            assert_eq!(fields[0].display_value, r#""a" "b""#);

            let path = vec![String::from("day")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(fields[0].display_name, ".data");
            assert_eq!(fields[0].display_value, r#""2026-10-20""#);
        })
    }

    #[test]
    fn test_s7_with_factor_parent_is_map() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                Lvl <- S7::new_class("Lvl", parent = S7::class_factor)
                lvl <- Lvl(factor(c("lo", "hi", "lo")))
                f <- factor(c("lo", "hi", "lo"))
            "#,
                env.clone(),
            )
            .unwrap();

            let path = vec![];
            let vars = PositronVariable::inspect(env.clone(), &path).unwrap();
            let kind = |name: &str| {
                let var = vars.iter().find(|var| var.display_name == name).unwrap();
                var.kind.clone()
            };
            assert_eq!(kind("lvl"), VariableKind::Map);
            assert_eq!(kind("f"), VariableKind::Other);

            // The `.data` child is a plain factor
            let path = vec![String::from("lvl")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(fields[0].display_name, ".data");
            assert_eq!(fields[0].kind, VariableKind::Other);
        })
    }

    #[test]
    fn test_inspect_s7_data_is_not_copied() {
        r_task(|| {
            if !package_is_installed("S7") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"
                Measure <- S7::new_class("Measure", parent = S7::class_double, properties = list(
                    unit = S7::class_character
                ))
                x <- Measure(as.double(1:1e6), unit = "m")
            "#,
                env.clone(),
            )
            .unwrap();

            // The data is an ALTREP wrapper around the original vector, not a copy
            let path = vec![String::from("x")];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(fields[0].display_name, ".data");
            assert_eq!(fields[0].display_type, "dbl [1000000]");
            assert_eq!(fields[0].type_info, "dbl [1000000]base::wrap_real");

            let path = vec![String::from("x"), fields[0].access_key.clone()];
            let fields = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(fields.len(), MAX_DISPLAY_VALUE_ENTRIES);
            assert_eq!(fields[0].display_value, "1");

            // The original object keeps its attributes
            let unit: String = harp::parse_eval0("attr(x, 'unit')", env.clone())
                .unwrap()
                .try_into()
                .unwrap();
            assert_eq!(unit, "m");
        })
    }

    #[test]
    fn test_inspect_expression() {
        r_task(|| {
            let vars = inspect_from_expr("expression(a + b, c)");
            assert_eq!(vars.len(), 2);
            assert_eq!(vars[0].display_name, "[[1]]");
        })
    }

    #[test]
    fn test_truncation() {
        r_task(|| {
            let vars = inspect_from_expr("as.list(1:10000)");
            assert_eq!(vars.len(), MAX_DISPLAY_VALUE_ENTRIES);

            let vars = inspect_from_expr("1:10000");
            assert_eq!(vars.len(), MAX_DISPLAY_VALUE_ENTRIES);

            let vars = inspect_from_expr("rep(letters, length.out = 10000)");
            assert_eq!(vars.len(), MAX_DISPLAY_VALUE_ENTRIES);

            let vars = inspect_from_expr("matrix(0, ncol = 10000, nrow = 10000)");
            assert_eq!(vars.len(), MAX_DISPLAY_VALUE_ENTRIES);
            assert_eq!(vars[0].display_value.len(), MAX_DISPLAY_VALUE_LENGTH);
            assert!(vars[0].is_truncated);

            let vars = inspect_from_expr("new.env(parent=emptyenv())");
            assert_eq!(vars.len(), 0);

            let vars = inspect_from_expr(
                "list2env(structure(as.list(1:10000), names = paste0('a', 1:10000)))",
            );
            assert_eq!(vars.len(), MAX_DISPLAY_VALUE_ENTRIES);
            assert_eq!(vars[0].display_name, "a1");

            let vars = inspect_from_expr(
                "rep(paste0(rep(letters, length.out = 10000), collapse = ''), 10)",
            );
            assert_eq!(vars.len(), 10);
            assert_eq!(vars[0].display_value.len(), MAX_DISPLAY_VALUE_LENGTH);
            assert!(vars[0].is_truncated);

            let vars = inspect_from_expr(
                "structure(1:10, names = rep(paste(rep(letters, length.out = 10000), collapse = ''), 10))",
            );
            assert_eq!(vars[0].display_name.len(), MAX_DISPLAY_VALUE_LENGTH);

            let vars = inspect_from_expr(
                "structure(as.list(1:10), names = rep(paste(rep(letters, length.out = 10000), collapse = ''), 10))",
            );
            assert_eq!(vars[0].display_name.len(), MAX_DISPLAY_VALUE_LENGTH);
        })
    }

    #[test]
    fn test_support_formula() {
        r_task(|| {
            let vars = inspect_from_expr("list(x = x ~ y + z + a)");
            assert_eq!(vars[0].display_value, "x ~ y + z + a");

            let vars = inspect_from_expr("list(x = x ~ {y + z + a})");
            assert_eq!(vars[0].display_value, "x ~ { ...");
            assert!(vars[0].is_truncated);

            let formula: String = (0..100).map(|i| format!("x{i}")).collect_vec().join(" + ");
            let vars = inspect_from_expr(format!("list(x = x ~ {formula})").as_str());

            assert!(vars[0].is_truncated);
            // The deparser truncates the formula at 70 characters so we don't expect to get to
            // MAX_DISPLAY_VALUE_LENGTH. We do have protections if this behavior changes, though.
            assert_eq!(vars[0].display_value.len(), 70);
        })
    }

    #[test]
    fn test_truncation_on_matrices() {
        r_task(|| {
            let env = Environment::new_empty();
            let value = harp::parse_eval_base("matrix(0, nrow = 10000, ncol = 10000)").unwrap();
            env.bind("x".into(), &value);

            // Inspect the matrix, we should see the list of columns truncated
            let path = vec![String::from("x")];
            let vars = PositronVariable::inspect(env.clone().into(), &path).unwrap();
            assert_eq!(vars.len(), MAX_DISPLAY_VALUE_ENTRIES);

            // Now inspect the first column
            let path = vec![String::from("x"), vars[0].access_key.clone()];
            let vars = PositronVariable::inspect(env.into(), &path).unwrap();
            assert_eq!(vars.len(), MAX_DISPLAY_VALUE_ENTRIES);
            assert_eq!(vars[0].display_name, "[1, 1]");
        });
    }

    #[test]
    fn test_string_truncation() {
        r_task(|| {
            let env = Environment::new_empty();
            let value = harp::parse_eval_base("paste(1:5e6, collapse = ' - ')").unwrap();
            env.bind("x".into(), &value);

            let path = vec![];
            let vars = PositronVariable::inspect(env.into(), &path).unwrap();
            assert_eq!(vars.len(), 1);
            assert_eq!(vars[0].display_value.len(), MAX_DISPLAY_VALUE_LENGTH);
            assert!(vars[0].is_truncated);

            // Test for the empty string
            let env = Environment::new_empty();
            let value = harp::parse_eval_base("''").unwrap();
            env.bind("x".into(), &value);

            let path = vec![];
            let vars = PositronVariable::inspect(env.into(), &path).unwrap();
            assert_eq!(vars.len(), 1);
            assert_eq!(vars[0].display_value, "\"\"");
        });
    }

    #[test]
    fn test_s4_with_different_length() {
        r_task(|| {
            let env = Environment::new_empty();
            // Matrix::Matrix objects have length != 1, but their format() method returns a length 1 character
            // describing their class.
            let value = harp::parse_eval_base("Matrix::Matrix(0, nrow= 10, ncol = 10)").unwrap();
            env.bind("x".into(), &value);

            let path = vec![];
            let vars = PositronVariable::inspect(env.into(), &path).unwrap();
            assert_eq!(vars.len(), 1);
            assert!(vars[0].display_value.starts_with("<S4 class"),);
        })
    }

    #[test]
    fn test_charsxp() {
        r_task(|| {
            // Skip test if rlang is not installed
            if let Ok(false) = harp::parse_eval_global(r#".ps.is_installed("rlang")"#)
                .unwrap()
                .try_into()
            {
                return;
            }

            let env = Environment::new_empty();
            let value = harp::parse_eval_base(r#"rlang:::chr_get("foo", 0L)"#).unwrap();
            env.bind("x".into(), &value);

            let path = vec![];
            let vars = PositronVariable::inspect(env.into(), &path).unwrap();
            assert_eq!(vars.len(), 1);
            assert_eq!(vars[0].display_value, "<CHARSXP>");
        })
    }

    #[test]
    fn test_matrix_display() {
        r_task(|| {
            // Test 10x10 matrix
            let env = Environment::new_empty();
            let value =
                harp::parse_eval_base("matrix(paste(1:90, collapse = ' - '), nrow = 9, ncol = 10)")
                    .unwrap();
            env.bind("x".into(), &value);
            let path = vec![];
            let vars = PositronVariable::inspect(env.clone().into(), &path).unwrap();
            assert_eq!(vars.len(), 1);
            assert_eq!(vars[0].display_value, "[9 rows x 10 columns] <matrix>");

            // Test consistency between data.frame and matrix display
            let value = harp::parse_eval_base(
                "data.frame(matrix(paste(1:90, collapse = ' - '), nrow = 9, ncol = 10))",
            )
            .unwrap();
            env.bind("y".into(), &value);
            let path = vec![];
            let vars = PositronVariable::inspect(env.into(), &path).unwrap();
            assert_eq!(vars.len(), 2);
            let display_value_matrix = vars[0].display_value.split('<').next().unwrap();
            let display_value_df = vars[1].display_value.split('<').next().unwrap();
            assert_eq!(display_value_matrix, display_value_df);

            // Test plurals
            let env = Environment::new_empty();
            let value =
                harp::parse_eval_base("matrix(paste(1:100, collapse = ' - '), nrow = 1, ncol = 1)")
                    .unwrap();
            env.bind("x".into(), &value);
            let path = vec![];
            let vars = PositronVariable::inspect(env.into(), &path).unwrap();
            assert_eq!(vars.len(), 1);
            assert_eq!(vars[0].display_value, "[1 row x 1 column] <matrix>");

            // Test class
            let env = Environment::new_empty();
            let value = harp::parse_eval_base(
                "structure(matrix(paste(1:100, collapse = ' - '), nrow = 1, ncol = 1), class='foo')",
            )
            .unwrap();
            env.bind("x".into(), &value);
            let path = vec![];
            let vars = PositronVariable::inspect(env.into(), &path).unwrap();
            assert_eq!(vars.len(), 1);
            assert_eq!(vars[0].display_value, "[1 row x 1 column] <foo>");
        })
    }

    #[test]
    fn test_surv_objects() {
        // Surv objects from the survival package are kind of an edge case:
        // They are matrices with a `Surv` class. What makes them special is that:
        // - format(x) returns a length(nrows(x)) character vector
        // - the `[]` operator when subsetting with a single integer vector eg. x[indices],
        // returns a matrix with length(indices) rows.

        r_task(|| {
            // Skip test if survival is not installed
            if !package_is_installed("survival") {
                return;
            }

            let env = harp::parse_eval_global("new.env()").unwrap();

            harp::parse_eval0(
                r#"x <- survival::Surv(survival::lung$time[1:5], survival::lung$status[1:5])"#,
                env.clone(),
            )
            .unwrap();

            let path = vec![String::from("x")];
            let vars = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(vars.len(), 2);

            let path = vec![String::from("x"), String::from("1")];
            let vars = PositronVariable::inspect(env.clone(), &path).unwrap();
            assert_eq!(vars.len(), 5); // 5 is the length of the Surv object
        })
    }
}
