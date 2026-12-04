//! Private native expression identity and public function constructors.

use super::sql_intv::SqlInterval;
use crate::errors;
use pyo3::class::gc::{PyTraverseError, PyVisit};
use pyo3::exceptions::{PyIndexError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyFloat, PyInt, PyString, PyTuple};
use pyo3::{PyTypeCheck, PyTypeInfo};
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
fn is_literal<const EXACT: bool>(value: &Bound<'_, PyAny>, allow_bytes: bool) -> bool {
    value.is_none()
        || literal_type::<PyString, EXACT>(value)
        || literal_type::<PyInt, EXACT>(value)
        || literal_type::<PyFloat, EXACT>(value)
        || (allow_bytes && literal_type::<PyBytes, EXACT>(value))
        || (EXACT && value.is_exact_instance_of::<PyBool>())
}

#[inline]
fn literal_type<T: PyTypeCheck + PyTypeInfo, const EXACT: bool>(value: &Bound<'_, PyAny>) -> bool {
    if EXACT {
        value.is_exact_instance_of::<T>()
    } else {
        value.is_instance_of::<T>()
    }
}

/// The base has no Python constructor or public module export. Concrete
/// classes are final and initialize the recipe through their own constructors.
#[pyclass(subclass, name = "_SQLFunction", module = "sqlaero._sqlaero")]
pub(crate) struct SqlFunction {
    name: &'static str,
    kind: Kind,
    form: Form,
    operands: Option<Operands<Py<PyAny>, Py<PyTuple>>>,
}

pub(crate) enum Operands<Single, Tuple> {
    Single(Single),
    Pair([Single; 2]),
    Tuple(Tuple),
}

/// Static syntax with exactly one role for each operand, in argument order.
pub(crate) struct StaticForm<const N: usize> {
    parts: &'static [Part],
    roles: [Role; N],
}

impl<const N: usize> StaticForm<N> {
    pub(crate) const fn new(parts: &'static [Part]) -> Self {
        let mut roles = [Role::Scalar; N];
        let mut operand = 0;
        let mut part = 0;
        while part < parts.len() {
            if let Part::Operand(index, role) = parts[part] {
                assert!(
                    index == operand && operand < N,
                    "static operands must be in argument order"
                );
                roles[operand] = role;
                operand += 1;
            }
            part += 1;
        }
        assert!(operand == N, "static form must declare every operand");
        Self { parts, roles }
    }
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
    pub(crate) operands: Operands<Bound<'py, PyAny>, Bound<'py, PyTuple>>,
}

impl<'py> Operands<Bound<'py, PyAny>, Bound<'py, PyTuple>> {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Single(_) => 1,
            Self::Pair(_) => 2,
            Self::Tuple(values) => values.len(),
        }
    }

    pub(crate) fn get(&self, index: usize) -> PyResult<Borrowed<'_, 'py, PyAny>> {
        match self {
            Self::Single(value) if index == 0 => Ok(value.as_borrowed()),
            Self::Single(value) => Err(operand_index(value.py())),
            Self::Pair(values) => values
                .get(index)
                .map(Bound::as_borrowed)
                .ok_or_else(|| operand_index(values[0].py())),
            Self::Tuple(values) => values.get_borrowed_item(index),
        }
    }
}

impl SqlFunction {
    pub(crate) fn new_fixed_call<'py, const N: usize>(
        py: Python<'py>,
        name: &'static str,
        open: &'static str,
        arguments: [Bound<'py, PyAny>; N],
    ) -> PyResult<Self> {
        let form = Form::Call(open);
        if N == 1 {
            let value = arguments.into_iter().next().expect("one fixed operand");
            Self::new_single_with_role(name, Kind::Scalar, form, Role::Scalar, value)
        } else {
            Self::new(name, Kind::Scalar, form, PyTuple::new(py, &arguments)?)
        }
    }

    pub(crate) fn new_static_single(
        name: &'static str,
        kind: Kind,
        form: StaticForm<1>,
        value: Bound<'_, PyAny>,
    ) -> PyResult<Self> {
        Self::new_single_with_role(name, kind, Form::Static(form.parts), form.roles[0], value)
    }

    fn new_single_with_role(
        name: &'static str,
        kind: Kind,
        form: Form,
        role: Role,
        value: Bound<'_, PyAny>,
    ) -> PyResult<Self> {
        validate_role(name, 0, role, &value)?;
        Ok(Self {
            name,
            kind,
            form,
            operands: Some(Operands::Single(value.unbind())),
        })
    }

    fn new_static_pair<'py>(
        name: &'static str,
        form: StaticForm<2>,
        values: [Bound<'py, PyAny>; 2],
    ) -> PyResult<Self> {
        validate_role(name, 0, form.roles[0], &values[0])?;
        validate_role(name, 1, form.roles[1], &values[1])?;
        Ok(Self {
            name,
            kind: Kind::Scalar,
            form: Form::Static(form.parts),
            operands: Some(Operands::Pair(values.map(Bound::unbind))),
        })
    }

    pub(crate) fn new(
        name: &'static str,
        kind: Kind,
        form: Form,
        operands: Bound<'_, PyTuple>,
    ) -> PyResult<Self> {
        let py = operands.py();
        Self::from_operands(py, name, kind, form, Operands::Tuple(operands))
    }

    pub(crate) fn new_pair<'py>(
        name: &'static str,
        form: Form,
        values: [Bound<'py, PyAny>; 2],
    ) -> PyResult<Self> {
        let py = values[0].py();
        Self::from_operands(py, name, Kind::Scalar, form, Operands::Pair(values))
    }

    fn from_operands<'py>(
        py: Python<'py>,
        name: &'static str,
        kind: Kind,
        form: Form,
        operands: Operands<Bound<'py, PyAny>, Bound<'py, PyTuple>>,
    ) -> PyResult<Self> {
        for part in form.parts(operands.len()) {
            if let Part::Operand(index, role) = part {
                if index.is_multiple_of(16_384) && index != 0 {
                    py.check_signals()?;
                }
                let value = operands.get(index)?;
                validate_role(name, index, role, &value)?;
            }
        }
        Ok(Self {
            name,
            kind,
            form,
            operands: Some(match operands {
                Operands::Single(value) => Operands::Single(value.unbind()),
                Operands::Pair(values) => Operands::Pair(values.map(Bound::unbind)),
                Operands::Tuple(values) => Operands::Tuple(values.unbind()),
            }),
        })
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
            operands: match operands {
                Operands::Single(value) => Operands::Single(value.bind(py).clone()),
                Operands::Pair([first, second]) => {
                    Operands::Pair([first.bind(py).clone(), second.bind(py).clone()])
                }
                Operands::Tuple(values) => Operands::Tuple(values.bind(py).clone()),
            },
        })
    }
}

#[pymethods]
impl SqlFunction {
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        match &self.operands {
            Some(Operands::Single(value)) => visit.call(value),
            Some(Operands::Pair([first, second])) => {
                visit.call(first)?;
                visit.call(second)
            }
            Some(Operands::Tuple(values)) => visit.call(values),
            None => Ok(()),
        }
    }

    fn __clear__(&mut self) {
        self.operands = None;
    }
}

fn operand_index(py: Python<'_>) -> PyErr {
    errors::builtin_message::<PyIndexError>(py, "SQL expression operand index out of range")
}

fn validate_role(name: &str, index: usize, role: Role, value: &Bound<'_, PyAny>) -> PyResult<()> {
    // Exact built-in scalars cannot have a row or structure role. Subclasses
    // and other sources still use the full role checks.
    if matches!(role, Role::Scalar | Role::Value) && is_literal::<true>(value, true) {
        return Ok(());
    }
    // The native expression layout is distinct from the recognized row
    // containers. Intervals still require an interval operand position.
    if matches!(role, Role::Scalar)
        && value.is_instance_of::<SqlFunction>()
        && !value.is_instance_of::<SqlInterval>()
    {
        return Ok(());
    }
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
        let expression = SqlFunction::new_fixed_call(value.py(), "DATE", "DATE(", [value])?;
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
        const FORM: StaticForm<2> =
            StaticForm::new(&sql_func::date_shift("DATE_ADD(", Role::Interval));
        let expression = SqlFunction::new_static_pair("DATE_ADD", FORM, [date, interval])?;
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
