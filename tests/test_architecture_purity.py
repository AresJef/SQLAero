"""Guard the direction and ownership of SQLAero's transcode layers."""

from collections.abc import Iterator
from html import unescape
from io import BytesIO
from pathlib import Path, PurePath, PureWindowsPath
import re
import tokenize
from urllib.parse import unquote

import pytest

from tools._rust_lexer import rust_code as _rust_code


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
MODES_GUARD = re.compile(
    r"\bfn\s+modes\s*\((?:(?!\bfn\b)[\s\S])*?\bif\s*"
    r"(?P<condition>!\s*value\s*\.\s*is_exact_instance_of\s*::\s*<\s*PyList\s*>\s*\(\s*\)"
    r"\s*&&\s*!\s*value\s*\.\s*is_exact_instance_of\s*::\s*<\s*PyTuple\s*>\s*\(\s*\))\s*\{"
)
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
    modes_path: Path | None = None,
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
            guard = MODES_GUARD.search(code) if path == modes_path else None
            for match in pattern.finditer(code if code_only else source):
                start = match.start("token") if match.groupdict().get("token") else match.start()
                if guard and guard.start("condition") <= start < guard.end("condition"):
                    continue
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


def test_modes_guard_only_admits_the_paired_option_check(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setitem(globals(), "ROOT", tmp_path)
    path = tmp_path / "call.rs"
    guard = (
        "if !value.is_exact_instance_of::<PyList>() /* option */ &&\n"
        "    !value.is_exact_instance_of::<PyTuple>() { return; }"
    )
    path.write_text("fn modes() {" + guard + "}", encoding="utf-8")
    _reject([path], BINDING_ACCESS, code_only=True, modes_path=path)
    for source in ("fn bind() {" + guard + "}", "fn modes() {" + guard + " value.as_slice(); }"):
        path.write_text(source, encoding="utf-8")
        with pytest.raises(AssertionError, match=r"call\.rs:"):
            _reject([path], BINDING_ACCESS, code_only=True, modes_path=path)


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
        # CALL validates the separate parameter_modes option as an exact
        # list or tuple. Its parameter values still go through shared input.
        modes_path=binding / "call.rs",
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
