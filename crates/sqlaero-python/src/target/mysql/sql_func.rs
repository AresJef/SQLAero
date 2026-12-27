//! Private native expression identity and public function constructors.

use super::sql_intv::SqlInterval;
use crate::errors;
use pyo3::class::gc::{PyTraverseError, PyVisit};
use pyo3::exceptions::{PyIndexError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyString, PyTuple};
use sqlaero_core::bind::sql_func::{Form, Keyword, Part, Role};

// One promoted constant per public constructor, including aliases and intervals.
pub(crate) struct FunctionName {
    pub(crate) public: &'static str,
    pub(crate) pickle_error: &'static str,
}

macro_rules! function_name {
    ($name:literal) => {
        &crate::target::mysql::sql_func::FunctionName {
            public: $name,
            pickle_error: concat!($name, " objects cannot be pickled"),
        }
    };
}
pub(super) use function_name;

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

fn is_literal<const EXACT: bool>(value: &Bound<'_, PyAny>, allow_bytes: bool) -> bool {
    crate::input::primitive::is_primitive_literal(value, EXACT, allow_bytes)
}

/// The base has no Python constructor or public module export. Concrete
/// classes are final and initialize the recipe through their own constructors.
#[pyclass(subclass, name = "_SQLFunction", module = "sqlaero._sqlaero")]
pub(crate) struct SqlFunction {
    name: &'static FunctionName,
    kind: Kind,
    form: Form,
    operands: Option<Operands<Py<PyAny>, Py<PyTuple>>>,
}

pub(crate) enum Operands<Single, Tuple> {
    Single(Single),
    Pair([Single; 2]),
    Tuple(Tuple),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Scalar,
    Interval,
}

pub(crate) struct Expression<'py> {
    pub(crate) name: &'static str,
    pub(crate) kind: Kind,
    pub(crate) form: ExpressionForm<'py>,
    pub(crate) operands: Operands<Bound<'py, PyAny>, Bound<'py, PyTuple>>,
}

/// Keep the expression's immutable grammar alive across rendering. Shared
/// borrows can coexist during callbacks, and this owner keeps GC from clearing
/// the expression while its grammar is in use.
pub(crate) struct ExpressionForm<'py>(PyRef<'py, SqlFunction>);

impl ExpressionForm<'_> {
    pub(crate) fn parts(&self, count: usize) -> impl Iterator<Item = Part> + '_ {
        self.0.form.parts(count)
    }
}

pub(super) fn dynamic(py: Python<'_>, parts: &[Part]) -> PyResult<Form> {
    let mut owned = Vec::new();
    owned
        .try_reserve_exact(parts.len())
        .map_err(|_| errors::memory_error(py))?;
    owned.extend_from_slice(parts);
    Ok(Form::Dynamic(owned))
}

impl<'py> Operands<Bound<'py, PyAny>, Bound<'py, PyTuple>> {
    fn from_tuple(kind: Kind, values: Bound<'py, PyTuple>) -> PyResult<Self> {
        // Compound intervals retain the tuple required by their renderer.
        match (kind, values.len()) {
            (Kind::Scalar, 1) => Ok(Self::Single(values.get_item(0)?)),
            (Kind::Scalar, 2) => Ok(Self::Pair([values.get_item(0)?, values.get_item(1)?])),
            _ => Ok(Self::Tuple(values)),
        }
    }

    fn from_values(
        py: Python<'py>,
        mut values: impl ExactSizeIterator<Item = PyResult<Bound<'py, PyAny>>>,
    ) -> PyResult<Self> {
        match values.len() {
            1 => Ok(Self::Single(
                values.next().ok_or_else(|| operand_index(py))??,
            )),
            2 => Ok(Self::Pair([
                values.next().ok_or_else(|| operand_index(py))??,
                values.next().ok_or_else(|| operand_index(py))??,
            ])),
            _ => crate::py_util::tuple_from_values(py, values).map(Self::Tuple),
        }
    }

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
    fn new_call<'py>(
        py: Python<'py>,
        name: &'static FunctionName,
        form: Form,
        arguments: impl IntoIterator<Item = Bound<'py, PyAny>, IntoIter: ExactSizeIterator>,
    ) -> PyResult<Self> {
        let operands = Operands::from_values(py, arguments.into_iter().map(Ok))?;
        Self::from_operands(py, name, Kind::Scalar, form, operands)
    }

    pub(crate) fn new_single(
        name: &'static FunctionName,
        kind: Kind,
        form: Form,
        value: Bound<'_, PyAny>,
    ) -> PyResult<Self> {
        let py = value.py();
        Self::from_operands(py, name, kind, form, Operands::Single(value))
    }

    pub(crate) fn new(
        name: &'static FunctionName,
        kind: Kind,
        form: Form,
        operands: Bound<'_, PyTuple>,
    ) -> PyResult<Self> {
        let py = operands.py();
        let operands = Operands::from_tuple(kind, operands)?;
        Self::from_operands(py, name, kind, form, operands)
    }

    pub(crate) fn new_pair<'py>(
        name: &'static FunctionName,
        form: Form,
        values: [Bound<'py, PyAny>; 2],
    ) -> PyResult<Self> {
        let py = values[0].py();
        Self::from_operands(py, name, Kind::Scalar, form, Operands::Pair(values))
    }

    fn from_operands<'py>(
        py: Python<'py>,
        name: &'static FunctionName,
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
                validate_role(name.public, index, role, &value)?;
            }
        }
        Ok(Self::validated(name, kind, form, operands))
    }

    // Constructors with structural options check operand roles in argument
    // order, before parsing those options. Keep their validated storage path
    // shared with ordinary calls without probing the same sources again.
    fn validated<'py>(
        name: &'static FunctionName,
        kind: Kind,
        form: Form,
        operands: Operands<Bound<'py, PyAny>, Bound<'py, PyTuple>>,
    ) -> Self {
        Self {
            name,
            kind,
            form,
            operands: Some(match operands {
                Operands::Single(value) => Operands::Single(value.unbind()),
                Operands::Pair(values) => Operands::Pair(values.map(Bound::unbind)),
                Operands::Tuple(values) => Operands::Tuple(values.unbind()),
            }),
        }
    }

    pub(crate) fn snapshot<'py>(value: &Bound<'py, Self>) -> PyResult<Expression<'py>> {
        let expression = value.try_borrow()?;
        let py = value.py();
        let operands = expression.operands.as_ref().ok_or_else(|| {
            errors::builtin_message::<pyo3::exceptions::PyRuntimeError>(
                py,
                "SQL expression operands have been cleared",
            )
        })?;
        Ok(Expression {
            name: expression.name.public,
            kind: expression.kind,
            operands: match operands {
                Operands::Single(value) => Operands::Single(value.bind(py).clone()),
                Operands::Pair([first, second]) => {
                    Operands::Pair([first.bind(py).clone(), second.bind(py).clone()])
                }
                Operands::Tuple(values) => Operands::Tuple(values.bind(py).clone()),
            },
            form: ExpressionForm(expression),
        })
    }
}

#[pymethods]
impl SqlFunction {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, self.name.pickle_error)
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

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

fn validate_tail(name: &str, start: usize, values: &Bound<'_, PyTuple>) -> PyResult<()> {
    for (index, value) in values.iter().enumerate() {
        if index != 0 && index.is_multiple_of(16_384) {
            values.py().check_signals()?;
        }
        validate_role(name, start + index, Role::Scalar, &value)?;
    }
    Ok(())
}

fn validate_role(name: &str, index: usize, role: Role, value: &Bound<'_, PyAny>) -> PyResult<()> {
    validate_at(format_args!("{name} argument {}", index + 1), role, value)
}

fn validate_at(
    location: std::fmt::Arguments<'_>,
    role: Role,
    value: &Bound<'_, PyAny>,
) -> PyResult<()> {
    // Exact built-in scalars cannot have a row or structure role. Subclasses
    // and other sources still use the full role checks.
    if matches!(role, Role::Scalar | Role::Value) && is_literal::<true>(value, true) {
        return Ok(());
    }
    let expected = match role {
        Role::Identifier if !value.is_exact_instance_of::<super::column::Column>() => {
            "a Column reference"
        }
        Role::Interval if !value.is_instance_of::<SqlInterval>() => "an SQL interval",
        Role::Scalar | Role::Value
            if crate::input::sequence::is_known_container(value)?
                || value.is_instance_of::<SqlInterval>() =>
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
        format_args!("{location} requires {expected}"),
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
    let max_chars = allowed.iter().map(|word| word.len()).max().unwrap_or(0);
    super::binding::bounded_word(text, max_chars, None)?
        .and_then(|word| Keyword::select(word, allowed))
        .ok_or_else(|| {
            errors::builtin_format::<PyValueError>(
                value.py(),
                format_args!("{name} does not support the supplied {parameter}"),
            )
        })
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
    module.add_submodule(&functions)
}
