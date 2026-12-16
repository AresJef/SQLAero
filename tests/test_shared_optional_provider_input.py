"""Optional sources use only already-loaded identities and retry misses."""

import importlib.util
import subprocess
import sys
import textwrap

import pytest

from _native_signal import private_console_options


@pytest.mark.parametrize(
    ("provider", "case", "expected"),
    [
        ("enum", "provider.Enum('Token', {'FIVE': 5}).FIVE", b"5"),
        ("uuid", "provider.UUID(int=0)", b'"00000000-0000-0000-0000-000000000000"'),
        ("numpy", "provider.array([1, 2], dtype='i2')", b"[1,2]"),
    ],
)
def test_none_provider_entry_does_not_import_or_seed_the_identity_cache(
    provider: str, case: str, expected: bytes,
) -> None:
    if importlib.util.find_spec(provider) is None:
        pytest.skip(f"{provider} is unavailable")
    check_none_provider_entry(provider, case, expected)


def check_none_provider_entry(provider: str, case: str, expected: bytes) -> None:
    script = textwrap.dedent("""
        import builtins
        import importlib
        import sys
        from sqlaero import json_dumps

        name, case, expected = sys.argv[1:]
        saved = sys.modules.get(name)
        original_import = builtins.__import__

        def no_provider_import(module, *args, **kwargs):
            if module == name or module.startswith(name + "."):
                raise AssertionError("unexpected import: " + module)
            return original_import(module, *args, **kwargs)

        def reject_unknown():
            try:
                json_dumps(object())
            except TypeError:
                pass
            else:
                raise AssertionError("an unknown source should be rejected")

        sys.modules[name] = None
        builtins.__import__ = no_provider_import
        try:
            reject_unknown()
            assert sys.modules[name] is None
        finally:
            builtins.__import__ = original_import
            if saved is None:
                del sys.modules[name]
            else:
                sys.modules[name] = saved

        provider = importlib.import_module(name)
        source = eval(case, {"provider": provider})
        had_mask_module = "numpy.ma" in sys.modules
        builtins.__import__ = no_provider_import
        try:
            if name == "polars":
                # Probe Polars entry identities without asking Polars itself
                # to construct a dtype, which can call its own import hook.
                reject_unknown()
            else:
                assert json_dumps(source) == bytes.fromhex(expected)
            assert ("numpy.ma" in sys.modules) == had_mask_module
        finally:
            builtins.__import__ = original_import

        if name == "polars":
            assert json_dumps(source) == bytes.fromhex(expected)
        if name == "numpy":
            ma = importlib.import_module("numpy.ma")
            source = ma.array([True, False], mask=[False, True])
            # The retained parent binding still identifies existing masked
            # arrays when a caller disables subsequent imports of numpy.ma.
            sys.modules["numpy.ma"] = None
            builtins.__import__ = no_provider_import
            try:
                assert json_dumps(source) == b"[true,null]"
                assert sys.modules["numpy.ma"] is None
            finally:
                builtins.__import__ = original_import
                sys.modules["numpy.ma"] = ma
    """)
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-c", script, provider, case, expected.hex()],
        capture_output=True, text=True, timeout=30, **private_console_options(),
    )
    assert result.returncode == 0, result.stdout + result.stderr


def check_provider_script(script: str, *args: str) -> None:
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-c", textwrap.dedent(script), *args],
        capture_output=True, text=True, timeout=30, **private_console_options(),
    )
    assert result.returncode == 0, result.stdout + result.stderr


@pytest.mark.parametrize("name", ["pandas", "pyarrow"])
@pytest.mark.parametrize("state", ["none", "placeholder", "initializing"])
def test_optional_provider_unready_entries_are_ignored(name: str, state: str) -> None:
    pytest.importorskip("numpy")
    check_optional_provider_unready(name, state, warm=False)


@pytest.mark.parametrize("state", ["none", "placeholder", "initializing"])
def test_pandas_warm_catalog_ignores_unready_entries(state: str) -> None:
    pytest.importorskip("pandas")
    check_optional_provider_unready("pandas", state, warm=True)


def check_optional_provider_unready(name: str, state: str, *, warm: bool) -> None:
    check_provider_script("""
        import builtins
        from enum import Enum
        import importlib
        from importlib.machinery import ModuleSpec
        import sys
        from types import ModuleType
        from uuid import UUID

        import numpy
        from sqlaero import _sqlaero, json_dumps

        name, state, mode = sys.argv[1:]
        assert name not in sys.modules
        attribute_reads = []

        def unexpected_attribute(attribute):
            attribute_reads.append(attribute)
            raise AttributeError("unfinished provider attribute: " + attribute)

        class Placeholder:
            __getattr__ = staticmethod(unexpected_attribute)

        if state == "none":
            entry = None
        elif state == "placeholder":
            entry = Placeholder()
        else:
            entry = ModuleType(name)
            entry.__spec__ = ModuleSpec(name, loader=None)
            entry.__spec__._initializing = True
            entry.__getattr__ = unexpected_attribute
        sys.modules[name] = entry

        class E(Enum):
            A = 7

        uuid = UUID(int=0)
        text = b"00000000-0000-0000-0000-000000000000"
        original_import = builtins.__import__

        class ForbidProviderImport:
            def find_spec(self, fullname, path=None, target=None):
                if fullname == name or fullname.startswith(name + "."):
                    raise AssertionError("unexpected provider import: " + fullname)

        def no_provider_import(module, *args, **kwargs):
            if module == name or module.startswith(name + "."):
                raise AssertionError("unexpected provider import: " + module)
            return original_import(module, *args, **kwargs)

        def encode_unrelated():
            assert json_dumps(uuid) == b'"' + text + b'"'
            assert json_dumps(E.A) == b"7"
            assert _sqlaero._encode_value(uuid).to_bytes() == b"'" + text + b"'"
            try:
                json_dumps(object())
            except TypeError as error:
                assert "unsupported JSON input" in str(error)
            else:
                raise AssertionError("an unknown source should be rejected")

        finder = ForbidProviderImport()
        sys.meta_path.insert(0, finder)
        builtins.__import__ = no_provider_import
        try:
            encode_unrelated()
            assert sys.modules[name] is entry
            assert attribute_reads == []
        finally:
            builtins.__import__ = original_import
            sys.meta_path.remove(finder)
        del sys.modules[name]
        if mode == "cold":
            sys.exit(0)

        provider = importlib.import_module(name)
        source = provider.Series([7]) if name == "pandas" else provider.array([7])
        assert json_dumps(source) == b"[7]"
        assert _sqlaero._encode_value(source).to_bytes() == b"(7)"
        # Exercise a warm lookup against the very same module and export
        # while the import flag is set.
        if state == "initializing":
            entry = provider
            spec = provider.__spec__
            saved_flag = spec._initializing
            spec._initializing = True
        sys.modules[name] = entry
        builtins.__import__ = no_provider_import
        try:
            encode_unrelated()
            try:
                json_dumps(source)
            except TypeError:
                pass
            else:
                raise AssertionError("the unready provider used a warm catalog")
            assert sys.modules[name] is entry
            assert attribute_reads == []
        finally:
            builtins.__import__ = original_import
            if state == "initializing":
                spec._initializing = saved_flag
            sys.modules[name] = provider
        assert json_dumps(source) == b"[7]"
    """, name, state, "warm" if warm else "cold")


@pytest.mark.parametrize("change", ["reload", "reimport"])
def test_pandas_catalog_follows_module_and_export(change: str) -> None:
    pytest.importorskip("pandas")
    check_optional_provider_reload("pandas", change)


def check_optional_provider_reload(name: str, change: str) -> None:
    check_provider_script("""
        import importlib
        import sys
        from sqlaero import _sqlaero, json_dumps

        name, change = sys.argv[1:]
        export = "Series" if name == "pandas" else "Array"

        def source(module):
            return module.Series([7]) if name == "pandas" else module.array([7])

        def encode(value):
            return json_dumps(value), _sqlaero._encode_value(value).to_bytes()

        original = importlib.import_module(name)
        old = source(original)
        expected = (b"[7]", b"(7)")
        assert encode(old) == expected
        if name == "pandas":
            first_na, first_nat = original.NA, original.NaT
            first_timestamp = original.Timestamp("2024-01-01T00:00:00.000000007")
            timestamp = (b'"2024-01-01T00:00:00.000000007"', b"'2024-01-01 00:00:00'")
            assert encode(first_timestamp) == timestamp

        if change == "reload":
            current = importlib.reload(original)
            assert current is original
        else:
            del sys.modules[name]
            current = importlib.import_module(name)
            assert current is not original
        current_value = source(current)
        assert encode(current_value) == expected

        # Both packages can reuse native exports from retained submodules.
        # Force a distinct export identity after the actual reload/reimport.
        canonical = vars(current)[export]
        setattr(current, export, type(export, (), {}))
        try:
            for value in (old, current_value):
                try:
                    json_dumps(value)
                except TypeError:
                    pass
                else:
                    raise AssertionError("accepted a source from a superseded catalog")
            if name == "pandas":
                saved = current.NA, current.NaT, current.Timestamp
                current.NA, current.NaT, current.Timestamp = object(), object(), current.Timedelta
                try:
                    assert encode(current.NA) == (b"null", b"NULL")
                    assert encode(current.NaT) == (b"null", b"NULL")
                    assert encode(first_na) == (b"null", b"NULL")
                    assert encode(first_nat) == (b"null", b"NULL")
                    assert encode(first_timestamp) == timestamp
                finally:
                    current.NA, current.NaT, current.Timestamp = saved
        finally:
            setattr(current, export, canonical)
        assert encode(current_value) == expected
    """, name, change)


@pytest.mark.parametrize("mode", ["warm", "cold"])
def test_pandas_frame_reload_with_stable_series(mode: str) -> None:
    pytest.importorskip("pandas")
    check_provider_script("""
        import importlib
        import sys
        import pandas as pd
        import pandas.core.api as api
        import pandas.core.frame as frame
        from sqlaero import _sqlaero, json_dumps

        old_class, series = pd.DataFrame, pd.Series
        if sys.argv[1] == "warm":
            assert json_dumps(old_class({"k": [7]})) == b'[{"k":7}]'
        importlib.reload(frame)
        importlib.reload(api)
        assert importlib.reload(pd) is pd
        assert pd.Series is series and pd.DataFrame is not old_class
        value = pd.DataFrame({"k": [7]})
        assert value.shape == (1, 1) and value.iloc[0, 0] == 7
        assert json_dumps(value) == b'[{"k":7}]'
        assert _sqlaero._encode_value(value).to_bytes() == b"((7))"
    """, mode)


def test_pandas_scalar_exports_refresh_with_stable_series() -> None:
    pytest.importorskip("pandas")
    check_provider_script("""
        import pandas as pd
        from sqlaero import _sqlaero, json_dumps

        def encode(value):
            return json_dumps(value), _sqlaero._encode_value(value).to_bytes()

        series = pd.Series
        old_na, old_nat = pd.NA, pd.NaT
        old_timestamp = pd.Timestamp("2024-01-01T00:00:00.000000007")
        timestamp = (b'"2024-01-01T00:00:00.000000007"', b"'2024-01-01 00:00:00'")
        null = (b"null", b"NULL")
        assert encode(old_timestamp) == timestamp
        assert encode(old_na) == encode(old_nat) == null
        pd.NA, pd.NaT, pd.Timestamp = object(), object(), pd.Timedelta
        assert pd.Series is series
        assert encode(pd.NA) == encode(pd.NaT) == null
        assert encode(old_na) == encode(old_nat) == null
        assert encode(old_timestamp) == timestamp
    """)


def test_pandas_probe_while_real_import_is_paused() -> None:
    pytest.importorskip("pandas")
    check_provider_import_pause("pandas")


@pytest.mark.parametrize("warm", [False, True])
def test_pandas_arrays_initializing_defers_missing_array_exports(warm: bool) -> None:
    pytest.importorskip("pandas")
    check_provider_script("""
        import sys
        from uuid import UUID
        import pandas as pd
        from sqlaero import _sqlaero, json_dumps

        series = pd.Series([7])
        if sys.argv[1] == "True":
            assert json_dumps(series) == b"[7]"
        array_type = pd.arrays.IntegerArray
        spec = pd.arrays.__spec__
        saved = getattr(spec, "_initializing", False)
        spec._initializing = True
        del pd.arrays.IntegerArray
        try:
            value = UUID(int=7)
            assert json_dumps(value) == b'"00000000-0000-0000-0000-000000000007"'
            assert _sqlaero._encode_value(value).to_bytes() == b"'00000000-0000-0000-0000-000000000007'"
        finally:
            pd.arrays.IntegerArray = array_type
            spec._initializing = saved
        assert json_dumps(series) == b"[7]"
    """, str(warm))


def check_provider_import_pause(name: str) -> None:
    check_provider_script("""
        from concurrent.futures import ThreadPoolExecutor
        from enum import Enum
        from importlib import abc, import_module, machinery
        import sys
        from threading import Event
        from uuid import UUID

        import numpy
        from sqlaero import _sqlaero, json_dumps

        name = sys.argv[1]
        assert name not in sys.modules
        ready, resume = Event(), Event()

        class PausedLoader(abc.Loader):
            def __init__(self, loader):
                self.loader = loader

            def create_module(self, spec):
                return self.loader.create_module(spec)

            def exec_module(self, module):
                ready.set()
                assert resume.wait(10), "paused import was not released"
                self.loader.exec_module(module)

        class PauseImport(abc.MetaPathFinder):
            def find_spec(self, fullname, path, target=None):
                if fullname != name:
                    return None
                spec = machinery.PathFinder.find_spec(fullname, path, target)
                spec.loader = PausedLoader(spec.loader)
                return spec

        class E(Enum):
            A = 7

        finder = PauseImport()
        sys.meta_path.insert(0, finder)
        with ThreadPoolExecutor(max_workers=1) as pool:
            imported = pool.submit(import_module, name)
            try:
                assert ready.wait(10), "provider did not reach its real loader"
                pending = sys.modules[name]
                assert pending.__spec__._initializing
                uuid = UUID(int=0)
                text = b"00000000-0000-0000-0000-000000000000"
                assert json_dumps(uuid) == b'"' + text + b'"'
                assert json_dumps(E.A) == b"7"
                assert _sqlaero._encode_value(uuid).to_bytes() == b"'" + text + b"'"
                try:
                    json_dumps(object())
                except TypeError as error:
                    assert "unsupported JSON input" in str(error)
                else:
                    raise AssertionError("an unknown source should be rejected")
                assert sys.modules[name] is pending and pending.__spec__._initializing
            finally:
                resume.set()
            provider = imported.result(10)
        sys.meta_path.remove(finder)
        assert provider is pending and not provider.__spec__._initializing
        value = provider.Series([7]) if name == "pandas" else provider.array([7])
        assert json_dumps(value) == b"[7]"
        assert _sqlaero._encode_value(value).to_bytes() == b"(7)"
    """, name)


def test_mask_survives_before_import_publishes_the_numpy_parent_binding() -> None:
    pytest.importorskip("numpy")
    check_provider_script("""
        import builtins
        from concurrent.futures import ThreadPoolExecutor
        from importlib import abc, import_module, machinery
        import sys
        from threading import Event

        import numpy as np
        from sqlaero import _sqlaero, json_dumps

        assert "numpy.ma" not in sys.modules and "ma" not in vars(np)
        ready, publish = Event(), Event()

        class PausePublication(abc.MetaPathFinder):
            def find_spec(self, fullname, path, target=None):
                if fullname != "numpy.ma":
                    return None
                spec = machinery.PathFinder.find_spec(fullname, path, target)
                loader = spec.loader
                spec.loader = self

                def exec_module(module):
                    loader.exec_module(module)
                    ready.set()
                    assert publish.wait(10), "parent publication was not released"

                self.exec_module = exec_module
                return spec

            def create_module(self, spec):
                return None

        finder = PausePublication()
        sys.meta_path.insert(0, finder)
        with ThreadPoolExecutor(max_workers=2) as pool:
            loaded = pool.submit(import_module, "numpy.ma")
            try:
                assert ready.wait(10)
                core = import_module("numpy.ma.core")
                assert "ma" not in vars(np)
                assert sys.modules["numpy.ma"].__spec__._initializing
                data = core.MaskedArray([True, False, True], mask=[False, True, True])
                original_import = builtins.__import__

                def no_mask_import(name, *args, **kwargs):
                    if name == "numpy.ma" or name.startswith("numpy.ma."):
                        raise AssertionError("unexpected mask import: " + name)
                    return original_import(name, *args, **kwargs)

                def encode():
                    return json_dumps(data), _sqlaero._encode_value(data).to_bytes()

                builtins.__import__ = no_mask_import
                try:
                    result = pool.submit(encode)
                    actual = result.result(5)
                    assert actual == (b"[true,null,null]", b"(1,NULL,NULL)"), actual
                    assert "ma" not in vars(np)
                finally:
                    builtins.__import__ = original_import
            finally:
                publish.set()
            assert loaded.result(10) is vars(np)["ma"]
        sys.meta_path.remove(finder)
        assert encode() == (b"[true,null,null]", b"(1,NULL,NULL)")
    """)


@pytest.mark.parametrize("name", ["uuid", "enum"])
@pytest.mark.parametrize("change", ["reload", "reimport"])
def test_provider_reloads_keep_current_and_existing_objects_usable(name: str, change: str) -> None:
    check_provider_script("""
        import builtins
        import importlib
        import sys
        from sqlaero import _sqlaero, json_dumps

        name, change = sys.argv[1:]

        def source(module):
            if name == "uuid":
                return module.UUID(int=7)
            return module.Enum("Token", {"SEVEN": 7}).SEVEN

        def encode(value):
            return json_dumps(value), _sqlaero._encode_value(value).to_bytes()

        if name == "uuid":
            expected = (b'"00000000-0000-0000-0000-000000000007"',
                        b"'00000000-0000-0000-0000-000000000007'")
            export = "UUID"
        else:
            expected = (b"7", b"7")
            export = "Enum"
        original = importlib.import_module(name)
        original_export = vars(original)[export]
        old = source(original)
        assert encode(old) == expected
        if change == "reload":
            module = importlib.reload(original)
            assert module is original
        else:
            del sys.modules[name]
            module = importlib.import_module(name)
            assert module is not original
        assert vars(module)[export] is not original_export
        current = source(module)
        original_import = builtins.__import__

        def no_provider_import(module, *args, **kwargs):
            if module == name:
                raise AssertionError("unexpected import: " + module)
            return original_import(module, *args, **kwargs)

        builtins.__import__ = no_provider_import
        try:
            assert encode(current) == expected
            assert encode(old) == expected
        finally:
            builtins.__import__ = original_import
    """, name, change)


def test_native_provider_reload_keeps_arrays_usable() -> None:
    pytest.importorskip("numpy")
    check_native_provider_reload("numpy", "reload")


def check_native_provider_reload(name: str, change: str) -> None:
    check_provider_script("""
        import importlib
        import sys
        import warnings
        from sqlaero import _sqlaero, json_dumps

        name, change = sys.argv[1:]

        def source(module):
            return module.array([7, 8]) if name == "numpy" else module.Series([7, 8])

        def encode(value):
            return json_dumps(value), _sqlaero._encode_value(value).to_bytes()

        module = importlib.import_module(name)
        old = source(module)
        expected = (b"[7,8]", b"(7,8)")
        assert encode(old) == expected
        with warnings.catch_warnings():
            warnings.filterwarnings("ignore", message="The NumPy module was reloaded")
            if change == "reload":
                current = importlib.reload(module)
                assert current is module
            else:
                del sys.modules[name]
                current = importlib.import_module(name)
                assert current is not module
        assert encode(source(current)) == expected
        assert encode(old) == expected
    """, name, change)


def test_numpy_ready_module_replacement_refreshes_the_array_catalog() -> None:
    pytest.importorskip("numpy")
    check_provider_script("""
        import sys
        from types import ModuleType

        import numpy as np
        from sqlaero import _sqlaero, json_dumps

        data = np.array([1], dtype="datetime64[s]")
        document = b'["1970-01-01T00:00:01"]'
        assert json_dumps(data) == document

        # Re-executing NumPy's package body with retained submodules can fail
        # before it exposes any array API. Supply a ready replacement using
        # the real native types and observe which datetime API is consumed.
        replacement = ModuleType("numpy")
        vars(replacement).update(vars(np))
        reads = []

        def datetime_data(dtype):
            reads.append(dtype)
            return np.datetime_data(dtype)

        replacement.datetime_data = datetime_data
        sys.modules["numpy"] = replacement
        current = replacement.array([1], dtype="datetime64[s]")
        assert json_dumps(current) == document
        assert _sqlaero._encode_value(data).to_bytes() == b"('1970-01-01 00:00:01')"
        assert reads == [data.dtype, data.dtype]
    """)


def test_numpy_metadata_export_refreshes_with_stable_ndarray() -> None:
    pytest.importorskip("numpy")
    check_provider_script("""
        import numpy as np
        from sqlaero import _sqlaero, json_dumps

        value = np.array([1], dtype="datetime64[s]")
        document = b'["1970-01-01T00:00:01"]'
        assert json_dumps(value) == document
        ndarray, datetime_data = np.ndarray, np.datetime_data
        seen = []

        def current_metadata(dtype):
            seen.append(dtype)
            return datetime_data(dtype)

        np.datetime_data = current_metadata
        assert np.ndarray is ndarray
        assert json_dumps(value) == document
        assert _sqlaero._encode_value(value).to_bytes() == b"('1970-01-01 00:00:01')"
        assert seen == [value.dtype, value.dtype]
    """)


def test_cold_provider_replacement_during_export_lookup_is_not_published() -> None:
    check_provider_script("""
        import importlib
        import sys
        from types import ModuleType
        from sqlaero import _sqlaero, json_dumps

        original = importlib.import_module("uuid")
        old = original.UUID(int=7)
        del sys.modules["uuid"]
        current = importlib.import_module("uuid")
        source = current.UUID(int=9)

        transient = ModuleType("uuid")
        reads = []

        def get_export(name):
            if name != "UUID":
                raise AttributeError(name)
            reads.append(name)
            sys.modules["uuid"] = current
            return type(old)

        transient.__getattr__ = get_export
        sys.modules["uuid"] = transient
        expected = b"00000000-0000-0000-0000-000000000009"
        assert json_dumps(source) == b'"' + expected + b'"'
        assert reads == ["UUID"]
        assert _sqlaero._encode_value(source).to_bytes() == b"'" + expected + b"'"
    """)


def test_provider_readers_follow_published_changes_across_threads() -> None:
    pytest.importorskip("pandas")
    check_provider_script("""
        from concurrent.futures import ThreadPoolExecutor
        import importlib
        import sys
        import pandas as pd
        from sqlaero import json_dumps

        class SlotSpec:
            __slots__ = ("_initializing",)

            def __getattr__(self, name):
                raise AssertionError(name)

        class EmptySpec:
            __slots__ = ()

            def __getattr__(self, name):
                raise AssertionError(name)

        source = pd.Series([7])
        def read(ready):
            for _ in range(16):
                try:
                    result = json_dumps(source)
                except TypeError:
                    assert not ready
                else:
                    assert ready and result == b"[7]"

        with ThreadPoolExecutor(max_workers=4) as pool:
            def verify(ready):
                list(pool.map(read, [ready] * 4))

            verify(True)
            for _ in range(3):
                assert importlib.reload(pd) is pd
                verify(True)
                for module in (pd, pd.arrays):
                    original = module.__spec__
                    slot = SlotSpec()
                    module.__spec__ = slot
                    slot._initializing = True
                    verify(False)
                    slot._initializing = False
                    verify(True)
                    module.__spec__ = EmptySpec()
                    verify(True)
                    module.__spec__ = original
                sys.modules["pandas"] = None
                verify(False)
                sys.modules["pandas"] = pd
                verify(True)
                original = pd.arrays.IntegerArray
                del pd.arrays.IntegerArray
                def missing():
                    try:
                        json_dumps(source)
                    except AttributeError as error:
                        assert "IntegerArray" in str(error)
                    else:
                        raise AssertionError("stale array catalog")
                list(pool.map(lambda _: missing(), range(16)))
                pd.arrays.IntegerArray = original
                verify(True)
    """)


@pytest.mark.parametrize("exhaust", ["full", "available", "all_providers"])
def test_provider_watcher_is_optional_and_released(exhaust: str) -> None:
    pytest.importorskip("numpy")
    if exhaust == "all_providers":
        pytest.importorskip("pandas")
    check_provider_script("""
        import ctypes
        import gc
        import sys
        from types import ModuleType
        import numpy as np

        if sys.argv[1] == "all_providers":
            import importlib.util
            import pandas as pd
            loaded_providers = [np, pd]
            values = [pd.Series([7])]
            if importlib.util.find_spec("pyarrow") is not None:
                import pyarrow as pa
                loaded_providers.append(pa)
                values.append(pa.array([7]))
            if importlib.util.find_spec("polars") is not None:
                import polars as pl
                loaded_providers.append(pl)
                values.append(pl.Series([7]))

        # Reserve slots without watching any dictionary. The placeholder
        # callback is never invoked, even if another library watches a dict.
        callback = ctypes.CFUNCTYPE(
            ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p
        )(lambda *_: 0)
        register = ctypes.pythonapi.PyDict_AddWatcher
        register.argtypes = [type(callback)]
        register.restype = ctypes.c_int
        clear = ctypes.pythonapi.PyDict_ClearWatcher
        clear.argtypes = [ctypes.c_int]
        clear.restype = ctypes.c_int

        def reserve_all():
            slots = []
            while True:
                try:
                    slots.append(register(callback))
                except RuntimeError as error:
                    assert "watcher" in str(error)
                    return slots

        def release(slots):
            for slot in slots:
                assert clear(slot) == 0

        free = reserve_all()
        release(free)
        from sqlaero import _sqlaero, json_dumps
        assert json_dumps(7) == b"7"
        held = reserve_all()
        assert len(held) == len(free)
        if sys.argv[1] != "full":
            release(held)
            held = []
        try:
            assert json_dumps(np.int8(7)) == b"7"
            expected = 2  # NumPy exports and the internal import dictionary.
            if sys.argv[1] == "all_providers":
                for value in values:
                    assert json_dumps(value) == b"[7]"
                expected = 1 + len(loaded_providers)
            slots = reserve_all()
            used = min(expected, len(free)) if not held else 0
            assert len(slots) == len(free) - len(held) - used
            release(slots)
            sys.modules["unrelated_probe"] = ModuleType("unrelated_probe")
            assert json_dumps(np.int8(7)) == b"7"
            del sys.modules["unrelated_probe"]
            original = np.bool_
            del np.bool_
            try:
                json_dumps(np.int8(7))
            except AttributeError as error:
                assert "bool_" in str(error)
            else:
                raise AssertionError("deleted non-anchor remained cached")
            np.bool_ = original
            assert json_dumps(np.int8(7)) == b"7"
        finally:
            release(held)
        del _sqlaero._scalar_types
        gc.collect()
        slots = reserve_all()
        assert len(slots) == len(free)
        release(slots)
    """, exhaust)


def test_numpy_watched_export_is_current_after_concurrent_writes() -> None:
    pytest.importorskip("numpy")
    check_provider_script("""
        from concurrent.futures import ThreadPoolExecutor
        from threading import Barrier
        import numpy as np
        from sqlaero import json_dumps

        source = np.datetime64(1, "s")
        original = np.datetime_data
        second = b'"1970-01-01T00:00:01"'
        minute = b'"1970-01-01T00:01:00"'
        assert json_dumps(source) == second
        start = Barrier(4, timeout=10)

        def replacement(dtype):
            return "m", 1

        # Bound each race to one mutation. Repeated churn can legitimately
        # exhaust the one retry, but a completed write must be visible to
        # every reader before the next transition starts.
        transitions = [(replacement, minute), (original, second)] * 64
        transitions.append((replacement, minute))

        def reader():
            for _, expected in transitions:
                start.wait()
                assert json_dumps(source) in (second, minute)
                start.wait()
                assert json_dumps(source) == expected

        def writer():
            for metadata, expected in transitions:
                start.wait()
                np.datetime_data = metadata
                assert json_dumps(source) == expected
                start.wait()

        with ThreadPoolExecutor(max_workers=4) as pool:
            readers = [pool.submit(reader) for _ in range(3)]
            pool.submit(writer).result()
            for future in readers:
                future.result()
            assert list(pool.map(json_dumps, [source] * 32)) == [minute] * 32
        np.datetime_data = original
        assert json_dumps(source) == second
    """)


@pytest.mark.parametrize("module", ["numpy", "pandas", "pandas.arrays"])
@pytest.mark.parametrize("storage", ["inherited", "mixed", "property", "property_dict"])
def test_provider_spec_descriptor_precedence(module: str, storage: str) -> None:
    pytest.importorskip(module)
    check_provider_descriptor(module, storage, """
        if name == "numpy":
            import numpy as np
            value, expected, export = np.int8(7), b"7", "bool_"
        else:
            import pandas as pd
            export = "IntegerArray" if name == "pandas.arrays" else "DataFrame"
            value, expected = pd.Series([7]), b"[7]"
    """)


def check_provider_descriptor(module: str, storage: str, setup: str) -> None:
    check_provider_script("""
        import sys
        from sqlaero import json_dumps

        name, storage = sys.argv[1:]
    """ + setup + """

        class Base:
            __slots__ = ("_initializing",)

        class Inherited(Base):
            __slots__ = ()

        class Mixed:
            __slots__ = ("_initializing", "__dict__")

        class Property:
            __slots__ = ("flag",)
            @property
            def _initializing(self):
                return self.flag

        class PropertyDict(Property):
            pass

        def forbidden(self, key):
            if key == "_initializing":
                raise AssertionError("custom spec lookup")
            return object.__getattribute__(self, key)

        spec = dict(inherited=Inherited, mixed=Mixed, property=Property,
                    property_dict=PropertyDict)[storage]()
        type(spec).__getattribute__ = forbidden
        if storage in ("mixed", "property_dict"):
            vars(spec)["_initializing"] = False
        target = sys.modules[name]
        target.__spec__ = spec
        reads = []
        def unexpected(key):
            reads.append(key)
            raise AssertionError(key)
        target.__getattr__ = unexpected

        def set_flag(flag):
            if isinstance(spec, Property):
                spec.flag = flag
            else:
                spec._initializing = flag

        def reject():
            try:
                json_dumps(value)
            except TypeError as error:
                assert "unsupported JSON input" in str(error)
            else:
                raise AssertionError("initializing dependency was consumed")
            assert not reads

        set_flag(True)
        reject()
        set_flag(False)
        assert json_dumps(value) == expected
        set_flag(True)
        reject()
        set_flag(False)
        assert json_dumps(value) == expected
        set_flag(True)
        original = vars(target).pop(export)
        reject()
        setattr(target, export, original)
        set_flag(False)
        assert json_dumps(value) == expected and not reads
    """, module, storage)


def test_provider_spec_non_data_descriptor_and_class_default() -> None:
    pytest.importorskip("numpy")
    check_provider_script("""
        import numpy as np
        from sqlaero import json_dumps

        class Descriptor:
            def __get__(self, instance, cls):
                assert instance is spec and cls is Spec
                return True

        class Spec:
            _initializing = Descriptor()
            def __getattr__(self, name):
                raise AssertionError(name)

        spec = Spec()
        np.__spec__ = spec
        value = np.int8(7)
        for default in (Descriptor(), True):
            Spec._initializing = default
            spec._initializing = False
            assert json_dumps(value) == b"7"
            del spec._initializing
            try:
                json_dumps(value)
            except TypeError:
                pass
            else:
                raise AssertionError("class default ignored")
        del Spec._initializing
        assert json_dumps(value) == b"7"
    """)


@pytest.mark.parametrize("warm", [False, True])
def test_provider_public_table_and_package_must_agree(warm: bool) -> None:
    pytest.importorskip("pandas")
    check_provider_public_table(warm, """
        from sqlaero import json_dumps

        values = [(np.int8(7), b"7"), (pd.Series([7]), b"[7]")]
        packages = [("pandas.arrays", pd, "arrays", values[1][0])]
    """)


def check_provider_public_table(warm: bool, setup: str) -> None:
    check_provider_script("""
        import sys
        from types import ModuleType
        import numpy as np
        import pandas as pd
    """ + setup + """
        def verify():
            for value, expected in values:
                assert json_dumps(value) == expected
        def reject(value):
            try:
                json_dumps(value)
            except TypeError as error:
                assert "unsupported JSON input" in str(error)
            else:
                raise AssertionError("stale provider")
        def unexpected(key):
            raise AssertionError(key)

        if sys.argv[1] == "True":
            verify()
        old = sys.modules
        try:
            for public in (dict(old, numpy=None, pandas=None, pyarrow=None), None, object()):
                sys.modules = public
                for value, _ in values:
                    reject(value)
        finally:
            sys.modules = old
        for name, package, key, value in packages:
            saved = old[name]
            package.__getattr__ = unexpected
            try:
                for replacement in (None, ModuleType(name)):
                    old[name] = replacement
                    reject(value)
                old[name] = saved
                delattr(package, key)
                assert json_dumps(value) == b"[7]"
                old[name] = None
                reject(value)
            finally:
                old[name] = saved
                setattr(package, key, saved)
            assert json_dumps(value) == b"[7]"
        verify()
    """, str(warm))


def test_numpy_first_catalog_publication_races_first_write() -> None:
    pytest.importorskip("numpy")
    check_provider_script("""
        from concurrent.futures import ThreadPoolExecutor
        from threading import Barrier
        import numpy as np
        import sys
        import sysconfig
        from sqlaero import json_dumps

        source = np.datetime64(1, "s")
        original = np.datetime_data
        second = b'"1970-01-01T00:00:01"'
        minute = b'"1970-01-01T00:01:00"'
        start = Barrier(5, timeout=10)
        def replacement(dtype):
            return "m", 1

        def run(writer):
            for index in range(512):
                start.wait()
                if writer:
                    np.datetime_data = original if index % 2 else replacement
                else:
                    assert json_dumps(source) in (second, minute)
                start.wait()
                assert json_dumps(source) == (second if index % 2 else minute)

        with ThreadPoolExecutor(max_workers=5) as pool:
            futures = [pool.submit(run, i == 0) for i in range(5)]
            for future in futures:
                future.result()
        if sysconfig.get_config_var("Py_GIL_DISABLED"):
            assert not sys._is_gil_enabled()
    """)


@pytest.mark.parametrize("module", ["numpy", "pandas.arrays"])
def test_provider_rebinding_during_spec_evaluation_rejects_stale_catalog(module: str) -> None:
    pytest.importorskip(module)
    check_provider_rebinding(module, """
        if name == "numpy":
            value, expected = np.int8(7), b"7"
        else:
            import pandas as pd
            value, expected = pd.Series([7]), b"[7]"
    """)


def check_provider_rebinding(module: str, setup: str) -> None:
    check_provider_script("""
        import numpy as np
        import sys
        from sqlaero import json_dumps

        original = sys.modules
        class Spec:
            enabled = False
            @property
            def _initializing(self):
                if self.enabled:
                    sys.modules = dict(original, numpy=None)
                return False

        spec = Spec()
        name = sys.argv[1]
    """ + setup + """
        target = sys.modules[name]
        target.__spec__ = spec
        assert json_dumps(value) == expected
        # Force a rescan even when dictionary watchers are available.
        target.changed = True
        spec.enabled = True
        try:
            json_dumps(value)
        except TypeError as error:
            assert "unsupported JSON input" in str(error)
        else:
            raise AssertionError("spec rebound sys.modules")
        finally:
            sys.modules = original
        spec.enabled = False
        assert json_dumps(value) == expected
    """, module)


def test_provider_cannot_observe_a_substitute_sys_owner() -> None:
    pytest.importorskip("numpy")
    check_provider_script("""
        import math
        import numpy as np
        import sys
        from sqlaero import json_dumps

        old, refcount = sys.modules, sys.getrefcount
        value = np.int8(7)
        try:
            old["sys"] = math
            sys.getrefcount = math.getrefcount = math.sin
            assert json_dumps(value) == b"7"
            sys.modules = dict(old, numpy=None)
            json_dumps(value)
        except TypeError as error:
            assert "unsupported JSON input" in str(error)
        else:
            raise AssertionError("an unrelated module certified sys.modules")
        finally:
            sys.modules = old
            old["sys"] = sys
            sys.getrefcount = refcount
        assert json_dumps(value) == b"7"
    """)


def test_known_pandas_scalars_require_ready_providers() -> None:
    pytest.importorskip("pandas")
    check_provider_script("""
        from datetime import datetime, timedelta
        from enum import Enum
        import sys
        import pandas as pd
        import numpy as np
        from sqlaero import json_dumps, _sqlaero

        class Date(datetime):
            pass
        class Delta(timedelta):
            pass
        stamp = pd.Timestamp("2024-01-01T00:00:00.123456789")
        delta = pd.Timedelta(123456789, unit="ns")
        class Mixed(pd.Timestamp, Enum):
            def __new__(cls, text):
                member = pd.Timestamp(text)
                member.__class__ = cls
                member._value_ = 9
                return member

            STAMP = "2024-01-01T00:00:00.123456789"

        class Wrapped(Enum):
            STAMP = stamp
            NAT = pd.NaT

        def sql(value):
            return _sqlaero._encode_value(value).to_bytes()

        def ready():
            assert json_dumps(stamp) == b'"2024-01-01T00:00:00.123456789"'
            assert json_dumps(delta) == b'"PT0.123456789S"'
            assert json_dumps(Mixed.STAMP) == json_dumps(stamp)
            assert sql(stamp) == b"'2024-01-01 00:00:00.123456'"
            assert sql(delta) == b"'00:00:00.123456'"
            assert json_dumps(pd.NaT) == json_dumps(pd.NA) == b"null"
            assert sql(pd.NaT) == sql(pd.NA) == b"NULL"

        ready()
        for state in ("none", "delete", "initializing", "numpy"):
            try:
                if state == "none":
                    sys.modules["pandas"] = None
                elif state == "delete":
                    del sys.modules["pandas"]
                elif state == "numpy":
                    sys.modules["numpy"] = None
                else:
                    pd.__spec__._initializing = True
                for value in (stamp, delta, pd.NaT, pd.NA, Mixed.STAMP, Wrapped.STAMP, Wrapped.NAT):
                    for encode in (json_dumps, sql):
                        try:
                            encode(value)
                        except TypeError as error:
                            assert "Pandas scalar" in str(error), error
                        else:
                            raise AssertionError((state, type(value)))
                assert json_dumps(Date(2024, 1, 1)) == b'"2024-01-01T00:00:00"'
                assert json_dumps(Delta(seconds=1)) == b'"PT1S"'
            finally:
                sys.modules.update(pandas=pd, numpy=np)
                pd.__spec__._initializing = False
            ready()
    """)


@pytest.mark.parametrize("phase", ["publish", "warm", "armed", "dirty", "exhausted", "dependency"])
def test_provider_rechecks_live_imports_after_readiness(phase: str) -> None:
    pytest.importorskip("numpy")
    if phase == "dependency":
        pytest.importorskip("pandas")
    check_provider_script("""
        import ctypes
        import sys
        from types import ModuleType
        import numpy as np
        from sqlaero import json_dumps

        phase = sys.argv[1]
        if phase == "exhausted":
            callback = ctypes.CFUNCTYPE(
                ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p
            )(lambda *_: 0)
            add = ctypes.pythonapi.PyDict_AddWatcher
            add.argtypes = [type(callback)]
            slots = []
            try:
                while True:
                    slots.append(add(callback))
            except RuntimeError as error:
                assert "watcher" in str(error)

        table = sys.modules
        if phase == "dependency":
            import pandas as pd
            owner, value, expected = pd.arrays, pd.Series([7]), b"[7]"
        else:
            owner, value, expected = np, np.int8(7), b"7"

        class Spec:
            remaining = 0
            @property
            def _initializing(self):
                self.remaining -= 1
                if self.remaining == 0:
                    if change == "table":
                        sys.modules = dict(table, numpy=None)
                    elif change == "delete":
                        del table["numpy"]
                    elif change == "replace":
                        table["numpy"] = ModuleType("numpy")
                    else:
                        table["numpy"] = None
                return False

        spec = owner.__spec__ = Spec()
        if phase != "publish":
            assert json_dumps(value) == expected
        if phase in ("armed", "dependency"):
            # Exercise the fully validated import and export revisions.
            assert json_dumps(value) == expected
            assert json_dumps(value) == expected
        for change in ("none", "delete", "replace", "table"):
            if phase == "dirty":
                owner.unrelated = object()
            spec.remaining = 2 if phase == "publish" else 1
            try:
                json_dumps(value)
            except TypeError:
                assert spec.remaining <= 0
            else:
                raise AssertionError((phase, change))
            finally:
                sys.modules = table
                table["numpy"] = np
            if phase != "publish":
                assert json_dumps(value) == expected
        assert json_dumps(value) == expected
        if phase == "exhausted":
            for slot in slots:
                assert ctypes.pythonapi.PyDict_ClearWatcher(slot) == 0
    """, phase)


@pytest.mark.parametrize("owner", ["pandas", "arrays"])
@pytest.mark.parametrize("phase", ["publish", "warm", "dirty", "successor"])
@pytest.mark.parametrize("target", ["json", "sql"])
@pytest.mark.parametrize("change", ["replace", "delete"])
def test_pandas_revalidates_numpy_exports_before_temporal_read(
    owner: str, phase: str, target: str, change: str,
) -> None:
    pytest.importorskip("pandas")
    check_provider_script("""
        import sys
        import numpy as np
        import pandas as pd
        from sqlaero import _sqlaero, json_dumps

        owner, phase, target, change = sys.argv[1:]
        timestamp = pd.Timestamp("2025-01-01 00:00:00.123456789")
        original = np.datetime_data
        events = []

        def encode():
            if target == "json":
                return json_dumps(timestamp)
            return _sqlaero._encode_value(timestamp).to_bytes()

        expected = (b'"2025-01-01T00:00:00.123456789"' if target == "json"
                    else b"'2025-01-01 00:00:00.123456'")

        def previous(dtype):
            events.append("stale")
            return original(dtype)

        def replacement(dtype):
            events.append("read")
            return original(dtype)

        class Spec:
            @property
            def _initializing(self):
                if not events:
                    events.append("rebind")
                    if change == "delete":
                        del np.datetime_data
                    else:
                        np.datetime_data = replacement
                return False

        if phase != "publish":
            assert encode() == expected
        if phase == "successor":
            np.datetime_data = previous
        if phase == "dirty":
            np.unrelated = pd.unrelated = True
        module = pd if owner == "pandas" else pd.arrays
        module.__spec__ = Spec()
        if change == "delete":
            try:
                encode()
            except AttributeError as error:
                assert "datetime_data" in str(error)
            else:
                raise AssertionError("deleted NumPy export was consumed")
            assert events == ["rebind"]
        else:
            assert encode() == expected
            assert events == ["rebind", "read"], events
        np.datetime_data = original
        assert encode() == expected
    """, owner, phase, target, change)


def test_pandas_series_rejects_changed_numpy_catalog_during_preparation() -> None:
    pytest.importorskip("pandas")
    check_provider_script("""
        import numpy as np
        import pandas as pd
        from sqlaero import json_dumps

        value = pd.Series([7])
        assert json_dumps(value) == b"[7]"
        original = np.void
        class Spec:
            @property
            def _initializing(self):
                np.void = np.int8
                return False

        spec = pd.arrays.__spec__
        pd.arrays.__spec__ = Spec()
        try:
            json_dumps(value)
        except TypeError:
            assert np.void is np.int8
        else:
            raise AssertionError("Pandas accepted a stale NumPy catalog")
        finally:
            np.void = original
            pd.arrays.__spec__ = spec
        assert json_dumps(value) == b"[7]"
    """)


def test_numpy_successor_proofs_survive_reentry_and_bound_retries() -> None:
    pytest.importorskip("pandas")
    check_provider_script("""
        import numpy as np
        import pandas as pd
        from sqlaero import json_dumps

        stamp = pd.Timestamp("2025-01-01 00:00:00.123456789")
        expected = b'"2025-01-01T00:00:00.123456789"'
        assert json_dumps(stamp) == expected
        original = np.datetime_data
        events = []

        def outer(dtype):
            events.append("outer")
            return original(dtype)

        def inner(dtype):
            events.append("inner")
            return original(dtype)

        class Spec:
            @property
            def _initializing(self):
                if not events:
                    events.append("nested")
                    np.datetime_data = inner
                    try:
                        assert json_dumps(stamp) == expected
                    finally:
                        np.datetime_data = outer
                return False

        np.datetime_data = outer
        pd.arrays.__spec__ = Spec()
        assert json_dumps(stamp) == expected
        assert events == ["nested", "inner", "outer"]

        class Churn:
            @property
            def _initializing(self):
                events.append("changed")
                np.datetime_data = inner if np.datetime_data is outer else outer
                return False

        pd.arrays.__spec__ = Churn()
        events.clear()
        try:
            json_dumps(stamp)
        except TypeError as error:
            assert "NumPy exports changed" in str(error)
        else:
            raise AssertionError("accepted an unstable dependency")
        assert events == ["changed", "changed"], events
    """)
