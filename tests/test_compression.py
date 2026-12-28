"""Immutable compression configuration and shorthand share one native parser."""

# pyright: reportPrivateUsage=false

from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from enum import IntEnum
import inspect
from threading import Barrier
from typing import Any, Never, cast

import pytest
from sqlaero import _sqlaero
from tests._support.native import configured, prepared


@pytest.mark.parametrize(("value", "names"), [
    ("uncompressed", ("uncompressed",)), ("zstd", ("zstd",)),
    (["zstd", "zlib", "zstd"], ("zlib", "zstd")),
    (("uncompressed", "zstd", "zlib"), ("zlib", "zstd", "uncompressed")),
])
def test_class_and_shorthand_prepare_the_same_native_permissions(value: object, names: tuple[str, ...]) -> None:
    config = configured(algorithms=value)
    assert config.algorithms == names and type(config.algorithms) is tuple
    assert config.algorithms is config.algorithms
    assert prepared(value) == prepared(config) == (names, 3)
    assert config.zstd_compression_level == (3 if "zstd" in names else None)


def test_constructor_distinguishes_omission_from_none_and_keeps_exact_default_level() -> None:
    cls = _sqlaero.Compression
    missing: tuple[dict[str, Any], ...] = ({}, {"zstd_compression_level": 10})
    for values in missing:
        assert configured(**values).algorithms == ("uncompressed",)
    with pytest.raises(TypeError, match="algorithms"):
        configured(algorithms=None)
    assert prepared(None) == (("uncompressed",), 3)
    with pytest.raises(TypeError):
        cast(Callable[..., _sqlaero.Compression], cls)("zstd")
    signature = inspect.signature(cls)
    assert signature.parameters["algorithms"].kind is inspect.Parameter.KEYWORD_ONLY
    assert signature.parameters["algorithms"].default == "uncompressed"
    assert signature.parameters["zstd_compression_level"].default == 3


class ProtocolTrap:
    def __str__(self) -> str:
        raise AssertionError("configuration must not invoke __str__")
    def __iter__(self) -> Any:
        raise AssertionError("configuration must not invoke __iter__")
    def __index__(self) -> int:
        raise AssertionError("configuration must not invoke __index__")
    def __int__(self) -> int:
        raise AssertionError("configuration must not invoke __int__")


@pytest.mark.parametrize("value", [True, 1, 1.0, b"zstd", {"zstd"}, {"algorithm": "zstd"},
                                  ProtocolTrap(), [None], [1], [True], [["zstd"]]])
def test_algorithm_types_are_rejected_without_conversion_hooks(value: object) -> None:
    for factory in (lambda: configured(algorithms=value), lambda: prepared(value)):
        with pytest.raises(TypeError):
            factory()


@pytest.mark.parametrize("value", ["", " ", [], (), "zstd,zlib", " ZSTD, zlib ,ZSTD ", "ZSTD", " zlib ", "\t ZsTd\r\n", ["ZSTD"], "zstd,,zlib", ",zstd", "zstd,", "off", "auto", "none",
                                  "\u00a0zstd\u00a0", ["zstd,zlib"], [""], ["zstd", "unknown"]])
def test_empty_unknown_and_compound_sequence_names_are_value_errors(value: object) -> None:
    for factory in (lambda: configured(algorithms=value), lambda: prepared(value)):
        with pytest.raises(ValueError):
            factory()


class Integer(int):
    def __int__(self) -> int:
        raise AssertionError("unexpected __int__")

    def __index__(self) -> int:
        raise AssertionError("unexpected __index__")

    def __lt__(self, other: object) -> bool:
        raise AssertionError("unexpected comparison")

    def __gt__(self, other: object) -> bool:
        raise AssertionError("unexpected comparison")

    def __le__(self, other: object) -> bool:
        raise AssertionError("unexpected comparison")

    def __ge__(self, other: object) -> bool:
        raise AssertionError("unexpected comparison")


class Level(IntEnum):
    THREE = 3


@pytest.mark.parametrize("value", [None, True, False, 3.0, "3", ProtocolTrap()])
def test_zstd_level_rejects_nonintegers_even_when_zstd_is_absent(value: object) -> None:
    for algorithm in ("uncompressed", "zlib", "zstd"):
        with pytest.raises(TypeError, match="zstd_compression_level"):
            configured(algorithms=algorithm, zstd_compression_level=value)


@pytest.mark.parametrize("value", [Integer(3), Level.THREE])
def test_zstd_level_uses_base_integer(value: int) -> None:
    level = configured(algorithms="zstd", zstd_compression_level=value).zstd_compression_level
    assert type(level) is int and level == 3
    assert configured(zstd_compression_level=value).zstd_compression_level is None
    assert configured(algorithms="zlib", zstd_compression_level=value).zstd_compression_level is None


@pytest.mark.parametrize("value", [0, -1, 23, 2**100, Integer(23)])
def test_zstd_level_range_errors_are_value_errors(value: int) -> None:
    for settings in ({}, {"algorithms": "zlib"}, {"algorithms": "zstd"}):
        with pytest.raises(ValueError, match="zstd_compression_level"):
            configured(**settings, zstd_compression_level=value)


@pytest.mark.parametrize("value", [1, 3, 10, 22])
def test_zstd_level_and_non_zstd_none_are_applicable_native_facts(value: int) -> None:
    zstd = configured(algorithms="zstd", zstd_compression_level=value)
    zlib = configured(algorithms="zlib", zstd_compression_level=value)
    raw = configured(zstd_compression_level=value)
    assert zstd.zstd_compression_level == value
    assert zlib.zstd_compression_level is None and raw.zstd_compression_level is None
    assert prepared(zstd) == (("zstd",), value)
    assert prepared(zlib) == (("zlib",), value)
    assert prepared(raw) == (("uncompressed",), value)
    assert repr(zstd) == f"Compression(algorithms=('zstd',), zstd_compression_level={value})"
    assert repr(zlib) == "Compression(algorithms=('zlib',))"
    assert repr(raw) == "Compression(algorithms=('uncompressed',))"
    assert str(zstd) == repr(zstd) and str(zlib) == repr(zlib)


def test_input_mutation_cannot_change_the_frozen_native_configuration() -> None:
    source = ["zstd", "uncompressed"]
    config = configured(algorithms=source, zstd_compression_level=10)
    source[:] = ["zlib"]
    assert config.algorithms == ("zstd", "uncompressed") and prepared(config) == (("zstd", "uncompressed"), 10)
    for name, value in (("algorithms", ("zlib",)), ("zstd_compression_level", 1), ("extra", True)):
        with pytest.raises(AttributeError):
            setattr(config, name, value)


def test_concurrent_list_replacement_preserves_one_algorithm_snapshot() -> None:
    original = ["zstd"] * 8192
    replacement = ["zlib"]
    start = Barrier(2)

    def shrink() -> None:
        start.wait()
        source[:] = replacement

    with ThreadPoolExecutor(max_workers=1) as executor:
        for _ in range(64):
            source = original.copy()
            writer = executor.submit(shrink)
            start.wait()
            config = configured(algorithms=source)
            writer.result()
            assert source == replacement
            assert config.algorithms in (("zstd",), ("zlib",))


class Text(str):
    def __str__(self) -> str:
        raise AssertionError("configuration reads base text")
    def strip(self, _chars: str | None = None) -> str:
        raise AssertionError("configuration must not invoke strip")
    def lower(self) -> str:
        raise AssertionError("configuration must not invoke lower")

class Names(list[str]):
    def __iter__(self) -> Any:
        raise AssertionError("configuration reads base finite sequence")
    def __getitem__(self, _index: Any) -> Never:
        raise AssertionError("configuration reads base finite sequence")


def test_configuration_reads_base_finite_text_and_sequence_without_overrides() -> None:
    assert prepared(Text("zstd")) == (("zstd",), 3)
    assert prepared(Names([Text("zstd"), "uncompressed"])) == (("zstd", "uncompressed"), 3)


def test_large_duplicate_sequences_normalize_but_csv_and_padding_fail() -> None:
    csv = (" ZsTd ," * 50_000) + "\tZLIB\r\n"
    with pytest.raises(ValueError):
        prepared(csv)
    assert prepared(["zstd"] * 50_000 + ["uncompressed"]) == (("zstd", "uncompressed"), 3)
    with pytest.raises(ValueError):
        prepared(" " * 300_000 + "zlib" + "\t" * 300_000)


def test_diagnostics_locate_the_same_invalid_native_algorithm_boundary() -> None:
    with pytest.raises(TypeError, match=r"compression\[1\]"):
        prepared(["zstd", None])
    with pytest.raises(ValueError, match=r"algorithms\[2\]"):
        configured(algorithms=["zstd", "zlib", "invalid"])


def test_sequence_errors_keep_the_index_across_work_windows() -> None:
    names = ['zstd'] * 1024 + ['uncompressed', 'zlib', 'zstd']
    # A long whitespace prefix must not make a compound token valid.
    csv = ' ' * (256 * 1024 - len(names[0])) + ','.join(names)
    expected = (('zlib', 'zstd', 'uncompressed'), 3)
    with pytest.raises(ValueError):
        prepared(csv)
    for value in (names, tuple(names)):
        assert prepared(value) == prepared(configured(algorithms=value)) == expected
    with pytest.raises(ValueError, match=r'compression\[1027\]: compression algorithm must be'):
        prepared(names + ['zlib,zstd'])
