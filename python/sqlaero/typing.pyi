"""Static inputs and cursor selectors for synchronous and asyncio clients.

The small protocols describe public surfaces shared by supported provider
families. They do not authorize arbitrary duck types: Escape still checks real
class identity, dtype, dimensions and recursive values at runtime. Those rules
cannot all be expressed as a Python type alias. EscapeInput also describes
callproc arguments. A call accepts one row. Both clients reject AsyncIterable
roots even when they also implement a synchronous protocol.
"""

from collections.abc import ItemsView, KeysView, ValuesView
from os import PathLike
from typing import Any, Protocol, TypeAlias
from ._sqlaero import CustomEscape, FunctionBase as _Function
from ._sql_roles import SQLIntervalInput as _Interval, SQLValueInput as _Value

# Distinguish provider classes by format-specific methods. The native
# factories additionally require exact class identity at runtime.
class _ArrowSelector(Protocol):
    def combine_chunks(self) -> object: ...
    def to_batches(self) -> object: ...

class _PandasSelector(Protocol):
    def to_records(self) -> object: ...
    def itertuples(self) -> object: ...

class _PolarsSelector(Protocol):
    def get_columns(self) -> object: ...
    def iter_rows(self) -> object: ...

class _ArrayInput(Protocol):
    """NumPy values and Pandas one-dimensional public storage surfaces."""
    @property
    def dtype(self) -> object: ...
    @property
    def ndim(self) -> int: ...
    @property
    def shape(self) -> tuple[int, ...]: ...

class _FrameInput(Protocol):
    """Pandas and Polars DataFrame public column/shape surfaces."""
    @property
    def columns(self) -> object: ...
    @property
    def dtypes(self) -> object: ...
    @property
    def shape(self) -> tuple[int, ...]: ...

class _PolarsSeriesInput(Protocol):
    @property
    def dtype(self) -> object: ...
    @property
    def shape(self) -> tuple[int, ...]: ...
    def n_chunks(self) -> int: ...

class _ArrowArrayInput(Protocol):
    """Arrow Array and ChunkedArray; individual Arrow scalars lack null_count."""
    @property
    def type(self) -> object: ...
    @property
    def null_count(self) -> int: ...
    def __len__(self) -> int: ...

class _ArrowTableInput(Protocol):
    @property
    def schema(self) -> object: ...
    @property
    def num_rows(self) -> int: ...
    @property
    def num_columns(self) -> int: ...

# Any is confined to elements of already accepted container families. It does
# not become a top-level member of the union or erase unsupported root errors.
EscapeInput: TypeAlias = (
    _Value | _Function | _Interval | CustomEscape[Any]
    | list[Any] | tuple[object, ...] | dict[Any, Any] | set[Any] | frozenset[object] | range
    | KeysView[object] | ValuesView[object] | ItemsView[object, object]
    | _ArrayInput | _FrameInput | _PolarsSeriesInput | _ArrowArrayInput | _ArrowTableInput
)
PathInput: TypeAlias = str | PathLike[str] | PathLike[bytes]
ErrorTypesInput: TypeAlias = type[Exception] | tuple[type[Exception], ...] | list[type[Exception]]
ErrorCodesInput: TypeAlias = int | tuple[int, ...] | list[int]
ArrowCursorSelector: TypeAlias = type[_ArrowSelector]
PandasCursorSelector: TypeAlias = type[_PandasSelector]
PolarsCursorSelector: TypeAlias = type[_PolarsSelector]

__all__: list[str]
