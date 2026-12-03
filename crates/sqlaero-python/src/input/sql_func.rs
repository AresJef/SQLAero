//! Private native expression identity and public function constructors.

use super::sql_intv::SqlInterval;
use crate::errors;
use pyo3::class::gc::{PyTraverseError, PyVisit};
use pyo3::exceptions::{PyIndexError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyFloat, PyInt, PyString, PyTuple};
use sqlaero_core::bind::sql_func::{self, Form, Keyword, Part, Role};
use sqlaero_core::bind::sql_intv::EXTRACT_UNITS;

mod aggregate;
mod calls;
mod conversion;
mod json_functions;
mod miscellaneous;
mod numeric;
mod replication;
mod scalar;
mod spatial;
mod strings;
mod temporal;
mod window;

/// Match the native literal families without invoking conversion hooks.
fn is_literal(value: &Bound<'_, PyAny>, allow_bytes: bool) -> bool {
    value.is_none()
        || value.is_instance_of::<PyString>()
        || value.is_instance_of::<PyInt>()
        || value.is_instance_of::<PyFloat>()
        || (allow_bytes && value.is_instance_of::<PyBytes>())
}

/// The base has no Python constructor or public module export. Concrete
/// classes are final and initialize the recipe through their own constructors.
#[pyclass(subclass, name = "_SQLFunction", module = "sqlaero._sqlaero")]
pub(crate) struct SqlFunction {
    name: &'static str,
    kind: Kind,
    form: Form,
    operands: Option<Py<PyTuple>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Scalar,
    Interval,
}

pub(crate) struct Expression<'py> {
    pub(crate) name: &'static str,
    pub(crate) kind: Kind,
    pub(crate) form: Form,
    pub(crate) operands: Bound<'py, PyTuple>,
}

impl SqlFunction {
    pub(crate) fn new(
        name: &'static str,
        kind: Kind,
        form: Form,
        operands: Bound<'_, PyTuple>,
    ) -> PyResult<Self> {
        Self::check_operands(&form, operands.py(), operands.len(), |index, role| {
            let value = operands.get_item(index)?;
            validate_role(name, index, role, &value)
        })?;
        Ok(Self::with_validated_operands(name, kind, form, operands))
    }

    pub(super) fn new_fixed<'py, const N: usize>(
        py: Python<'py>,
        name: &'static str,
        kind: Kind,
        form: Form,
        arguments: [Bound<'py, PyAny>; N],
    ) -> PyResult<Self> {
        // These arguments already have owners. Validate them before moving
        // those owners into the tuple retained by the expression.
        Self::check_operands(&form, py, N, |index, role| {
            let value = arguments.get(index).ok_or_else(|| {
                errors::builtin_message::<PyIndexError>(py, "tuple index out of range")
            })?;
            validate_role(name, index, role, value)
        })?;
        let operands = PyTuple::new(py, arguments)?;
        Ok(Self::with_validated_operands(name, kind, form, operands))
    }

    fn check_operands(
        form: &Form,
        py: Python<'_>,
        len: usize,
        mut check_role: impl FnMut(usize, Role) -> PyResult<()>,
    ) -> PyResult<()> {
        for part in form.parts(len) {
            if let Part::Operand(index, role) = part {
                if index.is_multiple_of(16_384) && index != 0 {
                    py.check_signals()?;
                }
                check_role(index, role)?;
            }
        }
        Ok(())
    }

    fn with_validated_operands(
        name: &'static str,
        kind: Kind,
        form: Form,
        operands: Bound<'_, PyTuple>,
    ) -> Self {
        Self {
            name,
            kind,
            form,
            operands: Some(operands.unbind()),
        }
    }

    pub(crate) fn snapshot<'py>(value: &Bound<'py, Self>) -> PyResult<Expression<'py>> {
        let expression = value.try_borrow()?;
        let py = value.py();
        let operands = expression.operands.as_ref().ok_or_else(|| {
            errors::builtin_message::<PyValueError>(py, "SQL expression operands have been cleared")
        })?;
        Ok(Expression {
            name: expression.name,
            kind: expression.kind,
            form: expression.form.clone(),
            operands: operands.bind(py).clone(),
        })
    }
}

#[pymethods]
impl SqlFunction {
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.operands)
    }

    fn __clear__(&mut self) {
        self.operands = None;
    }
}

fn validate_role(name: &str, index: usize, role: Role, value: &Bound<'_, PyAny>) -> PyResult<()> {
    let expected = match role {
        Role::Identifier if !value.is_exact_instance_of::<super::column::Column>() => {
            "a Column reference"
        }
        Role::Interval if !value.is_instance_of::<SqlInterval>() => "an SQL interval",
        Role::Scalar | Role::Value
            if super::sequence::is_known_row(value)? || value.is_instance_of::<SqlInterval>() =>
        {
            "one scalar value or expression"
        }
        Role::Value
            if value.is_instance_of::<SqlFunction>()
                || value.is_exact_instance_of::<super::column::Column>()
                || value.is_exact_instance_of::<super::custom_escape::CustomEscape>() =>
        {
            "one data value"
        }
        _ => return Ok(()),
    };
    Err(errors::builtin_format::<PyTypeError>(
        value.py(),
        format_args!("{name} argument {} requires {expected}", index + 1),
    ))
}

pub(super) fn keyword(
    name: &str,
    parameter: &str,
    value: &Bound<'_, PyAny>,
    allowed: &'static [&'static str],
) -> PyResult<Keyword> {
    let text = value.cast::<PyString>().map_err(|_| {
        errors::builtin_format::<PyTypeError>(
            value.py(),
            format_args!("{name} {parameter} must be str"),
        )
    })?;
    Keyword::select(text.to_str()?, allowed).ok_or_else(|| {
        errors::builtin_format::<PyValueError>(
            value.py(),
            format_args!("{name} does not support the supplied {parameter}"),
        )
    })
}

/// Extract the date part of a date or datetime expression.
#[pyclass(extends = SqlFunction, name = "DATE", module = "sqlaero.sqlfunc")]
struct Date;

#[pymethods]
impl Date {
    #[new]
    fn new(value: Bound<'_, PyAny>) -> PyResult<PyClassInitializer<Self>> {
        let expression = SqlFunction::new_fixed(
            value.py(),
            "DATE",
            Kind::Scalar,
            Form::Call("DATE("),
            [value],
        )?;
        Ok(PyClassInitializer::from(expression).add_subclass(Self))
    }
}

/// Extract the requested MySQL temporal unit from a scalar expression.
#[pyclass(extends = SqlFunction, name = "EXTRACT", module = "sqlaero.sqlfunc")]
struct Extract;

#[pymethods]
impl Extract {
    #[new]
    fn new<'py>(
        unit: &Bound<'py, PyAny>,
        value: Bound<'py, PyAny>,
    ) -> PyResult<PyClassInitializer<Self>> {
        let unit = keyword("EXTRACT", "unit", unit, EXTRACT_UNITS)?;
        let operands = PyTuple::new(value.py(), [value])?;
        let form = Form::Dynamic(sql_func::extract(unit).into());
        let expression = SqlFunction::new("EXTRACT", Kind::Scalar, form, operands)?;
        Ok(PyClassInitializer::from(expression).add_subclass(Self))
    }
}

/// Add one MySQL interval to a date or datetime expression.
#[pyclass(extends = SqlFunction, name = "DATE_ADD", module = "sqlaero.sqlfunc")]
struct DateAdd;

#[pymethods]
impl DateAdd {
    #[new]
    fn new<'py>(
        date: Bound<'py, PyAny>,
        interval: Bound<'py, PyAny>,
    ) -> PyResult<PyClassInitializer<Self>> {
        const FORM: Form = Form::Static(&sql_func::date_shift("DATE_ADD(", Role::Interval));
        let expression =
            SqlFunction::new_fixed(date.py(), "DATE_ADD", Kind::Scalar, FORM, [date, interval])?;
        Ok(PyClassInitializer::from(expression).add_subclass(Self))
    }
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let functions = PyModule::new(module.py(), "_sqlfunc")?;
    aggregate::register(&functions)?;
    conversion::register(&functions)?;
    json_functions::register(&functions)?;
    miscellaneous::register(&functions)?;
    numeric::register(&functions)?;
    replication::register(&functions)?;
    scalar::register(&functions)?;
    spatial::register(&functions)?;
    strings::register(&functions)?;
    temporal::register(&functions)?;
    window::register(&functions)?;
    functions.add_class::<Date>()?;
    functions.add_class::<Extract>()?;
    functions.add_class::<DateAdd>()?;
    module.add_submodule(&functions)
}
