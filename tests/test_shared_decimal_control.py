"""Legacy public Decimal source callbacks obey the shared owner boundary."""

from itertools import product
import json

import pytest
from tests._support.mysql_env import requires_mysql
from tests._support.subprocess_runner import native_probe

CURSORS = ("Cursor", "DictCursor", "SSCursor", "SSDictCursor")


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_public_as_tuple_success_or_error_cannot_hide_retired_cursor(label: str) -> None:
    cases = list(product(CURSORS, (False, True), (False, True)))
    script = """
import json
import decimal
import pytest

class DecimalSource:
    def as_tuple(self):
        global calls
        calls += 1
        callback()
        return (0, (1, 2, 5, 0), -3)
decimal.Decimal = DecimalSource
import sqlaero
check_import()
from sqlaero.errors import InterfaceError, InterfaceBusyError, SQLAeroErrorCode
from tests._support.mysql_env import live
from tests._support.providers import check_retirement, retirement_counts

def exercise(label, kind, prepared, raise_original):
    global calls, callback
    original = MemoryError('original public Decimal source error after retirement')
    callback = None
    calls = 0
    with live(label) as connection:
        with connection.cursor() as setup:
            setup.execute('CREATE TEMPORARY TABLE decimal_owner (value DECIMAL(10,3))')
        context = connection.transaction(getattr(sqlaero, kind), prepared=prepared)
        cursor = context.__enter__()
        cursor.execute('INSERT INTO decimal_owner VALUES (1)')
        before = retirement_counts(connection)
        exits = []
        def retire():
            try:
                context.__exit__(None, None, None)
            except InterfaceBusyError as caught:
                exits.append(caught)
            if raise_original:
                raise original
        callback = retire
        caught = None
        try:
            cursor.execute('INSERT INTO decimal_owner VALUES (%s)', (DecimalSource(),))
        except Exception as error:
            caught = error
        if not (calls == 1 and len(exits) == 1 and cursor.closed and not connection.closed):
            raise AssertionError((calls, exits, cursor.closed, connection.closed))
        check_retirement(connection, before)
        if raise_original:
            if caught is not original:
                raise AssertionError(caught)
        else:
            if (type(caught) is not InterfaceError or caught.code != SQLAeroErrorCode.SESSION_STATE
                    or caught.is_server_error):
                raise AssertionError(caught)
        with connection.cursor() as check:
            check.execute('SELECT COUNT(*) FROM decimal_owner')
            row = check.fetchone()
            if row != (1,):
                raise AssertionError(row)
        connection.rollback()
        with connection.cursor() as check:
            check.execute('SELECT COUNT(*) FROM decimal_owner')
            row = check.fetchone()
            if row != (0,):
                raise AssertionError(row)

label, cases = json.loads(sys.argv[1])
for case in cases:
    try:
        exercise(label, *case)
    except Exception as error:
        error.add_note(str((label, case)))
        raise
    print(json.dumps(case))
"""
    output = native_probe(script, json.dumps([label, cases]), timeout=60)
    completed = [tuple(json.loads(line)) for line in output.splitlines()]
    if completed != cases:
        raise AssertionError((label, completed, cases))


def test_large_decimal_preview_retains_original_count_and_error_code() -> None:
    from decimal import Decimal
    from importlib import import_module
    from sqlaero.errors import DataError

    bind = getattr(import_module("sqlaero._sqlaero"), "_bind_sql")
    source = Decimal("-" + "9" * 100_000 + "e-7")
    with pytest.raises(DataError) as caught:
        bind("SELECT %s", (source,))
    assert caught.value.code == 65536
    preview, = [note for note in caught.value.__notes__ if "Decimal components" in note]
    assert preview.splitlines() == [preview]
    assert "sign=1" in preview and "100000 digits" in preview and "exponent=-7" in preview
    assert "[truncated]" in preview
    assert len(preview.split("digits=[", 1)[1].split("]", 1)[0]) <= 64
