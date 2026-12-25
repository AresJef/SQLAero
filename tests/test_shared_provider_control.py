"""Cold provider discovery and required metadata share actual owner control."""

from itertools import product
import json

import pytest
from tests._support.mysql_env import requires_mysql
from tests._support.subprocess_runner import native_probe

pytestmark = pytest.mark.optional_provider

pytest.importorskip("numpy")

CURSORS = ("Cursor", "DictCursor", "SSCursor", "SSDictCursor")


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("cold", [
    pytest.param(None, id="metadata"),
    *(pytest.param((kind, prepared, raises), id=f"cold-{kind}-{prepared}-{raises}")
      for kind, prepared, raises in product(CURSORS, (False, True), (False, True))),
])
def test_numpy_protocol_reentry_stops_before_later_callbacks_or_wire(
    label: str, cold: tuple[str, bool, bool] | None,
) -> None:
    if cold is None:
        cases = list(product(CURSORS, (False, True), (False, True), ("metadata", "array_metadata")))
    else:
        cases = [(*cold, "cold")]
    script = """
import json
import numpy as np
import sqlaero
check_import()
from sqlaero.errors import InterfaceError, InterfaceBusyError, SQLAeroErrorCode
from tests._support.mysql_env import live
from tests._support.providers import check_retirement, retirement_counts

def exercise(label, kind, prepared, raise_original, phase):
    original_error = MemoryError('original provider metadata error')
    calls, exits = [], []
    with live(label) as connection:
        context = connection.transaction(getattr(sqlaero, kind), prepared=prepared)
        current = context.__enter__()
        current.execute('CREATE TEMPORARY TABLE provider_control (value DATETIME(6)) ENGINE=InnoDB')
        current.execute("INSERT INTO provider_control VALUES ('2024-01-01')")
        before = retirement_counts(connection)
        def retire():
            calls.append('retire')
            try:
                context.__exit__(None, None, None)
            except InterfaceBusyError as error:
                exits.append(error)
            if raise_original:
                raise original_error
        old_getattr, int8, int16, datetime_data = np.__getattr__, np.int8, np.int16, np.datetime_data
        if phase == 'cold':
            del np.int8, np.int16
            def get(name):
                if name == 'int8':
                    retire()
                    return int8
                if name == 'int16':
                    calls.append('later')
                    return int16
                return old_getattr(name)
            np.__getattr__ = get
        else:
            class Multiplier:
                def __index__(self):
                    calls.append('later')
                    return 1
            def metadata(dtype):
                retire()
                if phase == 'array_metadata':
                    return ('ns', Multiplier())
                return datetime_data(dtype)
            np.datetime_data = metadata
        caught = None
        try:
            first, second = np.datetime64('2026-11-12', 'D'), np.datetime64('2026-11-13', 'D')
            if phase == 'array_metadata':
                # A root temporal array supplies finite native cells in both text
                # and prepared mode. A nested array is rejected by prepared scalar
                # admission before any finite-unit protocol is needed.
                current.execute('INSERT INTO provider_control VALUES (%s)',
                                np.array([first, second]), many=True)
            else:
                current.execute('INSERT INTO provider_control VALUES (%s),(%s)', (first, second))
        except Exception as error:
            caught = error
        finally:
            np.__getattr__, np.int8, np.int16, np.datetime_data = old_getattr, int8, int16, datetime_data
        if not (current.closed and not connection.closed):
            raise AssertionError((caught, calls, current.closed, connection.closed))
        if not (calls == ['retire'] and len(exits) == 1):
            raise AssertionError((calls, exits))
        check_retirement(connection, before)
        if raise_original:
            if caught is not original_error:
                raise AssertionError(caught)
        else:
            if (type(caught) is not InterfaceError or caught.code != SQLAeroErrorCode.SESSION_STATE
                    or caught.is_server_error):
                raise AssertionError(caught)
        with connection.cursor() as check:
            check.execute('SELECT COUNT(*) FROM provider_control')
            row = check.fetchone()
            if row != (1,):
                raise AssertionError(row)
        connection.rollback()
        with connection.cursor() as check:
            check.execute('SELECT COUNT(*) FROM provider_control')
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
