"""Verify the actual release files and installed native identities for CI.

This utility does not build, run tests, sample performance, or publish. The
existing workflow owns those operations; this file keeps its shared identity
checks consistent between original wheels, sdist rebuilds, and PyPI downloads.
"""

from __future__ import annotations

import argparse
import base64
import csv
from email.message import Message
from email.parser import BytesParser
import hashlib
from importlib import import_module
from importlib.metadata import distribution, version
import io
import json
import os
from pathlib import Path, PurePosixPath
import platform
import re
import socket
import subprocess
import sys
import sysconfig
import tarfile
from tempfile import TemporaryDirectory
import time
import tomllib
from typing import Any, Callable, cast
from xml.etree import ElementTree
import zipfile

ROOT = Path(__file__).resolve().parents[1]
JSON_GUIDE = 'docs/shared-transcode-json.md'
MUSL_LICENSE_DIR = 'licenses/musllinux/libgcc-14.2.0-r6'
MUSL_LICENSE_NAMES = ('NOTICE.md', 'COPYING', 'COPYING.LIB', 'COPYING3',
                      'COPYING.RUNTIME', 'APKBUILD', 'SOURCE.json')
PLATFORM_TAGS = {
    'macos-arm64': 'macosx_11_0_arm64',
    'macos-x86_64': 'macosx_11_0_x86_64',
    'windows-x86_64': 'win_amd64',
    'windows-arm64': 'win_arm64',
    'linux-glibc-x86_64': 'manylinux_2_28_x86_64',
    'linux-glibc-aarch64': 'manylinux_2_28_aarch64',
    'linux-musl-x86_64': 'musllinux_1_2_x86_64',
    'linux-musl-aarch64': 'musllinux_1_2_aarch64',
}
RUST_TARGETS = (
    'aarch64-apple-darwin', 'x86_64-apple-darwin',
    'x86_64-pc-windows-msvc', 'aarch64-pc-windows-msvc',
    'x86_64-unknown-linux-gnu', 'aarch64-unknown-linux-gnu',
    'x86_64-unknown-linux-musl', 'aarch64-unknown-linux-musl',
)
PLATFORMS = tuple(PLATFORM_TAGS)
RUST_TARGET_FOR_PLATFORM = dict(zip(PLATFORMS, RUST_TARGETS, strict=True))
TAG_PLATFORMS = {tag: target for target, tag in PLATFORM_TAGS.items()}
PYTHONS = ('cp313', 'cp314', 'cp315')
RUNTIMES = tuple((python, python) for python in PYTHONS) + (
    ('cp314', 'cp314t'), ('cp315', 'cp315t'),
)
WINDOWS_PARALLEL_NA = frozenset({
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids0-extra0]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids1-extra1]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids2-extra2]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids3-extra3]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids4-extra4]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids5-extra5]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids6-extra6]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids7-extra7]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids8-extra8]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids9-extra9]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids10-extra10]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids11-extra11]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids12-extra12]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids13-extra13]',
    'test_parallel_cli_rejects_invalid_requests_before_import_or_output[case_ids14-extra14]',
    'test_free_threaded_entry_rejects_enabled_gil_before_loading_package',
    'test_parallel_consumptive_tasks_are_private_and_cleanup_follows_stop',
    'test_parallel_worker_failure_aborts_peers_and_closes_sessions[preparation]',
    'test_parallel_worker_failure_aborts_peers_and_closes_sessions[call]',
    'test_parallel_timeout_releases_barriers_and_reports_in_flight_work',
    'test_parallel_binds_each_designated_input_and_keeps_shared_default',
    'test_parallel_factory_inputs_are_private_reused_and_checked_for_mutation',
    'test_cold_first_observation_precedes_checks_and_default_stays_hot_only',
    'test_cold_first_guards_and_original_creation_error_are_preserved',
})
NOGIL_ONLY_NA = frozenset({
    'test_native_identity_retains_a_disabled_gil',
    *(f'test_nogil_real_materialization_and_ownership_overlap[{case}-{label}]'
      for case in ('atomic', 'busy', 'independent', 'closed-complete', 'closed-incomplete')
      for label in ('84', '97')),
    *(f'test_nogil_cross_batch_dict_keys_release_native_cache_and_keep_delivered_owners[{label}]'
      for label in ('84', '97')),
})
RESOURCE_NOGIL_ONLY_NA = frozenset({
    ('tests.test_streaming_resource_combinations',
     f'test_nogil_paused_prepared_rows_keep_atomic_ownership_during_concurrent_gc[{label}]')
    for label in ('84', '97')
})
WINDOWS_TLS_UNIX_NA = frozenset({
    *(f'test_unix_tls_diagnostic_identity_follows_explicit_name_only[{mode}]'
      for mode in ('REQUIRED', 'VERIFY_CA', 'VERIFY_IDENTITY')),
    'test_default_plain_unix_connection_retains_no_tls_snapshot',
})

WINDOWS_POOL_NA = frozenset({
    *((f'test_fork[{label}-{first}]', 'requires fork')
      for label in ('84', '97') for first in ('command', 'ping', 'stream', 'stats')),
    *((f'test_delivery_packets[{label}-{database}-{init}-{multi}]', 'uses the owned Unix fixture socket')
      for label in ('84', '97') for database in ('None', 'sqlaero_test')
      for init in ('None', 'SET @seed=73') for multi in (False, True)),
    *((f'test_wire_cleanup_and_probe_interrupt[{label}-{mode}]', 'uses the owned Unix fixture socket')
      for label in ('84', '97') for mode in ('probe', 'custom', 'exit', 'rollback_custom',
                                            'rollback_exit', 'pool_gc', 'checkout_gc', 'clean_close')),
    *((f'test_interrupt_idle_close[{label}-{kind}]', 'requires POSIX interval timers')
      for label in ('84', '97') for kind in ('custom', 'exit')),
})


def columnar_cases(backend: str) -> set[tuple[str, str]]:
    """Enumerate only cases that require the selected output implementation."""
    memory = 'tests.test_columnar_memory_and_ss'
    geometry = 'tests.test_geometry_vector_decode'
    cases = {(memory, f'test_zero_does_not_read[{backend}]')}
    for label in ('84', '97'):
        for factory in (f'{backend}Cursor', f'SS{backend}Cursor'):
            cases.add(('tests.test_local_infile',
                       f'test_every_cursor_completes_file_and_memory_uploads[{label}-{factory}]'))
        cases.add((memory, f'test_hard_limit[{backend}-{label}]'))
        cases.add((geometry, f'test_vector_out[{backend}-{label}]'))
        for name in ('test_isolated', 'test_replaced'):
            cases.add(('tests.test_columnar_optional_deps', f'{name}[{backend}-{label}]'))
        for prepared in (False, True):
            for name in ('test_fetch', 'test_nextset', 'test_mapping', 'test_precision',
                         'test_invalid_content'):
                cases.add(('tests.test_columnar_outputs', f'{name}[{label}-{prepared}-{backend}]'))
            for name in ('test_prefix', 'test_shared_pool', 'test_set_prefix'):
                cases.add((memory, f'{name}[{backend}-{prepared}-{label}]'))
            cases.add((geometry, f'test_nested[{backend}-{prepared}-{label}]'))
    return cases


FEATURE_PROVIDER_NA = {
    'pyarrow': frozenset({
        *(('tests.test_async_cursor', f'test_arrow_released_with_retained_traceback[{cancel}-{prepared}]')
          for cancel in (False, True) for prepared in (False, True)),
        ('tests.test_async_wave1_probes', 'test_p3_provider[pyarrow]'),
        ('tests.test_async_bridge', 'test_native_rollover[pyarrow]'),
        ('tests.test_async_bridge', 'test_arrow_export_and_release'),
        ('tests.test_async_bridge', 'test_cancelled_arrow_releases_before_gc'),
        ('tests.test_async_bridge', 'test_arrow_capsule_observer_does_not_delay_release'),
        ('tests.test_async_bridge', 'test_table_stream_survives_column_rollover[pyarrow]'),
        ('tests.test_async_bridge', 'test_table_stream_survives_column_rollover[pandas]'),
        *columnar_cases('Arrow'),
        *columnar_cases('Pandas'),
        *(('tests.test_local_infile', f'test_optional_source_types[{label}-pyarrow]')
          for label in ('84', '97')),
        ('tests.test_public_typing', 'test_installed_columnar_selector[pyarrow-Table-ArrowCursor]'),
        ('tests.test_columnar_memory_and_ss', 'test_traceback'),
        ('tests.test_columnar_memory_and_ss', 'test_interrupted_bridge'),
        ('tests.test_columnar_memory_and_ss', 'test_unconsumed_capsule'),
        ('tests.test_feature_expansion_a_planner', 'test_arrow_natural_table_keeps_the_shared_row_role'),
        ('tests.test_feature_expansion_a_planner', 'test_nested_arrow_cells_publish_actual_writer_roles'),
        ('tests.test_feature_expansion_a_planner', 'test_prepared_display_rejects_nested_arrow_parameters'),
        ('tests.test_feature_expansion_a_escape', 'test_arrow_natural_table_projection_uses_shared_shapes'),
        ('tests.test_feature_expansion_a', 'test_native_rows_consume_provider_columns_directly[pyarrow]'),
        ('tests.test_feature_expansion_a', 'test_native_rows_keep_dictionary_labels_as_values_and_reject_nested_cells'),
        ('tests.test_feature_expansion_a', 'test_native_provider_text_and_binary_keep_bounded_fragments_and_error_offsets[pyarrow]'),
        *(('tests.test_binding_time_context_optional', f'{function}[{kind}-{prepared}-{label}]')
          for function in ('test_optional_aware_cells_reject_non_utc_hint_before_target_send',
                           'test_optional_all_null_timezone_columns_still_write_sql_null')
          for kind in ('pandas_arrow', 'arrow_array', 'arrow_batch', 'arrow_table')
          for prepared in (False, True) for label in ('84', '97')),
        *(('tests.test_binding_time_context_optional',
           f'test_optional_aware_cells_reject_an_unconfirmed_system_timezone_hint[arrow_table-{prepared}-{label}]')
          for prepared in (False, True) for label in ('84', '97')),
        *(('tests.test_binding_time_context_optional',
           f'test_optional_naive_or_unrelated_hint_does_not_create_a_timezone_refusal[{scenario}-{kind}-{prepared}-{label}]')
          for scenario in ('naive_non_utc', 'aware_non_timezone') for kind in ('pandas_arrow', 'arrow_table')
          for prepared in (False, True) for label in ('84', '97')),
        *(('tests.test_callproc_cursor',
           f'test_out_requires_literal_none_before_target_send[{label}-{source}-{prepared}-{kind}]')
          for source in ('arrow-null', 'arrow-list-containing-null',
                         'arrow-struct-containing-null', 'arrow-dictionary-list')
          for label in ('84', '97') for prepared in (False, True)
          for kind in ('Cursor', 'DictCursor', 'SSCursor', 'SSDictCursor')),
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
    }),
    'polars': frozenset({
        ('tests.test_async_wave1_probes', 'test_p3_provider[polars]'),
        ('tests.test_async_bridge', 'test_native_rollover[polars]'),
        ('tests.test_async_bridge', 'test_table_stream_survives_column_rollover[polars]'),
        *columnar_cases('Polars'),
        *(('tests.test_local_infile', f'test_optional_source_types[{label}-polars]')
          for label in ('84', '97')),
        ('tests.test_public_typing', 'test_installed_columnar_selector[polars-DataFrame-PolarsCursor]'),
        *(('tests.test_columnar_memory_and_ss', f'test_recursive_views[{label}]')
          for label in ('84', '97')),
        ('tests.test_feature_expansion_a', 'test_native_rows_consume_provider_columns_directly[polars]'),
        *(('tests.test_binding_time_context_optional', f'{function}[{kind}-{prepared}-{label}]')
          for function in ('test_optional_aware_cells_reject_non_utc_hint_before_target_send',
                           'test_optional_all_null_timezone_columns_still_write_sql_null')
          for kind in ('polars_series', 'polars_table')
          for prepared in (False, True) for label in ('84', '97')),
        *(('tests.test_binding_time_context_optional',
           f'test_optional_naive_or_unrelated_hint_does_not_create_a_timezone_refusal[{scenario}-polars_table-{prepared}-{label}]')
          for scenario in ('naive_non_utc', 'aware_non_timezone')
          for prepared in (False, True) for label in ('84', '97')),
        *(('tests.test_callproc_cursor', f'{function}[{label}-{source}-{prepared}-{kind}]')
          for function, source in (
              ('test_out_requires_literal_none_before_target_send', 'polars-null'),
              ('test_literal_none_out_survives_shared_source_preparation', 'polars-object'))
          for label in ('84', '97') for prepared in (False, True)
          for kind in ('Cursor', 'DictCursor', 'SSCursor', 'SSDictCursor')),
    }),
}

# Collection has no parametrized node when its actual optional provider is
# absent. Keep exact module identities; this is not a wildcard test exemption.
# Columnar output modules import providers per case. Their row, preflight and
# other-backend checks must still collect on every supported wheel.
PROVIDER_COLLECTION_NA = {
    'pyarrow': frozenset({
        'tests.test_arrow_input',
        'tests.test_shared_arrow_input',
        'tests.test_shared_arrow_compound',
        'tests.test_shared_arrow_names',
        'tests.test_shared_arrow_native_control',
        'tests.test_shared_arrow_temporal',
        'tests.test_shared_pandas_declared_dtype',
        'tests.test_shared_pandas_compound_rows',
        'tests.test_shared_provider_diagnostics',
    }),
    'polars': frozenset({'tests.test_polars_input', 'tests.test_shared_polars_input'}),
}


def digest(path: Path) -> str:
    """Hash file contents without loading a distribution into Python memory."""
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def release_project() -> dict[str, Any]:
    """Read the distribution contract from the frozen checkout."""
    return tomllib.loads((ROOT / 'pyproject.toml').read_text(encoding='utf-8'))['project']


def release_version() -> str:
    """Read the sole Python distribution version from the frozen checkout."""
    return str(release_project()['version'])


def license_materials() -> dict[str, str]:
    """Hash actual source materials and reject broken or empty notice links."""
    notices = ROOT / 'THIRD_PARTY_NOTICES.md'
    links = re.findall(r'\]\((licenses/third-party/[^)]+)\)', notices.read_text(encoding='utf-8'))
    assert links, 'The third-party inventory has no original-text links'
    for name in links:
        path = ROOT / name
        assert path.resolve().is_relative_to((ROOT / 'licenses/third-party').resolve()), name
        assert path.is_file() and path.stat().st_size > 0, ('Missing license material', name)
    paths = [ROOT / 'LICENSE', notices,
             *sorted((ROOT / 'licenses/third-party').rglob('*'))]
    result: dict[str, str] = {}
    for path in paths:
        assert not path.is_symlink(), ('License material must be an owned file', path)
        if path.is_file():
            assert path.stat().st_size > 0, path
            result[path.relative_to(ROOT).as_posix()] = digest(path)
    return result


def source_notices(targets: list[str], output: Path, *, quiet: bool = False) -> None:
    """Check the actual locked production graphs against the notice inventory.

    cargo tree normal/build edges use each target's real feature selection.
    Unfiltered metadata and a diff of newly added packages cannot prove this.
    Existing extra-target notices are deliberately retained.
    """
    materials = license_materials()
    vendored_headers: dict[str, object] = {}
    if (ROOT / 'crates/sqlaero-python/src/input/cpython_shim.c').is_file():
        vendor = ROOT / 'third-party/pythoncapi-compat'
        source = json.loads((vendor / 'SOURCE.json').read_text(encoding='utf-8'))
        assert source['repository'] == 'https://github.com/python/pythoncapi-compat', source
        assert re.fullmatch(r'[0-9a-f]{40}', source['commit']), source
        assert source['license'] == '0BSD', source
        for name, expected in source['files'].items():
            original = vendor / name
            assert original.resolve().is_relative_to(vendor.resolve()), original
            assert digest(original) == expected, ('Vendored header provenance mismatch', original)
        shipped = ROOT / 'licenses/third-party/pythoncapi-compat-d3ebabf'
        assert json.loads((shipped / 'PROVENANCE.json').read_text(encoding='utf-8')) == source
        assert digest(shipped / 'COPYING') == digest(vendor / 'COPYING')
        vendored_headers['pythoncapi-compat'] = source
    inventory: dict[tuple[str, str], tuple[str, str]] = {}
    for line in (ROOT / 'THIRD_PARTY_NOTICES.md').read_text(encoding='utf-8').splitlines():
        fields = [field.strip() for field in line.split('|')]
        if len(fields) == 6 and fields[1] not in ('Package', '---'):
            key = fields[1], fields[2]
            assert key not in inventory, ('Duplicate third-party entry', key)
            inventory[key] = fields[3], fields[4]
    locked = {(item['name'], item['version']): item
              for item in tomllib.loads((ROOT / 'Cargo.lock').read_text(encoding='utf-8'))['package']}
    rust_version = str(tomllib.loads((ROOT / 'Cargo.toml').read_text(encoding='utf-8'))
                       ['workspace']['package']['version'])
    for path in (ROOT / 'licenses/third-party').glob('*/SOURCE.json'):
        source = json.loads(path.read_text(encoding='utf-8'))
        key = source['package'], source['version']
        assert source['crate_sha256'] == locked[key]['checksum'], ('Crate provenance mismatch', key)
        assert inventory[key][0] == source['declared_license'], ('License expression mismatch', key)
        for material in source['materials']:
            original = path.parent / material['path']
            assert original.resolve().is_relative_to(path.parent.resolve()), original
            assert digest(original) == material['sha256'], ('Original text changed', original)
    graphs: dict[str, list[list[str]]] = {}
    union: set[tuple[str, str]] = set()
    for target in targets:
        assert target in RUST_TARGETS, target
        process = subprocess.run([
            os.environ.get('CARGO', 'cargo'), 'tree', '--locked',
            '-p', 'sqlaero-python', '--target', target, '--edges', 'normal,build',
            '--prefix', 'none', '--format', '{p}',
        ], cwd=ROOT, check=True, capture_output=True, text=True)
        packages = {(match[1], match[2]) for line in process.stdout.splitlines()
                    if (match := re.match(r'^([\w-]+) v([^\s]+)', line)) is not None}
        assert ('sqlaero-python', rust_version) in packages, ('No production graph', target)
        packages -= {('sqlaero-python', rust_version), ('sqlaero-core', rust_version),
                     ('sqlaero-transcode', rust_version)}
        assert packages, target
        for key in packages:
            assert key in locked, ('Graph package is not locked', target, key)
            assert key in inventory, ('Missing third-party inventory entry', target, key)
            prefix = f'licenses/third-party/{key[0]}-{key[1]}/'
            links = re.findall(r'\]\(([^)]+)\)', inventory[key][1])
            originals = [name for name in links if name.startswith(prefix) and not name.endswith('/SOURCE.json')]
            assert originals and all(name in materials for name in originals), (
                'Missing original license texts', target, key)
        union.update(packages)
        graphs[target] = [list(key) for key in sorted(packages)]
    result = {'cargo_lock_sha256': digest(ROOT / 'Cargo.lock'),
              'graphs': graphs, 'union_packages': len(union), 'license_files': materials,
              'vendored_headers': vendored_headers}
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(result, indent=2) + '\n', encoding='utf-8')
    if not quiet:
        print(f'Validated {len(union)} production dependencies across {len(graphs)} targets')


def python_bounds(value: str) -> list[str]:
    """Compare the two release bounds independently of order and spacing."""
    return sorted(re.sub(r'^(>=|<)\s+', r'\1', part.strip()) for part in value.split(','))


def verify_metadata(parsed: Message, project: dict[str, Any]) -> None:
    """Check the exact metadata emitted for this project's four optional groups."""
    assert parsed.get_all('Name') == [project['name']] == ['sqlaero']
    assert parsed.get_all('Version') == [project['version']]
    bounds = parsed.get_all('Requires-Python', [])
    assert len(bounds) == 1 and python_bounds(bounds[0]) == python_bounds(project['requires-python']) == [
        '<3.16', '>=3.13'], bounds
    classifiers = sorted(parsed.get_all('Classifier', []))
    assert classifiers == sorted(project['classifiers']), classifiers
    prefix = 'Programming Language :: Python :: '
    minors = [item.removeprefix(prefix) for item in classifiers if item.startswith(prefix + '3.')]
    assert minors == ['3.13', '3.14', '3.15'], minors
    extras: dict[str, list[str]] = project['optional-dependencies']
    assert sorted(parsed.get_all('Provides-Extra', [])) == sorted(extras) == [
        'arrow', 'pandas', 'polars', 'vector']
    expected = sorted((group, requirement) for group, requirements in extras.items()
                      for requirement in requirements)
    actual: list[tuple[str, str]] = []
    for requirement in parsed.get_all('Requires-Dist', []):
        package, _, marker = requirement.partition(';')
        match = re.fullmatch(r"""extra\s*==\s*(['"])(\w+)\1""", marker.strip())
        assert match, requirement
        actual.append((match[2], package.strip()))
    assert sorted(actual) == expected, actual


def verify_release_members(names: list[str]) -> None:
    """Reject Claude instructions and local configuration at any archive depth."""
    for name in names:
        parts = PurePosixPath(name).parts
        assert not {'.claude', 'CLAUDE.md', 'CLAUDE.local.md'}.intersection(parts), (
            'Unexpected Claude member', name)


def sdist_record(path: Path) -> dict[str, Any]:
    """Check the README guide and license bytes in the canonical source archive."""
    expected = license_materials()
    with tarfile.open(path) as archive:
        verify_release_members(archive.getnames())
        prefix = f'sqlaero-{release_version()}/'
        for name in ('pyproject.toml', 'PKG-INFO', 'Cargo.lock'):
            assert archive.getmember(prefix + name).isfile(), name
        config = archive.extractfile(prefix + 'pyproject.toml')
        metadata = archive.extractfile(prefix + 'PKG-INFO')
        assert config is not None and metadata is not None
        with config, metadata:
            parsed = BytesParser().parse(metadata)
            verify_metadata(parsed, release_project())
            verify_metadata(parsed, tomllib.load(config)['project'])
        readme = archive.extractfile(prefix + 'README.md')
        assert readme is not None
        with readme:
            link, = re.findall(r'\[JSON input guide\]\(([^)]+)\)', readme.read().decode('utf-8'))
        guide_member = (PurePosixPath('README.md').parent / link).as_posix()
        assert guide_member == JSON_GUIDE, ('Unexpected sdist JSON guide link', link)
        guide = archive.extractfile(prefix + guide_member)
        assert guide is not None, ('Missing sdist JSON guide', guide_member)
        with guide:
            guide_bytes = guide.read()
        assert guide_bytes == (ROOT / JSON_GUIDE).read_bytes(), ('sdist JSON guide differs from source', guide_member)
        for name, sha in (expected | musl_license_materials()).items():
            member = archive.getmember(prefix + name)
            assert member.isfile(), ('Expected a regular sdist license file', name)
            stream = archive.extractfile(member)
            assert stream is not None
            with stream:
                hashed = hashlib.sha256()
                while chunk := stream.read(1024 * 1024):
                    hashed.update(chunk)
                assert hashed.hexdigest() == sha, (
                    'sdist license differs from source', name)
    return {'file': path.name, 'sha256': digest(path), 'bytes': path.stat().st_size,
            'license_file_count': len(expected), 'json_guide_member': guide_member,
            'json_guide_sha256': hashlib.sha256(guide_bytes).hexdigest()}


def musl_license_materials() -> dict[str, str]:
    """Read only the frozen Alpine libgcc redistribution materials."""
    return {f'{MUSL_LICENSE_DIR}/{name}': digest(ROOT / MUSL_LICENSE_DIR / name)
            for name in MUSL_LICENSE_NAMES}


def libgcc_component(archive: zipfile.ZipFile, directory: str, target: str) -> tuple[dict[str, Any], dict[str, Any], dict[str, Any]]:
    """Relate the repaired ELF member to its audited Alpine package and SBOM."""
    source = json.loads((ROOT / MUSL_LICENSE_DIR / 'SOURCE.json').read_bytes())
    assert digest(ROOT / MUSL_LICENSE_DIR / 'APKBUILD') == source['alpine_recipe_sha256']
    architecture = target.removeprefix('linux-musl-')
    expected = source['architectures'][architecture]
    member, = (name for name in archive.namelist()
               if re.fullmatch(r'sqlaero\.libs/libgcc_s-[0-9a-f]+\.so\.1', name))
    sha = hashlib.sha256(archive.read(member)).hexdigest()
    assert sha == expected['repaired_wheel_member_sha256'], ('Unverified Alpine libgcc bytes', target, member, sha)
    assert member == f"sqlaero.libs/libgcc_s-{expected['apk_library_sha256'][:8]}.so.1", member
    sbom_path = f'{directory}/sboms/auditwheel.cdx.json'
    sbom = json.loads(archive.read(sbom_path))
    component, = (item for item in sbom['components'] if item['name'] == 'libgcc')
    purl = f"pkg:apk/alpine/libgcc@{source['version']}"
    assert component['purl'] == purl and component['version'] == source['version']
    parent = sbom['metadata']['component']['bom-ref']
    parent_dependencies, = (item['dependsOn'] for item in sbom['dependencies'] if item['ref'] == parent)
    assert component['bom-ref'] in parent_dependencies, ('SBOM does not link libgcc to the wheel', member)
    record = dict(member=member, sha256=sha, sbom=sbom_path, version=source['version'], purl=purl,
                  expression=source['libgcc_license_expression'])
    return record, sbom, component


def record_row(name: str, data: bytes) -> tuple[str, str, str]:
    """Return a standard RECORD row for an archived file."""
    encoded = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).decode('ascii').rstrip('=')
    return name, f'sha256={encoded}', str(len(data))


def verify_wheel_record(archive: zipfile.ZipFile, directory: str) -> None:
    """Check all archive files and hashes in a musllinux wheel's RECORD."""
    record = f'{directory}/RECORD'
    members = [entry.filename for entry in archive.infolist() if not entry.is_dir()]
    assert len(members) == len(set(members)), 'Duplicate wheel member'
    rows = list(csv.reader(io.StringIO(archive.read(record).decode('utf-8'))))
    assert len(rows) == len(members) and {row[0] for row in rows} == set(members), record
    for name, digest_value, size in rows:
        expected = (name, '', '') if name == record else record_row(name, archive.read(name))
        assert (name, digest_value, size) == expected, ('Invalid wheel RECORD row', name)


def add_musl_licenses(path: Path) -> None:
    """Add the verified libgcc materials after the existing musl wheel repair."""
    tag = path.stem.rsplit('-', 1)[1]
    assert tag.startswith('musllinux_1_2_'), path
    materials = musl_license_materials()
    with TemporaryDirectory(dir=path.parent) as temporary:
        staged = Path(temporary) / path.name
        with zipfile.ZipFile(path) as archive, zipfile.ZipFile(staged, 'w', zipfile.ZIP_DEFLATED) as output:
            metadata, = (name for name in archive.namelist() if name.endswith('.dist-info/METADATA'))
            directory = metadata.rsplit('/', 1)[0]
            verify_wheel_record(archive, directory)
            libgcc, sbom, component = libgcc_component(archive, directory, TAG_PLATFORMS[tag])
            component['licenses'] = [{'expression': libgcc['expression']}]
            component['hashes'] = [{'alg': 'SHA-256', 'content': libgcc['sha256']}]
            header, separator, body = archive.read(metadata).partition(b'\n\n')
            assert separator
            original_license = b'License-Expression: MIT'
            assert header.splitlines().count(original_license) == 1, metadata
            archive_license = f"License-Expression: MIT AND ({libgcc['expression']})".encode('ascii')
            header = header.replace(original_license, archive_license)
            declared = b''.join(f'\nLicense-File: {name}'.encode('ascii') for name in materials)
            replace = {metadata: header + declared + separator + body,
                       libgcc['sbom']: (json.dumps(sbom, indent=2) + '\n').encode('utf-8')}
            record = f'{directory}/RECORD'
            rows: list[tuple[str, str, str]] = []
            for member in archive.infolist():
                if member.filename != record:
                    data = replace.get(member.filename)
                    if data is None:
                        data = archive.read(member)
                    output.writestr(member, data)
                    if not member.is_dir():
                        rows.append(record_row(member.filename, data))
            for name in materials:
                member_name = f'{directory}/licenses/{name}'
                assert member_name not in archive.namelist(), member_name
                data = (ROOT / name).read_bytes()
                output.writestr(member_name, data)
                rows.append(record_row(member_name, data))
            contents = io.StringIO()
            csv.writer(contents, lineterminator='\n').writerows([*rows, (record, '', '')])
            output.writestr(record, contents.getvalue().encode('utf-8'))
        wheel_record(staged)
        staged.replace(path)


def wheel_record(path: Path) -> dict[str, Any]:
    """Check ABI, platform, metadata and the single native member of a wheel."""
    name, package_version, python, abi, tag = path.stem.split('-')
    assert name == 'sqlaero' and package_version == release_version(), path.name
    assert (python, abi) in RUNTIMES, (python, abi)
    assert tag in TAG_PLATFORMS, tag
    target = TAG_PLATFORMS[tag]
    with zipfile.ZipFile(path) as archive:
        names = archive.namelist()
        verify_release_members(names)
        native = [entry for entry in names
                  if entry.startswith('sqlaero/_sqlaero') and entry.endswith(('.so', '.pyd'))]
        metadata = [entry for entry in names if entry.endswith('.dist-info/METADATA')]
        assert len(native) == len(metadata) == 1, (native, metadata)
        parsed = BytesParser().parsebytes(archive.read(metadata[0]))
        verify_metadata(parsed, release_project())
        materials = license_materials()
        libgcc: dict[str, Any] | None = None
        if target.startswith('linux-musl-'):
            directory = metadata[0].rsplit('/', 1)[0]
            libgcc, _, component = libgcc_component(archive, directory, target)
            assert parsed['License-Expression'] == f"MIT AND ({libgcc['expression']})", path.name
            assert component.get('licenses') == [{'expression': libgcc['expression']}], libgcc
            assert component.get('hashes') == [{'alg': 'SHA-256', 'content': libgcc['sha256']}], libgcc
            verify_wheel_record(archive, directory)
            runtime_materials = musl_license_materials()
            materials.update(runtime_materials)
            libgcc.update(license_files=runtime_materials,
                          sbom_sha256=hashlib.sha256(archive.read(libgcc['sbom'])).hexdigest(),
                          record_sha256=hashlib.sha256(archive.read(f'{directory}/RECORD')).hexdigest())
        declared = parsed.get_all('License-File', [])
        assert len(declared) == len(set(declared)) and set(declared) == set(materials), (
            'Wheel License-File declarations differ from source', path.name)
        prefix = metadata[0].rsplit('/', 1)[0] + '/licenses/'
        for name, sha in materials.items():
            assert hashlib.sha256(archive.read(prefix + name)).hexdigest() == sha, (
                'Wheel license differs from source', path.name, name)
        native_hash = hashlib.sha256(archive.read(native[0])).hexdigest()
    record: dict[str, Any] = {'file': path.name, 'sha256': digest(path), 'bytes': path.stat().st_size,
            'version': package_version, 'python': python, 'abi': abi, 'platform': target,
            'native_member': native[0], 'native_sha256': native_hash,
            'license_file_count': len(materials),
            'license_materials_sha256': hashlib.sha256(
                json.dumps(materials, sort_keys=True).encode('utf-8')).hexdigest()}
    if libgcc is not None:
        record['musl_libgcc'] = libgcc
    return record


def installed(wheel: Path, output: Path, kind: str, sdist: Path | None) -> None:
    """Require the current interpreter to load the native bytes in this wheel."""
    # Public packaging tags inspect the actual interpreter and ELF loader.
    # This distinguishes musl from glibc and native ARM64 from x64 emulation.
    # packaging is an existing pytest dependency, never a product dependency.
    from packaging.tags import Tag, sys_tags

    record = wheel_record(wheel)
    assert Tag(str(record['python']), str(record['abi']),
               PLATFORM_TAGS[str(record['platform'])]) in sys_tags(), wheel.name
    free_threaded = bool(sysconfig.get_config_var('Py_GIL_DISABLED'))
    assert str(record['abi']).endswith('t') == free_threaded, record
    gil_enabled = cast(Callable[[], bool], getattr(sys, '_is_gil_enabled'))
    before_import = bool(gil_enabled())
    assert before_import is not free_threaded, 'Interpreter has an unexpected GIL mode'
    package = import_module('sqlaero')
    native = import_module('sqlaero._sqlaero')
    assert bool(gil_enabled()) == before_import, 'Extension import changed the GIL mode'
    location = Path(cast(str, native.__file__)).resolve()
    package_location = Path(cast(str, package.__file__)).resolve()
    prefix = Path(sys.prefix).resolve()
    assert location.is_relative_to(prefix) and package_location.is_relative_to(prefix), location
    assert digest(location) == record['native_sha256'], location
    assert version('sqlaero') == record['version']
    package_files = distribution('sqlaero')
    metadata_file = next(file for file in package_files.files or ()
                         if str(file).endswith('.dist-info/METADATA'))
    license_root = Path(str(package_files.locate_file(metadata_file))).parent / 'licenses'
    for name, sha in license_materials().items():
        assert digest(license_root / name) == sha, ('Installed license differs from source', name)
    if libgcc := record.get('musl_libgcc'):
        libgcc = cast(dict[str, Any], libgcc)
        for name, sha in libgcc['license_files'].items():
            assert digest(license_root / name) == sha, ('Installed libgcc license differs from source', name)
        library = (location.parent.parent / libgcc['member']).resolve()
        assert library.is_relative_to(prefix) and digest(library) == libgcc['sha256'], library
        maps = Path('/proc/self/maps').read_text(encoding='utf-8').splitlines()
        loaded = {parts[5] for line in maps if len(parts := line.split(maxsplit=5)) == 6}
        assert str(library) in loaded, ('Bundled libgcc is not loaded', library)
        libgcc['loaded_path'] = str(library)
    assert record['python'] == f'cp{sys.version_info.major}{sys.version_info.minor}'
    machine = platform.machine().lower()
    assert machine in ({'arm64', 'aarch64'} if str(record['platform']).endswith(('arm64', 'aarch64'))
                       else {'amd64', 'x86_64'}), machine
    record.update(kind=kind, executable=sys.executable, prefix=str(prefix),
                  package=str(package_location), native=str(location), python_version=sys.version,
                  machine=machine, operating_system=platform.platform(),
                  python_platform=sysconfig.get_platform(), libc=platform.libc_ver(),
                  free_threaded=free_threaded, gil_enabled=bool(gil_enabled()),
                  source_commit=subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=ROOT, text=True).strip(),
                  cargo_lock_sha256=digest(ROOT / 'Cargo.lock'))
    # Build dependencies follow the actual compiler host as well as the target.
    # The canonical source job's cross-target graphs alone cannot establish
    # every native host graph. Reuse this same gate at each real installation.
    notices = output.with_name(f'{kind}-notices.json')
    source_notices([RUST_TARGET_FOR_PLATFORM[str(record['platform'])]], notices, quiet=True)
    record['production_notices_sha256'] = digest(notices)
    if sdist is not None:
        record['sdist_sha256'] = digest(sdist)
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(record, indent=2) + '\n', encoding='utf-8')
    print(json.dumps(record))


def extract(path: Path, destination: Path, expected: str) -> None:
    """Extract only the exact canonical sdist into a fresh independent directory."""
    assert digest(path) == expected, 'canonical sdist hash mismatch'
    sdist_record(path)
    assert not destination.exists(), destination
    destination.mkdir(parents=True)
    with tarfile.open(path) as archive:
        archive.extractall(destination, filter='data')
    roots = list(destination.iterdir())
    assert len(roots) == 1 and roots[0].is_dir(), roots
    assert (roots[0] / 'Cargo.lock').is_file()
    assert (roots[0] / 'third-party/jiter/src/lib.rs').is_file()
    print(roots[0].resolve().as_posix())


def download(package_version: str, manifest_path: Path, destination: Path, output: Path) -> None:
    """Download this interpreter's PyPI wheel and require its tested hash.

    Index propagation receives the same six bounded attempts as the original
    release workflow. This operation never chooses an older version or builds
    a source fallback when the requested platform wheel is unavailable.
    """
    release: dict[str, Any] = json.loads(manifest_path.read_text(encoding='utf-8'))
    assert package_version == release['version'] == release_version()
    destination.mkdir(parents=True, exist_ok=True)
    for attempt in range(6):
        result = subprocess.run([
            sys.executable, '-m', 'pip', 'download', '--index-url', 'https://pypi.org/simple',
            '--no-cache-dir', '--no-deps', '--only-binary=:all:',
            f'sqlaero=={package_version}', '--dest', str(destination),
        ], check=False)
        if result.returncode == 0:
            break
        if attempt == 5:
            result.check_returncode()
        time.sleep(10)
    wheels = list(destination.glob('*.whl'))
    assert len(wheels) == 1, wheels
    wheel = wheels[0]
    record = next(row for row in release['wheels'] if row['file'] == wheel.name)
    assert digest(wheel) == record['sha256'], 'PyPI wheel differs from the tested bundle'
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps({'index': 'https://pypi.org/simple', 'file': wheel.name,
                                  'sha256': record['sha256']}, indent=2) + '\n', encoding='utf-8')


def prepare_providers(identity: Path, output: Path) -> None:
    """Install the four frozen optional providers for this actual CI runtime.

    Known upstream wheel gaps remain explicit unavailable capabilities. An
    unexpected install/import failure is never downgraded to that state.
    """
    from importlib.util import find_spec
    record: dict[str, Any] = json.loads(identity.read_text(encoding='utf-8'))
    target = str(record['platform'])
    free = bool(sysconfig.get_config_var('Py_GIL_DISABLED'))
    assert target in PLATFORM_TAGS and free == bool(record['free_threaded'])
    gil = cast(Callable[[], bool], getattr(sys, '_is_gil_enabled'))
    assert bool(gil()) is not free
    packages = {'numpy': '2.5.4', 'pandas': '3.1.0', 'pyarrow': '26.0.0', 'polars': '2.1.0'}
    unavailable: dict[str, str] = {}
    if target == 'windows-arm64':
        unavailable['pyarrow'] = 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64'
    if free:
        unavailable['polars'] = 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI'
    required = {name: selected for name, selected in packages.items() if name not in unavailable}
    output.parent.mkdir(parents=True, exist_ok=True)
    pip_report = output.with_suffix('.pip.json')
    subprocess.run([sys.executable, '-m', 'pip', 'install', '--disable-pip-version-check',
                    '--only-binary=:all:', '--report', str(pip_report),
                    *[f'{name}=={selected}' for name, selected in required.items()]], check=True)
    loaded: dict[str, Any] = {}
    for name, selected in required.items():
        before = bool(gil())
        module = import_module(name)
        actual = str(getattr(module, '__version__'))
        after = bool(gil())
        assert actual == selected and before is after is not free, (name, actual, before, after)
        loaded[name] = {'version': actual, 'gil_before': before, 'gil_after': after}
    for name in unavailable:
        assert find_spec(name) is None, ('Unexpected provider changes the frozen capability context', name)
    result = {'platform': target, 'free_threaded': free, 'packages': loaded,
              'unavailable': unavailable, 'pip_report_sha256': digest(pip_report),
              'has_os_mkfifo': hasattr(os, 'mkfifo'),
              'has_socket_af_unix': hasattr(socket, 'AF_UNIX')}
    output.write_text(json.dumps(result, indent=2) + '\n', encoding='utf-8')
    print(json.dumps(result))


def test_totals(path: Path, target: str | None = None, providers: Path | None = None) -> dict[str, int]:
    """Read the actual JUnit outcome rather than inferring tests from filenames."""
    root = ElementTree.parse(path).getroot()
    suites = [root] if root.tag == 'testsuite' else list(root.findall('testsuite'))
    totals = {name: sum(int(suite.get(name, '0')) for suite in suites)
              for name in ('tests', 'failures', 'errors', 'skipped')}
    assert totals['tests'] > 0 and totals['failures'] == totals['errors'] == 0, (path, totals)
    windows = target in ('windows-x86_64', 'windows-arm64')
    free: bool | None = None
    unavailable: dict[str, str] = {}
    mkfifo_absent = False
    af_unix_absent = False
    if providers is not None:
        capabilities: dict[str, Any] = json.loads(providers.read_text(encoding='utf-8'))
        assert target is None or capabilities['platform'] == target
        assert capabilities['platform'] in PLATFORMS
        assert type(capabilities['free_threaded']) is bool
        free = capabilities['free_threaded']
        unavailable = capabilities['unavailable']
        mkfifo_absent = capabilities.get('has_os_mkfifo') is False
        af_unix_absent = capabilities.get('has_socket_af_unix') is False
        assert set(unavailable) <= {'polars', 'pyarrow'}
        if 'polars' in unavailable:
            assert capabilities['free_threaded'] is True
            assert unavailable['polars'] == 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI'
        if 'pyarrow' in unavailable:
            assert capabilities['platform'] == 'windows-arm64'
            assert unavailable['pyarrow'] == 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64'
    baseline_skips = 0
    seen: set[tuple[str | None, str | None]] = set()
    for case in root.iter('testcase'):
        skipped = case.find('skipped')
        if skipped is not None:
            identity = (case.get('classname'), case.get('name'))
            unix_socket = (not windows and identity == (
                'tests.test_public_connection',
                'test_windows_unix_socket_is_rejected_without_tcp_fallback')
                and skipped.get('message') == 'Windows explicitly rejects the Unix-only transport')
            parallel = (windows and identity[0] == 'tests.test_benchmark_parallel'
                        and identity[1] in WINDOWS_PARALLEL_NA
                        and skipped.get('message') == 'Parallel performance observations require '
                        'POSIX resource snapshots and are measured on macOS')
            module_skip = (identity[0] == '' and skipped.get('message') == 'collection skipped'
                           and any(provider in unavailable and identity[1] in modules
                                   for provider, modules in PROVIDER_COLLECTION_NA.items()))
            arrow_case = ('pyarrow' in unavailable
                          and identity[0] in ('tests.test_numpy_input', 'tests.test_pandas_input', 'tests.test_extended_input_mysql')
                          and skipped.get('message', '').startswith("could not import 'pyarrow':"))
            polars_case = ('polars' in unavailable
                           and identity[0] == 'tests.test_extended_input_mysql'
                           and skipped.get('message', '').startswith("could not import 'polars':"))
            joint_release = ('pyarrow' in unavailable
                             and identity[0] == 'tests.test_polars_input'
                             and identity[1] in {
                                 'test_c_array_consumption_owns_both_releases_on_every_exit[success]',
                                 'test_c_array_consumption_owns_both_releases_on_every_exit[early-schema-failure]',
                                 'test_c_array_consumption_owns_both_releases_on_every_exit[repeat-consumption]',
                                 'test_c_array_consumption_owns_both_releases_on_every_exit[cached-dictionary-success]',
                                 'test_c_array_consumption_owns_both_releases_on_every_exit[cached-dictionary-encoding-failure]',
                             }
                             and skipped.get('message') == 'C Array release observation needs both optional providers')
            nogil_only = (free is False
                          and ((identity[0] == 'tests.test_streaming_nogil' and identity[1] in NOGIL_ONLY_NA)
                               or identity in RESOURCE_NOGIL_ONLY_NA)
                          and skipped.get('message') == 'requires a verified GIL-disabled package')
            tls_unix = (free is not None and windows and identity[0] == 'tests.test_tls_expansion'
                        and identity[1] in WINDOWS_TLS_UNIX_NA
                        and skipped.get('message') == 'Unix socket transport is unavailable')
            # A real absent CPython primitive can exempt only its exact two
            # Windows source forms. Permissions and available primitives run.
            tls_primitive = (free is not None and windows
                and identity[0] == 'tests.test_tls_material_boundaries'
                and ((mkfifo_absent and identity[1] in {
                    'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[fifo-file]',
                    'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[fifo-dir]',
                } and skipped.get('message') == 'CPython does not expose os.mkfifo')
                or (af_unix_absent and identity[1] in {
                    'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[socket-file]',
                    'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[socket-dir]',
                } and skipped.get('message') == 'CPython does not expose socket.AF_UNIX')))
            pool_primitive = (free is not None and windows and identity[0] == 'tests.test_pool'
                              and (identity[1], skipped.get('message')) in WINDOWS_POOL_NA)
            wave1_fork = (free is not None and windows and (
                (*identity, skipped.get('message')) in {
                    *(('tests.test_async_pool', f'test_pool_fork[{label}]', 'requires fork')
                      for label in ('84', '97')),
                    ('tests.test_async_cursor', 'test_split_call_pause[fork]', 'requires fork'),
                    ('tests.test_async_wave1_probes', 'test_fork_cancels_undelivered_operation', 'requires fork'),
                    ('tests.test_async_wave1_probes', 'test_fork_ignores_unix_socket_pair', 'requires fork'),
                    ('tests.test_async_wave1_probes', 'test_p2_quiescent_forks', 'requires fork'),
                    ('tests.test_async_runtime', 'test_two_forks_preserve_parent_socket_and_isolate_failure',
                     'requires os.register_at_fork'),
                    ('tests.test_async_runtime', 'test_forked_child_runs_inherited_exit_hook_on_normal_exit',
                     'requires os.register_at_fork'),
                }))
            feature_provider = any(
                provider in unavailable and identity in cases
                and skipped.get('message') == f"could not import '{provider}': No module named '{provider}'"
                for provider, cases in FEATURE_PROVIDER_NA.items()
            )
            baseline_skips += int(unix_socket or parallel)
            assert (unix_socket or parallel or module_skip or arrow_case or polars_case
                    or joint_release or nogil_only or tls_unix or tls_primitive or pool_primitive
                    or wave1_fork or feature_provider), (
                        'Unexpected skipped requirement', path, case.attrib, skipped.attrib)
            assert identity not in seen, ('Duplicate skipped requirement', path, identity)
            seen.add(identity)
    assert len(seen) == totals['skipped'], ('Skipped total differs from cases', path, totals)
    if providers is not None:
        assert baseline_skips == (len(WINDOWS_PARALLEL_NA) if windows else 1), (path, baseline_skips)
    return totals


def manifest(directory: Path, identities: Path, output: Path, free_threaded: bool = False) -> None:
    """Gate the selected exact runtime matrix and independent sdist evidence."""
    runtimes = RUNTIMES if free_threaded else tuple((python, python) for python in PYTHONS)
    expected = {(target, python, abi) for target in PLATFORMS for python, abi in runtimes}
    files = sorted(path for path in directory.iterdir() if path.is_file())
    wheels = [wheel_record(path) for path in files if path.suffix == '.whl']
    sdists = [path for path in files if path.name.endswith('.tar.gz')]
    assert len(files) == len(expected) + 1 and len(wheels) == len(expected) and len(sdists) == 1, [p.name for p in files]
    assert sdists[0].name == f'sqlaero-{release_version()}.tar.gz'
    source_record = sdist_record(sdists[0])
    assert {(str(row['platform']), str(row['python']), str(row['abi'])) for row in wheels} == expected
    source_hash = digest(sdists[0])
    evidence: list[dict[str, Any]] = []
    commits: set[str] = set()
    for kind in ('original', 'sdist'):
        paths = list(identities.rglob(f'{kind}-wheel-identity.json'))
        assert len(paths) == len(expected), (kind, paths)
        seen: set[tuple[str, str, str]] = set()
        for path in paths:
            record: dict[str, Any] = json.loads(path.read_text(encoding='utf-8'))
            key = (str(record['platform']), str(record['python']), str(record['abi']))
            assert key not in seen and key in expected and record['kind'] == kind
            seen.add(key)
            commits.add(str(record['source_commit']))
            assert record['sdist_sha256'] == source_hash, path
            notices_path = path.with_name(f'{kind}-notices.json')
            assert notices_path.is_file(), ('Missing native production-dependency evidence', notices_path)
            assert digest(notices_path) == record['production_notices_sha256'], notices_path
            notices = json.loads(notices_path.read_text(encoding='utf-8'))
            assert set(notices['graphs']) == {RUST_TARGET_FOR_PLATFORM[key[0]]}, notices_path
            assert notices['cargo_lock_sha256'] == record['cargo_lock_sha256'], notices_path
            assert notices['license_files'] == license_materials(), notices_path
            if kind == 'original':
                match = next(row for row in wheels if (row['platform'], row['python'], row['abi']) == key)
                assert match['sha256'] == record['sha256'] and match['native_sha256'] == record['native_sha256']
            provider_path = path.with_name(f'{kind}-providers.json')
            assert not free_threaded or provider_path.is_file(), ('40-runtime validation requires actual provider evidence', provider_path)
            provider_evidence = provider_path if provider_path.is_file() else None
            totals = test_totals(path.with_name(f'python-{kind}.xml'), target=key[0], providers=provider_evidence)
            if provider_evidence is None:
                assert totals['skipped'] == (len(WINDOWS_PARALLEL_NA) if key[0].startswith('windows-') else 1), (path, totals)
            free = key[2].endswith('t')
            assert record['free_threaded'] is free and record['gil_enabled'] is (not free), path
            providers = None
            if provider_evidence is not None:
                providers = json.loads(provider_evidence.read_text(encoding='utf-8'))
                assert providers['free_threaded'] is free, provider_evidence
            evidence.append({'kind': kind, 'platform': key[0], 'python': key[1], 'abi': key[2],
                             'wheel_sha256': record['sha256'],
                             'tests': totals, 'providers': providers})
    assert len(commits) == 1, commits
    result = {'version': release_version(), 'source_commit': next(iter(commits)),
              'wheels': wheels, 'sdist': source_record, 'evidence': evidence}
    output.write_text(json.dumps(result, indent=2) + '\n', encoding='utf-8')
    print(f'Validated {len(expected)} original wheels, one sdist and '
          f'{2 * len(expected)} installed test identities: {output}')


def main() -> None:
    """Expose shared identity operations used by the existing workflows."""
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    identity = commands.add_parser('identity')
    identity.add_argument('--wheel', type=Path, required=True)
    identity.add_argument('--output', type=Path, required=True)
    identity.add_argument('--kind', choices=('original', 'sdist', 'pypi'), required=True)
    identity.add_argument('--sdist', type=Path)
    musl = commands.add_parser('add-musl-licenses')
    musl.add_argument('--wheel', type=Path, required=True)
    provider = commands.add_parser('providers')
    provider.add_argument('--identity', type=Path, required=True)
    provider.add_argument('--output', type=Path, required=True)
    notices = commands.add_parser('notices')
    notices.add_argument('--target', action='append', choices=RUST_TARGETS)
    notices.add_argument('--output', type=Path, required=True)
    unpack = commands.add_parser('extract')
    unpack.add_argument('--sdist', type=Path, required=True)
    unpack.add_argument('--destination', type=Path, required=True)
    unpack.add_argument('--expected-sha', required=True)
    bundle = commands.add_parser('manifest')
    bundle.add_argument('--directory', type=Path, required=True)
    bundle.add_argument('--identities', type=Path, required=True)
    bundle.add_argument('--output', type=Path, required=True)
    bundle.add_argument('--free-threaded', action='store_true',
                        help='Require both approved free-threaded runtimes as well as ordinary GIL')
    fetch = commands.add_parser('download')
    fetch.add_argument('--version', required=True)
    fetch.add_argument('--manifest', type=Path, required=True)
    fetch.add_argument('--destination', type=Path, required=True)
    fetch.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    if args.command == 'identity':
        installed(args.wheel, args.output, args.kind, args.sdist)
    elif args.command == 'add-musl-licenses':
        add_musl_licenses(args.wheel)
    elif args.command == 'providers':
        prepare_providers(args.identity, args.output)
    elif args.command == 'notices':
        source_notices(args.target or list(RUST_TARGETS), args.output)
    elif args.command == 'extract':
        extract(args.sdist, args.destination, args.expected_sha)
    elif args.command == 'download':
        download(args.version, args.manifest, args.destination, args.output)
    else:
        manifest(args.directory, args.identities, args.output, args.free_threaded)


if __name__ == '__main__':
    main()
