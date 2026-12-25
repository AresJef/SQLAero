"""Standard-library calibration suite shared by pytest and the isolated CLI."""

import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import tomllib
from typing import Any
import unittest
from zipfile import ZipFile

from tools import test_hygiene as hygiene


class HygieneTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.put("pyproject.toml", '[tool.pytest.ini_options]\naddopts = "--strict-markers"')
        self.put("docs/testing.md", "# test-craft v1.0.0\nmanaged_test")
        self.put("tests/test_architecture_purity.py", 'ACTIVE_DOCS = (ROOT / "docs/testing.md",)')

    def put(self, name: str, text: str) -> Path:
        path = self.root / name
        path.parent.mkdir(exist_ok=True, parents=True)
        path.write_text(text, encoding="utf-8")
        return path

    def cli(self, *args: str, status: int = 0) -> str:
        result = subprocess.run(
            [sys.executable, "-O", "-I", "-S", "-B", hygiene.__file__, *args],
            capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(result.returncode, status, (args, result.stdout, result.stderr))
        return result.stdout

    def expect_hit(self, name: str, source: str, line: int, rule: str) -> None:
        path = self.put(name, "\n" + source)
        hits = hygiene.check(self.root)
        self.assertEqual([(h.path, h.line, h.rule) for h in hits], [(name, line, rule)], source)
        path.unlink()

    def test_untracked_and_document_contracts(self) -> None:
        args = ("check", "--root", str(self.root), "--json")
        for name in hygiene.EXCLUDED:
            self.put(f"{name}/bad.rs", "#[test] fn empty() {}")
        self.put("crates/src/__pycache__/bad.rs", "#[test] fn empty() {}")
        self.assertEqual(json.loads(self.cli(*args)), [])
        nested = "crates/sqlaero-python/src/target/mysql/binding/new_tests.rs"
        probe = self.put(nested, "#[test] #[ignore] fn empty() {}")
        findings = json.loads(self.cli(*args, status=1))
        self.assertEqual([(h["path"], h["line"], h["rule"]) for h in findings],
                         [(nested, 1, "RS-EMPTY-TEST"), (nested, 1, "RS-IGNORE-REASON")])
        probe.unlink()
        self.put("tests/test_new.py", "\ndef test_new(): ...\n")
        hits = json.loads(self.cli(*args, status=1))
        self.assertEqual([(h["path"], h["line"], h["rule"]) for h in hits],
                         [("tests/test_new.py", 2, "PY-EMPTY-TEST")])
        self.put("tests/test_architecture_purity.py", '# ACTIVE_DOCS = ("docs/testing.md",)')
        self.put("pyproject.toml", "# --strict-markers")
        self.put("docs/testing.md", "old")
        self.assertEqual([(h.path, h.line) for h in hygiene.check(self.root) if h.rule == "DOC-SINGLE-SOURCE"],
                         [("docs/testing.md", 1), ("pyproject.toml", 1), ("tests/test_architecture_purity.py", 1)])

    def test_python_violations(self) -> None:
        examples = {
            "PY-EMPTY-TEST": ["def test_a(): pass", "async def test_a(): 'doc'; ...; 42"],
            "PY-BROAD-SWALLOW": ["try: work()\nexcept: pass", "try: work()\nexcept Exception: pass",
                                 "try: work()\nexcept BaseException: continue"],
            "PY-UNREASONED-SKIP": ["pytest.skip()", "pytest.mark.skip('  ')", "pytest.mark.skipif(bad)",
                                   "skipif(MISSING_API, reason='retired')", "pytest.skip('pre-API build')"],
            "PY-SILENT-RETURN": ["def test_bad():\n    if missing: return"],
            "PY-XFAIL-BAN": ["pytest.xfail('broken')", "pytest.mark.xfail()"],
            "PY-BARE-TYPE-IGNORE": ["# type: ignore", "# pyright: ignore", "# pyright: basic",
                                    "# pyright: off", "# type: ignore[]", "# type: ignore[x] # pyright: ignore"],
            "PY-CROSS-TEST-IMPORT": [
                "subprocess.run([sys.executable, '-c', 'from tests.test_other import f'])",
                "subprocess.Popen(args=('python', '-c', 'import tests.test_other as mod'))",
                "subprocess.run([sys.executable, '-B', '-'], input='import tests.test_other', text=True)",
                "import subprocess as sp; sp.run(args=('python3.13', '-X', 'dev', '-cimport tests.test_other'))",
                "from subprocess import run as go; go(args=['python', '-'], input='from tests.test_other import f')",
                "import test_other", "from test_other import f", "from tests import test_other",
                "importlib.import_module('tests.test_other')", "import_module('test_other')",
                "sys.path.insert(0, str(Path(__file__).parent))", "sys.path.insert(0, 'tests')",
            ],
            "PY-EVIDENCE-DIST-WRITE": [
                "Path('evidence/file').write_text('x')", "open('dist/file', 'wb')",
                "parser.add_argument('--output', default=ROOT / 'dist')",
            ],
            "PY-MACHINE-PATH": ["root = '" + prefix + "'" for prefix in (
                "/" + "Users/name", "/private/tmp/" + "sqlaero-mysql-501", "/private/tmp/" + "sqlaero-d-unselected",
            )],
        }
        for rule, cases in examples.items():
            for source in cases:
                self.expect_hit("tests/test_probe.py", source, source.count("\n") + 2, rule)
        for suffix in ("wave2", "p6_more", "expansion_a", "ticket123", "issue45"):
            self.expect_hit(f"tests/test_probe_{suffix}.py", "", 1, "PY-WAVE-FRAGMENT")
        self.expect_hit("tools/check.py", "# pyright: off", 2, "PY-BARE-TYPE-IGNORE")
        self.expect_hit("tools/check.py", "output = ROOT / 'dist'\noutput.mkdir()", 3, "PY-EVIDENCE-DIST-WRITE")

    def test_collection_and_imports(self) -> None:
        path = "tests/gate_test.py"
        self.expect_hit(path, "def test_empty(): pass", 2, "PY-EMPTY-TEST")
        self.expect_hit(path, "def test_empty(): assert True", 2, "PY-EMPTY-TEST")
        self.expect_hit(path, "def test_empty(): return", 2, "PY-SILENT-RETURN")
        self.expect_hit(path, "def test_log():\n    if bad: print('missing'); return", 3, "PY-SILENT-RETURN")
        self.expect_hit(path, "def test_nested():\n    if a:\n        if b: return", 4, "PY-SILENT-RETURN")
        self.expect_hit(path, "def test_fail():\n    try: assert False\n    except Exception: return",
                        4, "PY-BROAD-SWALLOW")
        for imported, use in (("mark", "mark.xfail"), ("mark as m", "m.xfail"),
                              ("xfail as fail", "fail"), ("xfail", "xfail")):
            self.expect_hit(path, f"from pytest import {imported}\n{use}('known')", 3, "PY-XFAIL-BAN")
        for imported, use in (("skip", "skip"), ("skipif as omit", "omit"), ("mark as m", "m.skipif")):
            self.expect_hit(path, f"from pytest import {imported}\n{use}()", 3, "PY-UNREASONED-SKIP")

    def test_preconditions_do_not_verify_return_branches(self) -> None:
        path = "tests/test_regress.py"
        self.put(path, """import importlib.util, os, shutil
from pathlib import Path

def test_env():
    live = os.getenv("SQLAERO_NATIVE_MYSQL")
    if not live:
        return
    assert False

def test_spec():
    spec = importlib.util.find_spec("nonexistent_pkg_xyz")
    if spec is None:
        return
    assert False

def test_tool():
    tool = shutil.which("nonexistent_tool_xyz")
    if not tool:
        print("missing tool")
        return
    assert False

def test_fixture():
    p = Path("/nonexistent/fixture")
    if not p.exists():
        return
    assert False
""")
        hits = json.loads(self.cli("check", "--root", str(self.root), "--json", status=1))
        self.assertEqual([(h["path"], h["line"], h["rule"]) for h in hits],
                         [(path, line, "PY-SILENT-RETURN") for line in (7, 13, 20, 26)])
        self.expect_hit(path, """def test_alternatives():
    value = probe()
    if value:
        assert valid(value)
    elif value is None:
        logging.warning("missing")
        return
    else:
        record_property("verification_boundary", "unsupported")
        return""", 8, "PY-SILENT-RETURN")
        self.expect_hit(path, "def test_else():\n    obj = Fixture()\n    if obj: check(obj)\n    else: return",
                        5, "PY-SILENT-RETURN")

    def test_write_intent(self) -> None:
        path = "tools/paths.py"
        self.expect_hit(path, "open(file='dist/file', mode='w')", 2, "PY-EVIDENCE-DIST-WRITE")
        for flag in ("O_WRONLY", "O_RDWR", "O_CREAT", "O_TRUNC", "O_APPEND"):
            self.expect_hit(path, f"os.open('evidence/file', flags=os.O_RDONLY | os.{flag})",
                            2, "PY-EVIDENCE-DIST-WRITE")
        self.put(path, "parser.add_argument('--input', type=Path, default=Path('evidence/ref.json'))\n"
                       "os.open('dist/ref', os.O_RDONLY)\nopen(file='evidence/data', mode='r')")
        self.assertEqual(hygiene.check(self.root), [])

    def test_python_controls(self) -> None:
        branches = [
            "assert result", "with pytest.raises(Error):\n            run()",
            "subprocess.run(['sudo', '-u', 'nobody', 'probe'], check=True)", "run_with_gil(probe)",
            "record_property('verification_boundary', reason)", "pytest.fail('unsupported')",
        ]
        cases = [f"def test_branch():\n    if missing:\n        {body}\n        return" for body in branches]
        cases.extend([
            "def test_signal():\n    def handler(sig, frame):\n        if missing: return\n    isolated(handler)",
            "def test_isolated(): isolated(script)", "def test_reject(): _reject(source)",
            "def test_cli(): subprocess.run(cmd, check=True)", "pytest.importorskip('provider')",
            "pytest.mark.skipif(win, reason='requires Unix')", "pytest.skip('ABI lacks primitive')",
            "sys.path.insert(0, str(Path(__file__).parent.parent))",
            "from tests._support.peer import server", "from tests import _native_signal", "import tools.helper",
            "try: sys.settrace(trace); sys.getrefcount(obj); Py_tp_clear(obj)\nfinally: sys.settrace(None)",
            "time.sleep(0.5); time.sleep(1)", "for i in range(5): asyncio.sleep(0)",
            "x = 1 # type: ignore[arg-type]", "x = 1 # pyright: ignore[reportPrivateUsage]",
            "source = '# pyright: basic  # type: ignore'", "Path('/private/tmp') / f'sqlaero-mysql-{_USER}'",
            "shutil.which('brew')", "Path('evidence/file').read_text()", "open('dist/index', 'rb')",
            "(tmp_path / 'dist').mkdir()", "with pytest.raises(ValueError): reject(ROOT / 'evidence')",
        ])
        for source in cases:
            self.assertEqual(list(hygiene.python_hits(Path("tests/test_probe.py"), source)), [], source)

    def test_rust_violations(self) -> None:
        examples = {
            "RS-EMPTY-TEST": ["#[test] fn bad() { /* empty */ }", "#[tokio::test] async fn bad() {assert!(true);}"],
            "RS-IGNORE-REASON": [
                f'#[test] #[ignore{reason}] fn unmanaged() {{ run(); }}'
                for reason in ("", ' = " "', ' = "C\'s fixture"', ' = "real fixture"')
            ],
            "RS-REEXEC-ZERO": [
                '#[test] fn child() { Command::new(current_exe()?).arg("--exact").status()?; }',
                '#[test] fn child() { let o = Command::new(current_exe()?).arg("--exact").output()?; '
                'assert!(o.status.success()); /* o.stdout.contains("1 passed") */ }',
            ],
            "RS-SILENT-RETURN": [
                '#[test] fn bad() { if std::env::var_os("LIVE").is_none() { return; } run(); }',
            ],
            "RS-MACHINE-PATH": [
                'const ROOT: &str = "/' + 'Users/name";',
                'fn local() { let path = r"/private/tmp/' + 'sqlaero-mysql-501"; }',
            ],
            "RS-EVIDENCE-WRITE": [
                '#[test] fn save() { fs::write("dist/out", data); }',
                r'fn save() { let dir = r"..\dist\run"; File::create(dir); }',
                r'fn save() { fs::create_dir_all(r"evidence\run"); }',
                '#[test] fn save() { let dir = root.join("../../evidence/data"); fs::write(dir.join("x"), data); }',
                '#[test] fn save() { fs::write("evidence/x", data); }',
                '#[test] fn save() { File::create("evidence/y"); }',
                '#[test] fn save() { OpenOptions::new().write(true).open("evidence/z"); }',
            ],
        }
        for rule, cases in examples.items():
            for source in cases:
                self.expect_hit("crates/unit.rs", source, 2, rule)
        ordered = "#[cfg(test)] mod tests {\n#[test] fn a_one(){run();}\n#[test] fn b_two(){run();}\n}"
        self.put("crates/ordered.rs", ordered)
        self.assertEqual([(h.line, h.rule) for h in hygiene.check(self.root)],
                         [(2, "RS-ALPHABETICAL-ORDER"), (3, "RS-ALPHABETICAL-ORDER")])

    def test_rust_helpers(self) -> None:
        path = "crates/probe/tests/helper.rs"
        command = 'let o = Command::new(std::env::current_exe()?).args(["--exact", "missing"]).output()?;'
        self.expect_hit(path, "fn helper() { " + command + " assert!(o.status.success()); }", 2, "RS-REEXEC-ZERO")
        indirect = command.replace("std::env::current_exe()?", "exe")
        self.expect_hit(path, "#[test] fn parent() { let exe = current_exe()?; " + indirect + " }",
                        2, "RS-REEXEC-ZERO")
        negative = 'assert!(!String::from_utf8_lossy(&o.stdout).contains("1 passed"));'
        self.expect_hit(path, "fn helper() { " + command + negative + " }", 2, "RS-REEXEC-ZERO")
        self.expect_hit(path, 'fn helper() { fs::write("evidence/report", data); }', 2, "RS-EVIDENCE-WRITE")
        for option in ("append", "create", "create_new", "truncate", "write"):
            self.expect_hit("crates/probe/src/lib.rs", "#[cfg(test)] mod tests { fn save() { "
                            f'OpenOptions::new().{option}(true).open("evidence/x"); }} }}', 2, "RS-EVIDENCE-WRITE")
        self.put(path, "fn a_helper() {} fn b_helper() {} fn helper() { " + command +
                 'assert!(String::from_utf8_lossy(&o.stdout).contains("test result: ok. 1 passed;")); }'
                 '#[test] fn read() { OpenOptions::new().read(true).write(false).open("evidence/ref"); }')
        self.assertEqual(hygiene.check(self.root), [])

    def test_rust_write_uses_current_binding(self) -> None:
        path = "crates/probe/tests/bindings.rs"
        for directory in ("dist", "evidence"):
            for separator in ("/", "\\"):
                binding = f'let mut out: &str = r"{directory}{separator}log";'
                write = 'fs::write(out, b"data").unwrap();'
                self.expect_hit(path, f'fn save() {{ {binding} {write} }}', 2, "RS-EVIDENCE-WRITE")
                self.put(path, f'fn save(out: &str) {{ {write} {binding} let _ = fs::read(out); '
                         f'let out = "scratch"; {write} }}')
                self.assertEqual(hygiene.check(self.root), [])

    def test_subprocess_controls(self) -> None:
        self.put("tests/test_process.py", """
example = 'import tests.test_other'
subprocess.run([sys.executable, '-c', 'import sys; print(sys.argv[1])', 'import tests.test_other'])
subprocess.run(['grep', 'import tests.test_other'], input='import tests.test_other')
subprocess.run(['python', '-m', 'tool', '-', '-c', 'import tests.test_other'], input='import tests.test_other')
subprocess.run(['python', 'script.py', '-'], input='from tests.test_other import x')
subprocess.run(['python', '-'], input='# import tests.test_other')
subprocess.run(['python', '-'], input='import tests._support.commands')
subprocess.run(['python', '-c', 'from tests.test_process import helper'])
subprocess.run(['python', '-c', '# from tests.test_other import f'])
subprocess.Popen(['python', '-c', 'print("import tests.test_other")'])
subprocess.check_call(['python', '-c', 'import tests._support.commands'])
""")
        self.assertEqual(hygiene.check(self.root), [])

    def test_rust_controls(self) -> None:
        self.put("crates/probe/src/retry.rs", '''
fn retry() { thread::sleep(delay); }
fn save() { fs::write("scratch", "dist/payload"); fs::read("dist/ref"); }
#[test] fn checked() { assert!(ready()); if std::env::var_os("LIVE").is_none() { return; } }
#[test] fn reported() { if std::env::var_os("LIVE").is_none() { println!("SQLAERO_RUST_NA:case:why"); return; } }
#[test] fn branch() { if value.is_none() { return; } run(); }
#[test] fn a_valid_name() { attempt()?; }
#[test] fn other() { do_work().unwrap(); }
#[test] fn peer() { spawn(|| { if eof { return; } }); }
#[test] #[ignore = "requires fixture"] fn managed_test() { run(); }
#[test] fn commands() {
    Command::new("openssl").output()?;
    Command::new("mysql").status()?;
    Command::new("kill").status()?;
    let child = Command::new(std::env::current_exe()?).arg("--exact").output()?;
    assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
}
// #[ignore] fn fake() { }
/* /* #[ignore] */ #[test] fn fake() {} */
const CODE: &str = r##"#[ignore] #[test] fn fake() { Command::new(current_exe()).arg("--exact"); }"##;
const BYTE: &[u8] = br#"#[ignore]"#;
const C: &CStr = cr#"#[ignore]"#;
''')
        self.assertEqual(hygiene.check(self.root), [])

    def test_integration_target_names(self) -> None:
        source = "#[test] fn works() { run(); }"
        self.expect_hit("crates/core/tests/query_wave2.rs", source, 1, "RS-WAVE-FRAGMENT")
        self.put("crates/core/tests/query_planning.rs", source)
        self.assertEqual(hygiene.check(self.root), [])

    def test_headerless_libtest(self) -> None:
        log = ("running 1 test\ntest result::decode::tests::exact_value ... ok\n"
               "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out")
        path = self.put("libtest.log", log)
        self.cli("verify-cargo", "--input", str(path), "--require-target", "binary")
        self.cli("verify-cargo", "--input", str(path), "--require-target", "_sqlaero", status=1)
        with self.assertRaises(ValueError):
            hygiene.verify_cargo(log + "\ntest result:truncated", [], 1)
        for binary in ("_sqlaero-abcde123", "_sqlaero-123456789abcdef0.exe"):
            self.assertEqual(hygiene.binary_target(binary), "_sqlaero")
        self.assertEqual(hygiene.binary_target("my-test-abc.exe"), "my-test-abc")
        self.cli("verify-cargo", "--require-target", Path(sys.executable).name.removesuffix(".exe"),
                 "--cmd", sys.executable, "-I", "-c", f"print({log!r})")

    def test_required_native_targets(self) -> None:
        summary = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"
        log = "running 1 test\n" + summary
        omitted = "SQLAERO_RUST_NA:module::test:unsupported platform\n" + log
        for binary in ("_sqlaero-abcde123", "_sqlaero-123456789abcdef0.exe"):
            target = hygiene.binary_target(binary)
            report = hygiene.verify_cargo(log, ["_sqlaero"], 1, target)
            self.assertEqual(report["effective_passed"], 1)
            with self.assertRaises(ValueError):
                hygiene.verify_cargo(omitted, ["_sqlaero"], 1, target)

        targets = ["sqlaero_core", "sqlaero_transcode"]
        core = "Running unittests src/lib.rs (target/debug/deps/sqlaero_core-abcdef1234)\n"
        transcode = r"Running unittests src\lib.rs (target\debug\deps\sqlaero_transcode-abcdef1234.exe)" + "\n"
        first = core + log + "\n"
        report = hygiene.verify_cargo(first + transcode + log, targets, 1)
        self.assertEqual(report["effective_passed"], 2)
        for missing in ("", transcode + omitted):
            with self.assertRaises(ValueError):
                hygiene.verify_cargo(first + missing, targets, 1)

    def test_cargo_accounting(self) -> None:
        summary = "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"
        ignored = summary.replace("2 passed", "0 passed").replace("0 ignored", "2 ignored")
        marker = "SQLAERO_RUST_NA:module::test:missing primitive\n"
        first = "Running unittests src/lib.rs (target/debug/deps/core-abcdef1234)\nrunning 2 tests\n"
        second = "\nRunning tests/live.rs (target/debug/deps/live-abcdef1234)\n"
        valid = first + marker + summary + second + ignored
        path = self.put("cargo.log", valid)
        args = ("--input", str(path), "--json")
        report = json.loads(self.cli("--verify-cargo", *args, "--require-target", "core"))
        self.assertEqual((report["raw_passed"], report["na_deducted"], report["effective_passed"]), (2, 1, 1))
        self.assertTrue(report["targets"][1]["ignored_only"])
        with self.assertRaises(ValueError):
            hygiene.verify_cargo(first + marker + summary.replace("2 passed", "1 passed").replace(
                "0 ignored", "1 ignored") + second + summary, ["core"], 1)
        for extra in (("--require-target", "live"), ("--require-target", "absent"),
                      ("--min-passed", "2"), ("--runner-exit", "1")):
            self.cli("verify-cargo", *args, *extra, status=1)
        for log in ("", "2 tests, 0 benchmarks", "--no-run\n" + summary, "--list\n" + summary, ignored,
                    summary + "; finished in 0.", first + summary[:-4], first + summary + second, summary.replace("0 failed", "1 failed"),
                    summary.replace("ok.", "FAILED."), marker * 2 + summary, marker + summary.replace("2 passed", "1 passed"),
                    first + summary.replace("2 passed", "3 passed")):
            with self.assertRaises(ValueError, msg=str(log)):
                hygiene.verify_cargo(log, [], 1)
        cmd = ("verify-cargo", "--cmd", sys.executable, "-I", "-c")
        self.cli(*cmd, f"print({summary!r})")
        self.cli(*cmd, f"print({summary!r}); raise SystemExit(1)", status=1)
        for flag in ("--list", "--no-run"):
            self.cli(*cmd, f"print({summary!r})", "--", flag, status=1)
        for flags in (["--nocapture"], ["--show-output"], ["--ignored", "--test-threads=1"]):
            probe = ("import os, sys\n"
                     f"if sys.argv[1:] != {['--', *flags]!r}: raise SystemExit(3)\n"
                     "if os.getenv('RUST_TEST_NOCAPTURE') != '1': raise SystemExit(4)\n"
                     f"print({summary!r} + '; finished in 0.05s')")
            self.cli(*cmd, probe, "--", *flags)

    def test_junit_accounting(self) -> None:
        def suite(cases: str, tests: int = 1, skipped: int = 0) -> str:
            return (f'<testsuites><testsuite tests="{tests}" failures="0" errors="0" skipped="{skipped}">'
                    f'{cases}</testsuite></testsuites>')

        passed = '<testcase name="ok"/>'
        skip = '<testcase classname="module" name="skip"><skipped message="ABI"/></testcase>'
        boundary = ('<testcase name="boundary"><properties>'
                    '<property name="verification_boundary" value="provider"/></properties></testcase>')
        valid = suite(passed + skip + boundary, 3, 1)
        path = self.put("cases.xml", valid)
        args = ("--xml", str(path), "--json")
        allow = self.put("allow.json", '[["module","skip","ABI"]]')
        exact = ("--allow-skips-json", str(allow))
        report = json.loads(self.cli("--verify-junit", *args, *exact))
        self.assertEqual(report, dict(tests=3, skipped=1, actual_passed=2, boundary_only=1, effective_passed=1))
        self.cli("verify-junit", *args, "--allow-skip-reason", "ABI", status=2)
        self.cli("verify-junit", *args, status=1)
        for extra in (("--max-boundary-ratio", "0.49"), ("--min-passed", "2"), ("--runner-exit", "2")):
            self.cli("verify-junit", *args, *exact, *extra, status=1)
        for field in ("module", "skip", "ABI"):
            self.put("allow.json", json.dumps([["changed" if k == field else k for k in ("module", "skip", "ABI")]]))
            self.cli("verify-junit", *args, *exact, status=1)
        negatives = [
            suite("", 0), suite(boundary), suite(passed * 2, 2), suite(passed, 2), suite(passed, 1, 1),
            suite("".join(skip.replace('name="skip"', f'name="{n}"') for n in range(13)), 13, 13),
            suite(passed).replace('errors="0"', 'errors="1"'), suite(passed).replace('failures="0"', 'failures="1"'),
            suite(passed).replace("<testsuites>", '<testsuites tests="3">'),
            suite(passed).replace("</testsuites>", "<wrapper><testcase/></wrapper></testsuites>"),
        ]
        negatives.append(suite('<testcase name="bad" xpassed="true"/>'))
        for mark in ("<error/>", "<failure/>", "<xfail/>", "<xpassed/>", '<skipped type="pytest.xfail"/>'):
            negatives.append(suite(f'<testcase name="bad">{mark}</testcase>'))
        for xml in negatives:
            with self.assertRaises(ValueError, msg=str(xml)):
                hygiene.verify_junit(self.put("cases.xml", xml), {("module", "skip", "ABI")}, 1, 1.0)
        self.put("cases.xml", "<broken")
        self.cli("verify-junit", *args, status=1)
        path.unlink()
        self.cli("verify-junit", *args, status=1)

    def test_nogil_identity(self) -> None:
        suffix = "sqlaero/_sqlaero.cpython-315t-darwin.so"
        extension = self.put("site-packages/" + suffix, "native")
        wheel = self.root / "probe.whl"
        with ZipFile(wheel, "w") as archive:
            archive.write(extension, suffix)
        report: dict[str, Any] = dict(gil=[False] * 3, extension=str(extension), version="3.15.1",
                                      soabi="cpython-315t-darwin", sha256=hashlib.sha256(b"native").hexdigest())
        self.assertEqual(hygiene.verify_nogil(report, wheel, True), report)
        for states in ([True, False, False], [False, True, False], [False, False, True], [False] * 2, [0] * 3):
            with self.assertRaises(ValueError, msg=str(states)):
                hygiene.verify_nogil(dict(report, gil=states), wheel, True)
        for changes in (dict(soabi="cpython-313-darwin"), dict(version=""), dict(sha256="wrong"),
                        dict(extension=str(self.put("lib/" + suffix, "native")))):
            with self.assertRaises(ValueError, msg=str(changes)):
                hygiene.verify_nogil({**report, **changes}, wheel, True)
        with self.assertRaises(ValueError):
            hygiene.verify_nogil(dict(report, extension=str(self.put("python/" + suffix, "native"))), wheel, False)
        for member in (suffix, "missing"):
            with ZipFile(wheel, "w") as archive:
                archive.writestr(member, b"different")
            with self.assertRaises(ValueError):
                hygiene.verify_nogil(report, wheel, True)
        self.cli("--verify-nogil", "--python", str(self.root / "missing"), status=1)


class WorkflowTests(unittest.TestCase):
    def setUp(self) -> None:
        directory = hygiene.ROOT / ".github/workflows"
        self.workflows = {path.stem: path.read_text(encoding="utf-8") for path in directory.glob("*.yml")}
        self.linux = (hygiene.ROOT / "tools/linux_wheel.sh").read_text(encoding="utf-8")

    def jobs(self, workflow: str) -> dict[str, str]:
        sections = re.split(r"(?m)^  ([\w-]+): *$", self.workflows[workflow].split("\njobs:\n")[1])
        return dict(zip(sections[1::2], sections[2::2], strict=True))

    def test_linux_pypi_exits_before_build_checks(self) -> None:
        start = self.linux.index('if [[ "$mode" == pypi ]]; then')
        # Installed-wheel identity runs cargo tree to verify production notices.
        toolchain = tomllib.loads((hygiene.ROOT / "rust-toolchain.toml").read_text(encoding="utf-8"))
        channel = toolchain["toolchain"]["channel"]
        self.assertRegex(
            self.linux[:start],
            r'(?ms)^export PATH="\$CARGO_HOME/bin:.*?^curl [^\n]*https://sh\.rustup\.rs -o (\S+)$'
            rf'.*?^sh \1 [^\n]*--default-toolchain {re.escape(channel)}(?=\s)'
            r'.*?^rustc -vV > "\$evidence/toolchain\.txt"$',
        )
        end = self.linux.index("\nfi\n", start)
        branch = self.linux[start:end]
        position = 0
        for command in (
            "phase pypi-download", "phase pypi-install", "identity --kind pypi",
            "phase pypi-test test_package python pypi",
        ):
            position = branch.index(command, position) + len(command)
        self.assertRegex(branch[position:], r"^\s+exit\s*$")
        for command in (
            'if [[ "$mode" != packaging ]]',
            "cargo fmt", "cargo test", "cargo clippy", "pyright", "maturin build",
        ):
            self.assertLess(end, self.linux.index(command), command)

    def test_read_only_workflow_names(self) -> None:
        # Mirror check_ci_retry.py's STRONG_NAME and history normalization.
        strong_name = re.compile(
            r"\b(?:publish\w*|deploy\w*|upload (?:release|assets?|to (?:pypi|npm))|"
            r"(?:push|create|upload) (?:git |docker )?(?:tags?|images?|releases?)|"
            r"git push|docker push|release (?:create|upload|assets?|publish|to)|"
            r"gh release|twine upload|terraform apply|pulumi up|helm upgrade|kubectl apply)\b|^release$",
            re.I,
        )
        for workflow in ("ci", "gil-nogil-validation", "pypi-verify"):
            jobs = self.jobs(workflow)
            self.assertTrue(jobs)
            for job_id, job in jobs.items():
                header, *steps = re.split(r"(?m)^      - ", job)
                self.assertTrue(steps, job_id)
                job_name = re.search(r"""(?m)^    ["']?name["']? *: *(.+)$""", header)
                names = [job_name[1] if job_name else job_id]
                for step in steps:
                    name = re.search(r"""(?m)^(?:        )?["']?name["']? *: *(.+)$""", step)
                    names.append(name[1] if name else step.splitlines()[0])
                for name in names:
                    self.assertNotRegex(
                        name, r"^\s*(?:[!&]\S+\s+)*[>|]",
                        f"{workflow}/{job_id}: use a single-line job or step name for write-signal checks",
                    )
                    normalized = re.sub(r"[-_]+", " ", name.strip().strip("'\""))
                    self.assertNotRegex(normalized, strong_name, (workflow, job_id, name))

    def test_native_test_commands(self) -> None:
        common = ["sqlaero_core sqlaero_transcode", "sqlaero_core", "establish", "component_contracts",
                  "protocol_wire", "prepared_protocol", "stream_native", "local_infile_native", "managed_outputs_native"]
        extended = [*common, "system_trust", "tls_append"]
        expected = {"ci": common, "gil-nogil-validation": extended, "linux_wheel": extended}
        for name, source in {**self.workflows, "linux_wheel": self.linux}.items():
            commands = re.findall(r"(?m)^.*\bcargo\s+test\b.*$", source)
            targets: list[str] = []
            for command in commands:
                prefix, args = command.split(" --cmd cargo test ")
                self.assertIn("tools/test_hygiene.py verify-cargo --require-target ", prefix)
                required = re.findall(r"--require-target (\w+)", prefix)
                targets.append(" ".join(required))
                self.assertIn("--locked", args.split())
                if "--test " in args:
                    self.assertEqual(required, [args.split("--test ")[1].split()[0]])
            self.assertCountEqual(targets, expected.get(name, []), name)
            if name in ("ci", "gil-nogil-validation"):
                self.assertRegex(source, r'"verify-cargo",\s*"--require-target",\s*"_sqlaero",\s*"--cmd",\s*executable,')
                self.assertNotRegex(source, r"subprocess.run\(\s*\[\s*executable,")
                calls = [line for line in source.splitlines() if '"$SQLAERO_EMBEDDED_TEST_BIN"' in line]
                self.assertEqual(len(calls), 1)
                self.assertIn('verify-cargo --require-target _sqlaero --cmd "$SQLAERO_EMBEDDED_TEST_BIN"', calls[0])

    def test_job_and_artifact_limits(self) -> None:
        full = "inputs.platform == 'all' && inputs.runtime == 'all' && !inputs.packaging_only"
        distribution_days: list[int] = []
        for workflow, source in self.workflows.items():
            jobs = self.jobs(workflow)
            self.assertTrue(jobs)
            self.assertEqual(len(jobs), source.count("runs-on:"))
            for job in jobs.values():
                self.assertRegex(job, r"(?m)^    timeout-minutes: [1-9]\d* *$")
                if "strategy:" in job:
                    self.assertRegex(job, r"(?m)^      fail-fast: false *$")
            for step in re.split(r"(?m)^      - ", source):
                if "uses: actions/upload-artifact@" not in step:
                    continue
                artifact, = re.findall(r"(?m)^          name: (.+)$", step)
                days, = re.findall(r"(?m)^          retention-days: (\d+) *$", step)
                intermediate = artifact in {"canonical-sdist", "publish-plan"}
                if artifact.startswith("distributions-"):
                    intermediate = "if: " + full in step
                    if not intermediate:
                        self.assertIn("if: ${{ !(" + full + ") }}", step)
                    distribution_days.append(int(days))
                self.assertEqual(int(days), 2 if intermediate else 7, artifact)
        self.assertCountEqual(distribution_days, [2, 7])

    def test_terminal_cleanup(self) -> None:
        workflow = self.workflows["gil-nogil-validation"]
        bundle = self.jobs("gil-nogil-validation")["bundle"]
        self.assertNotRegex(workflow, r"(?m)^ +needs:.*\bbundle\b")
        self.assertIn("permissions:\n      contents: read\n      actions: write", bundle)
        self.assert_terminal_cleanup(bundle)

    def assert_terminal_cleanup(self, bundle: str) -> None:
        steps = re.split(r"(?m)^      - ", bundle)[1:]
        self.assertTrue(steps)
        uploads = [
            re.findall(r"(?m)^          name: (.+)$", step)
            for step in steps[:-1] if "uses: actions/upload-artifact@" in step
        ]
        self.assertEqual(uploads, [["validated-distributions"], ["release-manifest"]])
        cleanup = re.sub(r"^name: [^\n]+\n        ", "", steps[-1], count=1)
        self.assertEqual(cleanup.rstrip(), """uses: actions/github-script@v7
        continue-on-error: true
        with:
          script: |
            const actions = github.rest.actions
            const {data} = await actions.listWorkflowRunArtifacts({...context.repo, run_id: context.runId})
            for (const a of data.artifacts) {
              if (!a.name.startsWith('distributions-')) continue
              try {
                await actions.deleteArtifact({...context.repo, artifact_id: a.id})
              } catch (error) { core.warning(error.message) }
            }""")

    def test_cleanup_step_variants(self) -> None:
        bundle = self.jobs("gil-nogil-validation")["bundle"]
        before, marker, final = bundle.rpartition("\n      - ")
        action = "uses: actions/github-script@v7"
        self.assertIn(action, final)
        template = action + final.rsplit(action, 1)[1]
        unnamed = before + marker + template
        named = before + marker + "name: Remove intermediate wheels\n        " + template
        self.assert_terminal_cleanup(named)
        self.assert_terminal_cleanup(unnamed)

        for invalid in (
            before + marker + "if: always()\n        " + template,
            named.replace(action, "if: success()\n        " + action),
            unnamed.replace("'distributions-'", "'stage-'"),
            unnamed + "\n      - run: echo done\n",
        ):
            with self.assertRaises(AssertionError, msg=invalid[len(before):]):
                self.assert_terminal_cleanup(invalid)

    def test_workflow_roles_and_fixture_ports(self) -> None:
        roles = {"ci": {"native-smoke", "linux-smoke"}, "gil-nogil-validation": {"source", "build", "bundle", "internal-probes"},
                 "pypi-verify": {"resolve", "verify"}, "release": {"preflight", "github-release", "pypi-publish"}}
        for name, expected in roles.items():
            source = self.workflows[name]
            self.assertEqual(set(self.jobs(name)), expected)
            self.assertNotIn("workflow_call:", source)
            if name != "ci":
                self.assertEqual(re.findall(r"(?m)^  (\w+):", source.split("\npermissions:")[0]), ["workflow_dispatch"])
            header = source.split("\njobs:")[0]
            self.assertNotRegex(header, r"\bwrite(?:-all)?\b")
            if name != "release":
                self.assertNotIn("release_publish.py", source)
                self.assertNotIn("gh-action-pypi-publish", source)
                writes = re.findall(r"(?m)^ +([\w-]+): write\b", source)
                self.assertEqual(writes, ["actions"] if name == "gil-nogil-validation" else [])
        release = self.jobs("release")
        for job, grants in {"preflight": [], "github-release": ["contents"], "pypi-publish": ["id-token"]}.items():
            self.assertEqual(re.findall(r"(?m)^ +([\w-]+): write\b", release[job]), grants)
        for name in ("github-release", "pypi-publish"):
            self.assertIn("run-id: ${{ needs.preflight.outputs.build_run_id }}", release[name])
            self.assertIn("needs.preflight.outputs.plan_sha256", release[name])
            self.assertIn("sha256sum --check", release[name])
        self.assertIn("github.ref == 'refs/heads/main'", release["preflight"])
        self.assertIn("release_publish.py preflight", release["preflight"])
        self.assertIn("release_publish.py publish-github", release["github-release"])
        self.assertIn("release_publish.py prepare-pypi-upload", release["pypi-publish"])
        self.assertIn("release_publish.py verify-pypi", release["pypi-publish"])
        self.assertIn("if: steps.stage.outputs.upload_needed == 'true'", release["pypi-publish"])
        self.assertNotIn("skip-existing", release["pypi-publish"])
        action = (hygiene.ROOT / ".github/actions/native-environment/action.yml").read_text(encoding="utf-8")
        for port in ("SQLAERO_TEST_MYSQL_PORT_84", "SQLAERO_TEST_MYSQL_PORT_97"):
            self.assertIn(port + "=", action)
            self.assertIn("-e " + port, self.linux)
