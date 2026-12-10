//! Constructors for library-defined scalar calls with fixed or optional operands.

macro_rules! define_fixed_call {
    ($class:ident, $name:literal, $sql_name:literal, ($($argument:ident),*), $description:literal) => {
        #[doc = $description]
        #[pyclass(extends = SqlFunction, name = $name, module = "sqlaero.sqlfunc")]
        struct $class;

        #[pymethods]
        impl $class {
            #[new]
            fn new<'py>(
                py: Python<'py>,
                $($argument: Bound<'py, PyAny>),*
            ) -> PyResult<PyClassInitializer<Self>> {
                let form = Form::Call(concat!($sql_name, "("));
                let expression = SqlFunction::new_fixed_call(py, $name, form, [$($argument),*])?;
                Ok(PyClassInitializer::from(expression).add_subclass(Self))
            }
        }
    };
}

macro_rules! fixed_calls {
    ($( $class:ident, $name:literal, $arguments:tt, $description:literal
        $(=> [$($alias:ident, $alias_name:literal),+])?; )+) => {
        $(
            super::calls::define_fixed_call!($class, $name, $name, $arguments, $description);
            $($(
                super::calls::define_fixed_call!($alias, $alias_name, $name, $arguments, $description);
            )+)?
        )+

        fn register_fixed(module: &Bound<'_, PyModule>) -> PyResult<()> {
            $(
                module.add_class::<$class>()?;
                $($(module.add_class::<$alias>()?;)+)?
            )+
            Ok(())
        }
    };
}

macro_rules! define_optional_call {
    ($class:ident, $name:literal, $sql_name:literal, ($($required:ident),*), ($($optional:ident),+),
      $signature:literal, $description:literal) => {
        #[doc = $description]
        #[pyclass(extends = SqlFunction, name = $name, module = "sqlaero.sqlfunc")]
        struct $class;

        #[pymethods]
        impl $class {
            #[new]
            #[pyo3(signature = ($($required,)* $($optional=crate::config::Argument::default()),+), text_signature = $signature)]
            fn new<'py>(
                py: Python<'py>,
                $($required: Bound<'py, PyAny>,)*
                $($optional: crate::config::Argument<'py>),+
            ) -> PyResult<PyClassInitializer<Self>> {
                let mut arguments = smallvec::SmallVec::<[Bound<'py, PyAny>; 6]>::new();
                $(arguments.push($required);)*
                let mut omitted = false;
                for argument in [$($optional.0),+] {
                    match argument {
                        None => omitted = true,
                        Some(value) if !omitted => arguments.push(value),
                        Some(_) => return Err(crate::errors::builtin_format::<pyo3::exceptions::PyTypeError>(
                            py, format_args!("{} cannot follow an omitted optional argument", $name),
                        )),
                    }
                }
                let form = Form::Call(concat!($sql_name, "("));
                let expression = if arguments.len() == 2 {
                    let second = arguments.pop().expect("second optional-call operand");
                    let first = arguments.pop().expect("first optional-call operand");
                    SqlFunction::new_pair($name, form, [first, second])?
                } else {
                    let operands = PyTuple::new(py, arguments)?;
                    SqlFunction::new($name, Kind::Scalar, form, operands)?
                };
                Ok(PyClassInitializer::from(expression).add_subclass(Self))
            }
        }
    };
}

macro_rules! optional_calls {
    ($( $class:ident, $name:literal, $required:tt, $optional:tt,
        $signature:literal, $description:literal $(=> [$($alias:ident, $alias_name:literal),+])?; )+) => {
        $(
            super::calls::define_optional_call!(
                $class, $name, $name, $required, $optional, $signature, $description
            );
            $($(
                super::calls::define_optional_call!(
                    $alias, $alias_name, $name, $required, $optional, $signature, $description
                );
            )+)?
        )+

        fn register_optional(module: &Bound<'_, PyModule>) -> PyResult<()> {
            $(
                module.add_class::<$class>()?;
                $($(module.add_class::<$alias>()?;)+)?
            )+
            Ok(())
        }
    };
}

macro_rules! variadic_calls {
    ($( $class:ident, $name:literal, ($($required:ident),+), $rest:ident, $description:literal; )+) => {
        $(
            #[doc = $description]
            #[pyclass(extends = SqlFunction, name = $name, module = "sqlaero.sqlfunc")]
            struct $class;

            #[pymethods]
            impl $class {
                #[new]
                #[pyo3(signature = ($($required,)+ *$rest))]
                fn new<'py>(
                    py: Python<'py>,
                    $($required: Bound<'py, PyAny>,)+
                    $rest: &Bound<'py, PyTuple>,
                ) -> PyResult<PyClassInitializer<Self>> {
                    let operands = super::calls::prefix_arguments(py, [$($required),+], $rest)?;
                    let expression = SqlFunction::new(
                        $name, Kind::Scalar, Form::Call(concat!($name, "(")), operands,
                    )?;
                    Ok(PyClassInitializer::from(expression).add_subclass(Self))
                }
            }
        )+

        fn register_variadic(module: &Bound<'_, PyModule>) -> PyResult<()> {
            $(module.add_class::<$class>()?;)+
            Ok(())
        }
    };
}

use pyo3::prelude::*;
use pyo3::types::{PyList, PyTuple};

pub(super) fn sequence_snapshot<'py>(
    value: &Bound<'py, PyAny>,
    invalid: impl FnOnce() -> PyErr,
) -> PyResult<Bound<'py, PyTuple>> {
    if let Ok(tuple) = value.cast::<PyTuple>() {
        return Ok(tuple.clone());
    }
    let list = value.cast::<PyList>().map_err(|_| invalid())?;
    // SAFETY: The caller is attached and holds the list. CPython takes an
    // owned snapshot, synchronizing list access on free-threaded builds.
    let tuple = unsafe {
        Bound::<PyAny>::from_owned_ptr_or_err(list.py(), pyo3::ffi::PyList_AsTuple(list.as_ptr()))?
    };
    Ok(tuple.cast_into::<PyTuple>()?)
}

pub(super) fn prefix_arguments<'py, const N: usize>(
    py: Python<'py>,
    prefix: [Bound<'py, PyAny>; N],
    tail: &Bound<'py, PyTuple>,
) -> PyResult<Bound<'py, PyTuple>> {
    let mut prefix = prefix.into_iter();
    crate::py_util::tuple_from_values(
        py,
        (0..N + tail.len()).map(|index| {
            if let Some(argument) = prefix.next() {
                return Ok(argument);
            }
            let tail_index = index - N;
            if tail_index.is_multiple_of(16_384) {
                py.check_signals()?;
            }
            tail.get_item(tail_index)
        }),
    )
}

pub(super) use define_fixed_call;
pub(super) use define_optional_call;
pub(super) use fixed_calls;
pub(super) use optional_calls;
pub(super) use variadic_calls;
