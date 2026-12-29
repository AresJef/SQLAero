"""Public maintained IntEnums, native exception identity, and Unicode messages."""

import ast
from enum import IntEnum
from copy import deepcopy
import json
from pathlib import Path
from typing import Any

import pytest
from sqlaero import errors
from sqlaero.errors import MySQLErrorCode, SQLAeroErrorCode, SQLAeroError, IntegrityError


def reviewed_expectations() -> dict[str, dict[int, str]]:
    """Load a fixed audit oracle which the product generator cannot rewrite."""
    path = Path(__file__).parent / 'data/error-classification-audit-20261026.tsv'
    result: dict[str, dict[int, str]] = {'client': {}, 'server': {}}
    for line in path.read_text(encoding='utf-8').splitlines():
        if line.startswith('#'):
            continue
        origin, code, category, evidence, rationale = line.split('\t')
        assert evidence and rationale and int(code) not in result[origin]
        result[origin][int(code)] = category
    assert len(result['server']) == 2046 and len(result['client']) == 19
    return result


def test_complete_registry_matches_independent_reviewed_semantics() -> None:
    source: dict[str, Any] = json.loads((Path(__file__).resolve().parents[1] / 'data/error-catalog.json').read_text(encoding='utf-8'))
    expected = reviewed_expectations()
    # Later specifications extend the frozen 2026-10-26 audit independently.
    expected['client'][65555] = 'DataError'  # EX-083-Q13 TLS certificate content.
    expected['client'][65556] = 'NotSupportedError'  # Item 18 output representation.
    expected['client'][65557] = 'OperationalTimeoutError'
    expected['client'][65558] = 'OperationalError'
    expected['client'][65559] = 'InterfaceError'
    expected['client'][65560] = 'InterfaceError'
    for origin in ('client', 'server'):
        actual = {row['code']: row['class'] for row in source[origin]}
        assert actual == expected[origin]


@pytest.mark.parametrize(('number', 'explanation'), [
    (2, 'A file read failed; the server message includes the file and operating-system cause'),
    (1308, 'LEAVE or ITERATE refers to a label with no matching target'),
    (1320, 'A stored function contains no RETURN statement'),
    (1321, 'A stored function reached its end without executing RETURN'),
    (1337, 'Local variables and conditions must be declared before cursors and handlers'),
    (1338, 'Cursors must be declared before handlers in a stored program'),
    (1886, 'The table lacks an index required by the requested operation'),
    (3600, 'Window processing requires the TempTable internal temporary-memory storage engine'),
    (3838, 'The plugin must not be loaded through the early-plugin interface'),
    (6421, 'Lakehouse incremental loading cannot be combined with validation mode'),
    (6446, 'A JSON duality view definition has invalid, duplicate or conflicting annotations'),
])
def test_enum_documents_condition_not_abbreviated_identifier(number: int, explanation: str) -> None:
    """Keep independently reviewed meanings, including misleading legacy names."""
    member = MySQLErrorCode(number)
    assert member.__doc__ is not None and explanation in member.__doc__


def test_condition_fingerprint_detects_english_continuations_without_copying_templates() -> None:
    from tools import error_catalog

    source = 'ER_EXAMPLE\n eng "first"\n  "second"\n fre "autre"\n'
    original = error_catalog.message_fingerprints(source)
    assert original == error_catalog.message_fingerprints(source.replace('autre', 'différent'))
    assert original != error_catalog.message_fingerprints(source.replace('second', 'changed'))
    assert len(original['ER_EXAMPLE']) == 64


@pytest.mark.parametrize('change', ['none', 'added', 'removed', 'message', 'state'])
def test_fact_refresh_preserves_reviewed_semantics_or_refuses_atomic_update(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, change: str,
) -> None:
    from tools import error_catalog

    maintained: dict[str, Any] = json.loads((Path(__file__).resolve().parents[1] / 'data/error-catalog.json').read_text(encoding='utf-8'))
    row = next(entry for entry in maintained['server'] if entry['code'] == 1052)
    row['class'] = 'ProgrammingError'
    row['basis'] = 'Reviewed column ambiguity, not a relationship constraint failure.'
    row['meaning'] = 'reviewed public meaning retained on fact refresh'
    for entry in maintained['server']:
        for facts in entry['versions'].values():
            facts['message_sha256'] = 'a' * 64
    registry = tmp_path / 'error-catalog.json'
    registry.write_text(json.dumps(maintained, ensure_ascii=False), encoding='utf-8')
    before = registry.read_bytes()
    versions = {version: {entry['code']: deepcopy(entry['versions'][version])
                          for entry in maintained['server'] if version in entry['versions']}
                for version in ('8.4', '9.7')}
    if change == 'added':
        versions['9.7'][65535] = {'name': 'ER_UNREVIEWED', 'sqlstate': '23000', 'message_sha256': 'b' * 64}
    elif change == 'removed':
        versions['9.7'].pop(1052)
    elif change == 'message':
        versions['9.7'][1052]['message_sha256'] = 'b' * 64
    elif change == 'state':
        versions['9.7'][1052]['sqlstate'] = 'HY000'

    def installed(version: str, label: str) -> tuple[dict[int, dict[str, str]], list[dict[str, str]], list[dict[str, Any]]]:
        return versions[version], [], []

    def globals_for(label: str) -> tuple[dict[int, dict[str, str]], dict[str, str]]:
        return {}, {}

    monkeypatch.setattr(error_catalog, 'REGISTRY', registry)
    monkeypatch.setattr(error_catalog, 'installed', installed)
    monkeypatch.setattr(error_catalog, 'globals_for', globals_for)
    if change != 'none':
        with pytest.raises(ValueError, match='review required'):
            error_catalog.snapshot()
        assert registry.read_bytes() == before
    else:
        error_catalog.snapshot()
        refreshed = json.loads(registry.read_text(encoding='utf-8'))
        assert refreshed['server'] == maintained['server']
        assert refreshed['client'] == maintained['client']


def test_installed_error_stub_exports_match_runtime() -> None:
    stub = Path(errors.__file__).with_suffix('.pyi')
    declarations = ast.parse(stub.read_text(encoding='utf-8'), filename=str(stub)).body
    (exports,) = [
        node for node in declarations
        if isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name)
        and node.target.id == '__all__'
    ]
    assert exports.value is not None
    assert ast.literal_eval(exports.value) == errors.__all__
    assert len(set(errors.__all__)) == len(errors.__all__) == 15


def test_public_enums_match_all_frozen_values_aliases_and_individual_docs() -> None:
    source: dict[str, Any] = json.loads((Path(__file__).resolve().parents[1] / 'data/error-catalog.json').read_text(encoding='utf-8'))
    assert issubclass(MySQLErrorCode, IntEnum) and issubclass(SQLAeroErrorCode, IntEnum)
    for row in source['client']:
        member = SQLAeroErrorCode.__members__[row['name']]
        assert int(member) == row['code']
        assert member.__doc__ and row['class'] in member.__doc__ and str(row['code']) in member.__doc__
    for row in source['server']:
        aliases = {entry['name'] for entry in row['versions'].values()}
        for name in aliases:
            member = MySQLErrorCode.__members__[name]
            assert int(member) == row['code']
            assert member.__doc__ and row['class'] in member.__doc__ and name in member.__doc__
    assert MySQLErrorCode.ER_DUP_ENTRY == 1062
    assert SQLAeroErrorCode.NUMERIC_RANGE > 65535
    assert SQLAeroErrorCode(65556) is SQLAeroErrorCode.OUTPUT_UNSUPPORTED
    assert SQLAeroErrorCode(65557) is SQLAeroErrorCode.POOL_ACQUIRE_DEADLINE
    assert SQLAeroErrorCode(65558) is SQLAeroErrorCode.POOL_WAIT_LIMIT
    assert SQLAeroErrorCode(65559) is SQLAeroErrorCode.POOL_STATE
    assert SQLAeroErrorCode(65560) is SQLAeroErrorCode.ASYNC_EVENT_LOOP
    assert MySQLErrorCode.ER_LH_INFER_SCHEMA_MISMATCH is MySQLErrorCode.ER_LH_INFER_NUM_COL_MISMATCH


def test_enum_constructor_codes_stay_plain_int_and_preserve_manual_independence() -> None:
    error = IntegrityError('duplicate', code=MySQLErrorCode.ER_DUP_ENTRY, is_server_error=True)
    assert type(error.code) is int and error.code == 1062
    assert str(error) == 'Server Error [1062]: duplicate'
    manual = SQLAeroError('manual', code=MySQLErrorCode.ER_DUP_ENTRY, is_server_error=False)
    assert manual.code == 1062 and manual.is_server_error is False


def test_exception_message_preserves_python_unicode_without_utf8_roundtrip() -> None:
    message = 'raw\udcff\x00é中'
    value = SQLAeroError(message)
    assert value.message == message and value.args == (message,) and str(value) == message
    assert len(value.args) == 1 and value.message is value.args[0]
    server = SQLAeroError(message, code=1062, is_server_error=True)
    assert str(server) == 'Server Error [1062]: ' + message
    assert server.message == message


def test_production_constructor_operands_and_forwarding() -> None:
    from tools.error_catalog import production_codes

    source = """
        use crate::error::ClientErrorCode as Code;
        use errors::client_checked as make;
        fn build() {
            make(py, Code::Transport, text);
            let code = Code::Authentication;
            errors::client(py, code, text);
            #[cfg(any(test, windows))]
            errors::client(py, Code::Protocol, text);
            errors::client_format_checked(py, Code::Tls, args);
            let reason = match kind {
                A if code == Code::IgnoredGuard => Code::ReadDeadline,
                _ => Code::WriteDeadline,
            };
            errors::client_format(py, reason, args)
        }
    """
    assert set(production_codes(source)) == {
        "Transport", "Authentication", "Protocol", "Tls", "ReadDeadline", "WriteDeadline",
    }


def test_check_requires_every_production_constructor(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    from tools import error_catalog

    client: list[dict[str, Any]] = json.loads(error_catalog.REGISTRY.read_text(encoding="utf-8"))["client"]
    assert len(client) == 25
    monkeypatch.setattr(error_catalog, "ROOT", tmp_path)
    src = tmp_path / "crates/sqlaero-python/src"
    src.mkdir(parents=True)
    calls = [f"client(py, ClientErrorCode::{row['rust_name']}, msg);" for row in client]
    (src / "lib.rs").write_text("mod errors; mod probe; #[cfg(test)] mod async_fault_tests;")
    (src / "probe.rs").write_text("\n".join(calls))
    (src / "async_fault_tests.rs").write_text("\n".join(calls))
    path = src / "errors.rs"
    path.write_text("\n".join(calls))
    assert len(error_catalog.check_production(client)) == 25
    for index, row in enumerate(client):
        call = calls[index]
        noise = f"""
            // {call}
            /* {call} */
            const TEXT: &str = r#"{call}"#;
            if code == ClientErrorCode::{row['rust_name']} {{ return; }}
            #[cfg(test)] mod tests {{ fn example() {{ {call} }} }}
            #[cfg(any(test, feature = "internal-probes"))] fn hidden() {{ {call} }}
            #[cfg(all(unix, test))] fn unix_test() {{ {call} }}
            #[test] fn exercise() {{ {call} }}
            #[cfg(feature = "internal-probes",)] fn trailing() {{ {call} }}
            #[cfg(feature = "internal-probes")] fn probe() {{ {call} }}
        """
        path.write_text("\n".join([*calls[:index], noise, *calls[index + 1:]]))
        with pytest.raises(ValueError, match=f"{row['code']} {row['rust_name']}"):
            error_catalog.generate(check=True)


def test_production_module_graph(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    from tools import error_catalog

    monkeypatch.setattr(error_catalog, "ROOT", tmp_path)
    src = tmp_path / "crates/sqlaero-python/src"
    directory = src / "pool"
    directory.mkdir(parents=True)
    (src / "lib.rs").write_text("mod pool;")
    parent = src / "pool.rs"
    child = directory / "waiting.rs"
    client: list[dict[str, Any]] = [{"code": 65558, "rust_name": "PoolWaitLimit"}]
    constructor = """
        fn waiting() {
            let code = ClientErrorCode::PoolWaitLimit;
            return errors::client(py, code, msg);
        }
    """
    (src / "detached.rs").write_text(constructor)
    for predicate in (
        "test", 'feature = "internal-probes",', 'any(test, feature = "internal-probes",),',
        'all(unix, feature /* dev only */ = r#"internal-probes"#,)',
    ):
        child.write_text(constructor)
        for declaration in ("mod waiting;", '#[path = "pool/waiting.rs"] pub(crate) mod alias;'):
            parent.write_text(f"#[cfg({predicate})] {declaration}")
            with pytest.raises(ValueError, match="65558 PoolWaitLimit"):
                error_catalog.check_production(client)
        parent.write_text("mod waiting;")
        child.write_text(f"//! Module docs\n#![deny(unsafe_code)]\n#![cfg({predicate})]\n" + constructor)
        with pytest.raises(ValueError, match="65558 PoolWaitLimit"):
            error_catalog.check_production(client)
        parent.write_text(f"mod nested {{ #![cfg({predicate})] {constructor} }}")
        with pytest.raises(ValueError, match="65558 PoolWaitLimit"):
            error_catalog.check_production(client)

    child.write_text(constructor)
    for declaration in ("mod waiting;", '#[path = "pool/waiting.rs"] pub(crate) mod alias;'):
        parent.write_text(f"#[cfg(any(test, windows),)] {declaration}")
        site = error_catalog.check_production(client)["PoolWaitLimit"]
        assert site == f"{child.relative_to(tmp_path)}:3"
    parent.write_text("mod nested { mod waiting; }")
    nested = directory / "nested/waiting/mod.rs"
    nested.parent.mkdir(parents=True)
    nested.write_text(constructor)
    assert error_catalog.check_production(client)["PoolWaitLimit"] == f"{nested.relative_to(tmp_path)}:3"
