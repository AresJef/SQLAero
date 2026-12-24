"""Check the on-disk test tree and reconcile independent test-run evidence."""

import argparse
import ast
from collections import Counter
from collections.abc import Iterator
from dataclasses import asdict, dataclass
import hashlib
from io import StringIO
import json
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tokenize
import tomllib
from typing import Any, cast
import unittest
from xml.etree import ElementTree as ET
from zipfile import BadZipFile, ZipFile

ROOT = Path(__file__).resolve().parents[1]
if __name__ == "__main__":
    sys.path.insert(0, str(ROOT))

from tools._rust_lexer import rust_code


EXCLUDED = {
    ".git", "target", ".venv", ".local", ".runtime", ".build-cache", "__pycache__",
    "dist", "evidence", "third-party",
}
MACHINE = re.compile(r"(?<![\w./:])/Users/|/private/tmp/sqlaero-(?:mysql-\d+|d-unselected)\b")
FRAGMENT = re.compile(r"_(?:wave\d*|p\d+|expansion_a|ticket\d*|issue\d*)(?:_|$)")
DIRECTIVE = re.compile(
    r"#\s*(?:(?:type|pyright)\s*:\s*ignore\b(?!\s*\[[\w.-]+(?:\s*,\s*[\w.-]+)*\])"
    r"|pyright\s*:\s*(?:basic|off)\b)"
)
CROSS = re.compile(r"^(?:tests\.)?test_")
type Hit = tuple[int, str, str]


@dataclass(order=True, frozen=True)
class Finding:
    path: str
    line: int
    rule: str
    message: str

    def __str__(self) -> str:
        return f"{self.path}:{self.line}: [{self.rule}] {self.message}"


def symbol(node: ast.AST) -> str:
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        return f"{symbol(node.value)}.{node.attr}"
    return ""


def literal(node: ast.AST | None) -> str:
    return node.value if isinstance(node, ast.Constant) and isinstance(node.value, str) else ""


def protected(node: ast.expr, names: set[str]) -> bool:
    if isinstance(node, ast.Name):
        return node.id in names
    if isinstance(node, ast.JoinedStr):
        return any(protected(part, names) for part in node.values)
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Div):
        if any(symbol(t) == "tmp_path" for t in ast.walk(node)):
            return False
        return protected(node.left, names) or protected(node.right, names)
    if isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute) and node.func.attr == "joinpath":
        return protected(node.func.value, names) or any(protected(arg, names) for arg in node.args)
    if isinstance(node, ast.Call) and symbol(node.func) in {"Path", "pathlib.Path", "str", "os.path.join"}:
        return any(protected(arg, names) for arg in node.args)
    return bool(re.search(r"(?:^|[/\\])(?:evidence|dist)(?:[/\\]|$)", literal(node)))


def writes_protected(call: ast.Call, names: set[str]) -> bool:
    func = call.func
    kwargs = {kw.arg: kw.value for kw in call.keywords}
    if symbol(func).endswith(".add_argument") and "default" in kwargs:
        return protected(kwargs["default"], names)
    methods = {"write_bytes", "write_text", "mkdir", "touch", "open"}
    if symbol(func) != "open" and not (isinstance(func, ast.Attribute) and func.attr in methods):
        return False
    if isinstance(func, ast.Attribute) and symbol(func) not in {"io.open", "os.open"}:
        target, args = func.value, call.args
    elif call.args:
        target, args = call.args[0], call.args[1:]
    else:
        return False
    if symbol(func).split(".")[-1] == "open":
        mode = kwargs.get("mode", args[0] if args else None)
        if not set(literal(mode)).intersection("wax+"):
            return False
    return protected(target, names)


def silent_returns(body: list[ast.stmt]) -> Iterator[Hit]:
    for branch in body:
        if not isinstance(branch, ast.If):
            continue
        for statement in branch.body:
            if isinstance(statement, ast.Return):
                value = statement.value
                if value is None or isinstance(value, ast.Constant) and value.value is None:
                    yield statement.lineno, "PY-SILENT-RETURN", "untested branch -> verify or report a boundary"
                break
            if any(isinstance(item, (ast.Assert, ast.Call)) for item in ast.walk(statement)):
                break


def is_tests_directory(node: ast.expr) -> bool:
    if isinstance(node, ast.Call) and node.args:
        return is_tests_directory(node.args[0])
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Div):
        return literal(node.right) == "tests"
    if isinstance(node, ast.Attribute) and node.attr == "parent":
        return not isinstance(node.value, ast.Attribute) and "__file__" in ast.unparse(node.value)
    return literal(node).rstrip("/").split("/")[-1] == "tests"


def python_hits(path: Path, source: str) -> Iterator[Hit]:
    tests = path.parts[0] == "tests"
    module = tests and path.name.startswith("test_")
    if module and FRAGMENT.search(path.stem):
        yield 1, "PY-WAVE-FRAGMENT", "development label -> group tests by behavior"
    for token in tokenize.generate_tokens(StringIO(source).readline):
        if token.type == tokenize.COMMENT and DIRECTIVE.search(token.string):
            yield token.start[0], "PY-BARE-TYPE-IGNORE", "blanket suppression -> fix or specify error code"

    tree = ast.parse(source, filename=str(path))

    # Track simple path aliases in lexical order, without leaking local names
    # from one test into the next. Diagnostic samples are data, not paths.
    def inspect(node: ast.AST, names: set[str], sample: bool = False) -> Iterator[Hit]:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            names = names.copy()
        if isinstance(node, (ast.Assign, ast.AnnAssign)) and node.value is not None:
            targets = node.targets if isinstance(node, ast.Assign) else [node.target]
            for target in targets:
                if isinstance(target, ast.Name):
                    if protected(node.value, names):
                        names.add(target.id)
                    else:
                        names.discard(target.id)
        if isinstance(node, ast.Call):
            if writes_protected(node, names):
                yield node.lineno, "PY-EVIDENCE-DIST-WRITE", "protected output -> use a scratch directory"
            sample |= symbol(node.func) in {"re.compile", "pytest.mark.parametrize"}
        if isinstance(node, ast.Constant) and not sample and MACHINE.search(literal(node)):
            yield node.lineno, "PY-MACHINE-PATH", "local path -> derive from environment"
        for child in ast.iter_child_nodes(node):
            payload = (isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute)
                       and node.func.attr == "write_text" and child in node.args)
            yield from inspect(child, names, sample or payload or isinstance(node, ast.Assert))

    yield from inspect(tree, set())
    if not tests:
        return
    for node in ast.walk(tree):
        if module and isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name.startswith("test_"):
            if all(isinstance(s, ast.Pass) or isinstance(s, ast.Expr) and isinstance(s.value, ast.Constant)
                   for s in node.body):
                yield node.lineno, "PY-EMPTY-TEST", "empty test -> exercise behavior"
            yield from silent_returns(node.body)
        if isinstance(node, ast.ExceptHandler):
            broad = node.type is None or any(
                symbol(t) in {"Exception", "BaseException"} for t in ast.walk(node.type)
            )
            if broad and all(isinstance(s, (ast.Pass, ast.Continue)) for s in node.body):
                yield node.lineno, "PY-BROAD-SWALLOW", "swallowed exception -> narrow or propagate"
        if isinstance(node, ast.Attribute) and symbol(node) in {"pytest.mark.xfail", "pytest.xfail"}:
            yield node.lineno, "PY-XFAIL-BAN", "xfail -> assert the contract"
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            for decorator in node.decorator_list:
                if symbol(decorator) in {"pytest.mark.skip", "pytest.mark.skipif"}:
                    yield decorator.lineno, "PY-UNREASONED-SKIP", "bare skip -> provide reason"
        if module and isinstance(node, (ast.Import, ast.ImportFrom)):
            imports = [a.name for a in node.names]
            if isinstance(node, ast.ImportFrom) and node.module and node.module != "tests":
                imports = [node.module]
            if any(CROSS.match(name) for name in imports):
                yield node.lineno, "PY-CROSS-TEST-IMPORT", "test dependency -> extract shared support"
        if not isinstance(node, ast.Call):
            continue
        name = symbol(node.func)
        if name in {"pytest.skip", "pytest.mark.skip", "pytest.mark.skipif", "skipif"}:
            reason = next((kw.value for kw in node.keywords if kw.arg == "reason"), None)
            if reason is None and node.args and not name.endswith("skipif"):
                reason = node.args[0]
            if (reason is None or isinstance(reason, ast.Constant) and not literal(reason).strip()
                    or "pre-API" in literal(reason) or any(symbol(t) == "MISSING_API" for t in ast.walk(node))):
                yield node.lineno, "PY-UNREASONED-SKIP", "missing or retired reason -> document prerequisite"
        if module and node.args:
            if name in {"importlib.import_module", "import_module"} and CROSS.match(literal(node.args[0])):
                yield node.lineno, "PY-CROSS-TEST-IMPORT", "dynamic test import -> extract shared support"
            if name == "sys.path.insert" and is_tests_directory(node.args[-1]):
                yield node.lineno, "PY-CROSS-TEST-IMPORT", "tests on sys.path -> import shared support"


RUST_FN = re.compile(
    r"(?P<attrs>(?:#\s*\[[^\]]*\]\s*)+)(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?"
    r"fn\s+(?P<name>\w+)\s*\([^;{]*\{"
)
TEST_ATTR = re.compile(r"#\s*\[\s*(?:tokio\s*::\s*)?test\b")
IGNORE = re.compile(r"#\s*\[\s*ignore\b[^\]]*\]")
REEXEC = re.compile(r"Command\s*::\s*new\s*\([^;]*?\bcurrent_exe\s*\(")
WRITE = re.compile(r"\b(?:fs::(?:write|create_dir_all)|File::create|OpenOptions::new)\s*\([^;]*")
LET = re.compile(r"\blet\s+(?:mut\s+)?(\w+)\s*=\s*[^;]+;")
ASSERTION = re.compile(r"\bassert(?:_eq)?\s*!\s*\([^;]+")


def rust_hits(source: str, docs: str | None) -> Iterator[Hit]:
    strings: dict[int, str] = {}
    code = rust_code(source, strings)
    stack: list[int] = []
    ends: dict[int, int] = {}
    for brace in re.finditer(r"[{}]", code):
        if brace.group() == "{":
            stack.append(brace.start())
        elif stack:
            ends[stack.pop()] = brace.start()

    def line(offset: int) -> int:
        return 1 + code.count("\n", 0, offset)

    def literals(start: int, end: int) -> list[str]:
        return [value for pos, value in strings.items() if start <= pos < end]

    groups: dict[int, list[tuple[str, int]]] = {}
    for fn in RUST_FN.finditer(code):
        name = fn["name"]
        start = fn.end()
        end = ends.get(start - 1, len(code))
        body = code[start:end]
        for ignore in IGNORE.finditer(code, fn.start(), start):
            reasons = literals(ignore.start(), ignore.end())
            if (not reasons or not reasons[0].strip() or "C's" in reasons[0]
                    or docs is not None and not re.search(rf"\b{re.escape(name)}\b", docs)):
                yield line(ignore.start()), "RS-IGNORE-REASON", f"{name} -> give reason and list in testing guide"
        if TEST_ATTR.search(fn["attrs"]):
            if re.fullmatch(r"\s*(?:assert\s*!\s*\(\s*true\s*,?\s*\)\s*;?\s*)?", body):
                yield line(fn.start("name")), "RS-EMPTY-TEST", "empty test -> exercise behavior"
            if re.match(r"[abc]_", name):
                parent = max((pos for pos, close in ends.items() if pos < start - 1 < close), default=-1)
                groups.setdefault(parent, []).append((name, line(fn.start("name"))))
        for command in REEXEC.finditer(code, start, end):
            stop = code.find(";", command.start(), end)
            if "--exact" not in literals(command.start(), end if stop == -1 else stop):
                continue
            # Ignore status-only assertions, diagnostic strings and comments.
            stdout = code.find("stdout", command.start(), end)
            verified = False
            if stdout >= 0:
                for assertion in ASSERTION.finditer(code, command.start(), end):
                    if assertion.end() <= stdout:
                        continue
                    values = literals(assertion.start(), assertion.end())
                    if ("1 passed" in values and ".contains" in assertion.group()
                            or re.search(r"\bpassed\s*(?:>|!=)\s*0\b", assertion.group())):
                        verified = True
                        break
            if not verified:
                yield line(command.start()), "RS-REEXEC-ZERO", "exact re-exec -> check stdout for one pass"
        if "evidence" in source[start:end]:
            aliases: set[str] = set()
            for statement in LET.finditer(code, start, end):
                if any("evidence" in Path(v).parts for v in literals(statement.start(), statement.end())):
                    aliases.add(statement[1])
            for write in WRITE.finditer(code, start, end):
                # fs::write's second argument is payload, not the destination.
                target = write.group().split(",", 1)[0]
                values = literals(write.start(), write.start() + len(target))
                if (any("evidence" in Path(v).parts for v in values)
                        or aliases.intersection(re.findall(r"\b\w+\b", target))):
                    yield line(write.start()), "RS-EVIDENCE-WRITE", "protected output -> use scratch path"
    for group in groups.values():
        if len({name[0] for name, _ in group}) > 1:
            for name, number in group:
                yield number, "RS-ALPHABETICAL-ORDER", f"{name} -> isolate order-dependent tests"


def doc_hits(root: Path, docs: str | None) -> Iterator[Finding]:
    config = root / "pyproject.toml"
    options = tomllib.loads(config.read_text(encoding="utf-8")) if config.exists() else {}
    args = options.get("tool", {}).get("pytest", {}).get("ini_options", {}).get("addopts", "")
    if "--strict-markers" not in (shlex.split(args) if isinstance(args, str) else args):
        lines = config.read_text(encoding="utf-8").splitlines() if config.exists() else []
        section = next((n for n, line in enumerate(lines, 1) if line.strip() == "[tool.pytest.ini_options]"), 1)
        yield Finding("pyproject.toml", section, "DOC-SINGLE-SOURCE", "pytest -> enable --strict-markers")
    if not docs or not re.search(r"\btest-craft v1\.0\.0\b", "\n".join(docs.splitlines()[:10])):
        yield Finding("docs/testing.md", 1, "DOC-SINGLE-SOURCE", "testing guide -> add test-craft v1.0.0 header")
    if docs is not None:
        for number, text in enumerate(docs.splitlines(), 1):
            if MACHINE.search(text):
                yield Finding("docs/testing.md", number, "PY-MACHINE-PATH", "local path -> use portable path")
    path = "tests/test_architecture_purity.py"
    tree = ast.parse((root / path).read_text(encoding="utf-8") if (root / path).exists() else "")
    active = next((s for s in tree.body if isinstance(s, ast.Assign)
                   and any(symbol(t) == "ACTIVE_DOCS" for t in s.targets)), None)
    if not active or not any(literal(t) == "docs/testing.md" for t in ast.walk(active.value)):
        yield Finding(path, active.lineno if active else 1, "DOC-SINGLE-SOURCE", "ACTIVE_DOCS -> add docs/testing.md")


def check(root: Path) -> list[Finding]:
    guide = root / "docs/testing.md"
    docs = guide.read_text(encoding="utf-8") if guide.is_file() else None
    findings = list(doc_hits(root, docs))
    for directory, children, files in root.walk():
        children[:] = [name for name in children if name not in EXCLUDED]
        for name in files:
            path = directory / name
            relative = path.relative_to(root)
            if path.is_symlink():
                continue
            if path.suffix == ".rs":
                hits = rust_hits(path.read_text(encoding="utf-8"), docs)
            elif path.suffix == ".py" and relative.parts[0] in {"tools", "tests"}:
                hits = python_hits(relative, path.read_text(encoding="utf-8"))
            else:
                continue
            findings.extend(Finding(relative.as_posix(), *hit) for hit in hits)
    return sorted(findings)


SUMMARY = re.compile(
    r"test result: ok\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; "
    r"(\d+) filtered out(?:; finished in .+)?\s*"
)
RUNNING = re.compile(r"Running (.+)|Doc-tests (.+)")


def verify_cargo(log: str, required: list[str], minimum: int) -> dict[str, Any]:
    targets: list[dict[str, Any]] = []
    target: str | None = None
    running: int | None = None
    omissions: set[str] = set()
    for raw in log.splitlines():
        line = raw.strip()
        if header := RUNNING.fullmatch(line):
            if target is not None or running is not None or omissions:
                raise ValueError("incomplete target before " + line)
            label = header[1] or header[2]
            binary = label.rsplit(" (", 1)[-1].rstrip(")").replace("\\", "/").split("/")[-1]
            target = re.sub(r"-[0-9a-f]{8,}$", "", binary.removesuffix(".exe"))
            if header[2]:
                target = "doctest:" + target
        elif count := re.fullmatch(r"running (\d+) tests?", line):
            if running is not None:
                raise ValueError("missing test summary")
            running = int(count[1])
        elif "SQLAERO_RUST_NA:" in line:
            marker = re.search(r"SQLAERO_RUST_NA:([\w.-]+(?:::[\w.-]+)*):\s*\S", line)
            if not marker or marker[1] in omissions or line.count("SQLAERO_RUST_NA:") != 1:
                raise ValueError("invalid or duplicate NA marker")
            omissions.add(marker[1])
        elif line.startswith("test result"):
            match = SUMMARY.fullmatch(line)
            if not match:
                raise ValueError("missing or failed libtest summary: " + line)
            passed, failed, ignored, measured, _ = map(int, match.groups())
            if failed or len(omissions) > passed or (
                running is not None and running != passed + failed + ignored + measured
            ):
                raise ValueError("inconsistent libtest counts")
            targets.append(dict(target=target or "binary", raw_passed=passed, na_deducted=len(omissions),
                                effective_passed=passed - len(omissions), ignored_only=bool(ignored and not passed)))
            target = running = None
            omissions.clear()
        elif re.search(r"(?:^|\s)--(?:list|no-run)\b|^Executable |^\d+ tests?, \d+ benchmarks?$", line):
            raise ValueError("listing/build is not a test run")
    if target is not None or running is not None or omissions or not targets:
        raise ValueError("missing or truncated libtest summary")
    for name in required:
        selected = [row for row in targets if row["target"] == name]
        if not selected or any(row["effective_passed"] <= 0 for row in selected):
            raise ValueError("no effective passes for " + name)
    totals = {key: sum(row[key] for row in targets) for key in ("raw_passed", "na_deducted", "effective_passed")}
    if totals["effective_passed"] < max(1, minimum):
        raise ValueError(f"insufficient effective Rust passes: {totals}")
    return dict(targets=targets, **totals)


type Skip = tuple[str, str, str]


def allowed_skips(path: Path) -> set[Skip]:
    records: object = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(records, list):
        raise ValueError("expected a list of skip triples")
    result: set[Skip] = set()
    for row in cast(list[object], records):
        if isinstance(row, dict):
            fields = cast(dict[str, object], row)
            row = [fields.get(field) for field in ("classname", "name", "message")]
        if not isinstance(row, list):
            raise ValueError("invalid skip record")
        values = cast(list[object], row)
        if len(values) != 3 or not all(isinstance(v, str) for v in values):
            raise ValueError("invalid skip triple")
        result.add(cast(Skip, tuple(values)))
    return result


def verify_junit(path: Path, reasons: list[str], allowed: set[Skip] | None,
                 minimum: int, ratio: float) -> dict[str, int]:
    root = ET.parse(path).getroot()
    if root.tag not in {"testsuites", "testsuite"} or not 0 <= ratio <= 1:
        raise ValueError("invalid JUnit root or boundary ratio")
    seen: set[tuple[str, str]] = set()

    def visit(suite: ET.Element) -> Counter[str]:
        counts: Counter[str] = Counter()
        for case in suite:
            if case.tag in {"testsuite", "testsuites"}:
                counts.update(visit(case))
            elif case.tag == "testcase" and suite.tag == "testsuite":
                key = (case.get("classname", ""), case.get("name", ""))
                if key in seen:
                    raise ValueError(f"duplicate testcase {key}")
                seen.add(key)
                counts["tests"] += 1
                for child in case.iter():
                    failed = child.tag in {"failure", "error", "xfail", "xpass", "xpassed"}
                    for attr, value in child.attrib.items():
                        if attr.lower() in {"xfail", "xpass", "xpassed", "wasxfail"}:
                            failed = True
                        if attr in {"classname", "name"} and child.tag == "testcase":
                            continue
                        if re.search(r"\bx(?:fail(?:ed)?|pass(?:ed)?)\b", value, re.I):
                            failed = True
                    if failed:
                        raise ValueError(f"failed or expected failure {key}")
                skips = case.findall(".//skipped")
                if skips:
                    message = skips[0].get("message", "")
                    authorized = (*key, message) in allowed if allowed is not None else message in reasons
                    if len(skips) != 1 or not authorized:
                        raise ValueError(f"unauthorized skip {key}: {message}")
                    counts["skipped"] += 1
                elif case.find(".//property[@name='verification_boundary']") is not None:
                    counts["boundary_only"] += 1
        fields = ("tests", "failures", "errors", "skipped")
        if suite.tag == "testsuite" or any(field in suite.attrib for field in fields):
            for field in fields:
                value = suite.get(field, "")
                if not value.isdecimal() or int(value) != counts[field]:
                    raise ValueError("inconsistent JUnit " + field)
        return counts

    counts = visit(root)
    passed = counts["tests"] - counts["skipped"]
    boundary = counts["boundary_only"]
    if counts["tests"] != len(root.findall(".//testcase")) or passed - boundary < max(1, minimum):
        raise ValueError("missing or insufficient effective Python passes")
    if boundary > ratio * passed:
        raise ValueError("verification boundary ratio exceeded")
    return dict(tests=counts["tests"], skipped=counts["skipped"], actual_passed=passed,
                boundary_only=boundary, effective_passed=passed - boundary)


PROBE = """
import sys
startup = sys._is_gil_enabled()
import sqlaero
import sqlaero._sqlaero as native
loaded = sys._is_gil_enabled()
result = native.json_dumps([1, 2])
computed = sys._is_gil_enabled()
import json, sysconfig, hashlib, pathlib, importlib.machinery
path = pathlib.Path(native.__file__).resolve()
if result != b'[1,2]' or not isinstance(native.__loader__, importlib.machinery.ExtensionFileLoader):
    raise ValueError("native computation or loader mismatch")
print(json.dumps(dict(gil=[startup, loaded, computed], version=sys.version,
                      soabi=sysconfig.get_config_var("SOABI"), extension=str(path),
                      sha256=hashlib.sha256(path.read_bytes()).hexdigest())))
"""


def verify_nogil(report: dict[str, Any], wheel: Path | None, site: bool) -> dict[str, Any]:
    states = report["gil"]
    if len(states) != 3 or any(state is not False for state in states):
        raise ValueError(f"GIL enabled: {states}")
    path = Path(report["extension"])
    if not path.is_absolute() or path.parent.name != "sqlaero" or path.parent.parent.name == "python":
        raise ValueError("invalid or source-tree extension")
    if site and path.parent.parent.name != "site-packages":
        raise ValueError("expected site-packages")
    version = re.match(r"3\.(14|15)\.", report["version"])
    if (not version or not re.match(rf"(?:cpython-|cp)3{version[1]}t(?:-|_)", report["soabi"])
            or not path.name.startswith("_sqlaero." + report["soabi"] + ".")
            or path.suffix not in {".so", ".pyd"}):
        raise ValueError("unexpected interpreter or extension ABI")
    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    if digest != report["sha256"]:
        raise ValueError("extension changed during probe")
    if wheel:
        with ZipFile(wheel) as archive:
            member = "sqlaero/" + path.name
            if archive.namelist().count(member) != 1 or hashlib.sha256(archive.read(member)).hexdigest() != digest:
                raise ValueError("wheel extension mismatch")
    return report


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    commands.add_parser("self-test")
    scan = commands.add_parser("check")
    scan.add_argument("--root", type=Path, default=ROOT)
    cargo = commands.add_parser("verify-cargo")
    inputs = cargo.add_mutually_exclusive_group(required=True)
    inputs.add_argument("--input", type=Path)
    inputs.add_argument("--cmd", nargs=argparse.REMAINDER, help="last option, followed by the runner argv")
    cargo.add_argument("--require-target", action="append", default=[])
    junit = commands.add_parser("verify-junit")
    junit.add_argument("--xml", type=Path, required=True)
    junit.add_argument("--allow-skip-reason", action="append", default=[])
    junit.add_argument("--allow-skips-json", type=Path, help="list of [classname, name, message] triples")
    junit.add_argument("--max-boundary-ratio", type=float, default=1.0)
    nogil = commands.add_parser("verify-nogil")
    nogil.add_argument("--python", required=True)
    nogil.add_argument("--wheel", type=Path)
    nogil.add_argument("--expect-site-packages", action="store_true")
    for sub in (cargo, junit):
        sub.add_argument("--runner-exit", type=int, default=0)
        sub.add_argument("--min-passed", type=int, default=1)
    for sub in (scan, cargo, junit, nogil):
        sub.add_argument("--json", action="store_true")
    if argv and argv[0] in {"--self-test", "--verify-cargo", "--verify-junit", "--verify-nogil"}:
        argv[0] = argv[0][2:]
    args = parser.parse_args(argv)
    try:
        if args.action == "self-test":
            suite = unittest.defaultTestLoader.discover(str(ROOT / "tests"), pattern="test_test_hygiene.py")
            if suite.countTestCases() == 0:
                raise ValueError("self-tests missing")
            result = unittest.TextTestRunner().run(suite)
            return int(not result.wasSuccessful() or bool(result.skipped or result.expectedFailures))
        if args.action == "check":
            findings = check(args.root)
            if args.json:
                print(json.dumps([asdict(hit) for hit in findings], ensure_ascii=False))
            else:
                for hit in findings:
                    print(hit)
            return int(bool(findings))
        if getattr(args, "runner_exit", 0):
            raise ValueError("nonzero runner exit")
        if args.action == "verify-cargo":
            if args.input:
                log = args.input.read_text(encoding="utf-8")
            else:
                if not args.cmd or {"--no-run", "--list"}.intersection(args.cmd):
                    raise ValueError("expected an executable test command")
                runner = subprocess.run(args.cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
                log = runner.stdout
                print(log, file=sys.stderr, end="")
                runner.check_returncode()
            report = verify_cargo(log, args.require_target, args.min_passed)
        elif args.action == "verify-junit":
            allowed = allowed_skips(args.allow_skips_json) if args.allow_skips_json else None
            report = verify_junit(args.xml, args.allow_skip_reason, allowed, args.min_passed, args.max_boundary_ratio)
        else:
            result = subprocess.run([args.python, "-I", "-B", "-c", PROBE], stdout=subprocess.PIPE,
                                    text=True, check=True)
            report = verify_nogil(json.loads(result.stdout), args.wheel, args.expect_site_packages)
        print(json.dumps(report, indent=None if args.json else 2))
        return 0
    except (OSError, ValueError, SyntaxError, tokenize.TokenError, ET.ParseError, BadZipFile,
            subprocess.CalledProcessError, KeyError, TypeError) as error:
        print(json.dumps({"error": str(error)}) if getattr(args, "json", False) else str(error), file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
