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
[architecture tests](../tests/test_architecture_purity.py#L889-L943)
enforce three production rules.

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
