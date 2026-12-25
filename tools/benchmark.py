"""Collect adjacent, balanced full-call timings with restartable JSONL evidence.

This is the project's single sampling entry. Inputs and outputs are checked
once outside timing; each timed result has its normal allocation/destruction.
Native escape output remains owned by Rust. Optional providers construct fixed
inputs before collection; NumPy also supplies the process-cluster bootstrap.
Timed calls include each provider's actual production reader and preparation.
"""
from __future__ import annotations

import argparse
import base64
from collections import Counter
from dataclasses import dataclass, replace
from datetime import date, datetime, time as daytime, timedelta, timezone
from decimal import Decimal
import gc
import hashlib
import importlib
import importlib.util
from importlib.machinery import EXTENSION_SUFFIXES
import inspect
import json
import math
import os
from pathlib import Path
import pickle
import platform
import statistics
import struct
import subprocess
import sys
import sysconfig
import tempfile
import threading
import time
from typing import Any, Callable, TextIO, cast

# Formal resource snapshots are a macOS responsibility. The CI smoke path
# below only needs portable wall timing and must also import on Windows.
resource: Any = None if os.name == 'nt' else importlib.import_module('resource')

ROOT = Path(__file__).resolve().parents[1]
Call = Callable[[], object]
JSON_BOUNDARIES = {
    "json-native": "production Python adapter and Rust JSON writer to a native owner; prepared types, no builtin bytes copy",
    "json-bytes": "complete public json_dumps call including its final builtin bytes copy",
    "json-sql": "production JSON wrapper traversal and MySQL text escaping to a native SQL value owner; wrapper and connection context prepared outside timing",
}
CPU_FAMILIES = frozenset({"escape", "bind", "fetch", "decode-json", "diagnostic", "metadata", "retry", "tls", *JSON_BOUNDARIES})


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def fingerprint(value: object) -> dict[str, object]:
    """Inspect the final result outside timing, without retaining sample values."""
    original_type = type(value).__qualname__
    if type(value) in (type(dict[object, object]().keys()), type(dict[object, object]().values()),
                       type(dict[object, object]().items())):
        value = tuple(cast(Any, value))
    polars = sys.modules.get('polars')
    if polars is not None:
        pl = cast(Any, polars)
        if type(value) is pl.Series and cast(Any, value).dtype == pl.Object:
            source = cast(Any, value)
            value = ('PolarsObjectSeries', source.name, str(source.dtype), source.to_list())
        elif type(value) is pl.DataFrame and pl.Object in cast(Any, value).dtypes:
            source = cast(Any, value)
            value = ('PolarsObjectFrame', tuple((column.name, str(column.dtype), column.to_list())
                                               for column in source.iter_columns()))
    if hasattr(value, "to_bytes") and original_type == "_EncodedValue":
        value = cast(Any, value).to_bytes()
    if original_type == "Connection":
        connection = cast(Any, value)
        missing = object()
        info: Any = getattr(connection, "tls_info", missing)
        tls_version = (connection.tls_version if info is missing
                       else None if info is None else info.version)
        value = (connection.server_version, tls_version)
    if original_type == "ErrorInfo":
        info = cast(Any, value)
        value = (info.stage, info.message, info.code, info.is_server_error,
                 info.notes, len(info.additional_errors))
    if original_type == "SQLAeroError":
        error = cast(Any, value)
        value = (error.args, error.code, error.is_server_error)
    if original_type == "Retry":
        retry = cast(Any, value)
        value = (retry.max_attempts, retry.wait_interval, retry.wait_multiplier,
                 retry.max_wait_interval, retry.wait_jitter)
    payload = pickle.dumps(value, protocol=5)
    result: dict[str, object] = {"type": original_type, "sha256": hashlib.sha256(payload).hexdigest(),
                                 "size": len(payload)}
    if isinstance(value, (str, bytes)):
        encoded = value.encode("utf8", "surrogatepass") if isinstance(value, str) else value
        result.update(sql_utf8_sha256=hashlib.sha256(encoded).hexdigest(), value_bytes=len(encoded))
    return result


@dataclass(frozen=True)
class Case:
    id: str
    value: object
    family: str = "escape"
    sql: str = ""
    many: bool = False
    itemize: bool = True
    no_backslash: bool = False

    def identity(self) -> dict[str, object]:
        result: dict[str, object] = {"id": self.id, "family": self.family, "input": fingerprint(self.value),
                  "sql": self.sql, "many": self.many, "itemize": self.itemize,
                  "no_backslash": self.no_backslash}
        if self.family in JSON_BOUNDARIES:
            result["timing_boundary"] = JSON_BOUNDARIES[self.family]
        return result


@dataclass
class Task:
    call: Call
    prepare: Callable[[int], None] | None = None
    prepare_each_role: bool = False
    finish: Callable[[], None] | None = None


def cases(*, typed: bool = True) -> list[Case]:
    """Build the same complete input collection once in every real worker."""
    values: dict[str, list[object]] = {
        "none": [None], "bool": [True, False],
        "int": [7, -123456789, 2**63 - 1, 10**64 - 1],
        "float": [0.1, -0.0, 1.7976931348623157e308, float("nan"), float("inf")],
        "decimal": [Decimal("123.4500"), Decimal("-0.000001"), Decimal("NaN")],
        "str": ["abcdefghijklmnop", "a'\"\\\n\r\x00\x1a", "中文🙂é"],
        "bytes": [b"abcdefghijklmnop", b"a'\\\x00\xff"],
        "date": [date(2024, 2, 29), date(1, 1, 1)],
        "datetime": [datetime(2024, 2, 29, 12, 34, 56, 123456),
                     datetime(2024, 2, 29, 12, 34, tzinfo=timezone(timedelta(hours=8)))],
        "time": [daytime(12, 34, 56, 123456), daytime(23, 59, 59)],
        "timedelta": [timedelta(days=-3, microseconds=123), timedelta(days=10000)],
    }
    result: list[Case] = []
    for kind, variants in values.items():
        for index, value in enumerate(variants):
            result.append(Case(f"escape/{kind}/v{index}/scalar", value))
        base = variants[0]
        for size in (1, 100, 1000, 10000):
            for shape in ("list", "tuple"):
                for variant in ("same", "varied"):
                    if variant == "varied" and (size == 1 or len(variants) == 1):
                        continue
                    sequence = [base if variant == "same" else variants[i % len(variants)]
                                for i in range(size)]
                    data: object = sequence if shape == "list" else tuple(sequence)
                    result.append(Case(f"escape/{kind}/{variant}/{shape}/N{size}", data))
    for size in (1, 100, 1000, 10000):
        result.append(Case(f"escape/mixed/list/N{size}",
                           [i if i % 3 == 0 else "中'" if i % 3 == 1 else None for i in range(size)]))
        result.append(Case(f"escape/nested/list/N{size}", [(i, ["x", None]) for i in range(size)]))
        for shape in ("list", "tuple"):
            data = list(range(size)) if shape == "list" else tuple(range(size))
            result.append(Case(f"bind/positions/{shape}/N{size}", data, "bind",
                               "SELECT " + ",".join(["%s"] * size)))
            result.append(Case(f"bind/value/{shape}/N{size}", data, "bind", "SELECT %s", itemize=False))
        rows = [(i, "中文'", bool(i % 2)) for i in range(size)]
        result.append(Case(f"bind/insert/rows/N{size}", rows, "bind",
                           "INSERT INTO t(a,b,c) VALUES (%s,%s,%s)", True))
        result.append(Case(f"bind/fallback/rows/N{size}", rows, "bind",
                           "SELECT %s,%s,%s", True))
    for size in (1, 100, 1000, 10000):
        for variant, text in (("ascii", "a"), ("unicode", "中🙂"), ("special", "'\\\x00")):
            result.append(Case(f"escape/str/{variant}/codepoints{size}", (text * size)[:size]))
        for kind in ("bytes",):
            for variant, content in (("ascii", b"a"), ("special", b"'\\\x00\xff")):
                payload = (content * size)[:size]
                result.append(Case(f"escape/{kind}/{variant}/bytes{size}",
                                   payload))
    # Source ASCII metadata must not penalize the neighboring one-byte
    # non-ASCII fallback or the last cached-UTF8 source window.
    for name, text in (("latin1", "é" * 16), ("latin1-utf8-shaped", "Ã©" * 8)):
        result.append(Case(f"escape/str/{name}/scalar", text))
        result.append(Case(f"escape/str/{name}/list/N1000", [text] * 1000))
    for name, text in (("ascii", "a"), ("latin1", "é")):
        result.append(Case(f"escape/str/{name}/codepoints65536", text * 65536))
    result.extend([
        Case("escape/empty/list", []), Case("escape/empty/tuple", ()),
        Case("escape/str/no-backslash/scalar", "a'\\\x00", no_backslash=True),
        Case("bind/empty/many", [], "bind", "SELECT 1", True),
        Case("bind/nested/itemize-false", [([1, 2],), ([3, 4],)], "bind", "SELECT %s", True, False),
        Case("bind/protected/positions", [1, "x"], "bind", "SELECT '%s',%s,%%,/* %s */%s"),
    ])
    for server in ("84", "97"):
        for transport in ("unix", "tcp"):
            for tls in (("disabled",) if transport == "unix" else ("disabled", "verified")):
                for auth in ("cached", "full"):
                    result.append(Case(f"connect/{server}/{transport}/{tls}/{auth}",
                                       {"server": server, "transport": transport, "tls": tls,
                                        "auth": auth}, "connect"))
            for size in (1, 100, 1000, 10000):
                result.append(Case(f"execute/{server}/{transport}/select/R{size}C3",
                                   {"server": server, "transport": transport, "rows": size}, "execute"))
        for size in (1, 100, 1000, 10000):
            for schema in ("numeric", "text", "mixed", "wide", "json", "decimal", "decimal-float", "temporal", "options"):
                for method in ("fetchone", "fetchmany", "fetchall"):
                    # fetchone consumes one row; large-R variants would repeat
                    # the same output task and are therefore not duplicated.
                    if method == "fetchone" and size != 1:
                        continue
                    result.append(Case(f"fetch/{server}/{schema}/{method}/R{size}",
                        {"server": server, "transport": "unix", "rows": size,
                         "schema": schema, "method": method}, "fetch"))
        for size in (1, 100, 1000, 10000):
            result.append(Case(f"execute/{server}/unix/batch/N{size}",
                {"server": server, "transport": "unix", "rows": size}, "batch"))
            result.append(Case(f"execute/{server}/unix/fallback/N{size}",
                {"server": server, "transport": "unix", "rows": size}, "fallback"))
            for schema in ("mixed", "wide"):
                result.append(Case(f"execute/{server}/unix/roundtrip/{schema}/R{size}",
                    {"server": server, "transport": "unix", "rows": size, "schema": schema}, "roundtrip"))
    # Exercise the repaired single-token work path using the existing paired
    # runner. These inputs are prepared once, outside normal call timing.
    for name, payload in (
        ("ascii-small", b'"' + b'a' * 1024 + b'"'),
        ("ascii-large", b'"' + b'a' * 1048576 + b'"'),
        ("unicode-large", ('"' + 'é中😀' * 65536 + '"').encode()),
        ("escapes-large", b'"' + b'\\u0001' * 65536 + b'"'),
        ("first-key", b'{"' + b'k' * 32768 + b'":1}'),
        ("later-key", b'{"first":0,"' + b'k' * 32768 + b'":1}'),
    ):
        result.append(Case(f"decode-json/{name}", payload, "decode-json"))
    # The new snapshot/GC boundary needs both cold construction and reused
    # properties. These public calls use the same timer, pairing and quality
    # rules as every other CPU-bound task; no separate sampler is introduced.
    for mode in ("snapshot-cold", "snapshot-cached", "notes-cached", "additional-cached",
                 "code-small", "code-large"):
        result.append(Case(f"diagnostic/{mode}", mode, "diagnostic"))
    for mode in ("construct-small", "construct-large", "construct-intenum", "construct-intenum-large"):
        result.append(Case(f"diagnostic/{mode}", mode, "diagnostic"))
    for mode in ("default", "explicit"):
        result.append(Case(f"retry/construct-{mode}", mode, "retry"))
    for width in (16, 512):
        for mode in ("cold", "cached"):
            result.append(Case(f"metadata/keys-{mode}/C{width}", (width, mode), "metadata"))
    # Widths immediately beyond the existing stack specialization need direct
    # comparisons too; the original 32-column and all older cases stay intact.
    for server in ("84", "97"):
        for width in (5, 8):
            for method, size in (("fetchone", 1), ("fetchmany", 1000), ("fetchall", 1000)):
                result.append(Case(f"fetch/{server}/wide{width}/{method}/R{size}",
                    {"server": server, "transport": "unix", "rows": size,
                     "schema": "wide", "width": width, "method": method}, "fetch"))
    if typed:
        result.extend(typed_cases())
    return result


def json_cases(existing: list[Case] | None = None) -> list[Case]:
    """Add three explicit boundaries without changing any frozen old input.

    Reuse already constructed provider inputs. JSON never adds a production
    dependency, and a missing optional provider is not a successful case.
    """
    values: dict[str, object] = {
        "null": None, "bool": True, "integer": 7, "wide-integer": 10**100 + 7,
        "float": 0.1, "negative-zero": -0.0, "nonfinite": float("inf"),
        "decimal": Decimal("12.5000"), "date": date(2024, 2, 29),
        "datetime": datetime(2024, 2, 29, 12, 34, 56, 123456, tzinfo=timezone.utc),
        "duration": timedelta(days=-2, microseconds=7),
        "empty-array": [], "empty-object": {},
        "object": {"id": 7, "name": "中文🙂", "nested": [None, True, -0.0]},
        "text-latin1/codepoints16": "é" * 16,
        "text-latin1-utf8-shaped/codepoints16": "Ã©" * 8,
    }
    for size in (16, 1024, 262144):
        for name, text in (("ascii", "a"), ("unicode", "中🙂"), ("escaped", '"\\\n\x00')):
            values[f"text-{name}/codepoints{size}"] = (text * size)[:size]
    for size in (1, 100, 10000):
        values[f"integer-array/N{size}"] = list(range(size))
        values[f"nested/N{size}"] = [{"i": i, "s": "中'", "v": [None, True]} for i in range(size)]
    selected = {
        "numpy/i8/array/N1000", "numpy/f4/array/N1000", "numpy/text/array/N1000",
        "numpy/datetime/array/N1000", "numpy/duration/array/N1000", "numpy/object/array/N1000",
        "numpy/record/scalar", "numpy/table-int64/R1000C4",
        "pandas/Timestamp-utc/scalar", "pandas/Series-nullable/N1000", "pandas/MultiIndex/N1000",
        "pandas/ArrowExtensionArray/N1000", "pandas/frame-int64/R1000C4",
        "arrow/i64/N1000", "arrow/utf8/N1000", "arrow/list/N1000", "arrow/struct/N1000",
        "arrow/struct/N1", "polars/struct/N1",
        "arrow/chunked/N1000", "arrow/dictionary/N1000", "arrow/duration-ns/N1000",
        "arrow/frame-int64/R1000C4", "polars/i64/N1000", "polars/utf8/N1000",
        "polars/list/N1000", "polars/struct/N1000", "polars/category/N1000",
        "polars/frame-int64/R1000C4",
    }
    for case in existing or []:
        name = case.id.removeprefix("typed/")
        if name in selected:
            values["provider/" + name] = case.value
    return [Case(f"{family}/{name}", value, family)
            for name, value in values.items() for family in JSON_BOUNDARIES]


def catalog() -> list[Case]:
    """Prepare each provider pool once; keep the original cases() contract."""
    existing = cases()
    features = feature_cases()
    return existing + json_cases(existing) + features + tls_cases() + wave_cases(features)


def typed_cases() -> list[Case]:
    """Construct deterministic new inputs once, outside every timed call.

    Missing optional packages omit their own cases; broken installed packages
    fail preparation. CI's fixed eight-task smoke does not build this pool.
    """
    result: list[Case] = []

    def add(provider: str, name: str, value: object) -> None:
        result.append(Case(f'typed/{provider}/{name}', value))

    def optional(name: str) -> Any:
        if importlib.util.find_spec(name) is None:
            return None
        enabled = cast(Callable[[], bool], getattr(sys, '_is_gil_enabled'))
        before = bool(enabled())
        module = importlib.import_module(name)
        if bool(enabled()) != before:
            raise RuntimeError(f'{name} changed the actual GIL mode')
        return cast(Any, module)

    def child(base: type) -> Any:
        name = '_Benchmark' + base.__name__
        if name not in globals():
            globals()[name] = type(name, (base,), {'__module__': __name__})
        return globals()[name]

    for n in (1, 100, 1000):
        values = list(range(n))
        mapping = dict(enumerate(values))
        for name, value in {'dict': mapping, 'values': mapping.values(), 'items': mapping.items(),
                            'keys': mapping.keys(), 'set': set(values),
                            'frozenset': frozenset(values), 'range': range(n)}.items():
            add('stdlib', f'{name}/N{n}', value)
        for base in (list, tuple, dict, set, frozenset):
            value = child(base)(mapping if base is dict else values)
            add('subclass', f'{base.__name__}/N{n}', value)
    scalars = [child(str)("中文'"), child(int)(7), child(float)(0.1), child(bytes)(b'A\0'),
               child(Decimal)('123.45'), child(date)(2024, 2, 29),
               child(datetime)(2024, 2, 29, 12, 34, 56, 123456),
               child(daytime)(12, 34, 56, 123456), child(timedelta)(days=-2, microseconds=7)]
    scalars.append(time.struct_time((2024, 2, 29, 12, 34, 56, 3, 60, 0)))
    for value in scalars:
        name = type(value).__name__
        add('subclass' if name.startswith('_Benchmark') else 'stdlib', f'{name}/scalar', value)
        for n in (100, 1000):
            add('subclass' if name.startswith('_Benchmark') else 'stdlib', f'{name}/list/N{n}', [value] * n)

    np = optional('numpy')
    pd = optional('pandas')
    pa = optional('pyarrow')
    pl = optional('polars')
    if np is not None:
        scalar_values = {**{kind: np.dtype(kind).type(-7) for kind in ('i1', 'i2', 'i4', 'i8')},
                         **{kind: np.dtype(kind).type(np.iinfo(kind).max) for kind in ('u1', 'u2', 'u4', 'u8')},
                         **{kind: np.dtype(kind).type(0.1) for kind in ('f2', 'f4', 'f8')},
                         'bool': np.bool_(True), 'text': np.str_("中文'🙂"), 'binary': np.bytes_(b'A\0\xff'),
                         'datetime': np.datetime64('2024-01-02T03:04:05.123456789', 'ns'),
                         'duration': np.timedelta64(-123456789, 'ns')}
        for name, value in scalar_values.items():
            add('numpy', f'{name}/scalar', value)
            for n in (100, 1000):
                add('numpy', f'{name}/scalar-list/N{n}', [value] * n)
        for n in (1, 100, 1000):
            arrays: dict[str, Any] = {}
            for kind in ('i1', 'i2', 'i4', 'i8'):
                info = np.iinfo(kind)
                arrays[kind] = np.resize(np.array([7, -7, 0, info.min, info.max], dtype=kind), n)
            for kind in ('u1', 'u2', 'u4', 'u8'):
                arrays[kind] = np.resize(np.array([7, 0, np.iinfo(kind).max], dtype=kind), n)
            for kind in ('f2', 'f4', 'f8'):
                arrays[kind] = np.resize(np.array([0.1, -0.0, 1.5], dtype=kind), n)
            arrays.update(bool=np.resize(np.array([True, False]), n),
                          datetime=(1704164645123456789 + np.arange(n, dtype='i8')).astype('datetime64[ns]'),
                          duration=(np.arange(n, dtype='i8') * 1001 - 500000001).astype('timedelta64[ns]'),
                          binary=np.resize(np.array([b'ascii', b'A\0B', b"'\\"], dtype='S16'), n),
                          text=np.resize(np.array(['ascii', "中文'🙂", 'A\0B'], dtype='U16'), n))
            objects = np.empty(n, dtype=object)
            for i in range(n):
                objects[i] = (i, "中'", None) if i % 2 == 0 else [i, 'x']
            arrays['object'] = objects
            for name, value in arrays.items():
                add('numpy', f'{name}/array/N{n}', value)
            if n == 1000:
                for name in ('i8', 'f4', 'text', 'object'):
                    add('numpy', f'{name}/reverse/N1000', arrays[name][::-1])
            records = np.zeros(n, dtype=[('i', 'i8'), ('s', 'U16')]).view(np.recarray)
            records['i'] = np.arange(n, dtype='i8')
            records['s'] = np.resize(np.array(["row'", '中文'], dtype='U16'), n)
            if n == 1:
                add('numpy', 'record/scalar', records[0])
            add('numpy', f'record/list/N{n}', [records[i] for i in range(n)])

    if pd is not None and np is not None:
        for name, value in {'Timestamp': pd.Timestamp('2024-01-02T03:04:05.123456789'),
                            'Timestamp-utc': pd.Timestamp('2024-01-02T03:04:05.123456789', tz='UTC'),
                            'Timedelta': pd.Timedelta(-123456789, unit='ns'), 'NA': pd.NA, 'NaT': pd.NaT}.items():
            add('pandas', f'{name}/scalar', value)
            for n in (100, 1000):
                add('pandas', f'{name}/list/N{n}', [value] * n)
        for n in (1, 100, 1000):
            index = np.arange(n, dtype='i8')
            mask = index % 7 == 6
            text = np.resize(np.array(['ascii', "中文'", 'A\\B'], dtype='U16'), n)
            arrays = {'Categorical': pd.Categorical.from_codes(np.where(mask, -1, index % 3), categories=['ascii', "中文'", 'x']),
                      'Categorical-numeric': pd.Categorical.from_codes(np.where(mask, -1, index % 3), categories=pd.Index([-9, 0, 7], dtype='int64')),
                      'Categorical-python': pd.Categorical.from_codes(np.where(mask, -1, index % 3), categories=pd.Index(pd.array(['ascii', "中文'", 'x'], dtype=pd.StringDtype(storage='python')))),
                      'IntegerArray': pd.array(index + 7, dtype='Int64'),
                      'FloatingArray': pd.array(np.resize(np.array([0.1, -0.0, 1.5], dtype='f4'), n), dtype='Float32'),
                      'IntegerArray-uint64': pd.array(np.resize(np.array([0, np.iinfo('u8').max], dtype='u8'), n), dtype='UInt64'),
                      'FloatingArray-f64': pd.array(np.resize(np.array([0.1, -0.0, 1.5], dtype='f8'), n), dtype='Float64'),
                      'BooleanArray': pd.array(index % 2 == 0, dtype='boolean'),
                      'StringArray': pd.array(text, dtype=pd.StringDtype(storage='python'))}
            for name in ('IntegerArray', 'FloatingArray', 'BooleanArray', 'StringArray', 'IntegerArray-uint64', 'FloatingArray-f64'):
                arrays[name][mask] = pd.NA
            if pa is not None:
                arrays['ArrowStringArray'] = pd.array(text, dtype=pd.StringDtype(storage='pyarrow'))
                arrays['ArrowStringArray'][mask] = pd.NA
                arrays['ArrowExtensionArray'] = pd.array(pa.array(index + 7, mask=mask), dtype=pd.ArrowDtype(pa.int64()))
            for name, value in arrays.items():
                add('pandas', f'{name}/N{n}', value)
            add('pandas', f'Series-int64/N{n}', pd.Series(index + 7))
            add('pandas', f'Series-nullable/N{n}', pd.Series(arrays['IntegerArray']))
            utc = pd.date_range('2024-01-02T03:04:05Z', periods=n, freq='1001ns').as_unit('ns')
            indices = {'Index': pd.Index(index + 7), 'RangeIndex': pd.RangeIndex(7, 7 + n * 3, 3),
                       'DatetimeIndex': utc.tz_localize(None), 'DatetimeIndex-utc': utc,
                       'TimedeltaIndex': pd.to_timedelta(index * 1001 - 500000001, unit='ns'),
                       'CategoricalIndex': pd.CategoricalIndex(arrays['Categorical']),
                       'MultiIndex': pd.MultiIndex.from_arrays([index // 3, pd.Index(text, dtype=object)]),
                       'MultiIndex-object': pd.MultiIndex.from_arrays([pd.Index(index // 3, dtype=object), pd.Index(text, dtype=object)]),
                       'MultiIndex-unsigned': pd.MultiIndex.from_arrays([pd.Index((index // 3).astype('u8')), pd.Index(text, dtype=object)]),
                       'MultiIndex-float': pd.MultiIndex.from_arrays([pd.Index((index // 3).astype('f8') / 10), pd.Index(text, dtype=object)])}
            for name, value in indices.items():
                add('pandas', f'{name}/N{n}', value)

    for n in (1, 100, 1000):
        index = list(range(n))
        text = [f"v{i % 19}中'\\" for i in index]
        binary = [b'A\0' + i.to_bytes(4, 'little') for i in index]
        nullable = [None if (i + 1) % 7 == 0 else i for i in index]
        ticks = [1704067200000000000 + i * 1000000001 for i in index]
        spans = [-i * 1000000001 - 1 for i in index]
        flags = [None if (i + 1) % 7 == 0 else bool(i % 2) for i in index]
        decimals = [Decimal(i - 500).scaleb(-4) for i in index]
        nested = [[i, None, i + 1] for i in index]
        structs = [{'i': i, 's': text[i]} for i in index]
        if pa is not None:
            vectors = {'i64': pa.array(index, type=pa.int64()),
                       'f32': pa.array([i % 100 + 0.1 for i in index], type=pa.float32()),
                       'f64': pa.array([i % 100 + 0.1 for i in index], type=pa.float64()),
                       'bool-null': pa.array(flags, type=pa.bool_()), 'nullable-i64': pa.array(nullable, type=pa.int64()),
                       'timestamp-ns-utc': pa.array(ticks, type=pa.timestamp('ns', tz='UTC')),
                       'duration-ns': pa.array(spans, type=pa.duration('ns')),
                       'decimal128': pa.array(decimals, type=pa.decimal128(12, 4)),
                       'decimal256-small': pa.array([None if (i + 1) % 7 == 0 else Decimal(f'{i - 500}e-4') for i in index], type=pa.decimal256(65, 4)),
                       'decimal256-wide': pa.array([None if (i + 1) % 7 == 0 else Decimal(f'{(-1 if i % 2 else 1) * (10**60 + i)}e-4') for i in index], type=pa.decimal256(65, 4)),
                       'utf8': pa.array(text), 'binary': pa.array(binary),
                       'list': pa.array(nested, type=pa.list_(pa.int64())),
                       'struct': pa.array(structs, type=pa.struct([('i', pa.int64()), ('s', pa.string())]))}
            for name, value in vectors.items():
                add('arrow', f'{name}/N{n}', value)
            cut = max(1, n // 3)
            source = vectors['nullable-i64']
            add('arrow', f'chunked/N{n}', pa.chunked_array([source.slice(0, cut), source.slice(cut, 0), source.slice(cut)]))
            keys = pa.array([None if (i + 1) % 7 == 0 else i % 3 for i in index], type=pa.int16())
            add('arrow', f'dictionary/N{n}', pa.DictionaryArray.from_arrays(keys, pa.array(['a', "中'", 'b'])))
        if pl is not None:
            vectors = {'i64': pl.Series('v', index, dtype=pl.Int64),
                       'f32': pl.Series('v', [i % 100 + 0.1 for i in index], dtype=pl.Float32),
                       'f64': pl.Series('v', [i % 100 + 0.1 for i in index], dtype=pl.Float64),
                       'bool-null': pl.Series('v', flags, dtype=pl.Boolean),
                       'nullable-i64': pl.Series('v', nullable, dtype=pl.Int64),
                       'timestamp-ns-utc': pl.Series('v', ticks, dtype=pl.Datetime('ns', 'UTC')),
                       'duration-ns': pl.Series('v', spans, dtype=pl.Duration('ns')),
                       'decimal': pl.Series('v', decimals, dtype=pl.Decimal(12, 4)),
                       'utf8': pl.Series('v', text), 'binary': pl.Series('v', binary),
                       'category': pl.Series('v', [['a', "中'", 'b'][i % 3] for i in index], dtype=pl.Categorical),
                       'list': pl.Series('v', nested, dtype=pl.List(pl.Int64)),
                       'struct': pl.Series('v', structs),
                       'object': pl.Series('v', [[7, "中'", None, b'A\0'][i % 4] for i in index], dtype=pl.Object)}
            for name, value in vectors.items():
                add('polars', f'{name}/N{n}', value)

    # Same logical values and column order in every parallel table comparison.
    for rows, width in ((1, 1), (1000, 1), (1000, 4), (10, 32)):
        logical = {f'c{j}': [i * width + j for i in range(rows)] for j in range(width)}
        frames: dict[str, Any] = {}
        if np is not None:
            add('numpy', f'table-int64/R{rows}C{width}', np.arange(rows * width, dtype='i8').reshape(rows, width))
        if pd is not None:
            frames['pandas'] = pd.DataFrame(logical)
        if pa is not None:
            frames['arrow'] = pa.table(logical)
        if pl is not None:
            frames['polars'] = pl.DataFrame(logical)
        for provider, value in frames.items():
            add(provider, f'frame-int64/R{rows}C{width}', value)
            if (rows, width) == (1000, 4):
                result.append(Case(f'typed/{provider}/bind-int64/R1000C4', value, 'bind',
                                   'INSERT INTO t VALUES (%s,%s,%s,%s)', True))
        if (rows, width) == (1000, 4) and pa is not None:
            add('arrow', 'recordbatch/R1000C4', pa.record_batch(logical))

    for schema in ('mixed', 'nullable', 'category-low', 'category-high', 'time', 'decimal-binary', 'nested', 'object'):
        n = 1000
        ints = list(range(n))
        text = [f"v{i % 19}中'\\" for i in ints]
        binary = [b'A\0' + i.to_bytes(4, 'little') for i in ints]
        logical: dict[str, Any] = {'i': ints, 'f': [i * 0.125 for i in ints], 's': text, 'b': [bool(i % 2) for i in ints]}
        if schema == 'nullable':
            logical = {'i': [None if i % 7 == 6 else i for i in ints],
                       'f': [None if i % 2 else i * 0.125 for i in ints],
                       's': [None if i % 11 == 10 else text[i] for i in ints],
                       'b': [None if i % 3 == 2 else bool(i % 2) for i in ints]}
        elif schema.startswith('category'):
            labels = [f'k{i}' if schema == 'category-high' else ['a', "中'", 'b'][i % 3] for i in ints]
            logical = {f'c{j}': labels for j in range(4)}
        elif schema == 'decimal-binary':
            logical = {'d': [Decimal(i - 500).scaleb(-4) for i in ints], 'x': binary, 'i': ints, 's': text}
        elif schema == 'nested':
            logical = {'a': [[i, None, i + 1] for i in ints], 'b': [{'i': i, 's': text[i]} for i in ints], 'i': ints, 's': text}
        elif schema == 'object':
            logical = {'i': ints, 'o': [[7, "中'", None, b'A\0'][i % 4] for i in ints], 's': text, 'b': [bool(i % 2) for i in ints]}
        elif schema == 'time':
            if pa is None:
                continue
            logical = {'d': pa.array([i % 28 + 19723 for i in ints], type=pa.date32()),
                       't': pa.array([1704067200000000000 + i * 1000000001 for i in ints], type=pa.timestamp('ns', tz='UTC')),
                       'span': pa.array([-i * 1000000001 - 1 for i in ints], type=pa.duration('ns')),
                       'clock': pa.array([i * 1000000001 for i in ints], type=pa.time64('ns'))}
        frames = {}
        if pd is not None:
            columns = {key: pd.Categorical(value) if schema.startswith('category') else
                       pd.array(value, dtype=pd.ArrowDtype(value.type)) if schema == 'time' else value
                       for key, value in logical.items()}
            if schema == 'nullable':
                columns = {key: pd.array(value, dtype={'i': 'Int64', 'f': 'Float64', 's': 'string', 'b': 'boolean'}[key])
                           for key, value in logical.items()}
            frames['pandas'] = pd.DataFrame(columns)
        if pa is not None and schema != 'object':
            columns = {key: pa.array(value).dictionary_encode() if schema.startswith('category') else value
                       for key, value in logical.items()}
            frames['arrow'] = pa.table(columns)
        if pl is not None:
            if schema == 'time' and pa is not None:
                frames['polars'] = pl.from_arrow(pa.table(logical))
            else:
                columns = {key: pl.Series(key, value, dtype=pl.Categorical) if schema.startswith('category') else
                           pl.Series(key, value, dtype=pl.Object) if schema == 'object' and key == 'o' else value
                           for key, value in logical.items()}
                frames['polars'] = pl.DataFrame(columns)
        for provider, value in frames.items():
            add(provider, f'frame-{schema}/R1000C4', value)
            if schema == 'mixed':
                result.append(Case(f'typed/{provider}/bind-mixed/R1000C4', value, 'bind',
                                   'INSERT INTO t VALUES (%s,%s,%s,%s)', True))
        if pd is not None and schema.startswith('category'):
            count = len(ints) if schema == 'category-high' else 3
            codes = [-1 if index % 7 == 6 else index % count for index in ints]
            for storage in ('numeric', 'python'):
                labels = pd.Index(range(count), dtype='int64') if storage == 'numeric' else pd.Index(pd.array(
                    [f'k{i}' for i in range(count)] if schema == 'category-high' else ['a', "中'", 'b'],
                    dtype=pd.StringDtype(storage='python')))
                value = pd.DataFrame({key: pd.Categorical.from_codes(codes, categories=labels) for key in logical})
                add('pandas', f'frame-{schema}-{storage}/R1000C4', value)
    return result


def load_native(package: str | None) -> Any:
    if package:
        sys.path.insert(0, str(Path(package).resolve()))
    return importlib.import_module("sqlaero._sqlaero")


def required_path(variable: str) -> Path:
    value = os.environ.get(variable)
    if not value or not value.strip():
        raise ValueError(f"Set {variable} to an explicit path")
    return Path(value).resolve()


def output_directory(path: str | Path) -> Path:
    directory = Path(path).resolve()
    for name in ("evidence", "dist"):
        protected = ROOT / name
        if directory.is_relative_to(protected.resolve()):
            raise ValueError(f"Benchmark output cannot write to read-only {name}: {directory}")
        ancestors = (directory, *directory.parents)
        if protected.exists():
            if any(part.exists() and part.samefile(protected) for part in ancestors):
                raise ValueError(f"Benchmark output cannot write to read-only {name}: {directory}")
            continue
        for part in ancestors:
            if part.name.casefold() == name and part.parent.exists() and part.parent.samefile(ROOT):
                # Probe a real sibling when the protected directory has no inode yet.
                probe = ROOT / 'tools'
                if not probe.exists():
                    probe = ROOT
                alias = probe.with_name(probe.name.swapcase())
                if part.name == name or (alias.exists() and alias.samefile(probe)):
                    raise ValueError(f"Benchmark output cannot write to read-only {name}: {directory}")
    return directory


def output_file(path: Path) -> Path:
    """Reject existing links before opening a benchmark output."""
    if path.is_symlink() or (path.exists() and path.stat().st_nlink > 1):
        raise ValueError(f"Linked benchmark output file: {path}")
    return path


def load_legacy() -> Any:
    spec = importlib.util.spec_from_file_location("list_rust", required_path("SQLAERO_BENCHMARK_LEGACY"))
    if spec is None or spec.loader is None:
        raise RuntimeError("Frozen v23 native loader is unavailable")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


WAVE_FAMILIES = {"columnar", "spatial", "cache", "pool", "local-memory", "concurrent", "pool-contention"}
COLUMNS = {
    "numeric": {"n": "n", "amount": "n*1.25", "square_n": "n*n"},
    "text": {"label": "CONCAT('item-',n)", "detail": "REPEAT('abc',12)"},
    "temporal": {"day_n": "DATE '2024-01-01'+INTERVAL n DAY",
                 "stamp": "TIMESTAMP '2024-01-01 00:00:00'+INTERVAL n SECOND"},
}
COLUMNS["mixed"] = {**COLUMNS["numeric"], **COLUMNS["text"], **COLUMNS["temporal"],
                    "bucket": "MOD(n,17)", "nullable_n": "NULLIF(n,10)"}


def wave_cases(features: list[Case] | None = None) -> list[Case]:
    """Use one fixed size per workload and the fixture's verified Windows transport."""
    result: list[Case] = []
    providers: list[str] = []
    for package, name in (("pyarrow", "Arrow"), ("pandas", "Pandas"), ("polars", "Polars")):
        if importlib.util.find_spec(package) is None or (name == "Pandas" and "Arrow" not in providers):
            continue
        before = gil_state()
        importlib.import_module(package)
        if gil_state() != before:
            raise RuntimeError(f"{package} changed the actual GIL mode")
        providers.append(name)

    for local in features if features is not None else feature_cases():
        common = cast(dict[str, Any], local.value)
        if common["recipe"] != "local":
            continue
        server = common["server"]
        options = {key: common[key] for key in ("server", "transport", "tls", "compression")}
        if sys.platform == "win32":
            options.update(transport="tcp", tls="verified")

        def add(family: str, name: str, sql: str = "", **fields: Any) -> None:
            result.append(Case(f"{family}/{server}/{name}", {**options, "local_infile": False,
                               **fields}, family, sql))

        for provider in providers:
            for prefix in ("", "SS"):
                factory = f"{prefix}{provider}Cursor"
                for kind, columns in COLUMNS.items():
                    projection = ",".join(f"{expr} AS {key}" for key, expr in columns.items())
                    add("columnar", f"{factory}/{kind}/R1000",
                        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<1000) "
                        f"SELECT {projection} FROM seq ORDER BY n", factory=factory, columns=tuple(columns))
        for kind in ("geometry", "vector"):
            if kind == "vector" and server == "84":
                continue
            for mode in ("decoded", "raw", "write"):
                if kind == "vector" and mode == "decoded" and importlib.util.find_spec("numpy") is None:
                    continue
                add("spatial", f"{kind}/{mode}", "SELECT %s" if mode == "write" else
                    f"SELECT v FROM bench_{kind} ORDER BY id", kind=kind, mode=mode)
        for mode in ("clean-checkout", "rollback-return", "reset-return", "acquire-select"):
            add("pool", mode, mode=mode)
        for mode in ("pool-select", "dedicated-select"):
            add("concurrent", mode, "SELECT 1", mode=mode)
        add("pool-contention", "pool-contended", "SELECT 1", mode="pool-select")
        for protocol in ("text", "prepared"):
            for size in (0, 64):
                for churn in ((False, True) if protocol == "prepared" else (False,)):
                    name = "churn" if churn else "cache"
                    add("cache", f"{protocol}/{name}{size}", "SELECT %s AS v",
                        prepared=protocol == "prepared", statement_cache_size=size, churn=churn)
        for mode in ("bytes", "file"):
            boundary = ("immutable bytes upload+final ACK; source creation, TRUNCATE and cleanup untimed"
                        if mode == "bytes" else common["boundary"])
            result.append(Case(f"local-memory/{server}/{mode}/N10000",
                               {**common, **options, "mode": mode, "boundary": boundary},
                               "local-memory", local.sql))
    return result


def wave_pool(spec: dict[str, Any], native: Any, size: int) -> Any:
    fixture = required_path("SQLAERO_TEST_MYSQL_ROOT")
    pool = native.Pool(native.ConnectOptions(**feature_settings(spec, native, fixture)),
                       min_size=size, max_size=size)
    pool.open()
    return pool


def short_select(connection: Any) -> object:
    with connection.cursor() as cursor:
        cursor.execute("SELECT 1")
        return cursor.fetchone()


def uses_cpu_quality(case: Case) -> bool:
    """A prewarmed clean checkout has no server round trip."""
    return case.family in CPU_FAMILIES or (case.family == "pool" and case.id.endswith("/clean-checkout"))


def pool_snapshot(pool: Any) -> dict[str, int | float]:
    stats = pool.stats()
    snapshot = {key: getattr(stats, key) for key in
            ("acquires", "waits", "wait_seconds", "resets", "discards", "timeouts", "connects")}
    if hasattr(stats, "cancellations"):
        snapshot["cancellations"] = stats.cancellations
    return snapshot


def check_pool_batch(result: dict[str, Any], mode: str, calls: int,
                     before: dict[str, int | float], after: dict[str, int | float]) -> None:
    delta = {key: value - before[key] for key, value in after.items()}
    result.update(pool_stats_before=before, pool_stats=after, pool_stats_delta=delta)
    expected = {"acquires": calls, "resets": calls if mode in ("rollback-return", "reset-return") else 0,
                "discards": 0, "timeouts": 0, "connects": 0}
    if "cancellations" in delta:
        expected["cancellations"] = 0
    if any(delta[key] != value for key, value in expected.items()):
        raise AssertionError(f"Unexpected {mode} pool counters: {delta}, expected {expected}")


def pooled_task(pool: Any, mode: str) -> Task:
    def checkout() -> object:
        with pool.acquire() as connection:
            if mode == "rollback-return":
                connection.begin()
            elif mode == "reset-return":
                with connection.cursor() as cursor:
                    cursor.execute("SET @bench_dirty=1")
            elif mode.endswith("-select"):
                return short_select(connection)
        return None

    before = pool_snapshot(pool)
    task = feature_verified(Task(checkout), (1,) if mode.endswith("-select") else None)
    if mode != "pool-select":
        check_pool_batch({}, mode, 1, before, pool_snapshot(pool))
        if mode == "reset-return":
            with pool.acquire() as connection, connection.cursor() as cursor:
                cursor.execute("SELECT @bench_dirty")
                if cursor.fetchone() != (None,):
                    raise AssertionError("Pool retained dirty session")
    return task


def spatial_task(case: Case, cursor: Any, native: Any) -> Task:
    spec = cast(dict[str, Any], case.value)
    kind, mode = spec["kind"], spec["mode"]
    if kind == "geometry":
        payloads = (struct.pack("<BIdd", 1, 1, 1, 2),
                    struct.pack("<BII4d", 1, 2, 2, 0, 0, 1, 1),
                    struct.pack("<BIII8d", 1, 3, 1, 4, 0, 0, 1, 0, 1, 1, 0, 0))
        values = tuple(native.Geometry.from_wkb(data) for data in payloads)
        raw = tuple(bytes(4) + data for data in payloads)
        column = "GEOMETRY"
    else:
        raw = (struct.pack("<64f", *range(64)),)
        values = (native.Vector.from_bytes(raw[0]),)
        column = "VECTOR(64)"
    # Verify scalar writes against raw bytes without timing the read decoder.
    setattr(cursor, f"decode_{kind}", mode == "decoded")
    if mode == "write":
        def echo() -> Any:
            cursor.execute(case.sql, values[0])
            return cursor.fetchone()[0]
        if echo() != raw[0]:
            raise AssertionError("Spatial echo differs")
        return Task(echo)

    cursor.execute(f"CREATE TEMPORARY TABLE bench_{kind}(id INT PRIMARY KEY,v {column})")
    cursor.executemany(f"INSERT INTO bench_{kind} VALUES (%s,%s)",
                       [(i, values[i % len(values)]) for i in range(200)])

    def read() -> Any:
        cursor.execute(case.sql)
        return cursor.fetchall()

    expected = raw if mode == "raw" else values
    rows = read()
    if kind == "vector" and mode == "decoded":
        rows = tuple((row[0].tobytes(),) for row in rows)
        expected = raw
    if rows != tuple((expected[i % len(expected)],) for i in range(200)):
        raise AssertionError("Spatial rows differ")
    return Task(lambda: len(read()))


def wave_target(case: Case, native: Any, sessions: dict[str, Any]) -> Task:
    spec = cast(dict[str, Any], case.value)
    if case.family == "pool" or spec.get("mode") == "pool-select":
        pool = wave_pool(spec, native, 1)
        sessions[case.id] = pool
        return pooled_task(pool, spec["mode"])
    # Each task owns its temporary tables and statement cache.
    spec = {**spec, "session_key": case.id}
    if case.family == "local-memory":
        return feature_target(replace(case, value=spec), native, sessions)
    connection = feature_connection(spec, native, sessions)
    if case.family == "concurrent":
        return feature_verified(Task(lambda: short_select(connection)), (1,))
    if case.family == "columnar":
        factory = spec["factory"]
        cursor = connection.cursor(getattr(native, factory))
        cursor.arraysize = 256
        streaming = factory.startswith("SS")

        def consume(check: bool = False) -> int:
            cursor.execute(case.sql)
            count = 0
            while True:
                batch = cursor.fetchmany() if streaming else cursor.fetchall()
                if check:
                    names = batch.column_names if "Arrow" in factory else batch.columns
                    if tuple(names) != spec["columns"]:
                        raise AssertionError("Column signature differs")
                count += len(batch)
                if not streaming or not len(batch):
                    return count

        if consume(True) != 1000:
            raise AssertionError("Columnar row count differs")
        return Task(consume)
    if case.family == "spatial":
        return spatial_task(case, connection.cursor(), native)
    cursor = connection.cursor(prepared=spec["prepared"])
    statements = tuple(f"{case.sql}{i}" for i in range(80)) if spec["churn"] else (case.sql,)

    def execute() -> object:
        row = None
        for sql in statements:
            cursor.execute(sql, (7,))
            row = cursor.fetchone()
        return row

    return feature_verified(Task(execute), (7,))


def target(case: Case, native: Any, legacy: Any | None, sessions: dict[str, Any]) -> Task:
    if case.family in WAVE_FAMILIES and legacy is None:
        return wave_target(case, native, sessions)
    if case.family in {"feature", "tls"}:
        if legacy is not None:
            raise ValueError("Feature observations require two implementations of the actual feature, never a legacy no-op")
        if case.family == "tls":
            return tls_target(case, native, sessions)
        return feature_target(case, native, sessions)
    if legacy is not None:
        if case.family != "escape" or case.no_backslash:
            raise ValueError("v23 whole-value boundary does not implement this task")
        escape = legacy.escape_common
        return Task(lambda: escape(case.value))
    if case.family == "escape":
        encode = native._prepare_encoder(no_backslash=case.no_backslash).encode
        return Task(lambda: encode(case.value))
    if case.family == "json-native":
        encode_json = native._prepare_encoder().encode_json
        return Task(lambda: encode_json(case.value))
    if case.family == "json-bytes":
        dumps = native.json_dumps
        return Task(lambda: dumps(case.value))
    if case.family == "json-sql":
        value = native.JSON(case.value)
        encode = native._prepare_encoder(no_backslash=case.no_backslash).encode
        return Task(lambda: encode(value))
    if case.family == "bind":
        bind = native._bind_sql
        return Task(lambda: bind(case.sql, case.value, many=case.many,
                                 itemize=case.itemize, no_backslash=case.no_backslash))
    if case.family == "decode-json":
        decode = native._decode_json
        return Task(lambda: decode(case.value))
    if case.family == "diagnostic":
        error_type = native.SQLAeroError
        if str(case.value).startswith('construct-'):
            code = 1 << 200 if case.value in ('construct-large', 'construct-intenum-large') else 65537
            if case.value in ('construct-intenum', 'construct-intenum-large'):
                from enum import IntEnum
                code = IntEnum('MeasuredCode', {'ACTUAL': code}).ACTUAL
            return Task(lambda: error_type('benchmark diagnostic', code=code, is_server_error=False))
        if case.value == "snapshot-cold":
            return Task(lambda: error_type("benchmark diagnostic").error_info)
        code = 1 << 200 if case.value == "code-large" else 65537
        error = error_type("benchmark diagnostic", code=code, is_server_error=False)
        info = error.error_info
        if case.value == "snapshot-cached":
            return Task(lambda: error.error_info)
        if case.value == "notes-cached":
            return Task(lambda: info.notes)
        if case.value == "additional-cached":
            info.additional_errors
            return Task(lambda: info.additional_errors)
        return Task(lambda: error.code)
    if case.family == 'retry':
        rule = native.RetryRule(error_types=ValueError)
        if case.value == 'default':
            return Task(lambda: native.Retry(rule))
        return Task(lambda: native.Retry(rule, max_attempts=3, wait_interval=0.0,
                                         wait_multiplier=1.0, max_wait_interval=10.0))
    if case.family == 'metadata':
        width, mode = cast(tuple[int, str], case.value)
        labels = (b'def', b'db', b't', b't', b'id', b'id')
        column = b''.join(bytes([len(value)]) + value for value in labels)
        column += b'\x0c\x3f\x00\x0b\x00\x00\x00\x03\x00\x00\x00\x00\x00'
        count = bytes([width]) if width < 251 else b'\xfc' + width.to_bytes(2, 'little')
        packets = [count, *([column] * width), b'\xfe\x00\x00\x02\x00\x00\x00']
        if mode == 'cached':
            columns = native._rows_from_packets(packets).columns
            columns.keys
            return Task(lambda: columns.keys)
        owners: list[Any] = []
        position = 0

        def prepare_keys(n: int) -> None:
            nonlocal position
            owners.clear()
            owners.extend(native._rows_from_packets(packets).columns for _ in range(n))
            position = 0

        def read_keys() -> object:
            nonlocal position
            columns = owners[position]
            position += 1
            return columns.keys

        return Task(read_keys, prepare_keys, finish=owners.clear)
    return network_target(case, native, sessions)


def fixture_port(secret: dict[str, Any]) -> int:
    port = secret.get("port")
    if isinstance(port, str) and port.isascii() and port.isdecimal():
        digits = port.lstrip("0")
        if 1 <= len(digits) <= 5:
            port = int(digits)
    if type(port) is not int or not 1 <= port <= 65535:
        raise ValueError("Fixture state.json requires an integer or ASCII decimal port in 1..65535")
    return port


def network_target(case: Case, native: Any, sessions: dict[str, Any]) -> Task:
    """Use real public API calls; query preparation is never hidden in fetch."""
    spec = cast(dict[str, Any], case.value)
    fixture = required_path("SQLAERO_TEST_MYSQL_ROOT")
    label, transport = str(spec["server"]), str(spec["transport"])
    secret = json.loads((fixture / label / "state.json").read_text())
    settings: dict[str, Any] = {"user": "sqlaero", "password": secret["test_password"],
                                "database": "sqlaero_test", "operation_timeout": 10}
    if transport == "unix":
        settings["unix_socket"] = fixture / f"{label}.sock"
    else:
        settings.update(host="127.0.0.1", port=fixture_port(secret))
        settings["ssl"] = native.SSL(mode="DISABLED")
        # Only public option preparation differs between the frozen baseline
        # and the current API. Signature inspection is outside every timing.
        public_key = ("server_public_key" if "server_public_key" in
                      inspect.signature(native.connect).parameters else "server_public_key_path")
        settings[public_key] = fixture / label / "data/public_key.pem"
    if spec.get("tls") == "verified":
        settings["ssl"] = native.SSL(mode="VERIFY_IDENTITY", ca_file=fixture / "tls/ca.pem",
                                     server_name="localhost")
    if case.family == "connect":
        created: list[Any] = []

        def connect_ready() -> object:
            connection = native.connect(**settings)
            created.append(connection)
            return connection

        def close_created() -> None:
            for connection in created:
                connection.close()
            created.clear()

        if spec["auth"] == "cached":
            return Task(connect_ready, finish=close_created)
        key = f"admin/{label}"
        if key not in sessions:
            sessions[key] = native.connect(user="root", password=secret["root_password"],
                                           unix_socket=fixture / f"{label}.sock")
        admin = sessions[key].cursor()

        def clear_auth_cache(n: int) -> None:
            if n != 1:
                raise ValueError("Full-auth connection samples require n=1 and one untimed cache reset")
            admin.execute("FLUSH PRIVILEGES")

        return Task(connect_ready, clear_auth_cache, True, close_created)
    key = f"data/{label}/{transport}"
    if key not in sessions:
        connection = native.connect(**settings)
        cursor = connection.cursor()
        cursor.execute("CREATE TEMPORARY TABLE sqlaero_bench(n INT PRIMARY KEY, s VARCHAR(64), d DOUBLE, b BIT(8), choices SET('a','b'))")
        cursor.execute("INSERT INTO sqlaero_bench VALUES (%s,%s,%s,%s,%s)",
                       [(i, f"row{i}中", i + 0.125, i % 256, "a,b") for i in range(10000)], many=True)
        sessions[key] = connection
    connection = sessions[key]
    connection.decode_json = False
    connection.decode_set = False
    connection.decode_bit = False
    connection.use_decimal = True
    connection.use_timedelta = True
    cursor = connection.cursor()
    size = int(spec["rows"])
    if case.family in {"batch", "fallback"}:
        cursor.execute("CREATE TEMPORARY TABLE IF NOT EXISTS sqlaero_write(n INT,s VARCHAR(64))")
        args = [(i, "value中") for i in range(size)]

        def reset_write(_: int) -> None:
            cursor.execute("TRUNCATE sqlaero_write")

        sql = "INSERT INTO sqlaero_write VALUES (%s,%s)"
        if case.family == "fallback":
            sql += " ON DUPLICATE KEY UPDATE s=CONCAT(s,%s)"
            # A suffix placeholder makes this legal per-row execution, not a
            # merge candidate. Every row still inserts one complete record.
            args = [(i, "value中", "suffix") for i in range(size)]
        return Task(lambda: cursor.execute(sql, args, many=True), reset_write)
    schema = str(spec.get("schema", "mixed"))
    projections = {"numeric": "n,d", "text": "s", "mixed": "n,s,d,DATE'2024-02-29'",
                   "wide": ",".join(f"{('n', 'd', 's')[i % 3]} AS c{i}"
                                    for i in range(int(spec.get("width", 32)))),
                   "json": "JSON_OBJECT('n',n,'s',s)",
                   "decimal": "CAST(d AS DECIMAL(20,4))", "decimal-float": "CAST(d AS DECIMAL(20,4)),d",
                   "temporal": "DATE'2024-02-29',TIMESTAMP'2024-02-29 12:34:56.123456',CAST('12:34:56.123456' AS TIME(6))",
                   "options": "b,choices,JSON_OBJECT('n',n),CAST('12:34:56' AS TIME)"}
    sql = f"SELECT {projections[schema]} FROM sqlaero_bench WHERE n < %s ORDER BY n"
    if case.family == "execute":
        return Task(lambda: cursor.execute(sql, size))
    if case.family == "roundtrip":
        def execute_fetch() -> object:
            cursor.execute(sql, size)
            return cursor.fetchall()

        return Task(execute_fetch)
    if schema == "json":
        connection.decode_json = True
    if schema == "decimal-float":
        connection.use_decimal = False
    if schema == "options":
        connection.decode_bit = True
        connection.decode_set = True
        connection.decode_json = True
        connection.use_timedelta = False
    pool: list[Any] = []
    position = 0
    method = str(spec["method"])

    def release_fetch() -> None:
        for old in pool:
            old.close()
        pool.clear()

    def prepare_fetch(n: int) -> None:
        nonlocal position
        release_fetch()
        position = 0
        for _ in range(n):
            current = connection.cursor()
            current.execute(sql, size)
            pool.append(current)

    def fetch() -> object:
        nonlocal position
        current = pool[position]
        position += 1
        if method == "fetchone":
            return current.fetchone()
        if method == "fetchmany":
            return current.fetchmany(size)
        return current.fetchall()

    return Task(fetch, prepare_fetch, finish=release_fetch)


def feature_cases() -> list[Case]:
    """Separate F-to-F absolute-cost observations, not r7 speedup claims.

    The old buffered tuple R1000 roundtrip remains the fourth Cursor control.
    These 15 cases per server use network quality and the unchanged sampler.
    Every call consumes the complete response; inputs and one independent
    value oracle are prepared before timing. All files are existing at call
    entry, while Rust opening/reading/upload and the final ACK stay timed.
    """
    result: list[Case] = []
    size = 256 * 1024
    repeated = b"SQLAero fixed compression payload|"
    payloads = {
        "repeated": (repeated * ((size + len(repeated) - 1) // len(repeated)))[:size],
        "incompressible": hashlib.shake_256(b"SQLAero fixed feature payload").digest(size),
    }
    source = b"".join(f"{index}\tvalue{index}\n".encode("ascii") for index in range(10000))
    projection = "n,s,d,DATE'2024-02-29' AS dt"
    row_sql = f"SELECT {projection} FROM sqlaero_bench WHERE n < %s ORDER BY n"
    procedure = ("(IN p_n INT,OUT result_value INT,INOUT counter_value INT) "
                 "BEGIN SET result_value=p_n*2;SET counter_value=counter_value+1;"
                 "SELECT p_n AS value;SELECT p_n+1 AS second;END")
    for server in ("84", "97"):
        common: dict[str, object] = {"server": server, "transport": "unix", "tls": "disabled",
                                     "compression": None, "local_infile": False}
        for mode, cache_size, boundary in (
            ("first", 0, "PREPARE+EXECUTE+fetch; the next command sends COM_STMT_CLOSE for "
                         "this one-shot handle, so a timed call can include the previous CLOSE"),
            ("reuse", 64, "EXECUTE+fetch; PREPARE is untimed"),
        ):
            result.append(Case(f"feature/{server}/prepared/{mode}/R1",
                {**common, "recipe": "prepared", "mode": mode, "args": (7,),
                 "statement_cache_size": cache_size, "boundary": boundary},
                "feature", "SELECT %s AS v"))
        for mode in ("dict", "ss-tuple", "ss-dict"):
            result.append(Case(f"feature/{server}/cursor/{mode}/R1000",
                {**common, "recipe": "cursor", "mode": mode, "rows": 1000,
                 "boundary": "execute+fetchall+nextset(None), including all network and final Python rows"},
                "feature", row_sql))
        for mode in ("raw", "zlib", "zstd"):
            for name, payload in payloads.items():
                result.append(Case(f"feature/{server}/compression/{mode}/{name}/B{size}",
                    {**common, "transport": "tcp", "tls": "verified", "recipe": "compression",
                     "compression": None if mode == "raw" else mode, "payload": payload,
                     "boundary": "bind+send+receive+fetch full binary echo over the same verified-TLS policy; compression work only when enabled"},
                    "feature", "SELECT CAST(%s AS BINARY) AS payload"))
        result.append(Case(f"feature/{server}/local/N10000",
            {**common, "recipe": "local", "local_infile": True, "rows": 10000, "payload": source,
             "boundary": "existing file Rust open+read+upload+final ACK; file creation, TRUNCATE and cleanup untimed"},
            "feature", "LOAD DATA LOCAL INFILE 'sqlaero-feature-source' INTO TABLE sqlaero_feature_local"))
        result.append(Case(f"feature/{server}/multiset/R1-R1000",
            {**common, "recipe": "multiset", "rows": 1000,
             "boundary": "one multi-SQL request, both fetchall calls and nextset through None"},
            "feature", "SELECT 10 AS first_result;" + row_sql))
        for mode in ("text-buffered", "prepared-ss"):
            result.append(Case(f"feature/{server}/call/{mode}/OUT",
                {**common, "recipe": "call", "mode": mode, "args": (7, None, 10),
                 "procedure": procedure,
                 "boundary": "hot CALL, all business sets/tail/private cleanup and first output getter+dict; procedure/handle setup and CLOSE untimed"},
                "feature", "CALL <owned-procedure>(%s,%s,%s)"))
    return result


def tls_cases() -> list[Case]:
    """Six CPU observations, separate from the thirty network feature recipes.

    This fixed fixture uses a verified TLSv1.3 connection outside timing.
    Construction includes the final config reads and normal local release;
    diagnostic cases access already materialized public snapshot caches.
    None of these cases claims a cold observation or an r7 speedup.
    """
    return [Case(f"feature/tls/{recipe}",
                 {"server": "84", "recipe": recipe, "version": "TLSv1.3",
                  "boundary": ("SSL construction+version reads+normal config release; file open/read included for ca-file"
                               if recipe.startswith("ssl/") else
                               "warm public snapshot getter+normal returned-reference release; no connection or first materialization")},
                 "tls") for recipe in (
                     "ssl/ca-memory", "ssl/ca-file", "warm/version",
                     "warm/certificate-dns", "warm/certificate-der", "warm/certificate-sha256")]


def tls_target(case: Case, native: Any, sessions: dict[str, Any]) -> Task:
    """Prepare real TLS facts and independent fixed-fixture oracles untimed."""
    spec = cast(dict[str, Any], case.value)
    recipe = str(spec["recipe"])
    fixture = required_path("SQLAERO_TEST_MYSQL_ROOT")
    ca = fixture / "tls/ca.pem"
    memory = recipe == "ssl/ca-memory"
    policy: dict[str, Any] = {
        "mode": "VERIFY_IDENTITY", "server_name": "localhost",
        "min_tls_version": spec["version"], "max_tls_version": spec["version"],
        "ca_data" if memory else "ca_file": ca.read_bytes() if memory else ca,
    }
    key = "tls/data/" + json.dumps([str(fixture.resolve()), spec["server"], "tcp",
                                     "VERIFY_IDENTITY", spec["version"],
                                     "memory" if memory else "file", None, False])
    if key not in sessions:
        secret = json.loads((fixture / str(spec["server"]) / "state.json").read_text())
        connection = native.connect(user="sqlaero", password=secret["test_password"],
                                    host="127.0.0.1", port=fixture_port(secret),
                                    database="sqlaero_test", operation_timeout=10,
                                    ssl=native.SSL(**policy))
        info = connection.tls_info
        if (info is None or info.mode != "VERIFY_IDENTITY" or info.version != spec["version"]
                or info.server_name != "localhost"):
            connection.close()
            raise AssertionError("TLS fixture did not establish the declared verified protocol")
        sessions[key] = connection
    info = sessions[key].tls_info
    if recipe.startswith("ssl/"):
        def construct() -> tuple[object, object]:
            config = native.SSL(**policy)
            # Do not return SSL: the local config is released inside this call.
            return config.min_tls_version, config.max_tls_version

        return feature_verified(Task(construct), (spec["version"], spec["version"]))
    if recipe == "warm/version":
        return feature_verified(Task(lambda: info.version), spec["version"])
    if not info.peer_certificates:
        raise AssertionError("TLS fixture did not supply its leaf certificate")
    certificate = info.peer_certificates[0]
    pem = (fixture / "tls/server.pem").read_text(encoding="ascii").splitlines()
    der = base64.b64decode("".join(pem[1:-1]), validate=True)
    call: Call
    expected: object
    if recipe == "warm/certificate-dns":
        call, expected = lambda: certificate.dns_names, ("localhost",)
    elif recipe == "warm/certificate-der":
        call, expected = certificate.to_der, der
    elif recipe == "warm/certificate-sha256":
        call, expected = lambda: certificate.fingerprint_sha256, hashlib.sha256(der).hexdigest()
    else:
        raise ValueError(f"Unknown TLS recipe {recipe}")
    # The independent comparison also materializes the exact cache before the
    # worker correctness check, ordinary warmup, controls and measured calls.
    return feature_verified(Task(call), expected)


def feature_session_key(spec: dict[str, Any], fixture: Path) -> str:
    """A physical connection cannot silently inherit another case's options."""
    return "feature/data/" + json.dumps(
        [str(fixture.resolve()), spec["server"], spec["transport"], spec["tls"],
         spec["compression"], spec["local_infile"], spec.get("statement_cache_size", 64)], separators=(",", ":"))


def feature_settings(spec: dict[str, Any], native: Any, fixture: Path) -> dict[str, Any]:
    label = str(spec["server"])
    secret = json.loads((fixture / label / "state.json").read_text())
    settings: dict[str, Any] = {
        "user": "sqlaero", "password": secret["test_password"], "database": "sqlaero_test",
        "operation_timeout": 10, "charset": "utf8mb4", "autocommit": True,
        "compression": spec["compression"], "local_infile": spec["local_infile"],
        "multi_statements": True,
    }
    if "statement_cache_size" in spec:
        settings["statement_cache_size"] = spec["statement_cache_size"]
    if spec["transport"] == "unix":
        settings["unix_socket"] = fixture / f"{label}.sock"
    else:
        settings.update(host="127.0.0.1", port=fixture_port(secret),
                        server_public_key=fixture / label / "data/public_key.pem")
        settings["ssl"] = (native.SSL(mode="VERIFY_IDENTITY", ca_file=fixture / "tls/ca.pem",
                                       server_name="localhost") if spec["tls"] == "verified"
                           else native.SSL(mode="DISABLED"))
    return settings


def feature_connection(spec: dict[str, Any], native: Any, sessions: dict[str, Any]) -> Any:
    fixture = required_path("SQLAERO_TEST_MYSQL_ROOT")
    key = spec.get("session_key") or feature_session_key(spec, fixture)
    if key not in sessions:
        settings = feature_settings(spec, native, fixture)
        connection = native.connect(**settings)
        actual = connection.compression
        expected = spec["compression"]
        if ((expected is None and actual is not None)
                or (expected is not None and (actual is None or actual.algorithms != (expected,)))
                or (expected == "zstd" and actual is not None and actual.zstd_compression_level != 3)):
            connection.close()
            raise AssertionError("Feature connection negotiated a different compression profile")
        if spec["tls"] == "verified" and connection.tls_info is None:
            connection.close()
            raise AssertionError("Feature connection did not establish its required TLS policy")
        sessions[key] = connection
    return sessions[key]


def feature_verified(task: Task, expected: object, extra: Call | None = None) -> Task:
    """Check literal server values once outside every measurement boundary."""
    try:
        if task.prepare:
            task.prepare(1)
        if task.call() != expected:
            raise AssertionError("Feature result disagrees with its independent value oracle")
        if extra:
            extra()
    except BaseException as error:
        if task.finish:
            try:
                task.finish()
            except BaseException as cleanup:
                error.add_note(f"Feature oracle cleanup also failed: {type(cleanup).__name__}: {cleanup}")
        raise
    if task.finish:
        task.finish()
    return task


def feature_single(cursor: Any, sql: str, args: object) -> object:
    count = cursor.execute(sql, args)
    rows = cursor.fetchall()
    return count, rows, cursor.nextset()


def feature_table(connection: Any) -> None:
    """Use the same 10000 stored rows as the old tuple roundtrip control."""
    with connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE IF NOT EXISTS sqlaero_bench(n INT PRIMARY KEY, s VARCHAR(64), d DOUBLE, b BIT(8), choices SET('a','b'))")
        cursor.execute("SELECT COUNT(*) FROM sqlaero_bench")
        if cursor.fetchone() == (0,):
            cursor.execute("INSERT INTO sqlaero_bench VALUES (%s,%s,%s,%s,%s)",
                           [(i, f"row{i}中", i + 0.125, i % 256, "a,b") for i in range(10000)], many=True)


def feature_target(case: Case, native: Any, sessions: dict[str, Any]) -> Task:
    """Prepare concrete feature work without changing sampling or controls."""
    spec = cast(dict[str, Any], case.value)
    connection = feature_connection(spec, native, sessions)
    recipe = spec["recipe"]
    if recipe == "prepared":
        fresh = spec["mode"] == "first"
        pool: list[Any] = []
        position = 0

        def close_prepared() -> None:
            for cursor in pool:
                cursor.close()
            pool.clear()

        def prepare_handles(n: int) -> None:
            nonlocal position
            close_prepared()
            position = 0
            pool.extend(connection.cursor(prepared=True) for _ in range(n if fresh else 1))
            if not fresh and feature_single(pool[0], case.sql, spec["args"]) != (1, ((7,),), None):
                raise AssertionError("Prepared reuse setup did not return its actual value")

        def execute_prepared() -> object:
            nonlocal position
            cursor = pool[position] if fresh else pool[0]
            if fresh:
                position += 1
            return feature_single(cursor, case.sql, spec["args"])

        return feature_verified(Task(execute_prepared, prepare_handles, finish=close_prepared),
                                (1, ((7,),), None))
    if recipe in {"cursor", "multiset"}:
        feature_table(connection)
        expected_rows = tuple((i, f"row{i}中", i + 0.125, date(2024, 2, 29))
                              for i in range(int(spec["rows"])))
        if recipe == "cursor":
            mode = str(spec["mode"])
            streaming, dictionary = mode.startswith("ss-"), mode in {"dict", "ss-dict"}
            cursor = connection.cursor(dict if dictionary else tuple, streaming=streaming)
            expected: object = (tuple(dict(zip(("n", "s", "d", "dt"), row)) for row in expected_rows)
                                if dictionary else expected_rows)
            return feature_verified(Task(lambda: feature_single(cursor, case.sql, spec["rows"])),
                                    (None if streaming else spec["rows"], expected, None))
        cursor = connection.cursor()

        def two_sets() -> object:
            count = cursor.execute(case.sql, spec["rows"])
            first = cursor.fetchall()
            following = cursor.nextset()
            second = cursor.fetchall()
            return count, first, following, second, cursor.nextset()

        return feature_verified(Task(two_sets), (1, ((10,),), True, expected_rows, None))
    if recipe == "compression":
        cursor = connection.cursor()
        payload = spec["payload"]
        return feature_verified(Task(lambda: feature_single(cursor, case.sql, (payload,))),
                                (1, ((payload,),), None))
    if recipe == "local":
        current: list[Any] = []
        directory: tempfile.TemporaryDirectory[str] | None = None
        source: Path | bytes | None = None
        with connection.cursor() as cursor:
            cursor.execute("CREATE TEMPORARY TABLE sqlaero_feature_local(n INT,s VARCHAR(64))")

        def finish_local() -> None:
            nonlocal directory, source
            try:
                for cursor in current:
                    try:
                        cursor.execute("TRUNCATE sqlaero_feature_local")
                    finally:
                        cursor.close()
                current.clear()
            finally:
                if directory is not None:
                    directory.cleanup()
                directory, source = None, None

        def prepare_local(_n: int) -> None:
            nonlocal directory, source
            finish_local()
            directory = tempfile.TemporaryDirectory(prefix="sqlaero-feature-")
            source = Path(directory.name) / "source.tsv"
            output_file(source).write_bytes(spec["payload"])
            if spec.get("mode") == "bytes":
                source = spec["payload"]
            cursor = connection.cursor()
            cursor.execute("TRUNCATE sqlaero_feature_local")
            current.append(cursor)

        def upload() -> object:
            return current[0].load_local(case.sql, source)

        def local_values() -> object:
            with connection.cursor() as cursor:
                cursor.execute("SELECT n,s FROM sqlaero_feature_local ORDER BY n")
                if cursor.fetchall() != tuple((i, f"value{i}") for i in range(int(spec["rows"]))):
                    raise AssertionError("LOCAL stored values differ from the fixed source file")
            return None

        return feature_verified(Task(upload, prepare_local, finish=finish_local), spec["rows"], local_values)
    if recipe == "call":
        prepared = spec["mode"] == "prepared-ss"
        name = f"sqlaero_feature_call_{os.getpid()}_{connection.connection_id}"
        current: list[Any] = []
        created = False

        def finish_call() -> None:
            nonlocal created
            try:
                for cursor in current:
                    cursor.close()
                current.clear()
            finally:
                if created:
                    with connection.cursor() as cursor:
                        cursor.execute(f"DROP PROCEDURE `{name}`")
                    created = False

        def call_all() -> object:
            cursor = current[0]
            count = cursor.callproc(name, spec["args"], parameter_modes=("IN", "OUT", "INOUT"))
            first = cursor.fetchall()
            next_first = cursor.nextset()
            second = cursor.fetchall()
            next_tail = cursor.nextset()
            tail = cursor.row_count
            end = cursor.nextset()
            outputs = cursor.call_output_params
            return count, first, next_first, second, next_tail, tail, end, (None if outputs is None else dict(outputs))

        expected_call = (None if prepared else 1, ((7,),), True, ((8,),), True, 0, None, {1: 14, 2: 11})

        def prepare_call(_n: int) -> None:
            nonlocal created
            finish_call()
            with connection.cursor() as cursor:
                cursor.execute(f"CREATE PROCEDURE `{name}`" + str(spec["procedure"]))
            created = True
            current.append(connection.cursor(streaming=prepared, prepared=prepared))
            if call_all() != expected_call:
                raise AssertionError("Hot CALL setup disagrees with actual business/output values")

        return feature_verified(Task(call_all, prepare_call, finish=finish_call), expected_call)
    raise ValueError(f"Unknown feature recipe: {recipe}")


def clock_calibration() -> dict[str, object]:
    """Record an empirical boundary allowance, not a universal error bound."""
    spans: list[int] = []
    differences: list[int] = []
    wall_reads: list[int] = []
    for _ in range(2000):
        outer0 = time.perf_counter_ns()
        cpu0 = time.thread_time_ns()
        wall0 = time.perf_counter_ns()
        wall1 = time.perf_counter_ns()
        cpu1 = time.thread_time_ns()
        outer1 = time.perf_counter_ns()
        spans.append((outer1 - outer0) - (wall1 - wall0))
        wall_reads.append(wall1 - wall0)
        differences.append(abs((cpu1 - cpu0) - (wall1 - wall0)))
    resolution = max(time.get_clock_info("perf_counter").resolution,
                     time.get_clock_info("thread_time").resolution)
    # A conservative observed margin plus 10 us slack. It is rechecked against
    # the actual batch boundary, and insufficient evidence is never zero load.
    margin = max(max(spans), max(differences), math.ceil(resolution * 1e9)) + 10000
    wall_reads.sort()
    timer_allowance = wall_reads[math.ceil(len(wall_reads) * 0.999) - 1] * 2 + math.ceil(resolution * 1e9)
    return {"margin_ns": margin, "max_snapshot_ns": max(spans),
            "max_empty_difference_ns": max(differences), "observations": len(spans),
            "resolution_ns": resolution * 1e9,
            "timer_read_allowance_ns": timer_allowance,
            "timer_read_allowance_source": "twice observed p99.9 back-to-back wall reads plus resolution; empirical",
            "nature": "empirical observed allowance plus 10us; not an absolute bound"}


def measure(call: Call, n: int) -> dict[str, object]:
    """Time full calls; keep normal allocation, replacement, GC and cleanup."""
    usage_scope = cast(int, getattr(resource, "RUSAGE_THREAD", resource.RUSAGE_SELF))
    before = resource.getrusage(usage_scope)
    outer0 = time.perf_counter_ns()
    cpu0 = time.thread_time_ns()
    wall0 = time.perf_counter_ns()
    for _ in range(n):
        # Discard each fully formed output immediately, as timeit does for a
        # call expression. Retaining the previous large fetch result while
        # building the next changes the live GC graph and peak memory.
        call()
    wall1 = time.perf_counter_ns()
    cpu1 = time.thread_time_ns()
    outer1 = time.perf_counter_ns()
    after = resource.getrusage(usage_scope)
    return {"n": n, "wall_ns": wall1 - wall0, "cpu_ns": cpu1 - cpu0,
            "wall_start_ns": wall0, "wall_end_ns": wall1,
            "cpu_start_ns": cpu0, "cpu_end_ns": cpu1,
            "snapshot_ns": (outer1 - outer0) - (wall1 - wall0),
            "voluntary_switches": after.ru_nvcsw - before.ru_nvcsw,
            "involuntary_switches": after.ru_nivcsw - before.ru_nivcsw,
            "switch_scope": "thread" if hasattr(resource, "RUSAGE_THREAD") else "process diagnostic"}


def worker(package: str | None, with_legacy: bool, warmup_calls: int = 16) -> None:
    before_import = gil_state()
    native = load_native(package)
    legacy = load_legacy() if with_legacy else None
    collection = {case.id: case for case in catalog()}
    after_import = gil_state()
    if after_import != before_import or (before_import["free_threaded_build"] and before_import["gil_enabled"]):
        raise RuntimeError("Unexpected worker GIL state at startup or import")
    calls: dict[tuple[str, str], Task] = {}
    preparations: dict[tuple[str, str], dict[str, int]] = {}
    sessions: dict[str, Any] = {}
    outputs: dict[str, object] = {}
    warmups: dict[tuple[str, str], dict[str, int]] = {}
    calibration = clock_calibration()
    task_started = False
    ready = {"pid": os.getpid(), "start_unix_ns": time.time_ns(), "python": sys.version, "gc_enabled": gc.isenabled(),
             "before_import": before_import, "after_import": after_import,
             "module": native.__file__, "artifact_sha256": digest(Path(native.__file__)),
             "clock": calibration, "inputs": [case.identity() for case in collection.values()],
             "legacy_sha256": digest(required_path("SQLAERO_BENCHMARK_LEGACY")) if with_legacy else None,
             "warmup_calls": warmup_calls, "warmup_wall_cap_ns": 2_000_000}
    print(json.dumps({"ready": ready}), flush=True)
    for line in sys.stdin:
        request = cast(dict[str, Any], json.loads(line))
        try:
            case_id, role = str(request["case"]), str(request.get("role", "native"))
            key = case_id, role
            cold_observation: dict[str, object] | None = None
            if request.get("cold_first", False):
                if key in calls:
                    raise ValueError("Cold-first observation requires this worker's first request for the case")
                if role == "legacy" or collection[case_id].family not in {"escape", "bind"}:
                    raise ValueError("Cold-first observation supports only native CPU escape/bind cases")
                if task_started or request.get("prepare") or request.get("timing_control"):
                    raise ValueError("Cold-first observation requires a fresh worker and a sample request")
            if key not in calls:
                case = collection[case_id]
                task_started = True
                if request.get("cold_first", False):
                    created: Task | None = None

                    def create_task() -> None:
                        nonlocal created
                        created = target(case, native, None, sessions)

                    creation = measure(create_task, 1)
                    if created is None:
                        raise RuntimeError("Cold task creation returned no task")
                    task = created
                    first_call = measure(task.call, 1)
                    cold_observation = {
                        "purpose": "single cold observation; no statistical performance verdict",
                        "scope": "fresh worker, after imports/factory, before correctness/warmup",
                        "imports_included": False, "input_factory_included": False,
                        "task_creation": creation, "first_full_call": first_call,
                    }
                else:
                    task = target(case, native, legacy if role == "legacy" else None, sessions)
                if task.prepare:
                    task.prepare(1)
                actual = task.call()
                outputs["/".join(key)] = fingerprint(actual)
                if case.family == "escape" and role != "legacy":
                    expected = native._bind_sql("SELECT %s", (case.value,), itemize=True,
                                                 no_backslash=case.no_backslash)[0][8:]
                    if cast(Any, actual).to_bytes() != expected:
                        raise AssertionError("Measurement and production binding disagree")
                del actual
                if task.finish:
                    task.finish()
                # A cap of one fixes equal allocation work on both sides,
                # avoiding speed-dependent warmup histories before timed GC.
                # The existing 2ms wall cap and actual cost remain recorded.
                start, count = time.perf_counter_ns(), 0
                while count < warmup_calls and time.perf_counter_ns() - start < 2_000_000:
                    if task.prepare:
                        task.prepare(1)
                    task.call()
                    if task.finish:
                        task.finish()
                    count += 1
                warmups[key] = {"calls": count, "max_calls": warmup_calls,
                                "elapsed_ns": time.perf_counter_ns() - start}
                calls[key] = task
            task = calls[key]
            if request.get("timing_control"):
                n = int(request["n"])
                if task.prepare is None or collection[case_id].family != "fetch":
                    raise ValueError("Matched-work timing control requires a consumptive fetch task")
                task.prepare(2 * n)
                outer_start = time.perf_counter_ns()
                first = measure(task.call, n)
                second = measure(task.call, n)
                outer_wall = time.perf_counter_ns() - outer_start
                if task.finish:
                    task.finish()
                for inner in (first, second):
                    inner.update(clock=calibration, cpu_quality=True)
                print(json.dumps({"outer_wall_ns": outer_wall, "samples": [first, second]}), flush=True)
                continue
            if request.get("prepare"):
                if task.prepare and bool(request.get("each_role")) == task.prepare_each_role:
                    preparation_start = time.perf_counter_ns()
                    task.prepare(int(request["n"]))
                    preparations[key] = {"n": int(request["n"]),
                        "elapsed_ns": time.perf_counter_ns() - preparation_start,
                        "process_maxrss": resource.getrusage(resource.RUSAGE_SELF).ru_maxrss}
                print(json.dumps({"prepared": request["n"], "pid": os.getpid()}), flush=True)
                continue
            batch_case = collection[case_id]
            pooled = batch_case.family == "pool" or case_id.endswith(("/pool-select", "/pool-contended"))
            before = pool_snapshot(sessions[case_id]) if pooled else None
            result = measure(task.call, int(request["n"]))
            if before is not None:
                check_pool_batch(result, case_id.rsplit("/", 1)[1], int(request["n"]),
                                 before, pool_snapshot(sessions[case_id]))
            if task.finish:
                cleanup_start = time.perf_counter_ns()
                task.finish()
                result["untimed_cleanup_ns"] = time.perf_counter_ns() - cleanup_start
            result.update({"pid": os.getpid(), "case": case_id, "role": role,
                           "output": outputs["/".join(key)], "clock": calibration})
            result["untimed_preparation"] = preparations.get(key)
            result["warmup"] = warmups[key]
            result["cpu_quality"] = uses_cpu_quality(batch_case)
            result["after_work"] = gil_state()
            if result["after_work"] != after_import:
                raise RuntimeError("Worker GIL state changed during work")
            if cold_observation is not None:
                result["cold_first"] = cold_observation
            print(json.dumps(result), flush=True)
        except BaseException as error:
            print(json.dumps({"error": type(error).__name__, "message": str(error),
                              "case": request.get("case"), "role": request.get("role")}), flush=True)
    for connection in sessions.values():
        connection.close()


class Worker:
    def __init__(self, package: str | None, legacy: bool, log: TextIO,
                 *, warmup_calls: int = 16) -> None:
        command = [sys.executable, str(Path(__file__).resolve()), "worker",
                   "--warmup-calls", str(warmup_calls)]
        if package:
            command.extend(["--package", package])
        if legacy:
            command.append("--legacy")
        self.process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                        stderr=log, text=True, bufsize=1)
        self.ready = self.read()

    def read(self) -> dict[str, Any]:
        assert self.process.stdout is not None
        line = self.process.stdout.readline()
        if not line:
            raise RuntimeError(f"Worker {self.process.pid} ended: {self.process.poll()}")
        result = cast(dict[str, Any], json.loads(line))
        if "error" in result:
            raise RuntimeError(f"Worker call failed: {result}")
        return result

    def sample(self, case_id: str, n: int, role: str, *, cold_first: bool = False) -> dict[str, Any]:
        assert self.process.stdin is not None
        request: dict[str, object] = {"case": case_id, "n": n, "role": role}
        if cold_first:
            request["cold_first"] = True
        self.process.stdin.write(json.dumps(request) + "\n")
        self.process.stdin.flush()
        return self.read()

    def prepare(self, case_id: str, n: int, role: str, *, each_role: bool = False) -> None:
        assert self.process.stdin is not None
        self.process.stdin.write(json.dumps({"case": case_id, "n": n, "role": role,
                                            "prepare": True, "each_role": each_role}) + "\n")
        self.process.stdin.flush()
        self.read()

    def timing_control(self, case_id: str, n: int, role: str) -> dict[str, Any]:
        assert self.process.stdin is not None
        self.process.stdin.write(json.dumps({"case": case_id, "n": n, "role": role,
                                            "timing_control": True}) + "\n")
        self.process.stdin.flush()
        return self.read()

    def close(self) -> None:
        if self.process.stdin is not None:
            self.process.stdin.close()
        try:
            self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.process.terminate()
            self.process.wait(timeout=5)


def calibrated_sample(worker: Worker, case: Case, n: int, role: str) -> dict[str, Any]:
    worker.prepare(case.id, n, role, each_role=case.family == "connect")
    return worker.sample(case.id, n, role)


def control(worker: Worker, case: Case, n: int, role: str) -> dict[str, object]:
    """Check normalized short/long timings in both length orders, untuned by speed."""
    samples: list[dict[str, Any]] = []
    ratios: list[float] = []
    if case.family == "fetch":
        # Each Cursor can be consumed only once. Varying the batch also varies
        # the live result graph and cache working set. Compare nested timings
        # of the *same* 2n full calls instead of treating that real work as
        # clock error. Allocation, destruction and timed GC remain included.
        observations = [worker.timing_control(case.id, n, role) for _ in range(2)]
        for observation in observations:
            inner = cast(list[dict[str, Any]], observation["samples"])
            samples.extend(inner)
            ratios.append(int(observation["outer_wall_ns"]) / sum(int(item["wall_ns"]) for item in inner))
        normalized_ratio = statistics.median(ratios)
        reasons = [quality(sample, 1_000_000) for sample in samples]
        return {"role": role, "kind": "nested_same_complete_work", "samples": samples,
                "observations": observations, "normalized_ratio": normalized_ratio,
                "quality_reasons": reasons,
                "passed": not any(reasons) and abs(normalized_ratio - 1) <= 0.05}
    for order in ((1, 2), (2, 1), (1, 2), (2, 1)):
        pair: dict[int, dict[str, Any]] = {}
        for multiple in order:
            pair[multiple] = calibrated_sample(worker, case, n * multiple, role)
        samples.extend(pair.values())
        short, long = pair[1], pair[2]
        ratios.append((int(long["wall_ns"]) / (2 * n)) / (int(short["wall_ns"]) / n))
    normalized_ratio = statistics.median(ratios)
    reasons = [quality(sample, 1_000_000) for sample in samples]
    return {"role": role, "samples": samples, "normalized_ratio": normalized_ratio,
            "quality_reasons": reasons, "passed": not any(reasons) and abs(normalized_ratio - 1) <= 0.05}
def quality(sample: dict[str, Any], minimum_ns: int) -> str | None:
    wall, cpu = int(sample["wall_ns"]), int(sample["cpu_ns"])
    margin = int(sample["clock"]["margin_ns"])
    if wall <= 0 or cpu < 0:
        raise RuntimeError("Invalid mandatory timer counter")
    if not sample["cpu_quality"]:
        return None
    if wall < minimum_ns:
        return "short_batch"
    if int(sample["clock"]["timer_read_allowance_ns"]) / wall > 0.01:
        return "wall_timer_allowance_above_one_percent"
    if int(sample["snapshot_ns"]) > margin:
        return "snapshot_outside_calibration"
    if cpu - wall > margin:
        return "negative_difference_outside_calibration"
    if (wall - cpu + margin) / wall > 0.1:
        return "off_cpu_proxy"
    return None


def append(path: Path, value: object) -> None:
    with output_file(path).open("a") as stream:
        stream.write(json.dumps(value, sort_keys=True) + "\n")


def package_identity(package: str | None) -> dict[str, object]:
    folder = Path(package).resolve() / "sqlaero" if package else ROOT / "python/sqlaero"
    artifacts = sorted(path for path in folder.iterdir() if path.name.startswith('_sqlaero')
                       and path.name.endswith(tuple(EXTENSION_SUFFIXES)))
    if len(artifacts) != 1:
        raise RuntimeError(f"Expected exactly one native artifact in {folder}")
    return {"package": str(folder), "artifact": str(artifacts[0]),
            "sha256": digest(artifacts[0]),
            "python_files": {str(path.relative_to(folder)): digest(path)
                             for path in sorted(folder.glob("*.py"))}}


def comparison_semantics(
    case: dict[str, object], reference: dict[str, object], candidate: dict[str, object],
    specified: dict[str, Any], reference_native: str, candidate_native: str,
) -> str:
    """Validate exact outputs; known policy changes never permit arbitrary mismatches.

    These fingerprints freeze measurement identity, not semantic correctness.
    Each entry must separately cite its approved requirement and independent
    functional evidence. Performance/statistical gates remain unchanged.
    """
    if reference == candidate:
        return "IDENTICAL_OUTPUT"
    raw: object = specified.get(str(case["id"]))
    if not isinstance(raw, dict):
        raise RuntimeError(f"Reference and candidate outputs differ without an exact validated policy contract: {case['id']}")
    item = cast(dict[str, Any], raw)
    if (item.get("input_identity") != case
            or item.get("reference_native_sha256") != reference_native
            or item.get("candidate_native_sha256") != candidate_native
            or item.get("reference_output") != reference
            or item.get("candidate_output") != candidate
            or not isinstance(item.get("requirement_refs"), list)
            or not item["requirement_refs"]
            or not all(type(value) is str and value for value in cast(list[object], item["requirement_refs"]))
            or not isinstance(item.get("functional_evidence"), list)
            or not item["functional_evidence"]
            or not all(type(value) is str and value for value in cast(list[object], item["functional_evidence"]))):
        raise RuntimeError(f"Reference and candidate outputs differ without an exact validated policy contract: {case['id']}")
    return "SPECIFIED_OUTPUT_CHANGE"


def collect(args: argparse.Namespace) -> None:
    selected = [case for case in catalog() if case.id in args.case or
                any(case.id.startswith(prefix) for prefix in args.prefix)]
    if args.legacy:
        selected = [case for case in selected if case.family == "escape" and not case.no_backslash]
    missing = set(args.case) - {case.id for case in selected}
    if missing:
        raise ValueError(f"Unknown or inapplicable case IDs: {sorted(missing)}")
    if not selected:
        raise ValueError("No applicable cases selected")
    directory = output_directory(args.output)
    directory.mkdir(parents=True, exist_ok=True)
    parameters: dict[str, int] = {}
    output_contracts: dict[str, Any] = {}
    if args.config:
        config = cast(dict[str, Any], json.loads(Path(args.config).read_text()))
        parameters = {str(key): int(value) for key, value in config["calls"].items()}
        raw_contracts: object = config.get("specified_output_changes", {})
        if not isinstance(raw_contracts, dict):
            raise ValueError("specified_output_changes must be a per-case mapping")
        output_contracts = cast(dict[str, Any], raw_contracts)
        if "warmup_calls" in config and config["warmup_calls"] != args.warmup_calls:
            raise ValueError("Warmup call cap differs from the frozen configuration")
    started = time.perf_counter_ns()
    deadline = started + int(args.seconds * 1e9)
    role_a = "legacy" if args.legacy else "native"
    records_path = output_file(directory / "groups.jsonl")
    existing: set[tuple[int, str, str]] = set()
    contract = {"runner_sha256": digest(Path(__file__)), "phase": args.command,
                "python": sys.version, "machine": platform.machine(),
                "A": {"legacy_sha256": digest(required_path("SQLAERO_BENCHMARK_LEGACY"))} if args.legacy else package_identity(args.reference),
                "B": package_identity(args.candidate), "cycles": args.cycles,
                "minimum_ms": args.minimum_ms, "target_ms": args.target_ms,
                "warmup_calls": args.warmup_calls, "warmup_wall_cap_ns": 2_000_000,
                "config_sha256": digest(Path(args.config)) if args.config else None,
                "specified_output_changes": output_contracts,
                "cases": [case.identity() for case in selected]}
    contract_path = output_file(directory / "contract.json")
    if contract_path.exists() and json.loads(contract_path.read_text()) != contract:
        raise ValueError("Collection identity changed; preserve this run and use a new data directory")
    contract_path.write_text(json.dumps(contract, indent=2))
    if records_path.exists():
        slots: dict[tuple[int, str, str], set[str]] = {}
        for line in records_path.read_text().splitlines():
            row = json.loads(line)
            if row["run_sha256"] != contract["runner_sha256"]:
                raise ValueError("Runner identity differs from saved groups")
            key = int(row["cycle"]), str(row["case"]), str(row["cycle_key"])
            slots.setdefault(key, set()).add(str(row["order"]))
        for (cycle, case_id, _), orders in slots.items():
            if orders == {"AB", "BA"}:
                existing.update((cycle, case_id, order) for order in orders)
        # A partial real process cycle remains raw evidence. It is not joined
        # to a different PID; repeat its complete two-order cluster instead.
        if args.command == "calibrate" and output_file(directory / "config.json").exists():
            saved = json.loads((directory / "config.json").read_text())
            parameters.update({str(key): int(value) for key, value in saved["calls"].items()})
    metadata = {"runner_sha256": digest(Path(__file__)), "phase": args.command,
                "python": sys.version, "platform": platform.platform(), "machine": platform.machine(),
                "start_unix_ns": time.time_ns(), "seconds": args.seconds, "cycles": args.cycles,
                "warmup_calls": args.warmup_calls, "warmup_wall_cap_ns": 2_000_000,
                "reference_package": args.reference, "candidate_package": args.candidate,
                "legacy": args.legacy, "cases": [case.identity() for case in selected],
                "boundary": "full production visitor to Rust owner; bind probe includes Python diagnostic copies; JSON cases record their three distinct boundaries",
                "gc": "enabled; normal timed GC retained", "bootstrap_seed": 20261026}
    append(directory / "invocations.jsonl", metadata)
    rejections: Counter[str] = Counter()
    isolated: set[str] = set()
    completed = 0
    with output_file(directory / "workers.log").open("a") as log:
        for cycle in range(args.cycles):
            needed = [case for case in selected if any((cycle, case.id, order) not in existing
                                                       for order in ("AB", "BA"))]
            if not needed:
                continue
            a: Worker | None = None
            b: Worker | None = None
            try:
                # Balance actual process/module load order across true cycles.
                if cycle % 2 == 0 or args.legacy:
                    a = Worker(args.reference, args.legacy, log, warmup_calls=args.warmup_calls)
                    b = a if args.legacy else Worker(args.candidate, False, log, warmup_calls=args.warmup_calls)
                else:
                    b = Worker(args.candidate, False, log, warmup_calls=args.warmup_calls)
                    a = Worker(args.reference, False, log, warmup_calls=args.warmup_calls)
                append(directory / "processes.jsonl", {"cycle": cycle, "A": a.ready, "B": b.ready})
                actual_a = a.ready["ready"]["legacy_sha256"] if args.legacy else a.ready["ready"]["artifact_sha256"]
                expected_a = cast(dict[str, Any], contract["A"])
                expected_b = cast(dict[str, Any], contract["B"])
                if actual_a != expected_a["legacy_sha256" if args.legacy else "sha256"] or b.ready["ready"]["artifact_sha256"] != expected_b["sha256"]:
                    raise RuntimeError("Actually loaded artifact differs from the frozen contract")
                if any(current.ready["ready"]["warmup_calls"] != args.warmup_calls for current in (a, b)):
                    raise RuntimeError("Worker warmup call cap differs from the frozen contract")
                cycle_key = f"{cycle}/{a.process.pid}/{b.process.pid}/{a.ready['ready']['start_unix_ns']}"
                for case in needed:
                    if case.id in isolated:
                        continue
                    # Finish first-call checks/warmup before an adjacent pair.
                    # Counterbalance first-use/database creation as well as
                    # complete-block edge positions across true cycles.
                    orders = ("AB", "BA") if cycle % 2 == 0 else ("BA", "AB")
                    checked: dict[str, dict[str, Any]] = {}
                    for role in orders[0]:
                        checked[role] = (a if role == "A" else b).sample(
                            case.id, 0, role_a if role == "A" else "native")
                    checked_a, checked_b = checked["A"], checked["B"]
                    semantics = ("LEGACY_DISTINCT_BOUNDARIES" if args.legacy else comparison_semantics(
                        case.identity(), checked_a["output"], checked_b["output"], output_contracts,
                        str(actual_a), str(expected_b["sha256"])))
                    if case.id not in parameters:
                        if args.command == "run":
                            raise ValueError(f"Formal calls not frozen for {case.id}")
                        n = 1
                        probes: list[dict[str, Any]] = []
                        for _ in range(6):
                            sa = calibrated_sample(a, case, n, role_a)
                            sb = calibrated_sample(b, case, n, "native")
                            probes.extend((sa, sb))
                            fastest = min(int(sa["wall_ns"]), int(sb["wall_ns"]))
                            if not uses_cpu_quality(case) or fastest >= args.target_ms * 1e6 or n >= 10_000_000:
                                break
                            n = min(10_000_000, max(n + 1, math.ceil(n * args.target_ms * 1e6 / max(fastest, 1))))
                        parameters[case.id] = n
                        append(directory / "calibration.jsonl", {"case": case.id, "n": n, "probes": probes})
                        output_file(directory / "config.json").write_text(json.dumps({"calls": parameters,
                            "cycles": args.cycles, "target_ms": args.target_ms,
                            "warmup_calls": args.warmup_calls,
                            "minimum_ms": args.minimum_ms, "runner_sha256": metadata["runner_sha256"],
                            "specified_output_changes": output_contracts,
                            "cases": metadata["cases"]}, indent=2))
                    n = parameters[case.id]
                    if args.command == "calibrate" and cycle == 0 and uses_cpu_quality(case):
                        # A supplied call count can be reused, but its control
                        # evidence cannot be reused for a new native artifact.
                        controls = [control(a, case, n, role_a), control(b, case, n, "native")]
                        append(directory / "controls.jsonl", {"case": case.id, "n": n, "controls": controls})
                        if not all(item["passed"] for item in controls):
                            isolated.add(case.id)
                            continue
                    for order in orders:
                        key = cycle, case.id, order
                        if key in existing:
                            continue
                        consecutive = 0
                        while key not in existing:
                            if time.perf_counter_ns() >= deadline:
                                raise TimeoutError("Collection wall budget reached; complete groups saved")
                            # Balance real preparation recency as well as
                            # measurement position, especially for fetch pools.
                            for role in order:
                                (a if role == "A" else b).prepare(
                                    case.id, n, role_a if role == "A" else "native")
                            pair_start = time.perf_counter_ns()
                            samples: dict[str, dict[str, Any]] = {}
                            for role in order:
                                current = a if role == "A" else b
                                current.prepare(case.id, n, role_a if role == "A" else "native", each_role=True)
                                samples[role] = current.sample(
                                    case.id, n, role_a if role == "A" else "native")
                            span = time.perf_counter_ns() - pair_start
                            reasons = {role: quality(sample, int(args.minimum_ms * 1e6))
                                       for role, sample in samples.items()}
                            reason = next((str(item) for item in reasons.values() if item), None)
                            if span > (250_000_000 if samples["A"]["cpu_quality"] else 21_000_000_000):
                                reason = "group_span"
                            group = {"cycle": cycle, "case": case.id, "order": order,
                                     "comparison_semantics": semantics,
                                     "cycle_key": cycle_key,
                                     "samples": samples, "span_ns": span, "reasons": reasons,
                                     "run_sha256": metadata["runner_sha256"]}
                            if reason is None:
                                append(records_path, group)
                                existing.add(key)
                                completed += 1
                                consecutive = 0
                            else:
                                rejections[reason] += 1
                                append(directory / "rejected.jsonl", {**group, "reason": reason})
                                consecutive += 1
                                if consecutive >= 10:
                                    isolated.add(case.id)
                                    append(directory / "isolated.jsonl", {"case": case.id,
                                        "reason": reason, "scope": "current scene/configuration",
                                        "consecutive": consecutive})
                                    break
                                time.sleep(1)
                        if case.id in isolated:
                            break
                    output_file(directory / "checkpoint.json").write_text(json.dumps({
                        "complete_groups": len(existing), "last": [cycle, case.id],
                        "rejections": dict(rejections), "elapsed_ns": time.perf_counter_ns() - started}, indent=2))
                print(json.dumps({"cycle_complete": cycle, "new_groups": completed}), flush=True)
            finally:
                if b is not None and b is not a:
                    b.close()
                if a is not None:
                    a.close()
    config_output = {"calls": parameters, "cycles": args.cycles,
                     "specified_output_changes": output_contracts,
                     "warmup_calls": args.warmup_calls,
                     "target_ms": args.target_ms, "minimum_ms": args.minimum_ms,
                     "runner_sha256": metadata["runner_sha256"], "cases": metadata["cases"]}
    output_file(directory / "config.json").write_text(json.dumps(config_output, indent=2))
    print(json.dumps({"complete": not isolated, "groups": len(existing), "elapsed_ns": time.perf_counter_ns() - started,
                      "rejections": dict(rejections), "isolated": sorted(isolated)}), flush=True)


def summarize(directory: Path) -> None:
    """Resample whole real cycles, retaining both within-cycle order slots."""
    directory = output_directory(directory)
    np: Any = importlib.import_module("numpy")
    rows = [cast(dict[str, Any], json.loads(line))
            for line in (directory / "groups.jsonl").read_text().splitlines()]
    by_case: dict[str, list[dict[str, Any]]] = {}
    for row in rows:
        by_case.setdefault(str(row["case"]), []).append(row)
    report: list[dict[str, object]] = []
    for case_id, groups in by_case.items():
        clusters: dict[str, dict[str, float]] = {}
        a_values: list[float] = []
        b_values: list[float] = []
        for group in groups:
            a, b = group["samples"]["A"], group["samples"]["B"]
            av, bv = float(a["wall_ns"]) / int(a["n"]), float(b["wall_ns"]) / int(b["n"])
            clusters.setdefault(str(group["cycle_key"]), {})[str(group["order"])] = av / bv
        complete = [cluster for cluster in clusters.values() if set(cluster) == {"AB", "BA"}]
        complete_keys = {key for key, cluster in clusters.items() if set(cluster) == {"AB", "BA"}}
        for group in groups:
            if str(group["cycle_key"]) in complete_keys:
                a, b = group["samples"]["A"], group["samples"]["B"]
                a_values.append(float(a["wall_ns"]) / int(a["n"]))
                b_values.append(float(b["wall_ns"]) / int(b["n"]))
        if not complete:
            report.append({"case": case_id, "groups": len(groups), "cycles": 0,
                           "performance": "INCOMPLETE_PROCESS_CLUSTER"})
            continue
        matrix = np.asarray([[cluster["AB"], cluster["BA"]] for cluster in complete])
        ratios = matrix.reshape(-1)
        interval: list[float] | None = None
        if len(complete) >= 2:
            rng = np.random.default_rng(20261026)
            indices = rng.integers(0, len(complete), size=(20000, len(complete)))
            draws = np.median(matrix[indices].reshape(20000, -1), axis=1)
            interval = [float(item) for item in np.percentile(draws, [2.5, 97.5])]
        report.append({"case": case_id, "cycles": len(complete), "groups": len(groups),
                       "ratio_median": float(np.median(ratios)) if len(ratios) else None,
                       "ratio_ci95": interval,
                       "ratio_range": [float(np.min(ratios)), float(np.max(ratios))] if len(ratios) else None,
                       "reference_median_ns": statistics.median(a_values),
                       "candidate_median_ns": statistics.median(b_values),
                       "reference_mean_ns": statistics.mean(a_values),
                       "candidate_mean_ns": statistics.mean(b_values),
                       "quality": "VALID_GROUPS_ONLY", "performance": "NOT_AUTOMATICALLY_ACCEPTED"})
    output_file(directory / "summary.json").write_text(json.dumps({"numpy": np.__version__, "seed": 20261026,
        "resamples": 20000, "cluster": "real process cycle, preserving AB and BA", "cases": report}, indent=2))
    print(json.dumps({"summarized": len(report), "path": str(directory / "summary.json")}))


def smoke(directory: Path, seconds: float) -> None:
    """Record five fixed wall batches for eight existing tasks, without filtering.

    CI uses this diagnostic only. It does not claim statistical stability or
    replace formal macOS paired measurements and their quality contract.
    """
    directory = output_directory(directory)
    native = importlib.import_module('sqlaero._sqlaero')
    native_file = native.__file__
    if native_file is None:
        raise RuntimeError('The installed native extension has no file identity')
    fixed = {
        'escape/int/same/list/N1000': 200,
        'escape/str/same/list/N1000': 200,
        'bind/positions/list/N1000': 100,
        'bind/insert/rows/N1000': 100,
        'decode-json/ascii-small': 1000,
        'execute/84/tcp/select/R100C3': 5,
        'fetch/84/json/fetchall/R100': 10,
        'fetch/84/mixed/fetchall/R100': 10,
    }
    collection = {case.id: case for case in cases(typed=False)}
    sessions: dict[str, Any] = {}
    results: list[dict[str, object]] = []
    started = time.monotonic()
    try:
        for case_id, count in fixed.items():
            case = collection[case_id]
            if case.family == 'fetch':
                case = replace(case, value={**cast(dict[str, Any], case.value), 'transport': 'tcp'})
            task = target(case, native, None, sessions)
            try:
                if task.prepare:
                    task.prepare(1)
                checked = fingerprint(task.call())
                if task.finish:
                    task.finish()
                batches: list[int] = []
                for _ in range(5):
                    if time.monotonic() - started >= seconds:
                        raise TimeoutError('the fixed CI smoke command exhausted its wall budget')
                    if task.prepare:
                        task.prepare(count)
                    before = time.perf_counter_ns()
                    for _ in range(count):
                        task.call()
                    batches.append(time.perf_counter_ns() - before)
                    if task.finish:
                        task.finish()
                results.append({'case': case_id, 'calls_per_batch': count,
                                'wall_ns': batches, 'output': checked})
            finally:
                if task.finish:
                    task.finish()
    finally:
        for connection in sessions.values():
            connection.close()
    directory.mkdir(parents=True, exist_ok=True)
    output = {'purpose': 'diagnostic only; no formal performance verdict',
              'python': sys.version, 'platform': platform.platform(), 'machine': platform.machine(),
              'native': native_file, 'native_sha256': digest(Path(native_file)),
              'elapsed_seconds': time.monotonic() - started, 'cases': results}
    output_file(directory / 'performance-smoke.json').write_text(json.dumps(output, indent=2) + '\n', encoding='utf-8')
    print(json.dumps(output))


def gil_state() -> dict[str, object]:
    """Read the build flag and actual runtime state without forcing either."""
    free_threaded = bool(int(sysconfig.get_config_var('Py_GIL_DISABLED') or 0))
    enabled = cast(Callable[[], bool], getattr(sys, '_is_gil_enabled'))
    return {'free_threaded_build': free_threaded,
            'gil_enabled': enabled()}


def parallel_trial(case: Case, native: Any, threads: int, calls: int, python_work: int,
                   warmup_calls: int, deadline: float, *,
                   thread_cases: list[Case] | None = None) -> dict[str, Any]:
    """Observe one fixed batch with private tasks and untimed preparation/close."""
    if thread_cases is not None and len(thread_cases) != threads:
        raise ValueError('Independent inputs require exactly one case per thread')
    samples: list[dict[str, Any]] = [{} for _ in range(threads)]
    errors: list[list[dict[str, object]]] = [[] for _ in range(threads)]
    bounds: dict[str, int] = {}
    release_cleanup = threading.Event()
    pool_snapshots: list[dict[str, int | float]] = []
    shared = None
    contended = case.family == "pool-contention"
    if contended or (case.family == "concurrent" and case.id.endswith("/pool-select")):
        size = max(1, threads // 2) if contended else threads
        shared = wave_pool(cast(dict[str, Any], case.value), native, size)

    def snapshot() -> None:
        if shared is not None:
            pool_snapshots.append(pool_snapshot(shared))

    def remaining() -> float:
        return max(0.0, deadline - time.monotonic())

    def start() -> None:
        expected = samples[0]['output_before']
        if any(sample['output_before'] != expected for sample in samples):
            raise AssertionError('Independent threads produced different outputs before timing')
        snapshot()
        bounds['process_cpu_start_ns'] = time.process_time_ns()
        bounds['wall_start_ns'] = time.perf_counter_ns()

    def stop() -> None:
        bounds['wall_end_ns'] = time.perf_counter_ns()
        bounds['process_cpu_end_ns'] = time.process_time_ns()
        snapshot()
        bounds['process_maxrss_raw'] = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss

    ready = threading.Barrier(threads + 1, action=start)
    done = threading.Barrier(threads + 1, action=stop)

    def run(index: int) -> None:
        current_case = case if thread_cases is None else thread_cases[index]
        sessions: dict[str, Any] = {}
        task: Task | None = None
        sample = samples[index]
        sample.update(index=index, ident=threading.get_ident(), input_root_id=id(current_case.value))
        try:
            task = (pooled_task(shared, "pool-select") if shared is not None
                    else target(current_case, native, None, sessions))

            def checked(current: Task) -> dict[str, object]:
                if current.prepare:
                    current.prepare(1)
                actual = current.call()
                checked_output = fingerprint(actual)
                if current_case.family == 'escape':
                    expected = native._bind_sql('SELECT %s', (current_case.value,), itemize=True,
                                                no_backslash=current_case.no_backslash)[0][8:]
                    if cast(Any, actual).to_bytes() != expected:
                        raise AssertionError('Measurement and production binding disagree')
                del actual
                if current.finish:
                    current.finish()
                return checked_output

            sample['output_before'] = checked(task)
            warmup_start = time.perf_counter_ns()
            for _ in range(warmup_calls):
                if task.prepare:
                    task.prepare(1)
                task.call()
                if task.finish:
                    task.finish()
            sample['warmup'] = {'calls': warmup_calls,
                                'elapsed_ns': time.perf_counter_ns() - warmup_start}
            if task.prepare:
                task.prepare(calls)
            private_before = pool_snapshot(sessions[case.id]) if case.family == "pool" else None
            latencies: list[int] = []
            ready.wait(timeout=remaining())
            cpu0 = time.thread_time_ns()
            wall0 = time.perf_counter_ns()
            checksum = 0
            if python_work:
                for _ in range(calls):
                    checksum = 0
                    for number in range(python_work):
                        checksum += number
                    task.call()
            elif contended:
                for _ in range(calls):
                    started = time.perf_counter_ns()
                    task.call()
                    latencies.append(time.perf_counter_ns() - started)
            else:
                for _ in range(calls):
                    task.call()
            wall1 = time.perf_counter_ns()
            cpu1 = time.thread_time_ns()
            sample.update(calls=calls, wall_start_ns=wall0, wall_end_ns=wall1,
                          wall_ns=wall1 - wall0, cpu_ns=cpu1 - cpu0,
                          mean_call_wall_ns=(wall1 - wall0) / calls,
                          python_work_checksum=checksum)
            done.wait(timeout=remaining())
            if latencies:
                sample["latencies_ns"] = latencies
            if private_before is not None:
                check_pool_batch(sample, case.id.rsplit("/", 1)[1], calls,
                                 private_before, pool_snapshot(sessions[case.id]))
            if not release_cleanup.wait(timeout=remaining()):
                raise TimeoutError('Parallel cleanup release timed out')
            if task.finish:
                task.finish()
            sample['output_after'] = checked(task)
            if sample['output_after'] != sample['output_before']:
                raise AssertionError('Output changed between the pre- and post-batch checks')
        except BaseException as error:
            errors[index].append({'phase': 'work', 'type': type(error).__name__,
                                  'message': str(error)})
            ready.abort()
            done.abort()
            release_cleanup.set()
        finally:
            if task is not None and task.finish:
                try:
                    task.finish()
                except BaseException as error:
                    errors[index].append({'phase': 'finish', 'type': type(error).__name__,
                                          'message': str(error)})
            for connection in sessions.values():
                try:
                    connection.close()
                except BaseException as error:
                    errors[index].append({'phase': 'close', 'type': type(error).__name__,
                                          'message': str(error)})

    workers = [threading.Thread(target=run, args=(index,), daemon=True,
                                name=f'sqlaero-parallel-{index}') for index in range(threads)]
    main_errors: list[dict[str, object]] = []
    try:
        for worker_thread in workers:
            worker_thread.start()
        ready.wait(timeout=remaining())
        done.wait(timeout=remaining())
    except BaseException as error:
        main_errors.append({'phase': 'barrier', 'type': type(error).__name__,
                            'message': str(error) or 'Parallel preparation/work barrier aborted'})
    finally:
        if main_errors:
            ready.abort()
            done.abort()
        release_cleanup.set()
        for worker_thread in workers:
            if worker_thread.ident is not None:
                worker_thread.join(timeout=remaining())
    alive = [index for index, worker_thread in enumerate(workers) if worker_thread.is_alive()]
    if alive:
        main_errors.append({'phase': 'join', 'type': 'TimeoutError',
                            'message': f'In-flight workers did not stop before the deadline: {alive}'})
    all_errors = [*main_errors, *(error for index, items in enumerate(errors)
                                if index not in alive for error in items)]
    result: dict[str, Any] = {
        **bounds, 'complete': not all_errors and not alive, 'errors': all_errors,
        'alive_workers': alive, 'workers': [sample for index, sample in enumerate(samples)
                                          if index not in alive],
        'requested_total_calls': threads * calls,
        'rss_scope': 'cumulative process high-water since process start, including untimed preparation; not a trial peak',
        'process_maxrss_unit': 'bytes' if sys.platform == 'darwin' else 'KiB',
    }
    if shared is not None:
        shared.close()
        if len(pool_snapshots) == 2:
            before, after = pool_snapshots
            try:
                check_pool_batch(result, "pool-select", threads * calls, before, after)
            except AssertionError as error:
                result["complete"] = False
                all_errors.append({"phase": "pool_stats", "type": type(error).__name__, "message": str(error)})
    if 'wall_end_ns' in bounds:
        wall = bounds['wall_end_ns'] - bounds['wall_start_ns']
        cpu = bounds['process_cpu_end_ns'] - bounds['process_cpu_start_ns']
        result.update(total_calls=threads * calls, wall_ns=wall, process_cpu_ns=cpu,
                      throughput_calls_per_second=threads * calls * 1e9 / wall,
                      process_cpu_per_wall=cpu / wall,
                      mean_call_wall_ns=sum(sample['wall_ns'] for sample in samples) / (threads * calls))
    return result


def parallel(args: argparse.Namespace) -> None:
    """Record every fixed-work parallel cycle without quality filtering."""
    if len(args.case) != 1 or args.prefix:
        raise ValueError('Parallel requires exactly one existing --case and no --prefix')
    if args.legacy or args.reference or args.candidate or args.config:
        raise ValueError('Parallel uses one --package; legacy, reference, candidate and config are inapplicable')
    if type(args.threads) is not int or args.threads not in (1, 2, 4, 8):
        raise ValueError('Parallel requires --threads=1, 2, 4 or 8')
    if (type(args.calls) is not int or args.calls <= 0 or type(args.cycles) is not int
            or args.cycles <= 0 or type(args.python_work) is not int or args.python_work < 0
            or not math.isfinite(args.seconds) or args.seconds <= 0):
        raise ValueError('Positive calls/cycles/budget and nonnegative integer python-work are required')
    before_import = gil_state()
    if before_import['free_threaded_build'] and before_import['gil_enabled']:
        raise RuntimeError('Free-threaded parallel measurement requires the GIL disabled before import')
    collection = {case.id: case for case in catalog()}
    if args.case[0] not in collection:
        raise ValueError(f'Unknown case ID: {args.case[0]}')
    case = collection[args.case[0]]
    if case.family not in {'escape', 'bind', 'fetch', 'batch', 'roundtrip', *WAVE_FAMILIES, *JSON_BOUNDARIES}:
        raise ValueError(f'Parallel does not support task family {case.family}')
    thread_cases: list[Case] | None = None
    if args.independent_inputs:
        thread_cases = [case]
        expected_case = case.identity()
        for _ in range(args.threads - 1):
            current = next(item for item in catalog() if item.id == case.id)
            if current.identity() != expected_case:
                raise ValueError('Independent factory inputs differ from the selected case')
            thread_cases.append(current)
        if len({id(current.value) for current in thread_cases}) != args.threads:
            raise ValueError('This factory case does not provide distinct independent input roots')
    if not gc.isenabled():
        raise RuntimeError('Parallel measurement requires normal automatic GC to remain enabled')
    native = load_native(args.package)
    after_import = gil_state()
    if after_import['free_threaded_build'] and after_import['gil_enabled']:
        raise RuntimeError('Import enabled the GIL in a free-threaded parallel measurement')
    package = package_identity(args.package or str(Path(native.__file__).resolve().parent.parent))
    if Path(native.__file__).resolve() != Path(str(package['artifact'])).resolve():
        raise RuntimeError('The loaded extension differs from the requested package identity')
    directory = output_directory(args.output)
    if (directory / 'parallel-contract.json').exists() or (directory / 'parallel-trials.jsonl').exists():
        raise ValueError('Preserve this parallel run and use a new output directory')
    directory.mkdir(parents=True, exist_ok=True)
    inputs = thread_cases or [case] * args.threads
    input_identities = [current.identity() for current in inputs]
    contract = {
        'command': 'parallel', 'purpose': 'representative fixed-work observation; no performance verdict',
        'runner_sha256': digest(Path(__file__)), 'package': package, 'case': case.identity(),
        'python': sys.version, 'executable': sys.executable, 'machine': platform.machine(),
        'platform': platform.platform(), 'pid': os.getpid(), 'start_unix_ns': time.time_ns(),
        'gc_enabled': gc.isenabled(), 'before_import': before_import, 'after_import': after_import,
        'threads': args.threads, 'calls_per_thread': args.calls, 'cycles': args.cycles,
        'python_work_per_call': args.python_work, 'warmup_calls': args.warmup_calls,
        'input_mode': 'independent' if thread_cases is not None else 'shared-stable',
        'thread_inputs': [dict(index=index, root_id=id(current.value), case=input_identities[index])
                          for index, current in enumerate(inputs)],
        'seconds_budget': args.seconds,
        'timing_scope': 'start-barrier release through all fixed batches reaching the stop barrier; excludes preparation, checks and close',
    }
    output_file(directory / 'parallel-contract.json').write_text(json.dumps(contract, indent=2) + '\n')
    deadline = time.monotonic() + args.seconds
    for cycle in range(args.cycles):
        trial = parallel_trial(case, native, args.threads, args.calls, args.python_work,
                               args.warmup_calls, deadline, thread_cases=thread_cases)
        trial.update(cycle=cycle, case=case.id, runner_sha256=contract['runner_sha256'],
                     after_work=gil_state(), gc_enabled=gc.isenabled())
        if case.identity() != contract['case']:
            trial['errors'].append({'type': 'AssertionError', 'message': 'The read-only case input changed'})
            trial['complete'] = False
        if thread_cases is not None and any(
            current.identity() != input_identities[index]
            for index, current in enumerate(thread_cases)
        ):
            trial['errors'].append({'type': 'AssertionError', 'message': 'An independent read-only input changed'})
            trial['complete'] = False
        if trial['after_work']['free_threaded_build'] and trial['after_work']['gil_enabled']:
            trial['errors'].append({'type': 'RuntimeError', 'message': 'Work enabled the free-threaded GIL'})
            trial['complete'] = False
        if not trial['gc_enabled']:
            trial['errors'].append({'type': 'RuntimeError', 'message': 'Work disabled automatic GC'})
            trial['complete'] = False
        append(directory / 'parallel-trials.jsonl', trial)
        print(json.dumps({'cycle': cycle, 'complete': trial['complete'], 'output': str(directory)}), flush=True)
        if not trial['complete']:
            raise RuntimeError(f'Parallel cycle {cycle} failed; preserve its unfiltered trial record')


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("worker", "list", "calibrate", "run", "summarize", "smoke", "parallel"))
    parser.add_argument("--output", default=".local/performance/preflight")
    parser.add_argument("--package")
    parser.add_argument("--reference")
    parser.add_argument("--candidate")
    parser.add_argument("--legacy", action="store_true", help="Use the extension selected by SQLAERO_BENCHMARK_LEGACY")
    parser.add_argument("--prefix", action="append", default=[])
    parser.add_argument("--case", action="append", default=[], help="Select an exact case ID without prefix expansion")
    parser.add_argument("--config")
    parser.add_argument("--cycles", type=int, default=12)
    parser.add_argument("--seconds", type=float, default=600)
    parser.add_argument("--target-ms", type=float, default=2)
    parser.add_argument("--minimum-ms", type=float, default=1)
    parser.add_argument("--warmup-calls", type=int, choices=range(1, 17), default=16,
                        help="Maximum warmup calls per scene; use 1 for equal fixed work before timed GC")
    parser.add_argument("--threads", type=int, choices=(1, 2, 4, 8))
    parser.add_argument("--calls", type=int, help="Fixed calls per thread for parallel")
    parser.add_argument("--python-work", type=int, default=0,
                        help="Pure Python integer additions before each parallel task call")
    parser.add_argument("--independent-inputs", action="store_true",
                        help="Prepare a fresh existing factory input per parallel thread before timing")
    args = parser.parse_args(argv)
    args.output = output_directory(args.output)
    return args


def main() -> None:
    args = parse_args()
    if resource is None and args.command not in ('list', 'smoke'):
        raise RuntimeError('Formal resource-based performance measurement is supported on the macOS development host')
    if args.command == "parallel":
        parallel(args)
    elif args.command == 'smoke':
        if not 0 < args.seconds <= 180:
            raise ValueError('CI smoke requires a positive budget of at most 180 seconds')
        smoke(Path(args.output), args.seconds)
    elif args.command == "worker":
        worker(args.package, args.legacy, args.warmup_calls)
    elif args.command == "list":
        print(json.dumps([case.identity() for case in catalog()], indent=2))
    elif args.command == "summarize":
        summarize(Path(args.output))
    else:
        if not args.prefix and not args.case:
            args.prefix = [""]
        if args.cycles <= 0 or args.seconds <= 0 or args.minimum_ms <= 0 or args.target_ms <= 0:
            raise ValueError("Positive cycles, budget and batch lengths are required")
        collect(args)


if __name__ == "__main__":
    main()
