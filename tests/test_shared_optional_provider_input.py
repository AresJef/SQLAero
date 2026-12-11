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
