"""Immutable diagnostic ownership, real Python chains, and safe display."""

import asyncio
from collections.abc import Generator
from contextlib import contextmanager
from importlib import import_module
import multiprocessing
import pickle
import socket
from typing import Any, Self
from threading import Event
from concurrent.futures import ThreadPoolExecutor
import errno
import gc
import threading
from types import FrameType
import tracemalloc
import weakref

import pytest
import sqlaero
from sqlaero import Connection, errors
from sqlaero.errors import ErrorInfo, SQLAeroError

from tests._native_signal import NativeAlarm
from tests._support.loopback import connection as _connection
from tests._support.wire import IN_TRANSACTION as _IN_TRANSACTION, ok as _ok, request as _request, send as _send


def test_async_cursor_busy_stage() -> None:
    from tests._support.commands import expect_command, quit_only
    from tests._support.loopback import capture
    from tests._support.timing import wait_until_async

    received = Event()
    release = Event()

    def server(peer: socket.socket) -> None:
        expect_command(peer, b"\x03DO 1")
        received.set()
        assert release.wait(5)
        _send(peer, [_ok(2)])
        quit_only(peer)

    async def run() -> None:
        async with sqlaero.aconnect(settings) as connection:
            cursor = connection.cursor()
            task = asyncio.create_task(cursor.execute("DO 1"))
            try:
                await wait_until_async(received.is_set)
                for action, stage in ((lambda: cursor.execute("DO 2"), "cursor.execute"),
                                      (cursor.fetchone, "cursor.fetchone")):
                    with pytest.raises(errors.InterfaceBusyError) as caught:
                        await action()
                    assert caught.value.code == 65546
                    assert caught.value.error_info.stage == stage
            finally:
                release.set()
                await task

    with capture(server) as settings:
        asyncio.run(run())


@pytest.mark.parametrize('subclass', [False, True], ids=['server-error', 'native-subclass'])
def test_native_secondary_keeps_its_details_on_a_builtin_primary(subclass: bool) -> None:
    display_calls = 0

    class Secondary(SQLAeroError):
        def __str__(self) -> str:
            nonlocal display_calls
            display_calls += 1
            raise AssertionError('overridden display must not run')

    detail = 'original rollback failure'
    secondary = Secondary(detail, code=1644, is_server_error=True)
    primary = RuntimeError('business failure') if subclass else ValueError('business failure')

    response = None if subclass else b'\xff\x6c\x06#45000' + detail.encode()
    with rollback_failure_peer(response) as (connection, rollback_received):
        context = connection.transaction()

        fired = False

        def interrupt(_signum: int, frame: FrameType | None) -> None:
            nonlocal fired
            if not fired and rollback_received.is_set() and frame is not None and frame.f_code is exit_scope.__code__:
                fired = True
                alarm.cancel()
                raise secondary

        def exit_scope() -> bool:
            return context.__exit__(type(primary), primary, None)

        context.__enter__()
        if subclass:
            alarm = NativeAlarm(interrupt)
            try:
                alarm.start(0.002, 0.002, wait_ready=True)
                assert exit_scope() is False
            finally:
                alarm.close()
        else:
            assert exit_scope() is False

        assert primary.__notes__ == [
            ("ROLLBACK outcome is unknown. Sending began without complete confirmation. No rollback was replayed."
             if subclass else "The server returned an error for ROLLBACK. Rollback was not confirmed."),
            f"Additional failure at transaction.rollback: 'Server Error [1644]: {detail}'",
        ]
        assert display_calls == 0


def _interrupt_rollback_with(
    primary: Exception, secondary: SQLAeroError, *, measure_memory: bool = False,
) -> int:
    with rollback_failure_peer(None) as (connection, rollback_received):
        context = connection.transaction()

        def exit_scope() -> bool:
            return context.__exit__(type(primary), primary, None)

        def interrupt(_signum: int, frame: FrameType | None) -> None:
            if rollback_received.is_set() and frame is not None and frame.f_code is exit_scope.__code__:
                alarm.cancel()
                raise secondary

        context.__enter__()
        alarm = NativeAlarm(interrupt)
        try:
            alarm.start(0.002, 0.002, wait_ready=True)
            if measure_memory:
                # Freeing pre-existing objects must not offset new allocations.
                tracemalloc.clear_traces()
                assert exit_scope() is False
                return tracemalloc.get_traced_memory()[1]
            assert exit_scope() is False
            return 0
        finally:
            alarm.close()


def test_native_secondary_is_captured_without_entering_overridden_display() -> None:
    display_calls = 0

    class Secondary(SQLAeroError):
        def __str__(self) -> str:
            nonlocal display_calls
            display_calls += 1
            raise AssertionError('overridden display must not run')

    primary = SQLAeroError('business failure')
    builtin = RuntimeError('business failure')
    with_cause = Secondary('rollback failure', code=1644, is_server_error=True)
    with_cause.__cause__ = ValueError('original rollback cause')
    _interrupt_rollback_with(primary, with_cause)
    _interrupt_rollback_with(builtin, Secondary('rollback failure', code=1644, is_server_error=True))

    additional, = primary.error_info.additional_errors
    assert additional.stage == 'transaction.rollback'
    assert additional.exception_type is Secondary and additional.code == 1644
    assert additional.is_server_error is True and additional.message == 'rollback failure'
    assert additional.cause is not None and additional.cause.message == 'original rollback cause'
    assert additional.traceback is not None and 'Server Error [1644]: rollback failure' in additional.traceback
    assert primary.__notes__ == builtin.__notes__ == [
        "ROLLBACK outcome is unknown. Sending began without complete confirmation. No rollback was replayed.",
        "Additional failure at transaction.rollback: 'Server Error [1644]: rollback failure'",
    ]
    assert display_calls == 0
    outer = SQLAeroError("outer")
    outer.__cause__ = outer.__context__ = primary
    nested = outer.error_info.cause
    assert nested is not None and nested is outer.error_info.context
    assert nested.additional_errors[0] is additional
    print('native secondary: display calls=0, additional errors=1, stage/fields/chain verified')


@pytest.mark.parametrize('wide_code', [False, True], ids=['wide-message', 'wide-code'])
def test_native_secondary_note_and_snapshot_bound_capture_allocation(wide_code: bool) -> None:
    was_tracing = tracemalloc.is_tracing()
    try:
        if was_tracing:
            # clear_traces would erase the caller's allocation history.
            from pathlib import Path
            import subprocess
            import sys
            from tests._native_signal import private_console_options

            subprocess.run(
                [sys.executable, '-I', '-B', '-c',
                 'import sys; sys.path.insert(0, sys.argv[1]); '
                 'from tests.test_error_diagnostics import _check_capture_allocation; '
                 '_check_capture_allocation(sys.argv[2] == "True")',
                 str(Path(__file__).parent.parent), str(wide_code)],
                **private_console_options(), check=True, timeout=30,
            )
        else:
            _check_capture_allocation(wide_code)
    finally:
        assert tracemalloc.is_tracing() is was_tracing


def _check_capture_allocation(wide_code: bool) -> None:
    code = 1 << 1_000_000 if wide_code else 1644
    message = '🙂' * 1_000_000 + 'omitted tail'
    primary = SQLAeroError('business failure')
    builtin = RuntimeError('business failure')
    # Change allocator hooks only outside both peer and alarm lifetimes.
    assert not tracemalloc.is_tracing()
    tracemalloc.start()
    try:
        builtin_peak = _interrupt_rollback_with(
            builtin, SQLAeroError(message, code=code, is_server_error=True), measure_memory=True,
        )
        native_peak = _interrupt_rollback_with(
            primary, SQLAeroError(message, code=code, is_server_error=True), measure_memory=True,
        )
    finally:
        tracemalloc.stop()
    print(f'capture peak (wide_code={wide_code}): builtin={builtin_peak} B, native={native_peak} B')

    prefix = 'Server Error [code too large to summarize]: ' if wide_code else 'Server Error [1644]: '
    preview = prefix + '🙂' * (64 - len(prefix))
    assert primary.__notes__ == builtin.__notes__ == [
        "ROLLBACK outcome is unknown. Sending began without complete confirmation. No rollback was replayed.",
        f"Additional failure at transaction.rollback: {preview!r} [truncated original text]",
    ]
    additional, = primary.error_info.additional_errors
    assert additional.stage == 'transaction.rollback'
    assert additional.code == code and additional.message == message
    # The wide code snapshot owns its exact binary Python int. Neither case
    # may create a four-megabyte Unicode display during capture.
    assert max(builtin_peak, native_peak) < 500_000
    if not wide_code:
        assert native_peak < 10 * max(builtin_peak, 4096)


def test_manual_snapshot_fields_are_immutable_and_message_stays_lossless() -> None:
    error = SQLAeroError('é\udcff\n\x00', code=123, is_server_error=False)
    info = error.error_info
    assert isinstance(info, ErrorInfo) and error.error_info is info
    assert info.message == error.message and info.code == error.code
    assert info.is_server_error is False and info.exception_type is SQLAeroError
    assert info.stage is None and info.native_type is None and info.os_errno is None
    assert info.cause is None and info.context is None and not info.suppress_context
    assert info.traceback is None and info.notes == () and info.additional_errors == ()
    assert '\n' not in str(info) and '\\n' in str(info) and '\\x00' in str(info)
    assert 'is_server_error=False' in str(info)
    assert repr(info).startswith('ErrorInfo(stage=None, exception_type=sqlaero.errors.SQLAeroError,')
    with pytest.raises(TypeError):
        ErrorInfo()  # type: ignore[call-arg]
    for field in ('stage', 'exception_type', 'native_type', 'message', 'code', 'os_errno',
                  'is_server_error', 'cause', 'context', 'suppress_context', 'traceback',
                  'notes', 'additional_errors'):
        with pytest.raises(AttributeError):
            setattr(info, field, None)


def chained_snapshot(suppressed: bool = False) -> ErrorInfo:
    """Capture a genuine raised chain while the handling frames are active."""
    try:
        raise FileNotFoundError(errno.ENOENT, 'a missing path')
    except OSError as cause:
        try:
            if suppressed:
                raise SQLAeroError('outer') from None
            raise SQLAeroError('outer') from cause
        except SQLAeroError as error:
            error.add_note('captured first')
            info = error.error_info
            error.add_note('later user edit is not watched')
            assert error.error_info is info
            return info


def test_real_explicit_context_shared_node_and_lazy_frozen_traceback() -> None:
    info = chained_snapshot()
    assert info.cause is not None and info.cause is info.context
    assert info.suppress_context
    assert info.cause.exception_type is FileNotFoundError
    assert info.cause.os_errno == errno.ENOENT and info.cause.code is None
    assert info.cause.is_server_error is None
    assert info.notes == ('captured first',)
    rendered = info.traceback
    assert rendered is not None and info.traceback is rendered
    assert 'chained_snapshot' in rendered and 'direct cause' in rendered
    assert rendered.index('FileNotFoundError') < rendered.index('sqlaero.errors.SQLAeroError')
    assert 'captured first' in rendered and 'later user edit' not in rendered
    assert info.additional_errors is info.additional_errors


def test_from_none_keeps_actual_context_but_suppresses_it_in_display() -> None:
    info = chained_snapshot(True)
    assert info.cause is None and info.context is not None and info.suppress_context
    assert info.traceback is not None and 'FileNotFoundError' not in info.traceback


def cycle_snapshot() -> tuple[weakref.ReferenceType[ErrorInfo], weakref.ReferenceType[ErrorInfo]]:
    """Create actual cyclic exception relationships, then release originals."""
    root = SQLAeroError('cycle root')
    cause = ValueError('cycle cause')
    root.__cause__ = cause
    root.__context__ = cause
    cause.__context__ = root
    try:
        raise root
    except SQLAeroError as error:
        info = error.error_info
        assert info.cause is not None and info.cause is info.context
        assert info.cause.context is info
        rendered = info.traceback
        assert rendered is not None and '[cycle in captured exception chain]' in rendered
        assert info.traceback is rendered
        return weakref.ref(info), weakref.ref(info.cause)


def test_real_cycle_is_preserved_display_terminates_and_graph_is_collectible() -> None:
    first, second = cycle_snapshot()
    gc.collect()
    assert first() is None and second() is None


class Payload:
    """A weak-referenceable local that must not be retained by stack capture."""


def snapshot_without_local_ownership() -> tuple[ErrorInfo, weakref.ReferenceType[Payload]]:
    payload = Payload()
    reference = weakref.ref(payload)
    try:
        raise SQLAeroError('no frame locals')
    except SQLAeroError as error:
        return error.error_info, reference


def test_snapshot_retains_no_live_frames_exception_or_local_payload() -> None:
    info, reference = snapshot_without_local_ownership()
    gc.collect()
    assert reference() is None
    assert info.traceback is not None and 'snapshot_without_local_ownership' in info.traceback


def test_distinct_cause_context_and_notes_are_independent() -> None:
    root = SQLAeroError('root')
    root.__cause__ = ValueError('explicit')
    root.__context__ = RuntimeError('background')
    info = root.error_info
    assert info.cause is not None and info.context is not None and info.cause is not info.context
    assert info.cause.message == 'explicit' and info.context.message == 'background'
    assert info.additional_errors == ()
    # Mutating an original later cannot rewrite a published immutable node.
    root.__cause__.args = ('changed',)
    assert info.cause.message == 'explicit'


def test_representative_full_traceback_matches_python_and_summary_is_stable() -> None:
    import traceback
    try:
        raise ValueError('inner value')
    except ValueError as cause:
        try:
            raise SQLAeroError('outer value', code=1213, is_server_error=True) from cause
        except SQLAeroError as error:
            error.add_note('one diagnostic note')
            expected = ''.join(traceback.format_exception(error))
            assert error.error_info.traceback == expected
    plain = SQLAeroError('plain').error_info
    assert str(plain) == 'SQLAeroError [stage=None, code=None, is_server_error=None]: plain'
    assert repr(plain) == ("ErrorInfo(stage=None, exception_type=sqlaero.errors.SQLAeroError, "
                           "native_type=None, code=None, os_errno=None, is_server_error=None, message='plain')")


def test_traceback_keeps_full_names_while_summaries_preview_each_component() -> None:
    import traceback

    class Failure(SQLAeroError):
        pass

    module = '界' * 64
    name = '🙂' * 64
    Failure.__module__ = module + 'ModuleTail'
    Failure.__qualname__ = name + 'ClassTail'
    try:
        raise Failure('business' * 32)
    except Failure as error:
        error.add_note('diagnostic' * 32)
        info = error.error_info
        expected = ''.join(traceback.format_exception(error))
        assert Failure.__module__ + '.' + Failure.__qualname__ in expected
        assert info.traceback == expected
        assert str(info).startswith(name + '… ')
        assert module + '….' + name + '…,' in repr(info)


@pytest.mark.parametrize('reject', [False, True])
def test_exception_labels_use_intrinsic_names_through_the_cause_chain(reject: bool) -> None:
    calls: list[str] = []

    class Meta(type):
        def __getattribute__(cls, name: str) -> Any:
            if name in ('__module__', '__qualname__'):
                calls.append(name)
                if reject:
                    raise RuntimeError('type lookup hook')
                return 'forged'
            return super().__getattribute__(name)

    class Name(str):
        def __str__(self) -> str:
            calls.append('str')
            return 'forged'

    class Root(SQLAeroError, metaclass=Meta):
        pass

    class Cause(Exception, metaclass=Meta):
        pass

    Root.__qualname__ = Name('Root')
    Cause.__qualname__ = Name('Cause')
    Root.__module__ = Cause.__module__ = Name('real\nmodule')
    root = Root('outer')
    try:
        raise Cause('inner')
    except Cause as cause:
        try:
            raise root from cause
        except Root:
            pass

    info = root.error_info
    assert info.cause is not None
    for node, name in ((info, 'Root'), (info.cause, 'Cause')):
        assert str(node).startswith(name + ' ')
        assert r'real\nmodule.' + name in repr(node)
        assert node.traceback is not None and 'real\nmodule.' + name in node.traceback
    assert info.traceback is not None and 'real\nmodule.Cause: inner' in info.traceback
    assert calls == []


def test_unqualified_summary_does_not_require_a_string_module() -> None:
    class Failure(SQLAeroError):
        pass

    Failure.__qualname__ = 'Failure'
    setattr(Failure, '__module__', None)
    info = Failure('business').error_info
    assert str(info).startswith('Failure ')
    with pytest.raises(TypeError):
        repr(info)


def test_concurrent_cold_snapshot_reads_return_the_same_published_object() -> None:
    from concurrent.futures import ThreadPoolExecutor
    from threading import Barrier

    capturing = Barrier(2)

    class SharedFailure(Exception):
        """Make both readers enter capture before either can publish."""

        def __str__(self) -> str:
            capturing.wait(timeout=5)
            return super().__str__()

    error = SQLAeroError('shared capture')
    error.__cause__ = SharedFailure('concurrent cause')
    with ThreadPoolExecutor(max_workers=2) as executor:
        first = executor.submit(lambda: error.error_info)
        second = executor.submit(lambda: error.error_info)
        first_info = first.result(timeout=10)
        second_info = second.result(timeout=10)
    assert first_info is second_info and error.error_info is first_info


def test_concurrent_traceback_reads_return_the_same_published_text(monkeypatch: pytest.MonkeyPatch) -> None:
    from concurrent.futures import ThreadPoolExecutor
    from threading import Barrier
    import traceback

    info = chained_snapshot()
    formatting = Barrier(2)
    original = traceback.StackSummary.format

    def synchronized_format(stack: traceback.StackSummary) -> list[str]:
        formatting.wait(timeout=5)
        return original(stack)

    monkeypatch.setattr(traceback.StackSummary, 'format', synchronized_format)
    with ThreadPoolExecutor(max_workers=2) as executor:
        first = executor.submit(lambda: info.traceback)
        second = executor.submit(lambda: info.traceback)
        first_text = first.result(timeout=10)
        second_text = second.result(timeout=10)
    assert first_text is not None and first_text is second_text
    assert info.traceback is first_text


@pytest.mark.parametrize('kind', ['notes', 'metadata', 'retry-rule', 'error-code', 'escape', 'config'])
def test_shared_boundary_tuple_allocation_failure_preserves_memory_error(kind: str) -> None:
    """Exercise final construction and all four integer-input boundaries."""
    from pathlib import Path
    import subprocess
    import sys

    source = r'''
import _testcapi
from collections.abc import Callable
from functools import partial
import sys
from typing import Any
sys.path.insert(0, TEST_HELPERS)
from tests._support.wire import column, packets
from sqlaero import connect
from sqlaero._sqlaero import _prepare_encoder, _rows_from_packets
from sqlaero.errors import SQLAeroError
from sqlaero.retry import RetryRule

kind: str = KIND
types: tuple[type[Exception], ...] = (Exception,) * 32
codes: tuple[int, ...] = (*range(1000, 1030), 1 << 200, -(1 << 200))
whole: slice = slice(None)
enable = _testcapi.set_nomemory
disable = _testcapi.remove_mem_hooks

class ReadyFailure(SQLAeroError):
    def __str__(self) -> str:
        return 'ready'

def prepare() -> Callable[[], Any]:
    if kind == 'notes':
        error = ReadyFailure('notes')
        error.__notes__ = ['a'] * 32
        return lambda: error.error_info
    if kind == 'metadata':
        columns = _rows_from_packets(packets([column(f'c{index}') for index in range(32)], [])).columns
        get = columns.__getitem__
        return lambda: get(whole)
    if kind == 'error-code':
        return lambda: SQLAeroError('code', code=codes[-1])
    if kind == 'escape':
        encode = _prepare_encoder().encode
        return lambda: encode(codes[-2])
    if kind == 'config':
        # Invoke the C entry directly: an extra Python lambda frame can itself
        # lose an error during CPython's fault-injected frame cleanup.
        return partial(connect, user='unopened', connect_timeout=codes[-2])
    return lambda: RetryRule(error_types=types, error_codes=codes)

def injected(operation: Callable[[], Any], offset: int) -> tuple[bool, Any]:
    try:
        enable(offset, offset + 1)
        try:
            result = operation()
        finally:
            disable()
    except MemoryError:
        return True, None
    except ValueError as error:
        if kind != 'config':
            raise
        return False, error
    return False, result

def verify(result: Any) -> None:
    if kind == 'notes':
        assert result.notes == ('a',) * 32
    elif kind == 'metadata':
        assert len(result) == 32
    elif kind == 'error-code':
        assert result.code == codes[-1] and type(result.code) is int
    elif kind == 'escape':
        encoded = result.to_bytes()
        assert encoded == str(codes[-2]).encode()
    elif kind == 'config':
        assert isinstance(result, ValueError)
        assert 'connect_timeout' in str(result) and 'represented safely' in str(result)
    else:
        assert result.error_types == types and result.error_codes == codes

failures: int = 0
for offset in range(96):
    operation = prepare()
    failed, result = injected(operation, offset)
    if not failed:
        verify(result)
    failures += int(failed)
assert failures > 0
if kind == 'config':
    try:
        prepare()()
    except ValueError as error:
        verify(error)
    else:
        raise AssertionError('oversized timeout did not fail before connecting')
else:
    verify(prepare()())
print('shared boundary allocation failures propagated as MemoryError:', failures)
'''
    source = source.replace('KIND', repr(kind)).replace('TEST_HELPERS', repr(str(Path(__file__).resolve().parent.parent)))
    result = subprocess.run([sys.executable, '-I', '-B', '-'], input=source, text=True,
                            capture_output=True, timeout=20, check=False)
    assert result.returncode == 0, result.stdout + result.stderr
    assert 'propagated as MemoryError' in result.stdout


@pytest.mark.parametrize('kind', [
    'invalid-error', 'invalid-timeout', 'snapshot-stack', 'traceback',
    'display', 'repr', 'retry-defaults', 'unsupported-input', 'client-error',
    'integer-subclass', 'container-depth',
])
def test_public_failure_boundaries_never_panic_on_one_allocation_failure(
    kind: str,
) -> None:
    """Use isolated single faults, with callables and values prepared beforehand."""
    import subprocess
    import sys

    source = r'''
import _testcapi
from collections.abc import Callable
from functools import partial
import gc
import tokenize
import traceback
from typing import Any
from sqlaero import connect, _sqlaero
from sqlaero.errors import ErrorInfo, SQLAeroError
from sqlaero.retry import Retry, RetryRule

kind: str = KIND
enable = _testcapi.set_nomemory
disable = _testcapi.remove_mem_hooks
call_with_nomemory = getattr(_testcapi, 'call_with_nomemory', None)
rule = RetryRule(error_types=ValueError)
encoder = _sqlaero._prepare_encoder()
unknown = object()
deep = 7
for _ in range(65):
    deep = [deep]
extract_stack = traceback.StackSummary.extract
format_stack = traceback.StackSummary.format

class SmallWidth(int):
    def bit_length(self) -> int:
        return 0

large_subclass = SmallWidth(1 << 200)

def prepare() -> Callable[[], Any]:
    if kind == 'invalid-error':
        return partial(SQLAeroError, 42)
    if kind == 'invalid-timeout':
        return partial(connect, user='unopened', connect_timeout=0)
    if kind == 'retry-defaults':
        return partial(Retry, rule)
    if kind == 'unsupported-input':
        return partial(encoder.encode, unknown)
    if kind == 'client-error':
        return partial(_sqlaero._encode_scalar, 'oversized', limit=1)
    if kind == 'integer-subclass':
        return partial(SQLAeroError, code=large_subclass)
    if kind == 'container-depth':
        return partial(encoder.encode, deep)
    try:
        raise SQLAeroError('allocation boundary', code=123)
    except SQLAeroError as caught:
        error = caught
    if kind == 'snapshot-stack':
        # Isolate our native boundary's allocation failures. Older CPython can
        # corrupt a Python frame while injecting OOM inside StackSummary.extract
        # (also reproducible with decimal + traceback and no SQLAero import).
        # Real stack extraction and original provider errors have separate tests.
        summary = extract_stack(traceback.walk_tb(error.__traceback__),
                                capture_locals=False, lookup_lines=False)
        def prepared_stack(*args: Any, **kwargs: Any) -> traceback.StackSummary:
            return summary
        traceback.StackSummary.extract = prepared_stack
        return partial(getattr, error, 'error_info')
    if kind == 'traceback':
        # Prepare the real stdlib provider outside native allocation injection.
        # CPython's free-threaded PyList_New OOM path can itself crash while
        # traceback lazily imports its formatting dependencies (gh-152125).
        # The native getter remains cold; provider exceptions are tested below.
        summary = extract_stack(traceback.walk_tb(error.__traceback__),
                                capture_locals=False, lookup_lines=False)
        lines = format_stack(summary)
        def prepared_format(
            _self: traceback.StackSummary, *args: Any, **kwargs: Any,
        ) -> list[str]:
            return lines
        traceback.StackSummary.format = prepared_format
    info = error.error_info
    if kind == 'traceback':
        return partial(getattr, info, 'traceback')
    return partial(repr if kind == 'repr' else str, info)

def verify(result: Any) -> None:
    if kind == 'retry-defaults':
        assert isinstance(result, Retry) and result.wait_interval == 1.0
    elif kind == 'integer-subclass':
        assert isinstance(result, SQLAeroError) and result.code == 1 << 200
    elif kind == 'snapshot-stack':
        assert isinstance(result, ErrorInfo) and result.message == 'allocation boundary'
        assert result.code == 123
    else:
        assert isinstance(result, str) and 'allocation boundary' in result

failures = 0
successes = 0
for offset in range(256 if kind == 'traceback' else 48):
    gc.collect()
    operation = prepare()
    try:
        if call_with_nomemory is not None:
            # The C helper removes hooks before returning to Python bytecode.
            result = call_with_nomemory(offset, offset + 1, operation)
        else:
            enable(offset, offset + 1)
            try:
                result = operation()
            finally:
                disable()
    except MemoryError:
        failures += 1
    except SQLAeroError as error:
        assert (kind == 'client-error' and error.code == 65538) or (kind == 'container-depth' and error.code == 65543)
        assert error.is_server_error is False
    except (TypeError, ValueError) as error:
        if kind in ('invalid-error', 'unsupported-input'):
            assert type(error) is TypeError
        elif kind == 'invalid-timeout':
            assert type(error) is ValueError and 'connect_timeout' in str(error)
        else:
            raise
    else:
        verify(result)
        successes += 1
assert failures > 0
if kind == 'traceback':
    assert successes > 0, 'the bounded scan never reached the successful native path'
operation = prepare()
if kind in ('invalid-error', 'invalid-timeout', 'unsupported-input', 'client-error', 'container-depth'):
    try:
        operation()
    except (TypeError, ValueError, SQLAeroError):
        pass
    else:
        raise AssertionError('invalid input unexpectedly succeeded')
else:
    verify(operation())
print('allocation boundary preserved:', kind, failures, successes)
'''.replace('KIND', repr(kind))
    result = subprocess.run([sys.executable, '-I', '-B', '-'], input=source.encode('utf-8'),
                            capture_output=True, timeout=30, check=False)
    assert result.returncode == 0, (result.stdout + result.stderr).decode('utf-8', 'replace')
    assert b'allocation boundary preserved:' in result.stdout


@pytest.mark.parametrize('failure_type', [MemoryError, KeyboardInterrupt, RuntimeError])
@pytest.mark.parametrize('provider', ['extract', 'format'])
def test_real_stack_provider_failure_preserves_original_and_allows_retry(
    monkeypatch: pytest.MonkeyPatch, failure_type: type[BaseException], provider: str,
) -> None:
    """A provider's own exception stays distinct from our allocation failures."""
    import traceback
    from typing import Any

    try:
        raise SQLAeroError('actual stack provider', code=123)
    except SQLAeroError as caught:
        error = caught
    snapshot = error.error_info if provider == 'format' else None
    original = failure_type('original stack provider failure')

    def fail(*args: Any, **kwargs: Any) -> Any:
        raise original

    with monkeypatch.context() as patch:
        patch.setattr(traceback.StackSummary, provider, fail)
        with pytest.raises(failure_type) as received:
            if snapshot is None:
                _ = error.error_info
            else:
                _ = snapshot.traceback
        assert received.value is original
    info = error.error_info
    if snapshot is not None:
        assert info is snapshot
    assert info.message == 'actual stack provider' and info.code == 123
    assert info.traceback is not None and 'test_real_stack_provider_failure' in info.traceback


def test_unsigned_integer_fallback_preserves_the_original_memory_error() -> None:
    """An expected unsigned overflow must not hide its message-allocation OOM."""
    import subprocess
    import sys

    source = r'''
import _testcapi
from functools import partial
from sqlaero._sqlaero import _prepare_encoder

value = 1 << 200
expected = str(value).encode('ascii')
operation = partial(_prepare_encoder().encode, value)
enable = _testcapi.set_nomemory
disable = _testcapi.remove_mem_hooks
encoded = operation().to_bytes()
assert encoded == expected
try:
    try:
        # All arguments, native entry and caches are ready. The first Python
        # allocation is the unsigned-conversion overflow message, not a lambda
        # frame or conversion of the final native result to Python bytes.
        enable(0, 1)
        operation()
    finally:
        disable()
except MemoryError:
    pass
else:
    raise AssertionError('unsigned fallback swallowed the allocation failure')
encoded = operation().to_bytes()
assert encoded == expected
print('unsigned fallback preserved MemoryError and recovered')
'''
    result = subprocess.run([sys.executable, '-I', '-B', '-'], input=source, text=True,
                            capture_output=True, timeout=20, check=False)
    assert result.returncode == 0, result.stdout + result.stderr
    assert 'preserved MemoryError and recovered' in result.stdout


@pytest.mark.parametrize('number', [-(1 << 300), -(1 << 200), -(1 << 64), -(1 << 31),
                                  -129, -128, -1, 0, 1, 127, 128, 1 << 31,
                                  1 << 64, 1 << 200, 1 << 300])
def test_integer_inputs_keep_signed_precision_and_intenum_normalization(number: int) -> None:
    from enum import IntEnum
    from sqlaero.retry import RetryRule

    class Code(IntEnum):
        ACTUAL = number

    error = SQLAeroError(code=Code.ACTUAL)
    rule = RetryRule(error_codes=Code.ACTUAL)
    codes = rule.error_codes
    assert error.code == number and type(error.code) is int
    assert codes is not None and codes == (number,) and type(codes[0]) is int


@pytest.mark.parametrize('boundary', ['error-code', 'retry-rule'])
def test_integer_subclass_bit_length_errors_are_ignored(boundary: str) -> None:
    from sqlaero.retry import RetryRule

    original = MemoryError('original integer method failure')

    class Code(int):
        def bit_length(self) -> int:
            raise original

    value = Code(-(1 << 200))

    if boundary == 'error-code':
        assert SQLAeroError(code=value).code == int(value)
    else:
        assert RetryRule(error_codes=value).error_codes == (int(value),)


@pytest.mark.parametrize('number', [0, 123, -123, 1 << 200, -(1 << 200)])
@pytest.mark.parametrize('reported', ['zero', 'short', 'actual'])
def test_integer_subclass_width_cannot_change_the_actual_error_code(number: int, reported: str) -> None:
    from sqlaero.retry import Retry, RetryRule

    calls: list[int] = []

    class Code(int):
        def bit_length(self) -> int:
            calls.append(1)
            return {'zero': 0, 'short': 1, 'actual': int.bit_length(self)}[reported]

        def __int__(self) -> int:
            raise AssertionError('code normalization must not call a replacement __int__')

    error = SQLAeroError(code=Code(number))
    assert error.code == number and type(error.code) is int
    rule = RetryRule(error_codes=Code(number))
    assert rule.error_codes == (number,)
    assert not calls
    count = 0
    primary = SQLAeroError(code=number)
    with pytest.raises(SQLAeroError) as caught:
        for attempt in Retry(rule, max_attempts=2, wait_interval=0):
            with attempt:
                count += 1
                raise primary
    assert count == 2 and caught.value is primary


def test_integer_subclass_signed_attempt_preserves_capacity_boundaries() -> None:
    """A bounded native attempt must fully fit or use the exact large fallback."""
    import sys
    from sqlaero.retry import RetryRule

    calls: list[int] = []

    class Code(int):
        def bit_length(self) -> int:
            calls.append(1)
            return reported

        def __int__(self) -> int:
            raise AssertionError('normalization must not invoke a replacement __int__')

    for reported in [0, 63, 255, 256, sys.maxsize]:
        for bits in [63, 255]:
            for number in [-(1 << bits) - 1, -(1 << bits), -(1 << bits) + 1,
                           (1 << bits) - 1, 1 << bits, (1 << bits) + 1]:
                calls.clear()
                error = SQLAeroError(code=Code(number))
                rule = RetryRule(error_codes=Code(number))
                assert error.code == number and rule.error_codes == (number,)
                assert not calls


@pytest.mark.parametrize('returned', [None, 'not-an-integer', -1])
@pytest.mark.parametrize('boundary', ['error-code', 'retry-rule'])
def test_invalid_subclass_width_results_are_ignored(returned: object, boundary: str) -> None:
    from sqlaero.retry import RetryRule

    class Code(int):
        def bit_length(self) -> object:  # type: ignore[override]
            return returned

    value = Code(123)
    if boundary == 'error-code':
        assert SQLAeroError(code=value).code == 123
    else:
        assert RetryRule(error_codes=value).error_codes == (123,)


def test_snapshot_graph_stays_private_until_all_relationships_are_complete() -> None:
    """GC inspection must not expose nodes which capture will still mutate."""
    import subprocess
    import sys

    source = r'''
import gc
from threading import Event, Thread
from typing import Any
from sqlaero.errors import ErrorInfo, SQLAeroError

cause_started, allow_cause = Event(), Event()
reader_borrowed, allow_reader = Event(), Event()
capture_done, watch = Event(), Event()
failures: list[BaseException] = []
finished: list[ErrorInfo] = []

class RootType(type):
    def __getattribute__(cls, name: str) -> Any:
        if name == '__qualname__' and watch.is_set():
            reader_borrowed.set()
            if not allow_reader.wait(5):
                raise AssertionError('diagnostic reader was not released')
        return super().__getattribute__(name)

class Root(SQLAeroError, metaclass=RootType):
    pass

class Cause(Exception):
    def __str__(self) -> str:
        cause_started.set()
        if not allow_cause.wait(5):
            raise AssertionError('cause capture was not released')
        return 'private cause'

root = Root('construction-private-root')
root.__cause__ = Cause()

def capture() -> None:
    try:
        finished.append(root.error_info)
    except BaseException as error:
        failures.append(error)
    finally:
        capture_done.set()

thread = Thread(target=capture, daemon=True)
reader: Thread | None = None
thread.start()
try:
    if not cause_started.wait(5):
        raise AssertionError('capture did not reach its Python cause boundary')
    partial = [value for value in gc.get_objects()
               if type(value) is ErrorInfo and value.message == 'construction-private-root']
    if partial:
        watch.set()
        reader = Thread(target=lambda: repr(partial[0]), daemon=True)
        reader.start()
        if not reader_borrowed.wait(5):
            raise AssertionError('partial diagnostic could not be observed')
    allow_cause.set()
    if not capture_done.wait(5):
        raise AssertionError('capture did not complete')
finally:
    allow_cause.set()
    allow_reader.set()
    thread.join(5)
    if reader is not None:
        reader.join(5)
assert not partial, 'GC exposed an ErrorInfo whose relationships were still being written'
assert not failures, [(type(error).__name__, str(error)) for error in failures]
assert len(finished) == 1 and finished[0].cause is not None
assert finished[0].cause.message == 'private cause' and finished[0].context is None
assert gc.is_tracked(finished[0]) and gc.is_tracked(finished[0].cause)
print('snapshot graph published only after all relationship writes')
'''
    result = subprocess.run([sys.executable, '-I', '-B', '-'], input=source, text=True,
                            capture_output=True, timeout=20, check=False)
    assert result.returncode == 0, result.stdout + result.stderr
    assert 'graph published only after all relationship writes' in result.stdout


def test_failed_snapshot_capture_releases_a_partly_constructed_cycle() -> None:
    class CaptureStopped(Exception):
        """Abort after capture has already formed a root/cause cycle."""

    class BrokenContext(Exception):
        def __getattribute__(self, name: str) -> object:
            if name == '__context__':
                raise CaptureStopped('stop after the first cycle is linked')
            return super().__getattribute__(name)

    def failed_capture_type() -> weakref.ReferenceType[type[SQLAeroError]]:
        class Root(SQLAeroError):
            pass

        root = Root('abandoned cyclic capture')
        cause = ValueError('cycle cause')
        root.__cause__ = cause
        cause.__context__ = root
        root.__context__ = BrokenContext('last pending branch')
        with pytest.raises(CaptureStopped):
            _ = root.error_info
        return weakref.ref(Root)

    reference = failed_capture_type()
    # Clearing the diagnostic graph releases its type reference first; the
    # temporary class's own MRO cycle is eligible in the following collection.
    gc.collect()
    gc.collect()
    assert reference() is None, 'abandoned untracked diagnostic cycle retained its exception type'


def test_transient_relationship_sources_cannot_alias_a_later_exception() -> None:
    """Distinct getter results stay distinct even when an address is recycled."""
    class State:
        def __init__(self) -> None:
            self.address = 0
            self.source: weakref.ReferenceType[Exception] | None = None
            self.reads: dict[tuple[str, str], int] = {}

        def read(self, label: str, name: str) -> None:
            key = label, name
            self.reads[key] = self.reads.get(key, 0) + 1

    class Transient(Exception):
        def __init__(self, label: str, state: State) -> None:
            super().__init__(label)
            self.label = label
            self.state = state

        def __getattribute__(self, name: str) -> object:
            if name in ('__cause__', '__context__'):
                state: State = super().__getattribute__('state')
                label: str = super().__getattribute__('label')
                state.read(label, name)
                return None
            return super().__getattribute__(name)

    class Bridge(Exception):
        def __init__(self, state: State) -> None:
            super().__init__('bridge')
            self.state = state

        def __getattribute__(self, name: str) -> object:
            if name in ('__cause__', '__context__'):
                state: State = super().__getattribute__('state')
                state.read('bridge', name)
                if name == '__context__':
                    return None
                # A bounded pool exercises normal allocator reuse without
                # forging pointers or requiring reuse on every interpreter.
                candidates: list[Transient] = []
                for _ in range(128):
                    candidate = Transient('later', state)
                    candidates.append(candidate)
                    if id(candidate) == state.address:
                        return candidate
                return candidates[0]
            return super().__getattribute__(name)

    class Root(SQLAeroError):
        state: State
        bridge: Bridge

        def __getattribute__(self, name: str) -> object:
            if name in ('__cause__', '__context__'):
                state: State = super().__getattribute__('state')
                state.read('root', name)
                if name == '__context__':
                    return super().__getattribute__('bridge')
                source = Transient('first', state)
                state.address = id(source)
                state.source = weakref.ref(source)
                return source
            return super().__getattribute__(name)

    for _ in range(4):
        state = State()
        root = Root('root')
        root.state = state
        root.bridge = Bridge(state)
        info = root.error_info
        assert info.cause is not None and info.context is not None
        later = info.context.cause
        assert later is not None and info.cause.message == 'first'
        assert later.message == 'later', 'a new exception reused an old diagnostic identity'
        assert later is not info.cause
        assert state.reads == {
            (label, name): 1 for label in ('root', 'first', 'bridge', 'later')
            for name in ('__cause__', '__context__')
        }
        gc.collect()
        assert state.source is not None and state.source() is None, 'source escaped capture'


def test_dynamic_diagnostic_capture_stops_and_does_not_cache_a_partial_graph() -> None:
    remaining = 20_000

    class DynamicCause(Exception):
        def __getattribute__(self, name: str) -> object:
            nonlocal remaining
            if name == '__cause__':
                if remaining:
                    remaining -= 1
                    return DynamicCause('next')
                return None
            return super().__getattribute__(name)

    error = SQLAeroError('root')
    error.__cause__ = DynamicCause('first')
    with pytest.raises(RuntimeError, match='dynamic relationship limit'):
        _ = error.error_info
    assert 0 < remaining < 20_000

    remaining = 1_023
    complete = error.error_info
    assert complete is error.error_info
    current = complete.cause
    count = 0
    while current is not None:
        count += 1
        current = current.cause
    assert count == 1_024 and remaining == 0


def _stored_cause_chain(size: int) -> tuple[SQLAeroError, list[ValueError]]:
    nodes = [ValueError('stored cause') for _ in range(size)]
    primary = SQLAeroError('root')
    primary.__cause__ = nodes[0]
    for parent, child in zip(nodes, nodes[1:]):
        parent.__cause__ = child
    return primary, nodes


def _unlink_causes(source: BaseException | None) -> None:
    while source is not None:
        child = source.__cause__
        source.__cause__ = None
        source = child


@pytest.mark.parametrize('edge', ['cause', 'context', 'additional', 'concurrent'])
def test_deep_snapshot_release_on_small_stack(edge: str) -> None:
    workers = 2 if edge == 'concurrent' else 1
    size = 8_000 if workers == 2 else 16_000
    ready = threading.Barrier(workers, timeout=30)

    def release() -> None:
        # Keep creation and final decref on one thread. A cross-thread handoff
        # can defer reference-count merging on free-threaded CPython.
        source, originals = _stored_cause_chain(size)
        if edge == 'context':
            source.__context__ = originals[0]
            for node in originals:
                node.__context__ = node.__cause__
            _unlink_causes(source)
        elif edge == 'additional':
            with rollback_failure_peer(b'\xff\x6c\x06#45000rollback failure') as (connection, _):
                transaction = connection.transaction()
                transaction.__enter__()
                assert transaction.__exit__(type(source), source, None) is False

        root = source.error_info
        _unlink_causes(source)
        for node in originals:
            node.__context__ = None
        del source, originals

        refs = [weakref.ref(root)]
        cursor = root.context if edge == 'context' else root.cause
        while cursor is not None:
            refs.append(weakref.ref(cursor))
            cursor = cursor.context if edge == 'context' else cursor.cause
        assert len(refs) == size + 1
        if edge == 'additional':
            assert root.additional_errors is root.additional_errors
            assert len(root.additional_errors) == 1
            refs.append(weakref.ref(root.additional_errors[0]))
        ready.wait()
        del root
        assert all(ref() is None for ref in refs)

    previous = threading.stack_size(512 * 1024)
    try:
        with ThreadPoolExecutor(max_workers=workers) as pool:
            futures = [pool.submit(release) for _ in range(workers)]
            for future in futures:
                future.result()
    finally:
        threading.stack_size(previous)


def test_display_created_causes_count_toward_the_dynamic_limit() -> None:
    remaining = 5_000

    class DisplayCause(Exception):
        def __str__(self) -> str:
            nonlocal remaining
            if remaining:
                remaining -= 1
                self.__cause__ = DisplayCause('created during display')
            else:
                self.__cause__ = None
            return 'display'

    primary = SQLAeroError('root')
    primary.__cause__ = DisplayCause('display root')
    with pytest.raises(RuntimeError, match='dynamic relationship limit'):
        _ = primary.error_info
    assert remaining == 5_000 - 4_097

    _unlink_causes(primary.__cause__)
    remaining = 2
    complete = primary.error_info
    assert complete is primary.error_info
    display_root = complete.cause
    assert display_root is not None and display_root.cause is not None
    assert display_root.cause.cause is not None and display_root.cause.cause.cause is None


def test_five_thousand_preexisting_causes_survive_the_dynamic_limit() -> None:
    primary, nodes = _stored_cause_chain(5_000)
    snapshot = primary.error_info
    current = snapshot.cause
    for original in nodes:
        assert current is not None and current.message == str(original)
        current = current.cause
    assert current is None
    assert primary.error_info is snapshot
    _unlink_causes(primary)


@pytest.mark.parametrize('phase', ['capture', 'traceback'])
def test_native_diagnostic_signal_checkpoint_interrupts_and_allows_retry(phase: str) -> None:
    from contextlib import closing
    from tests._native_signal import NativeAlarm, native_call_offsets

    target: object
    attribute = 'error_info' if phase == 'capture' else 'traceback'
    interrupted = KeyboardInterrupt('stop native diagnostic traversal')

    def read() -> object:
        return getattr(target, attribute)

    call_offsets = native_call_offsets(read.__code__)

    def interrupt(_number: int, frame: FrameType | None) -> None:
        if frame is not None and frame.f_code is read.__code__ and frame.f_lasti in call_offsets:
            alarm.cancel()
            raise interrupted

    with closing(NativeAlarm(interrupt)) as alarm:
        # A fast traversal can finish before the sender is scheduled. Keep
        # each attempt cold so a timing miss cannot turn the next read into
        # a cache lookup. Both phases use callback-free built-in sources.
        # A Windows timer tick can outlast the entire first traversal.
        for attempt in range(8):
            primary, nodes = _stored_cause_chain(min(16_000 << attempt, 256_000))
            target = primary if phase == 'capture' else primary.error_info
            alarm.start(0.0001, interval=0.0001, wait_ready=True)
            try:
                read()
            except KeyboardInterrupt as caught:
                assert caught is interrupted
                break
            finally:
                alarm.cancel()
            for node in nodes:
                node.__cause__ = None
        else:
            pytest.fail('the alarm never interrupted the native diagnostic traversal')

    interrupted.__traceback__ = None
    snapshot = primary.error_info
    assert snapshot.traceback is None
    assert snapshot is primary.error_info
    assert snapshot.cause is not None
    for node in nodes:
        node.__cause__ = None


@pytest.mark.parametrize('case', ['B1-display', 'B2-display-from-leaf', 'B3-attribute'])
def test_parent_callback_cannot_exempt_new_child_causes(case: str) -> None:
    remaining = 5_000
    dynamic_reads = 0
    enabled = True

    class Lookahead(Exception):
        def _extend(self, child: BaseException | None) -> None:
            nonlocal remaining
            if child is not None and remaining:
                remaining -= 1
                child.__cause__ = Lookahead('new cause')

        def __str__(self) -> str:
            if enabled and case != 'B3-attribute':
                child: BaseException | None = super().__getattribute__('__cause__')
                if self is root and case == 'B2-display-from-leaf':
                    child = Lookahead('new first cause')
                    self.__cause__ = child
                self._extend(child)
            return 'lookahead display'

        def __getattribute__(self, name: str) -> object:
            nonlocal dynamic_reads
            if name != '__cause__':
                return super().__getattribute__(name)
            child: BaseException | None = super().__getattribute__(name)
            if enabled:
                if child is not None and (self is not root or case == 'B2-display-from-leaf'):
                    dynamic_reads += 1
                if case == 'B3-attribute':
                    self._extend(child)
            return child

    primary = SQLAeroError('root')
    root = Lookahead('display root')
    primary.__cause__ = root
    if case != 'B2-display-from-leaf':
        root.__cause__ = Lookahead('preexisting cause')

    with pytest.raises(RuntimeError, match='dynamic relationship limit'):
        _ = primary.error_info
    assert dynamic_reads == 4_097

    enabled = False
    _unlink_causes(primary)
    primary.__cause__ = ValueError('retry cause')
    recovered = primary.error_info
    assert recovered.cause is not None and recovered.cause.message == 'retry cause'
    assert recovered.cause.cause is None and recovered is primary.error_info


def test_display_cannot_exempt_a_whole_new_cause_chain() -> None:
    dynamic_reads = 0
    enabled = True

    class ChainNode(ValueError):
        def __getattribute__(self, name: str) -> object:
            nonlocal dynamic_reads
            value = super().__getattribute__(name)
            if enabled and name == '__cause__' and value is not None:
                dynamic_reads += 1
            return value

    class AttachChain(Exception):
        def __str__(self) -> str:
            if enabled:
                cause: BaseException | None = None
                for _ in range(5_000):
                    node = ChainNode('new chain node')
                    node.__cause__ = cause
                    cause = node
                self.__cause__ = cause
            return 'chain display'

        def __getattribute__(self, name: str) -> object:
            nonlocal dynamic_reads
            value = super().__getattribute__(name)
            if enabled and name == '__cause__' and value is not None:
                dynamic_reads += 1
            return value

    primary = SQLAeroError('root')
    primary.__cause__ = AttachChain('display root')
    with pytest.raises(RuntimeError, match='dynamic relationship limit'):
        _ = primary.error_info
    assert dynamic_reads == 4_097

    enabled = False
    _unlink_causes(primary)
    primary.__cause__ = ValueError('retry cause')
    recovered = primary.error_info
    assert recovered.cause is not None and recovered.cause.message == 'retry cause'
    assert recovered.cause.cause is None and recovered is primary.error_info


def test_intrinsic_prescan_preserves_diamond_sharing_and_self_loop() -> None:
    primary = SQLAeroError('root')
    left, right, shared = (ValueError(message) for message in ('left', 'right', 'shared'))
    primary.__cause__, primary.__context__ = left, right
    left.__cause__ = shared
    right.__context__ = shared
    shared.__cause__ = shared

    snapshot = primary.error_info
    assert snapshot.cause is not None and snapshot.context is not None
    shared_info = snapshot.cause.cause
    assert shared_info is not None and shared_info is snapshot.context.context
    assert shared_info.cause is shared_info


@pytest.mark.parametrize(('access', 'relationship'), [
    ('property', '__cause__'),
    ('attribute', '__cause__'),
    ('property', '__context__'),
    ('attribute', '__context__'),
])
def test_invalid_dynamic_relationship_preserves_type_error_under_oom(access: str, relationship: str) -> None:
    import subprocess
    import sys

    source = r'''
import _testcapi
from functools import partial
import sys
from sqlaero.errors import SQLAeroError

access, relationship, offset_text = sys.argv[1:]
offset = int(offset_text)
invalid = True
replacement = ValueError('recovered relationship')
message = 'exception cause or context must be None or a BaseException instance'

if access == 'property':
    def relation(self):
        return 42 if invalid else replacement

    InvalidRelationship = type(
        'InvalidRelationship', (SQLAeroError,), {relationship: property(relation)},
    )
else:
    class InvalidRelationship(SQLAeroError):
        # Keep the fixture's delegation path free of missing-attribute errors
        # and super() allocations while testing the native relationship lookup.
        __notes__ = ()

        def __getattribute__(self, name):
            if name == relationship:
                return 42 if invalid else replacement
            return BaseException.__getattribute__(self, name)

primary = InvalidRelationship('invalid diagnostic relationship')
# Enter the native getter directly so the fault does not unwind through a
# second Python __getattribute__ frame. Relationship lookups still use the
# property or __getattribute__ hook under test.
operation = partial(SQLAeroError.error_info.__get__, primary)
enable = _testcapi.set_nomemory
disable = _testcapi.remove_mem_hooks
try:
    try:
        enable(offset, offset + 1)
        operation()
    finally:
        disable()
except (TypeError, MemoryError) as error:
    assert type(error) in (TypeError, MemoryError)
    failure = type(error).__name__
    if type(error) is TypeError:
        assert str(error) == message
else:
    raise AssertionError('invalid relationship accepted during allocation test')

for _ in range(2):
    try:
        primary.error_info
    except TypeError as error:
        assert type(error) is TypeError and str(error) == message
    else:
        raise AssertionError('invalid relationship accepted or partial diagnostic cached')

invalid = False
snapshot = primary.error_info
related = snapshot.cause if relationship == '__cause__' else snapshot.context
assert related is not None and related.message == 'recovered relationship'
assert related.exception_type is ValueError and primary.error_info is snapshot
print(failure)
'''
    outcomes = {'TypeError': 0, 'MemoryError': 0}
    for offset in range(35):
        result = subprocess.run(
            [sys.executable, '-I', '-B', '-', access, relationship, str(offset)],
            input=source, text=True, capture_output=True, timeout=20, check=False,
        )
        outcome = result.stdout.strip()
        context = (access, relationship, offset, result.returncode, result.stdout, result.stderr)
        assert result.returncode == 0, context
        assert outcome in outcomes and 'PanicException' not in result.stderr, context
        outcomes[outcome] += 1
    assert all(outcomes.values()), outcomes
    print(f'{access} {relationship} offsets 0..34: {outcomes}')


@pytest.mark.parametrize('sign', [-1, 1])
def test_snapshot_code_display_exceeds_python_decimal_limit(sign: int) -> None:
    code = sign * 10**5000
    spelling = ('-' if sign < 0 else '') + '1' + '0' * 5000
    error = SQLAeroError('wide', code=code)
    info = error.error_info
    assert info.code == code
    assert str(error) == f'Error [{spelling}]: wide'
    assert f'code={spelling},' in str(info)
    assert f'code={spelling},' in repr(info)


@contextmanager
def rollback_failure_peer(response: bytes | None) -> Generator[tuple[Connection, Event]]:
    rollback_received = Event()

    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03START TRANSACTION'
        _send(peer, [_ok(_IN_TRANSACTION)])
        assert _request(peer) == b'\x03ROLLBACK AND NO CHAIN NO RELEASE'
        rollback_received.set()
        if response is not None:
            _send(peer, [response])
        assert peer.recv(1) == b''

    with _connection(script) as connection:
        yield connection, rollback_received


class NarrowError(SQLAeroError):
    def __init__(self, message: str) -> None:
        self.ephemeral = message


class RewritingError(SQLAeroError):
    def __new__(
        cls, message: str = "", *, code: int | None = None, is_server_error: bool | None = None,
    ) -> Self:
        construct: Any = SQLAeroError.__new__
        return construct(cls, "prefix:" + message, code=code, is_server_error=is_server_error)


def pickle_sources() -> Generator[SQLAeroError]:
    classes = (
        SQLAeroError, errors.InterfaceError, errors.InterfaceBusyError, errors.DatabaseError,
        errors.DataError, errors.OperationalError, errors.OperationalTimeoutError,
        errors.IntegrityError, errors.InternalError, errors.ProgrammingError,
        errors.NotSupportedError, NarrowError, RewritingError,
    )
    # Bypass subclass constructors to exercise even states outside their signatures.
    construct: Any = SQLAeroError.__new__
    for cls in classes:
        for args in ((), ("",), ("msg",)):
            for code in (None, 0, -1, 65547, 10**5000, -(10**5000)):
                for flag in (None, False, True):
                    yield construct(cls, *args, code=code, is_server_error=flag)
    yield NarrowError("msg")
    yield RewritingError("msg", code=-1, is_server_error=True)


def check_restored(source: SQLAeroError, restored: SQLAeroError) -> None:
    assert type(restored) is type(source)
    assert restored.args == source.args and restored.message == source.message
    assert restored.code == source.code and type(restored.code) is type(source.code)
    assert restored.is_server_error is source.is_server_error
    assert not vars(restored)
    info = restored.error_info
    assert info.exception_type is type(source) and info.message == source.message
    assert info.code == source.code and info.is_server_error is source.is_server_error
    assert info.stage is info.native_type is info.os_errno is None
    assert info.cause is info.context is info.traceback is None
    assert info.additional_errors == info.notes == ()


def repickle_errors(rows: list[list[bytes]]) -> list[list[bytes]]:
    returned: list[list[bytes]] = []
    for source, row in zip(pickle_sources(), rows, strict=True):
        outputs: list[bytes] = []
        for protocol, blob in zip(range(6), row, strict=True):
            restored = pickle.loads(blob)
            check_restored(source, restored)
            outputs.append(pickle.dumps(restored, protocol))
        returned.append(outputs)
    return returned


def test_error_pickle_roundtrip() -> None:
    rows: list[list[bytes]] = []
    for source in pickle_sources():
        source.__cause__ = ValueError("cause")
        source.add_note("diagnostic")
        source.__dict__["extra"] = lambda: None
        assert source.error_info.cause is not None
        rows.append([pickle.dumps(source, protocol) for protocol in range(6)])
    assert len(rows) == 13 * 3 * 6 * 3 + 2
    repickle_errors(rows)
    with multiprocessing.get_context("spawn").Pool(1) as pool:
        returned = pool.apply_async(repickle_errors, (rows,)).get(timeout=60)
    repickle_errors(returned)


def test_error_pickle_excludes_rollback_diagnostics() -> None:
    source = SQLAeroError("primary", code=65547, is_server_error=False)
    with rollback_failure_peer(b"\xff\x6c\x06#45000rollback failed") as (conn, received):
        with pytest.raises(SQLAeroError) as caught:
            with conn.transaction():
                raise source
        assert caught.value is source and received.is_set()
    assert [detail.stage for detail in source.error_info.additional_errors] == ["transaction.rollback"]
    assert source.error_info.notes and source.error_info.traceback
    for protocol in range(6):
        check_restored(source, pickle.loads(pickle.dumps(source, protocol)))


def test_error_restore_payload_and_exports() -> None:
    native = import_module("sqlaero._sqlaero")
    assert len(set(sqlaero.__all__)) == len(sqlaero.__all__) == 43
    for name in ("_restore_error", "_restore_unspecified_error"):
        assert name not in sqlaero.__all__ and name not in native.__all__
        restore = getattr(native, name)
        origin = (True,) if name == "_restore_error" else ()
        for cls in (object, Exception, 42, None, SQLAeroError()):
            with pytest.raises(TypeError):
                restore(cls, (), None, *origin)
        for args in (list[str](), ("x", "y"), (42,), type("Args", (tuple,), {})(),
                     (type("Message", (str,), {})("x"),)):
            with pytest.raises(TypeError):
                restore(SQLAeroError, args, None, *origin)
        for payload in (b"", 1, bytearray(b"x"), "x", type("Payload", (bytes,), {})(b"x")):
            with pytest.raises(TypeError):
                restore(SQLAeroError, (), payload, *origin)
    for flag in (0, 1, None, "x", object()):
        with pytest.raises(TypeError):
            native._restore_error(SQLAeroError, (), None, flag)


@pytest.mark.parametrize("number", [-(2**31) - 1, 2**31, 2**200])
def test_oversized_os_errno_does_not_discard_the_cause(number: int) -> None:
    root = SQLAeroError("root")
    cause = OSError("bad descriptor")
    cause.errno = number
    root.__cause__ = cause
    snapshot = root.error_info.cause
    assert snapshot is not None and snapshot.os_errno is None
    assert snapshot.message == str(cause)


@pytest.mark.parametrize("failure", [RuntimeError("display"), KeyboardInterrupt(), MemoryError()])
def test_secondary_capture_failure_does_not_retry_display(failure: BaseException) -> None:
    calls = 0

    class Broken(Exception):
        def __str__(self) -> str:
            nonlocal calls
            calls += 1
            raise failure

    primary = SQLAeroError("business")
    secondary = SQLAeroError("rollback")
    secondary.__cause__ = Broken()
    if isinstance(failure, RuntimeError):
        _interrupt_rollback_with(primary, secondary)
        leaf, = primary.error_info.additional_errors
        assert leaf.message == "rollback" and leaf.stage == "transaction.rollback"
        assert leaf.cause is leaf.context is None and not leaf.additional_errors
    else:
        with pytest.raises(type(failure)) as caught:
            _interrupt_rollback_with(primary, secondary)
        assert caught.value is failure
    assert calls == 1
