"""Inputs for SQL operand positions. Native code checks provider identity and dtype."""

from datetime import date, time, timedelta
from decimal import Decimal
from enum import Enum
from time import struct_time
from typing import Any, Literal, Protocol, TypeAlias
from uuid import UUID

from ._sqlaero import Column, CustomEscape, FunctionBase, Geometry, IntervalBase, JSON, Vector

class _NumpyScalar(Protocol):
    @property
    def dtype(self) -> object: ...
    @property
    def shape(self) -> tuple[()]: ...

class _PandasMissingInput(Protocol):
    """Pandas' public stubs describe NA's stable singleton pickle name."""
    def __reduce__(self) -> Literal["NA"]: ...
    # A non-pickleable expression also satisfies a return type of Literal["NA"] via Never.
    def __add__(self, other: int, /) -> object: ...

class _PandasMissingTimeInput(Protocol):
    """NaT and Timestamp expose the same native datetime conversion surface."""
    @property
    def value(self) -> object: ...
    def to_datetime64(self) -> object: ...

SQLValueInput: TypeAlias = (
    None | bool | int | float | str | bytes | Decimal | date | time | timedelta | struct_time
    | UUID | Enum | Geometry | Vector | JSON | _NumpyScalar | _PandasMissingInput | _PandasMissingTimeInput
)
SQLIdentifierInput: TypeAlias = Column
SQLIntervalInput: TypeAlias = IntervalBase
SQLScalarInput: TypeAlias = SQLValueInput | SQLIdentifierInput | FunctionBase | CustomEscape[Any]
