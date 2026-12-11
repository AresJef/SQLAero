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
