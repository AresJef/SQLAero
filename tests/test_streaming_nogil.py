"""Bounded NoGIL Reader acceptance on the existing owned MySQL fixtures."""

# Native identity is read only to verify the exact installed artifact.
# pyright: reportPrivateUsage=false

from collections.abc import Callable
import hashlib
import re
from pathlib import Path
import sys
from typing import cast

import pytest
import sqlaero
from sqlaero import _sqlaero
from tests._support.mysql_env import live, requires_mysql
from tests._support.nogil_reader import check_reader


def gil_enabled() -> bool:
    return cast(Callable[[], bool], getattr(sys, "_is_gil_enabled"))()


pytestmark = [
    pytest.mark.nogil,
    pytest.mark.skipif(gil_enabled(), reason="requires a verified GIL-disabled package"),
]


def test_native_identity_retains_a_disabled_gil() -> None:
    assert gil_enabled() is False
    assert sqlaero.SSCursor.__module__ == sqlaero.SSDictCursor.__module__ == "sqlaero"
    native = Path(_sqlaero.__file__).resolve(strict=True)
    assert _sqlaero.__spec__ is not None and _sqlaero.__spec__.origin is not None
    assert native == Path(_sqlaero.__spec__.origin).resolve(strict=True)
    assert re.fullmatch("[0-9a-f]{64}", hashlib.sha256(native.read_bytes()).hexdigest())


CHILD = r'''
def atomic() -> None:
    global action
    entered, release = Event(), Event()
    original = MemoryError('one actual final-output failure')
    def fail_second(value: str) -> None:
        if NativeDecimal(value) == 2:
            entered.set()
            result = release.wait(5)
            assert result, 'GC observer did not release the decoder'
            raise original
    with live(label) as connection, connection.cursor(streaming=True) as cursor:
        with connection.cursor() as setup:
            setup.execute('SET @ss_reader_visits=0')
        cursor.execute(' UNION ALL '.join(
            f'SELECT {975312000+n} AS marker,CAST({n} AS DECIMAL(10,0)) AS d,'
            '(@ss_reader_visits:=@ss_reader_visits+1) AS visits,11 AS l,12 AS r'
            for n in (1,2,3)))
        columns = cursor.columns
        action = fail_second
        with ThreadPoolExecutor(max_workers=1) as executor:
            future = executor.submit(cursor.fetchmany, 3)
            try:
                result = entered.wait(5)
                assert result, 'fetch never entered the actual second field conversion'
                gc.collect()
                for candidate in gc.get_objects():
                    if type(candidate) is tuple and len(candidate) in (3,5):
                        # A private unfinished tuple must not expose NULL slots
                        # to a parallel GC/object inspection at this safepoint.
                        for index in range(len(candidate)):
                            _ = candidate[index]
                        if len(candidate) == 5 and type(candidate[0]) is int:
                            assert candidate[0] != 975312002, 'unfinished row escaped to GC'
                        if len(candidate) == 3 and type(candidate[0]) is tuple:
                            first = candidate[0]
                            if len(first) == 5 and first[0] == 975312001:
                                raise AssertionError('unfinished outer batch escaped to GC')
                assert cursor.columns is columns
            finally:
                action = None
                release.set()
            try:
                future.result(timeout=5)
            except MemoryError as error:
                assert error is original
                assert any('row 1' in note and 'position remains 0' in note
                           for note in getattr(error, '__notes__', ()))
            else:
                raise AssertionError('the actual output failure was swallowed')
        result = cursor.scroll(0, mode='absolute')
        assert result is None
        expected = tuple((975312000+n,NativeDecimal(n),n,11,12) for n in (1,2,3))
        result = cursor.fetchall()
        assert result == expected
        with connection.cursor() as verify:
            verify.execute('SELECT @ss_reader_visits')
            result = verify.fetchone()
            assert result == (3,), 'retry replayed target SQL'

def busy() -> None:
    global action
    entered, release = Event(), Event()
    def hold(_value: str) -> None:
        entered.set()
        result = release.wait(5)
        assert result, 'observer did not release the decoder'
    with live(label) as connection, live(label) as independent:
        with connection.cursor(dict, streaming=True) as cursor, independent.cursor() as observer:
            cursor.execute('SELECT CAST(1 AS DECIMAL(10,0)) AS d UNION ALL SELECT 2')
            columns = cursor.columns
            action = hold
            with ThreadPoolExecutor(max_workers=1) as executor:
                future = executor.submit(cursor.fetchone)
                try:
                    result = entered.wait(5)
                    assert result
                    for operation in (cursor.fetchone, lambda: cursor.fetchmany(1), cursor.close):
                        try:
                            operation()
                        except InterfaceBusyError:
                            pass
                        else:
                            raise AssertionError('same-Cursor overlap did not report Busy')
                    assert cursor.columns is columns and columns.names == ('d',)
                    observer.execute('SELECT 23')
                    result = observer.fetchone()
                    assert result == (23,)
                finally:
                    action = None
                    release.set()
                result = future.result(timeout=5)
                assert result == {'d': NativeDecimal(1)}
            result = cursor.fetchall()
            assert result == ({'d': NativeDecimal(2)},)

def independent() -> None:
    global action
    rendezvous = Barrier(2)
    def meet(_value: str) -> None:
        rendezvous.wait(timeout=5)
    with live(label) as first, live(label) as second:
        with first.cursor(streaming=True) as a, second.cursor(streaming=True) as b:
            a.execute('SELECT CAST(31 AS DECIMAL(10,0))')
            b.execute('SELECT CAST(32 AS DECIMAL(10,0))')
            action = meet
            try:
                with ThreadPoolExecutor(max_workers=2) as executor:
                    x, y = executor.submit(a.fetchone), executor.submit(b.fetchone)
                    result = x.result(timeout=7)
                    assert result == (NativeDecimal(31),)
                    result = y.result(timeout=7)
                    assert result == (NativeDecimal(32),)
            finally:
                action = None
            left, right = a.fetchall(), b.fetchall()
            assert left == right == ()

def closed(complete: bool) -> None:
    global action
    entered, release = Event(), Event()
    def hold(_value: str) -> None:
        entered.set()
        result = release.wait(5)
        assert result
    connection = live(label)
    saved = connection.cursor()
    saved.execute('SELECT 41 AS v UNION ALL SELECT 42')
    cursor = connection.cursor(streaming=True)
    cursor.execute('SELECT CAST(7 AS DECIMAL(10,0)) AS d UNION ALL SELECT 8')
    columns = cursor.columns
    action = hold
    try:
        with ThreadPoolExecutor(max_workers=1) as executor:
            future = executor.submit(cursor.fetchall if complete else cursor.fetchone)
            try:
                result = entered.wait(5)
                assert result
                assert cursor.row_count == (2 if complete else None)
                connection.close()
                result = saved.fetchall()
                assert result == ((41,), (42,))
                assert columns.names == ('d',)
            finally:
                action = None
                release.set()
            if complete:
                result = future.result(timeout=5)
                assert result == ((NativeDecimal(7),), (NativeDecimal(8),))
            else:
                try:
                    future.result(timeout=5)
                except InterfaceError as error:
                    assert 'closed during conversion' in str(error)
                else:
                    raise AssertionError('unfinished cache committed after Connection close')
    finally:
        connection.close()
        cursor.close()
        saved.close()

if case == 'atomic': atomic()
elif case == 'busy': busy()
elif case == 'independent': independent()
elif case == 'closed-complete': closed(True)
elif case == 'closed-incomplete': closed(False)
else: raise AssertionError(case)
'''


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("case", ["atomic", "busy", "independent", "closed-complete", "closed-incomplete"])
def test_nogil_real_materialization_and_ownership_overlap(label: str, case: str) -> None:
    check_reader(CHILD, label, case, _sqlaero.__file__)


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_nogil_cross_batch_dict_keys_release_native_cache_and_keep_delivered_owners(label: str) -> None:
    snapshots: list[sqlaero.Columns] = []
    saved: list[dict[str, object]] = []
    with live(label, result_memory_limit="256KB", total_result_memory_limit="512KB") as connection:
        for _ in range(2):
            with connection.cursor(dict, streaming=True) as cursor:
                cursor.execute("WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<128) "
                               "SELECT n AS ordinal,REPEAT('x',8192) AS payload FROM seq ORDER BY n")
                columns = cursor.columns
                keys = columns.keys
                expected = 1
                while batch := cursor.fetchmany(2):
                    for row in batch:
                        payload = row["payload"]
                        assert row["ordinal"] == expected and isinstance(payload, str) and len(payload) == 8192
                        assert next(iter(row)) is keys[0]
                        if expected == 1:
                            saved.append(row)
                        expected += 1
                assert expected == 129 and cursor.row_count == 128
                snapshots.append(columns)
            assert connection.ping()
        connection.close()
    assert all(snapshot.names == ("ordinal", "payload") for snapshot in snapshots)
    saved[0]["ordinal"] = -1
    assert saved[1]["ordinal"] == 1 and saved[0]["payload"] == saved[1]["payload"] == "x" * 8192


NOGIL_OWNER = r'''
entered, release = Event(), Event()
original = MemoryError('original post-resource-pause Decimal output failure')

def fail_second(value: str) -> None:
    if NativeDecimal(value) == 2:
        entered.set()
        result = release.wait(5)
        assert result, 'observer did not release real second-field conversion'
        raise original

with live(label, compression='zstd', result_memory_limit=65536,
          total_result_memory_limit=524288, max_received_packet=16384) as connection:
    with connection.cursor() as setup:
        setup.execute('SET @a_resource_visits=0')
    cursor = connection.cursor(streaming=True, prepared=True)
    cursor.execute('WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<%s) '
                   'SELECT 975312000+n AS marker,CAST(n AS DECIMAL(10,0)) AS d,'
                   "REPEAT('x',%s) AS payload,(@a_resource_visits:=@a_resource_visits+1) AS visits "
                   'FROM seq ORDER BY n', (128,4096))
    columns = cursor.columns
    try:
        cursor.fetchall()
    except OperationalError as error:
        assert error.code == SQLAeroErrorCode.RESOURCE_LIMIT and error.is_server_error is False
    else:
        raise AssertionError('the large native accumulation must hit its configured quota')
    position = cursor.scroll(0, mode='absolute')
    assert not connection.closed and position is None
    action = fail_second
    busy = 0
    with ThreadPoolExecutor(max_workers=1) as executor:
        future = executor.submit(cursor.fetchmany, 2)
        try:
            result = entered.wait(5)
            assert result, 'no overlap with the actual second Decimal conversion'
            gc.collect()
            for candidate in gc.get_objects():
                if type(candidate) is tuple and len(candidate) == 4:
                    if type(candidate[0]) is int and candidate[0] == 975312002:
                        raise AssertionError('unfinished native row became visible to concurrent GC')
                if type(candidate) is tuple and len(candidate) == 2:
                    first = candidate[0]
                    if type(first) is tuple and len(first) == 4 and first[0] == 975312001:
                        raise AssertionError('unfinished outer result became visible to concurrent GC')
            for operation in (cursor.fetchone, lambda: cursor.fetchmany(1), cursor.close):
                try:
                    operation()
                except InterfaceBusyError:
                    busy += 1
                else:
                    raise AssertionError('same-Cursor operation entered during atomic conversion')
            with live(label) as independent, independent.cursor() as observer:
                observer.execute('SELECT 41')
                result = observer.fetchone()
                assert result == (41,)
            assert cursor.columns is columns
        finally:
            action = None
            release.set()
        try:
            future.result(timeout=5)
        except MemoryError as error:
            assert error is original
            assert any('row 1' in note and 'position remains 0' in note
                       for note in getattr(error, '__notes__', ()))
        else:
            raise AssertionError('the original output MemoryError was lost')
    position = cursor.scroll(0, mode='absolute')
    assert busy == 3 and position is None
    for ordinal in range(1,129):
        result = cursor.fetchmany(1)
        assert result == ((975312000+ordinal,NativeDecimal(ordinal),'x'*4096,ordinal),)
    result = cursor.fetchone()
    assert result is None and cursor.row_count == 128
    with connection.cursor() as observer:
        observer.execute('SELECT @a_resource_visits')
        result = observer.fetchone()
        assert result == (128,), 'quota or output recovery replayed the SQL'
    cursor.close()
'''


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_nogil_paused_prepared_rows_keep_atomic_ownership_during_concurrent_gc(label: str) -> None:
    check_reader(NOGIL_OWNER, label, "paused", _sqlaero.__file__)
