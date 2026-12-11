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
        ("polars", "provider.Series([1, 2])", b"[1,2]"),
    ],
)
def test_none_provider_entry_does_not_import_or_seed_the_identity_cache(
    provider: str, case: str, expected: bytes,
) -> None:
    if importlib.util.find_spec(provider) is None:
        pytest.skip(f"{provider} is unavailable")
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


def _check_provider_script(script: str, *args: str) -> None:
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-c", textwrap.dedent(script), *args],
        capture_output=True, text=True, timeout=30, **private_console_options(),
    )
    assert result.returncode == 0, result.stdout + result.stderr


def test_mask_survives_before_import_publishes_the_numpy_parent_binding() -> None:
    pytest.importorskip("numpy")
    _check_provider_script("""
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


def test_initializing_numpy_does_not_interfere_with_polars() -> None:
    pytest.importorskip("numpy")
    pytest.importorskip("polars")
    _check_provider_script("""
        from concurrent.futures import ThreadPoolExecutor
        from importlib import abc, import_module, machinery
        import sys
        from threading import Event

        import polars as pl
        from sqlaero import _sqlaero, json_dumps

        source = pl.Series([1, 2])
        assert "numpy" not in sys.modules
        published, initialize = Event(), Event()

        class PauseInitialization(abc.MetaPathFinder):
            def find_spec(self, fullname, path, target=None):
                if fullname != "numpy":
                    return None
                spec = machinery.PathFinder.find_spec(fullname, path, target)
                loader = spec.loader
                spec.loader = self

                def exec_module(module):
                    published.set()
                    assert initialize.wait(10), "initialization was not released"
                    loader.exec_module(module)

                self.exec_module = exec_module
                return spec

            def create_module(self, spec):
                return None

        finder = PauseInitialization()
        sys.meta_path.insert(0, finder)
        with ThreadPoolExecutor(max_workers=2) as pool:
            loader = pool.submit(import_module, "numpy")
            try:
                assert published.wait(10)
                numpy = sys.modules["numpy"]
                assert numpy.__spec__._initializing and "int8" not in vars(numpy)
                result = pool.submit(json_dumps, source)
                assert result.result(5) == b"[1,2]"
                assert _sqlaero._encode_value(source).to_bytes() == b"(1,2)"
            finally:
                initialize.set()
            numpy = loader.result(10)
        sys.meta_path.remove(finder)
        assert json_dumps(numpy.array([3, 4])) == b"[3,4]"
        assert _sqlaero._encode_value(numpy.array([3, 4])).to_bytes() == b"(3,4)"
    """)


@pytest.mark.parametrize("name", ["uuid", "enum"])
@pytest.mark.parametrize("change", ["reload", "reimport"])
def test_provider_reloads_keep_current_and_existing_objects_usable(name: str, change: str) -> None:
    _check_provider_script("""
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


@pytest.mark.parametrize(("name", "change"), [
    ("numpy", "reload"), ("polars", "reload"), ("polars", "reimport"),
])
def test_native_provider_reload_keeps_arrays_and_series_usable(name: str, change: str) -> None:
    if importlib.util.find_spec(name) is None:
        pytest.skip(f"{name} is unavailable")
    _check_provider_script("""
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
    _check_provider_script("""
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


def test_cold_provider_replacement_during_export_lookup_is_not_published() -> None:
    _check_provider_script("""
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


def test_cold_provider_export_change_during_catalog_preparation_is_rechecked() -> None:
    pytest.importorskip("polars")
    _check_provider_script("""
        import polars as pl
        from sqlaero import _sqlaero, json_dumps

        source = pl.Series([7, 8])
        actual_series, actual_frame = pl.Series, pl.DataFrame
        guesses = []

        def get_export(name):
            if name != "DataFrame":
                raise AttributeError(name)
            guesses.append(pl.Series)
            pl.Series = actual_series
            pl.DataFrame = actual_frame
            return actual_frame

        class Alternate:
            pass

        pl.Series = Alternate
        del pl.DataFrame
        pl.__getattr__ = get_export
        assert json_dumps(source) == b"[7,8]"
        assert guesses == [Alternate]
        assert _sqlaero._encode_value(source).to_bytes() == b"(7,8)"
    """)
