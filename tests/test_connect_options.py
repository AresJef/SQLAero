"""Immutable connection settings, native failure boundaries and owned live sessions."""

from concurrent.futures import ThreadPoolExecutor
import copy
from functools import partial
import inspect
import os
from pathlib import Path
import pickle
import subprocess
import sys
import sysconfig
from threading import Barrier
import time
from typing import Any, cast
from urllib.parse import quote

import pytest
from tests._native_signal import private_console_options
from tests._support.mysql_env import ROOT, fixture_port, fixture_state, requires_mysql

from sqlaero import Compression, ConnectOptions, Connection, SSL, connect
from sqlaero.errors import OperationalError, OperationalTimeoutError, SQLAeroErrorCode


DEFAULTS: dict[str, Any] = dict(
    user=inspect.Parameter.empty, password=None, host="127.0.0.1", port=3306,
    database=None, unix_socket=None,
    ssl=None, server_public_key=None, compression=None, multi_statements=True, local_infile=False,
    charset=None, collation=None, autocommit=True, sql_mode=None, init_sql=None,
    connect_timeout=10, read_timeout=None, write_timeout=None, operation_timeout=None, tcp_keepalive=60,
    net_read_timeout=None, net_write_timeout=None, wait_timeout=None, innodb_lock_wait_timeout=None,
    decode_json=False, decode_geometry=False, decode_vector=False, decode_set=False, decode_bit=False,
    use_decimal=True, use_timedelta=True, decode_text_strict=True, decode_date_strict=True,
    max_allowed_packet="64MB", max_received_packet="64MB",
    result_memory_limit="256MB", total_result_memory_limit="512MB", statement_cache_size=64,
)
PROPERTIES = dict(DEFAULTS, user="u", charset="utf8mb4", collation="utf8mb4_0900_ai_ci",
                  init_sql=(), max_allowed_packet=64 << 20, max_received_packet=64 << 20,
                  result_memory_limit=256 << 20, total_result_memory_limit=512 << 20,
                  has_password=False, has_server_public_key=False)
del PROPERTIES["password"], PROPERTIES["server_public_key"]
TIMEOUTS: dict[str, Any] = dict(net_read_timeout=1, net_write_timeout=2, wait_timeout=3, innodb_lock_wait_timeout=4)
SECRET = "S4_Synthetic_Private_7346"
PUBLIC_KEY = b"""\
-----BEGIN PUBLIC KEY-----
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAq/bGHppqgjaUz0VEKgpZ
lMdpG+0Lz+QvQY5B0vdNYYD/wMNrj1R4nP+EULRaymIPZue7c+dwsCkbQYwAqSLe
1/Jl+GjkLT+PiQBFh8nmJ8gdVr/0GMbpvNzGZ2q/sWpJqZUDSrG1edgtTdm36Pbo
HEAP3z4SzXwBo1wd1dR4jv7j0ickTM1b7IVYo/EMHbvwnVlSOZHK0pIIv4E5s5Go
q+EvWzQSma2ahg3GAiGu6rE+g344VhuuFW77FMBoR3tHufCIc6UjHdA/C4gNy+Cw
t3C8Is6YVqkomW144BuzBVcZ1udph7WBAyEctKfzCA2CZ3eGXT+VCFrw23vzP4Fy
/wIDAQAB
-----END PUBLIC KEY-----
"""


def test_signatures_and_normalized_defaults() -> None:
    options = ConnectOptions(user="u")
    assert len(DEFAULTS) == len(PROPERTIES) == 39
    for target in (ConnectOptions, connect, options.replace, options.__replace__):
        params = list(inspect.signature(target).parameters.values())
        if target is connect:
            assert params.pop(0) == inspect.Parameter("options", inspect.Parameter.POSITIONAL_ONLY, default=...)
        for param, (name, default) in zip(params, DEFAULTS.items(), strict=True):
            if target not in (ConnectOptions, connect) or (target is connect and name == "user"):
                default = ...
            assert param == inspect.Parameter(name, inspect.Parameter.KEYWORD_ONLY, default=default)
            assert type(param.default) is type(default)
    for name, expected in PROPERTIES.items():
        value = getattr(options, name)
        assert value == expected and type(value) is type(expected)
        with pytest.raises(AttributeError):
            setattr(options, name, value)
    for name in ("password", "server_public_key", "connect"):
        assert not hasattr(options, name)
    assert not hasattr(Connection, "options")
    with pytest.raises(TypeError):
        type("Derived", (ConnectOptions,), {})
    assert options != ConnectOptions(user="u") and hash(options) == object.__hash__(options)
    for protocol in range(pickle.HIGHEST_PROTOCOL + 1):
        with pytest.raises(TypeError):
            pickle.dumps(options, protocol)
    compression = Compression(algorithms=("uncompressed",))
    assert options.replace(compression=compression).compression is compression


@pytest.mark.parametrize("limits, expected", [
    (dict(result_memory_limit="4MB", total_result_memory_limit="2MB"), (4 << 20, 2 << 20)),
    (dict(total_result_memory_limit="2MB", result_memory_limit="4MB"), (4 << 20, 2 << 20)),
    (dict(total_result_memory_limit="64MB"), (256 << 20, 64 << 20)),
    (dict(result_memory_limit="600MB"), (600 << 20, 512 << 20)),
    (dict(total_result_memory_limit=1), (256 << 20, 1)),
    (dict(result_memory_limit=1), (1, 512 << 20)),
    (dict(result_memory_limit=sys.maxsize), (sys.maxsize, 512 << 20)),
    (dict(total_result_memory_limit=sys.maxsize), (256 << 20, sys.maxsize)),
    (dict(result_memory_limit=sys.maxsize, total_result_memory_limit=sys.maxsize),
     (sys.maxsize, sys.maxsize)),
])
def test_independent_memory_limits(limits: dict[str, Any], expected: tuple[int, int]) -> None:
    query = "&".join(f"{name}={value}" for name, value in limits.items())
    for options in (ConnectOptions.from_url(f"mysql://u@h?{query}"),
                    ConnectOptions(user="u", **limits), ConnectOptions(user="u").replace(**limits)):
        assert (options.result_memory_limit, options.total_result_memory_limit) == expected


@pytest.mark.parametrize("invalid", [0, sys.maxsize + 1])
@pytest.mark.parametrize("name", ["result_memory_limit", "total_result_memory_limit"])
def test_invalid_memory_limits(name: str, invalid: int) -> None:
    other = "total_result_memory_limit" if name == "result_memory_limit" else "result_memory_limit"
    limits: dict[str, Any]
    for limits in ({name: invalid}, {name: invalid, other: 1}, {other: 1, name: invalid},
                   {name: invalid, other: invalid}):
        with pytest.raises(ValueError):
            ConnectOptions(user="u", **limits)
        with pytest.raises(ValueError):
            ConnectOptions(user="u").replace(**limits)
        query = "&".join(f"{key}={value}" for key, value in limits.items())
        with pytest.raises(ValueError) as caught:
            ConnectOptions.from_url(f"mysql://u:{SECRET}@h?{query}")
        assert SECRET not in str(caught.value) and SECRET not in repr(caught.value)


@pytest.mark.parametrize("password", [None, SECRET])
@pytest.mark.parametrize("has_key", [False, True])
def test_redacted_display(tmp_path: Path, password: str | None, has_key: bool) -> None:
    path = tmp_path / "private-source-name.pem"
    path.write_bytes(PUBLIC_KEY)
    options = ConnectOptions(user="u", password=password, server_public_key=path if has_key else None)
    expected = f"ConnectOptions(has_password={password is not None}, has_server_public_key={has_key})"
    assert repr(options) == str(options) == expected


@pytest.mark.parametrize("via_copy", [False, True])
def test_inheritance_and_pinned_key(tmp_path: Path, via_copy: bool) -> None:
    path = tmp_path / "private-source-name.pem"

    class Key:
        calls = 0

        def __fspath__(self) -> str:
            self.calls += 1
            return str(path)

    with pytest.raises(OSError):
        ConnectOptions(user="u", server_public_key=path)
    path.write_bytes(b"broken")
    with pytest.raises(ValueError):
        ConnectOptions(user="u", server_public_key=path)
    path.write_bytes(PUBLIC_KEY)
    key = Key()
    statements = ["SELECT 1"]
    tls = SSL(mode="REQUIRED")
    compression = Compression(algorithms="zlib")
    options = ConnectOptions(user="u", password=SECRET, server_public_key=key, ssl=tls,
                             init_sql=statements, compression=compression)
    statements.clear()
    path.unlink()
    change = partial(copy.replace, options) if via_copy else options.replace
    inherited = change()
    assert inherited is not options
    for name in PROPERTIES:
        assert getattr(inherited, name) == getattr(options, name)
    assert inherited.has_password and inherited.has_server_public_key and key.calls == 1
    assert inherited.ssl is tls and inherited.compression is compression
    assert inherited.init_sql == ("SELECT 1",)
    for display in (str(inherited), repr(inherited)):
        assert all(token not in display for token in (SECRET, path.name, PUBLIC_KEY.splitlines()[1].decode()))
    cleared = change(password=None, server_public_key=None, ssl=None, init_sql=None)
    assert not cleared.has_password and not cleared.has_server_public_key
    assert cleared.ssl is None and cleared.init_sql == () and key.calls == 1


def test_secret_errors() -> None:
    options = ConnectOptions(user="u")
    for call in (partial(ConnectOptions, user="u", password=SECRET + "\ud800"),
                 partial(options.replace, password=SECRET + "\ud800"),
                 partial(ConnectOptions.from_url, f"mysql://u:{SECRET}@host?bad=x"),
                 partial(ConnectOptions.from_url, f"mysql://u:{SECRET}\ud800@host"),
                 partial(ConnectOptions.from_url, f"mysql://u:{SECRET}{'密码🌐' * 65536}\ud800@host"),
                 partial(ConnectOptions.from_url, f"mysql://u:{SECRET}%FF@host")):
        with pytest.raises(ValueError) as caught:
            call()
        error = caught.value
        assert SECRET not in str(error) and SECRET not in repr(error)
        assert not hasattr(error, "object") and error.__cause__ is error.__context__ is None


@pytest.mark.parametrize("via_copy", [False, True])
def test_endpoint_and_encoding_transitions(via_copy: bool) -> None:
    def change(options: ConnectOptions, **kwargs: Any) -> ConnectOptions:
        return copy.replace(options, **kwargs) if via_copy else options.replace(**kwargs)

    tcp = ConnectOptions(user="u", host="example.org", port=1234, collation="latin1_bin")
    same = change(tcp, unix_socket=None)
    assert (same.host, same.port) == ("example.org", 1234)
    for name in ("host", "port"):
        with pytest.raises(TypeError):
            change(tcp, **{name: None})
        with pytest.raises(ValueError):
            change(tcp, unix_socket="s", **{name: getattr(tcp, name)})
    for updates, pair in [
        (dict(charset="ascii"), ("ascii", "ascii_general_ci")),
        (dict(collation="utf8mb4_bin"), ("utf8mb4", "utf8mb4_bin")),
        (dict(collation=None), ("latin1", "latin1_swedish_ci")),
        (dict(charset=None), ("utf8mb4", "utf8mb4_0900_ai_ci")),
        (dict(charset=None, collation=None), ("utf8mb4", "utf8mb4_0900_ai_ci")),
    ]:
        updated = change(tcp, **updates)
        assert (updated.charset, updated.collation) == pair
    with pytest.raises(ValueError):
        change(tcp, charset="ascii", collation="latin1_bin")
    if os.name == "nt":
        for call in (partial(ConnectOptions, user="u", unix_socket="s"),
                     partial(change, tcp, unix_socket="s"),
                     partial(ConnectOptions.from_url, "mysql://u@?unix_socket=s")):
            with pytest.raises(ValueError, match="unix_socket"):
                call()
    else:
        path = os.fsdecode(b"/tmp/\xff.sock")
        unix = change(tcp, unix_socket=path)
        assert (unix.host, unix.port, unix.unix_socket) == (None, None, path)
        assert unix.tcp_keepalive is None
        assert change(unix, database="d").unix_socket == path
        for seconds in (None, 120):
            with pytest.raises(ValueError):
                change(unix, unix_socket=path, tcp_keepalive=seconds)
            switched = change(unix, tcp_keepalive=seconds)
            assert switched.unix_socket is None and switched.tcp_keepalive == seconds
        assert unix.unix_socket and os.fsencode(unix.unix_socket) == b"/tmp/\xff.sock"
        assert ConnectOptions.from_url("mysql://u@?unix_socket=%2Fs").unix_socket == "/s"
        for updates, host, port in [(dict(host="h"), "h", 3306), (dict(port=42), "127.0.0.1", 42),
                                    (dict(unix_socket=None), "127.0.0.1", 3306)]:
            new = change(unix, **updates)
            assert new.tcp_keepalive == 60
            assert (new.host, new.port, new.unix_socket) == (host, port, None)
        with pytest.raises(ValueError):
            change(tcp.replace(ssl=SSL(mode="VERIFY_IDENTITY")), unix_socket="s")


QUERY: dict[str, Any] = dict(
    unix_socket="/tmp/s", ssl_mode="REQUIRED", compression="zlib",
    multi_statements=False, local_infile=True, charset="latin1", collation="latin1_bin",
    autocommit=False, sql_mode="ANSI", connect_timeout=0.5, read_timeout=1, write_timeout=2,
    operation_timeout=3, tcp_keepalive=120, **TIMEOUTS, decode_json=True, decode_geometry=True, decode_vector=True,
    decode_set=True, decode_bit=True, use_decimal=False, use_timedelta=False,
    decode_text_strict=False, decode_date_strict=False, max_allowed_packet=1024,
    max_received_packet=2048, result_memory_limit=4096, total_result_memory_limit=805306368,
    statement_cache_size=128,
)


@pytest.mark.parametrize("key,value", QUERY.items())
def test_query_keys(key: str, value: Any) -> None:
    assert len(QUERY) == 32
    base = "mysql://u@" if key == "unix_socket" else "mysql://u@h"
    prefix = f"{base}?{key}="
    if key == "sql_mode":
        assert ConnectOptions.from_url(prefix).sql_mode == ""
    else:
        with pytest.raises(ValueError):
            ConnectOptions.from_url(prefix)
    url = prefix + quote(str(value), safe="")
    if key == "unix_socket" and os.name == "nt":
        with pytest.raises(ValueError, match="unix_socket"):
            ConnectOptions.from_url(url)
    else:
        options = ConnectOptions.from_url(url)
        if key == "ssl_mode":
            assert options.ssl is not None and str(options.ssl) == "SSL(mode=REQUIRED)"
            assert options.replace().ssl is options.ssl and options.replace(ssl=None).ssl is None
        elif key == "compression":
            assert options.compression and options.compression.algorithms == ("zlib",)
        else:
            actual = getattr(options, key)
            assert actual == value and type(actual) is type(value)
    if type(value) is bool:
        with pytest.raises(ValueError):
            ConnectOptions.from_url(prefix + "1")


def test_keepalive_boundaries_and_conflicts() -> None:
    class Integer(int):
        def __int__(self) -> int:
            raise AssertionError("tcp_keepalive must not invoke __int__")

    keepalive = ConnectOptions(user="u", tcp_keepalive=Integer(1)).tcp_keepalive
    assert type(keepalive) is int and keepalive == 1
    for value in (1, 32767, None):
        options = ConnectOptions(user="u", tcp_keepalive=value)
        assert options.replace(host="localhost").tcp_keepalive == value
        with pytest.raises(ValueError):
            ConnectOptions(user="u", unix_socket="s", tcp_keepalive=value)
        with pytest.raises(ValueError):
            options.replace(unix_socket="s", tcp_keepalive=value)
    for invalid in (True, 1.0, "60", 0, -1, 32768, 2**100):
        kwargs: dict[str, Any] = {"tcp_keepalive": invalid}
        with pytest.raises(ValueError if type(invalid) is int else TypeError, match="tcp_keepalive"):
            ConnectOptions(user="u", **kwargs)
    for suffix in ("h?tcp_keepalive=none", "h?tcp_keepalive=0", "h?tcp_keepalive=32768",
                   "h?tcp_keepalive=1&tcp_keepalive=2", "?unix_socket=s&tcp_keepalive=60"):
        with pytest.raises(ValueError):
            ConnectOptions.from_url("mysql://u@" + suffix)


def test_url_components() -> None:
    default = ConnectOptions.from_url("mysql://u@127.0.0.1/")
    for key, value in PROPERTIES.items():
        assert getattr(default, key) == value
    parse: Any = ConnectOptions.from_url
    with pytest.raises(TypeError):
        parse(123)
    for suffix, port in (("", 3306), (":3307", 3307)):
        options = ConnectOptions.from_url(f"MySQL://a+b%2Bc:p:q@[::1]{suffix}/a%2Fb%252F?sql_mode=+%2B")
        assert (options.user, options.host, options.port) == ("a+b+c", "::1", port)
        assert options.has_password and options.database == "a/b%2F" and options.sql_mode == "++"


@pytest.mark.parametrize("suffix", [
    "u@[::%31]", "u@[::1%25lo]", "u@a%3Ab", "u@::1", "u@h:0", "u@h:65536", "u@h:+1",
    "u@h/a/b", "u@h/db/", "u@h//", "u@h?", "u@h#", "u@h#x", "u@h?&charset=ascii",
    "u@h?charset=ascii&", "u@h?charset=ascii&&autocommit=true", "u@h?charset", "user:@host",
    "host", "u@@h", "@h", "u@", "u@h?charset=ascii&char%73et=ascii", "u@h?unix_socket=s",
    "u@:3307?unix_socket=s", "u@h/%", "u@h/%FF", "u@h/%00", "u@h?wait_timeout=0.5",
    *[f"u@h?{key}=x" for key in ("unknown", "user", "password", "host", "port", "database",
                                "ssl", "init_sql", "server_public_key", "ssl_ca_file", "ssl_ca_dir",
                                "ssl_cert_file", "ssl_key_file", "ssl_server_name", "Charset")],
    *[f"u@h?{key}_timeout={value}" for key in ("connect", "read", "write", "operation")
      for value in ("1e-3", "1E2", "none", "+1", "nan", "inf")],
])
def test_invalid_url(suffix: str) -> None:
    with pytest.raises(ValueError):
        ConnectOptions.from_url("mysql://" + suffix)


def test_cold_import_and_deferred_trust(tmp_path: Path) -> None:
    subprocess.run([sys.executable, "-I", "-B", "-c", """
import sys, os
import sqlaero
o = sqlaero.ConnectOptions.from_url("mysql://u@h?ssl_mode=VERIFY_CA")
tls = sqlaero.SSL(mode="REQUIRED")
assert o.replace(ssl=tls).ssl is tls
if os.name != "nt":
    assert o.replace(unix_socket="s").unix_socket == "s"
for key in dir(o):
    if not key.startswith("_"):
        getattr(o, key)
assert not {"pathlib", "pyarrow", "pandas", "polars", "numpy"}.intersection(sys.modules)
"""], env=dict(os.environ, SSL_CERT_FILE=str(tmp_path / "missing"), SSL_CERT_DIR=str(tmp_path)), check=True, timeout=30)


def test_direct_error_order(tmp_path: Path) -> None:
    direct: Any = connect
    options = ConnectOptions(user="u")
    for args, kwargs in [((options,), dict(user="x")), ((), dict(options=options)), ((None,), {}),
                         ((None,), dict(user="u")), (("root",), {}), ((), {})]:
        with pytest.raises(TypeError):
            direct(*args, **kwargs)
    if os.name != "nt":
        with pytest.raises(TypeError, match="multi_statements"):
            direct(user="u", unix_socket="u.sock", ssl=SSL(server_name="localhost"), multi_statements=0)
        with pytest.raises(ValueError, match="server_name"):
            direct(user="u", unix_socket="u.sock", ssl=SSL(server_name="localhost"))

    class SlowPath:
        def __fspath__(self) -> str:
            time.sleep(0.08)
            return str(tmp_path / "missing")

    with pytest.raises(TypeError, match="local_infile"):
        direct(user="u", server_public_key=SlowPath(), connect_timeout=0.05, local_infile=1)
    with pytest.raises(OperationalTimeoutError) as caught:
        direct(user="u", server_public_key=SlowPath(), connect_timeout=0.05)
    assert caught.value.code == SQLAeroErrorCode.CONNECT_DEADLINE
    assert caught.value.error_info.stage == "connect"


@pytest.mark.parametrize("extra,width", [({}, 882), (dict(sql_mode="ANSI"), 919),
                                         (dict(collation="utf8mb4_bin"), 868)])
def test_merged_settings_packet(extra: dict[str, Any], width: int) -> None:
    settings = {**TIMEOUTS, **extra}
    query = "&".join(f"{key}={value}" for key, value in settings.items())
    original = ConnectOptions(user="u", **TIMEOUTS)

    def parse(max_allowed_packet: int) -> ConnectOptions:
        return ConnectOptions.from_url(f"mysql://u@h?{query}&max_allowed_packet={max_allowed_packet}")

    for build in (partial(ConnectOptions, user="u", **settings), parse, partial(original.replace, **extra)):
        with pytest.raises(ValueError, match="max_allowed_packet"):
            build(max_allowed_packet=width - 1)
        assert build(max_allowed_packet=width).max_allowed_packet == width
    assert original.replace(max_allowed_packet=881, innodb_lock_wait_timeout=None).innodb_lock_wait_timeout is None
    cleared = original.replace(max_allowed_packet=1, net_read_timeout=None, net_write_timeout=None,
                               wait_timeout=None, innodb_lock_wait_timeout=None)
    assert cleared.max_allowed_packet == 1


@pytest.mark.parametrize("kind", ["url", "integer"])
def test_interrupt_inside_native_call(kind: str) -> None:
    source = """
import sys
sys.path.insert(0, sys.argv[1])
from tests._native_signal import NativeAlarm, native_call_offsets
from functools import partial
from sqlaero import ConnectOptions

url = "mysql://u@h/" + "x" * 32_000_000
value = 1 << 20_000_000

def run_url():
    return ConnectOptions.from_url(url)

construct = partial(ConnectOptions, user="u", wait_timeout=value, max_allowed_packet=6_021_415)
def run_integer():
    # 6,020,600 digits plus 815 bytes. The upper bound is one digit larger.
    return construct()

run = run_url if sys.argv[2] == "url" else run_integer
offsets = native_call_offsets(run.__code__)
marker = KeyboardInterrupt()

def interrupt(number, frame):
    if frame and frame.f_code is run.__code__ and frame.f_lasti in offsets:
        alarm.cancel()
        raise marker

alarm = NativeAlarm(interrupt)
try:
    alarm.start(0.005, 0.005, wait_ready=True)
    try:
        run()
    except KeyboardInterrupt as error:
        assert error is marker
    else:
        raise AssertionError("native call was not interrupted")
finally:
    alarm.close()
"""
    subprocess.run([sys.executable, "-I", "-B", "-c", source, str(Path(__file__).parent.parent), kind],
                   timeout=30, check=True, **private_console_options())


def test_single_allocation_failures() -> None:
    source = """
import _testcapi as api
import os
from functools import partial
import gc
import sys, sysconfig
from sqlaero import ConnectOptions, connect

o = ConnectOptions(user="u", password="secret", init_sql="SELECT 1")
parse = ConnectOptions.from_url
invalid = [
    partial(connect, None), partial(connect, "x"), partial(connect, options=o),
    partial(connect, o, user="u"), partial(ConnectOptions, "u"),
    partial(ConnectOptions, user="u", ssl=5), partial(o.replace, "u"),
    partial(o.__replace__, "u"), partial(o.replace, ssl=5), partial(parse, 3),
    partial(parse), partial(parse, "a", "b"), partial(parse, other="no"), partial(parse, "a", url="b"),
]
valid = [partial(ConnectOptions, user="u"), partial(parse, "mysql://u@h"), partial(o.replace)]
inject = getattr(api, "call_with_nomemory", None)
enable = api.set_nomemory
disable = api.remove_mem_hooks

def attempt(operation, offset):
    if inject is not None:
        return inject(offset, offset + 1, operation)
    enable(offset, offset + 1)
    try:
        return operation()
    finally:
        disable()

for operation in invalid + valid:
    failures = completed = 0
    gc.collect()
    for offset in range(64):
        try:
            result = attempt(operation, offset)
        except MemoryError:
            failures += 1
        except TypeError:
            assert operation in invalid
            completed += 1
        else:
            assert operation in valid and type(result) is ConnectOptions and result.user == "u"
            completed += 1
        retry = o.replace()
        assert retry.user == "u" and retry.has_password and retry.init_sql == ("SELECT 1",)
    assert failures and completed, (operation, failures, completed)

expected = {
    "compression": ("zlib",),
    "init_sql": ("SELECT 1",),
    "repr": "ConnectOptions(has_password=False, has_server_public_key=False)",
    "wait_timeout": 1 << 300,
    "connect_timeout": 0.5,
}
if os.name != "nt":
    expected["unix_socket"] = "/tmp/数据库.sock"

for name, value in expected.items():
    failures = completed = 0
    for offset in range(64):
        if name == "unix_socket":
            options = ConnectOptions(user="u", unix_socket=value)
        else:
            options = parse("mysql://u@h?compression=zlib").replace(
                init_sql="SELECT 1", wait_timeout=1 << 300, connect_timeout=0.5)
        read = partial(repr, options) if name == "repr" else partial(getattr, options, name)
        if name == "connect_timeout":
            gc.collect()  # Clear the float free list before injecting.
        try:
            result = attempt(read, offset)
        except MemoryError:
            failures += 1
        else:
            assert (result.algorithms if name == "compression" else result) == value
            completed += 1
        retry = read()
        assert (retry.algorithms if name == "compression" else retry) == value
        assert options.user == "u"
    assert failures and completed, (name, failures, completed)
if sysconfig.get_config_var("Py_GIL_DISABLED"):
    assert not sys._is_gil_enabled()
"""
    subprocess.run([sys.executable, "-I", "-B", "-c", source], check=True, timeout=45)


def check_thread_mode() -> None:
    if sysconfig.get_config_var("Py_GIL_DISABLED"):
        assert not getattr(sys, "_is_gil_enabled")()


def test_concurrent_cold_properties() -> None:
    check_thread_mode()
    options = ConnectOptions.from_url("mysql://u@h?ssl_mode=VERIFY_CA&compression=zlib").replace(
        init_sql=["SELECT 1"], wait_timeout=1 << 300)
    barrier = Barrier(8)

    def read(_: int) -> tuple[Any, ...]:
        barrier.wait(timeout=10)
        check_thread_mode()
        return tuple(getattr(options, key) for key in PROPERTIES)

    with ThreadPoolExecutor(max_workers=8) as pool:
        results = list(pool.map(read, range(8)))
    assert all(row == results[0] for row in results)
    assert options.wait_timeout == 1 << 300 and options.init_sql == ("SELECT 1",)
    check_thread_mode()


def fixture_options(label: str) -> ConnectOptions:
    state = fixture_state(label)
    return ConnectOptions(user="sqlaero", password=state["test_password"], database="sqlaero_test",
                          port=fixture_port(label), operation_timeout=10,
                          ssl=SSL(mode="VERIFY_CA", ca_file=ROOT / "tls/ca.pem"))


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("seconds", [None, 120])
def test_live_keepalive(label: str, seconds: int | None) -> None:
    with connect(fixture_options(label).replace(tcp_keepalive=seconds)) as connection:
        assert connection.tcp_keepalive == seconds
        with pytest.raises(AttributeError):
            setattr(connection, "tcp_keepalive", 1)
    assert connection.tcp_keepalive == seconds


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_live_reuse(label: str, tmp_path: Path) -> None:
    key = tmp_path / "public.pem"
    key.write_bytes((ROOT / label / "data/public_key.pem").read_bytes())
    options = fixture_options(label).replace(
        server_public_key=key, charset="utf8mb4", collation="utf8mb4_bin", autocommit=False,
        sql_mode="STRICT_TRANS_TABLES", init_sql=["SET @a=41", "SET @a=@a+1"], compression="zlib",
        net_read_timeout=31, net_write_timeout=32, wait_timeout=90, innodb_lock_wait_timeout=34,
        decode_json=True, use_decimal=False)
    key.unlink()
    ids: set[int] = set()
    with connect(options) as first, connect(options) as second:
        for connection in (first, second):
            assert not hasattr(connection, "options")
            assert connection.compression and connection.compression.algorithms == ("zlib",)
            assert connection.tls_info and connection.tls_info.mode == "VERIFY_CA"
            assert connection.decode_json and not connection.use_decimal
            with connection.cursor() as cursor:
                cursor.execute("SELECT CONNECTION_ID(), DATABASE(), @@character_set_connection, "
                               "@@collation_connection, @@autocommit, @@sql_mode, @a, @@net_read_timeout, "
                               "@@net_write_timeout, @@wait_timeout, @@innodb_lock_wait_timeout, "
                               "JSON_OBJECT('x', 2), CAST(1.25 AS DECIMAL(4,2))")
                row = cursor.fetchone()
                assert row and row[1:] == ("sqlaero_test", "utf8mb4", "utf8mb4_bin", 0,
                                           "STRICT_TRANS_TABLES", 42, 31, 32, 90, 34, {"x": 2}, 1.25)
                assert isinstance(row[0], int)
                ids.add(row[0])
    assert len(ids) == 2 and first.closed and second.closed
    with connect(options.replace(ssl=SSL(mode="DISABLED"))) as plain:
        assert plain.tls_info is None and plain.ping()


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_live_url_and_anonymous_tls(label: str, monkeypatch: pytest.MonkeyPatch) -> None:
    password = fixture_state(label)["test_password"]
    base = ConnectOptions.from_url(
        f"mysql://sqlaero@127.0.0.1:{fixture_port(label)}/sqlaero_test?ssl_mode=REQUIRED"
    ).replace(password=password, operation_timeout=10)
    with connect(base) as tcp:
        assert tcp.tls_info and tcp.tls_info.server_name == "127.0.0.1"
    path = ROOT / f"{label}.sock"
    url = f"mysql://sqlaero@/sqlaero_test?unix_socket={quote(str(path), safe='')}"
    if os.name == "nt":
        with pytest.raises(ValueError, match="unix_socket"):
            ConnectOptions.from_url(url)
        return
    unix = ConnectOptions.from_url(url).replace(password=password, ssl=base.ssl)
    with connect(unix) as client:
        assert client.tls_info and client.tls_info.mode == "REQUIRED"
        assert client.tls_info.server_name is None and "sqlaero.invalid" not in str(client.tls_info)
    ca = ROOT / "tls/ca.pem"
    monkeypatch.setenv("SSL_CERT_FILE", str(ca))
    monkeypatch.setenv("SSL_CERT_DIR", str(ROOT / "empty-trust-directory"))
    system = SSL(mode="VERIFY_CA")
    appended = SSL(mode="VERIFY_CA", ca_mode="append", ca_file=ca)
    if sys.platform == "darwin":
        # Security.framework ignores SSL_CERT_FILE. The private fixture root
        # must remain untrusted by the system on both transports.
        for endpoint in (base, unix):
            with pytest.raises(OperationalError) as caught:
                connect(endpoint.replace(ssl=system))
            assert caught.value.code == SQLAeroErrorCode.TLS
        policies = [appended]
    else:
        monkeypatch.setenv("SSL_CERT_FILE", str(ROOT / "missing-ca.pem"))
        policies = [system, appended]
    def verify(endpoint: ConnectOptions) -> None:
        barrier.wait(timeout=10)
        with connect(endpoint) as client:
            info = client.tls_info
            assert info and info.mode == "VERIFY_CA" and info.server_name == endpoint.host
            assert "sqlaero.invalid" not in str(info) + repr(info)
            check_thread_mode()

    for tls in policies:
        options = base.replace(ssl=tls)
        anonymous = options.replace(unix_socket=path)
        assert anonymous.ssl is options.ssl is tls
        barrier = Barrier(8)
        with ThreadPoolExecutor(max_workers=8) as pool:
            list(pool.map(verify, [options, anonymous] * 4))
        with connect(anonymous) as client:
            assert client.tls_info and client.tls_info.server_name is None


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_concurrent_connections(label: str) -> None:
    check_thread_mode()
    options = fixture_options(label)
    barrier = Barrier(8)

    def query(_: int) -> int:
        barrier.wait(timeout=10)
        with connect(options) as client, client.cursor() as cursor:
            cursor.execute("SELECT CONNECTION_ID(), DATABASE()")
            row = cursor.fetchone()
            assert row and row[1] == "sqlaero_test"
            check_thread_mode()
            assert isinstance(row[0], int)
            return row[0]
        raise AssertionError("query did not complete")

    with ThreadPoolExecutor(max_workers=8) as pool:
        assert len(set(pool.map(query, range(8)))) == 8
    check_thread_mode()


@pytest.mark.parametrize("caller", ["ConnectOptions", "connect", "aconnect", "replace", "__replace__"])
def test_connection_keyword_preview(caller: str) -> None:
    import sqlaero

    class Key(str):
        def __str__(self) -> str:
            raise AssertionError("unexpected str hook")

        def __repr__(self) -> str:
            raise AssertionError("unexpected repr hook")

    options = ConnectOptions(user="u")
    target = getattr(options if caller in ("replace", "__replace__") else sqlaero, caller)
    prefix = "🌊" * 59 + "'\"\\\n"
    escaped = "🌊" * 59 + r"""\'\"\\\n"""
    for suffix, expected in (("", ""), ("界", "界"), ("界Z", "界…"), ("界" + "雪" * 10000, "界…")):
        with pytest.raises(TypeError) as caught:
            target(**{Key(prefix + suffix): None})
        text = str(caught.value)
        assert text.startswith(f"{caller}()")
        assert text.endswith(f"'{escaped}{expected}'")
        assert text.splitlines() == [text]
    with pytest.raises(TypeError, match="^invalid keyword name$"):
        target(**{Key("\ud800"): None})


def test_keyword_encoding_and_secondary_caller_names() -> None:
    options = ConnectOptions(user="u")
    for target in (ConnectOptions.from_url, options.replace, options.__replace__):
        call: Any = target
        with pytest.raises(TypeError, match="^invalid keyword name$"):
            call(**{"\ud800": None})
    replace: Any = options.__replace__
    with pytest.raises(TypeError, match="__replace__"):
        replace(unknown=None)


def test_declared_order_precedes_combinations_and_path_callbacks() -> None:
    from sqlaero import aconnect

    class Trap:
        def __fspath__(self) -> str:
            raise AssertionError("unexpected path callback")

    for target in (ConnectOptions, connect, aconnect, ConnectOptions(user="u").replace):
        call: Any = target
        names = list(DEFAULTS)
        for first, second in zip(names, names[1:]):
            settings: dict[str, Any] = {"user": "u", second: object(), first: object()}
            with pytest.raises(TypeError, match=first):
                call(**settings)
        with pytest.raises(ValueError, match="statement_cache_size"):
            call(user="u", unix_socket=Trap(), host="localhost", statement_cache_size=4097)
        with pytest.raises(ValueError, match="max_allowed_packet"):
            call(user="u", server_public_key=Trap(), max_allowed_packet=881, **TIMEOUTS)
        for empty in (list[str](), ()):
            with pytest.raises(ValueError, match="init_sql"):
                call(user="u", init_sql=empty)


def test_exact_connection_tokens_and_url_csv() -> None:
    for mode in ("PREFERRED", "required", " REQUIRED"):
        with pytest.raises(ValueError, match="mode"):
            cast(Any, SSL)(mode=mode)
    for name, value in (("charset", " utf8"), ("collation", "latin1_bin "),
                        ("max_allowed_packet", "1\tMB"), ("compression", "zstd,zlib")):
        with pytest.raises(ValueError):
            invalid: dict[str, Any] = {name: value}
            ConnectOptions(user="u", **invalid)
    parsed = ConnectOptions.from_url("mysql://u@h?compression=zstd,zlib&autocommit=TrUe")
    assert parsed.compression and parsed.compression.algorithms == ("zlib", "zstd")
    assert parsed.autocommit is True
    assert ConnectOptions(user="u", max_allowed_packet="1  mIb").max_allowed_packet == 1 << 20


def test_server_key_byte_limit_at_the_file_and_inline_boundaries(tmp_path: Path) -> None:
    material = PUBLIC_KEY.ljust(4 << 20, b" ")
    path = tmp_path / "server.pem"
    path.write_bytes(material)
    for source in (path, material):
        assert ConnectOptions(user="u", server_public_key=source).has_server_public_key
    path.write_bytes(material + b"x")
    for source in (path, material + b"x"):
        with pytest.raises(ValueError, match="server_public_key"):
            ConnectOptions(user="u", server_public_key=source)


@pytest.mark.parametrize("entry", ["ConnectOptions", "connect", "aconnect", "replace", "__replace__"])
def test_tls_identity_precedes_key_path(entry: str) -> None:
    from sqlaero import aconnect

    options = ConnectOptions(user="u")
    factories: dict[str, Any] = dict(ConnectOptions=ConnectOptions, connect=connect, aconnect=aconnect,
                                     replace=options.replace, __replace__=options.__replace__)

    class Source:
        calls = 0

        def __fspath__(self) -> str:
            self.calls += 1
            raise PermissionError(13, "path callback")

    source = Source()
    factory = factories[entry]
    with pytest.raises(ValueError, match="host"):
        factory(user="u", host="db..example", server_public_key=source)
    assert source.calls == 0
    for policy in (SSL(mode="DISABLED"), SSL(server_name="localhost")):
        source = Source()
        with pytest.raises(PermissionError):
            factory(user="u", host="db..example", ssl=policy, server_public_key=source)
        assert source.calls == 1
