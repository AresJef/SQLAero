"""Cold optional-provider identity and reload probes."""

from __future__ import annotations

from importlib import import_module
from typing import Any

import pytest

from .subprocess_runner import check_provider_script


def check_none_provider_entry(provider: str, case: str, expected: bytes) -> None:
    check_provider_script("""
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
            if sys.modules[name] is not None:
                raise AssertionError()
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
                if json_dumps(source) != bytes.fromhex(expected):
                    raise AssertionError()
            if ("numpy.ma" in sys.modules) != had_mask_module:
                raise AssertionError()
        finally:
            builtins.__import__ = original_import

        if name == "polars":
            if json_dumps(source) != bytes.fromhex(expected):
                raise AssertionError()
        if name == "numpy":
            ma = importlib.import_module("numpy.ma")
            source = ma.array([True, False], mask=[False, True])
            # The retained parent binding still identifies existing masked
            # arrays when a caller disables subsequent imports of numpy.ma.
            sys.modules["numpy.ma"] = None
            builtins.__import__ = no_provider_import
            try:
                if json_dumps(source) != b"[true,null]":
                    raise AssertionError()
                if sys.modules["numpy.ma"] is not None:
                    raise AssertionError()
            finally:
                builtins.__import__ = original_import
                sys.modules["numpy.ma"] = ma
    """, provider, case, expected.hex())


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
        if name in sys.modules:
            raise AssertionError()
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
            if json_dumps(uuid) != b'"' + text + b'"':
                raise AssertionError()
            if json_dumps(E.A) != b"7":
                raise AssertionError()
            if _sqlaero._encode_value(uuid).to_bytes() != b"'" + text + b"'":
                raise AssertionError()
            try:
                json_dumps(object())
            except TypeError as error:
                if "unsupported JSON input" not in str(error):
                    raise AssertionError()
            else:
                raise AssertionError("an unknown source should be rejected")

        finder = ForbidProviderImport()
        sys.meta_path.insert(0, finder)
        builtins.__import__ = no_provider_import
        try:
            encode_unrelated()
            if sys.modules[name] is not entry:
                raise AssertionError()
            if attribute_reads != []:
                raise AssertionError()
        finally:
            builtins.__import__ = original_import
            sys.meta_path.remove(finder)
        del sys.modules[name]
        if mode == "cold":
            sys.exit(0)

        provider = importlib.import_module(name)
        source = provider.Series([7]) if name == "pandas" else provider.array([7])
        if json_dumps(source) != b"[7]":
            raise AssertionError()
        if _sqlaero._encode_value(source).to_bytes() != b"(7)":
            raise AssertionError()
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
            if sys.modules[name] is not entry:
                raise AssertionError()
            if attribute_reads != []:
                raise AssertionError()
        finally:
            builtins.__import__ = original_import
            if state == "initializing":
                spec._initializing = saved_flag
            sys.modules[name] = provider
        if json_dumps(source) != b"[7]":
            raise AssertionError()
    """, name, state, "warm" if warm else "cold")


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
        if encode(old) != expected:
            raise AssertionError()
        if name == "pandas":
            first_na, first_nat = original.NA, original.NaT
            first_timestamp = original.Timestamp("2024-01-01T00:00:00.000000007")
            timestamp = (b'"2024-01-01T00:00:00.000000007"', b"'2024-01-01 00:00:00'")
            if encode(first_timestamp) != timestamp:
                raise AssertionError()

        if change == "reload":
            current = importlib.reload(original)
            if current is not original:
                raise AssertionError()
        else:
            del sys.modules[name]
            current = importlib.import_module(name)
            if current is original:
                raise AssertionError()
        current_value = source(current)
        if encode(current_value) != expected:
            raise AssertionError()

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
                    if encode(current.NA) != (b"null", b"NULL"):
                        raise AssertionError()
                    if encode(current.NaT) != (b"null", b"NULL"):
                        raise AssertionError()
                    if encode(first_na) != (b"null", b"NULL"):
                        raise AssertionError()
                    if encode(first_nat) != (b"null", b"NULL"):
                        raise AssertionError()
                    if encode(first_timestamp) != timestamp:
                        raise AssertionError()
                finally:
                    current.NA, current.NaT, current.Timestamp = saved
        finally:
            setattr(current, export, canonical)
        if encode(current_value) != expected:
            raise AssertionError()
    """, name, change)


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
        if name in sys.modules:
            raise AssertionError()
        ready, resume = Event(), Event()

        class PausedLoader(abc.Loader):
            def __init__(self, loader):
                self.loader = loader

            def create_module(self, spec):
                return self.loader.create_module(spec)

            def exec_module(self, module):
                ready.set()
                if not resume.wait(10):
                    raise AssertionError("paused import was not released")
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
                if not ready.wait(10):
                    raise AssertionError("provider did not reach its real loader")
                pending = sys.modules[name]
                if not pending.__spec__._initializing:
                    raise AssertionError()
                uuid = UUID(int=0)
                text = b"00000000-0000-0000-0000-000000000000"
                if json_dumps(uuid) != b'"' + text + b'"':
                    raise AssertionError()
                if json_dumps(E.A) != b"7":
                    raise AssertionError()
                if _sqlaero._encode_value(uuid).to_bytes() != b"'" + text + b"'":
                    raise AssertionError()
                try:
                    json_dumps(object())
                except TypeError as error:
                    if "unsupported JSON input" not in str(error):
                        raise AssertionError()
                else:
                    raise AssertionError("an unknown source should be rejected")
                if not (sys.modules[name] is pending and pending.__spec__._initializing):
                    raise AssertionError()
            finally:
                resume.set()
            provider = imported.result(10)
        sys.meta_path.remove(finder)
        if not (provider is pending and not provider.__spec__._initializing):
            raise AssertionError()
        value = provider.Series([7]) if name == "pandas" else provider.array([7])
        if json_dumps(value) != b"[7]":
            raise AssertionError()
        if _sqlaero._encode_value(value).to_bytes() != b"(7)":
            raise AssertionError()
    """, name)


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
        if encode(old) != expected:
            raise AssertionError()
        with warnings.catch_warnings():
            warnings.filterwarnings("ignore", message="The NumPy module was reloaded")
            if change == "reload":
                current = importlib.reload(module)
                if current is not module:
                    raise AssertionError()
            else:
                del sys.modules[name]
                current = importlib.import_module(name)
                if current is module:
                    raise AssertionError()
        if encode(source(current)) != expected:
            raise AssertionError()
        if encode(old) != expected:
            raise AssertionError()
    """, name, change)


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
                if "unsupported JSON input" not in str(error):
                    raise AssertionError()
            else:
                raise AssertionError("initializing dependency was consumed")
            if reads:
                raise AssertionError()

        set_flag(True)
        reject()
        set_flag(False)
        if json_dumps(value) != expected:
            raise AssertionError()
        set_flag(True)
        reject()
        set_flag(False)
        if json_dumps(value) != expected:
            raise AssertionError()
        set_flag(True)
        original = vars(target).pop(export)
        reject()
        setattr(target, export, original)
        set_flag(False)
        if not (json_dumps(value) == expected and not reads):
            raise AssertionError()
    """, module, storage)


def check_provider_public_table(warm: bool, setup: str) -> None:
    check_provider_script("""
        import sys
        from types import ModuleType
        import numpy as np
        import pandas as pd
    """ + setup + """
        def verify():
            for value, expected in values:
                if json_dumps(value) != expected:
                    raise AssertionError()
        def reject(value):
            try:
                json_dumps(value)
            except TypeError as error:
                if "unsupported JSON input" not in str(error):
                    raise AssertionError()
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
                if json_dumps(value) != b"[7]":
                    raise AssertionError()
                old[name] = None
                reject(value)
            finally:
                old[name] = saved
                setattr(package, key, saved)
            if json_dumps(value) != b"[7]":
                raise AssertionError()
        verify()
    """, str(warm))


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
        if json_dumps(value) != expected:
            raise AssertionError()
        # Force a rescan even when dictionary watchers are available.
        target.changed = True
        spec.enabled = True
        try:
            json_dumps(value)
        except TypeError as error:
            if "unsupported JSON input" not in str(error):
                raise AssertionError()
        else:
            raise AssertionError("spec rebound sys.modules")
        finally:
            sys.modules = original
        spec.enabled = False
        if json_dumps(value) != expected:
            raise AssertionError()
    """, module)


def check_provider_member(member: object, document: bytes, mysql: bytes | None = None) -> None:
    from enum import Enum
    from sqlaero import JSON, json_dumps

    _sqlaero = import_module("sqlaero._sqlaero")
    np = pytest.importorskip("numpy")

    class Outer(Enum):
        X = member

    class Double(Enum):
        X = Outer.X

    def box(value: object) -> Any:
        array = np.empty((), dtype=object)
        array[()] = value
        return array

    vector = np.empty(2, dtype=object)
    vector[0], vector[1] = member, Outer.X
    for value in (member, Outer.X, Double.X, box(member), box(Outer.X), vector):
        expected = b"[" + document + b"," + document + b"]" if value is vector else document
        if json_dumps(value) != expected:
            raise AssertionError()
        quoted = expected.replace(b'"', b'\\"')
        if _sqlaero._bind_sql("SELECT %s", JSON(value)) != [b"\x03SELECT '" + quoted + b"'"]:
            raise AssertionError()
        if mysql is not None and value is not vector:
            if _sqlaero._encode_value(value).to_bytes() != mysql:
                raise AssertionError()
            if _sqlaero._encode_native_rows((value,)) != [mysql]:
                raise AssertionError()


def complete_names_case(kind: str) -> None:
    from sqlaero import json_dumps

    _sqlaero = import_module("sqlaero._sqlaero")
    pl = pytest.importorskip("polars")
    dtype = pl.Struct([pl.Field("a\0x", pl.Int64), pl.Field("a\0y", pl.Int64)])
    row = {"a\0x": 7, "a\0y": 8}
    if kind in ("frame", "object_frame"):
        source = pl.DataFrame([pl.Series("a\0x", [7]), pl.Series("a\0y", [8], dtype=pl.Object if kind == "object_frame" else pl.Int64)])
        expected = [row]
    else:
        dtype = dtype if kind == "struct" else pl.List(dtype) if kind == "list" else pl.Array(dtype, 1)
        source = pl.Series([row] if kind == "struct" else [[row]], dtype=dtype)
        expected = [row] if kind == "struct" else [[row]]
    # User-approved source limit: the current Polars exporter aborts on these
    # names. The table/Struct examples above describe actual source values;
    # they must be rejected, never truncated or turned into different values.
    for operation in (json_dumps, _sqlaero._escape_projection):
        with pytest.raises(TypeError, match="Polars.*contains NUL.*before export"):
            operation(source)
    if (source.to_dicts() if kind in ("frame", "object_frame") else source.to_list()) != expected:
        raise AssertionError()
