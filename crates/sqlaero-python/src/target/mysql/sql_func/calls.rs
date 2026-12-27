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
                let expression = SqlFunction::new_call(py, function_name!($name), form, [$($argument),*])?;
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
                $(
                    super::validate_role($name, arguments.len(), sqlaero_core::bind::sql_func::Role::Scalar, &$required)?;
                    arguments.push($required);
                )*
                let required_count = arguments.len();
                let mut omitted = false;
                let mut gap = None;
                let optional = [$( (stringify!($optional), $optional.0) ),+];
                for (index, (parameter, argument)) in optional.into_iter().enumerate() {
                    if let Some(value) = argument {
                        super::validate_role(
                            $name, required_count + index, sqlaero_core::bind::sql_func::Role::Scalar, &value,
                        )?;
                        if omitted && gap.is_none() {
                            gap = Some(parameter);
                        }
                        arguments.push(value);
                    } else {
                        omitted = true;
                    }
                }
                if let Some(parameter) = gap {
                    return Err(crate::errors::builtin_format::<pyo3::exceptions::PyTypeError>(
                        py, format_args!("{} {parameter} cannot follow an omitted optional argument", $name),
                    ));
                }
                let form = Form::Call(concat!($sql_name, "("));
                let operands = super::Operands::from_values(py, arguments.into_iter().map(Ok))?;
                let expression = SqlFunction::validated(function_name!($name), super::Kind::Scalar, form, operands);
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
                    let expression = SqlFunction::from_operands(
                        py, function_name!($name), super::Kind::Scalar, Form::Call(concat!($name, "(")), operands,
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

use super::Operands;
use pyo3::prelude::*;
use pyo3::types::PyTuple;

pub(super) fn prefix_arguments<'py, const N: usize>(
    py: Python<'py>,
    prefix: [Bound<'py, PyAny>; N],
    tail: &Bound<'py, PyTuple>,
) -> PyResult<Operands<Bound<'py, PyAny>, Bound<'py, PyTuple>>> {
    let mut prefix = prefix.into_iter();
    Operands::from_values(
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
