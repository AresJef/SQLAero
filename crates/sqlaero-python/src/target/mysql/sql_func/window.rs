//! Window function bodies. The SQL template supplies the OVER clause.

use super::calls::fixed_calls;
use super::{Kind, SqlFunction, dynamic, keyword};
use crate::config::Argument;
use crate::errors;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyInt};
use smallvec::SmallVec;
use sqlaero_core::bind::sql_func::{Form, Keyword, Part, Role};

fixed_calls! {
    CumeDist, "CUME_DIST", (), "Return the current row's cumulative distribution within the partition.";
    DenseRank, "DENSE_RANK", (), "Return the peer-group rank without gaps.";
    PercentRank, "PERCENT_RANK", (), "Return the current row's relative rank within its partition.";
    Rank, "RANK", (), "Return the rank of the current row with gaps for peers.";
    RowNumber, "ROW_NUMBER", (), "Return the sequential number of the current row in its partition.";
}

const MAX_WINDOW_NUMBER: u64 = i64::MAX as u64;
const NULL_TREATMENTS: &[&str] = &["RESPECT NULLS"];
const START_POSITIONS: &[&str] = &["FIRST"];

fn window_integer<'py>(
    value: &Bound<'py, PyAny>,
    function: &str,
    argument: &str,
    minimum: u64,
) -> PyResult<Bound<'py, PyInt>> {
    let py = value.py();
    let integer = value
        .cast::<PyInt>()
        .ok()
        .filter(|_| !value.is_exact_instance_of::<PyBool>())
        .ok_or_else(|| {
            errors::builtin_format::<PyTypeError>(
                py,
                format_args!("{function} {argument} must be an integer literal"),
            )
        })?;
    checked_integer(py, integer.extract::<u64>(), function, argument, minimum)
}

// Keep literal admission above separate from conversion error classification.
fn checked_integer<'py>(
    py: Python<'py>,
    converted: PyResult<u64>,
    function: &str,
    argument: &str,
    minimum: u64,
) -> PyResult<Bound<'py, PyInt>> {
    match converted {
        Ok(number) if (minimum..=MAX_WINDOW_NUMBER).contains(&number) => {
            crate::py_util::int_u64(py, number)
        }
        Err(error) if !error.is_instance_of::<pyo3::exceptions::PyOverflowError>(py) => Err(error),
        _ => Err(errors::builtin_format::<PyValueError>(
            py,
            format_args!("{function} {argument} must be in {minimum}..={MAX_WINDOW_NUMBER}"),
        )),
    }
}

fn null_clause(function: &str, value: Option<&Bound<'_, PyAny>>) -> PyResult<Option<Keyword>> {
    value
        .map(|value| keyword(function, "null_treatment", value, NULL_TREATMENTS))
        .transpose()
}

fn with_modifiers(
    py: Python<'_>,
    call: Form,
    count: usize,
    position: Option<Keyword>,
    treatment: Option<Keyword>,
) -> PyResult<Form> {
    if position.is_none() && treatment.is_none() {
        return Ok(call);
    }
    let mut parts = SmallVec::<[Part; 11]>::new();
    parts.extend(call.parts(count));
    if let Some(position) = position {
        parts.extend([Part::Syntax(" FROM "), Part::Option(position)]);
    }
    if let Some(treatment) = treatment {
        parts.extend([Part::Syntax(" "), Part::Option(treatment)]);
    }
    dynamic(py, &parts)
}

macro_rules! frame_bound_calls {
    ($( $class:ident, $name:literal, $description:literal; )+) => {
        $(
            #[doc = $description]
            #[pyclass(extends = SqlFunction, name = $name, module = "sqlaero.sqlfunc")]
            struct $class;

            #[pymethods]
            impl $class {
                #[new]
                #[pyo3(signature = (value, *, null_treatment=None))]
                fn new<'py>(
                    value: Bound<'py, PyAny>, null_treatment: Option<&Bound<'py, PyAny>>,
                ) -> PyResult<PyClassInitializer<Self>> {
                    super::validate_role($name, 0, Role::Scalar, &value)?;
                    let treatment = null_clause($name, null_treatment)?;
                    let form = with_modifiers(value.py(), Form::Call(concat!($name, "(")), 1, None, treatment)?;
                    let expression = SqlFunction::validated(
                        function_name!($name), Kind::Scalar, form, super::Operands::Single(value),
                    );
                    Ok(PyClassInitializer::from(expression).add_subclass(Self))
                }
            }
        )+
    };
}

frame_bound_calls! {
    FirstValue, "FIRST_VALUE", "Return the value for the first row of the window frame.";
    LastValue, "LAST_VALUE", "Return the value for the last row of the window frame.";
}

macro_rules! row_offset_calls {
    ($( $class:ident, $name:literal, $description:literal; )+) => {
        $(
            #[doc = $description]
            #[pyclass(extends = SqlFunction, name = $name, module = "sqlaero.sqlfunc")]
            struct $class;

            #[pymethods]
            impl $class {
                #[new]
                #[pyo3(signature = (value, offset=Argument::default(), default=Argument::default(), *, null_treatment=None), text_signature = "(value, offset=..., default=..., *, null_treatment=None)")]
                fn new<'py>(
                    value: Bound<'py, PyAny>,
                    offset: Argument<'py>,
                    default: Argument<'py>,
                    null_treatment: Option<&Bound<'py, PyAny>>,
                ) -> PyResult<PyClassInitializer<Self>> {
                    let py = value.py();
                    super::validate_role($name, 0, Role::Scalar, &value)?;
                    let offset = offset.0.as_ref().map(|value| window_integer(value, $name, "offset", 0)).transpose()?;
                    if let Some(default) = &default.0 {
                        super::validate_role($name, 2, Role::Scalar, default)?;
                    }
                    let treatment = null_clause($name, null_treatment)?;
                    let mut operands = SmallVec::<[Bound<'py, PyAny>; 3]>::new();
                    operands.push(value);
                    if let Some(offset) = offset {
                        operands.push(offset.into_any());
                        if let Some(default) = default.0 {
                            operands.push(default);
                        }
                    } else if default.0.is_some() {
                        return Err(errors::builtin_message::<PyTypeError>(
                            py, concat!($name, " default requires an explicit offset"),
                        ));
                    }
                    let form = with_modifiers(
                        py, Form::Call(concat!($name, "(")), operands.len(), None, treatment,
                    )?;
                    let operands = super::Operands::from_values(py, operands.into_iter().map(Ok))?;
                    let expression = SqlFunction::validated(function_name!($name), Kind::Scalar, form, operands);
                    Ok(PyClassInitializer::from(expression).add_subclass(Self))
                }
            }
        )+
    };
}

row_offset_calls! {
    Lag, "LAG", "Return the value a given number of rows before the current row.";
    Lead, "LEAD", "Return the value a given number of rows after the current row.";
}

/// Return the value at a positive position within the window frame.
#[pyclass(extends = SqlFunction, name = "NTH_VALUE", module = "sqlaero.sqlfunc")]
struct NthValue;

#[pymethods]
impl NthValue {
    #[new]
    #[pyo3(signature = (value, position, *, from_position=None, null_treatment=None))]
    fn new<'py>(
        value: Bound<'py, PyAny>,
        position: &Bound<'py, PyAny>,
        from_position: Option<&Bound<'py, PyAny>>,
        null_treatment: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<PyClassInitializer<Self>> {
        let py = value.py();
        super::validate_role("NTH_VALUE", 0, Role::Scalar, &value)?;
        let row = window_integer(position, "NTH_VALUE", "position", 1)?;
        let starting = from_position
            .map(|position| keyword("NTH_VALUE", "from_position", position, START_POSITIONS))
            .transpose()?;
        let treatment = null_clause("NTH_VALUE", null_treatment)?;
        let form = with_modifiers(py, Form::Call("NTH_VALUE("), 2, starting, treatment)?;
        let expression = SqlFunction::validated(
            function_name!("NTH_VALUE"),
            Kind::Scalar,
            form,
            super::Operands::Pair([value, row.into_any()]),
        );
        Ok(PyClassInitializer::from(expression).add_subclass(Self))
    }
}

/// Divide the partition into a positive number of ordered buckets.
#[pyclass(extends = SqlFunction, name = "NTILE", module = "sqlaero.sqlfunc")]
struct Ntile;

#[pymethods]
impl Ntile {
    #[new]
    fn new(buckets: &Bound<'_, PyAny>) -> PyResult<PyClassInitializer<Self>> {
        const FORM: Form = Form::Static(&[
            Part::Syntax("NTILE("),
            Part::Operand(0, Role::Value),
            Part::Syntax(")"),
        ]);
        let buckets = window_integer(buckets, "NTILE", "buckets", 1)?;
        let expression = SqlFunction::new_single(
            function_name!("NTILE"),
            Kind::Scalar,
            FORM,
            buckets.into_any(),
        )?;
        Ok(PyClassInitializer::from(expression).add_subclass(Self))
    }
}

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    register_fixed(module)?;
    module.add_class::<FirstValue>()?;
    module.add_class::<LastValue>()?;
    module.add_class::<Lag>()?;
    module.add_class::<Lead>()?;
    module.add_class::<NthValue>()?;
    module.add_class::<Ntile>()
}

#[cfg(test)]
#[test]
fn non_range_conversion_failures_keep_the_original_exception() {
    Python::initialize();
    Python::attach(|py| {
        // Public constructors require an int literal. Exercise the conversion
        // boundary independently without allowing index-only objects there.
        let scope = pyo3::types::PyDict::new(py);
        py.run(
            c"class Index:\n def __index__(self): raise failure",
            Some(&scope),
            None,
        )
        .unwrap();
        let value = py.eval(c"Index()", Some(&scope), None).unwrap();
        for original in [
            PyTypeError::new_err("unexpected type"),
            pyo3::exceptions::PyRuntimeError::new_err("conversion interrupted"),
            pyo3::exceptions::PyMemoryError::new_err("allocation failed"),
        ] {
            scope.set_item("failure", original.value(py)).unwrap();
            let error =
                checked_integer(py, value.extract::<u64>(), "NTILE", "buckets", 1).unwrap_err();
            assert!(error.value(py).is(original.value(py)), "{error}");
        }
    });
}
