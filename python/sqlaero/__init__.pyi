"""Synchronous and native asyncio MySQL clients powered by Rust.

Use connect or aconnect to open connections. Transaction scopes come from
their owning connection. SQL functions, intervals and conversion targets
are available through sqlfunc, sqlintv and sqltype.
"""


from . import sqlfunc as sqlfunc, sqlintv as sqlintv, sqltype as sqltype
from ._sqlaero import (
    aconnect as aconnect,
    AsyncConnection as AsyncConnection,
    AsyncPool as AsyncPool,
    AsyncCursor as AsyncCursor,
    AsyncDictCursor as AsyncDictCursor,
    AsyncSSCursor as AsyncSSCursor,
    AsyncSSDictCursor as AsyncSSDictCursor,
    AsyncArrowCursor as AsyncArrowCursor,
    AsyncSSArrowCursor as AsyncSSArrowCursor,
    AsyncPandasCursor as AsyncPandasCursor,
    AsyncSSPandasCursor as AsyncSSPandasCursor,
    AsyncPolarsCursor as AsyncPolarsCursor,
    AsyncSSPolarsCursor as AsyncSSPolarsCursor,
    JSON as JSON,
    json_dumps as json_dumps,
    connect as connect,
    ConnectOptions as ConnectOptions,
    Connection as Connection,
    Pool as Pool,
    PoolStats as PoolStats,
    Cursor as Cursor,
    DictCursor as DictCursor,
    SSCursor as SSCursor,
    SSDictCursor as SSDictCursor,
    SSL as SSL,
    Compression as Compression,
    TLSInfo as TLSInfo,
    TLSCertificate as TLSCertificate,
    Column as Column,
    CustomEscape as CustomEscape,
    ColumnInfo as ColumnInfo,
    Columns as Columns,
    ArrowCursor as ArrowCursor,
    SSArrowCursor as SSArrowCursor,
    PandasCursor as PandasCursor,
    SSPandasCursor as SSPandasCursor,
    PolarsCursor as PolarsCursor,
    SSPolarsCursor as SSPolarsCursor,
    Geometry as Geometry,
    Vector as Vector,
)

__all__: list[str] = [
    'aconnect', 'AsyncConnection', 'AsyncPool',
    'AsyncCursor', 'AsyncDictCursor', 'AsyncSSCursor', 'AsyncSSDictCursor',
    'AsyncArrowCursor', 'AsyncSSArrowCursor', 'AsyncPandasCursor', 'AsyncSSPandasCursor',
    'AsyncPolarsCursor', 'AsyncSSPolarsCursor',
    'connect', 'Connection', 'Cursor', 'DictCursor', 'SSCursor', 'SSDictCursor',
    'SSL', 'Compression', 'ConnectOptions', 'Pool', 'PoolStats', 'Column', 'ColumnInfo', 'Columns', 'TLSInfo', 'TLSCertificate',
    'JSON', 'json_dumps', 'sqlfunc', 'sqlintv', 'sqltype', 'CustomEscape',
    'ArrowCursor', 'SSArrowCursor', 'PandasCursor', 'SSPandasCursor',
    'PolarsCursor', 'SSPolarsCursor', 'Geometry', 'Vector',
]
