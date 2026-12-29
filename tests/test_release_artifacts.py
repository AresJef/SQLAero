"""The requested release matrix is independent of the wheel parser's tables.

Synthetic members test metadata selection only. Native loading and real
architecture/libc compatibility are checked by each installed CI interpreter.
"""

import ast
import base64
from collections.abc import Mapping
import csv
from email.message import Message
import hashlib
from http.client import HTTPMessage
import io
from importlib.util import find_spec
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tomllib
from types import SimpleNamespace
from typing import Any
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.request import HTTPRedirectHandler, Request
from zipfile import ZipFile, ZipInfo

import pytest

from tests import conftest
from tools import release_artifacts, release_publish as publish

PARALLEL_NAMES = tuple(sorted(release_artifacts.WINDOWS_PARALLEL_NA))
PARALLEL_REASON = ('Parallel performance observations require POSIX resource snapshots '
                   'and are measured on macOS')
UNIX_NAME = 'test_windows_unix_socket_is_rejected_without_tcp_fallback'
UNIX_REASON = 'Windows explicitly rejects the Unix-only transport'


def distribution_metadata() -> str:
    """Use reordered bounds and double-quoted markers to exercise normalization."""
    project = tomllib.loads((release_artifacts.ROOT / 'pyproject.toml').read_text())['project']
    lines = ['Metadata-Version: 2.4', 'Name: sqlaero', f"Version: {project['version']}",
             'Requires-Python: < 3.16, >= 3.13']
    lines.extend(f'Classifier: {item}' for item in project['classifiers'])
    for group, requirements in project['optional-dependencies'].items():
        lines.append(f'Provides-Extra: {group}')
        lines.extend(f'Requires-Dist: {requirement}; extra == "{group}"' for requirement in requirements)
    return '\n'.join(lines) + '\n'


@pytest.fixture
def synthetic_license_materials(monkeypatch: pytest.MonkeyPatch) -> dict[str, bytes]:
    """Small independent bytes for wheel-format tests, not real legal materials."""
    materials = {'LICENSE': b'project license fixture\n',
                 'THIRD_PARTY_NOTICES.md': b'third-party inventory fixture\n',
                 'licenses/third-party/example-1.0.0/LICENSE': b'upstream copyright fixture\n'}
    monkeypatch.setattr(release_artifacts, 'license_materials', lambda: {
        name: hashlib.sha256(raw).hexdigest() for name, raw in materials.items()})
    return materials


def add_musl_fixture_inputs(
    archive: ZipFile, dist_info: str, arch: str, source: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Supply a small off-line equivalent of the wheel and source inputs to musl repair."""
    library = f'synthetic libgcc for {arch}'.encode()
    library_sha = hashlib.sha256(library).hexdigest()
    archive.writestr(f'sqlaero.libs/libgcc_s-{library_sha[:8]}.so.1', library)
    component = {'name': 'libgcc', 'version': '14.2.0-r6', 'bom-ref': 'runtime',
                 'purl': 'pkg:apk/alpine/libgcc@14.2.0-r6'}
    archive.writestr(f'{dist_info}/sboms/auditwheel.cdx.json', json.dumps({
        'metadata': {'component': {'bom-ref': 'sqlaero'}}, 'components': [component],
        'dependencies': [{'ref': 'sqlaero', 'dependsOn': ['runtime']}],
    }))

    kit = source / 'licenses/musllinux/libgcc-14.2.0-r6'
    kit.mkdir(parents=True)
    (source / 'pyproject.toml').write_bytes((release_artifacts.ROOT / 'pyproject.toml').read_bytes())
    for name in ('NOTICE.md', 'COPYING', 'COPYING.LIB', 'COPYING3', 'COPYING.RUNTIME', 'APKBUILD'):
        (kit / name).write_bytes(f'synthetic {name}\n'.encode())
    (kit / 'SOURCE.json').write_text(json.dumps({
        'version': component['version'], 'libgcc_license_expression': 'GPL-3.0-or-later WITH GCC-exception-3.1',
        'alpine_recipe_sha256': hashlib.sha256((kit / 'APKBUILD').read_bytes()).hexdigest(),
        'architectures': {arch: {'apk_library_sha256': library_sha, 'repaired_wheel_member_sha256': library_sha}},
    }), encoding='utf-8')
    monkeypatch.setattr(release_artifacts, 'ROOT', source)

    # Build RECORD independently of the reader that will check these bytes.
    record = io.StringIO()
    rows = csv.writer(record, lineterminator='\n')
    for member in archive.namelist():
        data = archive.read(member)
        digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b'=').decode('ascii')
        rows.writerow((member, f'sha256={digest}', len(data)))
    rows.writerow((f'{dist_info}/RECORD', '', ''))
    archive.writestr(f'{dist_info}/RECORD', record.getvalue())


def write_skips(path: Path, names: tuple[str, ...], classname: str, reason: str,
                passes: set[tuple[str, str]] | None = None) -> None:
    from xml.etree import ElementTree

    if passes is None:
        passes = {('tests.test_smoke', 'test_pass')}
    suite = ElementTree.Element('testsuite', tests=str(len(names) + len(passes)), failures='0',
                               errors='0', skipped=str(len(names)))
    for module, test in sorted(passes):
        ElementTree.SubElement(suite, 'testcase', classname=module, name=test)
    for name in names:
        case = ElementTree.SubElement(suite, 'testcase', classname=classname, name=name)
        ElementTree.SubElement(case, 'skipped', message=reason)
    ElementTree.ElementTree(suite).write(path, encoding='utf-8')


@pytest.mark.parametrize('kind', ['wheel', 'sdist'])
@pytest.mark.parametrize(('before', 'after'), [
    (f'Version: {release_artifacts.release_version()}', 'Version: 0.0.0'),
    ('>= 3.13', '>=3.12'),
    ('< 3.16', '<3.17'),
    ('Python :: 3.13', 'Python :: 3.13\nClassifier: Programming Language :: Python :: 3.12'),
    *[(f'Classifier: Programming Language :: Python :: {minor}\n', '') for minor in ('3.13', '3.14', '3.15')],
    ('Provides-Extra: arrow\n', ''),
    ('Provides-Extra: vector', 'Provides-Extra: other'),
    ('Provides-Extra: pandas', 'Provides-Extra: pandas\nProvides-Extra: unexpected'),
    ('Requires-Dist: pyarrow>=18.0.0; extra == "pandas"\n', ''),
    ('numpy>=2.1.0', 'numpy>=2.0.0'),
    ('extra == "arrow"', 'extra == "pandas"'),
    ('Provides-Extra: arrow', 'Provides-Extra: arrow\nRequires-Dist: other; extra == "arrow"'),
])
def test_distribution_metadata_drift(
    tmp_path: Path, kind: str, before: str, after: str, synthetic_license_materials: dict[str, bytes],
) -> None:
    metadata = distribution_metadata()
    assert before in metadata
    damaged = metadata.replace(before, after)
    version = release_artifacts.release_version()
    if kind == 'wheel':
        wheel = tmp_path / f'sqlaero-{version}-cp313-cp313-macosx_11_0_arm64.whl'
        directory = f'sqlaero-{version}.dist-info'
        with ZipFile(wheel, 'w') as archive:
            archive.writestr('sqlaero/_sqlaero.so', b'fixture')
            archive.writestr(f'{directory}/METADATA', damaged + ''.join(
                f'License-File: {name}\n' for name in synthetic_license_materials))
            for name, raw in synthetic_license_materials.items():
                archive.writestr(f'{directory}/licenses/{name}', raw)
        with pytest.raises(AssertionError):
            release_artifacts.wheel_record(wheel)
    else:
        package = write_source_fixture(tmp_path, {'PKG-INFO': damaged.encode()})
        with pytest.raises(AssertionError):
            release_artifacts.sdist_record(package)


@pytest.mark.parametrize('prefix', ['', 'nested/subdir/'])
@pytest.mark.parametrize('name', ['CLAUDE.md', 'CLAUDE.local.md', '.claude/probe.txt'])
def test_release_archives_reject_claude_files(
    tmp_path: Path, synthetic_license_materials: dict[str, bytes], prefix: str, name: str,
) -> None:
    member = prefix + name
    package = write_source_fixture(tmp_path, {member: b'probe'})
    with pytest.raises(AssertionError, match='Unexpected Claude member'):
        release_artifacts.sdist_record(package)

    version = release_artifacts.release_version()
    wheel = tmp_path / f'sqlaero-{version}-cp313-cp313-macosx_11_0_arm64.whl'
    with ZipFile(wheel, 'w') as archive:
        archive.writestr(member, b'probe')
    with pytest.raises(AssertionError, match='Unexpected Claude member'):
        release_artifacts.wheel_record(wheel)


def test_release_members_allow_similar_names() -> None:
    release_artifacts.verify_release_members(['CLAUDE.md.example', 'docs/.claude-backup/probe.txt'])


def write_source_fixture(tmp_path: Path, overrides: Mapping[str, bytes | None]) -> Path:
    version = release_artifacts.release_version()
    package = tmp_path / f'sqlaero-{version}.tar.gz'
    members = {'PKG-INFO': distribution_metadata().encode(), 'Cargo.lock': b'lock',
               'pyproject.toml': (release_artifacts.ROOT / 'pyproject.toml').read_bytes(), **overrides}
    with tarfile.open(package, 'w:gz') as archive:
        for name, data in members.items():
            if data is not None:
                member = tarfile.TarInfo(f'sqlaero-{version}/{name}')
                member.size = len(data)
                archive.addfile(member, io.BytesIO(data))
    return package


@pytest.mark.parametrize('name', ['PKG-INFO', 'pyproject.toml', 'Cargo.lock'])
def test_missing_source_metadata(tmp_path: Path, name: str) -> None:
    package = write_source_fixture(tmp_path, {name: None})
    with pytest.raises(KeyError, match=re.escape(name)):
        release_artifacts.sdist_record(package)


def test_archived_project_drift(tmp_path: Path) -> None:
    config = (release_artifacts.ROOT / 'pyproject.toml').read_bytes()
    package = write_source_fixture(tmp_path, {'pyproject.toml': config.replace(b'numpy>=2.1.0', b'numpy>=2.0.0')})
    with pytest.raises(AssertionError):
        release_artifacts.sdist_record(package)


@pytest.mark.parametrize(('python', 'abi'), [
    ('cp313', 'cp313'), ('cp314', 'cp314'), ('cp315', 'cp315'),
    ('cp314', 'cp314t'), ('cp315', 'cp315t'),
])
@pytest.mark.parametrize(('tag', 'platform'), [
    ('macosx_11_0_arm64', 'macos-arm64'),
    ('macosx_11_0_x86_64', 'macos-x86_64'),
    ('win_amd64', 'windows-x86_64'),
    ('win_arm64', 'windows-arm64'),
    ('manylinux_2_28_x86_64', 'linux-glibc-x86_64'),
    ('manylinux_2_28_aarch64', 'linux-glibc-aarch64'),
    ('musllinux_1_2_x86_64', 'linux-musl-x86_64'),
    ('musllinux_1_2_aarch64', 'linux-musl-aarch64'),
])
def test_requested_wheel_tag_maps_to_one_platform(
    tmp_path: Path, python: str, abi: str, tag: str, platform: str,
    synthetic_license_materials: dict[str, bytes], monkeypatch: pytest.MonkeyPatch,
) -> None:
    version = release_artifacts.release_version()
    wheel = tmp_path / f'sqlaero-{version}-{python}-{abi}-{tag}.whl'
    dist_info = f'sqlaero-{version}.dist-info'
    musl = tag.startswith('musllinux_1_2_')
    with ZipFile(wheel, 'w') as archive:
        archive.writestr('sqlaero/_sqlaero.pyd' if tag.startswith('win_')
                         else 'sqlaero/_sqlaero.so', b'metadata fixture, not executable code')
        archive.writestr(f'{dist_info}/METADATA',
                         distribution_metadata()
                         + 'License-Expression: MIT\n'
                         + ''.join(f'License-File: {name}\n' for name in synthetic_license_materials) + '\n')
        for name, raw in synthetic_license_materials.items():
            archive.writestr(f'{dist_info}/licenses/{name}', raw)
        if musl:
            add_musl_fixture_inputs(archive, dist_info, tag.removeprefix('musllinux_1_2_'),
                                    tmp_path / 'source', monkeypatch)
    if musl:
        release_artifacts.add_musl_licenses(wheel)
    record = release_artifacts.wheel_record(wheel)
    assert (record['platform'], record['python'], record['abi']) == (platform, python, abi)


@pytest.mark.parametrize(('python', 'abi'), [
    ('cp312', 'cp312'), ('cp313', 'cp313t'), ('cp314', 'cp315t'), ('cp315t', 'cp315t'),
    ('cp314', 'abi3t'), ('cp315', 'cp315td'),
])
def test_unapproved_or_mismatched_python_abis_are_rejected(
    tmp_path: Path, python: str, abi: str,
) -> None:
    version = release_artifacts.release_version()
    with pytest.raises(AssertionError):
        release_artifacts.wheel_record(
            tmp_path / f'sqlaero-{version}-{python}-{abi}-macosx_11_0_arm64.whl')


@pytest.mark.parametrize('tag', ['win32', 'manylinux_2_17_aarch64',
                                'musllinux_1_1_x86_64', 'macosx_12_0_arm64'])
def test_other_platform_baselines_are_not_silently_accepted(tmp_path: Path, tag: str) -> None:
    version = release_artifacts.release_version()
    with pytest.raises(AssertionError):
        release_artifacts.wheel_record(tmp_path / f'sqlaero-{version}-cp313-cp313-{tag}.whl')


@pytest.mark.parametrize('matches_manifest', [True, False])
def test_pypi_download_requires_the_exact_tested_bytes(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, matches_manifest: bool,
) -> None:
    version = release_artifacts.release_version()
    name = f'sqlaero-{version}-cp313-cp313-musllinux_1_2_aarch64.whl'
    destination = tmp_path / 'download'
    manifest = tmp_path / 'manifest.json'
    manifest.write_text(json.dumps({'version': version, 'wheels': [{
        'file': name, 'sha256': hashlib.sha256(b'tested bytes').hexdigest(),
    }]}))

    def pip_download(command: list[str], *, check: bool) -> subprocess.CompletedProcess[str]:
        assert '--only-binary=:all:' in command and f'sqlaero=={version}' in command
        assert not check
        (destination / name).write_bytes(b'tested bytes' if matches_manifest else b'other bytes')
        return subprocess.CompletedProcess(command, 0)

    monkeypatch.setattr(release_artifacts.subprocess, 'run', pip_download)
    output = tmp_path / 'identity.json'
    if matches_manifest:
        release_artifacts.download(version, manifest, destination, output)
        assert json.loads(output.read_text())['file'] == name
    else:
        with pytest.raises(AssertionError, match='differs from the tested bundle'):
            release_artifacts.download(version, manifest, destination, output)
        assert not output.exists()


@pytest.mark.parametrize('reason', ['explicit isolated native MySQL fixture',
                                  'requires explicitly selected owned MySQL fixtures'])
def test_missing_real_database_prerequisites_do_not_pass_release_evidence(
    tmp_path: Path, reason: str,
) -> None:
    junit = tmp_path / 'python-original.xml'
    junit.write_text('<testsuite tests="2" failures="0" errors="0" skipped="1">'
                     '<testcase name="test_pass"/>'
                     '<testcase name="test_real_database">'
                     f'<skipped message="{reason}"/></testcase></testsuite>')
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(junit)


@pytest.mark.parametrize('target', ['windows-x86_64', 'windows-arm64'])
def test_exact_parallel_na_is_accepted_only_for_windows(tmp_path: Path, target: str) -> None:
    junit = tmp_path / 'windows.xml'
    write_skips(junit, PARALLEL_NAMES, 'tests.test_benchmark_parallel', PARALLEL_REASON)
    assert release_artifacts.test_totals(junit, target=target)['skipped'] == 24


@pytest.mark.parametrize('target', [None, 'macos-arm64', 'linux-glibc-x86_64', 'linux-musl-aarch64'])
def test_parallel_na_is_rejected_without_a_windows_record(tmp_path: Path, target: str | None) -> None:
    junit = tmp_path / 'other.xml'
    write_skips(junit, PARALLEL_NAMES, 'tests.test_benchmark_parallel', PARALLEL_REASON)
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(junit, target=target)


@pytest.mark.parametrize(('name', 'classname', 'reason'), [
    ('test_parallel_unknown', 'tests.test_benchmark_parallel', PARALLEL_REASON),
    ('test_real_database', 'tests.test_public_connection', PARALLEL_REASON),
    (PARALLEL_NAMES[0], 'tests.test_public_connection', PARALLEL_REASON),
    (PARALLEL_NAMES[0], 'tests.test_benchmark_parallel', 'requires owned MySQL fixtures'),
    (PARALLEL_NAMES[0], 'tests.test_benchmark_parallel', PARALLEL_REASON + ' changed'),
    (UNIX_NAME, 'tests.test_public_connection', UNIX_REASON),
])
def test_unknown_or_mislabeled_windows_skip_is_rejected(
    tmp_path: Path, name: str, classname: str, reason: str,
) -> None:
    junit = tmp_path / 'bad.xml'
    write_skips(junit, (name,), classname, reason)
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(junit, target='windows-arm64')


def test_duplicate_na_cannot_replace_another_required_case(tmp_path: Path) -> None:
    junit = tmp_path / 'duplicate.xml'
    write_skips(junit, (PARALLEL_NAMES[0],) * 2, 'tests.test_benchmark_parallel', PARALLEL_REASON)
    with pytest.raises(AssertionError, match='Duplicate skipped requirement'):
        release_artifacts.test_totals(junit, target='windows-x86_64')


@pytest.mark.parametrize('target', [None, 'macos-arm64', 'linux-glibc-aarch64'])
def test_exact_unix_socket_na_remains_accepted(tmp_path: Path, target: str | None) -> None:
    junit = tmp_path / 'unix.xml'
    write_skips(junit, (UNIX_NAME,), 'tests.test_public_connection', UNIX_REASON)
    assert release_artifacts.test_totals(junit, target=target)['skipped'] == 1


def prepare_manifest(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, windows_count: int, unix_count: int,
    native_evidence: str, python: str = 'cp313', abi: str = 'cp313', providers: bool = False,
) -> tuple[Path, Path]:
    version = release_artifacts.release_version()
    distribution = tmp_path / 'dist'
    distribution.mkdir()
    sdist = distribution / f'sqlaero-{version}.tar.gz'
    sdist.write_bytes(b'canonical source fixture')
    identities = tmp_path / 'identities'
    records: dict[str, dict[str, object]] = {}
    monkeypatch.setattr(release_artifacts, 'PLATFORMS', ('windows-x86_64', 'macos-arm64'))
    monkeypatch.setattr(release_artifacts, 'PYTHONS', ('cp313',))
    monkeypatch.setattr(release_artifacts, 'RUNTIMES', ((python, abi),))
    free = abi.endswith('t')
    for target in ('windows-x86_64', 'macos-arm64'):
        filename = f'{target}.whl'
        (distribution / filename).write_bytes(b'wheel fixture')
        row: dict[str, object] = {'file': filename, 'platform': target, 'python': python,
                                  'abi': abi, 'sha256': 'wheel', 'native_sha256': 'native'}
        records[filename] = row
        folder = identities / target
        folder.mkdir(parents=True)
        for kind in ('original', 'sdist'):
            identity = {**row, 'kind': kind, 'source_commit': 'frozen-source',
                        'sdist_sha256': release_artifacts.digest(sdist),
                        'free_threaded': free, 'gil_enabled': not free}
            native_notices = folder / f'{kind}-notices.json'
            # This test independently fixes the two native targets, not a
            # production-table lookup used to generate its own expectation.
            rust_target = ('x86_64-pc-windows-msvc' if target.startswith('windows-')
                           else 'aarch64-apple-darwin')
            native_record: dict[str, object] = {
                'graphs': {rust_target: [['example', '1.0.0']]},
                'cargo_lock_sha256': 'frozen-lock',
                'license_files': release_artifacts.license_materials()}
            if target == 'macos-arm64' and kind == 'original':
                if native_evidence == 'wrong-target':
                    native_record['graphs'] = {'x86_64-apple-darwin': [['example', '1.0.0']]}
                elif native_evidence == 'wrong-material':
                    native_record['license_files'] = {}
                elif native_evidence == 'wrong-lock':
                    native_record['cargo_lock_sha256'] = 'another-lock'
            native_notices.write_text(json.dumps(native_record))
            identity.update(cargo_lock_sha256='frozen-lock',
                            production_notices_sha256=release_artifacts.digest(native_notices))
            if target == 'macos-arm64' and kind == 'original':
                if native_evidence == 'missing':
                    native_notices.unlink()
                elif native_evidence == 'changed-after-recording':
                    with native_notices.open('a') as stream:
                        stream.write(' ')
            (folder / f'{kind}-wheel-identity.json').write_text(json.dumps(identity))
            if providers:
                report: dict[str, object] = {'platform': target, 'free_threaded': free, 'unavailable': {}}
                (folder / f'{kind}-providers.json').write_text(json.dumps(report))
            names = PARALLEL_NAMES[:windows_count] if target.startswith('windows-') else (UNIX_NAME,)[:unix_count]
            write_skips(folder / f'python-{kind}.xml', names,
                        'tests.test_benchmark_parallel' if target.startswith('windows-')
                        else 'tests.test_public_connection',
                        PARALLEL_REASON if target.startswith('windows-') else UNIX_REASON, release_artifacts.RELEASE_CASES)

    def wheel_record(path: Path) -> dict[str, object]:
        return records[path.name]

    def sdist_record(path: Path) -> dict[str, object]:
        return {'file': path.name, 'sha256': release_artifacts.digest(path),
                'bytes': path.stat().st_size, 'license_file_count': 3}

    monkeypatch.setattr(release_artifacts, 'wheel_record', wheel_record)
    monkeypatch.setattr(release_artifacts, 'sdist_record', sdist_record)
    return distribution, identities


@pytest.mark.parametrize('abi', ['cp314', 'cp314t'])
@pytest.mark.parametrize('kind', ['original', 'sdist'])
@pytest.mark.parametrize('damage', ['provider', 'identity', 'both'])
@pytest.mark.usefixtures('synthetic_license_materials')
def test_manifest_rejects_inconsistent_abi_evidence(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, abi: str, kind: str, damage: str,
) -> None:
    distribution, identities = prepare_manifest(tmp_path, monkeypatch, 24, 1, 'valid', 'cp314', abi, providers=True)
    output = tmp_path / 'manifest.json'
    release_artifacts.manifest(distribution, identities, output, free_threaded=True)
    folder = identities / 'macos-arm64'
    if damage in ('provider', 'both'):
        provider = folder / f'{kind}-providers.json'
        report = json.loads(provider.read_text())
        report['free_threaded'] = not report['free_threaded']
        provider.write_text(json.dumps(report))
    if damage in ('identity', 'both'):
        path = folder / f'{kind}-wheel-identity.json'
        identity = json.loads(path.read_text())
        identity['free_threaded'] = not identity['free_threaded']
        identity['gil_enabled'] = not identity['gil_enabled']
        path.write_text(json.dumps(identity))
    with pytest.raises(AssertionError):
        release_artifacts.manifest(distribution, identities, output, free_threaded=True)


@pytest.mark.parametrize(('windows_count', 'unix_count', 'accepted'), [
    (24, 1, True), (23, 1, False), (24, 0, False),
])
@pytest.mark.parametrize('native_evidence', [
    'valid', 'missing', 'wrong-target', 'wrong-material', 'wrong-lock', 'changed-after-recording',
])
@pytest.mark.usefixtures('synthetic_license_materials')
def test_manifest_requires_platform_specific_na_counts(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
    windows_count: int, unix_count: int, accepted: bool,
    native_evidence: str,
) -> None:
    distribution, identities = prepare_manifest(tmp_path, monkeypatch, windows_count, unix_count, native_evidence)
    output = tmp_path / 'manifest.json'
    if accepted and native_evidence == 'valid':
        release_artifacts.manifest(distribution, identities, output)
        result = json.loads(output.read_text())
        assert {row['platform']: row['tests']['skipped'] for row in result['evidence']} == {
            'windows-x86_64': 24, 'macos-arm64': 1}
    else:
        with pytest.raises(AssertionError):
            release_artifacts.manifest(distribution, identities, output)
        assert not output.exists()


def test_known_provider_collection_gap_needs_its_actual_capability_report(tmp_path: Path) -> None:
    from xml.etree import ElementTree
    report = tmp_path / 'tests.xml'
    write_skips(report, (UNIX_NAME,), 'tests.test_public_connection', UNIX_REASON)
    tree = ElementTree.parse(report)
    suite = tree.getroot()
    suite.set('tests', '3')
    suite.set('skipped', '2')
    case = ElementTree.SubElement(suite, 'testcase', classname='', name='tests.test_polars_input')
    ElementTree.SubElement(case, 'skipped', message='collection skipped')
    tree.write(report)
    with pytest.raises(AssertionError):
        release_artifacts.test_totals(report, 'macos-arm64')
    capabilities = tmp_path / 'providers.json'
    capabilities.write_text(json.dumps({'platform': 'macos-arm64', 'free_threaded': True,
        'unavailable': {'polars': 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI'}}))
    assert release_artifacts.test_totals(report, 'macos-arm64', capabilities)['skipped'] == 2
    collection = suite.find("testcase[@name='tests.test_polars_input']")
    assert collection is not None
    collection.set('name', 'tests.test_pandas_input')
    tree.write(report)
    with pytest.raises(AssertionError):
        release_artifacts.test_totals(report, 'macos-arm64', capabilities)


def test_provider_gap_cannot_relax_a_gil_runtime_or_baseline_requirement(tmp_path: Path) -> None:
    report = tmp_path / 'tests.xml'
    write_skips(report, (UNIX_NAME,), 'tests.test_public_connection', UNIX_REASON)
    capabilities = tmp_path / 'providers.json'
    capabilities.write_text(json.dumps({'platform': 'macos-arm64', 'free_threaded': False,
        'unavailable': {'polars': 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI'}}))
    with pytest.raises(AssertionError):
        release_artifacts.test_totals(report, 'macos-arm64', capabilities)
    capabilities.write_text(json.dumps({'platform': 'macos-arm64', 'free_threaded': True, 'unavailable': {}}))
    write_skips(report, (), 'tests.test_public_connection', UNIX_REASON)
    with pytest.raises(AssertionError):
        release_artifacts.test_totals(report, 'macos-arm64', capabilities)


def test_real_license_materials_cover_every_original_file() -> None:
    root = release_artifacts.ROOT
    materials = release_artifacts.license_materials()
    originals = {path.relative_to(root).as_posix() for path in (root / 'licenses/third-party').rglob('*')
                 if path.is_file()}
    assert originals and set(materials) == originals | {'LICENSE', 'THIRD_PARTY_NOTICES.md'}
    assert materials['LICENSE'] == hashlib.sha256((root / 'LICENSE').read_bytes()).hexdigest()


def test_columnar_release_cases_are_collected(tmp_path: Path) -> None:
    """Collect every release exception in one isolated pytest session."""
    target = 'windows-arm64'
    expected = set(release_artifacts.allowed_skips('macos-arm64', None))
    for free in (False, True):
        gaps = {'pyarrow': 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64'}
        if free:
            gaps['polars'] = 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI'
        capabilities = {
            'platform': target, 'free_threaded': free, 'unavailable': gaps,
            'has_os_mkfifo': False, 'has_socket_af_unix': False,
        }
        for internal in (False, True):
            expected.update(release_artifacts.allowed_skips(target, capabilities, probes=internal))
    modules = {module or node for module, node in expected}
    modules.update(module for module, _ in release_artifacts.RELEASE_CASES | release_artifacts.PROBE_CASES)
    required = release_artifacts.REQUIRED_INPUT_COLLECTION
    assert all(('', module) not in expected for module in required)
    modules.update(required)
    paths = sorted(module.replace('.', '/') + '.py' for module in modules)
    export = tmp_path / 'collection.json'
    script = """
import json, pytest, sys
from pathlib import Path

class Export:
    def __init__(self):
        self.skipped = []
        self.nodes = []
        self.probes = []

    def pytest_itemcollected(self, item):
        self.nodes.append(item.nodeid)
        if item.get_closest_marker('internal_probe') is not None:
            self.probes.append(item.nodeid)

    def pytest_collectreport(self, report):
        if report.skipped:
            self.skipped.append([report.nodeid, *report.longrepr])

    def pytest_collection_finish(self, session):
        results = {'nodes': self.nodes, 'probes': self.probes, 'skipped': self.skipped,
                   'selected': [item.nodeid for item in session.items]}
        Path(sys.argv[1]).write_text(json.dumps(results))

sys.exit(pytest.main(sys.argv[2:], plugins=[Export()]))
"""
    result = subprocess.run(
        [sys.executable, '-B', '-c', script, str(export), '--collect-only', '-q',
         '-o', 'addopts=', '-o', f'cache_dir={tmp_path / "cache"}', *paths],
        env={**os.environ, 'PYTEST_ADDOPTS': ''}, timeout=90,
        cwd=release_artifacts.ROOT, capture_output=True, text=True,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    collected = json.loads(export.read_text())
    nodes: set[str] = set(collected['nodes'])
    assert len(nodes) == len(collected['nodes'])
    probes = set[str](collected['probes'])
    selected = nodes - probes
    assert set(collected['selected']) == selected

    def node_ids(cases: set[tuple[str, str]]) -> set[str]:
        return {module.replace('.', '/') + '.py::' + name for module, name in cases}

    release = node_ids(release_artifacts.RELEASE_CASES)
    assert probes == node_ids(release_artifacts.PROBE_CASES)
    assert not probes & release
    assert release <= nodes
    assert {node for node in nodes if node.startswith('tests/test_async_')} == {
        node for node in probes | release if node.startswith('tests/test_async_')}
    files = {node.split('::')[0] for node in nodes}
    # A local checkout may lack any optional backend. Verify pytest's actual
    # skip site and cause without granting these exceptions to release builds.
    skipped: set[str] = set()
    for path, source, line, reason in collected['skipped']:
        module_path = release_artifacts.ROOT / path
        assert module_path.samefile(source)
        imports = ast.parse(module_path.read_bytes()).body
        statement = next(item for item in imports if item.lineno == line)
        assert isinstance(statement, (ast.Assign, ast.Expr))
        call = statement.value
        assert isinstance(call, ast.Call) and ast.unparse(call.func) == 'pytest.importorskip'
        assert isinstance(call.args[0], ast.Constant)
        provider = call.args[0].value
        module = path.removesuffix('.py').replace('/', '.')
        if module in required:
            assert provider == required[module]
        assert provider in ('numpy', 'pandas', 'pyarrow', 'polars') and find_spec(provider) is None
        assert reason == f"Skipped: could not import '{provider}': No module named '{provider}'"
        skipped.add(path)
    assert not files.intersection(skipped)
    assert files | skipped == set(paths)
    for module, name in sorted(expected):
        path = (module or name).replace('.', '/') + '.py'
        if module and path not in skipped:
            assert f'{path}::{name}' in nodes, (path, name)
    assert {node for node in nodes if node.startswith('tests/test_benchmark_parallel.py::')} == {
        f'tests/test_benchmark_parallel.py::{name}' for name in PARALLEL_NAMES}


@pytest.mark.parametrize('free', [False, True])
def test_deep_arrow_schema_requires_the_windows_arm64_pyarrow_gap(tmp_path: Path, free: bool) -> None:
    cases = [('tests.test_shared_pandas_schema', f'test_deep_arrow_schema_uses_the_current_pandas_target[{kind}]',
              "could not import 'pyarrow': No module named 'pyarrow'") for kind in ('frame', 'multi')]
    gaps = {'pyarrow': 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64'}
    if free:
        gaps['polars'] = 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI'
    report, capabilities = feature_report(tmp_path, 'windows-arm64', free, cases, gaps)
    assert release_artifacts.test_totals(report, 'windows-arm64', capabilities)['skipped'] == 26
    report, capabilities = feature_report(tmp_path, 'windows-arm64', free, cases)
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, 'windows-arm64', capabilities)


def test_missing_polars_module_precludes_individual_c_array_skips() -> None:
    target = 'windows-arm64'
    allowed = release_artifacts.allowed_skips(target, {
        'platform': target, 'free_threaded': True,
        'unavailable': release_artifacts.provider_gaps(target, True),
    })
    assert allowed['', 'tests.test_polars_input'] == 'collection skipped'
    assert all(module != 'tests.test_polars_input' for module, _ in allowed)


def test_joint_provider_observation_gap_is_limited_to_its_five_real_cases(tmp_path: Path) -> None:
    from xml.etree import ElementTree
    report = tmp_path / 'tests.xml'
    write_skips(report, PARALLEL_NAMES, 'tests.test_benchmark_parallel', PARALLEL_REASON)
    tree = ElementTree.parse(report)
    root = tree.getroot()
    for mode in ('success', 'early-schema-failure', 'repeat-consumption',
                 'cached-dictionary-success', 'cached-dictionary-encoding-failure'):
        case = ElementTree.SubElement(root, 'testcase', classname='tests.test_polars_input',
            name=f'test_c_array_consumption_owns_both_releases_on_every_exit[{mode}]')
        ElementTree.SubElement(case, 'skipped', message='C Array release observation needs both optional providers')
    root.set('tests', '30')
    root.set('skipped', '29')
    tree.write(report)
    capabilities = tmp_path / 'providers.json'
    capabilities.write_text(json.dumps({'platform': 'windows-arm64', 'free_threaded': False,
        'unavailable': {'pyarrow': 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64'}}))
    assert release_artifacts.test_totals(report, 'windows-arm64', capabilities)['skipped'] == 29
    root.findall('testcase')[-1].set('name', 'test_unrelated_polars_behavior')
    tree.write(report)
    with pytest.raises(AssertionError):
        release_artifacts.test_totals(report, 'windows-arm64', capabilities)


def feature_report(
    tmp_path: Path, target: str, free: bool,
    cases: list[tuple[str, str, str]], unavailable: dict[str, str] | None = None,
) -> tuple[Path, Path]:
    """Add exact new cases to the platform baseline observations."""
    from xml.etree import ElementTree
    report = tmp_path / 'features.xml'
    if target.startswith('windows-'):
        write_skips(report, PARALLEL_NAMES, 'tests.test_benchmark_parallel', PARALLEL_REASON)
    else:
        write_skips(report, (UNIX_NAME,), 'tests.test_public_connection', UNIX_REASON)
    tree = ElementTree.parse(report)
    suite = tree.getroot()
    for classname, name, reason in cases:
        case = ElementTree.SubElement(suite, 'testcase', classname=classname, name=name)
        ElementTree.SubElement(case, 'skipped', message=reason)
    count = len(suite.findall('testcase'))
    suite.set('tests', str(count))
    suite.set('skipped', str(count - 1))
    tree.write(report)
    capabilities = tmp_path / 'providers.json'
    capabilities.write_text(json.dumps({'platform': target, 'free_threaded': free,
                                        'unavailable': unavailable or {}}))
    return report, capabilities


@pytest.mark.parametrize('free', [False, True])
def test_nogil_observations_are_na_only_for_a_confirmed_ordinary_abi(tmp_path: Path, free: bool) -> None:
    names = release_artifacts.NOGIL_ONLY_NA
    report, capabilities = feature_report(tmp_path, 'macos-arm64', free,
        [('tests.test_streaming_nogil', name, 'requires a verified GIL-disabled package') for name in names])
    if free:
        with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
            release_artifacts.test_totals(report, 'macos-arm64', capabilities)
    else:
        assert release_artifacts.test_totals(report, 'macos-arm64', capabilities)['skipped'] == 14


@pytest.mark.parametrize('free', [False, True])
@pytest.mark.parametrize('target', ['windows-x86_64', 'windows-arm64'])
def test_tls_unix_na_is_exact_on_both_windows_abis(tmp_path: Path, target: str, free: bool) -> None:
    names = release_artifacts.WINDOWS_TLS_UNIX_NA
    report, capabilities = feature_report(tmp_path, target, free,
        [('tests.test_tls_expansion', name, 'Unix socket transport is unavailable') for name in names])
    assert release_artifacts.test_totals(report, target, capabilities)['skipped'] == 28


@pytest.mark.parametrize(('classname', 'name', 'reason'), [
    ('tests.test_callproc_cursor', 'test_database_identifier_with_backtick_when_fixture_privilege_allows[84]', 'CREATE DATABASE unavailable: OperationalError code=1044'),
    ('tests.test_callproc_cursor', 'test_server_slot_values_are_cleared_and_names_reused_without_touching_user_vars[False-84]', 'performance_schema variable inspection unavailable: OperationalError code=1142'),
    ('tests.test_callproc_cursor', 'test_pure_in', 'pre-API installed build: callproc/output property not registered'),
    ('tests.test_streaming_nogil', 'test_unapproved_nogil_case', 'requires a verified GIL-disabled package'),
    ('tests.test_streaming_nogil', 'test_native_identity_retains_a_disabled_gil', 'requires a verified GIL-disabled package changed'),
    ('tests.test_callproc_concurrency', 'test_parallel_call', 'requires a verified GIL-disabled package'),
])
def test_feature_na_never_hides_permissions_missing_api_or_unrelated_concurrency(
    tmp_path: Path, classname: str, name: str, reason: str,
) -> None:
    report, capabilities = feature_report(tmp_path, 'windows-arm64', False, [(classname, name, reason)])
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, 'windows-arm64', capabilities)


@pytest.mark.parametrize('missing', [False, True])
def test_new_arrow_cases_require_the_existing_windows_arm64_provider_declaration(tmp_path: Path, missing: bool) -> None:
    cases = [(module, name) for module, name in release_artifacts.FEATURE_PROVIDER_NA['pyarrow']
             if module in {'tests.test_batch_planning', 'tests.test_escape_projection',
                           'tests.test_native_row_binding'}]
    unavailable = {'pyarrow': 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64'} if missing else {}
    report, capabilities = feature_report(tmp_path, 'windows-arm64', False,
        [(module, name, "could not import 'pyarrow': No module named 'pyarrow'") for module, name in cases], unavailable)
    if missing:
        assert release_artifacts.test_totals(report, 'windows-arm64', capabilities)['skipped'] == 31
    else:
        with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
            release_artifacts.test_totals(report, 'windows-arm64', capabilities)


def test_feature_na_needs_its_platform_and_real_abi_evidence(tmp_path: Path) -> None:
    case = ('tests.test_tls_expansion', 'test_default_plain_unix_connection_retains_no_tls_snapshot',
            'Unix socket transport is unavailable')
    report, capabilities = feature_report(tmp_path, 'macos-arm64', False, [case])
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, 'macos-arm64', capabilities)
    report, _ = feature_report(tmp_path, 'windows-arm64', False, [case])
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, 'windows-arm64')


def test_new_polars_case_is_na_only_for_the_declared_free_threaded_gap(tmp_path: Path) -> None:
    case = ('tests.test_native_row_binding', 'test_native_rows_consume_provider_columns_directly[polars]',
            "could not import 'polars': No module named 'polars'")
    report, capabilities = feature_report(tmp_path, 'macos-arm64', True, [case],
        {'polars': 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI'})
    assert release_artifacts.test_totals(report, 'macos-arm64', capabilities)['skipped'] == 2
    report, capabilities = feature_report(tmp_path, 'macos-arm64', False, [case])
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, 'macos-arm64', capabilities)


@pytest.mark.parametrize('free', [False, True])
@pytest.mark.parametrize('target', ['macos-arm64', 'windows-arm64', 'linux-glibc-x86_64'])
def test_resource_nogil_cases_are_na_only_for_a_confirmed_ordinary_abi(
    tmp_path: Path, target: str, free: bool,
) -> None:
    cases = [(module, name, 'requires a verified GIL-disabled package')
             for module, name in release_artifacts.RESOURCE_NOGIL_ONLY_NA]
    report, capabilities = feature_report(tmp_path, target, free, cases)
    if free:
        with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
            release_artifacts.test_totals(report, target, capabilities)
    else:
        baseline = len(PARALLEL_NAMES) if target.startswith('windows-') else 1
        assert release_artifacts.test_totals(report, target, capabilities)['skipped'] == baseline + 2


@pytest.mark.parametrize(('module', 'name', 'reason'), [
    ('tests.test_streaming_nogil',
     'test_nogil_paused_prepared_rows_keep_atomic_ownership_during_concurrent_gc[84]',
     'requires a verified GIL-disabled package changed'),
    ('tests.test_streaming_nogil',
     'test_nogil_paused_prepared_rows_keep_atomic_ownership_during_concurrent_gc[97]',
     'requires explicitly selected owned MySQL fixtures'),
    ('tests.test_streaming_nogil',
     'test_nogil_paused_prepared_rows_keep_atomic_ownership_during_concurrent_gc[98]',
     'requires a verified GIL-disabled package'),
    ('tests.test_streaming_resource_combinations',
     'test_nogil_paused_prepared_rows_keep_atomic_ownership_during_concurrent_gc[84]',
     'requires a verified GIL-disabled package'),
    ('tests.test_streaming_nogil', 'test_unknown_resource_skip',
     'requires a verified GIL-disabled package'),
])
def test_resource_nogil_na_rejects_wrong_reason_module_or_unknown_case(
    tmp_path: Path, module: str, name: str, reason: str,
) -> None:
    report, capabilities = feature_report(tmp_path, 'macos-arm64', False, [(module, name, reason)])
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, 'macos-arm64', capabilities)


@pytest.mark.parametrize('invalid_free', [0, 1, None, 'False'])
def test_resource_nogil_na_requires_an_exact_boolean_abi_declaration(
    tmp_path: Path, invalid_free: object,
) -> None:
    case = ('tests.test_streaming_nogil',
            'test_nogil_paused_prepared_rows_keep_atomic_ownership_during_concurrent_gc[84]',
            'requires a verified GIL-disabled package')
    report, capabilities = feature_report(tmp_path, 'macos-arm64', False, [case])
    payload = json.loads(capabilities.read_text())
    payload['free_threaded'] = invalid_free
    capabilities.write_text(json.dumps(payload))
    with pytest.raises(AssertionError):
        release_artifacts.test_totals(report, 'macos-arm64', capabilities)


@pytest.mark.parametrize(('provider', 'name'), [
    ('pyarrow', 'test_optional_aware_cells_reject_non_utc_hint_before_target_send[arrow_array-False-84]'),
    ('pyarrow', 'test_optional_all_null_timezone_columns_still_write_sql_null[arrow_batch-True-97]'),
    ('pyarrow', 'test_optional_aware_cells_reject_an_unconfirmed_system_timezone_hint[arrow_table-True-84]'),
    ('pyarrow', 'test_optional_naive_or_unrelated_hint_does_not_create_a_timezone_refusal[aware_non_timezone-pandas_arrow-False-97]'),
    ('pyarrow', 'test_optional_naive_or_unrelated_hint_does_not_create_a_timezone_refusal[naive_non_utc-arrow_table-True-84]'),
    ('polars', 'test_optional_aware_cells_reject_non_utc_hint_before_target_send[polars_series-False-84]'),
    ('polars', 'test_optional_all_null_timezone_columns_still_write_sql_null[polars_table-True-97]'),
    ('polars', 'test_optional_naive_or_unrelated_hint_does_not_create_a_timezone_refusal[naive_non_utc-polars_table-True-84]'),
])
@pytest.mark.parametrize('declared', [False, True])
def test_optional_time_context_na_requires_the_real_provider_gap(
    tmp_path: Path, provider: str, name: str, declared: bool,
) -> None:
    target = 'windows-arm64' if provider == 'pyarrow' else 'macos-arm64'
    free = provider == 'polars'
    gap = ('NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64' if provider == 'pyarrow'
           else 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI')
    reason = f"could not import '{provider}': No module named '{provider}'"
    report, capabilities = feature_report(tmp_path, target, free,
        [('tests.test_binding_time_context_optional', name, reason)],
        {provider: gap} if declared else {})
    if declared:
        expected = len(PARALLEL_NAMES) + 1 if target.startswith('windows-') else 2
        assert release_artifacts.test_totals(report, target, capabilities)['skipped'] == expected
    else:
        with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
            release_artifacts.test_totals(report, target, capabilities)


@pytest.mark.parametrize(('module', 'name', 'reason'), [
    ('tests.test_binding_time_context_optional',
     'test_optional_all_null_timezone_columns_still_write_sql_null[arrow_table-False-84]',
     'pre-API installed build: UTC guard unavailable'),
    ('tests.test_binding_time_context_optional',
     'test_optional_aware_cells_reject_non_utc_hint_before_target_send[arrow_scalar-True-84]',
     "could not import 'pyarrow': No module named 'pyarrow'"),
    ('tests.test_other_optional_module',
     'test_optional_aware_cells_reject_non_utc_hint_before_target_send[arrow_array-False-84]',
     "could not import 'pyarrow': No module named 'pyarrow'"),
    ('tests.test_binding_time_context_optional',
     'test_optional_all_null_timezone_columns_still_write_sql_null[arrow_table-False-84]',
     "could not import 'polars': No module named 'polars'"),
])
def test_optional_time_context_na_rejects_unknown_cases_or_non_import_failures(
    tmp_path: Path, module: str, name: str, reason: str,
) -> None:
    report, capabilities = feature_report(tmp_path, 'windows-arm64', False, [(module, name, reason)],
        {'pyarrow': 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64'})
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, 'windows-arm64', capabilities)


def test_optional_time_context_polars_gap_cannot_apply_to_an_ordinary_abi(tmp_path: Path) -> None:
    case = ('tests.test_binding_time_context_optional',
            'test_optional_aware_cells_reject_non_utc_hint_before_target_send[polars_table-False-84]',
            "could not import 'polars': No module named 'polars'")
    report, capabilities = feature_report(tmp_path, 'macos-arm64', False, [case],
        {'polars': 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI'})
    with pytest.raises(AssertionError):
        release_artifacts.test_totals(report, 'macos-arm64', capabilities)


@pytest.mark.parametrize(('mkfifo', 'af_unix'), [(False, False), (False, True), (True, False), (True, True)])
def test_provider_report_records_the_two_actual_runtime_primitives(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, mkfifo: bool, af_unix: bool,
) -> None:
    import sysconfig
    from types import SimpleNamespace

    identity = tmp_path / 'identity.json'
    identity.write_text(json.dumps({'platform': 'windows-arm64',
        'free_threaded': bool(sysconfig.get_config_var('Py_GIL_DISABLED'))}))
    output = tmp_path / 'providers.json'
    versions = {'numpy': '2.5.4', 'pandas': '3.1.0', 'pyarrow': '26.0.0', 'polars': '2.1.0'}

    def install(command: list[str], *, check: bool) -> None:
        assert check
        Path(command[command.index('--report') + 1]).write_text('{"install": []}')

    def provider(name: str) -> SimpleNamespace:
        return SimpleNamespace(__version__=versions[name])

    def absent(_name: str) -> None:
        return None

    # The package install/import is outside this metadata unit. Simulate only
    # its existing successful handoff; no network or optional module is loaded.
    monkeypatch.setattr(release_artifacts, 'subprocess', SimpleNamespace(run=install))
    monkeypatch.setattr(release_artifacts, 'import_module', provider)
    monkeypatch.setattr('importlib.util.find_spec', absent)
    monkeypatch.setattr(release_artifacts, 'os', SimpleNamespace(mkfifo=None) if mkfifo else SimpleNamespace())
    monkeypatch.setattr(release_artifacts, 'socket', SimpleNamespace(AF_UNIX=None) if af_unix else SimpleNamespace())
    release_artifacts.prepare_providers(identity, output)
    recorded = json.loads(output.read_text())
    assert recorded['has_os_mkfifo'] is mkfifo
    assert recorded['has_socket_af_unix'] is af_unix


@pytest.mark.parametrize('target', ['windows-x86_64', 'windows-arm64'])
@pytest.mark.parametrize('free', [False, True])
@pytest.mark.parametrize('missing', ['fifo', 'socket', 'both'])
def test_windows_ca_primitive_na_requires_independent_missing_runtime_facts(
    tmp_path: Path, target: str, free: bool, missing: str,
) -> None:
    cases = [
        ('tests.test_tls_material_boundaries',
         f'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[{kind}-{source}]',
         f'CPython does not expose {primitive}')
        for kind, primitive in [('fifo', 'os.mkfifo'), ('socket', 'socket.AF_UNIX')]
        for source in ('file', 'dir')
        if missing in (kind, 'both')
    ]
    report, capabilities = feature_report(tmp_path, target, free, cases)
    payload = json.loads(capabilities.read_text())
    payload.update(has_os_mkfifo=missing not in ('fifo', 'both'),
                   has_socket_af_unix=missing not in ('socket', 'both'))
    capabilities.write_text(json.dumps(payload))
    assert release_artifacts.test_totals(report, target, capabilities)['skipped'] == len(PARALLEL_NAMES) + len(cases)


@pytest.mark.parametrize(('kind', 'primitive', 'field'), [
    ('fifo', 'os.mkfifo', 'has_os_mkfifo'), ('socket', 'socket.AF_UNIX', 'has_socket_af_unix'),
])
@pytest.mark.parametrize('observed', [True, 0, None, 'False'])
def test_ca_primitive_na_needs_its_own_exact_false_runtime_fact(
    tmp_path: Path, kind: str, primitive: str, field: str, observed: object,
) -> None:
    case = ('tests.test_tls_material_boundaries',
        f'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[{kind}-file]',
        f'CPython does not expose {primitive}')
    report, capabilities = feature_report(tmp_path, 'windows-arm64', False, [case])
    payload = json.loads(capabilities.read_text())
    payload.update(has_os_mkfifo=False, has_socket_af_unix=False)
    payload[field] = observed
    capabilities.write_text(json.dumps(payload))
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, 'windows-arm64', capabilities)


@pytest.mark.parametrize(('module', 'name', 'reason'), [
    ('tests.test_tls_expansion',
     'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[fifo-file]',
     'CPython does not expose os.mkfifo'),
    ('tests.test_tls_material_boundaries',
     'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[fifo-unknown]',
     'CPython does not expose os.mkfifo'),
    ('tests.test_tls_material_boundaries',
     'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[socket-file]',
     'CPython does not expose os.mkfifo'),
    ('tests.test_tls_material_boundaries',
     'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[fifo-file]',
     'CPython does not expose socket.AF_UNIX'),
    ('tests.test_tls_material_boundaries',
     'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[fifo-dir]',
     'requires POSIX FIFO and Unix socket file objects'),
    ('tests.test_tls_material_boundaries',
     'test_actual_unreadable_ca_preserves_permission_error_and_member_path[file]',
     'root cannot establish this test account permission boundary'),
])
def test_ca_primitive_na_rejects_wrong_nodes_reasons_and_permission_skips(
    tmp_path: Path, module: str, name: str, reason: str,
) -> None:
    report, capabilities = feature_report(tmp_path, 'windows-arm64', False, [(module, name, reason)])
    payload = json.loads(capabilities.read_text())
    payload.update(has_os_mkfifo=False, has_socket_af_unix=False)
    capabilities.write_text(json.dumps(payload))
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, 'windows-arm64', capabilities)


@pytest.mark.parametrize('target', ['macos-arm64', 'linux-glibc-x86_64', 'linux-musl-aarch64'])
@pytest.mark.parametrize(('kind', 'primitive'), [('fifo', 'os.mkfifo'), ('socket', 'socket.AF_UNIX')])
def test_ca_primitive_na_never_applies_to_non_windows_targets(
    tmp_path: Path, target: str, kind: str, primitive: str,
) -> None:
    case = ('tests.test_tls_material_boundaries',
        f'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[{kind}-file]',
        f'CPython does not expose {primitive}')
    report, capabilities = feature_report(tmp_path, target, False, [case])
    payload = json.loads(capabilities.read_text())
    payload.update(has_os_mkfifo=False, has_socket_af_unix=False)
    capabilities.write_text(json.dumps(payload))
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, target, capabilities)


def test_ca_primitive_na_requires_an_actual_runtime_report(tmp_path: Path) -> None:
    case = ('tests.test_tls_material_boundaries',
        'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[fifo-file]',
        'CPython does not expose os.mkfifo')
    report, _ = feature_report(tmp_path, 'windows-arm64', False, [case])
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, 'windows-arm64')


@pytest.mark.parametrize('damage', ['missing', 'changed', 'undeclared'])
def test_actual_wheel_members_cannot_omit_change_or_hide_license_material(
    tmp_path: Path, synthetic_license_materials: dict[str, bytes], damage: str,
) -> None:
    version = release_artifacts.release_version()
    wheel = tmp_path / f'sqlaero-{version}-cp313-cp313-macosx_11_0_arm64.whl'
    missing = 'licenses/third-party/example-1.0.0/LICENSE'
    with ZipFile(wheel, 'w') as archive:
        archive.writestr('sqlaero/_sqlaero.so', b'non-executable format fixture')
        archive.writestr(f'sqlaero-{version}.dist-info/METADATA',
            distribution_metadata()
            + ''.join(f'License-File: {name}\n' for name in synthetic_license_materials
                      if not (damage == 'undeclared' and name == missing)))
        for name, raw in synthetic_license_materials.items():
            if damage == 'missing' and name == missing:
                continue
            archive.writestr(f'sqlaero-{version}.dist-info/licenses/{name}',
                             b'wrong original text' if damage == 'changed' and name == missing else raw)
    with pytest.raises((AssertionError, KeyError)):
        release_artifacts.wheel_record(wheel)


@pytest.mark.parametrize('damage', ['none', 'missing', 'changed'])
def test_canonical_sdist_contains_the_same_original_license_bytes(
    tmp_path: Path, synthetic_license_materials: dict[str, bytes], damage: str,
) -> None:
    version = release_artifacts.release_version()
    missing = 'licenses/third-party/example-1.0.0/LICENSE'
    root = release_artifacts.ROOT
    guide = 'docs/shared-transcode-json.md'
    members = {**synthetic_license_materials, 'README.md': (root / 'README.md').read_bytes(),
               guide: (root / guide).read_bytes()}
    kit = root / 'licenses/musllinux/libgcc-14.2.0-r6'
    members.update({path.relative_to(root).as_posix(): path.read_bytes() for path in kit.iterdir() if path.is_file()})
    if damage == 'missing':
        del members[missing]
    elif damage == 'changed':
        members[missing] = b'changed copyright'
    package = write_source_fixture(tmp_path, members)
    if damage == 'none':
        record = release_artifacts.sdist_record(package)
        assert record['license_file_count'] == len(synthetic_license_materials)
        assert record['json_guide_sha256'] == hashlib.sha256(members[guide]).hexdigest()
    elif damage == 'missing':
        with pytest.raises(KeyError, match=re.escape(f'sqlaero-{version}/{missing}')):
            release_artifacts.sdist_record(package)
    else:
        with pytest.raises(AssertionError) as error:
            release_artifacts.sdist_record(package)
        assert error.value.args == (('sdist license differs from source', missing),)


@pytest.mark.parametrize('damage', ['none', 'missing-entry', 'missing-text'])
def test_current_production_graph_catches_old_as_well_as_new_notice_omissions(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, damage: str,
) -> None:
    """The prior zerocopy-derive omission must fail without a dependency diff."""
    (tmp_path / 'LICENSE').write_text('project license\n')
    (tmp_path / 'Cargo.toml').write_text('[workspace.package]\nversion="0.2.0-beta.4"\n')
    (tmp_path / 'Cargo.lock').write_text('[[package]]\nname="zerocopy-derive"\nversion="0.8.63"\n')
    notices = ('| Package | Version | Declared license | Original texts |\n'
               '| --- | --- | --- | --- |\n'
               '| example | 1.0.0 | MIT | [LICENSE](licenses/third-party/example-1.0.0/LICENSE) |\n')
    if damage != 'missing-entry':
        notices += ('| zerocopy-derive | 0.8.63 | MIT | '
                    '[LICENSE](licenses/third-party/zerocopy-derive-0.8.63/LICENSE) |\n')
    (tmp_path / 'THIRD_PARTY_NOTICES.md').write_text(notices)
    for name in ('example-1.0.0', 'zerocopy-derive-0.8.63'):
        directory = tmp_path / 'licenses/third-party' / name
        directory.mkdir(parents=True)
        if not (damage == 'missing-text' and name.startswith('zerocopy')):
            (directory / 'LICENSE').write_text('original copyright fixture\n')
    (tmp_path / 'pyproject.toml').write_text('[project]\nversion="0.2.0b4"\n')
    monkeypatch.setattr(release_artifacts, 'ROOT', tmp_path)

    def graph(command: list[str], **kwargs: object) -> subprocess.CompletedProcess[str]:
        assert command[0] == 'cargo' and 'tree' in command and '--locked' in command
        assert command[command.index('--edges') + 1] == 'normal,build'
        return subprocess.CompletedProcess(command, 0,
            'sqlaero-python v0.2.0-beta.4 (/source)\nzerocopy-derive v0.8.63\n', '')

    monkeypatch.setattr(release_artifacts.subprocess, 'run', graph)
    output = tmp_path / 'notices.json'
    if damage == 'none':
        release_artifacts.source_notices(['aarch64-apple-darwin'], output)
        assert json.loads(output.read_text())['union_packages'] == 1
    else:
        with pytest.raises(AssertionError, match='Missing'):
            release_artifacts.source_notices(['aarch64-apple-darwin'], output)
        assert not output.exists()


@pytest.mark.parametrize(('provider', 'function', 'source'), [
    ('pyarrow', 'test_out_requires_literal_none_before_target_send', 'arrow-null'),
    ('pyarrow', 'test_out_requires_literal_none_before_target_send', 'arrow-list-containing-null'),
    ('pyarrow', 'test_out_requires_literal_none_before_target_send', 'arrow-struct-containing-null'),
    ('pyarrow', 'test_out_requires_literal_none_before_target_send', 'arrow-dictionary-list'),
    ('polars', 'test_out_requires_literal_none_before_target_send', 'polars-null'),
    ('polars', 'test_literal_none_out_survives_shared_source_preparation', 'polars-object'),
])
@pytest.mark.parametrize('declared', [False, True])
def test_out_source_cases_can_skip_only_for_the_exact_known_provider_gap(
    tmp_path: Path, provider: str, function: str, source: str, declared: bool,
) -> None:
    target = 'windows-arm64' if provider == 'pyarrow' else 'macos-arm64'
    free = provider == 'polars'
    gap = ('NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64' if provider == 'pyarrow'
           else 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI')
    cases = [('tests.test_callproc_cursor', f'{function}[{label}-{source}-{prepared}-{kind}]',
              f"could not import '{provider}': No module named '{provider}'")
             for label in ('84', '97') for prepared in (False, True)
             for kind in ('Cursor', 'DictCursor', 'SSCursor', 'SSDictCursor')]
    report, capabilities = feature_report(tmp_path, target, free, cases,
                                         {provider: gap} if declared else {})
    if declared:
        baseline = len(PARALLEL_NAMES) if target.startswith('windows-') else 1
        assert release_artifacts.test_totals(report, target, capabilities)['skipped'] == baseline + 16
    else:
        with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
            release_artifacts.test_totals(report, target, capabilities)


@pytest.mark.parametrize(('provider', 'module'), [
    (provider, module) for provider, modules in release_artifacts.PROVIDER_COLLECTION_NA.items()
    for module in sorted(modules)
])
@pytest.mark.parametrize('declared', [False, True])
def test_shared_provider_collection_na_needs_its_actual_platform_and_abi(
    tmp_path: Path, provider: str, module: str, declared: bool,
) -> None:
    target = 'windows-arm64' if provider == 'pyarrow' else 'macos-arm64'
    gap = ('NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64' if provider == 'pyarrow'
           else 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI')
    report, capabilities = feature_report(tmp_path, target, provider == 'polars',
        [('', module, 'collection skipped')], {provider: gap} if declared else {})
    if declared:
        baseline = len(PARALLEL_NAMES) if target.startswith('windows-') else 1
        assert release_artifacts.test_totals(report, target, capabilities)['skipped'] == baseline + 1
    else:
        with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
            release_artifacts.test_totals(report, target, capabilities)


@pytest.mark.parametrize(('module', 'name'), [
    *(('tests.test_async_cursor', f'test_arrow_released_with_retained_traceback[{params}]')
      for params in ('False-False', 'False-True', 'True-False', 'True-True')),
    ('tests.test_shared_pandas_category', 'test_arrow_labels_revisit_previous_chunks_without_python_value_conversion'),
    ('tests.test_shared_pandas_category', 'test_native_labels_keep_random_codes_missing_and_actual_values[string[pyarrow]]'),
    ('tests.test_shared_pandas_multi', 'test_native_arrow_labels_can_revisit_chunks_in_a_multiindex'),
    *(('tests.test_shared_pandas_table',
       f'test_every_approved_array_family_real_subclass_keeps_actual_storage[{kind}]')
      for kind in ('arrow-string', 'arrow')),
    *(('tests.test_shared_pandas_table',
       f'test_every_approved_array_family_distinguishes_empty_from_actual_missing_positions[{missing}-{kind}]')
      for kind in ('arrow-string', 'arrow') for missing in ('empty', 'all-null')),
    *(('tests.test_shared_pandas_table',
       f'test_pandas_arrow_storage_preserves_actual_target_value_and_shape[{kind}]')
      for kind in ('decimal', 'zero', 'int', 'string-chunks', 'binary', 'struct')),
])
@pytest.mark.parametrize('declared', [False, True])
def test_shared_arrow_case_na_needs_the_fixed_provider_gap(
    tmp_path: Path, module: str, name: str, declared: bool,
) -> None:
    reason = "could not import 'pyarrow': No module named 'pyarrow'"
    report, capabilities = feature_report(tmp_path, 'windows-arm64', False,
        [(module, name, reason)],
        {'pyarrow': 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64'} if declared else {})
    if (module, name) in release_artifacts.PROBE_CASES:
        policy = release_artifacts.allowed_skips('windows-arm64', json.loads(capabilities.read_text()), probes=True)
        assert (policy.get((module, name)) == reason) == declared
        with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
            release_artifacts.test_totals(report, 'windows-arm64', capabilities)
        return
    if declared:
        assert release_artifacts.test_totals(report, 'windows-arm64', capabilities)['skipped'] == len(PARALLEL_NAMES) + 1
    else:
        with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
            release_artifacts.test_totals(report, 'windows-arm64', capabilities)


@pytest.mark.parametrize(('module', 'name', 'reason'), [
    ('tests.test_async_cursor', 'test_arrow_released_with_retained_traceback[False-None]',
     "could not import 'pyarrow': No module named 'pyarrow'"),
    ('tests.test_async_cursor', 'test_arrow_released_with_retained_traceback[False-True]',
     "could not import 'pyarrow': Unexpected ABI loading error"),
    ('tests.test_shared_pandas_category',
     'test_native_labels_keep_random_codes_missing_and_actual_values[int64]',
     "could not import 'pyarrow': No module named 'pyarrow'"),
    ('tests.test_shared_pandas_category',
     'test_native_labels_keep_random_codes_missing_and_actual_values[string[pyarrow]]',
     "could not import 'pyarrow': Unexpected ABI loading error"),
    ('', 'tests.test_shared_json_input', 'collection skipped'),
    ('tests.test_shared_pandas_table',
     'test_every_approved_array_family_real_subclass_keeps_actual_storage[numpy]',
     "could not import 'pyarrow': No module named 'pyarrow'"),
    ('tests.test_shared_pandas_table',
     'test_every_approved_array_family_real_subclass_keeps_actual_storage[arrow]',
     "could not import 'pyarrow': Unexpected ABI loading error"),
])
def test_shared_provider_na_cannot_hide_unrelated_or_broken_installed_cases(
    tmp_path: Path, module: str, name: str, reason: str,
) -> None:
    report, capabilities = feature_report(tmp_path, 'windows-arm64', False,
        [(module, name, reason)], {'pyarrow': 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64'})
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, 'windows-arm64', capabilities)


@pytest.mark.parametrize('defect', ['platform', 'reason', 'node', 'duplicate'])
@pytest.mark.parametrize('source', [
    'arrow-list-containing-null', 'arrow-struct-containing-null', 'arrow-dictionary-list',
])
def test_nested_arrow_out_skip_rejects_invalid_evidence(
    tmp_path: Path, defect: str, source: str,
) -> None:
    target = 'windows-x86_64' if defect == 'platform' else 'windows-arm64'
    kind = 'UnknownCursor' if defect == 'node' else 'Cursor'
    name = f'test_out_requires_literal_none_before_target_send[84-{source}-False-{kind}]'
    reason = ("could not import 'pyarrow': No module named 'pyarrow'"
              if defect != 'reason' else 'A different skip reason')
    cases = [('tests.test_callproc_cursor', name, reason)]
    if defect == 'duplicate':
        cases.append(cases[0])
    report, capabilities = feature_report(tmp_path, target, False, cases,
                                         {'pyarrow': 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64'})
    expected = {
        'platform': None,
        'reason': 'Unexpected skipped requirement',
        'node': 'Unexpected skipped requirement',
        'duplicate': 'Duplicate skipped requirement',
    }[defect]
    with pytest.raises(AssertionError, match=expected):
        release_artifacts.test_totals(report, target, capabilities)


@pytest.mark.parametrize('provider', ['pyarrow', 'polars'])
def test_columnar_provider_gap_is_case_specific(tmp_path: Path, provider: str) -> None:
    arrow = provider == 'pyarrow'
    target = 'windows-arm64' if arrow else 'macos-arm64'
    gap = ('NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64' if arrow
           else 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI')
    reason = f"could not import '{provider}': No module named '{provider}'"
    memory = 'tests.test_columnar_memory_and_ss'
    outputs = 'tests.test_columnar_outputs'
    cases = [
        ('tests.test_public_typing', 'test_installed_columnar_selector[pyarrow-Table-ArrowCursor]'),
        (outputs, 'test_mapping[84-True-Pandas]'),
        (memory, 'test_prefix[Arrow-False-97]'),
        (memory, 'test_traceback'),
        (memory, 'test_interrupted_bridge'),
        (memory, 'test_unconsumed_capsule'),
        ('tests.test_geometry_vector_decode', 'test_nested[Pandas-False-84]'),
        ('tests.test_columnar_optional_deps', 'test_replaced[Arrow-97]'),
    ] if arrow else [
        ('tests.test_public_typing', 'test_installed_columnar_selector[polars-DataFrame-PolarsCursor]'),
        (outputs, 'test_precision[97-True-Polars]'),
        (memory, 'test_recursive_views[84]'),
        (memory, 'test_set_prefix[Polars-True-97]'),
        (memory, 'test_zero_does_not_read[Polars]'),
        ('tests.test_geometry_vector_decode', 'test_vector_out[Polars-84]'),
        ('tests.test_columnar_optional_deps', 'test_isolated[Polars-97]'),
    ]
    allowed = [(module, name, reason) for module, name in cases]
    report, capabilities = feature_report(tmp_path, target, not arrow, allowed, {provider: gap})
    baseline = len(PARALLEL_NAMES) if arrow else 1
    assert release_artifacts.test_totals(report, target, capabilities)['skipped'] == baseline + len(cases)
    report, capabilities = feature_report(tmp_path, target, not arrow, allowed)
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, target, capabilities)
    other = 'Polars' if arrow else 'Arrow'
    for forbidden in (
        ('', outputs, 'collection skipped'),
        ('', memory, 'collection skipped'),
        (memory, 'test_questions[True-97]', reason),
        (outputs, f'test_fetch[84-False-{other}]', reason),
        ('tests.test_geometry_vector_decode', 'test_geometry[False-84]', reason),
        ('tests.test_public_typing', 'test_installed_columnar_selector[pandas-DataFrame-PandasCursor]', reason),
        (*cases[0], 'import failed: incompatible ABI'),
    ):
        report, capabilities = feature_report(tmp_path, target, not arrow, [forbidden], {provider: gap})
        with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
            release_artifacts.test_totals(report, target, capabilities)


@pytest.mark.parametrize('provider', ['pyarrow', 'polars'])
def test_local_infile_skips_require_the_exact_provider_gap(tmp_path: Path, provider: str) -> None:
    module = 'tests.test_local_infile'
    arrow = provider == 'pyarrow'
    target = 'windows-arm64' if arrow else 'linux-glibc-x86_64'
    gap = ('NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64' if arrow
           else 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI')
    reason = f"could not import '{provider}': No module named '{provider}'"
    upload = 'test_every_cursor_completes_file_and_memory_uploads'
    factories = (('ArrowCursor', 'SSArrowCursor', 'PandasCursor', 'SSPandasCursor') if arrow
                 else ('PolarsCursor', 'SSPolarsCursor'))
    cases = [(module, f'{upload}[{label}-{factory}]', reason)
             for label in ('84', '97') for factory in factories]
    cases.extend((module, f'test_optional_source_types[{label}-{provider}]', reason)
                 for label in ('84', '97'))
    report, capabilities = feature_report(tmp_path, target, not arrow, cases, {provider: gap})
    assert release_artifacts.test_totals(report, target, capabilities)['skipped'] == (34 if arrow else 7)

    for platform in (target, 'windows-x86_64'):
        report, capabilities = feature_report(tmp_path, platform, False, cases)
        with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
            release_artifacts.test_totals(report, platform, capabilities)
    invalid_target = 'windows-x86_64' if arrow else target
    report, capabilities = feature_report(tmp_path, invalid_target, False, cases, {provider: gap})
    with pytest.raises(AssertionError):
        release_artifacts.test_totals(report, invalid_target, capabilities)

    other = 'PolarsCursor' if arrow else 'ArrowCursor'
    for name, message in (
        *((f'{upload}[84-{factory}]', reason)
          for factory in ('Cursor', 'DictCursor', 'SSCursor', 'SSDictCursor', other)),
        ('test_optional_source_types[84-numpy]', reason),
        ('test_optional_source_types[97-pandas]', reason),
        (cases[0][1], reason + ' changed'),
        (cases[-1][1], "could not import 'pandas': No module named 'pandas'"),
    ):
        report, capabilities = feature_report(tmp_path, target, not arrow, [(module, name, message)], {provider: gap})
        with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
            release_artifacts.test_totals(report, target, capabilities)


@pytest.mark.parametrize('target', ['windows-x86_64', 'windows-arm64'])
@pytest.mark.parametrize('free', [False, True])
def test_windows_pool_skips_are_exact_on_both_abis(tmp_path: Path, target: str, free: bool) -> None:
    cases = [(module, name, reason) for (module, name), reason in release_artifacts.WINDOWS_NA.items()
             if module != 'tests.test_tls_expansion']
    assert len(release_artifacts.WINDOWS_POOL_NA) == 48
    assert len(cases) == 48 + 8
    cases = [case for case in cases if case[:2] not in release_artifacts.PROBE_CASES]
    assert len(cases) == 48 + 4
    for mode in ('sync', 'async'):
        assert ('tests.test_pool', f'test_inherited_control_arguments[{mode}]', 'requires fork') in cases
    report, capabilities = feature_report(tmp_path, target, free, cases)
    assert release_artifacts.test_totals(report, target, capabilities)['skipped'] == 24 + len(cases)
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, target)


@pytest.mark.parametrize('target', ['macos-arm64', 'linux-glibc-x86_64', 'linux-musl-aarch64'])
def test_pool_skips_require_windows(tmp_path: Path, target: str) -> None:
    cases = [('tests.test_pool', 'test_fork[84-command]', 'requires fork')]
    report, capabilities = feature_report(tmp_path, target, False, cases)
    with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
        release_artifacts.test_totals(report, target, capabilities)


def test_windows_pool_skips_reject_mismatches_and_duplicates(tmp_path: Path) -> None:
    target = 'windows-arm64'
    for case in (
        ('tests.test_async_cursor', 'test_split_call_pause[cancel]', 'requires fork'),
        ('tests.test_async_lifecycle', 'test_fork_cancels_undelivered_operation', 'requires os.register_at_fork'),
        ('tests.test_async_pool', 'test_pool_fork[80]', 'requires fork'),
        ('tests.test_async_pool', 'test_pool_fork[84]', 'requires os.register_at_fork'),
        ('tests.test_other', 'test_fork[84-command]', 'requires fork'),
        ('tests.test_pool', 'test_fork[84-unknown]', 'requires fork'),
        ('tests.test_pool', 'test_fork[84-command]', 'requires POSIX interval timers'),
        ('tests.test_pool', 'test_interrupt_idle_close[97-exit]', 'requires POSIX interval timers'),
        ('tests.test_pool', 'test_pool_configuration', 'uses the owned Unix fixture socket'),
    ):
        report, capabilities = feature_report(tmp_path, target, False, [case])
        with pytest.raises(AssertionError, match='Unexpected skipped requirement'):
            release_artifacts.test_totals(report, target, capabilities)
    repeated = [('tests.test_pool', 'test_fork[84-command]', 'requires fork')] * 2
    report, capabilities = feature_report(tmp_path, target, False, repeated)
    with pytest.raises(AssertionError, match='Duplicate skipped requirement'):
        release_artifacts.test_totals(report, target, capabilities)


@pytest.mark.parametrize('field', ['tests', 'failures', 'errors', 'skipped'])
@pytest.mark.parametrize('value', [None, '-1', '1.5', '1_0', '9'])
@pytest.mark.parametrize('level', ['testsuites', 'testsuite', 'leaf'])
def test_junit_reconciles_every_declared_count(
    tmp_path: Path, field: str, value: str | None, level: str,
) -> None:
    from xml.etree import ElementTree

    report = tmp_path / 'results.xml'
    counts = {'tests': '1', 'failures': '0', 'errors': '0', 'skipped': '0'}
    root = ElementTree.Element('testsuites', counts)
    parent = ElementTree.SubElement(root, 'testsuite', counts)
    leaf = ElementTree.SubElement(parent, 'testsuite', counts)
    ElementTree.SubElement(leaf, 'testcase', name='test_pass')
    suite = {'testsuites': root, 'testsuite': parent, 'leaf': leaf}[level]
    if value is None:
        del suite.attrib[field]
    else:
        suite.set(field, value)
    ElementTree.ElementTree(root).write(report)
    with pytest.raises(AssertionError, match='Inconsistent JUnit count'):
        release_artifacts.test_totals(report)


@pytest.mark.parametrize(('provider', 'module', 'node'), [
    ('pyarrow', 'tests.test_pandas_input', 'test_pandas_standalone_string_storage_preserves_text_and_missing[pyarrow]'),
    ('pyarrow', 'tests.test_numpy_input', 'test_numpy_native_capsule_owner_has_a_bounded_valid_region'),
    ('pyarrow', 'tests.test_extended_input_mysql', 'test_typed_table_rollover_preserves_every_actual_row[arrow-84]'),
    ('polars', 'tests.test_extended_input_mysql', 'test_typed_table_rollover_preserves_every_actual_row[polars-97]'),
])
def test_input_policy_requires_exact_node_and_absent_provider(
    provider: str, module: str, node: str,
) -> None:
    arrow = provider == 'pyarrow'
    target = 'windows-arm64' if arrow else 'macos-arm64'
    gap = 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64' if arrow else 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI'
    policy = release_artifacts.allowed_skips(target, {
        'platform': target, 'free_threaded': not arrow, 'unavailable': {provider: gap},
    })
    assert policy[module, node] == f"could not import '{provider}': No module named '{provider}'"
    assert (module, 'test_unrelated') not in policy


def test_junit_gate_survives_optimization_without_checkout(tmp_path: Path) -> None:
    from xml.etree import ElementTree

    # Reproduce a standalone sdist utility with neither site packages nor tests.
    script = tmp_path / 'release_artifacts.py'
    script.write_bytes(Path(release_artifacts.__file__).read_bytes())
    valid = tmp_path / 'valid.xml'
    valid.write_text('<testsuites><testsuite tests="1" failures="0" errors="0" skipped="0">'
                     '<testcase name="test_pass"/></testsuite></testsuites>')
    reports: list[tuple[str, str, str | None]] = []
    for target, names, module, reason in (
        ('macos-arm64', (UNIX_NAME,), 'tests.test_public_connection', UNIX_REASON),
        ('windows-arm64', PARALLEL_NAMES, 'tests.test_benchmark_parallel', PARALLEL_REASON),
    ):
        report = tmp_path / f'{target}.xml'
        write_skips(report, names, module, reason)
        tree = ElementTree.parse(report)
        suite = tree.getroot()
        suite.remove(suite[0])
        suite.set('tests', str(len(names)))
        tree.write(report)
        reports.append((report.name, target, None))

    for defect, count, content in (
        ('missing', 500, '<testcase/>'),
        ('failure', 1, '<testcase><failure/></testcase>'),
        ('error', 1, '<testcase><error/></testcase>'),
        ('duplicate', 2, '<testcase name="same"/><testcase name="same"/>'),
    ):
        report = tmp_path / f'{defect}.xml'
        report.write_text(f'<testsuite tests="{count}" failures="0" errors="0" skipped="0">{content}</testsuite>')
        reports.append((report.name, 'macos-arm64', None))

    for package, target, module, node, gap in (
        ('pyarrow', 'windows-arm64', 'tests.test_pandas_input',
         'test_pandas_standalone_arrow_extension_array_reuses_native_arrow', 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64'),
        ('polars', 'macos-arm64', 'tests.test_extended_input_mysql',
         'test_typed_table_rollover_preserves_every_actual_row[polars-97]', 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI'),
    ):
        reason = f"could not import '{package}': No module named '{package}'"
        for name, message in (('test_unrelated', reason), (node, reason + ' (broken binary)')):
            report, capabilities = feature_report(tmp_path, target, package == 'polars',
                                                   [(module, name, message)], {package: gap})
            saved = report.rename(tmp_path / f'{package}-{name}.xml')
            provider = capabilities.rename(tmp_path / f'{package}-{name}.json')
            reports.append((saved.name, target, provider.name))
    check = """
import json, sys
from pathlib import Path
sys.path.insert(0, str(Path.cwd()))
from release_artifacts import test_totals

if test_totals(Path('valid.xml')) != {'tests': 1, 'failures': 0, 'errors': 0, 'skipped': 0}:
    raise RuntimeError('Unexpected JUnit totals')
for report, target, capabilities in json.loads(sys.argv[1]):
    try:
        test_totals(Path(report), target, Path(capabilities) if capabilities else None)
    except AssertionError:
        print(report)
    else:
        raise RuntimeError(f'Accepted invalid evidence {report}')
"""
    for options in ([], ['-O']):
        result = subprocess.run([sys.executable, *options, '-I', '-S', '-B', '-c', check, json.dumps(reports)],
                                cwd=tmp_path, capture_output=True, text=True, timeout=20)
        assert result.returncode == 0, result.stderr
        assert result.stdout.splitlines() == [report for report, _, _ in reports]


REPO = 'owner/SQLAero'
COMMIT = 'a' * 40
RUN = '/actions/runs/42'
ROOT_API = f'https://api.github.com/repos/{REPO}'
CHECK = '/check-runs/77'
VERSION = '1.2.3b4'
TAG = 'v' + VERSION
REF = f'/git/ref/tags/{TAG}'
PYPI = f'https://pypi.org/pypi/sqlaero/{VERSION}/json'
SOURCE = f'sqlaero-{VERSION}.tar.gz'
NOTES = f'/contents/docs/releases/{TAG}.md?ref={COMMIT}'
Row = dict[str, Any]


def http_error(code: int) -> HTTPError:
    return HTTPError('fixture', code, 'offline', Message(), None)


def archive_bytes(files: dict[str, bytes], link: bool = False) -> bytes:
    stream = io.BytesIO()
    with ZipFile(stream, 'w') as archive:
        for name, data in files.items():
            member = ZipInfo(name)
            if link:
                member.external_attr = 0o120777 << 16
            archive.writestr(member, data)
    return stream.getvalue()


class OfflineRelease:
    """In-memory REST resources. Every unknown request fails locally."""

    def __init__(self, *history: str):
        self.writes: list[str] = []
        self.reads: list[str] = []
        self.races: set[str] = set()
        self.assets: list[Row] = []
        self.releases: list[Row] = []
        self.replies: Row = {
            RUN: dict(id=42, repository=dict(full_name=REPO), path='.github/workflows/gil-nogil-validation.yml@main',
                      event='workflow_dispatch', head_branch='main', head_sha=COMMIT, status='completed',
                      conclusion='success', run_attempt=len(history)),
            CHECK: dict(id=77, app=dict(slug='github-actions'), head_sha=COMMIT, output=dict(annotations_count=1)),
            CHECK + '/annotations?per_page=100&page=1': [
                dict(annotation_level='failure', path='.github', message='Not acquired by runner of type hosted')],
            REF: http_error(404), '/releases?per_page=100&page=1': self.releases,
            '/releases/91/assets?per_page=100&page=1': self.assets, PYPI: http_error(404),
            NOTES: b'# Changes\r\n',
        }
        for i, result in enumerate(history, 1):
            path = f'{RUN}/attempts/{i}'
            self.replies[path] = dict(id=42, run_attempt=i, head_sha=COMMIT, status='completed', conclusion=result)
            job = dict(id=i, run_id=42, run_attempt=i, status='completed', conclusion=result,
                       runner_name=None, steps=[], labels=['windows-11-arm'], check_run_url=ROOT_API + CHECK)
            self.replies[path + '/jobs?per_page=100&page=1'] = dict(total_count=1, jobs=[job])
        self.client = publish.GitHub(REPO, self.transport)

    def transport(self, method: str, url: str, data: bytes | None, accept: str) -> bytes:
        path = url.removeprefix(ROOT_API)
        if path == PYPI:
            assert accept == 'application/json'
        elif path.startswith(('https://files.pythonhosted.org/', '/releases/assets/')):
            assert accept == 'application/octet-stream'
        elif path.startswith('/contents/'):
            assert accept == 'application/vnd.github.raw+json'
        else:
            assert accept == 'application/vnd.github+json'
        if method == 'GET':
            self.reads.append(path)
            result = self.replies[path]
            if isinstance(result, Exception):
                raise result
            if callable(result):
                result = result()
            return result if isinstance(result, bytes) else json.dumps(result).encode()
        assert data is not None
        self.writes.append(path)
        if path == '/git/refs':
            assert json.loads(data) == dict(ref=f'refs/tags/{TAG}', sha=COMMIT)
            self.replies[REF] = dict(ref=f'refs/tags/{TAG}', object=dict(type='commit', sha=COMMIT))
        elif path == '/releases':
            assert json.loads(data) == dict(tag_name=TAG, name=f'SQLAero {TAG}', body='# Changes\r\n',
                                            prerelease=True, target_commitish=COMMIT, draft=True)
            self.releases.append(dict(id=91, **json.loads(data)))
        elif path == '/releases/91':
            assert method == 'PATCH' and json.loads(data) == {'draft': False} and len(self.assets) == 43
            release = next(row for row in self.releases if row.get('id') == 91)
            release['draft'] = False
        else:
            assert method == 'POST' and path.startswith(f'https://uploads.github.com/repos/{REPO}/releases/91/assets?name=')
            asset_id = len(self.assets) + 100
            self.assets.append(dict(name=path.split('=')[1], size=len(data), id=asset_id, state='uploaded',
                                    digest='sha256:' + hashlib.sha256(data).hexdigest()))
            self.replies[f'/releases/assets/{asset_id}'] = data
        if path in self.races:
            raise http_error(422)
        return b'{}'

    def audit(self) -> list[Row]:
        return self.client.audit(42, COMMIT)[1]


@pytest.mark.parametrize('history', [
    ('success',), ('failure', 'success'), ('failure', 'timed_out', 'success'),
    ('failure', 'cancelled', 'failure', 'success'),
])
def test_run_history_counts_attempts_including_partial_reruns(history: tuple[str, ...]) -> None:
    api = OfflineRelease(*history)
    if history[0] == 'failure':
        page = api.replies[RUN + '/attempts/1/jobs?per_page=100&page=1']
        page['jobs'].extend([dict(page['jobs'][0], id=901), dict(page['jobs'][0], id=902, conclusion='success')])
        page['total_count'] = 3
    classes = {'success': 'effective_success', 'cancelled': 'exempt_unacquired'}
    assert [row['classification'] for row in api.audit()] == [classes.get(result, 'real_failure') for result in history]
    assert api.reads.count(RUN) == 2 and not api.writes


@pytest.mark.parametrize('history', [
    ('failure', 'failure', 'failure', 'success'), ('success', 'success'),
    ('success', 'cancelled', 'success'), ('failure', 'success', 'failure', 'success'), ('skipped',),
])
def test_reject_green_reruns_and_excess_failures(history: tuple[str, ...]) -> None:
    api = OfflineRelease(*history)
    with pytest.raises(ValueError):
        api.audit()
    assert not api.writes


@pytest.mark.parametrize('case', [
    'manual', 'concurrency', 'raw_details', 'runner', 'steps', 'unsupported', 'empty_labels', 'other_repo',
    'wrong_app', 'wrong_sha', 'wrong_id', 'no_annotations', 'count', 'no_failure', 'wrong_path', 'mixed',
    'missing_phrase', 'success_only', 'late_cancel', 'split_cancel',
])
@pytest.mark.parametrize('result', ['cancelled', 'failure'])
def test_unacquired_exemption_requires_positive_hosted_evidence(case: str, result: str) -> None:
    api = OfflineRelease(result, 'success') if result == 'cancelled' else OfflineRelease(
        result, 'failure', 'failure', 'success')
    page = api.replies[RUN + '/attempts/1/jobs?per_page=100&page=1']
    job = page['jobs'][0]
    job['conclusion'] = 'cancelled'
    check = api.replies[CHECK]
    annotations = api.replies[CHECK + '/annotations?per_page=100&page=1']
    annotation = annotations[0]
    if case == 'manual':
        annotation['message'] += ' manually cancelled'
    elif case == 'split_cancel':
        annotation.update(title='Cancelled', raw_details='by operator')
    elif case == 'concurrency':
        annotation['title'] = 'Superseded by newer request'
    elif case == 'raw_details':
        annotation['raw_details'] = 'Cancelled by operator'
    elif case == 'runner':
        job['runner_name'] = 'host-1'
    elif case == 'steps':
        job['steps'] = [{'name': 'checkout'}]
    elif case in ('unsupported', 'empty_labels'):
        job['labels'] = ['ubuntu-latest', 'self-hosted'] if case == 'unsupported' else []
    elif case == 'other_repo':
        job['check_run_url'] = 'https://api.github.com/repos/another/repo/check-runs/77'
    elif case == 'wrong_app':
        check['app']['slug'] = 'other'
    elif case == 'wrong_sha':
        check['head_sha'] = 'b' * 40
    elif case == 'wrong_id':
        check['id'] = 78
    elif case == 'no_annotations':
        annotations.clear()
        check['output']['annotations_count'] = 0
    elif case == 'count':
        check['output']['annotations_count'] = 2
    elif case == 'no_failure':
        annotation['annotation_level'] = 'warning'
    elif case == 'wrong_path':
        annotation['path'] = 'README.md'
    elif case == 'mixed':
        page['jobs'].append(dict(job, id=99, conclusion='failure'))
        page['total_count'] = 2
    elif case == 'missing_phrase':
        annotation['message'] = 'cancelled'
    elif case == 'success_only':
        job['conclusion'] = 'success'
    else:
        annotations.extend([dict(message='pending')] * 99)
        api.replies[CHECK + '/annotations?per_page=100&page=2'] = [dict(message='higher priority')]
        check['output']['annotations_count'] = 101
    if result == 'cancelled':
        assert api.audit()[0]['classification'] == 'real_failure'
    else:
        with pytest.raises(ValueError):
            api.audit()
    assert not api.writes


@pytest.mark.parametrize(('key', 'value'), [
    ('path', 'other/gil-nogil-validation.yml'), ('event', 'pull_request'), ('head_branch', 'dev'),
    ('head_sha', 'f' * 40), ('repository', {'full_name': 'other/repo'}), ('status', 'in_progress'),
    ('id', 43), ('conclusion', 'failure'), ('run_attempt', 0),
])
def test_build_run_trust_boundary(key: str, value: object) -> None:
    api = OfflineRelease('success')
    api.replies[RUN][key] = value
    with pytest.raises(ValueError):
        api.audit()
    assert not api.writes


@pytest.mark.parametrize('case', ['empty', 'duplicate', 'short', 'changed_total', 'drift', 'api', 'wrong_attempt',
                                  'wrong_run', 'missing_steps', 'invalid_steps', 'skipped', 'wrong_sha'])
def test_attempt_pages_must_be_complete_and_stable(case: str) -> None:
    api = OfflineRelease('success')
    path = RUN + '/attempts/1/jobs?per_page=100&page='
    first = api.replies[path + '1']
    job = first['jobs'][0]
    if case == 'empty':
        first.update(total_count=0, jobs=[])
    elif case in ('duplicate', 'short', 'changed_total'):
        first.update(total_count=101, jobs=[dict(job, id=i) for i in range(1, 101)])
        api.replies[path + '2'] = dict(total_count=102 if case == 'changed_total' else 101,
                                       jobs=[] if case == 'short' else [dict(job, id=1 if case == 'duplicate' else 101)])
    elif case == 'drift':
        run = api.replies[RUN]
        api.replies[RUN] = iter([run, dict(run, run_attempt=2)]).__next__
    elif case == 'api':
        api.replies[path + '1'] = http_error(503)
    elif case == 'wrong_attempt':
        job['run_attempt'] = 2
    elif case == 'wrong_run':
        job['run_id'] = 99
    elif case == 'missing_steps':
        del job['steps']
    elif case == 'invalid_steps':
        job['steps'] = None
    elif case == 'skipped':
        job['conclusion'] = 'skipped'
    else:
        api.replies[RUN + '/attempts/1']['head_sha'] = 'b' * 40
    with pytest.raises((ValueError, KeyError, HTTPError)):
        api.audit()
    assert not api.writes


@pytest.fixture
def bundle() -> tuple[OfflineRelease, Row, dict[str, bytes]]:
    api = OfflineRelease('success')
    api.replies[RUN + '/artifacts?per_page=100&page=1'] = dict(total_count=2, artifacts=[
        dict(id=i, name=name, expired=False, workflow_run=dict(id=42, head_sha=COMMIT))
        for i, name in enumerate(('validated-distributions', 'release-manifest'), 10)])
    files = {SOURCE: b'canonical source'}
    wheels: list[Row] = []
    evidence: list[Row] = []
    for target, platform in release_artifacts.PLATFORM_TAGS.items():
        for python, abi in [('cp313', 'cp313'), ('cp314', 'cp314'), ('cp315', 'cp315'),
                            ('cp314', 'cp314t'), ('cp315', 'cp315t')]:
            name = f'sqlaero-{VERSION}-{python}-{abi}-{platform}.whl'
            files[name] = name.encode()
            checksum = hashlib.sha256(files[name]).hexdigest()
            wheels.append(dict(file=name, version=VERSION, platform=target, python=python, abi=abi,
                               sha256=checksum, bytes=len(files[name])))
            for kind in ('original', 'sdist'):
                evidence.append(dict(kind=kind, platform=target, python=python, abi=abi, wheel_sha256=checksum,
                                     tests=dict(tests=12, skipped=1, failures=0, errors=0),
                                     providers=dict(platform=target, free_threaded=abi.endswith('t'))))
    manifest = dict(version=VERSION, source_commit=COMMIT, wheels=wheels, evidence=evidence,
                    sdist=dict(file=SOURCE, bytes=len(files[SOURCE]), sha256=hashlib.sha256(files[SOURCE]).hexdigest()))
    return api, manifest, files


def prepare_archives(api: OfflineRelease, manifest: Row, files: dict[str, bytes]) -> None:
    sums = ''.join(f'{hashlib.sha256(data).hexdigest()}  {name}\n' for name, data in files.items())
    api.replies['/actions/artifacts/11/zip'] = archive_bytes({
        'release-manifest.json': json.dumps(manifest).encode(), 'SHA256SUMS': sums.encode()})
    api.replies['/actions/artifacts/10/zip'] = archive_bytes(files)


@pytest.fixture
def candidate(tmp_path: Path, bundle: tuple[OfflineRelease, Row, dict[str, bytes]]) -> tuple[OfflineRelease, Row]:
    api, manifest, files = bundle
    prepare_archives(api, manifest, files)
    plan = publish.preflight(api.client, 42, COMMIT, tmp_path)
    assert plan['artifact_ids'] == {'validated-distributions': 10, 'release-manifest': 11}
    assert len(plan['github_assets']) == 43 and len(plan['pypi_files']) == 41
    assert plan['notes_sha256'] == hashlib.sha256(b'# Changes\r\n').hexdigest()
    assert not api.writes
    return api, json.loads(json.dumps(plan))


@pytest.mark.parametrize('case', [
    'duplicate', 'expired', 'absent', 'other_run', 'other_sha', 'zip_slip', 'absolute', 'link', 'extra',
    'missing', 'bytes', 'sums', 'duplicate_sum', 'source', 'notes', 'blank_notes', 'tag', 'wheel',
    'evidence', 'duplicate_identity', 'wrong_hash', 'invalid_version', 'test_failure',
])
def test_preflight_rejects_unbound_inputs(
    tmp_path: Path, bundle: tuple[OfflineRelease, Row, dict[str, bytes]], case: str,
) -> None:
    api, manifest, files = bundle
    page = api.replies[RUN + '/artifacts?per_page=100&page=1']
    artifact = page['artifacts'][0]
    if case == 'duplicate':
        page['artifacts'].append(dict(artifact, id=12))
        page['total_count'] = 3
    elif case == 'expired':
        artifact['expired'] = True
    elif case == 'absent':
        page['artifacts'].pop()
        page['total_count'] = 1
    elif case == 'other_run':
        artifact['workflow_run']['id'] = 43
    elif case == 'other_sha':
        artifact['workflow_run']['head_sha'] = 'b' * 40
    elif case == 'source':
        manifest['source_commit'] = 'b' * 40
    elif case == 'notes':
        api.replies[NOTES] = http_error(404)
    elif case == 'blank_notes':
        api.replies[NOTES] = b'\n'
    elif case == 'tag':
        api.replies[RUN]['head_branch'] = 'v2.0.0'
    elif case == 'wheel':
        manifest['wheels'].pop()
    elif case == 'evidence':
        manifest['evidence'].pop()
    elif case == 'duplicate_identity':
        manifest['evidence'][0] = manifest['evidence'][1]
    elif case == 'wrong_hash':
        manifest['sdist']['sha256'] = '0' * 64
    elif case == 'invalid_version':
        manifest['version'] = '../bad'
    elif case == 'test_failure':
        manifest['evidence'][0]['tests']['failures'] = 1
    prepare_archives(api, manifest, files)
    if case in ('zip_slip', 'absolute', 'extra', 'missing', 'bytes', 'link'):
        if case == 'missing':
            files.pop(SOURCE)
        elif case == 'bytes':
            files[SOURCE] = b'altered'
        elif case != 'link':
            files[{'zip_slip': '../escape', 'absolute': '/escape', 'extra': 'setup.py'}[case]] = b'bad'
        api.replies['/actions/artifacts/10/zip'] = archive_bytes(files, case == 'link')
    elif case in ('sums', 'duplicate_sum'):
        sums = [f'{hashlib.sha256(data).hexdigest()}  {name}\n' for name, data in files.items()]
        sums[0] = sums[1] if case == 'duplicate_sum' else f'{"b" * 64}  {SOURCE}\n'
        api.replies['/actions/artifacts/11/zip'] = archive_bytes({
            'release-manifest.json': json.dumps(manifest).encode(), 'SHA256SUMS': ''.join(sums).encode()})
    with pytest.raises((ValueError, KeyError, HTTPError)):
        publish.preflight(api.client, 42, COMMIT, tmp_path)
    assert not api.writes and not (tmp_path / 'escape').exists()


@pytest.mark.parametrize('race', [False, True])
def test_release_exact_writes_then_zero_writes(tmp_path: Path, candidate: tuple[OfflineRelease, Row], race: bool) -> None:
    api, plan = candidate
    uploads = [f'https://uploads.github.com/repos/{REPO}/releases/91/assets?name=' + row['name']
               for row in plan['github_assets']]
    if race:
        api.races.update(['/git/refs', '/releases', uploads[0]])
    else:
        api.replies[REF] = [dict(ref=f'refs/tags/{TAG}1')]
    publish.publish_github(api.client, plan, tmp_path)
    assert api.writes == ['/git/refs', '/releases', *sorted(uploads), '/releases/91']
    api.writes.clear()
    api.releases[0]['body'] = '# Changes\n\n'
    publish.publish_github(api.client, plan, tmp_path)
    assert not api.writes


@pytest.fixture
def published(tmp_path: Path, candidate: tuple[OfflineRelease, Row]) -> tuple[OfflineRelease, Row]:
    api, plan = candidate
    publish.publish_github(api.client, plan, tmp_path)
    api.writes.clear()
    api.reads.clear()
    return api, plan


def test_untagged_drafts_are_untouched(tmp_path: Path, candidate: tuple[OfflineRelease, Row]) -> None:
    api, plan = candidate
    api.releases.extend([dict(draft=True, tag_name=''), dict(draft=True, tag_name=None)])
    publish.publish_github(api.client, plan, tmp_path)
    assert api.releases[:2] == [dict(draft=True, tag_name=''), dict(draft=True, tag_name=None)]
    assert api.releases[2]['tag_name'] == TAG and api.releases[2]['draft'] is False
    assert len(api.assets) == 43


@pytest.mark.parametrize('draft, tag', [(False, ''), (False, None), (True, 1), (1, 'other')])
def test_malformed_listing_blocks_writes(
    tmp_path: Path, candidate: tuple[OfflineRelease, Row], draft: object, tag: object,
) -> None:
    api, plan = candidate
    api.releases.append(dict(draft=draft, tag_name=tag))
    with pytest.raises(ValueError):
        publish.publish_github(api.client, plan, tmp_path)
    assert not api.writes


def test_resume_partial_draft_with_legacy_digests(tmp_path: Path, published: tuple[OfflineRelease, Row]) -> None:
    api, plan = published
    api.releases[0]['draft'] = True
    api.releases.extend([dict(draft=True, tag_name=''), dict(draft=True, tag_name=None)])
    del api.assets[0]['digest']
    absent = [api.assets.pop()['name'] for _ in range(2)]
    publish.publish_github(api.client, plan, tmp_path)
    assert '/releases/assets/100' in api.reads
    assert [path.split('=')[-1] for path in api.writes] == [*sorted(absent), '/releases/91']


@pytest.mark.parametrize('same', [True, False])
def test_annotated_tag_must_resolve_to_commit(
    tmp_path: Path, published: tuple[OfflineRelease, Row], same: bool,
) -> None:
    api, plan = published
    api.replies[REF] = [dict(ref=f'refs/tags/{TAG}', object=dict(type='tag', sha='f' * 40))]
    api.replies['/git/tags/' + 'f' * 40] = dict(object=dict(type='commit', sha=COMMIT if same else '0' * 40))
    if same:
        publish.publish_github(api.client, plan, tmp_path)
    else:
        with pytest.raises(ValueError):
            publish.publish_github(api.client, plan, tmp_path)
    assert not api.writes


@pytest.mark.parametrize('case', ['duplicate', 'extra', 'state', 'digest', 'size', 'legacy', 'name', 'body',
                                  'prerelease', 'draft_target', 'duplicate_release', 'tag_api', 'release_api',
                                  'assets_api', 'invalid_ref', 'invalid_release', 'local_notes', 'local_wheel', 'local_manifest', 'local_sums'])
def test_release_conflicts_fail_before_any_write(
    tmp_path: Path, published: tuple[OfflineRelease, Row], case: str,
) -> None:
    api, plan = published
    asset = api.assets[0]
    release = api.releases[0]
    if case == 'duplicate':
        api.assets.append(asset)
    elif case == 'extra':
        asset['name'] = 'surprise'
    elif case == 'state':
        asset['state'] = 'starter'
    elif case == 'digest':
        asset['digest'] = 'sha256:' + 'b' * 64
    elif case == 'size':
        asset['size'] += 1
    elif case == 'legacy':
        del asset['digest']
        api.replies['/releases/assets/100'] = b'x' * asset['size']
    elif case in ('name', 'body', 'prerelease'):
        release[case] = False if case == 'prerelease' else 'changed'
    elif case == 'draft_target':
        release.update(draft=True, target_commitish='main')
    elif case == 'duplicate_release':
        api.releases.append(release)
    elif case == 'invalid_ref':
        api.replies[REF] = [dict(ref=None)]
    elif case == 'invalid_release':
        release['tag_name'] = None
    elif case == 'tag_api':
        api.replies[REF] = http_error(403)
    elif case == 'release_api':
        api.replies[REF] = http_error(404)
        api.replies['/releases?per_page=100&page=1'] = http_error(429)
    elif case == 'assets_api':
        api.replies['/releases/91/assets?per_page=100&page=1'] = http_error(503)
    else:
        paths = dict(local_notes=plan['notes_path'], local_wheel='validated-distributions/' + plan['pypi_files'][0]['name'],
                     local_manifest='release-manifest.json', local_sums='SHA256SUMS')
        (tmp_path / paths[case]).write_bytes(b'tampered')
    with pytest.raises((ValueError, HTTPError)):
        publish.publish_github(api.client, plan, tmp_path)
    assert not api.writes


def index_rows(plan: Row) -> list[Row]:
    return [dict(filename=row['name'], digests=dict(sha256=row['sha256']),
                 url='https://files.pythonhosted.org/packages/' + row['name']) for row in plan['pypi_files']]


@pytest.mark.parametrize('present', [0, 17, 41])
def test_stage_only_missing_pypi_files(
    tmp_path: Path, tmp_path_factory: pytest.TempPathFactory, candidate: tuple[OfflineRelease, Row], present: int,
) -> None:
    api, plan = candidate
    rows = index_rows(plan)
    if present:
        api.replies[PYPI] = dict(urls=rows[:present])
    stage = tmp_path_factory.mktemp('pypi') / 'upload'
    local = tmp_path / 'validated-distributions'
    result = publish.prepare_pypi(plan, local, stage, api.transport)
    missing = sorted(row['filename'] for row in rows[present:])
    assert result == dict(upload_needed=present != 41, files=missing)
    assert sorted(path.name for path in stage.iterdir()) == missing
    assert all((stage / name).read_bytes() == (local / name).read_bytes() for name in missing)
    assert not api.writes


@pytest.mark.parametrize('case', ['hash', 'extra', 'duplicate', 'invalid', 'timeout', 'offline', '403', '429',
                                  '503', 'changed', 'extra_local', 'subdir'])
def test_pypi_uncertainty_never_stages_files(
    tmp_path: Path, tmp_path_factory: pytest.TempPathFactory, candidate: tuple[OfflineRelease, Row], case: str,
) -> None:
    api, plan = candidate
    local = tmp_path / 'validated-distributions'
    stage = tmp_path_factory.mktemp('pypi') / 'upload'
    rows = index_rows(plan)
    api.replies[PYPI] = dict(urls=rows)
    if case == 'hash':
        rows[0]['digests']['sha256'] = 'e' * 64
    elif case == 'extra':
        rows.append(dict(rows[0], filename='unexpected.whl'))
    elif case == 'duplicate':
        rows.append(rows[0])
    elif case == 'invalid':
        api.replies[PYPI] = dict(urls="invalid")
    elif case == 'timeout':
        api.replies[PYPI] = TimeoutError()
    elif case == 'offline':
        api.replies[PYPI] = ConnectionError()
    elif case.isdigit():
        api.replies[PYPI] = http_error(int(case))
    elif case == 'changed':
        (local / SOURCE).write_bytes(b'changed')
    elif case == 'extra_local':
        (local / 'unexpected').touch()
    else:
        (local / 'unexpected').mkdir()
    with pytest.raises((OSError, ValueError)):
        publish.prepare_pypi(plan, local, stage, api.transport)
    assert not stage.exists() and not api.writes


@pytest.mark.parametrize('use_manifest', [True, False])
def test_verify_pypi_waits_for_all_files_and_checks_sdist_bytes(
    tmp_path: Path, candidate: tuple[OfflineRelease, Row], use_manifest: bool,
) -> None:
    api, plan = candidate
    source = json.loads((tmp_path / 'release-manifest.json').read_bytes()) if use_manifest else plan
    rows = index_rows(plan)
    api.replies[PYPI] = iter([dict(urls=rows[:-1]), dict(urls=rows)]).__next__
    url = 'https://files.pythonhosted.org/packages/' + SOURCE
    api.replies[url] = b'canonical source'
    delays: list[float] = []
    result = publish.verify_pypi(source, True, interval=0, transport=api.transport, sleep=delays.append)
    assert result == dict(version=VERSION, verified=41, attempts=2, sdist_bytes=True)
    assert delays == [0] and api.reads[-3:] == [PYPI, PYPI, url] and not api.writes


@pytest.mark.parametrize('case', ['absent', 'partial', 'timeout', 'bad_bytes', 'extra', 'bad_hash'])
def test_verify_pypi_bounds_retries_and_rejects_conflicts(candidate: tuple[OfflineRelease, Row], case: str) -> None:
    api, plan = candidate
    rows = index_rows(plan)
    if case == 'timeout':
        api.replies[PYPI] = TimeoutError()
    elif case != 'absent':
        api.replies[PYPI] = dict(urls=rows)
        if case == 'partial':
            rows.pop()
        elif case == 'extra':
            rows.append(dict(rows[0], filename='surprise.whl'))
        elif case == 'bad_hash':
            rows[0]['digests']['sha256'] = '0' * 64
        else:
            api.replies['https://files.pythonhosted.org/packages/' + SOURCE] = b'wrong source'
    delays: list[float] = []
    with pytest.raises((ValueError, TimeoutError)):
        publish.verify_pypi(plan, True, transport=api.transport, sleep=delays.append)
    expected = 6 if case in ('absent', 'partial', 'timeout') else 1
    assert api.reads.count(PYPI) == expected and len(delays) == expected - 1 and not api.writes


@pytest.mark.parametrize('case', [
    'hardlink', 'dist', 'evidence', *(['symlink', 'parent_link'] if sys.platform != 'win32' else []),
])
def test_publish_outputs_reject_protected_paths(tmp_path: Path, case: str) -> None:
    target = tmp_path / 'original'
    target.write_bytes(b'unchanged')
    output = tmp_path / 'output'
    if case == 'symlink':
        output.symlink_to(target)
    elif case == 'hardlink':
        output.hardlink_to(target)
    elif case == 'parent_link':
        output.symlink_to(tmp_path)
        output /= 'new'
    else:
        output = tmp_path / case / 'new'
    with pytest.raises(ValueError):
        publish.write(output, b'replaced')
    assert target.read_bytes() == b'unchanged' and not (tmp_path / 'new').exists()


@pytest.mark.parametrize('result', ['cancelled', 'failure'])
def test_all_cancelled_jobs_need_positive_evidence_on_every_page(
    tmp_path: Path, bundle: tuple[OfflineRelease, Row, dict[str, bytes]], result: str,
) -> None:
    api = OfflineRelease('cancelled', 'failure', 'failure', 'success')
    api.replies[RUN + '/attempts/1']['conclusion'] = result
    source, manifest, files = bundle
    artifacts = RUN + '/artifacts?per_page=100&page=1'
    api.replies[artifacts] = source.replies[artifacts]
    prepare_archives(api, manifest, files)
    page = api.replies[RUN + '/attempts/1/jobs?per_page=100&page=1']
    job = page['jobs'][0]
    page.update(total_count=101, jobs=[dict(job, id=i, conclusion='success') for i in range(100, 199)] + [job])
    second = dict(job, id=200, runner_name='', labels=['macos-26-intel'])
    api.replies[RUN + '/attempts/1/jobs?per_page=100&page=2'] = dict(total_count=101, jobs=[second])
    audit = api.audit()
    assert [row['classification'] for row in audit] == [
        'exempt_unacquired', 'real_failure', 'real_failure', 'effective_success']
    assert publish.preflight(api.client, 42, COMMIT, tmp_path)['audit'] == audit
    second['runner_name'] = 'assigned'
    with pytest.raises(ValueError):
        api.audit()
    assert not api.writes


@pytest.mark.parametrize('case', ['missing', 'corrupt', 'moved_tag'])
def test_draft_stays_private_if_final_readback_changes(
    tmp_path: Path, candidate: tuple[OfflineRelease, Row], case: str,
) -> None:
    api, plan = candidate

    def assets() -> list[Row]:
        if len(api.assets) == 43:
            if case == 'missing':
                return api.assets[:-1]
            if case == 'corrupt':
                api.assets[-1]['digest'] = 'sha256:' + '0' * 64
            else:
                api.replies[REF]['object']['sha'] = 'b' * 40
        return api.assets

    api.replies['/releases/91/assets?per_page=100&page=1'] = assets
    with pytest.raises(ValueError):
        publish.publish_github(api.client, plan, tmp_path)
    assert len(api.writes) == 45 and api.releases[0]['draft'] is True


@pytest.mark.parametrize('target', ['b' * 40, 'main', None])
@pytest.mark.parametrize('missing_asset', [False, True])
def test_public_release_requires_exact_target_before_reuse_or_upload(
    tmp_path: Path, published: tuple[OfflineRelease, Row], target: str | None, missing_asset: bool,
) -> None:
    api, plan = published
    release = api.releases[0]
    assert release['draft'] is False and len(api.assets) == 43
    if target is None:
        del release['target_commitish']
    else:
        release['target_commitish'] = target
    if missing_asset:
        api.assets.pop()
    with pytest.raises(ValueError):
        publish.publish_github(api.client, plan, tmp_path)
    assert not api.writes


@pytest.mark.parametrize('resource', ['/actions/artifacts/10/zip', NOTES])
@pytest.mark.parametrize('change', [
    dict(run_attempt=2, status='in_progress', conclusion=None), dict(run_attempt=2),
    dict(head_branch=TAG), dict(head_sha='b' * 40), dict(status='queued'), dict(conclusion='failure'),
])
def test_preflight_cli_rejects_run_drift_during_download(
    tmp_path: Path, bundle: tuple[OfflineRelease, Row, dict[str, bytes]], monkeypatch: pytest.MonkeyPatch,
    resource: str, change: Row,
) -> None:
    api, manifest, files = bundle
    prepare_archives(api, manifest, files)
    payload = api.replies[resource]

    def download() -> bytes:
        api.replies[RUN].update(change)
        return payload

    api.replies[resource] = download
    def client(repo: str) -> publish.GitHub:
        assert repo == REPO
        return api.client

    monkeypatch.setattr(publish, 'GitHub', client)
    monkeypatch.setattr(sys, 'argv', ['release_publish.py', 'preflight', '--repo', REPO, '--build-run-id', '42',
                                      '--expected-sha', COMMIT, '--work-dir', str(tmp_path)])
    with pytest.raises(ValueError):
        publish.main()
    assert resource in api.reads and not api.writes
    assert not (tmp_path / 'publish-plan.json').exists()


@pytest.mark.parametrize('relative', ['.', '..', 'upload', 'validated-distributions', 'validated-distributions/upload'])
def test_pypi_staging_requires_separate_directory(
    tmp_path: Path, candidate: tuple[OfflineRelease, Row], relative: str,
) -> None:
    api, plan = candidate
    local = tmp_path / 'validated-distributions'
    with pytest.raises(ValueError):
        publish.prepare_pypi(plan, local, tmp_path / relative, api.transport)
    assert PYPI not in api.reads and len(list(local.iterdir())) == 41


def test_artifact_redirect_drops_github_authorization(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv('GH_TOKEN', 'offline-token')
    with patch.object(publish, 'urlopen') as opener:
        response = opener.return_value.__enter__.return_value
        response.status = 200
        response.read.return_value = b'archive'
        assert publish.GitHub(REPO).download_artifact(10) == b'archive'
    first: Request = opener.call_args.args[0]
    assert first.get_header('Accept') == 'application/vnd.github+json'
    assert first.get_header('Authorization') == 'Bearer offline-token'
    redirect = HTTPRedirectHandler().redirect_request(
        first, io.BytesIO(), 302, 'Found', HTTPMessage(), 'https://storage.example.invalid/archive')
    assert redirect is not None and not redirect.has_header('Authorization')


def test_probe_build_contract(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    # The standalone report reader must enforce the same policy without a checkout.
    monkeypatch.setattr(release_artifacts, 'ROOT', tmp_path)
    report = tmp_path / 'release.xml'
    write_skips(report, (), '', '', release_artifacts.RELEASE_CASES)
    assert release_artifacts.test_totals(report, full_suite=True)['tests'] == 375
    write_skips(report, (), '', '', release_artifacts.RELEASE_CASES | release_artifacts.PROBE_CASES)
    with pytest.raises(AssertionError):
        release_artifacts.test_totals(report, full_suite=True)
    with pytest.raises(AssertionError, match='Probe cases in release suite'):
        release_artifacts.test_totals(report)
    with pytest.raises(AssertionError, match='Incorrect probe suite'):
        release_artifacts.test_totals(report, probes=True)
    symbols = {name: object() for name in (
        '_async_exit_test', '_async_start', '_async_loopback', '_AsyncPeer', '_AsyncBatch')}
    conftest.check_probe_symbols(SimpleNamespace(), False)
    conftest.check_probe_symbols(SimpleNamespace(**symbols), True)
    for name in symbols:
        with pytest.raises(pytest.UsageError, match=name):
            conftest.check_probe_symbols(SimpleNamespace(**{name: symbols[name]}), False)
        with pytest.raises(pytest.UsageError, match=name):
            conftest.check_probe_symbols(SimpleNamespace(**{k: v for k, v in symbols.items() if k != name}), True)


def test_async_private_surface_contract() -> None:
    names = ['AsyncConnection', 'AsyncPool', *(f'Async{i}' for i in range(10))]
    classes = {name: type(name, (), {}) for name in names}
    package = SimpleNamespace(__all__=names, **classes)
    attempt = type('RetryAttempt', (), {})
    retry = SimpleNamespace(RetryAttempt=attempt)
    conftest.check_async_private_surface(package, retry, False)
    with pytest.raises(pytest.UsageError, match='13'):
        conftest.check_async_private_surface(SimpleNamespace(__all__=names[:-1], **classes), retry, False)

    members = [('AsyncConnection', '_abandon'), ('AsyncConnection', '_retire'), ('AsyncPool', '_start')]
    for owner, name in members:
        setattr(classes[owner], name, object())
        with pytest.raises(pytest.UsageError, match=name):
            conftest.check_async_private_surface(package, retry, False)
        delattr(classes[owner], name)

    for owner, name in members:
        setattr(classes[owner], name, object())
    conftest.check_async_private_surface(package, retry, True)
    for owner, name in members:
        delattr(classes[owner], name)
        with pytest.raises(pytest.UsageError, match=name):
            conftest.check_async_private_surface(package, retry, True)
        setattr(classes[owner], name, object())
    setattr(attempt, '_extra', object())
    with pytest.raises(pytest.UsageError, match=r'RetryAttempt\._extra'):
        conftest.check_async_private_surface(package, retry, True)


@pytest.mark.parametrize('probes', [False, True])
def test_junit_requires_complete_disjoint_tracks(tmp_path: Path, probes: bool) -> None:
    report = tmp_path / 'track.xml'
    required = release_artifacts.PROBE_CASES if probes else release_artifacts.RELEASE_CASES
    other = release_artifacts.RELEASE_CASES if probes else release_artifacts.PROBE_CASES
    assert len(required) == (107 if probes else 375)
    write_skips(report, (), '', '', required)
    assert release_artifacts.test_totals(report, probes=probes, full_suite=True)['tests'] == len(required)
    for cases in (required - {min(required)}, required | {min(other)}):
        write_skips(report, (), '', '', cases)
        with pytest.raises(AssertionError):
            release_artifacts.test_totals(report, probes=probes, full_suite=True)


def test_probe_skips_require_exact_platform_and_provider(tmp_path: Path) -> None:
    from xml.etree import ElementTree

    target = 'windows-arm64'
    capabilities = dict(platform=target, free_threaded=True, unavailable={
        'pyarrow': 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64',
        'polars': 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI',
    })
    providers = tmp_path / 'providers.json'
    providers.write_text(json.dumps(capabilities))
    release = release_artifacts.allowed_skips(target, capabilities, probes=False)
    probes = release_artifacts.allowed_skips(target, capabilities, probes=True)
    assert not release.keys() & probes.keys()
    default = release_artifacts.allowed_skips(target, capabilities)
    assert default == release
    assert not default.keys() & release_artifacts.PROBE_CASES
    assert probes.keys() <= release_artifacts.PROBE_CASES
    assert len(probes) == 4 + 11 + 3
    assert probes['tests.test_async_runtime', 'test_two_forks_preserve_parent_socket_and_isolate_failure'] == (
        'requires os.register_at_fork')
    assert probes['tests.test_async_runtime', 'test_forked_child_runs_inherited_exit_hook_on_normal_exit'] == (
        'requires os.register_at_fork')
    assert ('tests.test_async_pool', 'test_pool_fork[84]') in release
    report = tmp_path / 'probes.xml'
    write_skips(report, (), '', '', release_artifacts.PROBE_CASES)
    tree = ElementTree.parse(report)
    suite = tree.getroot()
    suite.set('skipped', str(len(probes)))
    for case in suite:
        key = case.attrib['classname'], case.attrib['name']
        if key in probes:
            ElementTree.SubElement(case, 'skipped', message=probes[key])
    tree.write(report)
    assert release_artifacts.test_totals(report, target, providers, probes=True)['skipped'] == len(probes)
    skipped = suite.find('testcase/skipped')
    assert skipped is not None
    skipped.set('message', 'wrong reason')
    tree.write(report)
    with pytest.raises(AssertionError):
        release_artifacts.test_totals(report, target, providers, probes=True)
