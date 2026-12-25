"""Schema storage cannot turn an empty document into recursive native stack work."""

from collections.abc import Callable

import pytest
from tests._support.subprocess_runner import native_probe

pytestmark = pytest.mark.optional_provider

pytest.importorskip("numpy")


@pytest.mark.parametrize(("depth", "empty"), [(64, False), (65, False), (256, True), (4096, True)])
def test_source_schema_depth_is_distinct_from_actual_output_depth(depth: int, empty: bool) -> None:
    script = f"depth={depth!r}\nempty={empty!r}\n" + """
import numpy as np

from sqlaero import json_dumps
check_import()
dtype = np.dtype('i8')
for _ in range(depth):
    dtype = np.dtype([('x', dtype)])
value = np.empty(0, dtype=dtype) if empty else np.zeros((), dtype=dtype)
print('SOURCE_READY', np.__version__, flush=True)
if empty or depth == 64:
    expected = b'[]' if empty else b'{"x":' * 64 + b'0' + b'}' * 64
    actual = json_dumps(value)
    if actual != expected:
        raise AssertionError((actual, expected))
else:
    try:
        json_dumps(value)
    except ValueError as error:
        if '64' not in str(error):
            raise AssertionError(error)
    else:
        raise AssertionError('actual output nesting was not limited')
print('DELIVERED',flush=True)
"""
    output = native_probe(script)
    if "SOURCE_READY" not in output or "DELIVERED" not in output:
        raise AssertionError(output)


@pytest.mark.parametrize("kind", ["schema", "records", "single_field"])
def test_record_schema_and_payload_work_preserve_original_repeated_signal(
    kind: str, record_property: Callable[[str, object], None],
) -> None:
    script = f"kind={kind!r}\n" + """
import numpy as np
import time
from tests._native_signal import NativeAlarm, native_call_offsets
from sqlaero import json_dumps
check_import()
if kind=='schema':
    dtype=np.dtype('i8')
    for _ in range(4096): dtype=np.dtype([('x',dtype)])
    # Keep the original deep schema and add width so periodic deliveries do
    # not depend on three sender wakeups fitting inside a few milliseconds.
    dtype=np.dtype([('deep',dtype)]+[(f'p{i}','i8') for i in range(32768)])
    value=np.empty(0,dtype=dtype)
elif kind=='records':
    value=np.zeros(1000000,dtype=[('id','i8'),('name','U1')])
else:
    value=np.array([('a'*2000000,)],dtype=[('text','U2000000')])[0]
json_dumps(np.zeros(1,dtype=[('id','i8')]))
original=MemoryError('original growing record work error')
count=0
deliveries=0
elapsed=None
def serialize():
    return json_dumps(value)
offsets=native_call_offsets(serialize.__code__)
def interrupt(number,frame):
    global count,deliveries
    deliveries+=1
    if frame is None or frame.f_code is not serialize.__code__ or frame.f_lasti not in offsets:
        return
    count+=1
    if count==3:
        alarm.cancel()
        raise original
alarm=NativeAlarm(interrupt)
try:
    alarm.start(0.0001,0.0001,wait_ready=True)
    started=time.perf_counter()
    try: serialize()
    except MemoryError as error:
        elapsed=time.perf_counter()-started
        if error is not original or count != 3:
            raise AssertionError((error, count))
        if 'while serializing JSON at data' not in '\\n'.join(error.__notes__):
            raise AssertionError(error.__notes__)
    else:
        elapsed=time.perf_counter()-started
        raise AssertionError('record work did not observe repeated signals')
finally:
    alarm.close()
    print('record native signal',kind,count,deliveries,elapsed,flush=True)
"""
    output = native_probe(script)
    record_property("record_subprocess_signal", output)
