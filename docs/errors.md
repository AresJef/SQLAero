# Errors and immutable diagnostics

Catch `SQLAeroError` for database failures. Local validation can raise a Python
built-in exception even when you call a database method. User callbacks,
providers and signals propagate their own exceptions. An allocation failure
raises `MemoryError`, including when the driver is constructing another error.

## Choosing an exception handler

| Operation or failure | Exception |
| --- | --- |
| Local argument type or static value constraint | `TypeError` for the wrong type, `ValueError` for an invalid value |
| Standalone tools and value objects, including `json_dumps` and retry policy construction | Python built-ins. Local writer state failures raise `RuntimeError` and local capacity failures raise `MemoryError`. |
| Invalid UTF-8 in an Arrow input string, for either write target | `ValueError` with the byte offset |
| Provider nesting or numeric range limit | `ValueError` for standalone `json_dumps` and bound `JSON(...)`, `DataError` (65543 or 65536 respectively) for ordinary MySQL parameters |
| MySQL request or result limit, including a bound JSON document | `OperationalError` (65538) |
| Invalid MySQL writer state or a poisoned session lock (`WireError::Poisoned`) | `InternalError` (65547). A poisoned session cannot be reused. |
| Unavailable character conversion route (`CodecError::Unavailable`) | `NotSupportedError` (65540) |
| Unrepresentable input text or invalid ordinary row text in strict mode | `UnicodeEncodeError` or `UnicodeDecodeError` respectively |
| Invalid encoded bytes in a JSON field with `decode_json=True` | `DataError` (65545) with the original `UnicodeDecodeError` as `__cause__` for every supported character set, including ASCII collations 11 and 65 |
| Connection or cursor already in use | `InterfaceBusyError` (65546), a subclass of `InterfaceError` |
| Transport, protocol or deadline failure | `OperationalError` or its subclass `OperationalTimeoutError`. The latter does not inherit Python's `TimeoutError`. |
| MySQL ERR packet | A `DatabaseError` subclass or `DatabaseError` itself, with the server number and `is_server_error=True` |

A codec preserves the underlying classification of `CodecError::Wire`.
Malformed JSON syntax also raises `DataError` (65545). Only a character decoding
failure supplies a `UnicodeDecodeError` cause. With JSON parsing disabled,
ordinary row text follows `decode_text_strict`. See the [JSON guide](shared-transcode-json.md)
for the distinction between local serialization and binding.

```python
from sqlaero.errors import IntegrityError, MySQLErrorCode

try:
    cursor.execute("INSERT INTO users(id) VALUES (%s)", (user_id,))
except IntegrityError as error:
    if error.code == MySQLErrorCode.ER_DUP_ENTRY:
        handle_duplicate()
```

The maintained client/server catalogs, enum values, provenance and unknown-code
SQLSTATE fallback are described in [error-codes.md](error-codes.md). The server's
code and source are never inferred from human message text. Known codes have
priority over SQLSTATE fallback. Ordinary successful-response warnings are not
silently turned into exceptions.

## Constructing an exception

`SQLAeroError(message='', *, code=None, is_server_error=None)` accepts at most
one positional argument. Its subclasses use the same constructor.
`__new__` validates the arguments and freezes the following independent values.

- `message` accepts a `str` positionally or by keyword. A subclass contributes
  its plain string value. Omitting the message gives `message == ''` and
  `args == ()`. Passing `''` explicitly gives `args == ('',)`. Passing `None`
  raises `TypeError`.
- `code` accepts `None` or an arbitrary-size integer, including an `IntEnum`.
  The stored code is a plain integer. A boolean raises `TypeError`.
- `is_server_error` accepts only `True`, `False` or `None`. A manually supplied
  code never determines the source or the exception subclass.

Both metadata fields are keyword-only and stay out of `args`. All four
attributes are read-only. Extra positional arguments, duplicate arguments
and unknown keywords raise `TypeError`. A keyword name containing a lone
surrogate raises `TypeError("invalid keyword name")`. A surrogate in the
message itself is preserved. `SQLAeroWarning` is a separate warning category.

## Reading diagnostics

`error.error_info` returns an immutable `ErrorInfo`; it is not an exception and
cannot be raised. Its fields appear in this order:

| Field | Meaning |
| --- | --- |
| `stage` | Actual recorded handling boundary, or `None`. |
| `exception_type` | Actual Python exception class, or `None` for native source nodes. |
| `native_type` | Reliably known Rust type name; diagnostic text, not a stable matching key. |
| `message` | Frozen original node message. |
| `code` | This node's actual SQLAero code, or `None`. |
| `os_errno` | Actual OS error number of this node alone, or `None`. |
| `is_server_error` | This SQLAero node's source; external/native nodes may have `None`. |
| `cause` | Actual explicit/native cause snapshot. |
| `context` | Actual independent Python context, including suppressed context. |
| `suppress_context` | Original Python implicit-context display suppression. |
| `traceback` | Lazily formatted captured Python stack and applicable chain, or `None`. |
| `notes` | Frozen ordered tuple of notes. |
| `additional_errors` | Ordered tuple of independent later failures. |

```python
info = error.error_info
for later in info.additional_errors:
    print(later.stage, later.exception_type, later.code, later.message)
print(info.traceback)
```

Cause and context can point to the same node, different nodes or a genuine cycle.
Snapshots preserve those relationships; text formatting terminates at a cycle
and marks it. Causes/context are not automatically additional independent
failures. Native I/O causes retain their actual OS number without fabricating
Python exception classes or traceback frames.

Each node keeps its own frozen `additional_errors`, including nodes reached
through `cause` or `context`. Shared nodes keep their identity within the graph.
Capture and release traverse deep chains iteratively. An OS error number
outside the signed 32-bit range appears as `None`.

If capturing a secondary error fails during ordinary formatting, the driver
records a minimal leaf with safe type and message information and no outgoing
edges. It does not call the failing formatter again. This fallback does not
apply to allocation failure, a new control-flow exception such as
`KeyboardInterrupt`, or an explicit read of `error_info`.

Repeated reads reuse the current snapshot. The first read captures the primary
Python stack/chain/notes at that point. A later library-recorded rollback,
cleanup failure or relevant fact invalidates only the current cache: the next
read creates an updated snapshot, while any earlier saved snapshot stays
unchanged. User mutations to an original exception are not monitored.
Secondary failure locations are captured when those failures actually occur.
Detailed traceback formatting and the additional-errors tuple are lazy/cached.

Snapshots retain source locations via `traceback.StackSummary`, with
`capture_locals=False`; they do not retain original exception instances, live
frames, locals, Cursors or result buffers. Python GC handles genuine cyclic
snapshot edges. No diagnostic read sends a database request.

## One propagated primary error

An ordinary business exception keeps its identity when rollback or cleanup
raises another ordinary exception. After a successful body, a COMMIT failure
takes precedence over an ordinary Cursor cleanup failure. SQLAero records
independent later failures in `error.error_info.additional_errors` for a SQLAero
primary. A standard or user exception keeps its identity, args and chain.
SQLAero adds only necessary notes and no custom attributes.

During async exit or close, a newly raised control-flow exception outside
`Exception` (such as `CancelledError`, `KeyboardInterrupt`, `SystemExit` or
`GeneratorExit`) takes precedence over ordinary business or close errors.
See [async pool cleanup](#async-pool-cleanup) for competing shutdown failures.

Distinguish confirmed COMMIT or ROLLBACK, unattempted work and unknown outcomes.
Diagnostics preserve confirmed prefix facts without replaying SQL.
`batch_row_count` sums only the first result of each actual user request.
The total is `None` only if a required contribution cannot be confirmed.
A later failure in a noncontributing result set leaves a complete total intact.
Even a complete count does not prove that the transaction committed.

`str(info)` is a one-line escaped summary; `repr(info)` is compact and does not
recursively dump the graph or print object addresses. Notes appear in a full
Python traceback rather than automatically appearing in `str(error)`.

Server ERR text uses a response encoding only when that fact is confirmed.
Arbitrary SQL can change the result encoding and then fail without returning
metadata that identifies the new encoding. In that case the received bytes are
shown as lossless ASCII byte escapes with an explicit unconfirmed-encoding note;
being decodable by the old codec does not prove that codec is still correct.
The real class, code, source and SQLSTATE diagnostic are preserved. No extra
query or guessed encoding is used to repair error text.

Both frozen MySQL lines can truncate converted UTF-16/UCS-2/UTF-32 error text at
a NUL byte. Missing server bytes are never reconstructed, including when the
received message is empty. SQLSTATE remains a diagnostic note rather than an
additional public exception attribute.

### Async pool cleanup

An ordinary remote failure during pool rollback, RESET, session initialization
on return or idle QUIT retires that connection. With no primary failure, the
pool can finish cleanup after discarding it. This rule applies only to failures
confirmed by the native operation. A local factory timeout, memory failure,
recursion error, cancellation or internal failure (65547) retains its identity.
Ordinary secondary failures follow the [primary error rules](#one-propagated-primary-error).

During [pool shutdown](../crates/sqlaero-python/src/async_pool.rs), parent
control flow takes precedence over child control flow. A child's non-cancellation
control-flow exception takes precedence over ordinary business or close errors.
A child cancelling itself does not trigger that override.

On pool return, if transaction exit has already succeeded (`exit_confirmed`)
and control flow interrupts the subsequent RESET, the propagated exception
carries a note identifying the confirmed COMMIT or ROLLBACK. Never infer the
direction of an unknown outcome.

During shutdown the pool records completed failures in submission order, even
when a factory fails, the budget expires or the caller cancels. Cancellation
of a pending child by cleanup is distinct from a child cancelling itself.
A fatal wrapper failure arriving after shutdown goes to the event loop's
exception handler.

## Migration guide for 0.2.0b releases

| Earlier behavior | How to update callers |
| --- | --- |
| Invalid JSON bytes could escape as `UnicodeDecodeError` in some character sets. | With `decode_json=True`, catch `DataError` (65545) and read `__cause__` for the encoding and byte range. |
| An unavailable codec could look like invalid content. | Handle `NotSupportedError` (65540) separately from malformed data. |
| Arrow string validation and local provider limits could raise `TypeError` or `DataError`. | Catch `ValueError` for invalid Arrow UTF-8 on either target and for nesting or numeric range limits during JSON serialization with standalone `json_dumps` or bound `JSON(...)`. |
| A local JSON writer failure could surface as a database error. | Catch `RuntimeError` for local state failures. Keep database limit and state handlers for bound `JSON` values. |
| A poisoned session lock could appear as a protocol failure (65539). | Handle `InternalError` (65547) and discard the session. |
| `Columns` slices could accept booleans. | Use integer bounds and steps. A boolean in any slice position raises `TypeError`. |
| Retry numeric settings could invoke subclass conversions. | Supply the intended stored integer or float value. Boolean values are invalid numeric settings. |
| A lone surrogate in a constructor keyword could trigger a Unicode error. | Handle invalid keyword names as `TypeError`. |
| Direct connection setup could wrap local public key failures in database errors. | Catch `OSError` for unreadable files and `ValueError` for malformed key material, including during async preparation. |
| Invalid static settings could fail during connection setup or SQL execution. | Catch `ValueError` for oversized static session commands, an unsupported Unix socket on Windows, an empty `init_sql` sequence or a `statement_cache_size` outside 0 through 4096. |
| TLS and compression settings accepted alternate spellings. | Use `DISABLED`, `REQUIRED`, `VERIFY_CA` or `VERIFY_IDENTITY`, `TLSv1.2` or `TLSv1.3`, and `replace` or `append`. Use lowercase `zstd`, `zlib` or `uncompressed` without padding. Pass multiple algorithms as a list or tuple in Python. |
| A compression policy required an explicit algorithm argument. | Use `Compression()` for uncompressed transport. Explicit `algorithms=None` raises `TypeError`. Connection-level `compression=None` still leaves compression unconfigured. |
| `Vector.to_numpy()` raised `NotSupportedError` (65556) when NumPy was too old or lacked a callable `frombuffer` or `dtype`. | Catch `ImportError` for these standalone conversion failures. Missing NumPy still raises `ModuleNotFoundError`. Database result decoding keeps its existing provider error mapping. |
| `JSON_VALUE` treated unknown policy strings as type errors. | Use `"null"`, `"error"` or `("default", literal)`. Unknown tokens raise `ValueError`. Wrong types or tuple shapes raise `TypeError`. |
| Some SQL keywords accepted lowercase spellings and empty ordering lists. | Use uppercase keywords and omit `order_by` or pass `None` for no sorting. An empty sequence raises `ValueError`. Clock functions and TIME and DATETIME targets accept `fsp=None`. |
| Type checkers permitted missing operands and empty retry policies. | Supply optional operands in order. Give each `RetryRule` a type or code condition and pass at least one rule to `Retry` or `retry`. A dynamically supplied empty rule sequence still raises `ValueError`. |
| Some native objects exposed default pickle behavior. | Connections, cursors, pools, managed scopes, column references, metadata, TLS snapshots, JSON and custom escape wrappers, SQL expressions and conversion targets reject pickling with `TypeError`. Database exceptions remain pickleable. |
| Pool queues were unlimited by default. | Both `Pool` and `AsyncPool` default to `max_waiting=1000`. Pass `None` for unlimited waiting, 0 for no queue or 1 through 65535 for a finite limit. Use `max_size` from 1 through 65535. |
| Joining a concurrent `open()` could bypass the queue limit. | Warmup followers and waiting acquisitions share the limit. Catch `OperationalError` (65558) for either rejection. `PoolStats.waiting` counts only queued acquisitions. |
| A closed pool could reject `Pool.transaction()` immediately. | Handle `InterfaceError` (65559) on entering the sync or async context. |
| A streaming cursor could report open after connection closure. | Both clients expose `SS*Cursor.closed` as true then. New work and setters fail. Read complete trusted results locally and expect the original failure at its saved boundary. |
| A fragment boundary could join a character-set introducer to a double-quoted string. | Without `ANSI_QUOTES`, binding rejects a splice that joins a recognized `_charset` token directly to the opening double quote. With `ANSI_QUOTES`, double quotes delimit identifiers. |
| A dual-protocol input could bind synchronously. | Both clients raise `TypeError` for an `AsyncIterable` root at every SQL binding entry. For `load_local`, this applies to `args`. The separate source accepts a path or data bytes. |
| Procedure directions accepted mixed case and static checking allowed arbitrary arguments. | Pass one `EscapeInput` row and uppercase `IN`, `OUT` or `INOUT` directions only. An invalid spelling raises `ValueError`. Use literal `None` for OUT. |
| State checks or callbacks could mask invalid fixed arguments. | Validate arguments in declaration order, then combinations. A prepared `load_local` raises `NotSupportedError` (65551) before any path callback. |
| Stage names differed across sync and async operations. | Match `transaction.enter`, `cursor.local_preparation` and `pool.close` at their respective boundaries. Procedure substeps include `cursor.callproc.clear_slots` and `cursor.callproc.retain_output`. |
| Only the root snapshot reliably exposed later failures. | Inspect each node's `additional_errors` and track visited nodes when walking shared or cyclic graphs. |

The meanings of two existing `ProgrammingError` codes clarify when replay is
unsafe. Code 65541 includes a changed `CustomEscape` position while rebinding
a pending row before send. Code 65542 can indicate a parameter mismatch before
execution, **or** missing or unexpected OUT/INOUT values after the server has
already executed a prepared `CALL`. Never infer that a retry is safe from the
code alone.
