# Rust boundaries and public typing

## Domain state and event-loop scheduling

Keep protocol, session and resource decisions in Rust. The core has no Python
dependency. The binding owns Python references and drives domain-specific
state machines for connections, cursors, transactions, pools and retries.
A step consumes a reply or an exception and returns work or a final value.
Only the owning state machine decides when to advance, release a lease or
retire a connection.

Keep [the asyncio bridge](../python/sqlaero/_async_bridge.py) limited to
scheduling. Its hooks have distinct responsibilities.

- `_drive` feeds completions back to the native stepper. Attach a `_PoolWait`
  synchronously before yielding so a grant cannot race ahead of registration.
- `_run` schedules start on the owning loop. Cancellation must cover the gap
  before start, cancel the handle and operation, and wait through repeated
  cancellation while `settling()` holds before completing cancellation.
- `_Waiter(asyncio.Future)` propagates cancellation to native work. Check
  16 frames of stack headroom before local wakeup so recursion failure
  leaves a pending future eligible for a shallow repost.
- `_group` schedules concurrent jobs, respects a shared close timeout,
  preserves completed failures and registers `_consume` as a done callback
  before cancelling pending tasks without waiting for them to finish.
  `_attempts` yields native retry decisions and awaits the requested delays.

Keep all 13 public async classes free of single-underscore bridge members
in release wheels. Dispatch through private module hooks.

## Buffered AsyncCursor reads

A buffered, non-streaming read returns a real coroutine. The single hop
through `async def _local` calls the native buffered reader without network
I/O or another scheduled operation. This keeps `asyncio.create_task` and
other coroutine consumers working. Keep the same cursor-local `Reader`
lease and read position rules for streaming. Only work that needs the
connection may take its command lease. Preserve the result's execution
snapshot across later configuration changes.

## Failure, allocation and garbage collection

Use controlled Tokio spawn and an inner settlement guard. A worker panic
must retire the affected session and surface `InternalError` with code
`65547` (`INTERNAL_STATE`). Ordinary cancellation before send can still
leave the connection reusable. Separate authority to settle from authority
to notify. Retry only the wakeup, with at most three reposts. Never replay
SQL. Exhausting notification attempts must preserve a confirmed outcome.

Release locks before constructing Python exceptions or running code that
can re-enter the binding. Warm cold exception and class metadata during
module initialization. Use [py_util](../crates/sqlaero-python/src/py_util.rs)
for fallible Python construction and boxing. The
[architecture tests](../tests/test_architecture_purity.py)
enforce three production rules through `test_native_allocations_use_warmed_classes`,
`test_native_error_strings_use_fallible_construction` and
`test_native_registration_uses_fallible_helpers`, respectively.

- Use `py_util::py_new` or `py_util::bound_new` unless module initialization
  prewarms the class for direct `Py::new` or `Bound::new` allocation.
- Construct string errors fallibly. Reserve direct `::new_err` for
  `PyStopIteration` and `PyStopAsyncIteration` with `()`, and for
  `PyKeyError` with an owned key in `metadata.rs`.
- In `lib.rs` and `errors.rs`, use fallible registration helpers instead
  of `module.add_class` or `module.add`.

Use checked reservations and the core memory budget for owned buffers.
Recovery guarantees cannot cover infallible `Arc` allocation, Tokio
scheduler allocation or an OS OOM kill.

Expose every strong Python reference to cyclic GC exactly once. Traverse
all three pool storage locations, including idle entries, spare entries
and ready grants awaiting delivery. Include options and the async loop
owner where held. A synchronous physical session has no Python edges.
Each saved `OpenError` has one GC-tracked owner for the captured exception.
Visit the owner wherever the grant resides and its payload only from that
owner. A weak queue sender contributes no strong edge. Clear retained
references on close without dropping Python objects under a lock.

<a id="resource-bounds"></a>

## Resource bounds and accounting

**Table 1. Public rejection and configuration boundaries**

Use the unit and direction in each row. A packet limit applies to a logical
message even when the wire protocol splits it across classic frames.

| Boundary | Accepted range and failure behavior | Source | Related tests |
| --- | --- | --- | --- |
| Send and receive | `max_allowed_packet` and `max_received_packet` each default to 64 MiB and accept 1 B through 1 GiB inclusive. Out-of-range settings raise `ValueError`. Exceeding a configured limit at runtime raises `OperationalError 65538`. A classic frame carries at most `0xffffff` payload bytes. | [connect_options.rs](../crates/sqlaero-python/src/connect_options.rs) `ConnectOptions`, [protocol/framing.rs](../crates/sqlaero-core/src/protocol/framing.rs) `MAX_FRAME_PAYLOAD` | [test_connect_options.py](../tests/test_connect_options.py), [test_streaming_resource_recovery.py](../tests/test_streaming_resource_recovery.py) |
| Result memory | `result_memory_limit` defaults to 256 MiB per result and `total_result_memory_limit` to 512 MiB per connection. Each accepts 1 B through `isize::MAX` bytes. Charge the `Scope` header and live buffer capacities × element widths, including the peak while replacing buffers. Quota exhaustion raises `OperationalError 65538`, allocation failure raises `MemoryError`. | [memory.rs](../crates/sqlaero-core/src/memory.rs) `Scope`, `Buffer`, [connect_options.rs](../crates/sqlaero-python/src/connect_options.rs) `ConnectOptions` | [test_result_allocation_boundaries.py](../tests/test_result_allocation_boundaries.py), [test_connect_options.py](../tests/test_connect_options.py) |
| Statement cache | `statement_cache_size` accepts `0..=4096` and defaults to 64. Zero disables caching. Out-of-range values raise `ValueError` locally before connection. | [connect_options.rs](../crates/sqlaero-python/src/connect_options.rs) `statement_cache_size` | [test_statement_cache.py](../tests/test_statement_cache.py), [test_connect_options.py](../tests/test_connect_options.py) |
| Prepared parameters | At most 65,535 positions. Excess raises `ProgrammingError 65542`. | [error.rs](../crates/sqlaero-core/src/error.rs) `ParameterCount`, [target/mysql/binding/call.rs](../crates/sqlaero-python/src/target/mysql/binding/call.rs) `NativeCall::new` | [target/mysql/binding/call.rs](../crates/sqlaero-python/src/target/mysql/binding/call.rs) (unit tests), [test_binding.py](../tests/test_binding.py) |
| Text CALL | Let `L = max_allowed_packet`. Each final command must fit in `L` or raise `OperationalError 65538`. When sent separately, SET and CALL each deduct their own fixed overhead from `L`. | [target/mysql/binding/call.rs](../crates/sqlaero-python/src/target/mysql/binding/call.rs) `NativeCall::new` | [target/mysql/binding/call_tests.rs](../crates/sqlaero-python/src/target/mysql/binding/call_tests.rs) |
| Ordinary MySQL input containers | A true cycle or more than 64 active container levels raises `DataError 65543`. | [binding/visit.rs](../crates/sqlaero-python/src/target/mysql/binding/visit.rs) `enter_source` | [test_exception_contract.py](../tests/test_exception_contract.py) |
| JSON output | Standalone `json_dumps` and bound `JSON(...)` both allow 64 nested output containers. A 65th raises built-in `ValueError` without a SQLAero code. Standalone serialization uses fallible allocation with no fixed 64 MiB packet cap. A bound request exceeding `max_allowed_packet` raises `OperationalError 65538`. | [json.rs](../crates/sqlaero-core/src/json.rs) `begin`, [target/json/output.rs](../crates/sqlaero-python/src/target/json/output.rs) `json_error` | [test_shared_json_input.py](../tests/test_shared_json_input.py), [test_exception_contract.py](../tests/test_exception_contract.py) |
| MySQL JSON results | With `decode_json=True`, nesting is limited to 200 levels and `jiter` accepts at most 4,300 digits in an integer literal. Excess raises `DataError 65545` during field decoding. | [json.rs](../crates/sqlaero-python/src/json.rs) `MAX_DEPTH` | [test_json.py](../tests/test_json.py), [test_decode_fields.py](../tests/test_decode_fields.py) |
| Pool capacity | `max_size` accepts `1..=65535`. `max_waiting` defaults to 1000 and accepts `0..=65535` or `None` for unlimited waiting. Queued `acquire` calls and concurrent `open()` followers share this limit. A full queue raises `OperationalError 65558`. | [pool.rs](../crates/sqlaero-python/src/pool.rs) `pool_config`, [pool.rs](../crates/sqlaero-core/src/pool.rs) `max_waiting` | [test_pool.py](../tests/test_pool.py), [test_async_pool.py](../tests/test_async_pool.py) |
| Local TLS and RSA material | `MATERIAL_LIMIT` allows 4 MiB each for the client certificate chain, private key and server public key. `CA_LIMIT` allows 32 MiB per CA file or in aggregate per CA directory. `MEMBER_LIMIT` allows 1024 directory candidates. | [transport/tls/materials.rs](../crates/sqlaero-core/src/transport/tls/materials.rs) `prepare_roots`, `prepare_directory_roots` | [test_tls_material_boundaries.py](../tests/test_tls_material_boundaries.py), [test_connect_options.py](../tests/test_connect_options.py) |
| Zstd input | `WindowLogMax(24)` caps the decoder window at 16 MiB. | [transport/compression/engine.rs](../crates/sqlaero-core/src/transport/compression/engine.rs) `decode` | [transport/compression.rs](../crates/sqlaero-core/src/transport/compression.rs) (unit tests) |
| Arrow input | Reject a schema node as soon as its path depth reaches 64. Ordinary MySQL binding raises `DataError 65543`. JSON serialization raises `ValueError` for both standalone and bound output. | [input/arrow/schema.rs](../crates/sqlaero-python/src/input/arrow/schema.rs) `build` | [test_arrow_input.py](../tests/test_arrow_input.py), [test_shared_arrow_input.py](../tests/test_shared_arrow_input.py) |
| Geometry | A point wrapped in 64 nested collections is valid. Count the collection wrappers. | [result/geometry.rs](../crates/sqlaero-core/src/result/geometry.rs) `MAX_GEOMETRY_DEPTH` | [result/geometry.rs](../crates/sqlaero-core/src/result/geometry.rs) (unit tests) |
| Vector | At most 16,383 dimensions or 65,532 bytes. | [result/vector.rs](../crates/sqlaero-core/src/result/vector.rs) `MAX_VECTOR_DIMENSION` | [test_geometry_vector_decode.py](../tests/test_geometry_vector_decode.py) |
| MySQL TIME results | Decode absolute values up to `838:59:59.999999`. This bound applies only to reads and does not constrain input durations. | [result/decode.rs](../crates/sqlaero-core/src/result/decode.rs) `MAX_TIME_HOURS` | [test_decode_fields.py](../tests/test_decode_fields.py), [test_binary_decode_fields.py](../tests/test_binary_decode_fields.py) |
| Async pool close | Concurrent idle-session closes share one budget of `min(connect_timeout, 2.0s)`, or 2 seconds without a connect timeout. | [async_pool.rs](../crates/sqlaero-python/src/async_pool.rs) `PoolFlow::advance` (`PoolPhase::Close`) | [test_async_pool.py](../tests/test_async_pool.py) |

**Table 2. Internal tunable implementation bounds and accounting rules**

These values guide implementation and tuning. They make no public API
guarantees and cannot relax any rejection boundary in Table 1.

| Operation | Current policy | Source | Related tests |
| --- | --- | --- | --- |
| Mixed IN + INOUT text CALL | One staging buffer can hold up to `2L` of fragments for separate SET and CALL requests. Each final request still fits within `L`, including overhead. | [target/mysql/binding/call.rs](../crates/sqlaero-python/src/target/mysql/binding/call.rs) `staging_limit` | [target/mysql/binding/call_tests.rs](../crates/sqlaero-python/src/target/mysql/binding/call_tests.rs) |
| SQL plans | Bypass caching for SQL longer than 65,536 bytes. `MAX_PLAN` is 512 KiB and `MAX_CACHE` is 4 MiB. Charge shared `Arc` storage once. | [session/cache.rs](../crates/sqlaero-core/src/session/cache.rs) `Key::new`, `MAX_PLAN`, `MAX_CACHE` | [test_statement_cache.py](../tests/test_statement_cache.py), [session/cache.rs](../crates/sqlaero-core/src/session/cache.rs) (unit tests) |
| Paging and streaming estimates | Target 64 KiB or 8,192 cells per `RowChunk`. `OWNED_ROW` is 32 KiB. Budget for replacement space, fall back to exact reservations under pressure and reclaim optional slack when possible. | [result/text.rs](../crates/sqlaero-core/src/result/text.rs) `RowChunk`, `OWNED_ROW` | [result/text.rs](../crates/sqlaero-core/src/result/text.rs) (unit tests), [test_streaming_resource_combinations.py](../tests/test_streaming_resource_combinations.py) |
| Zstd output and reuse | Encode with `WindowLog(16)` (64 KiB). Trim idle encoder and decoder contexts when their combined workspace exceeds 2 MiB. | [transport/compression/engine.rs](../crates/sqlaero-core/src/transport/compression/engine.rs) `encode`, [transport/compression.rs](../crates/sqlaero-core/src/transport/compression.rs) `trim_idle` | [transport/compression.rs](../crates/sqlaero-core/src/transport/compression.rs) (unit tests) |
| Control and cooperative work | `CONTROL_FRAME_LIMIT` is 4096 bytes. Cooperative work uses 256 KiB windows and 16 KiB byte checkpoints. | [memory.rs](../crates/sqlaero-core/src/memory.rs) `CONTROL_FRAME_LIMIT`, [control.rs](../crates/sqlaero-python/src/control.rs) `WORK_BYTES`, `bytes` | [memory.rs](../crates/sqlaero-core/src/memory.rs) (unit tests), [test_shared_input_control.py](../tests/test_shared_input_control.py) |
| Previews | `TEXT_LIMIT` is 64 characters, `BINARY_LIMIT` is 32 bytes and `INTEGER_BITS` is 512 bits. Path previews allow 256 characters. | [preview.rs](../crates/sqlaero-python/src/preview.rs) `value`, `path` | [preview.rs](../crates/sqlaero-python/src/preview.rs) (unit tests), [test_shared_input_diagnostics.py](../tests/test_shared_input_diagnostics.py) |
| Saved failures and diagnostic graphs | `SAVED_FAILURE_TEXT_BYTES` budgets 4096 bytes for deferred text. Independently, `MAX_DYNAMIC_NODES` caps dynamic relationship nodes at 4,096. | [errors/saved.rs](../crates/sqlaero-python/src/errors/saved.rs) `SAVED_FAILURE_TEXT_BYTES`, [errors/diagnostics.rs](../crates/sqlaero-python/src/errors/diagnostics.rs) `MAX_DYNAMIC_NODES` | [errors/saved.rs](../crates/sqlaero-python/src/errors/saved.rs) (unit tests), [test_error_diagnostics.py](../tests/test_error_diagnostics.py) |
| Async wakeup | `RETRIES` allows three wakeup reposts only. Check for 16 frames of Python stack headroom. | [async_bridge.rs](../crates/sqlaero-python/src/async_bridge.rs) `RETRIES`, [_async_bridge.py](../python/sqlaero/_async_bridge.py) `_check_wake_stack` | [test_async_bridge.py](../tests/test_async_bridge.py) |
| Idle checkout | Ping at or beyond 500 ms of idle time. | [pool.rs](../crates/sqlaero-core/src/pool.rs) `IDLE_PING_THRESHOLD` | [pool_state_machine.rs](../crates/sqlaero-core/tests/pool_state_machine.rs) |
| Runtime shutdown | Tokio `shutdown_timeout` uses a separate fixed 2-second `TIMEOUT`, independent of the pool close budget. | [async_rt.rs](../crates/sqlaero-python/src/async_rt.rs) `TIMEOUT` | [test_async_runtime.py](../tests/test_async_runtime.py) |

<a id="machine-guards"></a>

## Automated boundary guards

The [architecture tests](../tests/test_architecture_purity.py) check the
following boundaries. Use the function name to select a guard with pytest.

| Guard | What it checks |
| --- | --- |
| `test_exported_arguments_defer_extraction` | Exported entry points defer extraction to ordered validation. |
| `test_local_targets_do_not_construct_library_errors` | Local targets keep library error construction outside their implementation. |
| `test_diagnostic_allocations` | Diagnostic construction follows fallible allocation rules. |
| `test_lock_poisoning_preserves_internal_state` | Poisoned locks preserve the internal-state error classification. |
| `test_io_exits_use_explicit_translation` | I/O exits translate errors explicitly. |
| `test_pickle_source_owners` | Each pickle rejection has the expected source owner. |
| `test_pickle_rejection_uses_the_instance_class` | Runtime rejection identifies the actual instance class. |
| [Binding Clippy configuration](../crates/sqlaero-python/clippy.toml) | Disallow `PyOnceLock` and `OnceLock::get_or_init`. Use `py_util::once_try_init` for fallible initialization. |

Pair these guards with [public typing](../tests/test_public_typing.py),
[entry validation](../tests/test_entry_validation_contract.py) and
[exception contract](../tests/test_exception_contract.py) tests. Check the
[error catalog](../tools/error_catalog.py) with `python -I -B tools/error_catalog.py --check`.
See the [fast-feedback bundles](testing.md#quick-checks) for test selection.

## Serialization

Round-trip `SQLAeroError` and subclasses through pickle protocols 0–5.
Reconstruct through trusted `SQLAeroError.__new__` so narrower subclass
constructors need no special calling convention. Preserve arbitrary-size
integer `code` values as signed little-endian `bytes`. Other synchronous
and asynchronous state objects reject pickling. Their `__reduce_ex__`
must accept any protocol object and raise `TypeError` consistently.

## Public declarations and drift checks

Treat the [installed stub](../python/sqlaero/_sqlaero.pyi) and companion
`.pyi` files as the authority for detailed English documentation.
Keep Rust `///` summaries to one or two English lines retaining essential
constraints. Preserve these rules across the public surface.

- Declare the 42 native async methods with `async def`. Document that
  `inspect.iscoroutinefunction(method) == False` and wrap the awaited
  call in a Python `async def` before applying `@retry`.
- Keep bound `__exit__` and `__aexit__` signatures positional-only as
  `(typ, value, traceback, /)`.
- Set `__module__ == "sqlaero"` for every non-module package-root export.

[Public typing tests](../tests/test_public_typing.py) compare the stub AST
and runtime in both directions across 43 root symbols and public classes.
Update declarations, exports, signatures and summaries together. Check
both missing declarations and unintended runtime additions.

## Wheel isolation

Default wheels must omit `_async_exit_test`, `_async_start`, `_async_loopback`,
`_AsyncPeer` and `_AsyncBatch`. Build destructive fault injection and the
loopback engine only with `--features internal-probes`. Only this wheel may
expose `AsyncConnection._abandon`, `AsyncConnection._retire` and
`AsyncPool._start`. Side-effect-free diagnostics and microbenchmarks used
by [benchmark.py](../tools/benchmark.py) can remain private module exports.

[pytest startup and collection](../tests/conftest.py) check symbol presence
in both directions and partition cases by the `internal_probe` marker.
[Artifact validation](../tools/release_artifacts.py) checks independent
case identities and skip reasons. Keep probe evidence separate in CI and
exclude probe wheels from release artifacts. Follow the
[dual-track procedure](testing.md#release-and-internal-probe-wheels).
