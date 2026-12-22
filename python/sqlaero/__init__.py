"""Synchronous and native asyncio MySQL clients powered by Rust."""


from ._sqlaero import ColumnInfo, Columns, Compression, ConnectOptions, Pool, PoolStats, Connection, Cursor, DictCursor, SSCursor, SSDictCursor, SSL, TLSInfo, TLSCertificate, connect
from ._sqlaero import Column, CustomEscape, JSON, json_dumps
from ._sqlaero import (
    aconnect, AsyncConnection, AsyncPool,
    AsyncCursor, AsyncDictCursor, AsyncSSCursor, AsyncSSDictCursor,
    AsyncArrowCursor, AsyncSSArrowCursor, AsyncPandasCursor, AsyncSSPandasCursor,
    AsyncPolarsCursor, AsyncSSPolarsCursor,
    ArrowCursor, SSArrowCursor, PandasCursor, SSPandasCursor,
    PolarsCursor, SSPolarsCursor, Geometry, Vector,
)
from . import sqlfunc, sqlintv, sqltype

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
