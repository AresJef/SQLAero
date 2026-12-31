# SQLAero

SQLAero is a MySQL client for Python with synchronous and native asyncio APIs.
Both use a Rust protocol,
connection, parameter binding, result buffering and decoding core. Python values
are adapted at the boundary; SQL literals are written into the current native
request rather than generated as per-value Python SQL strings.

SQLAero 0.2.0b9 targets MySQL 8.4 and 9.7
on regular CPython 3.13–3.15 and free-threaded CPython 3.14t and 3.15t.
Both builds share the same API and Rust core. `ci.yml` runs native probes.
The 40-way validation matrix in `gil-nogil-validation.yml` covers macOS
arm64 / x86_64, Windows x86_64 / arm64 and Linux glibc / musl on x86_64 /
aarch64. Each job tests an original wheel and an independent rebuild of the
canonical source distribution.
Validation produces 41 files (40 original wheels and one sdist). The manual
`release.yml` workflow publishes them. Separately, 40 jobs in `pypi-verify.yml`
download the exact version from PyPI, verify its identity and repeat the
applicable integration tests.

Both APIs include streaming and dictionary Cursors, ordered
multiple results, native prepared execution, protocol compression, explicit
LOCAL uploads, local SQL previews and TLS configuration and diagnostics.
The [Python boundary contracts](docs/python-boundary-extension-contracts.md)
define ownership, mutable input, GC and future Escape/Decode extension rules.

Use a matching free-threaded interpreter and wheel without forcing the GIL off
to bypass an unsupported extension. `sysconfig.get_config_var('Py_GIL_DISABLED')`
identifies the build; `sys._is_gil_enabled()` must remain false after import and
work. Ordinary Python builds use the same public interfaces. Independent
connections can execute concurrently through `ThreadPoolExecutor`; concurrent
commands on one connection fail immediately with `InterfaceBusyError`. Separate
already-buffered Cursors can decode their own results independently. Keep input
containers and mutable nested values stable until the call returns. Threading
does not imply linear scaling, and network waiting already releases the GIL in
ordinary builds.

NumPy-backed inputs must also obey NumPy's own concurrent-access contract.
Keep every shared array, record and Pandas backing store stable while Escape
reads it, or synchronize **all** readers and writers with the same application
lock. Concurrent element writes, dtype/shape changes or storage replacement
can race inside NumPy and crash the interpreter, especially with Object arrays
under free threading. A read-only flag, an owning reference or a SQLAero-only
lock does not synchronize other aliases. SQLAero still protects its own borrow,
callback, bounds and error-handling boundaries; it cannot enforce a lock that
an external writer does not acquire.

The macOS 11.0, manylinux_2_28 and musllinux_1_2 tags are build compatibility
targets, not claims of runtime tests on every older OS release. Native CI runs
on macOS 26 arm64, macOS 15 Intel, Windows Server 2022 x86_64 and Windows 11
ARM64. Linux installation tests run inside pinned native PyPA containers on
x86_64 / ARM64 Ubuntu hosts; MySQL servers remain owned loopback processes.

## Install

For 0.2.0b9, [build from source](#build-from-source). To install the previous
published Beta instead, run the following command.

```sh
python -m pip install --pre 'sqlaero==0.2.0b8'
```

This Beta is a new Rust client. It is not an API-compatible update to the old
Cython 0.1 alpha. See the [previous Beta notes](docs/releases/v0.2.0b8.md) for scope,
validation boundaries and migration cautions.

SQLAero 0.2.0b9 requires CPython 3.13 or later (`>=3.13,<3.16`). It includes
`JSON`, `json_dumps`, `CustomEscape`, `sqlfunc` and `sqlintv`, six columnar
cursors per API, and the `Geometry` and `Vector` parameter types. The optional extras
are `arrow`, `pandas`, `polars` and `vector`.

## Build from source

Use a virtual environment, the locked Rust toolchain and the development
requirements. From the repository root:

```sh
python -m venv .venv
source .venv/bin/activate
python -m pip install -r requirements-dev.txt
maturin develop --release --locked -m crates/sqlaero-python/Cargo.toml
python tests/_native_signal.py --pytest -q -m "not mysql and not nogil and not benchmark_tool and not live_net and not heavy" tests
pyright
```

See the [testing guide](docs/testing.md) for installed-wheel verification,
heavy offline tests, Windows signal isolation and the owned MySQL 8.4 and 9.7 fixtures.

## Connection options

SQLAero supports both keyword-only `connect(user=..., ...)` calls and
`connect(options)` with a single positional `ConnectOptions` object.
An immutable `ConnectOptions(*, user, ...)` validates settings without
connecting. Using `options=` or mixing the object with keyword arguments
raises `TypeError`. For changes to error handling, see the
[0.2.0b migration guide](docs/errors.md#migration-guide-for-020b-releases).

```python
import copy
import os
from sqlaero import ConnectOptions, connect

base = ConnectOptions(user='app', host='db.example.com', database='shop')
options = base.replace(password=os.environ['DB_PASSWORD'])
reporting = copy.replace(options, read_timeout=30)
with connect(reporting) as connection:
    with connection.cursor() as cursor:
        cursor.execute('SELECT DATABASE()')
        assert cursor.fetchone() == ('shop',)
```

Both `options.replace(**kwargs)` and `copy.replace(options, **kwargs)` validate
the new configuration. Omitted settings carry over. Use `password=None` to
clear a password. Setting `unix_socket` switches from TCP to a local socket.
Setting `host`, `port` or `tcp_keepalive` switches back to TCP. Each connection starts its own
connect timeout. Changing either `charset` or `collation` re-resolves the pair.
Setting only `collation` to `None` restores the current character set's default
collation.

Read normalized settings through read-only attributes. A pinned server public
key is read and parsed when you build the options. Only `has_password` and
`has_server_public_key` indicate whether these secrets are set. The options
object exposes no password, public key bytes or key file path through
attributes, `repr()` or `str()`. Configuration errors omit the password and
key bytes. If a public key file cannot be read, the exception notes
(`__notes__`) may include its path. Equality and hashing use object identity.
Options cannot be pickled.

### Connection parameters

The constructor, `replace` and keyword form of `connect` share these settings
in order. Only `user` is required when building options or connecting directly.

| Group | Keyword arguments |
| --- | --- |
| Credentials and target | `user`, `password`, `host`, `port`, `database`, `unix_socket` |
| Transport security and protocol | `ssl`, `server_public_key`, `compression`, `multi_statements`, `local_infile` |
| Session encoding and initialization | `charset`, `collation`, `autocommit`, `sql_mode`, `init_sql` |
| Timeouts | `connect_timeout`, `read_timeout`, `write_timeout`, `operation_timeout`, `tcp_keepalive`, `net_read_timeout`, `net_write_timeout`, `wait_timeout`, `innodb_lock_wait_timeout` |
| Result decoding | `decode_json`, `decode_geometry`, `decode_vector`, `decode_set`, `decode_bit`, `use_decimal`, `use_timedelta`, `decode_text_strict`, `decode_date_strict` |
| Packet and memory limits | `max_allowed_packet`, `max_received_packet`, `result_memory_limit`, `total_result_memory_limit`, `statement_cache_size` |

TCP connections enable `TCP_NODELAY`. By default the first keepalive probe
follows 60 idle seconds. Set `tcp_keepalive` to a non-boolean integer from 1 to
32767 seconds or `None` to disable probes. The interval is 10 seconds and
the operating system controls the retry count. Omit all three TCP settings
when supplying a Unix socket path. On Unix sockets, `tcp_keepalive` reads
as `None`. Switching back to TCP restores the 60-second default unless
overridden. The read-only connection property remains available after close.

### Connection URLs

`ConnectOptions.from_url(url)` accepts only `mysql://` URLs. Supply the user
and optional password before `@`, the TCP host and optional port after it,
and the database as a single path segment. For a Unix socket, leave the host
and port empty and set `unix_socket` in the query. Percent-encode reserved
characters in values. A literal `+` stays a plus sign.

```python
import os
from sqlaero import ConnectOptions

options = ConnectOptions.from_url(
    'mysql://app@db.example.com/shop?ssl_mode=VERIFY_IDENTITY&read_timeout=30'
).replace(password=os.environ['DB_PASSWORD'], init_sql='SET @app_id = 7')
```

The query allows exactly 32 keys from the table above. Start with
`unix_socket`, include all subsequent settings except `server_public_key` and
`init_sql`, and use `ssl_mode` in place of `ssl`. This is the only TLS key.
Use `tcp_keepalive=120` only with a TCP host. To disable probes, use
`.replace(tcp_keepalive=None)` after parsing. URLs reject `none`.
Unknown or duplicate keys and fragments are rejected. Use `true` or `false`
for booleans. Keep secrets out of URLs and chain `.replace(...)` to supply a
password, pinned key, custom `SSL` object or initialization SQL.

## Synchronous connection pools

Construct `Pool(options, /, *, min_size=1, max_size=10, acquire_timeout=30,
max_idle_time=600, max_lifetime=3600, max_waiting=1000)` with a positional
`ConnectOptions`. Construction does no network I/O. The six settings and
`pool.options` are read-only and remain available after close. Sizes require
non-boolean integers with `0 <= min_size <= max_size` and `1 <= max_size <= 65535`.
Timeouts accept positive integer or floating-point seconds, or `None` to
disable the limit. Both `Pool` and `AsyncPool` default to `max_waiting=1000`.
Pass an integer from 0 through 65535 or explicit `None` for no cap. Zero
allows immediate service only. Queued acquisitions and callers joining an
active `open()` share the limit. At capacity either kind of waiter gets
`OperationalError` (65558) and increments `rejections`. Only queued
acquisitions contribute to `PoolStats.waiting`. See the
[error migration guide](docs/errors.md#migration-guide-for-020b-releases).

`pool.open()` and entering `with pool:` warm up `min_size` sessions. A failed
warmup releases all partial sessions and allows another attempt. Calling
`open()` on an open pool does nothing. Starting with `acquire()` or a pool
transaction opens on demand and establishes just one session. Both pools
check for closure when entering the `pool.transaction()` context. Creating
the context alone performs no checkout and can succeed after closure.

```python
from sqlaero import Pool

with Pool(options, max_size=4) as pool:
    with pool.transaction() as conn:
        with conn.cursor() as cursor:
            cursor.execute("SELECT 42")
            print(cursor.fetchone())
    print(pool.stats().idle)
```

`with pool.transaction() as conn:` borrows a **Connection** and starts a
transaction. `with conn.transaction() as cursor:` yields a **Cursor** on an
existing connection. Both commit on success and roll back on exception.
Manual commits are allowed and nesting is rejected. If another operation
owns the connection at pool transaction exit, SQLAero skips the commit,
reports `InterfaceBusyError` or preserves the business exception, and
discards the session when the operation finishes.

Use `with pool.acquire() as conn:` for explicit transaction control.
`conn.close()` returns the session. Each checkout gets fresh local settings
and a new Connection. Old cursors can read buffered results but cannot send
commands. A clean return needs no round trip. An open transaction alone
requires a rollback. Session changes trigger a reset and replay of the
original settings and `init_sql`. Reset uses `connect_timeout`. Failure
discards the session and preserves the business exception. Interrupting
cleanup with Ctrl-C discards the session and raises `KeyboardInterrupt`.
Unread streams and states that cannot be restored also cause disposal.

**Release named locks from `GET_LOCK()` and table locks from `LOCK TABLES`
yourself, or call `conn.schedule_close()`.** Ordinary CRUD can run triggers
or user-defined stored functions that silently change `@user_var`. Clear
such variables yourself or call `conn.schedule_close()` before returning.
The marker leaves the connection usable and forces disposal on return.
Standalone connections also support it. Repeated calls are harmless, and
calling it after close leaves the read-only `conn.close_scheduled` unchanged.

The pool reuses the most recently returned session first and pings it after
at least half a second idle. Failed probes are discarded. The acquisition
deadline covers queuing, dialing and probing (65557). An earlier connection
deadline reports 65552. A full queue reports 65558. Maintenance runs during
checkout and return without background threads. Idle expiry respects
`min_size`. Lifetime expiry applies even at the minimum and varies randomly
between 90% and 100% of the configured limit.

`pool.stats()` returns a new immutable `PoolStats` snapshot. Current counts
are `total`, `idle`, `in_use`, `connecting` and `waiting`. Cumulative counters
are `acquires`, `waits`, `wait_seconds`, `timeouts`, `rejections`,
`cancellations`, `connects`, `connect_errors`, `resets` (including rollbacks),
`discards`, `expirations` and `leaks`. The last three count separate outcomes.

`cancellations` counts each signal-interrupted pool operation and each borrowed
or managed operation whose interruption retires the session, regardless of
the exception raised by the handler. An ordinary command on an explicitly
borrowed connection interrupted before its first write counts neither a
cancellation nor a discard if the session stays healthy.

An interrupted acquisition in the queue contributes to `waits` and
`wait_seconds` without a discard. If interruption
during connection setup, a health check, a borrowed command, transaction
control or return destroys a session, the pool also counts a discard.
Interrupted warmup also counts each completed session it drops. Interruptions
do not increment `timeouts`, `rejections` or `connect_errors`. An exception
raised in Python code inside a transaction follows the usual rollback path
and does not by itself count as a cancellation.

`pool.close()` or leaving the pool context sets `pool.closed`, wakes waiters
and closes idle sessions. Borrowers can finish and their sessions are
discarded on return. Closure is permanent (65559). Garbage collection of
an unreturned checkout or an open pool issues a `ResourceWarning` and
performs local cleanup only.

On POSIX, fork only while no other thread is executing a SQLAero native
operation or holding a pool lock. Idle sessions, inactive checkouts and
streams paused between fetches may exist. In the child, use the pool for
fresh connections. Inherited connections and streams cannot resume.
The child closes inherited descriptors locally without sending commands or
shutting down the parent's sockets.

## Native asyncio

Use the same `ConnectOptions` with `aconnect` and `AsyncPool`. Neither API
requires a Python runtime dependency beyond the standard library. Pass
options positionally or use the same keyword arguments as `connect`.

```python
from sqlaero import AsyncPool, ConnectOptions, DictCursor, aconnect

async def read_values(options: ConnectOptions) -> None:
    async with aconnect(options) as conn:
        async with conn.transaction(DictCursor) as cur:
            await cur.execute("SELECT 42 AS answer")
            print(await cur.fetchone())

    async with AsyncPool(options, max_size=4) as pool:
        async with pool.transaction() as conn:
            async with conn.cursor(streaming=True) as cur:
                await cur.execute("SELECT 42")
                async for row in cur:
                    print(row)
```

Each `aconnect(...)` or `pool.acquire()` result is single-use. Enter it with
`async with` or await it once and call `await conn.close()` in a `finally`
block. Acquisition starts on entry or await. Both pools expose a no-argument
`pool.transaction()` that yields a `Connection` or `AsyncConnection`.
On an existing connection, `conn.transaction(cursor, ...)` yields the selected
cursor. Successful transactions commit. Ordinary exceptions trigger rollback.

Call `conn.cursor()`, `conn.transaction()`, `conn.escape()`, `conn.schedule_close()`,
`cur.mogrify()` and `pool.stats()` synchronously. Await network operations,
cursor execution, `load_local`, fetches, scrolling, `nextset()` and close.
Use `async with` and `async for` for async resources and results. Buffered
results remain readable after connection close. For streaming cursors, closure prevents
further reads from the wire. Complete trusted rows and pending result sets
remain readable locally until the cursor itself retires.

On both synchronous and asynchronous connections, `conn.cursor()` and
`conn.transaction()` accept all 20 cursor classes and the five selectors
`tuple`, `dict`, `pyarrow.Table`, `pandas.DataFrame` and `polars.DataFrame`.
The connection determines the API. An async connection returns `AsyncCursor`,
`AsyncDictCursor`, `AsyncArrowCursor`, `AsyncPandasCursor` or `AsyncPolarsCursor`,
or their streaming counterparts `AsyncSSCursor`, `AsyncSSDictCursor`,
`AsyncSSArrowCursor`, `AsyncSSPandasCursor` and `AsyncSSPolarsCursor`.
`streaming=None` preserves the class default. True and False override it.

### Concurrency and cancellation

A pool binds to one running event loop on first use. Acquired connections,
their cursors and transactions stay on that loop. An async operation on the
wrong loop raises `InterfaceError` (65560, `ASYNC_EVENT_LOOP`). Overlapping
commands on one connection raise `InterfaceBusyError` (65546) immediately.
Borrow separate connections for concurrent work.

Concurrent `await pool.open()` calls share one parallel warmup of `min_size`
sessions. Failed warmup can be retried. Both pools reuse hot sessions first
and wake queued borrowers in FIFO order. `await pool.close()` permanently
closes the pool and wakes waiters. Idle sessions share a concurrent shutdown
budget of two seconds or the shorter configured `connect_timeout`. Borrowed
sessions can finish independently.

On async pool return, ordinary remote failures during rollback, reset or
session reinitialization cause the pool to discard the session. The same
rule applies to idle-session QUIT during shutdown. Local failures propagate.
Ordinary cleanup failures are secondary to an active exception.
During [async pool shutdown](docs/errors.md#async-pool-cleanup), a new
control-flow exception outside `Exception` in the parent takes precedence.
A child's non-cancellation control-flow exception also outranks ordinary
business or close errors, but a child's self-cancellation does not.
Shutdown retains completed failures in submission order,
including when the caller cancels or the shutdown budget expires.

**Cancellation adds zero network wait (0 ms).** SQLAero propagates
`CancelledError`. Cancellation before sending can leave a healthy connection
usable. An unconfirmed request retires its connection locally. On cancelled
context exit SQLAero skips draining, `ROLLBACK`, reset and `COM_QUIT`. A clean
pooled session (`ReuseClean`) returns without I/O. A session requiring network
cleanup closes locally, leaving MySQL to roll back uncommitted work when it
detects the disconnect. Cancellation cannot confirm that a statement stopped
or that a commit failed. A cancelled pool operation increments
`PoolStats.cancellations` and disposal also increments `discards`. Queue
cancellation alone counts neither a timeout nor a discard.

Call `os.fork()` only when SQLAero is quiescent as described above. In the
child, the runtime starts lazily and the inherited pool starts empty on a
new loop. Acquire fresh connections before issuing commands.

### Async retries

Use `async for attempt in Retry(rule):` with `async with attempt:` around
the whole retryable operation.
Each `RetryAttempt` can be entered once with either `with` or `async with`, without mixing modes.
Alternatively, decorate an `async def` with
`@retry(rule)` from `sqlaero.retry`. Both forms use nonblocking
`asyncio.sleep` for backoff and propagate cancellation immediately. Native
async methods return awaitables but `inspect.iscoroutinefunction(method)`
is `False`, so wrap the call in an `async def` using `await` and apply
`@retry(rule)` to the wrapper. Choose operations that are safe to repeat
even when the previous outcome is unknown.

## Query and fetch

```python
import os
from pathlib import Path
from sqlaero import SSL, connect

with connect(
    user='app', password=os.environ['MYSQL_PASSWORD'], database='app',
    host='db.example.com', ssl=SSL(ca_file=Path('mysql-ca.pem')),
) as connection:
    with connection.cursor() as cursor:
        cursor.execute('SELECT %s AS n, %s AS label', (7, "a safe ' value"))
        assert cursor.fetchone() == (7, "a safe ' value")
        assert cursor.columns.names == ('n', 'label')
```

Default TCP uses certificate/hostname verification; explicit Unix sockets on
macOS/Linux use local plain transport unless TLS is explicitly configured.
Windows uses TCP and clearly rejects `unix_socket` without a transport fallback.
Initialization
confirms UTC, character encoding, autocommit and the server session timeouts
before returning a usable connection. Paths accept str and os.PathLike values.
Memory-size settings accept byte integers or forms such as `64MB` / `64MiB`.

`execute(sql)` sends original SQL without interpolation. Explicit args, including
`None`, bind `%s` positions outside SQL quotes/comments; `None` is SQL NULL.
Named placeholders are not supported. Scalar inputs include None, bool, int,
float, Decimal, str, bytes, date, datetime, time, timedelta and struct_time.
Lists, tuples, dictionary values and views, sets, frozensets and ranges provide
positional, nested and batch structure. Approved real built-in subclasses read
actual base storage. Only explicitly documented protocols, such as tzinfo and
struct_time integer fields, execute application code; arbitrary duck types are rejected.
Optional NumPy, Pandas, PyArrow and Polars inputs are described below.
For mutable binary sources, callers may synchronize their own access and pass
an already created immutable `bytes` value. Escape performs no implicit conversion.
Nonfinite float/Decimal values become NULL. Aware datetime inputs normalize to
UTC and require a reliably confirmed UTC session.
Temporal subclasses use their base date/time fields. For `datetime`, the base
offset method calls the real `tzinfo` protocol; overriding `datetime.utcoffset`
on a subclass does not replace that protocol or change the UTC fast path.
`datetime.time` inputs preserve their clock fields and microseconds, ignore
`tzinfo`, and never call timezone methods. For example, `00:30+01:00` is written
as `'00:30:00'`; unlike aware `datetime`, it is not converted to UTC.

`executemany(sql, rows)` is the same native `many=True, itemize=True` path.
Approved INSERT/REPLACE VALUES forms merge complete rows within the actual
encoded request limit; other legal SQL repeats the complete template per source
row. Every original VALUES group stays together. With sufficient capacity, five
one-group rows form one five-group statement; a limit allowing two complete
groups produces requests of 2, 2 and 1 groups. These are capacity examples, not
fixed request counts. Defaults and expressions are evaluated by MySQL in those
actual statements. Errors, transaction boundaries, result sets, warnings and
insert IDs also follow the actual statements and server responses; merging does
not promise the full semantics of separate one-row statements. Reduced request
counts alone are not a measured speedup.

A confirmed prefix is not a promise that its transaction committed. A failed
call retains complete trusted prefix results and execution facts. An unknown
required count contribution makes `batch_row_count` unknown (`None`), while a
failure in a later noncontributing set does not erase an already complete total.
Current `rowcount`/`row_count`/`affected_rows`, insert ID
and warning count describe the current result set. `batch_row_count` separately
retains the reliable sum of each actual request's first result count. A failed
call does not turn a partial sum into overall success. Local validation failures
before execution handoff retain the old result and counters.

### Optional typed Escape inputs

Importing SQLAero and inspecting inputs do not load optional providers.
Use qualified provider storage and keep it stable until the call returns,
including external buffer aliases.

| Provider | Supported input families | Native representation |
| --- | --- | --- |
| NumPy | Fixed-width signed/unsigned integers, float16/32/64, bool, str_/bytes_, datetime64/timedelta64; qualified ndarray subclasses, existing memmap, record/void with fields, recarray and MaskedArray | Real axes/strides/byte order, original field order, masks, time unit and multiplier; target-specific dtype and dimension admission |
| Pandas | NA/NaT, Timestamp/Timedelta, Series, approved Index families and DataFrame, including qualified real subclasses; approved categorical, nullable and extension arrays | Public per-column storage, masks, actual category labels and Arrow chunks |
| PyArrow | Canonical CPU Array, ChunkedArray, RecordBatch, Table and DictionaryArray | Public C Data/Stream ownership, validity, offsets, chunks and supported recursive List/Array/Struct/Dictionary values |
| Polars | Qualified Series and DataFrame, including supported category/Enum and nested types; top-level Object | Public native Arrow export; Object values use the shared Python value visitor |

One-dimensional value and record series follow the same root `many`/`itemize`
rules as a list. With `many=False` they supply one parameter row; with
`many=True` each outer element supplies a row. Natural two-dimensional tables
remain row sources even with `many=False`. A root record follows its field
sequence, including `many=True`; after a row is selected, `many` is not applied
again inside its fields. A nonstructured 0D Object remains one value, even when
that value contains a list or record. Nested structures are SQL fragments in
text mode, not JSON documents or inferred extra placeholders; prepared positions
still bind single values and reject such fragments.

An empty root sequence has zero positions with `itemize=True`, or one `()`
fragment with `itemize=False`. With `many=True`, an empty root produces the
single zero-parameter call represented by `[()]`, for either itemize option.
Zero-row tables also keep that zero-parameter call. Nonempty zero-column tables
retain every actual row. Empty records keep their record/field identity.

Floating inputs preserve their binary source value when widened to float64,
including negative zero. Missing/nonfinite inputs become NULL. Source time facts
retain their full precision, while both MySQL text and prepared parameters
truncate to microseconds locally without rounding. Negative durations truncate
toward zero; pre-epoch datetimes first decompose into calendar seconds. Server
column ranges and remaining SQL semantics stay with MySQL. Decimal literals
retain source fractional scale and up to 65 necessary digits.
Custom Arrow extensions/device storage, unapproved dtype combinations,
Polars LazyFrame/Expr/nested Object, bytearray and memoryview remain outside this
input contract. Ordinary SQL arrays are limited to their approved 0D/1D/2D
roles; structured 2D+ arrays are rejected by MySQL, while JSON retains their axes.
Provider wheel availability is
separate from the kernel's 40 GIL/NoGIL platform/runtime combinations: fixed
PyArrow 26.0.0 has no official Windows ARM64 wheel, and the fixed Polars 2.1.0
runtime has no free-threaded wheel. Polars sources with NUL-containing names
which its native exporter cannot safely export are rejected before export;
qualified PyArrow complete NUL-containing field names remain supported.

### JSON serialization and SQL text parameters

SQLAero provides `json_dumps(data, *, allow_nan=True)`,
returning compact UTF-8 `bytes` independently of a Connection, and lazy
`JSON(data, *, allow_nan=True)` for one SQL text parameter. The serializer retains
JSON target precision; only the subsequent SQL text encoding uses connection
settings. See the [JSON input guide](docs/shared-transcode-json.md) for value,
structure, error, ownership and source-call boundaries.

Row Cursors default to tuples. `connection.cursor(dict)` selects `DictCursor`;
`streaming=True` selects `SSCursor` or `SSDictCursor` for the chosen row format.
The same selection is available on `connection.transaction()`. Buffered results
are received into native storage, then converted lazily by fetch. Streaming
results arrive as they are consumed; a new command on that Connection reports
busy until the response is safely finished. A failed multi-row conversion
leaves its original position unchanged.
`columns` is an immutable sequence with integer/slice/unique-key access;
`names` preserves actual labels, while `keys` resolves duplicate labels once.
Old column snapshots remain valid after another execution or Cursor close.

### Columnar results and field decoding

Choose the `arrow`, `pandas` or `polars` extra for columnar results, or the
`vector` extra for NumPy row decoding.

Pass a Cursor class to `connection.cursor()` or `connection.transaction()`.
Choose `ArrowCursor`, `PandasCursor` or `PolarsCursor` for buffered results, or
`SSArrowCursor`, `SSPandasCursor` or `SSPolarsCursor` for streaming. Both
factories also accept the exact, already imported `pyarrow.Table`,
`pandas.DataFrame` or `polars.DataFrame` class. Selection imports no packages.
Before sending SQL (including BEGIN), SQLAero loads the required packages on
demand and checks their versions and the Decode policy. Missing packages,
unsupported versions and `decode_json=True` fail before any command is sent.

The `arrow` extra requires `pyarrow>=18.0.0`. The `pandas` extra requires
`pandas>=2.2.3` and `pyarrow>=18.0.0`. Pandas columns always use Arrow-backed
dtypes, with no NumPy or object fallback. The `polars` extra requires
`polars>=1.10.0`, and the `vector` extra requires `numpy>=2.1.0`.

Columnar Cursors default to `arraysize = 10_000` (row Cursors default to `1`).
Iteration yields batches. `fetchone()` returns a one-row Table or DataFrame,
or `None` at EOF. For an empty SELECT or at EOF, `fetchmany()` and `fetchall()`
return a zero-row object with the full schema. The internal Arrow
`RecordBatchReader` is never exposed.

```python
from sqlaero import ArrowCursor

with connection.cursor(ArrowCursor) as cursor:
    cursor.arraysize = 2
    cursor.execute("SELECT CAST(NULL AS SIGNED) AS n")
    batch = cursor.fetchmany()
    assert batch.column("n").to_pylist() == [None]
    assert cursor.fetchone() is None
    cursor.execute("SELECT CAST(NULL AS SIGNED) AS n WHERE FALSE")
    empty = cursor.fetchall()
    assert empty.num_rows == 0 and empty.schema == batch.schema
```

The same mapping applies to text and prepared binary results. Column types
below use Arrow notation for all three backends. SQL NULL becomes `None` in
rows and null in columns.

| Field or option | Row Cursors | Arrow, Pandas and Polars |
| --- | --- | --- |
| Text and JSON | `str` by default. Only row cursors support `surrogateescape` for invalid text. They can also parse JSON with `decode_json=True`. Malformed JSON raises `DataError`. | Valid UTF-8 text. JSON requires `decode_json=False`. |
| DATE and DATETIME | `date` and `datetime`, with optional string fallback for invalid dates | `date32` and `timestamp[us]`. Invalid dates always raise `DataError`. |
| TIME | `timedelta` by default, or `time` with `use_timedelta=False` | `duration[us]` by default, or `time64[us]` for clock times only (Polars Time stores nanoseconds at microsecond input precision). |
| SET | Text by default. With `decode_set=True`, an ordered tuple. | Text by default. With decoding enabled, an ordered `list<utf8>`. An empty raw field yields `()` in rows or `[]` in columns. Only comma-delimited empty members survive. |
| DECIMAL | `Decimal` by default, or `float` with `use_decimal=False` | Exact output needs reliable precision and scale. Decimal128 up to precision 38, Decimal256 through 76. Polars rejects Decimal256 with `NotSupportedError`. Disabling exact output selects `float64`. |
| GEOMETRY | Raw `bytes`, or SQLAero's read-only `Geometry` with `decode_geometry=True` | Raw `binary`, or `struct<srid: uint32, wkb: binary>` when decoded |
| VECTOR (MySQL 9.7) | Raw `bytes`, or a read-only 1D `numpy.ndarray` of `float32` with `decode_vector=True` | Raw `binary`, or `list<float32>` when decoded. Vector decoding itself needs no NumPy. |

GEOMETRY and VECTOR options affect query decoding only. They leave Escape
behavior for ordinary `bytes` and `ndarray` inputs unchanged. Use explicit
`Geometry` and `Vector` objects for scalar write-back. Even on a columnar Cursor, `call_output_params`
uses row decoding. With `decode_vector=True`, reading that mapping for the first
time requires NumPy if a CALL output has native VECTOR metadata.

`result_memory_limit` applies per result and `total_result_memory_limit` across
the connection. Both cover the native construction peak, retained `RowBatch`
buffers and buffers kept alive by failed export tracebacks. Once successfully
handed to the caller, independent output objects leave connection accounting.

### Explicit GEOMETRY and VECTOR write-back

Pass a decoded `Geometry` directly as a parameter, or construct one with
`Geometry.from_wkb(wkb, srid=0)` or `Geometry.from_raw(raw)`. Both take
`bytes` containing 2D OGC WKB. The raw MySQL field starts with a four-byte
little-endian SRID. SQLAero checks structure only, preserves WKB byte order
and leaves topology checks to the server. Text binding emits
`ST_GeomFromWKB(X'...', 0)` or, for a nonzero SRID,
`ST_GeomFromWKB(X'...', <srid>, 'axis-order=long-lat')`. With `prepared=True`,
both `execute()` and `mogrify()` raise `NotSupportedError` (65551) locally,
even for a `Geometry` nested in an expression.

`Vector(data)` freezes 1 to 16,383 finite `float32` values into one parameter.
Pass a `Vector` or an exact built-in `list` or `tuple`. Convert subclasses
such as `namedtuple` to a plain tuple or list first. Elements must be finite
`int` or `float` values, excluding `bool`, `Decimal` and `Fraction`. If NumPy
is already loaded, elements can also be real NumPy scalars, and you can
pass a 1D real numeric `numpy.ndarray` directly. Conversion rounds once
to IEEE 754 binary32 (nearest, ties to even). `array.array`,
`bytearray` and `memoryview` are rejected. For mutable buffers, synchronize
access yourself and copy the little-endian float32 data into immutable
`bytes` before calling `Vector.from_bytes(raw)`. Equality and hashing use the
raw bytes, so `Vector([-0.0]) != Vector([0.0])`.

`vector.to_numpy()` explicitly loads NumPy and returns an independent,
read-only 1D `float32` array. Row decoding with `decode_vector=True` still
returns a read-only 1D `numpy.ndarray` of `float32`. Wrap it in `Vector` to
bind one scalar. A bare 1D array keeps its usual row or sequence semantics.

- Text binding emits `STRING_TO_VECTOR('[...]')`. A subnormal float32 raises
  `NotSupportedError` (65551) locally. Use `prepared=True` on MySQL 9.7.
- Prepared binding sends native binary `MYSQL_TYPE_VECTOR` (242) on MySQL 9.7,
  including subnormals and up to 16,383 dimensions. On a prepared cursor,
  `mogrify()` renders subnormals as `STRING_TO_VECTOR(...)` for display only.
  Do not replay the preview as text SQL. On MySQL 8.4, both prepared
  `execute()` and `mogrify()` raise `NotSupportedError` (65551) locally.
- Both `JSON(...)` (when serialized) and `json_dumps(...)` raise `TypeError`
  for either scalar.

Decode follows the metadata MySQL returns. Text `callproc()` reads `INOUT`
values through `@_sqlaero_call_*` user variables as `MEDIUM_BLOB` (250).
On MySQL 9.7, a bare prepared `SELECT ?` without column context returns
`VAR_STRING` (253) even for input type 242. Native VECTOR columns and
prepared CALL outputs retain type 242.

### Execution and result options

```python
with connection.cursor(dict, streaming=True, prepared=True) as cursor:
    cursor.execute('SELECT %s AS n', (7,))
    assert cursor.fetchone() == {'n': 7}
```

Prepared mode uses the native MySQL protocol and retains public `%s` positions;
each position binds one scalar value. Ordinary text mode keeps structural
fragments and approved automatic VALUES merging. Each physical connection shares an LRU SQL cache
across its cursors. An entry holds binding plans and at most one server prepared
statement. Closing a cursor leaves cached statements available for reuse.
Changes to schema, SQL mode, character sets, collation, UTC confirmation or
send limit select a separate entry. Switching back can reuse the earlier entry.

`statement_cache_size` defaults to 64 and accepts a non-boolean integer
from 0 through 4096. Zero disables caching. The URL option accepts decimal
digits. Read the configured value from `connection.statement_cache_size` even
after close. SQL over 65536 encoded bytes bypasses the cache. Cache storage
is independent of result memory limits. Clean pool returns retain statements.
A session reset keeps client plans and discards server handles. Evicted and
one-shot handles close at a safe command boundary.

Preparation precedes eviction. Error 1461 preserves existing entries because
`max_prepared_stmt_count` is shared across the server. Reduce
`statement_cache_size` or `Pool.max_size` if needed. Errors 1243 and 1615
invalidate the affected handle. Execution never automatically falls back or replays.

Use SQL function and interval expressions as parameters on a text Cursor.
Ordinary prepared parameters still use native parameter validation. A prepared
preview can show function, interval and `CustomEscape` input as text and calls
the converter once per visited position. Actual prepared execution rejects a
row with structural parameters locally, before sending that row or invoking
any converter for it. With `executemany`, earlier rows may already have
executed. The transaction determines whether those rows have been committed.
Put fixed SQL functions in the prepared template and bind ordinary values.

```python
from sqlaero import CustomEscape, sqlfunc, sqlintv
from sqlaero.errors import NotSupportedError

with connection.cursor() as cursor:
    day = sqlfunc.DAY(sqlfunc.DATE_ADD("2024-01-01", sqlintv.DAY(1)))
    cursor.execute("SELECT %s", day)
    assert cursor.fetchone() == (2,)

visits: list[int] = []

def trusted_seven(value: int) -> str:
    visits.append(value)
    return "7"  # The converter supplies a fixed, trusted SQL fragment.

wrapped = CustomEscape(7, trusted_seven)
with connection.cursor(prepared=True) as cursor:
    assert cursor.mogrify("SELECT %s", wrapped) == "SELECT 7"
    assert visits == [7]
    try:
        cursor.execute("SELECT %s", wrapped)
    except NotSupportedError:
        pass
    else:
        raise AssertionError("Prepared execution must reject structural parameters")
    assert visits == [7]
    cursor.execute("SELECT ABS(%s)", (-7,))
    assert cursor.fetchone() == (7,)
```

`multi_statements` defaults to True. `nextset()` advances through every result
in order, including independent no-row states, returning True on a switch and
None at the normal end. Batch results are retained in the same order. After a
later failure, complete trusted prefix results remain readable; reaching the
saved failure boundary raises its recorded cause instead of reporting a normal
end. Buffered `scroll()` supports relative/absolute navigation; streaming
Cursors move only forward. Both raise `IndexError` on an invalid position,
without clipping. Exact EOF is legal, including position zero of an empty row
result. Buffered range failures keep the position; a real streaming skip may
already have consumed rows when it fails, so that progress cannot be rolled
back. Successful navigation returns `None`, never replays SQL or selects the
next set. Exceptions from an index protocol retain their original cause; a
Cursor retired by a normally returning protocol is rejected as closed.

For both clients, a streaming cursor reports `.closed` when its connection
closes. New commands, context entry and setting changes then fail. A complete
trusted prefix remains available for local reads until the cursor itself is
retired. `nextset()` delivers pending trusted sets first. A read or forward
scroll that crosses a saved failure raises the original error. Buffered
cursors keep their own lifetime.

Both clients reject an `AsyncIterable` as the root of any SQL binding input,
including `escape`, `mogrify`, execution, `callproc` and `load_local` arguments.
This includes objects that also implement synchronous iteration. Materialize
the values into a supported synchronous container first.

### Stored procedure outputs

`callproc` takes one `EscapeInput` row. Omitted arguments mean zero positions,
while explicit `None` supplies one NULL. Omit `parameter_modes` or use `None`
for all IN. Otherwise pass a list or tuple of exact uppercase `"IN"`, `"OUT"`
or `"INOUT"` strings. SQLAero freezes directions once and checks their count
as soon as the row width is available. MySQL decides the actual signature.
For an existing routine
`adjust(IN value INT, OUT doubled INT, INOUT running INT)` whose body assigns
`doubled = value * 2` and `running = running + value`, a buffered call is:

```python
with connection.cursor() as cursor:
    cursor.callproc('adjust', (7, None, 10),
                    parameter_modes=('IN', 'OUT', 'INOUT'))
    assert cursor.call_output_params == {1: 14, 2: 17}
    while True:
        if cursor.description is not None:
            rows = cursor.fetchall()  # every business result, in order
        if cursor.nextset() is None:
            break
```

A pure-IN routine such as `report(IN year INT, IN month INT)` needs only
`cursor.callproc('report', (2026, 11))`. An explicit mode list must match the
argument count. For `adjust`, passing `(7, 8, 10)` with the modes above is rejected
locally: an OUT placeholder must be the literal Python `None`, not another value
which adapts to SQL NULL. INOUT accepts its initial value, including `None`.

For a streaming Cursor, consume all business results with fetch and `nextset()`
before expecting output to be ready. `call_output_params` is a local read-only
mapping keyed by original zero-based argument positions: `None` means not ready,
`{}` means ready with no outputs, and `{1: None}` means a ready SQL NULL output.
Prepared streaming calls with declared OUT/INOUT may use the approved two-row
native lookahead; they do not buffer a whole business result.

Output decoding follows the field metadata MySQL actually returns. Text
user-variable output can lose the routine declaration's precision/scale: actual
decimal text `12.5` becomes `Decimal('12.5')` with `use_decimal=True`, without
inventing `Decimal('12.50')`. Actual nonbinary text date/JSON values remain `str`;
binary fields remain `bytes`, and `decode_json` does not guess from ordinary
text. Prepared output uses native output metadata and its applicable Decode
policy. The `_sqlaero_call_` user-variable namespace is reserved to the driver;
applications and routines must not read or write it. It is not an isolation
boundary against deliberate access. Clearing a slot to NULL does not delete it
or promise secure erasure. Internal cleanup shares the remaining deadline and
never replaces the original primary exception or replays a CALL.

Only row Cursors support these fallbacks. With `decode_text_strict=False`,
undecodable text bytes survive via `surrogateescape`. With
`decode_date_strict=False`, invalid calendar dates become strings. Text protocol
preserves the received calendar spelling using the result codec. Binary protocol
has no original text: it formats actual components and trustworthy fractional
precision, for example `0000-00-00 00:00:00.000000` for zero DATETIME with fsp 6.
Malformed wire values still raise protocol errors, and inconsistent precision
raises `DataError`; valid date/datetime values and SQL NULL keep their ordinary
output types.

`connection.escape()` and `cursor.mogrify()` are local helpers. Escape returns
the documented str/tuple/list shape; mogrify returns str for one planned request
or list[str] for multiple requests. They capture a complete native reference
without executing SQL or taking over a Cursor's fetch state. A preview cannot
confirm what a later execution will do after session facts change. SQL that
changes binding dependencies before later parameters is rejected when safe
binding cannot be guaranteed. Aware inputs also require the statement's
effective time zone to remain reliably UTC.

Optional connection features include `init_sql`, explicit `show_warnings()` and
`create_savepoint()`/`rollback_to_savepoint()`/`release_savepoint()`. Protocol
compression is selected only from the supplied `compression` permissions;
advanced zstd levels use the immutable `Compression` class. Use one of
`zstd`, `zlib` or `uncompressed`, or a nonempty list or tuple for multiple
algorithms. Only URLs accept comma-separated names. `Compression()` permits
uncompressed transport. Explicit `algorithms=None` raises `TypeError`.

To upload data, connect with
`local_infile=True` and call `cursor.load_local(sql, source, args=...)` with one
ordinary text `LOAD DATA LOCAL INFILE` statement. For example,
`cursor.load_local("LOAD DATA LOCAL INFILE %s INTO TABLE orders", b"1\tAda\n", ("orders",))`
imports one row. The SQL filename is only a label. Only the explicit source
authorizes an upload. Batches and executable comments are rejected. Prepared
mode fails before SQLAero calls a path protocol or parameter converter.

Pass immutable `bytes` (including subclasses) for content. Empty bytes import
zero rows. A string or `os.PathLike` always names a regular file, even when
`__fspath__` returns bytes. Keep its contents stable until return. SQLAero
opens it once and reads up to its initial length. Blocking filesystem calls
can delay cancellation. Uploads use chunks bounded by 64 KiB and
`max_allowed_packet`. All cursors, including streaming cursors, wait for
completion and return the affected row count. Client diagnostics omit byte
content. MySQL error messages pass through and may contain imported values.

`SSL` accepts the exact modes `DISABLED`, `REQUIRED`, `VERIFY_CA` and
`VERIFY_IDENTITY`. Version bounds use `TLSv1.2` or `TLSv1.3`. For custom
CA files, directories or in-memory PEM, use `ca_mode="append"` to include
system roots or `ca_mode="replace"` to use only the supplied roots. `connection.tls_info` is an immutable snapshot of actual
TLS facts, available after close; certificate exports retain the original peer
material. Displays summarize multi-entry name collections, while read-only
attributes return their complete tuples. The sole `server_public_key` argument
accepts trusted SPKI PEM bytes or a str/PathLike file path.

## Transactions, local settings and errors

```python
with connection.transaction() as cursor:
    cursor.execute('UPDATE users SET active=%s WHERE id=%s', (True, 7))
```

A successful block commits; a propagated business error attempts rollback.
Ordinary cleanup failures are recorded without replacing the
[primary exception](docs/errors.md#one-propagated-primary-error).
During async exit or close, a new control-flow exception outside `Exception`
takes precedence over ordinary business or close errors.
Manual transaction commands inside the block follow the documented MySQL
semantics; earlier commits and implicit DDL commits cannot be undone by exit.

Local runtime settings use property assignment, such as
`connection.read_timeout = 5`. Remote session changes use explicit methods, such
as `connection.set_net_read_timeout(30)`. Client timeouts and server-side timeout
variables have different meanings; every property/method documents its scope,
units, defaults, None behavior, effects and closed-state rules.

Decode options on Connection default new Cursors; Cursor settings apply to new
executions. Existing results keep their execution-time settings. Options include
`decode_json`, `decode_geometry`, `decode_vector`, `decode_set`, `decode_bit`,
`use_decimal`, `use_timedelta`, `decode_text_strict` and `decode_date_strict`.
Columnar Cursors always enforce strict text and calendar decoding.

See [errors and diagnostic snapshots](docs/errors.md), the maintained
[error-code catalog](docs/error-codes.md), and [explicit outer retry](docs/retry.md).
The public typing aliases are in `sqlaero.typing`; retry preserves callable
parameters and return inference. Execution never reconnects or replays SQL
implicitly.
`EscapeInput` has an installed family union in `typing.pyi`, including small
public-surface protocols for optional providers without importing them. Static
checking rejects unsupported roots such as `bytearray`, `memoryview` and an
ordinary unrelated object. It does not prove exact provider identity, supported
dtype, dimensions or every nested value; Escape validates those at runtime.
The runtime alias is annotation-only, not an `isinstance` support predicate.
For Pandas static checking, install its official `pandas-stubs` package; it is
a development dependency here, not a runtime requirement of SQLAero.

## Performance and development

### Repository map

Use these paths in a Git checkout:

- [Python API and type stubs](python/sqlaero/) and the [Rust workspace](crates/).
  The workspace contains the protocol core, shared transcoder, and Python binding.
- [Tests and fixtures](tests/) and the [benchmark entry point](tools/benchmark.py).
  Run `python tools/benchmark.py list` to see the available measurements.
- [Python input and result contracts](docs/python-boundary-extension-contracts.md) and the
  [JSON examples](#json-serialization-and-sql-text-parameters).

Use [Build from source](#build-from-source) to set up a fresh checkout.

### Historical measurements

The following figures belong to the original alpha evidence and do not describe
the later repair artifacts or this Beta. The [previous Beta notes](docs/releases/v0.2.0b8.md)
explain those boundaries. Native build, installed-package and source-rebuild
checks are available in the [GIL and NoGIL validation runs](https://github.com/AresJef/SQLAero/actions/workflows/gil-nogil-validation.yml).
Local formal performance measurements are kept separate from CI observations.

On the measured macOS arm64 / CPython 3.13.3 machine, the original frozen W06 combination
passed 480 main and 204 independent protection scenarios against its initial
functional Rust baseline. Representative improvements included 1.61× for a
1,000-element string list, 1.58× for binding 1,000 INSERT rows, and 1.16–1.19×
for materializing 10,000 numeric/text rows. These are particular native phases,
not promises about total application or network-query latency. Some smaller
costs remained within the agreed 5% protection band.

The historical shared-type, same-text microbenchmark comparison found the
experimental escape implementation faster in most measured cases. Its
Python-string return contract differs from this client's Rust request writer;
that earlier comparison does not establish performance for the current expanded
input types or later artifacts, and no universal speed advantage is claimed.
Frozen experiments, private test credentials and local timing records are not
runtime dependencies or distribution contents. Public error and retry guides,
source tests and dependency notices accompany the new client.
