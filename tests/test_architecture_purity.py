"""Guard the direction and ownership of SQLAero's transcode layers."""

from pathlib import Path
import re
from urllib.parse import unquote

import pytest


ROOT = Path(__file__).resolve().parent.parent
CRATES = ROOT / "crates"
PYTHON = CRATES / "sqlaero-python/src"
CORE = CRATES / "sqlaero-core/src"
SPEC = ROOT / "docs/共享转码与Escape核心开发规范.md"
DISCUSSION = ROOT / "docs/后续功能扩展讨论稿-20261111.md"
SHIM = PYTHON / "input/cpython_shim.c"

RUST_NON_CODE = re.compile(
    r'//[^\n]*|/\*|\b(?:br|cr|r)(?P<hashes>\#*)"'
    r"""|"(?:[^"\\]|\\[\s\S])*"|(?:\bb)?'(?:[^'\\\n]|\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|[^\n]))'"""
)
BLOCK_BOUNDARY = re.compile(r"/\*|\*/")
TARGET_IDENTIFIER = re.compile(r"\b\w*(?:mysql|json)\w*\b", re.IGNORECASE)
SOURCE_LINK = re.compile(
    r"<(?P<angle>\.\./crates/[^>#\n]+)(?:#[^>\n]*)?>"
    r"|(?:\]\(\s*|^[ \t]{0,3}\[[^\]\n]+\]:[ \t]*)"
    r"(?P<bare>\.\./crates/[^\s)#>]+)",
    re.MULTILINE,
)


def _rust_code(source: str) -> str:
    """Mask comments and literals while preserving source offsets."""
    parts: list[str] = []
    offset = 0
    while (token := RUST_NON_CODE.search(source, offset)) is not None:
        end = token.end()
        if token.group() == "/*":
            depth = 1
            for boundary in BLOCK_BOUNDARY.finditer(source, end):
                depth += 1 if boundary.group() == "/*" else -1
                if depth == 0:
                    end = boundary.end()
                    break
            else:
                end = len(source)
        elif (hashes := token.group("hashes")) is not None:
            closing = '"' + hashes
            close_at = source.find(closing, end)
            end = len(source) if close_at == -1 else close_at + len(closing)
        parts.append(source[offset:token.start()])
        parts.append(re.sub(r"[^\n]", " ", source[token.start():end]))
        offset = end
    parts.append(source[offset:])
    return "".join(parts)


def _site(path: Path, source: str, offset: int, hit: str) -> str:
    line = source.count("\n", 0, offset) + 1
    return f"{path.relative_to(ROOT)}:{line}: {hit}"


def _reject(paths: list[Path], pattern: re.Pattern[str], *, code_only: bool = False) -> None:
    violations: list[str] = []
    for path in sorted(paths):
        assert path.is_file(), _site(path, "", 0, "required file missing")
        source = path.read_text(encoding="utf-8")
        view = _rust_code(source) if code_only else source
        for match in pattern.finditer(view):
            violations.append(_site(path, source, match.start(), match.group()))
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


def test_transcode_has_no_target_coupling() -> None:
    files = list((CRATES / "sqlaero-transcode/src").rglob("*.rs"))
    _reject(files, re.compile(
        r"CalendarComponents|scan_mysql_text|scan_json_text|TextIdentity|"
        r"pyo3|PyAny|PyResult|sqlaero_core|sqlaero_python"
    ))
    _reject(files, TARGET_IDENTIFIER, code_only=True)


def test_input_only_reads_sources() -> None:
    files = [PYTHON / "input.rs", *(PYTHON / "input").rglob("*.rs")]
    _reject(files, re.compile(
        r"sqlaero_core|\b(?:target|output)\s*::|\bcrate\s*::\s*(?:target|output)\b|"
        r"RefCell|PyDict_Next|during escape|CustomEscape|SQLFunction|SQLInterval|"
        r"Py_3_1[0-9]|PY_VERSION_HEX"
    ))
    _reject([PYTHON / "input/numpy/array.rs"], re.compile(r"Py_GIL_DISABLED"))
    assert SHIM.is_file(), _site(SHIM, "", 0, "required C shim missing")
    obsolete = SHIM.with_name("long_export.c")
    assert not obsolete.exists(), _site(obsolete, "", 0, obsolete.name)
    _reject([*CRATES.rglob("*.rs"), *(p for p in CRATES.rglob("*.c") if p != SHIM)],
            re.compile(r"PyDict_Next"))


def test_results_and_output_do_not_import_input() -> None:
    files = [
        PYTHON / name for name in
        ("output.rs", "reader.rs", "call_output.rs", "metadata.rs", "errors/diagnostics.rs")
    ]
    files.extend((PYTHON / "reader").rglob("*.rs"))
    _reject(files, re.compile(r"\binput\s*::|\b(?:crate|super)\s*::\s*input\b"))


WRITER_FFI = r"\bunsafe\b|\bpyo3\s*::\s*ffi\b|Py_GIL_DISABLED|with_critical_section"


def test_json_writer_has_no_ffi_or_mysql_coupling() -> None:
    files = [PYTHON / "target/json.rs", *(PYTHON / "target/json").rglob("*.rs")]
    _reject(files, re.compile(
        WRITER_FFI + r"|\btarget\s*::\s*mysql\b|\binput\s*::\s*numpy\b|"
        r"\bsqlaero_core\s*::\s*(?:bind|error|charset|protocol|result|session|transport)\b"
    ))


def test_mysql_writer_leaves_ffi_and_container_access_to_input() -> None:
    files = [PYTHON / "target/mysql.rs", *(PYTHON / "target/mysql").rglob("*.rs")]
    _reject(files, re.compile(WRITER_FFI))
    _reject([PYTHON / "target/mysql/binding.rs"], re.compile(
        r"\bis_exact_instance_of\s*::\s*<[^;]*?\bPy(?:List|Tuple)\s*>|\.\s*as_slice\s*\(\s*\)"
    ))


def test_core_json_and_charset_are_decoupled() -> None:
    _reject([CORE / "json.rs", *(CORE / "json").rglob("*.rs")], re.compile(r"\bcrate\s*::"))
    _reject(list((CORE / "charset").rglob("*.rs")),
            re.compile(r"\bbind\s*::|\bcrate\s*::\s*bind\b"))


def test_development_docs_use_current_source_paths() -> None:
    _reject([ROOT / "AGENTS.md", SPEC], re.compile(r"long_export\.c"))
    _reject([SPEC], re.compile(r"共享转码核心与JSON输入讨论稿-20261111\.md"))
    violations: list[str] = []
    for path in (SPEC, DISCUSSION):
        source = path.read_text(encoding="utf-8")
        for match in SOURCE_LINK.finditer(source):
            group = "angle" if match.group("angle") is not None else "bare"
            target = match.group(group)
            resolved = (path.parent / unquote(target)).resolve()
            if not resolved.is_relative_to(CRATES) or not resolved.is_file():
                violations.append(_site(path, source, match.start(group), target))
    assert not violations, "\n".join(violations)
