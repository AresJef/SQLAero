"""Guard the direction and ownership of SQLAero's transcode layers."""

import asyncio
from collections.abc import Iterator
from html import unescape
from io import BytesIO
from pathlib import Path, PurePath, PureWindowsPath
import pickle
import re
import socket
import ssl
import tokenize
from urllib.parse import unquote

import pytest

from tools._rust_lexer import matching_delimiter, rust_code as _rust_code, rust_mask, split_arguments


ROOT = Path(__file__).resolve().parent.parent
CRATES = ROOT / "crates"
PYTHON = CRATES / "sqlaero-python/src"
CORE = CRATES / "sqlaero-core/src"
SPEC = ROOT / "docs/共享转码与Escape核心开发规范.md"
DISCUSSION = ROOT / "docs/后续功能扩展讨论稿-20261111.md"
SHIM = PYTHON / "input/cpython_shim.c"

TARGET_IDENTIFIER = re.compile(r"\b\w*(?:mysql|json)\w*\b", re.IGNORECASE)
IDENTIFIER = r"(?:r#)?[^\W\d]\w*"
PATH_TOKEN = re.compile(rf"{IDENTIFIER}|::|[{{}},*]")
RUST_PATH = re.compile(
    rf"(?<![\w#])use\s+(?P<tree>(?={IDENTIFIER}|::|[{{*])[^;]*);"
    rf"|(?P<path>{IDENTIFIER}(?:\s*::\s*(?:{IDENTIFIER}|\*))+)"
)
SOURCE_LINK = re.compile(
    r"<(?P<angle>\.\./crates/[^>#\n]*)(?:#[^>\n]*)?>"
    r"|(?:\]\(\s*|^[ \t]{0,3}\[[^\]\n]+\]:[ \t]*)"
    r"(?P<bare>\.\./crates/[^\s)#>]*)"
    r"""|(?i:<a\b[^>]*?\shref)\s*=\s*(?:(?P<quote>["'])"""
    r"""(?P<html>\.\./crates/[^#"'<>]*)(?:#[^"'<>]*)?(?P=quote)"""
    r"|(?P<unquoted>\.\./crates/[^\s>#]*))",
    re.MULTILINE,
)

type Segment = tuple[str, int]
type RustPath = tuple[Segment, ...]
type ForbiddenPaths = tuple[tuple[str, ...], ...]

INPUT_PATHS: ForbiddenPaths = (("target",), ("output",))
RESULT_PATHS: ForbiddenPaths = (("input",),)
RESULT_FILES = ("output.rs", "reader.rs", "call_output.rs", "metadata.rs", "errors/diagnostics.rs")
FFI_PATHS: ForbiddenPaths = (("pyo3", "ffi"),)
JSON_WRITER_PATHS: ForbiddenPaths = (
    *FFI_PATHS, ("target", "mysql"), ("input", "numpy"),
    *(("sqlaero_core", name) for name in
      ("bind", "error", "charset", "protocol", "result", "session", "transport")),
)
CORE_JSON_PATHS: ForbiddenPaths = (("crate",),)
CHARSET_PATHS: ForbiddenPaths = (("bind",),)
WRITER_FFI = re.compile(r"\bunsafe\b|Py_GIL_DISABLED|with_critical_section")
BINDING_ACCESS = re.compile(
    rf"\bis_exact_instance_of\s*::\s*<\s*(?:\(\s*)*(?:::\s*)?"
    rf"(?:{IDENTIFIER}\s*::\s*)*(?:r#)?Py(?:List|Tuple)\s*(?:\)\s*)*,?\s*>"
    r"|\.\s*(?P<token>as_slice)\s*\(\s*\)"
)


def _use_paths(tree: str, start: int) -> Iterator[RustPath]:
    """Expand an import tree, keeping each segment's original position."""
    tokens = list(PATH_TOKEN.finditer(tree))
    path: list[Segment] = []
    group_prefixes: list[int] = []
    alias = False
    for index, token in enumerate(tokens):
        part = token.group()
        following = tokens[index + 1].group() if index + 1 < len(tokens) else ""
        if alias:
            alias = False
        elif part == "as":
            alias = True
        elif part == "{":
            group_prefixes.append(len(path))
            if following == "}" and path:
                yield tuple(path)
        elif part == ",":
            del path[group_prefixes[-1]:]
        elif part == "}":
            group_prefixes.pop()
            del path[group_prefixes[-1] if group_prefixes else 0:]
        elif part != "::":
            # A terminal group-local self denotes the enclosing path.
            if part != "self" or not path or following == "::":
                path.append((part.removeprefix("r#"), start + token.start()))
            if following != "::":
                yield tuple(path)


def _rust_paths(code: str) -> Iterator[RustPath]:
    """Read paths in use declarations and in the surrounding Rust code."""
    for match in RUST_PATH.finditer(code):
        if (tree := match.group("tree")) is not None:
            yield from _use_paths(tree, match.start("tree"))
        else:
            yield tuple(
                (token.group().removeprefix("r#"), match.start() + token.start())
                for token in PATH_TOKEN.finditer(match.group())
                if token.group() != "::"
            )


def _path_hits(source: str, code: str, forbidden: ForbiddenPaths) -> set[tuple[int, str]]:
    """Return UTF-8 byte offsets of the first restricted segments."""
    hits: set[tuple[int, str]] = set()
    for path in _rust_paths(code):
        names = tuple(name for name, _ in path)
        for start in range(len(path)):
            for rule in forbidden:
                stop = start + len(rule)
                if names[start:stop] == rule:
                    offset = len(source[:path[stop - 1][1]].encode("utf-8"))
                    hits.add((offset, "::".join(names[:stop])))
    return hits


def _site(path: PurePath, source: bytes, offset: int, hit: str) -> str:
    line = source.count(b"\n", 0, offset) + 1
    return f"{path.relative_to(ROOT).as_posix()}:{line}: {hit}"


def _reject(
    paths: list[Path],
    pattern: re.Pattern[str] | None = None,
    *,
    code_only: bool = False,
    forbidden_paths: ForbiddenPaths = (),
) -> None:
    assert paths, _site(ROOT, b"", 0, "no files to scan")
    violations: list[str] = []
    for path in sorted(paths):
        assert path.is_file(), _site(path, b"", 0, "required file missing")
        raw = path.read_bytes()
        source = raw.decode("utf-8")
        code = _rust_code(source) if code_only or forbidden_paths else source
        hits: set[tuple[int, str]] = set()
        if forbidden_paths:
            hits.update(_path_hits(source, code, forbidden_paths))
        if pattern is not None:
            for match in pattern.finditer(code if code_only else source):
                start = match.start("token") if match.groupdict().get("token") else match.start()
                offset = len(source[:start].encode("utf-8"))
                hits.add((offset, " ".join(match.group().split())))
        violations.extend(_site(path, raw, offset, hit) for offset, hit in sorted(hits))
    assert not violations, "\n".join(violations)


@pytest.mark.parametrize(
    "source",
    [
        '// MySql\nlet json_value = "MySQL \\"quoted\\"";',
        '/* outer /* nested JSON */ MySQL */\nlet json_value = r##"json "# /*"##;',
        """let x: &'a str = cr#"// mysql"#;\nlet json_value = b'\\'';""",
        """let x = '\\u{0022}';\nlet json_value = br#"/* mySQL */"#;""",
    ],
)
def test_rust_mask_preserves_code_and_line_numbers(source: str) -> None:
    code = _rust_code(source)
    assert len(code) == len(source)
    hits = [(match.group(), match.start()) for match in TARGET_IDENTIFIER.finditer(code)]
    assert hits == [("json_value", source.index("json_value"))]
    assert code.count("\n", 0, hits[0][1]) == 1


def test_use_tree_expands_every_branch() -> None:
    source = """pub(crate) use {
        ::pyo3::prelude::*,
        crate::{target::{self as writers, mysql as db, json::{self, keys}}, errors},
        super::{self, control},
    };"""
    assert [tuple(name for name, _ in path) for path in _rust_paths(_rust_code(source))] == [
        ("pyo3", "prelude", "*"),
        ("crate", "target"),
        ("crate", "target", "mysql"),
        ("crate", "target", "json"),
        ("crate", "target", "json", "keys"),
        ("crate", "errors"),
        ("super",),
        ("super", "control"),
    ]
    nested = "use crate::" + "{" * 1100 + "target" + "}" * 1100 + ";"
    assert list(_rust_paths(nested)) == [(("crate", 4), ("target", nested.index("target")))]


@pytest.mark.parametrize(
    ("source", "forbidden", "marker", "path"),
    [
        ("use crate::{errors, sub::{\n    target as writer}, control};",
         INPUT_PATHS, "target", "crate::sub::target"),
        ("use output /* reason */ ::{self as exports, types::*};",
         INPUT_PATHS, "output", "output"),
        ("use super::{self, /* café */\n    input as src};",
         RESULT_PATHS, "input", "super::input"),
        ("let f = crate /* a */ :: input /* b */ :: read;",
         RESULT_PATHS, "input", "crate::input"),
        ("use ::pyo3::{prelude::*,\n    r#ffi as raw};",
         JSON_WRITER_PATHS, "r#ffi", "pyo3::ffi"),
        ("use crate::{errors, target::{json,\n mysql as db}};",
         JSON_WRITER_PATHS, "mysql", "crate::target::mysql"),
        ("use crate::{input::{sequence, numpy::{self as np, Kind}}, errors};",
         JSON_WRITER_PATHS, "numpy", "crate::input::numpy"),
        ("use sqlaero_core::{json::{self, Error}, charset as chars};",
         JSON_WRITER_PATHS, "charset", "sqlaero_core::charset"),
        ("let x: ::pyo3 /* note */ :: ffi :: PyObject;",
         FFI_PATHS, "ffi", "pyo3::ffi"),
        ("use pyo3::{prelude::*, ffi /* nested /* comment */ ok */ ::{self as raw}};",
         FFI_PATHS, "ffi", "pyo3::ffi"),
        ("use {self::format, crate::{self as root, helpers}};",
         CORE_JSON_PATHS, "crate", "crate"),
        ("use crate::{protocol::{self, framing::WireError}, bind as bindings};",
         CHARSET_PATHS, "bind", "crate::bind"),
    ],
)
def test_restricted_paths_preserve_utf8_offsets_and_lines(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    source: str,
    forbidden: ForbiddenPaths,
    marker: str,
    path: str,
) -> None:
    source = "// 检查\r\n" + source
    start = source.index(marker)
    byte_offset = len(source[:start].encode("utf-8"))
    assert _path_hits(source, _rust_code(source), forbidden) == {(byte_offset, path)}
    line = source.count("\n", 0, start) + 1
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    probe = tmp_path / "probe.rs"
    probe.write_bytes(source.encode("utf-8"))
    with pytest.raises(AssertionError, match=re.escape(f"probe.rs:{line}: {path}")):
        _reject([probe], forbidden_paths=forbidden)


@pytest.mark.parametrize(
    ("source", "forbidden"),
    [
        ("use crate::{errors as target, control};", INPUT_PATHS),
        ("use super::{self, errors as input, output};", RESULT_PATHS),
        ("use crate::{target::json, input::{self, sequence}};", JSON_WRITER_PATHS),
        ("use ::pyo3::{prelude::*, types::PyBytes as ffi};", FFI_PATHS),
        ("use self::{format as crate_helpers, stringify};", CORE_JSON_PATHS),
        ("use crate::{protocol::{self, framing::WireError}, errors as bind};", CHARSET_PATHS),
    ],
)
def test_legal_grouped_imports_and_masked_text(
    source: str, forbidden: ForbiddenPaths,
) -> None:
    source += '\n// use crate::{target, output, input, bind};\n'
    source += 'let x = r#"use ::pyo3::{ffi}; crate::target::mysql; input::numpy"#;'
    assert not _path_hits(source, _rust_code(source), forbidden)


@pytest.mark.parametrize(
    ("source", "line", "hit"),
    [
        ("value.\n    as_slice /* view */ ();", 2, "as_slice"),
        ("value.is_exact_instance_of /* method */ ::<pyo3::types::PyList /* exact */>();",
         1, "is_exact_instance_of"),
        ("value.is_exact_instance_of::< /* before */ PyTuple>();", 1, "is_exact_instance_of"),
        ("value.is_exact_instance_of::<(::pyo3::types::PyList),>();", 1, "is_exact_instance_of"),
    ],
)
def test_binding_access_ignores_comment_slots(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, source: str, line: int, hit: str,
) -> None:
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    path = tmp_path / "binding.rs"
    legal = ('let text = "as_slice()"; /* value.as_slice(); */ '
             'value.is_exact_instance_of::<PyInt>() && other::<PyList>();')
    path.write_text(legal, encoding="utf-8")
    _reject([path], BINDING_ACCESS, code_only=True)
    path.write_text(source, encoding="utf-8")
    with pytest.raises(AssertionError, match=rf"binding\.rs:{line}: [^\n]*{hit}"):
        _reject([path], BINDING_ACCESS, code_only=True)


def test_html_source_links_check_the_destination(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    crates = tmp_path / "crates"
    crates.mkdir()
    (crates / "valid path.rs").touch()
    docs = tmp_path / "docs"
    docs.mkdir()
    page = docs / "guide.md"
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    monkeypatch.setitem(globals(), "CRATES", crates)
    page.write_text('<a HREF="../crates/valid%20path.rs#L2">源码</a>\n'
                    "<a class='src'\n href='../crates/missing.rs#L1'>源码</a>",
                    encoding="utf-8")
    assert list(_broken_source_links(page)) == ["docs/guide.md:3: ../crates/missing.rs"]


def test_site_formats_windows_paths_with_posix_separators(monkeypatch: pytest.MonkeyPatch) -> None:
    root = PureWindowsPath(r"C:\repo")
    monkeypatch.setitem(globals(), "ROOT", root)
    source = b"first\r\nsecond\r\n../crates/missing.rs"
    hit = "../crates/missing.rs"
    path = root / "docs" / "guide.md"
    assert _site(path, source, source.index(hit.encode("utf-8")), hit) == (
        "docs/guide.md:3: ../crates/missing.rs"
    )


def test_reject_requires_files() -> None:
    with pytest.raises(AssertionError, match=r"\.:1: no files to scan"):
        _reject([], forbidden_paths=CORE_JSON_PATHS)


def test_transcode_has_no_target_coupling() -> None:
    files = list((CRATES / "sqlaero-transcode/src").rglob("*.rs"))
    _reject(files, re.compile(
        r"CalendarComponents|scan_mysql_text|scan_json_text|TextIdentity|"
        r"pyo3|PyAny|PyResult|sqlaero_core|sqlaero_python"
    ))
    _reject(files, TARGET_IDENTIFIER, code_only=True)


def test_transcode_rejects_grouped_target_identifiers() -> None:
    for identifier in ("MySqlCodec", "jSoN"):
        source = f'use crate::{{primitive, scopes::{{{identifier} as codec}}}};'
        assert TARGET_IDENTIFIER.findall(_rust_code(source)) == [identifier]
    assert not TARGET_IDENTIFIER.search(_rust_code('/* JSON */ use crate::{primitive as codec};'))


def test_input_only_reads_sources() -> None:
    files = [PYTHON / "input.rs", *(PYTHON / "input").rglob("*.rs")]
    _reject(files, re.compile(
        r"sqlaero_core|"
        r"RefCell|PyDict_Next|during escape|CustomEscape|SQLFunction|SQLInterval|"
        r"Py_3_1[0-9]|PY_VERSION_HEX"
    ), code_only=True, forbidden_paths=INPUT_PATHS)
    _reject([PYTHON / "input/numpy/array.rs"], re.compile(r"Py_GIL_DISABLED"), code_only=True)
    assert SHIM.is_file(), _site(SHIM, b"", 0, "required C shim missing")
    obsolete = SHIM.with_name("long_export.c")
    assert not obsolete.exists(), _site(obsolete, b"", 0, obsolete.name)
    dict_next = re.compile(r"PyDict_Next")
    _reject(list(CRATES.rglob("*.rs")), dict_next, code_only=True)
    other_c = [p for p in CRATES.rglob("*.c") if p != SHIM]
    if other_c:
        _reject(other_c, dict_next)


def test_input_guard_masks_only_rust(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    crates = tmp_path / "crates"
    python = crates / "binding/src"
    array = python / "input/numpy/array.rs"
    array.parent.mkdir(parents=True)
    shim = python / "input/cpython_shim.c"
    shim.write_text("PyDict_Next();", encoding="utf-8")
    (python / "input.rs").touch()
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    monkeypatch.setitem(globals(), "CRATES", crates)
    monkeypatch.setitem(globals(), "PYTHON", python)
    monkeypatch.setitem(globals(), "SHIM", shim)
    array.write_text('// PyDict_Next\nconst NOTE: &str = "PyDict_Next";', encoding="utf-8")
    test_input_only_reads_sources()
    for path, text in ((array, "PyDict_Next();"), (python / "other.rs", "PyDict_Next();"),
                       (python / "other.c", "// PyDict_Next")):
        path.write_text(text, encoding="utf-8")
        with pytest.raises(AssertionError, match=re.escape(f"{path.name}:1: PyDict_Next")):
            test_input_only_reads_sources()
        path.write_text("", encoding="utf-8")


def _reject_provider_path_overrides(path: Path) -> None:
    """Keep module discovery inside the ordinary providers source tree."""
    raw = path.read_bytes()
    source = raw.decode("utf-8")
    code = _rust_code(source)
    # Reject the override itself, independent of the masked path literal.
    # Track nested token groups so only cfg_attr's attribute arguments count.
    path_attribute = re.compile(r"\s*(?:r#)?path\s*=")
    groups: list[bool] = []
    for token in re.finditer(r"#\s*!?\s*\[|\b(?:r#)?cfg_attr\s*[(\[{]|[(){}\[\],]", code):
        value = token.group()
        if value in (")", "]", "}"):
            if groups:
                groups.pop()
            continue
        if value != ",":
            groups.append(value.startswith(("cfg_attr", "r#cfg_attr")))
        if value.startswith("#") or (value == "," and groups and groups[-1]):
            if path_attribute.match(code, token.end()):
                offset = len(source[:token.start()].encode("utf-8"))
                raise AssertionError(_site(path, raw, offset, "module path override"))


def test_providers_stays_neutral() -> None:
    files = [PYTHON / "providers.rs", *(PYTHON / "providers").rglob("*.rs")]
    _reject(files, re.compile(r"\b(?:sqlaero_core|RefCell)\b"), code_only=True,
            forbidden_paths=(*INPUT_PATHS, *RESULT_PATHS, ("reader",), ("cursor",),
                              ("connection",), ("transaction",)))
    for path in files:
        _reject_provider_path_overrides(path)


@pytest.mark.parametrize(
    ("file", "attribute"),
    [
        ("providers.rs", '#[path = "input/selector_type.rs"]'),
        ("providers/sub.rs", '#[path = "../../input/helper.rs"]'),
        ("providers/sub.rs", '#[cfg_attr(all(), path = "../output.rs")]'),
        ("providers/sub/deep.rs", '#[path = r#"../../reader.rs"#]'),
        ("providers.rs", '# /* gap */ [ /* gap */ path\n/* gap */ = "input/helper.rs"]'),
        ("providers.rs", '#[cfg_attr(all(), cfg_attr(all(), r#path = r"input/helper.rs"))]'),
    ],
)
def test_providers_rejects_module_path_overrides(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, file: str, attribute: str,
) -> None:
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    monkeypatch.setitem(globals(), "PYTHON", tmp_path)
    (tmp_path / "providers.rs").touch()
    probe = tmp_path / file
    probe.parent.mkdir(parents=True, exist_ok=True)
    probe.write_text(f"{attribute}\nmod selector_type;\n", encoding="utf-8")
    with pytest.raises(AssertionError, match=rf"{re.escape(file)}:1: .*path"):
        test_providers_stays_neutral()


def test_providers_accepts_ordinary_modules_and_masked_attributes(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    monkeypatch.setitem(globals(), "PYTHON", tmp_path)
    (tmp_path / "providers.rs").write_text("mod helper;\n", encoding="utf-8")
    (tmp_path / "providers").mkdir()
    (tmp_path / "providers/helper.rs").write_text(
        r'''
// #[path = "../input.rs"]
/* nested /* #[cfg_attr(all(), path = "../output.rs")] */ comment */
const TEXT: &str = "#[path = \"../reader.rs\"]";
const RAW: &str = r##"#[path = r#"../cursor.rs"#]"##;
#[cfg_attr(test, inline)]
fn ordinary(path: &str) { let path = path.trim(); }
''',
        encoding="utf-8",
    )
    test_providers_stays_neutral()


def test_results_and_output_do_not_import_input() -> None:
    files = [PYTHON / name for name in RESULT_FILES]
    files.extend((PYTHON / "reader").rglob("*.rs"))
    files.extend((PYTHON / "output").rglob("*.rs"))
    _reject(files, forbidden_paths=RESULT_PATHS)


def test_nested_output_rejects_input(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    monkeypatch.setitem(globals(), "PYTHON", tmp_path)
    for name in RESULT_FILES:
        (tmp_path / name).parent.mkdir(exist_ok=True)
        (tmp_path / name).touch()
    test_results_and_output_do_not_import_input()
    probe = tmp_path / "output/nested/probe.rs"
    probe.parent.mkdir(parents=True)
    probe.write_text("use crate::input;", encoding="utf-8")
    with pytest.raises(AssertionError, match=r"output/nested/probe\.rs:1: crate::input"):
        test_results_and_output_do_not_import_input()


def test_python_bindings_reject_minor_version_checks() -> None:
    files = list(PYTHON.rglob("*.rs"))
    _reject(files, re.compile(r"Py_3_1[0-9]|PY_VERSION_HEX"), code_only=True)


@pytest.mark.parametrize("filename", ("lib.rs", "py_util.rs", "nested/lib.rs"))
def test_abi_guard_masks_non_code(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, filename: str) -> None:
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    monkeypatch.setitem(globals(), "PYTHON", tmp_path)
    probe = tmp_path / filename
    probe.parent.mkdir(exist_ok=True)
    probe.write_text('#[cfg(all(unix, Py_GIL_DISABLED))] // Py_3_13\n'
                     'const NOTE: &str = "PY_VERSION_HEX";', encoding="utf-8")
    test_python_bindings_reject_minor_version_checks()
    for marker in ("Py_3_13", "PY_VERSION_HEX"):
        probe.write_text(f"#[cfg({marker})]", encoding="utf-8")
        with pytest.raises(AssertionError, match=rf"{re.escape(filename)}:1: {marker}"):
            test_python_bindings_reject_minor_version_checks()


def test_public_python_has_no_unapproved_type_ignores() -> None:
    directive = re.compile(r"^#\s*pyright\s*:|#\s*(?:type|pyright)\s*:\s*ignore\b")
    for path in (ROOT / "python/sqlaero").rglob("*.py*"):
        if path.suffix not in {".py", ".pyi"} or "__pycache__" in path.parts:
            continue
        for token in tokenize.tokenize(BytesIO(path.read_bytes()).readline):
            if token.type != tokenize.COMMENT:
                continue
            match = directive.search(token.string)
            if not match or re.fullmatch(r"#\s*pyright:\s*strict\s*", token.string):
                continue
            line, column = token.start
            # Require the entire tail so a second directive cannot hide behind the first.
            tail = token.string[match.start():].rstrip()
            assert (
                token.line[:column].strip() and tail == "# pyright: ignore[reportPrivateUsage]"
            ), f"{path.relative_to(ROOT).as_posix()}:{line}: {token.string}"


@pytest.mark.parametrize("name", ["probe.py", "probe.pyi"])
def test_type_ignore_guard_checks_only_comments(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, name: str,
) -> None:
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    probe = tmp_path / "python/sqlaero" / name
    probe.parent.mkdir(parents=True)
    legal = (
        "#pyright: strict\n# pyright: strict\n"
        "# baseline pyright: ignore\n# mention type: ignore\n"
        'text = "# type: ignore"\n'
        'notes = """example\n# pyright: ignore\n# type: ignore"""\n'
        "x = 1  # noqa  # pyright: ignore[reportPrivateUsage]\n"
    )
    legal += "from .mod import _T  # pyright: ignore[reportPrivateUsage]\n" * 8
    probe.write_text(legal, encoding="utf-8")
    test_public_python_has_no_unapproved_type_ignores()
    for source in (
        "x = 1  # type: ignore", "x = 1  # type: ignore[arg-type]",
        "x = 1  # pyright: ignore", "x = 1  # pyright: ignore[reportUnknownVariableType]",
        "x = 1  # pyright: ignore[reportPrivateUsage, reportAny]",
        "# pyright: reportPrivateUsage=false", "# pyright: basic",
        "# pyright: ignore[reportPrivateUsage]",
        "x = 1  # noqa: E501  # pyright: ignore[reportPrivateUsage, reportAssignmentType]",
        "x = 1  # legacy  # type: ignore[assignment]",
        "x = 1  # noqa: E501  # pyright: ignore",
        "x = 1  # noqa  # type: ignore",
        "x = 1  ## pyright: ignore",
        "x = 1  # pyright: ignore[reportPrivateUsage]  # type: ignore",
        "# pyright: strict  # type: ignore",
        "# pyright: basic  # pyright: ignore[reportPrivateUsage]",
    ):
        probe.write_text(f"# header\n{source}", encoding="utf-8")
        with pytest.raises(AssertionError, match=re.escape(f"python/sqlaero/{name}:2: #")):
            test_public_python_has_no_unapproved_type_ignores()


def test_result_modules_deny_unsafe_code() -> None:
    modules = (
        "providers", "connect_options", "retry", "vector",
        "output", "reader", "call_output", "cursor", "transaction", "types",
        "async_connection", "async_cursor", "async_pool", "async_transaction",
    )
    files = [PYTHON / f"{module}.rs" for module in modules]
    runtime = [PYTHON / "async_rt.rs", *(PYTHON / "async_rt").rglob("*.rs")]
    runtime.extend([PYTHON / "async_bridge.rs", *(PYTHON / "async_bridge").rglob("*.rs")])
    files.extend(runtime)
    _reject(runtime, re.compile(
        r"\b(?:unwrap|expect)\s*\(|\bpanic\s*!|\bPyOnceLock\b|\bget_or_init\s*\("
    ), code_only=True)
    files.extend([CORE / "session/cache.rs", CORE / "pool.rs", PYTHON / "pool.rs"])
    for path in files:
        code = _rust_code(path.read_text(encoding="utf-8"))
        assert code.lstrip().startswith("#![deny(unsafe_code)]"), path
    # Child modules inherit deny from their parent, including test modules.
    for module in ("output", "reader"):
        files.extend((PYTHON / module).rglob("*.rs"))
    _reject(files, re.compile(
        r"\bunsafe\b|\ballow\s*\([^)]*\bunsafe_code\b"
    ), code_only=True)


def test_json_writer_has_no_ffi_or_mysql_coupling() -> None:
    files = [PYTHON / "target/json.rs", *(PYTHON / "target/json").rglob("*.rs")]
    _reject(files, WRITER_FFI, code_only=True, forbidden_paths=JSON_WRITER_PATHS)


def test_mysql_writer_leaves_ffi_and_container_access_to_input() -> None:
    files = [PYTHON / "target/mysql.rs", *(PYTHON / "target/mysql").rglob("*.rs")]
    _reject(files, WRITER_FFI, code_only=True, forbidden_paths=FFI_PATHS)
    binding = PYTHON / "target/mysql/binding"
    # Scan every production binding file, including prepared_display.rs and
    # any new submodules. These three files are cfg(test) unit-test modules.
    unit_tests = {binding / name for name in ("width_tests.rs", "prepared_native_tests.rs", "call_tests.rs")}
    _reject(
        [binding.with_suffix(".rs"), *(path for path in binding.rglob("*.rs") if path not in unit_tests)],
        BINDING_ACCESS,
        code_only=True,
    )


def test_core_json_and_charset_are_decoupled() -> None:
    _reject([CORE / "json.rs", *(CORE / "json").rglob("*.rs")], forbidden_paths=CORE_JSON_PATHS)
    _reject(list((CORE / "charset").rglob("*.rs")), forbidden_paths=CHARSET_PATHS)


def _broken_source_links(path: Path) -> Iterator[str]:
    raw = path.read_bytes()
    source = raw.decode("utf-8")
    for match in SOURCE_LINK.finditer(source):
        group = next(
            name for name in ("angle", "bare", "html", "unquoted") if match.group(name) is not None
        )
        target = match.group(group)
        resolved = (path.parent / unquote(unescape(target))).resolve()
        if not resolved.is_relative_to(CRATES) or not resolved.is_file():
            offset = len(source[:match.start(group)].encode("utf-8"))
            yield _site(path, raw, offset, target)


def test_development_docs_use_current_source_paths() -> None:
    _reject([ROOT / "AGENTS.md", SPEC], re.compile(r"long_export\.c"))
    _reject([SPEC], re.compile(r"共享转码核心与JSON输入讨论稿-20261111\.md"))
    violations = [hit for path in (SPEC, DISCUSSION) for hit in _broken_source_links(path)]
    assert not violations, "\n".join(violations)


def test_input_transparency_has_no_target_dispatch() -> None:
    forbidden = re.compile(r"\b(?:ObjectDispatch|MysqlText|MysqlPrepared|Json)\b")
    for source in (PYTHON / "input").rglob("*.rs"):
        assert not forbidden.search(_rust_code(source.read_text(encoding="utf-8"))), source


ACTIVE_DOCS = (
    ROOT / "docs/rust-boundary-and-typing-standards.md",
    ROOT / "docs/testing.md",
    ROOT / "AGENTS.md", ROOT / "README.md", SPEC, DISCUSSION,
    ROOT / "docs/python-boundary-extension-contracts.md",
    ROOT / "docs/共享转码MySQL与JSON全类型输出对照表-20261113.md",
    ROOT / "docs/后续未实现功能复盘-20261111.md",
    ROOT / "docs/charset-implementation-routes.md",
    ROOT / "docs/shared-transcode-json.md",
    ROOT / "docs/errors.md", ROOT / "docs/retry.md",
    ROOT / "docs/connection-reconstruction-research.md",
    ROOT / "docs/project-principles.md",
)
DOC_LINK = re.compile(
    r"(?:\]\(\s*|^ {0,3}\[[^\]\n]+\]:[ \t]*)"
    r"""(?:<([^>\n]+)>|["']([^"'\n]+)["']|([^\s)]+))"""
    r"""|(?i:<a\b[^>]*?\shref)\s*=\s*(?:"([^"]+)"|'([^']+)'|([^\s>]+))""",
    re.MULTILINE,
)
DRIVE = r"[A-Za-z]:[\\/]"
EXTERNAL_URL = re.compile(
    r"""(?<![\w+.-])(?!file://)[a-z][a-z0-9+.-]+://[^\s<>`"')\]\x80-\U0010ffff]+""",
    re.ASCII | re.IGNORECASE,
)
LOCAL_PATH = re.compile(
    rf"(?:(?<![a-zA-Z0-9_./\\-])|(?<=(?i:file://)))(?:/(?:Users|opt/homebrew|private/tmp)/|{DRIVE})"
)


def _doc_prose(source: str) -> str:
    # Mask code without changing character offsets used for diagnostics.
    code = re.compile(
        r"^ {0,3}(?:(`{3,})[^\n]*\n.*?(?:^ {0,3}\1`* *$|\Z)"
        r"|(~{3,})[^\n]*\n.*?(?:^ {0,3}\2~* *$|\Z))|(?<!`)(`+)(?!`).+?\3(?!`)",
        re.MULTILINE | re.DOTALL,
    )
    return code.sub(lambda match: " " * len(match[0]), source)


def _doc_anchors(path: Path) -> set[str]:
    source = path.read_text(encoding="utf-8")
    prose = _doc_prose(source)
    anchors = set(re.findall(r"""(?i:<a\s+id=)["']([^"']+)["']""", prose))
    for heading in re.finditer(r"^#{1,6} (.+)$", prose, re.MULTILINE):
        # Use the original title so inline code contributes to the slug.
        title = source[heading.start(1):heading.end(1)]
        anchors.add(re.sub(r"[^\w -]", "", title.strip().lower()).replace(" ", "-"))
    return anchors


def _doc_violations(path: Path) -> Iterator[str]:
    raw = path.read_bytes()
    source = raw.decode("utf-8")

    def site(index: int, hit: str) -> str:
        return _site(path, raw, len(source[:index].encode("utf-8")), hit)

    # Machine paths are forbidden even in examples. Ignore paths inside URLs.
    local = EXTERNAL_URL.sub(lambda m: " " * len(m[0]), source)
    for match in LOCAL_PATH.finditer(local):
        yield site(match.start(), match[0])

    for link in DOC_LINK.finditer(_doc_prose(source)):
        destination = next(value for value in link.groups() if value is not None)
        name, _, fragment = destination.partition("#")
        name = unquote(unescape(name))
        if re.match(DRIVE, name):
            yield site(link.start(), destination)
            continue
        if re.match(r"[a-zA-Z][\w+.-]*:", name):
            continue
        target = (path.parent / name).resolve() if name else path
        if Path(name).is_absolute() or not target.is_relative_to(ROOT) or not target.exists():
            yield site(link.start(), destination)
        elif path == ROOT / "AGENTS.md" and fragment:
            if not target.is_file() or unquote(unescape(fragment)) not in _doc_anchors(target):
                yield site(link.start(), destination)


def test_active_documentation() -> None:
    violations = [hit for path in ACTIVE_DOCS for hit in _doc_violations(path)]
    assert not violations, "\n".join(violations)


def test_document_links(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    docs = tmp_path / "docs"
    docs.mkdir()
    guide = docs / "中文 #1.md"
    guide.write_text('## Build from Source\n<a id="explicit"></a>\n', encoding="utf-8")
    page = tmp_path / "AGENTS.md"
    page.write_text(
        '## Local\n[here](#local) [directory](docs/) [relative](docs/Users/file.md)\n'
        '[title](<docs/%E4%B8%AD%E6%96%87 %231.md#build-from-source> "Title")\n'
        '<A class="doc"\n HrEf="docs/中文 %231.md#explicit">文档</A>\n'
        '[site](https://example.org/Users/name) [email](mailto:test@example.org)\n'
        '`[missing](bad)` ``<a href="bad">`` \\\\ud83d\\\\\n'
        '```md\n[missing](bad)\n```\n~~~\n<a href="bad">\n~~~\n',
        encoding="utf-8",
    )
    (docs / "Users").mkdir()
    (docs / "Users/file.md").touch()
    assert not list(_doc_violations(page))
    page.write_text(
        '中文[bad](<docs/中文 %231.md#missing>)\n[escape](../)\n'
        '<a\n HREF="missing.md">bad</a>\n[escape](docs/../../)\n'
        '[bad](C%3A%5Ctemp)\n[bad](D:/temp)\n',
        encoding="utf-8",
    )
    hits = list(_doc_violations(page))
    for target in (
        "docs/中文 %231.md#missing", "../", "missing.md", "docs/../../", "C%3A%5Ctemp", "D:/temp",
    ):
        assert any(hit.endswith(": " + target) for hit in hits)


@pytest.mark.parametrize("example", [
    "在/opt/homebrew/bin/brew安装", "存于/private/tmp/sqlaero-mysql-501/下",
    "`/Users/name/file`", r"在C:\temp", "D:/temp",
])
def test_local_machine_paths(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, example: str) -> None:
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    page = tmp_path / "guide.md"
    page.write_text(example, encoding="utf-8")
    assert list(_doc_violations(page))


def test_source_directory_is_not_a_file(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    monkeypatch.setitem(globals(), "CRATES", tmp_path / "crates")
    (tmp_path / "crates/src").mkdir(parents=True)
    (tmp_path / "docs").mkdir()
    for doc in (SPEC, DISCUSSION):
        page = tmp_path / "docs" / doc.name
        page.write_text("[root](../crates/) [directory](../crates/src/)", encoding="utf-8")
        assert not list(_doc_violations(page))
        assert len(list(_broken_source_links(page))) == 2


def test_machine_paths_after_urls(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    page = tmp_path / "guide.md"
    page.write_text(
        "[Homebrew](https://brew.sh/)安装在/opt/homebrew/bin/brew，数据存于/private/tmp/sqlaero-mysql-501/下。\n"
        "见 [说明](https://example.org/)（保存在/private/tmp/sqlaero-mysql-501/下）\n"
        "https://example.org/安装在/opt/homebrew/bin/brew\n"
        "[外链](https://example.org/Users/alice/a) ./Users/test \\\\ud83d\\\\\n"
        "file:///Users/alice/a FILE:///private/tmp/example\n",
        encoding="utf-8",
    )
    assert list(_doc_violations(page)) == [
        "guide.md:1: /opt/homebrew/", "guide.md:1: /private/tmp/",
        "guide.md:2: /private/tmp/", "guide.md:3: /opt/homebrew/",
        "guide.md:5: /Users/", "guide.md:5: /private/tmp/",
    ]


@pytest.mark.parametrize("quote", ["", "'", '"'])
def test_html_source_file_boundary(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, quote: str,
) -> None:
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    monkeypatch.setitem(globals(), "CRATES", tmp_path / "crates")
    (tmp_path / "crates/sqlaero-core/src").mkdir(parents=True)
    (tmp_path / "crates/sqlaero-core/src/lib.rs").touch()
    (tmp_path / "docs").mkdir()
    readme = tmp_path / "README.md"
    readme.write_text("[core](crates/sqlaero-core/)", encoding="utf-8")
    assert not list(_doc_violations(readme))
    for doc in (SPEC, DISCUSSION):
        page = tmp_path / "docs" / doc.name
        page.write_text(
            f'中文<a href={quote}../crates/sqlaero-core/{quote}>核心</a>\n'
            f'<a\n HrEf={quote}../crates/../README.md{quote}>源码</a>\n'
            f'<a\n HREF={quote}../crates/sqlaero-core/src/lib.rs#L1{quote}>文件</a>',
            encoding="utf-8",
        )
        assert list(_broken_source_links(page)) == [
            f"docs/{doc.name}:1: ../crates/sqlaero-core/",
            f"docs/{doc.name}:3: ../crates/../README.md",
        ]


def test_heading_with_inline_code(tmp_path: Path) -> None:
    page = tmp_path / "guide.md"
    page.write_text(
        "## Using `JSON` input\n## `JSON` output\n~~~\n## Example\n~~~\n", encoding="utf-8",
    )
    assert _doc_anchors(page) == {"using-json-input", "json-output"}


def test_native_result_chain_uses_only_the_saved_python_failure_boundary() -> None:
    chain = _rust_code((CORE / 'result/chain.rs').read_text(encoding='utf-8'))
    assert not re.search(r'\b(?:struct Failure|fn fail|fn failure)\b', chain)
    for name in ('connection.rs', 'cursor.rs', 'stream.rs', 'call/flow.rs'):
        source = _rust_code((PYTHON / name).read_text(encoding='utf-8'))
        assert 'Arc<QueryError>' not in source
        assert 'Arc::new(error)' not in source
        assert 'native_failure' not in source
        assert not re.search(r'\b(?:chain\.fail|pending\.failure)\(', source)


def _production_rust(source: str) -> str:
    """Keep string starts and mask only the item governed by each cfg(test)."""
    strings: dict[int, str] = {}
    code = list(_rust_code(source, strings))
    for offset in strings:
        if source[offset] in ('"', 'r'):
            code[offset] = '"'
    masked = ''.join(code)
    end = 0
    for attr in re.finditer(r'#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]', masked):
        if attr.start() < end:
            continue
        depth = 0
        function = False
        for token in re.finditer(r'\bfn\s+\w+|[{};,()\[\]]', masked[attr.end():]):
            char = token.group()
            if depth == 0 and char.startswith('fn'):
                # Generic parameters and where clauses can contain top-level commas.
                function = True
            if char in '({[':
                depth += 1
            elif char in ')}]':
                depth -= 1
            if depth == 0 and (char in '};' or (char == ',' and not function)):
                end = attr.end() + token.end()
                code[attr.start():end] = ' ' * (end - attr.start())
                break
    return ''.join(code)


@pytest.fixture(scope="module")
def production_rust() -> dict[str, str]:
    return {
        path.relative_to(PYTHON).as_posix(): _production_rust(path.read_text(encoding='utf-8'))
        for path in PYTHON.rglob('*.rs')
        if path.name != 'tests.rs' and not path.name.endswith('_tests.rs')
    }


def test_native_error_strings_use_fallible_construction(production_rust: dict[str, str]) -> None:
    # A message may come from a parameter, a constant or a macro. Only the
    # known non-string arguments are safe to pass directly to PyO3.
    constructor = re.compile(r'\b(Py\w+)\s*::\s*new_err\s*(?:::\s*<[^;{}]+?>\s*)?\(')
    key = re.compile(r'\s*key\s*\.\s*clone\s*\(\s*\)\s*\.\s*unbind\s*\(\s*\)\s*\)')
    unit = re.compile(r'\s*\(\s*\)\s*\)')
    for path, code in production_rust.items():
        for call in constructor.finditer(code):
            if path == 'metadata.rs' and call[1] == 'PyKeyError':
                assert key.match(code, call.end()), path
            else:
                assert call[1] in ('PyStopIteration', 'PyStopAsyncIteration'), (path, call[1])
                assert unit.match(code, call.end()), path


def test_native_allocations_use_warmed_classes(production_rust: dict[str, str]) -> None:
    # These expressions return already initialized classes. Check their actual
    # registrations below. Other expressions must use py_new or bound_new.
    expressions = {
        ('cursor.rs', 'base.get().with_outputs('): 'OutputTypes',
        ('call_output.rs', 'saved.with_numpy_vector('): 'OutputTypes',
        ('errors/diagnostics.rs', 'value)'): 'ErrorInfo',
        ('output/geometry.rs', 'Self{'): 'Geometry',
    }
    registration = re.compile(r'\b(?:register_class|register_cursor|class_type)::<(?:\w+::)*(\w+)>\(')
    warmed: set[str] = set()
    for module, function in (('lib.rs', '_sqlaero'), ('errors.rs', 'register'), ('input.rs', 'prewarm')):
        body = production_rust[module].split(f'fn {function}(', 1)[1].split('\n}', 1)[0]
        warmed.update(registration.findall(body))
    # Only this allocation resolves the generic class at the call site.
    controlled = re.search(
        r'\bfn\s+bound_new\s*<\s*T\s*>\s*\([^;{}]*\{\s*'
        r'class_type\s*::\s*<\s*T\s*>\s*\(\s*py\s*\)\s*\?\s*;\s*'
        r'(?P<allocation>Bound\s*::\s*new\s*\(\s*py\s*,\s*value\s*\))\s*\}',
        production_rust['py_util.rs'],
    )
    assert controlled is not None, 'bound_new must resolve T fallibly before allocation'
    allocation = re.compile(r'\b(?:Py|Bound)\s*::\s*(?:<[^;{}]+?>\s*::\s*)?new\s*\(')
    for path, code in production_rust.items():
        for call in allocation.finditer(code):
            if path == 'py_util.rs' and call.start() == controlled.start('allocation'):
                continue
            args = re.sub(r'\s+', '', code[call.end():call.end() + 200])
            value = args.partition(',')[2]
            constructor = re.match(r'(?:\w+::)*?(\w+)(?:\{|::\w+\()', value)
            name = constructor[1] if constructor else None
            for (owner, prefix), target in expressions.items():
                if path == owner and value.startswith(prefix):
                    name = target
            assert name in warmed, (path, args[:80])


def test_native_registration_uses_fallible_helpers(production_rust: dict[str, str]) -> None:
    for path in ('lib.rs', 'errors.rs'):
        assert not re.search(r'\bmodule\s*\.\s*add(?:_class)?\b', production_rust[path]), path


# Keep literal offsets for PyO3 names without searching inside comments or strings.
@pytest.fixture(scope="module")
def binding_sources(production_rust: dict[str, str]) -> dict[str, str]:
    return {path: (PYTHON / path).read_text(encoding="utf-8") for path in production_rust}


def _binding_code(source: str) -> str:
    return rust_mask(source, keep_literals=True, exclude_cfg=lambda cfg: bool(
        re.fullmatch(r'feature\s*=\s*"internal-probes"', cfg)
    ))


def _attribute_value(code: str, strings: dict[int, str], start: int, end: int, key: str) -> str:
    match = re.compile(rf"\b{key}\s*=\s*(0)").search(code, start, end)
    return strings[match.start(1)] if match else ""


def _classes(code: str, strings: dict[int, str]) -> dict[str, str]:
    names: dict[str, str] = {}
    for attr in re.finditer(r"#\s*\[\s*(?:pyo3::)?pyclass\b", code):
        end = matching_delimiter(code, code.index("[", attr.start()))
        item = re.match(r"\s*(?:pub(?:\([^)]*\))?\s+)?struct\s+(\$?\w+)", code[end + 1:])
        if item:
            names[item[1]] = _attribute_value(code, strings, attr.start(), end, "name") or item[1]
    return names


_ATTRIBUTE = re.compile(r"\s*#\s*\[")
_IMPL = re.compile(r"\s*impl\s+(\$?\w+)\s*\{")
_FN = re.compile(r"\bfn\s+((?:r#|\$)?\w+)\s*(?:<[^;{}]*?>\s*)?\(")


def _method_impls(code: str) -> Iterator[re.Match[str]]:
    for attr in re.finditer(r"#\s*\[\s*(?:pyo3\s*::\s*)?pymethods\s*\]", code):
        offset = attr.end()
        while following := _ATTRIBUTE.match(code, offset):
            offset = matching_delimiter(code, following.end() - 1) + 1
        impl = _IMPL.match(code, offset)
        assert impl is not None, f"unrecognized pymethods impl at {attr.start()}"
        yield impl


def _exports(code: str) -> Iterator[tuple[str, int, re.Match[str]]]:
    for attr in re.finditer(r"#\s*\[\s*(?:pyo3::)?pyfunction\b", code):
        fn = _FN.search(code, attr.end())
        assert fn is not None
        yield "", attr.start(), fn
    # Both connection implementations splice a method block into the same template.
    injections = re.compile(r"(?:connection_api|\$api)\s*!\s*\(\s*((?:Async)?Connection)\s*,\s*\{")
    for methods in (*_method_impls(code), *injections.finditer(code)):
        end = matching_delimiter(code, methods.end() - 1)
        start = methods.end()
        while fn := _FN.search(code, start, end):
            yield methods[1], start, fn
            body = code.index("{", matching_delimiter(code, fn.end() - 1), end)
            start = matching_delimiter(code, body) + 1


def _early_extraction(source: str, path: str = "") -> Iterator[str]:
    strings: dict[int, str] = {}
    _rust_code(source, strings)
    code = _binding_code(source)
    classes = _classes(code, strings)
    # Unregistered callbacks owned by the async and columnar bridges.
    bridges = {
        "async_pool.rs": {"Warmup", "Request", "Cleanup"},
        "async_cursor.rs": {"Driver"},
        "output/columnar/bridge.rs": {"PolarsWatch"},
    }
    for owner, start, fn in _exports(code):
        attrs = code[start:fn.start()]
        if re.search(r"#\s*\[\s*new\s*\]", attrs):
            name = "__new__"
        else:
            name = _attribute_value(code, strings, start, fn.start(), "name") or fn[1].removeprefix("r#")
            if name.startswith("_") and not name.startswith("__"):
                continue
        if owner in bridges.get(path, set()) and classes.get(owner) == owner:
            continue
        signature = re.search(r"\bsignature\s*=\s*\(", attrs)
        packed: dict[str, str] = {}
        if signature:
            for left, right in split_arguments(attrs, signature.end() - 1):
                for star in re.finditer(r"(\*{1,2})\s*(\$?\w+)", attrs[left:right]):
                    packed[star[2]] = "PyTuple" if star[1] == "*" else "PyDict"
        previous = False
        for param, kind in _formals(code, fn.end() - 1):
            if re.match(r"(?:Python<|PyVisit<|CompareOp$)", kind) or (
                param in {"slf", "cls", "_cls", "module"} and re.search(r"\b(Self|PyType|PyModule)\b", kind)
            ):
                continue
            deferred = re.fullmatch(r"(?:Option<)?&?(?:Bound<'\w+,PyAny>|Py<PyAny>|Argument<'\w+>)>?", kind)
            bundle = param in packed and re.fullmatch(rf"(?:Option<)?&?Bound<'\w+,{packed[param]}>>?", kind)
            # A first argument can use a callback-free native class check.
            first = not previous and re.fullmatch(r"Bound<'\w+,(?:ConnectOptions|PyString)>", kind)
            if not (deferred or bundle or first):
                yield f"{owner}.{name}({param}: {kind})"
            previous = True


def _formals(code: str, opening: int) -> Iterator[tuple[str, str]]:
    # A repetition and the following formal can occupy the same argument
    # span. Expand one copy of each group before splitting the type list.
    params = code[opening:matching_delimiter(code, opening) + 1]
    while repeat := re.search(r"\$\s*\(", params):
        end = matching_delimiter(params, repeat.end() - 1)
        suffix = re.match(r"\s*,?\s*[*+?]", params[end + 1:])
        assert suffix
        inner = params[repeat.end():end].rstrip().removesuffix(",")
        params = params[:repeat.start()] + inner + "," + params[end + 1 + suffix.end():]
    for left, right in split_arguments(params, 0, types=True):
        arg = re.search(r"(\$?(?:r#)?\w+)\s*:(?!:)(.*)", params[left:right], re.DOTALL)
        if arg:
            yield arg[1], re.sub(r"\s+|(?:\w+::)+", "", arg[2])


def test_exported_arguments_defer_extraction(binding_sources: dict[str, str]) -> None:
    violations = [f"{path} {hit}" for path, source in binding_sources.items()
                  for hit in _early_extraction(source, path)]
    assert not violations, "\n".join(violations)


@pytest.mark.parametrize(("header", "good", "bad"), [
    ("#[pyfunction]", "fn convert(a: Argument<'_>, b: &Bound<'_, PyAny>)",
     "fn convert(a: Argument<'_>, b: Option<bool>)"),
    ('#[pyfunction] #[pyo3(name = "_dispatch")]', "fn dispatch(value: usize)", "fn dispatch(value: usize)"),
    ('#[pyfunction(name = "public")]', "fn _bridge(arg: Argument<'_>)", "fn _bridge(arg: usize)"),
    ("#[pyo3(signature = (*values))]", "fn new(values: &Bound<'_, PyTuple>)",
     "fn new(values: &Bound<'_, PyString>)"),
    ("#[pyo3(signature = (code, *codes, using=None))]",
     "fn new(code: Bound<'_, PyAny>, codes: &Bound<'_, PyTuple>, using: Option<&Bound<'_, PyAny>>)",
     "fn new(code: Bound<'_, PyAny>, codes: &Bound<'_, PyTuple>, using: Option<&str>)"),
    ("#[new]", "fn new($($x: Bound<'_, PyAny>),*)", "fn new($($x: usize),*)"),
    ("#[pyo3(signature = ($($x,)+ *$tail))]",
     "fn new($($x: Bound<'_, PyAny>,)+ $tail: &Bound<'_, PyTuple>)",
     "fn new($($x: Bound<'_, PyAny>,)+ $tail: &Bound<'_, PyString>)"),
])
def test_export_mutations(header: str, good: str, bad: str) -> None:
    def snippet(declaration: str) -> str:
        item = f"{header} {declaration} {{}}"
        if "pyfunction" not in header:
            item = f"#[pymethods] impl Example {{ {item} }}"
        if "$" in declaration:
            item = f"macro_rules! create {{ ($x:ident) => {{ {item} }} }} create!(x);"
        return '#[cfg(test)] #[pyfunction] fn ignored(x: u8) {} /* /* ) */ */ #[cfg(unix)] ' + item

    assert not list(_early_extraction(snippet(good)))
    changed = snippet(bad).replace('"_dispatch"', 'r#"dispatch"#')
    failures = list(_early_extraction(changed))
    assert len(failures) == 1, failures
    if "using" in bad:
        assert "(using:" in failures[0]


@pytest.mark.parametrize(("attributes", "constructor"), [
    ("#[cfg(any(unix, windows))]", "new"),
    ("", "_new"),
    ('#[cfg_attr(unix, doc = r#"]"#)] #[cfg(not(test))]', "_make"),
])
def test_constructor_export_mutations(attributes: str, constructor: str) -> None:
    source = f"""
        #[pymethods] {attributes} impl Char {{
            #[new]
            #[pyo3(signature = (code, *codes, using=None))]
            fn {constructor}(code: Bound<'_, PyAny>, codes: &Bound<'_, PyTuple>,
                             using: Option<&Bound<'_, PyAny>>) {{}}
            fn _bridge(index: usize) {{}}
            #[cfg(test)] fn ignored(index: usize) {{}}
        }}
    """
    assert not list(_early_extraction(source))
    changed = source.replace("using: Option<&Bound<'_, PyAny>>", "using: Option<&Bound<'_, PyString>>")
    violation, = _early_extraction(changed)
    assert "(using:" in violation


_LOCAL_ERROR = re.compile(
    r"\b(?:SQLAeroError|Interface(?:Busy)?Error|DatabaseError|Operational(?:Timeout)?Error|"
    r"DataError|IntegrityError|InternalError|ProgrammingError|NotSupportedError|ClientErrorCode|"
    r"internal_state|client(?:_format)?(?:_checked)?)\b"
)
_LIBRARY_WRAPPERS = {
    "numeric_range", "container_nesting", "server", "wire", "query", "query_with_codec",
    "access", "channel", "timeout", "context_error", "template_error", "establish",
    "initialize", "output_capability", "numpy_vector_api", "tls_certificate",
}
_NUMBER = re.compile(r"\b(0x[\da-fA-F_]+|0b[01_]+|0o[0-7_]+|\d[\d_]*)(?:[ui](?:8|16|32|64|128|size))?\b")


def _local_errors(code: str) -> Iterator[str]:
    for path in _rust_paths(code):
        if len(path) >= 2 and path[-2][0] == "errors" and path[-1][0] in _LIBRARY_WRAPPERS:
            yield "::".join(name for name, _ in path)
    for hit in _LOCAL_ERROR.finditer(code):
        call = re.match(r"\s*\(", code[hit.end():])
        if call:
            end = matching_delimiter(code, hit.end() + call.end() - 1)
            yield code[hit.start():end + 1]
        else:
            yield hit[0]
    for number in _NUMBER.finditer(code):
        # Unicode scalar match ranges are not error-code arguments.
        if re.match(r"\s*\.\.=\s*0x10ffff\s*=>", code[number.end():]):
            continue
        digits = number[1].replace("_", "")
        if 65536 <= int(digits, 10 if digits.isdecimal() else 0) <= 65560:
            yield number[0]


def test_local_targets_do_not_construct_library_errors(binding_sources: dict[str, str]) -> None:
    for module in ("input", "target/json"):
        paths = [p for p in binding_sources if p.startswith(module + "/")]
        assert paths
        for path in [module + ".rs", *paths]:
            assert not list(_local_errors(_binding_code(binding_sources[path]))), path


@pytest.mark.parametrize("bad", ["SQLAeroError::new(py)", "DataError::new_err(())",
                                 "client_checked(py, code, message)", "errors::internal_state(py, msg)",
                                 "errors::server(py, next(), None, msg)",
                                 "errors::numeric_range(py, message)", "errors::container_nesting(py, message)",
                                 "use crate::errors::{builtin_message, numeric_range as invalid};",
                                 "ClientErrorCode::InternalState", "65_536u32", "0x10018"])
def test_local_error_mutations(bad: str) -> None:
    good = 'builtin_message::<PyValueError>(py, r#"SQLAeroError 65560"#); /* 65536 */'
    assert not list(_local_errors(_binding_code(good + "0x10000..=0x10ffff => 0x10ffff,")))
    assert list(_local_errors(_binding_code(good + bad)))


def test_local_guard_covers_client_error_wrappers(binding_sources: dict[str, str]) -> None:
    # Follow calls inside errors.rs so an added forwarding helper cannot
    # silently escape the local-target guard.
    errors = _binding_code(binding_sources["errors.rs"])
    calls = {name: set(re.findall(r"(?<![.\w])(?:self::|crate::errors::)?(\w+)\s*\(", body))
             for name, _, body in _functions(errors)}
    constructors = {"client", "client_checked", "client_format", "client_format_checked", "server"}
    while True:
        callers = {name for name, targets in calls.items() if targets & constructors}
        if callers <= constructors:
            break
        constructors.update(callers)
    for name in constructors:
        if re.search(rf"\bpub\s*(?:\(crate\)\s*)?fn\s+{name}\b", errors):
            assert list(_local_errors(f"errors::{name}(py, message)")), name


def test_local_error_code_boundaries() -> None:
    codes = " ".join(map(str, range(65535, 65562)))
    assert list(_local_errors(codes)) == list(map(str, range(65536, 65561)))


def _functions(code: str) -> Iterator[tuple[str, str, str]]:
    for fn in _FN.finditer(code):
        close = matching_delimiter(code, fn.end() - 1)
        boundary = re.compile(r"[;{}]").search(code, close)
        if boundary and boundary[0] == "{":
            end = matching_delimiter(code, boundary.start())
            yield fn[1], code[fn.start():boundary.start()], code[boundary.end():end]


_ALLOCATING = re.compile(r"\bformat\s*!\s*[({\[]|\.\s*to_string\s*\(\s*\)")
_ERROR_CALL = re.compile(
    r"\b(?:errors\s*::\s*\w+|\w*note(?:_format)?|client(?:_format)?(?:_checked)?|"
    r"builtin_\w+|internal_state|new_err|\w+_error|Err)\s*(?:::\s*<[^;{}]+?>\s*)?\("
)


def _diagnostic_allocations(code: str, path: str = "") -> Iterator[str]:
    if not _ALLOCATING.search(code):
        return
    for call in _ERROR_CALL.finditer(code):
        end = matching_delimiter(code, call.end() - 1)
        if _ALLOCATING.search(code, call.end(), end):
            yield call[0]
    for name, header, body in _functions(code):
        returns = header.rpartition("->")[2] if "->" in header else ""
        diagnostic_text = (
            path == "errors.rs" or path.startswith("errors/") or path.endswith("/diagnostic.rs")
            or name.endswith(("summary", "message", "error_text"))
        ) and re.search(r"\b(?:String|PyString|str)\b", returns)
        if ("diagnostic" in name or "note" in name or diagnostic_text
                or re.search(r"->\s*(?:PyErr\b|\w*Error\b)", header)):
            if _ALLOCATING.search(body):
                yield name


def test_diagnostic_allocations(binding_sources: dict[str, str]) -> None:
    # The platform TLS adapters live in sqlaero-core/src/transport/tls, outside this crate.
    for path, source in binding_sources.items():
        assert not list(_diagnostic_allocations(rust_mask(source), path)), path


@pytest.mark.parametrize("bad", [
    'errors::client(py, code, nested(x, format!("{}", value)))',
    'note(py, error, wrap((a, b), reason.to_string()))',
    'fn diagnostic(&self) -> String { self.detail().to_string() }',
    'fn failure() -> PyErr { let detail = format!("bad"); build(detail) }',
])
def test_diagnostic_mutations(bad: str) -> None:
    good = 'note(py, error, format_args!("format!()", value)); #[cfg(test)] fn t() { ' + bad + ' }'
    assert not list(_diagnostic_allocations(rust_mask(good)))
    assert list(_diagnostic_allocations(rust_mask(good + bad)))


@pytest.mark.parametrize(("path", "name", "result"), [
    ("errors/saved.rs", "intrinsic_error_summary", "PyResult<String>"),
    ("errors.rs", "message", "PyResult<String>"),
    ("errors/diagnostics.rs", "label", "PyResult<Option<String>>"),
])
@pytest.mark.parametrize("allocation", ['format!("{}", value)', "value.to_string()"])
def test_diagnostic_text_mutations(path: str, name: str, result: str, allocation: str) -> None:
    source = f"fn {name}() -> {result} {{ Ok({allocation}) }}"
    assert list(_diagnostic_allocations(rust_mask(source), path)) == [name]
    assert not list(_diagnostic_allocations(rust_mask("#[cfg(test)] " + source), path))
    good = source.replace(allocation, 'message(py, format_args!("{}", value))?')
    assert not list(_diagnostic_allocations(rust_mask(good), path))


def _variant_arms(code: str, variant: re.Pattern[str]) -> Iterator[str]:
    """Read one match arm at a time, skipping nested patterns and guard expressions."""
    for pattern in variant.finditer(code):
        pos = matching_delimiter(code, pattern.end() - 1) + 1
        # The variant can be wrapped in Err(...).
        while pos < len(code) and (code[pos].isspace() or code[pos] == ")"):
            pos += 1
        if re.match(r"if\b", code[pos:]):
            while pos < len(code) and not code.startswith("=>", pos):
                if code[pos] in ",;)}]":
                    break
                if code[pos] in "([{":
                    pos = matching_delimiter(code, pos)
                pos += 1
        if not code.startswith("=>", pos):
            continue
        start = pos + 2
        while start < len(code) and code[start].isspace():
            start += 1
        end = start
        while end < len(code) and code[end] not in ",}":
            if code[end] in "([{":
                end = matching_delimiter(code, end) + 1
                if code[start] == "{":
                    break
            else:
                end += 1
        yield code[start:end]


_LOCK = re.compile(r"\.\s*((?:try_)?(?:lock|read|write))\s*\(\s*\)")
_POISON_VARIANT = re.compile(r"\bPoisoned\s*\(")
_RUNTIME_LOCKS = {
    ("errors.rs", "error_info"), ("errors.rs", "record_additional"),
    ("errors/diagnostics.rs", "fresh"), ("errors/saved.rs", "retain_payload"),
    ("errors/saved.rs", "rebuild"), ("retry.rs", "lock"),
}
_BAD_POISON = re.compile(
    r"\b(?:memory_error|(?:Py)?MemoryError|Malformed|Protocol\w*|65539|65_539)\b|"
    r"WireError\s*::\s*(?:Allocation|Memory)\b|ClientErrorCode\s*::\s*(?!InternalState\b)\w+"
)


def _poison_errors(path: str, code: str) -> Iterator[str]:
    if not _LOCK.search(code) and "poisoned" not in code and "Poisoned" not in code:
        return
    for name, header, body in _functions(code):
        if name == "poisoned":
            if _BAD_POISON.search(body) or "PyRuntimeError" in body:
                yield name
            elif path == "session/shared.rs" and not re.search(r"\bWireError\s*::\s*Poisoned\b", body):
                yield name
        # A try-lock may be matched directly or via a separate error mapper.
        # WouldBlock has its own policy, including Malformed during handoff.
        for arm in _variant_arms(body, _POISON_VARIANT):
            if _BAD_POISON.search(arm) or re.search(r"\b(?:Py)?RuntimeError\b", arm):
                yield name
        for lock in _LOCK.finditer(body):
            tail = body[lock.end():]
            handler = re.match(r"\s*\.\s*map_err\s*\(", tail)
            if handler:
                branch = tail[handler.end():matching_delimiter(tail, handler.end() - 1)]
            elif re.match(r"\s*\{", tail) and re.search(r"\bmatch\s+[\w.]+$", body[:lock.start()]):
                arms = tail[:matching_delimiter(tail, tail.index("{"))]
                branch = arms if lock[1].startswith("try_") else re.split(r"\bErr\s*\([^)]*\)\s*=>", arms)[-1]
            else:
                # Drop, traversal and best-effort annotation cannot replace a primary error.
                silent = re.match(r"\s*\.\s*(?:ok|is_ok|unwrap|expect|unwrap_or_default)\s*\(", tail)
                annotation = (path, name) in {
                    ("reader.rs", "annotate_decode_error"), ("errors.rs", "note"),
                    ("transport/asynchronous.rs", "settle"),
                }
                if silent and not annotation and name not in {"drop", "__clear__", "__traverse__", "traverse"}:
                    yield name
                if re.match(r"\s*\.\s*unwrap_or_else\s*\(", tail) and "-> PyResult" in header:
                    # Proof registries and columnar handoffs recover the owned value.
                    if (path, name) not in {
                        ("input.rs", "numpy_current"), ("input.rs", "temporary"),
                        ("output/columnar/bridge.rs", "__arrow_c_stream__"),
                        ("output/columnar/bridge.rs", "watch_polars"),
                    }:
                        yield name
                continue
            if lock[1].startswith("try_") and any(_variant_arms(branch, _POISON_VARIANT)):
                continue
            if _BAD_POISON.search(branch):
                yield name
            if re.search(r"\b(?:Py)?RuntimeError\b", branch):
                owner = "state" if path == "retry.rs" else "diagnostics"
                if (path, name) not in _RUNTIME_LOCKS or not re.search(rf"\b{owner}\s*$", body[:lock.start()]):
                    yield name


def test_lock_poisoning_preserves_internal_state(binding_sources: dict[str, str]) -> None:
    for path, source in binding_sources.items():
        assert not list(_poison_errors(path, _binding_code(source))), path
    for path in CORE.rglob("*.rs"):
        if not path.name.endswith("tests.rs"):
            relative = path.relative_to(CORE).as_posix()
            assert not list(_poison_errors(relative, rust_mask(path.read_text(encoding="utf-8")))), path
    assert re.search(r"AccessError::Poisoned\s*=>\s*\{\s*client_format\(py,\s*ClientErrorCode::InternalState",
                     _binding_code(binding_sources["errors.rs"]))
    assert re.search(r"WireError::Poisoned\s*=>\s*ClientErrorCode::InternalState\b",
                     _binding_code(binding_sources["errors.rs"]))


@pytest.mark.parametrize("bad", [
    "state.lock().map_err(|_| nested(memory_error(py)))",
    "state.read().map_err(|_| WireError::Malformed(msg))",
    "state.write().map_err(|_| errors::client(py, ClientErrorCode::Protocol, msg))",
    "state.lock().map_err(|_| builtin_message::<PyRuntimeError>(py, msg))",
    "match state.lock() { Ok(x) => x, Err(e) => memory_error(py) }",
    "state.lock().ok()", "state.lock().unwrap_or_else(PoisonError::into_inner)",
])
def test_poison_mutations(bad: str) -> None:
    good = """
        fn __clear__(&self) { state.lock().ok().and_then(clear); }
        fn drop(&mut self) { self.state.lock().unwrap_or_else(PoisonError::into_inner).take(); }
        fn read() -> PyResult<()> { state.lock().map_err(|e| { drop(e); internal_state(py, msg) })?; }
    """
    assert not list(_poison_errors("session.rs", good))
    assert list(_poison_errors("session.rs", good + "fn read() -> PyResult<()> {" + bad + "}"))
    retry = "fn lock() { state.lock().map_err(|_| builtin_message::<PyRuntimeError>(py, msg)) }"
    assert not list(_poison_errors("retry.rs", retry))
    assert list(_poison_errors("retry.rs", retry.replace("state.", "unrelated.")))


@pytest.mark.parametrize("method", ["try_lock", "try_read", "try_write"])
@pytest.mark.parametrize("bad", ["WireError::Malformed(msg)", "memory_error(py)", "ClientErrorCode::Protocol"])
def test_try_lock_mutations(method: str, bad: str) -> None:
    source = f"""
        fn detach() {{
            facts.{method}().map_err(|error| match error {{
                TryLockError::WouldBlock => WireError::Malformed(msg),
                TryLockError::Poisoned(_) => self.poisoned(),
            }})
        }}
        fn observe() {{
            match state.{method}() {{
                Err(TryLockError::Poisoned(e)) => {{ drop(e); self.poisoned() }}
                Err(TryLockError::WouldBlock) => WireError::Malformed(msg),
                Ok(value) => value,
            }}
        }}
    """
    assert not list(_poison_errors("session/shared.rs", source))
    assert list(_poison_errors("session/shared.rs", source.replace("self.poisoned()", bad))) == [
        "detach", "observe",
    ]


def test_shared_poison_translation_mutations() -> None:
    source = "fn poisoned(&self) -> WireError { self.retire(); WireError::Poisoned }"
    assert not list(_poison_errors("session/shared.rs", source))
    for replacement in ("WireError::Malformed(msg)", "WireError::Allocation(error)", "memory_error(py)"):
        changed = source.replace("WireError::Poisoned", replacement)
        assert list(_poison_errors("session/shared.rs", changed)) == ["poisoned"]


_IO_VARIANT = re.compile(r"\b(?:Io|Preparation|LocalError\s*::\s*Source)\s*[({]")
_IO_INPUT = re.compile(r"\b(\w+)\s*:\s*&?\s*(?:std::)?io::Error\b")
_IO_CONVERSION = re.compile(r"\bPyErr\s*::\s*from\b|\.\s*into\s*\(\s*\)")


def _io_conversions(code: str) -> Iterator[str]:
    if not _IO_CONVERSION.search(code):
        return
    for name, header, body in _functions(code):
        if re.search(r"PyErr\s*::\s*from\s*\(\s*(?:std::)?io::Error\b", body):
            yield name
        for param in _IO_INPUT.finditer(header):
            if re.search(rf"\b{param[1]}\s*\.\s*into\s*\(|PyErr\s*::\s*from\s*\(\s*&?{param[1]}\b", body):
                yield name
        # Runtime creation and detached file opening map an io::Result
        # outside the originating call, after releasing the guard or the GIL.
        if name in {"ensure_runtime", "open"} and re.search(r"\.build\(\)|Source::open\(", body):
            if _IO_CONVERSION.search(body):
                yield name
        for arm in _variant_arms(body, _IO_VARIANT):
            if _IO_CONVERSION.search(arm):
                yield name
        for call in re.finditer(r"\b(?:read_exact|write_all|open|read_to_end|try_clone|bind|connect|build)\s*\(", body):
            end = matching_delimiter(body, call.end() - 1)
            mapping = re.match(r"\s*\.\s*map_err\s*\(", body[end + 1:])
            if mapping:
                opening = end + mapping.end()
                if _IO_CONVERSION.search(body, opening, matching_delimiter(body, opening)):
                    yield name


def test_io_exits_use_explicit_translation(binding_sources: dict[str, str]) -> None:
    for path, source in binding_sources.items():
        if path == "async_rt/probe.rs":
            parent = binding_sources["async_rt.rs"]
            assert re.search(r"\bmod\s+probe\s*;", rust_mask(parent))
            assert not re.search(r"\bmod\s+probe\s*;", _binding_code(parent))
            continue
        assert not list(_io_conversions(_binding_code(source))), path


@pytest.mark.parametrize("bad", [
    "source.into()", "PyErr::from(source)", "PyErr::from(io::Error::other(msg))", "File::open(path()).map_err(PyErr::from)",
    "stream.read_exact(buf).map_err(|e| e.into())",
    "match failure { WireError::Io(e) => { return Err(e.into()); } }",
    "match failure { DirectoryError::Io { path, source } => report(path, source.into()), }",
])
def test_io_exit_mutations(bad: str) -> None:
    header = "fn report(source: std::io::Error) -> PyErr {"
    good = header + " errors::io_error(py, &source) }"
    assert not list(_io_conversions(good + "fn other(e: CastError) { PyErr::from(e) }"))
    assert list(_io_conversions(header + bad + "}"))


@pytest.mark.parametrize("guard", [
    "error.kind() == std::io::ErrorKind::OutOfMemory",
    "matches!(choose(error, other), Some(value) if check(value, [1, 2]))",
    "match probe(error) { Some(v) => valid(v), None => false }",
])
@pytest.mark.parametrize("bad", ["PyErr::from(error)", "error.into()"])
def test_guarded_io_mutations(guard: str, bad: str) -> None:
    source = f"""
        fn report() -> PyErr {{
            match failure {{
                MaterialReadError::Io(error) if {guard} => {{ return memory_error(py); }}
                MaterialReadError::Io(error) => errors::io_error(py, &error),
                Other(error) => PyErr::from(error),
            }}
        }}
    """
    assert not list(_io_conversions(source))
    assert list(_io_conversions(source.replace("memory_error(py)", bad))) == ["report"]


def _io_mutations(code: str) -> Iterator[str]:
    for call in re.finditer(r"\b(?:crate\s*::\s*)?(?:errors\s*::\s*)?io_error\s*\(", code):
        opening = call.end() - 1
        _, (left, right) = split_arguments(code, opening)
        error = code[left:right].strip().removeprefix("&").strip()
        end = matching_delimiter(code, opening) + 1
        for replacement in (f"PyErr::from({error})", f"{error}.into()"):
            yield code[:call.start()] + replacement + code[end:]


def test_io_mutations_accept_multiline_calls() -> None:
    source = "fn report(source: io::Error) { crate::errors::io_error(\n py,\n &source,\n) }"
    changes = list(_io_mutations(source))
    assert len(changes) == 2
    for changed in changes:
        assert list(_io_conversions(changed)) == ["report"]


@pytest.mark.parametrize(("path", "name"), [
    ("async_rt.rs", "ensure_runtime"), ("local.rs", "open"), ("config.rs", "tls_directory_error"),
    ("config.rs", "material_read_error"), ("errors.rs", "query_with_codec"),
])
def test_io_translation_mutations(binding_sources: dict[str, str], path: str, name: str) -> None:
    code = _binding_code(binding_sources[path])
    header, body = next((h, b) for fn, h, b in _functions(code) if fn == name)
    original = header + "{" + body + "}"
    assert not list(_io_conversions(original))
    changes = list(_io_mutations(original))
    assert changes, name
    for changed in changes:
        assert list(_io_conversions(changed)), name


# A template is one source site even when it supplies many public classes.
_PICKLE_SITES = {
    "async_bridge.rs": {"_AsyncAcquire"},
    "async_cursor.rs": {"async_cursor_api"},
    "async_pool.rs": {"AsyncPool", "_AsyncPoolTransaction"},
    "async_transaction.rs": {"_AsyncTransaction"},
    "compression.rs": {"Compression"},
    "config.rs": {"SSL"},
    "connect_options.rs": {"ConnectOptions"},
    "connection.rs": {"connection_api"},
    "cursor.rs": {"cursor_api"},
    "errors/diagnostics.rs": {"ErrorInfo"},
    "output/geometry.rs": {"Geometry"},
    "pool.rs": {"Pool", "PoolStats", "_PoolTransaction"},
    "retry.rs": {"RetryRule", "Retry", "_RetryIterator", "RetryAttempt"},
    "transaction.rs": {"_Transaction"},
    "vector.rs": {"Vector"},
    # Nine added declaration owners, plus the private Columns iterator.
    "metadata.rs": {"Columns", "ColumnInfo", "_ColumnsIterator"},
    "tls_info.rs": {"TLSInfo", "TLSCertificate"},
    "target/json/wrapper.rs": {"JSON"},
    "target/mysql/column.rs": {"Column"},
    "target/mysql/custom_escape.rs": {"CustomEscape"},
    "target/mysql/sql_func.rs": {"_SQLFunction"},
    "target/mysql/sql_type.rs": {"_SQLType"},
}
_PICKLE_SUFFIX = " objects cannot be pickled"


def _pickle_sites(source: str) -> Iterator[tuple[str, int, bool]]:
    strings: dict[int, str] = {}
    _rust_code(source, strings)
    code = _binding_code(source)
    classes = _classes(code, strings)
    methods = list(_method_impls(code))
    for call in re.finditer(r"\bno_pickle\s*\(", code):
        if re.search(r"\bfn\s+$", code[:call.start()]):
            continue
        impl = next(m for m in reversed(methods) if m.start() < call.start())
        end = matching_delimiter(code, impl.end() - 1)
        assert call.start() < end
        line = code.count("\n", 0, call.start()) + 1
        args = split_arguments(code, call.end() - 1)
        assert len(args) == 2
        left, right = args[1]
        value = re.sub(r"\s+", "", code[left:right])
        literals = [text for offset, text in strings.items() if left <= offset < right]
        if impl[1] == "$class":
            macros = re.finditer(r"\bmacro_rules\s*!\s*(\w+)\s*[{(\[]", code[:impl.start()])
            owner, = [m[1] for m in macros if matching_delimiter(code, m.end() - 1) >= end]
            valid = value == "concat!(stringify!($class),0)" and literals == [_PICKLE_SUFFIX]
        else:
            owner = classes[impl[1]]
            if owner in {"_SQLFunction", "_SQLType"}:
                field = "self.name.pickle_error" if owner == "_SQLFunction" else "self.pickle_error"
                builder = re.search(r"pickle_error\s*:\s*concat!\s*\(\s*\$name\s*,\s*(0)\s*\)", code)
                valid = value == field and builder is not None and strings[builder.start(1)] == _PICKLE_SUFFIX
            else:
                valid = value == "0" and literals == [owner + _PICKLE_SUFFIX]
        yield owner, line, valid


def test_pickle_source_owners(binding_sources: dict[str, str]) -> None:
    found: list[tuple[str, str]] = []
    violations: list[str] = []
    for path, source in binding_sources.items():
        if "no_pickle" in source:
            for owner, line, valid in _pickle_sites(source):
                found.append((path, owner))
                if not valid:
                    violations.append(f"{path}:{line} {owner}")
    expected = [(path, owner) for path, owners in _PICKLE_SITES.items() for owner in owners]
    assert sorted(found) == sorted(expected)
    assert not violations, "\n".join(violations)


@pytest.mark.parametrize(("declaration", "owner", "message"), [
    ("#[pyclass] struct Item;", "Item", '"Item objects cannot be pickled"'),
    ('#[pyclass(name = "_Item")] struct Item;', "_Item", '"_Item objects cannot be pickled"'),
    ("", "item_api", 'concat!(stringify!($class), " objects cannot be pickled")'),
])
def test_pickle_owner_mutations(declaration: str, owner: str, message: str) -> None:
    item = "Item" if declaration else "$class"
    source = f"{declaration} #[pymethods] impl {item} {{ fn __reduce__() {{ no_pickle(py, {message}) }} }}"
    if not declaration:
        source = f"macro_rules! item_api {{ ($class:ident) => {{ {source} }} }}"
    assert list(_pickle_sites(source)) == [(owner, 1, True)]
    assert list(_pickle_sites(source.replace(message, '"Other objects cannot be pickled"'))) == [(owner, 1, False)]


def test_pickle_rejection_uses_the_instance_class(tmp_path: Path) -> None:
    import sqlaero
    from sqlaero import retry, sqlfunc, sqlintv, sqltype
    from sqlaero.errors import SQLAeroError
    from tests._support.commands import quit_only
    from tests._support.loopback import capture
    from tests._support.wire import column, ok, packets, request, send, session_settings
    from tools.mysql_fixture import certificates

    wrong: dict[str, str] = {}

    def reject(obj: object, expected: str) -> None:
        assert type(obj).__name__ == expected
        with pytest.raises(TypeError) as caught:
            pickle.dumps(obj)
        if caught.value.args != (expected + _PICKLE_SUFFIX,):
            wrong[expected] = str(caught.value)

    columns = getattr(sqlaero, "_sqlaero")._rows_from_packets(packets([column("a")], [])).columns
    rule = retry.RetryRule(error_types=ValueError)
    policy = retry.Retry(rule)
    values: dict[str, object] = {
        "Columns": columns, "ColumnInfo": columns[0], "_ColumnsIterator": iter(columns),
        "RetryRule": rule, "Retry": policy, "_RetryIterator": iter(policy), "RetryAttempt": next(iter(policy)),
        "Compression": sqlaero.Compression(), "SSL": sqlaero.SSL(mode="DISABLED"),
        "ErrorInfo": SQLAeroError().error_info, "Vector": sqlaero.Vector.from_bytes(bytes(4)),
        "Geometry": sqlaero.Geometry.from_wkb(b"\x01\x01" + bytes(19)),
        "Column": sqlaero.Column("a"), "CustomEscape": sqlaero.CustomEscape(1, str),
        "JSON": sqlaero.JSON(1), "ABS": sqlfunc.ABS(1), "DAY": sqlintv.DAY(1), "SIGNED": sqltype.SIGNED(),
    }
    for name, value in values.items():
        reject(value, name)

    cursors = [stream + kind + "Cursor" for stream in ("", "SS")
               for kind in ("", "Dict", "Arrow", "Pandas", "Polars")]
    with capture(quit_only, quit_only) as options:
        reject(options, "ConnectOptions")
        pool = sqlaero.Pool(options)
        try:
            reject(pool, "Pool")
            reject(pool.stats(), "PoolStats")
            reject(pool.transaction(), "_PoolTransaction")
        finally:
            pool.close()
        with sqlaero.connect(options) as connection:
            reject(connection, "Connection")
            reject(connection.transaction(), "_Transaction")
            for name in cursors:
                with getattr(connection, "cursor")(getattr(sqlaero, name)) as cursor:
                    reject(cursor, name)

        async def run() -> None:
            pool = sqlaero.AsyncPool(options)
            try:
                reject(pool, "AsyncPool")
                reject(pool.transaction(), "_AsyncPoolTransaction")
            finally:
                await pool.close()
            acquisition = sqlaero.aconnect(options)
            reject(acquisition, "_AsyncAcquire")
            async with acquisition as connection:
                reject(connection, "AsyncConnection")
                reject(connection.transaction(), "_AsyncTransaction")
                for base in cursors:
                    name = "Async" + base
                    async with getattr(connection, "cursor")(getattr(sqlaero, name)) as cursor:
                        reject(cursor, name)

        asyncio.run(run())
    # The two TLS snapshot types have no public constructor.
    tls = certificates(tmp_path)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(tls / "server.pem", tls / "server-key.pem")

    def tls_peer(peer: socket.socket) -> None:
        greeting = (b"\x0a8.4.0\0\x01\0\0\0abcdefgh\0\x00\xaa\xff\x02\0\x9f\x01\x15"
                    + bytes(10) + b"ijklmnopqrst\0caching_sha2_password\0")
        send(peer, [greeting], first=0)
        assert len(request(peer, seq=1)) == 32
        with context.wrap_socket(peer, server_side=True) as secure:
            assert request(secure, seq=2)
            send(secure, [ok()], first=3)
            session_settings(secure, None)
            quit_only(secure)

    with capture(tls_peer, raw=True) as options:
        with sqlaero.connect(options.replace(ssl=sqlaero.SSL(mode="REQUIRED"))) as connection:
            info = connection.tls_info
            assert info is not None
            reject(info, "TLSInfo")
            reject(info.peer_certificates[0], "TLSCertificate")
    assert not wrong, "\n".join(f"{key}: {value}" for key, value in wrong.items())
