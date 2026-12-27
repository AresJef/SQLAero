//! CAST and CONVERT use native target descriptors and canonical options.

use super::super::sql_type;
use super::{Kind, SqlFunction, dynamic};
use crate::config::{self, Argument};
use crate::errors;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use sqlaero_core::bind::{
    sql_func::{Part, Role},
    sql_type::Name,
};

/// Convert a value to the selected sqltype target.
///
/// at_utc uses MySQL's UTC TIMESTAMP conversion form and requires DATETIME.
#[pyclass(extends = SqlFunction, name = "CAST", module = "sqlaero.sqlfunc")]
struct Cast;

#[pymethods]
impl Cast {
    #[new]
    #[pyo3(signature = (value, target, *, at_utc=Argument::default()), text_signature = "(value, target, *, at_utc=False)")]
    fn new<'py>(
        value: Bound<'py, PyAny>,
        target: &Bound<'py, PyAny>,
        at_utc: Argument<'py>,
    ) -> PyResult<PyClassInitializer<Self>> {
        let py = value.py();
        super::validate_role("CAST", 0, Role::Scalar, &value)?;
        let target = sql_type::target(target, "CAST")?;
        let at_utc = at_utc
            .0
            .as_ref()
            .map_or(Ok(false), |flag| config::boolean(flag, "at_utc"))?;
        let separator = if at_utc {
            if target.name != Name::Datetime {
                return Err(errors::builtin_message::<PyValueError>(
                    py,
                    "CAST at_utc requires a DATETIME target",
                ));
            }
            " AT TIME ZONE '+00:00' AS "
        } else {
            " AS "
        };
        let form = dynamic(
            py,
            &[
                Part::Syntax("CAST("),
                Part::Operand(0, Role::Scalar),
                Part::Syntax(separator),
                Part::Target(target),
                Part::Syntax(")"),
            ],
        )?;
        let expression = SqlFunction::validated(
            function_name!("CAST"),
            Kind::Scalar,
            form,
            super::Operands::Single(value),
        );
        Ok(PyClassInitializer::from(expression).add_subclass(Self))
    }
}

/// Convert a value with a sqltype target or transcode it with a MySQL charset.
///
/// Supply exactly one of target and using.
#[pyclass(extends = SqlFunction, name = "CONVERT", module = "sqlaero.sqlfunc")]
struct Convert;

#[pymethods]
impl Convert {
    #[new]
    #[pyo3(signature = (value, target=Argument::default(), *, using=None), text_signature = "(value, target=..., *, using=None)")]
    fn new<'py>(
        value: Bound<'py, PyAny>,
        target: Argument<'py>,
        using: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<PyClassInitializer<Self>> {
        let py = value.py();
        super::validate_role("CONVERT", 0, Role::Scalar, &value)?;
        let target = target
            .0
            .as_ref()
            .map(|value| sql_type::target(value, "CONVERT"))
            .transpose()?;
        let using = using
            .map(|value| sql_type::charset_option(value, "CONVERT using"))
            .transpose()?;
        let (separator, converted) = match (target, using) {
            (Some(target), None) => (",", Part::Target(target)),
            (None, Some(using)) => (" USING ", Part::Option(using)),
            _ => {
                return Err(errors::builtin_message::<PyValueError>(
                    py,
                    "CONVERT requires exactly one of target and using",
                ));
            }
        };
        let form = dynamic(
            py,
            &[
                Part::Syntax("CONVERT("),
                Part::Operand(0, Role::Scalar),
                Part::Syntax(separator),
                converted,
                Part::Syntax(")"),
            ],
        )?;
        let expression = SqlFunction::validated(
            function_name!("CONVERT"),
            Kind::Scalar,
            form,
            super::Operands::Single(value),
        );
        Ok(PyClassInitializer::from(expression).add_subclass(Self))
    }
}

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<Cast>()?;
    module.add_class::<Convert>()
}
