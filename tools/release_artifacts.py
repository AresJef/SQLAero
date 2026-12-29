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
    *(f'test_parallel_cli_rejects_invalid_requests_before_import_or_output[{case}]'
      for case in ('invalid-threads', 'zero-calls', 'negative-calls', 'fractional-calls',
                   'zero-cycles', 'negative-python-work', 'nan-budget', 'infinite-budget',
                   'multiple-cases', 'prefix', 'legacy', 'connect-family', 'decode-family',
                   'unknown-case', 'missing-case')),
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
    ('tests.test_streaming_nogil',
     f'test_nogil_paused_prepared_rows_keep_atomic_ownership_during_concurrent_gc[{label}]')
    for label in ('84', '97')
})
WINDOWS_TLS_UNIX_NA = frozenset({
    *(f'test_unix_tls_diagnostic_identity_follows_explicit_name_only[{mode}]'
      for mode in ('REQUIRED', 'VERIFY_CA', 'VERIFY_IDENTITY')),
    'test_default_plain_unix_connection_retains_no_tls_snapshot',
})

WINDOWS_POOL_NA = frozenset({
    *((f'test_inherited_control_arguments[{mode}]', 'requires fork') for mode in ('sync', 'async')),
    *((f'test_fork[{label}-{first}]', 'requires fork')
      for label in ('84', '97') for first in ('command', 'ping', 'stream', 'stats', 'acquire')),
    *((f'test_delivery_packets[{label}-{database}-{init}-{multi}]', 'uses the owned Unix fixture socket')
      for label in ('84', '97') for database in ('None', 'sqlaero_test')
      for init in ('None', 'SET @seed=73') for multi in (False, True)),
    *((f'test_wire_cleanup_and_probe_interrupt[{label}-{mode}]', 'uses the owned Unix fixture socket')
      for label in ('84', '97') for mode in ('probe', 'custom', 'exit', 'rollback_custom',
                                            'rollback_exit', 'pool_gc', 'checkout_gc', 'clean_close')),
    *((f'test_interrupt_idle_close[{label}-{kind}]', 'requires Unix socket and POSIX thread-directed SIGINT')
      for label in ('84', '97') for kind in ('custom', 'exit')),
})


def columnar_cases(backend: str) -> set[tuple[str, str]]:
    """Enumerate only cases that require the selected output implementation."""
    memory = 'tests.test_columnar_memory_and_ss'
    geometry = 'tests.test_geometry_vector_decode'
    cases = {(memory, f'test_zero_does_not_read[{backend}]')}
    for prepared in (False, True):
        cases.add(('tests.test_columnar_outputs', f'test_invalid_utf8[{prepared}-{backend}]'))
    if backend == 'Arrow':
        cases.update((memory, f'test_latin1_tail[{extra}]') for extra in (0, 100_000, 1, 1_048_572))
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


def extended_input_cases(provider: str) -> set[tuple[str, str]]:
    module = 'tests.test_extended_input_mysql'
    sources = ('arrow', 'pandas-category-pyarrow') if provider == 'pyarrow' else ('polars',)
    cases = {(module, f'{name}[{source}-{label}]')
             for source in sources for label in ('84', '97')
             for name in ('test_typed_table_rollover_preserves_every_actual_row',
                          'test_typed_rows_use_confirmed_changed_quoting_context')}
    for label in ('84', '97'):
        cases.add((module, f'test_natural_table_source_uses_public_cursor_batch_and_actual_rows[{sources[0]}-{label}]'))
        if provider == 'polars':
            cases.add((module, f'test_typed_later_callback_failure_keeps_original_and_confirmed_prefix[polars-{label}]'))
        else:
            cases.add((module, f'test_arrow_decimal256_signed_boundaries_round_trip_exactly_through_mysql[{label}]'))
            cases.add((module, f'test_nullable_primitive_blocks_keep_actual_values_across_statement_rollover[{label}]'))
            for itemize in (False, True):
                for kind in ('batch', 'table'):
                    cases.add((module, f'test_binary_arrow_schema_metadata_keeps_the_actual_inserted_values[{itemize}-{kind}-{label}]'))
    return cases


PANDAS_ARROW_NA = frozenset({
    *(f'test_series_rejects_dtype_spoofing_before_storage_protocols[{kind}]' for kind in ('arrow', 'categorical')),
    *(f'test_pandas_arrow_subclass_uses_one_base_export[{kind}]' for kind in ('array', 'chunked', 'lookalike')),
    'test_pandas_standalone_string_storage_preserves_text_and_missing[pyarrow]',
    'test_pandas_standalone_arrow_extension_array_reuses_native_arrow',
    'test_pandas_arrow_nested_array_uses_shared_many_row_policy',
    'test_pandas_arrow_to_pandas_zero_copy_numpy_columns_keep_the_native_owner',
    *(f'test_pandas_nullable_arrow_bridge_keeps_optional_module_states[{state}]' for state in ('loaded', 'later')),
    *(f'test_pandas_nullable_native_storage_needs_no_python_block_conversion[{size}]' for size in (1023, 1024, 1025)),
    *(f'test_pandas_nullable_boolean_strides_keep_data_and_mask_bit_boundaries[{reverse}]' for reverse in (False, True)),
    'test_pandas_nullable_unaligned_floating_storage_keeps_mask_and_exact_value',
    *(f'test_pandas_nullable_all_missing_blocks_never_use_valid_looking_payload[{kind}]'
      for kind in ('integer', 'floating', 'boolean')),
    *(f'test_pandas_nullable_native_float_keeps_subnormals_extremes_and_invalid_slots[{params}]'
      for params in ('float32-1.401298464324817e-45-3.4028234663852886e+38-expected0',
                     'float64-5e-324-1.7976931348623157e+308-expected1')),
    *(f'test_pandas_nullable_storage_bypasses_replacement_export_and_mask_errors[{error}]'
      for error in ('MemoryError', 'KeyboardInterrupt')),
    'test_pandas_nullable_multiple_native_blocks_need_no_python_conversion',
    *(f'test_pandas_nullable_real_subclass_uses_actual_data_and_mask[{fail}]' for fail in (False, True)),
    'test_pandas_nullable_native_blocks_keep_the_original_signal_exception',
    *(f'test_pandas_all_seven_direct_arrays_keep_empty_schema_and_all_missing_values[{kind}]'
      for kind in ('arrow_string', 'arrow_array')),
    *(f'test_pandas_standard_categorical_labels_keep_all_four_binding_roles[{many}-{itemize}-pyarrow-35]'
      for many in (False, True) for itemize in (False, True)),
    *(f'test_pandas_category_only_encodes_referenced_native_string_labels[{used}-pyarrow]' for used in (False, True)),
    *(f'test_pandas_arrow_category_nonmonotonic_codes_do_not_rewind_a_stream[{chunked}]' for chunked in (False, True)),
    'test_pandas_dataframe_arrow_columns_keep_distinct_chunk_boundaries_and_slices',
    *(f'test_pandas_metadata_timeout_stops_before_next_protocol[{stage}]'
      for stage in ('storage_len', 'storage_dtype', 'export')),
})


FEATURE_PROVIDER_NA = {
    'pyarrow': frozenset({
        *(('tests.test_async_cursor', f'test_arrow_released_with_retained_traceback[{cancel}-{prepared}]')
          for cancel in (False, True) for prepared in (False, True)),
        ('tests.test_async_bridge', 'test_provider_rollover_ownership[pyarrow]'),
        ('tests.test_async_bridge', 'test_native_rollover[pyarrow]'),
        ('tests.test_async_bridge', 'test_arrow_export_and_release'),
        ('tests.test_async_bridge', 'test_cancelled_arrow_releases_before_gc'),
        ('tests.test_async_bridge', 'test_arrow_capsule_observer_does_not_delay_release'),
        ('tests.test_async_bridge', 'test_table_stream_survives_column_rollover[pyarrow]'),
        ('tests.test_async_bridge', 'test_table_stream_survives_column_rollover[pandas]'),
        *extended_input_cases('pyarrow'),
        *(('tests.test_pandas_input', name) for name in PANDAS_ARROW_NA),
        *(('tests.test_numpy_input', name) for name in (
            'test_numpy_native_capsule_owner_has_a_bounded_valid_region',
            'test_numpy_python_base_cannot_impersonate_a_native_capsule_owner',
            'test_numpy_arrow_array_direct_zero_copy_view_keeps_its_native_buffer_owner',
            'test_numpy_primitive_runs_keep_the_arrow_owners_physical_bounds')),
        *columnar_cases('Arrow'),
        *columnar_cases('Pandas'),
        *(('tests.test_local_infile', f'test_optional_source_types[{label}-pyarrow]')
          for label in ('84', '97')),
        ('tests.test_public_typing', 'test_installed_columnar_selector[pyarrow-Table-ArrowCursor]'),
        ('tests.test_columnar_memory_and_ss', 'test_traceback'),
        ('tests.test_columnar_memory_and_ss', 'test_interrupted_bridge'),
        ('tests.test_columnar_memory_and_ss', 'test_unconsumed_capsule'),
        ('tests.test_batch_planning', 'test_arrow_natural_table_keeps_the_shared_row_role'),
        ('tests.test_batch_planning', 'test_nested_arrow_cells_publish_actual_writer_roles'),
        ('tests.test_batch_planning', 'test_prepared_display_rejects_nested_arrow_parameters'),
        ('tests.test_escape_projection', 'test_arrow_natural_table_projection_uses_shared_shapes'),
        ('tests.test_native_row_binding', 'test_native_rows_consume_provider_columns_directly[pyarrow]'),
        ('tests.test_native_row_binding', 'test_native_rows_keep_dictionary_labels_as_values_and_reject_nested_cells'),
        ('tests.test_native_row_binding', 'test_native_provider_text_and_binary_keep_bounded_fragments_and_error_offsets[pyarrow]'),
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
        *(('tests.test_shared_pandas_schema', f'test_deep_arrow_schema_uses_the_current_pandas_target[{kind}]')
          for kind in ('frame', 'multi')),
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
        ('tests.test_async_bridge', 'test_provider_rollover_ownership[polars]'),
        ('tests.test_async_bridge', 'test_native_rollover[polars]'),
        ('tests.test_async_bridge', 'test_table_stream_survives_column_rollover[polars]'),
        *extended_input_cases('polars'),
        *columnar_cases('Polars'),
        *(('tests.test_local_infile', f'test_optional_source_types[{label}-polars]')
          for label in ('84', '97')),
        ('tests.test_public_typing', 'test_installed_columnar_selector[polars-DataFrame-PolarsCursor]'),
        *(('tests.test_columnar_memory_and_ss', f'test_recursive_views[{label}]')
          for label in ('84', '97')),
        ('tests.test_native_row_binding', 'test_native_rows_consume_provider_columns_directly[polars]'),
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

# Local collection may lack these inputs. Release wheels require all of them,
# including on platforms without PyArrow or Polars.
REQUIRED_INPUT_COLLECTION = {
    'tests.test_shared_provider_control': 'numpy',
    'tests.test_shared_numpy_temporal_acquisition': 'numpy',
    'tests.test_shared_numpy_record_depth': 'numpy',
    'tests.test_shared_numpy_table': 'numpy',
    'tests.test_shared_pandas_schema': 'pandas',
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
    if not links:
        raise AssertionError('The third-party inventory has no original-text links')
    for name in links:
        path = ROOT / name
        if not path.resolve().is_relative_to((ROOT / 'licenses/third-party').resolve()):
            raise AssertionError(name)
        if not (path.is_file() and path.stat().st_size > 0):
            raise AssertionError(('Missing license material', name))
    paths = [ROOT / 'LICENSE', notices,
             *sorted((ROOT / 'licenses/third-party').rglob('*'))]
    result: dict[str, str] = {}
    for path in paths:
        if path.is_symlink():
            raise AssertionError(('License material must be an owned file', path))
        if path.is_file():
            if path.stat().st_size <= 0:
                raise AssertionError(path)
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
        if source['repository'] != 'https://github.com/python/pythoncapi-compat':
            raise AssertionError(source)
        if not re.fullmatch(r'[0-9a-f]{40}', source['commit']):
            raise AssertionError(source)
        if source['license'] != '0BSD':
            raise AssertionError(source)
        for name, expected in source['files'].items():
            original = vendor / name
            if not original.resolve().is_relative_to(vendor.resolve()):
                raise AssertionError(original)
            if digest(original) != expected:
                raise AssertionError(('Vendored header provenance mismatch', original))
        shipped = ROOT / 'licenses/third-party/pythoncapi-compat-d3ebabf'
        if json.loads((shipped / 'PROVENANCE.json').read_text(encoding='utf-8')) != source:
            raise AssertionError('Shipped header provenance differs from vendor')
        if digest(shipped / 'COPYING') != digest(vendor / 'COPYING'):
            raise AssertionError('Shipped COPYING differs from vendor')
        vendored_headers['pythoncapi-compat'] = source
    inventory: dict[tuple[str, str], tuple[str, str]] = {}
    for line in (ROOT / 'THIRD_PARTY_NOTICES.md').read_text(encoding='utf-8').splitlines():
        fields = [field.strip() for field in line.split('|')]
        if len(fields) == 6 and fields[1] not in ('Package', '---'):
            key = fields[1], fields[2]
            if key in inventory:
                raise AssertionError(('Duplicate third-party entry', key))
            inventory[key] = fields[3], fields[4]
    locked = {(item['name'], item['version']): item
              for item in tomllib.loads((ROOT / 'Cargo.lock').read_text(encoding='utf-8'))['package']}
    rust_version = str(tomllib.loads((ROOT / 'Cargo.toml').read_text(encoding='utf-8'))
                       ['workspace']['package']['version'])
    for path in (ROOT / 'licenses/third-party').glob('*/SOURCE.json'):
        source = json.loads(path.read_text(encoding='utf-8'))
        key = source['package'], source['version']
        if source['crate_sha256'] != locked[key]['checksum']:
            raise AssertionError(('Crate provenance mismatch', key))
        if inventory[key][0] != source['declared_license']:
            raise AssertionError(('License expression mismatch', key))
        for material in source['materials']:
            original = path.parent / material['path']
            if not original.resolve().is_relative_to(path.parent.resolve()):
                raise AssertionError(original)
            if digest(original) != material['sha256']:
                raise AssertionError(('Original text changed', original))
    graphs: dict[str, list[list[str]]] = {}
    union: set[tuple[str, str]] = set()
    for target in targets:
        if target not in RUST_TARGETS:
            raise AssertionError(target)
        process = subprocess.run([
            os.environ.get('CARGO', 'cargo'), 'tree', '--locked',
            '-p', 'sqlaero-python', '--target', target, '--edges', 'normal,build',
            '--prefix', 'none', '--format', '{p}',
        ], cwd=ROOT, check=True, capture_output=True, text=True)
        packages = {(match[1], match[2]) for line in process.stdout.splitlines()
                    if (match := re.match(r'^([\w-]+) v([^\s]+)', line)) is not None}
        if ('sqlaero-python', rust_version) not in packages:
            raise AssertionError(('No production graph', target))
        packages -= {('sqlaero-python', rust_version), ('sqlaero-core', rust_version),
                     ('sqlaero-transcode', rust_version)}
        if not packages:
            raise AssertionError(target)
        for key in packages:
            if key not in locked:
                raise AssertionError(('Graph package is not locked', target, key))
            if key not in inventory:
                raise AssertionError(('Missing third-party inventory entry', target, key))
            prefix = f'licenses/third-party/{key[0]}-{key[1]}/'
            links = re.findall(r'\]\(([^)]+)\)', inventory[key][1])
            originals = [name for name in links if name.startswith(prefix) and not name.endswith('/SOURCE.json')]
            if not (originals and all(name in materials for name in originals)):
                raise AssertionError(('Missing original license texts', target, key))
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
    if not (parsed.get_all('Name') == [project['name']] == ['sqlaero']):
        raise AssertionError('Unexpected distribution name')
    if parsed.get_all('Version') != [project['version']]:
        raise AssertionError('Unexpected distribution version')
    bounds = parsed.get_all('Requires-Python', [])
    if not (len(bounds) == 1 and python_bounds(bounds[0]) == python_bounds(project['requires-python']) == [
        '<3.16', '>=3.13']):
        raise AssertionError(bounds)
    classifiers = sorted(parsed.get_all('Classifier', []))
    if classifiers != sorted(project['classifiers']):
        raise AssertionError(classifiers)
    prefix = 'Programming Language :: Python :: '
    minors = [item.removeprefix(prefix) for item in classifiers if item.startswith(prefix + '3.')]
    if minors != ['3.13', '3.14', '3.15']:
        raise AssertionError(minors)
    extras: dict[str, list[str]] = project['optional-dependencies']
    if not (sorted(parsed.get_all('Provides-Extra', [])) == sorted(extras) == [
        'arrow', 'pandas', 'polars', 'vector']):
        raise AssertionError('Unexpected optional dependency groups')
    expected = sorted((group, requirement) for group, requirements in extras.items()
                      for requirement in requirements)
    actual: list[tuple[str, str]] = []
    for requirement in parsed.get_all('Requires-Dist', []):
        package, _, marker = requirement.partition(';')
        match = re.fullmatch(r"""extra\s*==\s*(['"])(\w+)\1""", marker.strip())
        if not match:
            raise AssertionError(requirement)
        actual.append((match[2], package.strip()))
    if sorted(actual) != expected:
        raise AssertionError(actual)


def verify_release_members(names: list[str]) -> None:
    """Reject Claude instructions and local configuration at any archive depth."""
    for name in names:
        parts = PurePosixPath(name).parts
        if {'.claude', 'CLAUDE.md', 'CLAUDE.local.md'}.intersection(parts):
            raise AssertionError(('Unexpected Claude member', name))


def sdist_record(path: Path) -> dict[str, Any]:
    """Check the README guide and license bytes in the canonical source archive."""
    expected = license_materials()
    with tarfile.open(path) as archive:
        verify_release_members(archive.getnames())
        prefix = f'sqlaero-{release_version()}/'
        for name in ('pyproject.toml', 'PKG-INFO', 'Cargo.lock'):
            if not archive.getmember(prefix + name).isfile():
                raise AssertionError(name)
        config = archive.extractfile(prefix + 'pyproject.toml')
        metadata = archive.extractfile(prefix + 'PKG-INFO')
        if config is None or metadata is None:
            raise AssertionError('Missing sdist configuration or metadata')
        with config, metadata:
            parsed = BytesParser().parse(metadata)
            verify_metadata(parsed, release_project())
            verify_metadata(parsed, tomllib.load(config)['project'])
        readme = archive.extractfile(prefix + 'README.md')
        if readme is None:
            raise AssertionError('Missing sdist README')
        with readme:
            link, = re.findall(r'\[JSON input guide\]\(([^)]+)\)', readme.read().decode('utf-8'))
        guide_member = (PurePosixPath('README.md').parent / link).as_posix()
        if guide_member != JSON_GUIDE:
            raise AssertionError(('Unexpected sdist JSON guide link', link))
        guide = archive.extractfile(prefix + guide_member)
        if guide is None:
            raise AssertionError(('Missing sdist JSON guide', guide_member))
        with guide:
            guide_bytes = guide.read()
        if guide_bytes != (ROOT / JSON_GUIDE).read_bytes():
            raise AssertionError(('sdist JSON guide differs from source', guide_member))
        for name, sha in (expected | musl_license_materials()).items():
            member = archive.getmember(prefix + name)
            if not member.isfile():
                raise AssertionError(('Expected a regular sdist license file', name))
            stream = archive.extractfile(member)
            if stream is None:
                raise AssertionError('Missing license stream')
            with stream:
                hashed = hashlib.sha256()
                while chunk := stream.read(1024 * 1024):
                    hashed.update(chunk)
                if hashed.hexdigest() != sha:
                    raise AssertionError(('sdist license differs from source', name))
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
    if digest(ROOT / MUSL_LICENSE_DIR / 'APKBUILD') != source['alpine_recipe_sha256']:
        raise AssertionError('Unexpected Alpine recipe hash')
    architecture = target.removeprefix('linux-musl-')
    expected = source['architectures'][architecture]
    member, = (name for name in archive.namelist()
               if re.fullmatch(r'sqlaero\.libs/libgcc_s-[0-9a-f]+\.so\.1', name))
    sha = hashlib.sha256(archive.read(member)).hexdigest()
    if sha != expected['repaired_wheel_member_sha256']:
        raise AssertionError(('Unverified Alpine libgcc bytes', target, member, sha))
    if member != f"sqlaero.libs/libgcc_s-{expected['apk_library_sha256'][:8]}.so.1":
        raise AssertionError(member)
    sbom_path = f'{directory}/sboms/auditwheel.cdx.json'
    sbom = json.loads(archive.read(sbom_path))
    component, = (item for item in sbom['components'] if item['name'] == 'libgcc')
    purl = f"pkg:apk/alpine/libgcc@{source['version']}"
    if not (component['purl'] == purl and component['version'] == source['version']):
        raise AssertionError('Incorrect libgcc SBOM component')
    parent = sbom['metadata']['component']['bom-ref']
    parent_dependencies, = (item['dependsOn'] for item in sbom['dependencies'] if item['ref'] == parent)
    if component['bom-ref'] not in parent_dependencies:
        raise AssertionError(('SBOM does not link libgcc to the wheel', member))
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
    if len(members) != len(set(members)):
        raise AssertionError('Duplicate wheel member')
    rows = list(csv.reader(io.StringIO(archive.read(record).decode('utf-8'))))
    if not (len(rows) == len(members) and {row[0] for row in rows} == set(members)):
        raise AssertionError(record)
    for name, digest_value, size in rows:
        expected = (name, '', '') if name == record else record_row(name, archive.read(name))
        if (name, digest_value, size) != expected:
            raise AssertionError(('Invalid wheel RECORD row', name))


def add_musl_licenses(path: Path) -> None:
    """Add the verified libgcc materials after the existing musl wheel repair."""
    tag = path.stem.rsplit('-', 1)[1]
    if not tag.startswith('musllinux_1_2_'):
        raise AssertionError(path)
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
            if not separator:
                raise AssertionError('Missing wheel metadata separator')
            original_license = b'License-Expression: MIT'
            if header.splitlines().count(original_license) != 1:
                raise AssertionError(metadata)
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
                if member_name in archive.namelist():
                    raise AssertionError(member_name)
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
    if not (name == 'sqlaero' and package_version == release_version()):
        raise AssertionError(path.name)
    if (python, abi) not in RUNTIMES:
        raise AssertionError((python, abi))
    if tag not in TAG_PLATFORMS:
        raise AssertionError(tag)
    target = TAG_PLATFORMS[tag]
    with zipfile.ZipFile(path) as archive:
        names = archive.namelist()
        verify_release_members(names)
        native = [entry for entry in names
                  if entry.startswith('sqlaero/_sqlaero') and entry.endswith(('.so', '.pyd'))]
        metadata = [entry for entry in names if entry.endswith('.dist-info/METADATA')]
        if not (len(native) == len(metadata) == 1):
            raise AssertionError((native, metadata))
        parsed = BytesParser().parsebytes(archive.read(metadata[0]))
        verify_metadata(parsed, release_project())
        materials = license_materials()
        libgcc: dict[str, Any] | None = None
        if target.startswith('linux-musl-'):
            directory = metadata[0].rsplit('/', 1)[0]
            libgcc, _, component = libgcc_component(archive, directory, target)
            if parsed['License-Expression'] != f"MIT AND ({libgcc['expression']})":
                raise AssertionError(path.name)
            if component.get('licenses') != [{'expression': libgcc['expression']}]:
                raise AssertionError(libgcc)
            if component.get('hashes') != [{'alg': 'SHA-256', 'content': libgcc['sha256']}]:
                raise AssertionError(libgcc)
            verify_wheel_record(archive, directory)
            runtime_materials = musl_license_materials()
            materials.update(runtime_materials)
            libgcc.update(license_files=runtime_materials,
                          sbom_sha256=hashlib.sha256(archive.read(libgcc['sbom'])).hexdigest(),
                          record_sha256=hashlib.sha256(archive.read(f'{directory}/RECORD')).hexdigest())
        declared = parsed.get_all('License-File', [])
        if not (len(declared) == len(set(declared)) and set(declared) == set(materials)):
            raise AssertionError(('Wheel License-File declarations differ from source', path.name))
        prefix = metadata[0].rsplit('/', 1)[0] + '/licenses/'
        for name, sha in materials.items():
            if hashlib.sha256(archive.read(prefix + name)).hexdigest() != sha:
                raise AssertionError(('Wheel license differs from source', path.name, name))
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
    if (Tag(str(record['python']), str(record['abi']),
               PLATFORM_TAGS[str(record['platform'])]) not in sys_tags()):
        raise AssertionError(wheel.name)
    free_threaded = bool(sysconfig.get_config_var('Py_GIL_DISABLED'))
    if str(record['abi']).endswith('t') != free_threaded:
        raise AssertionError(record)
    gil_enabled = cast(Callable[[], bool], getattr(sys, '_is_gil_enabled'))
    before_import = bool(gil_enabled())
    if before_import is free_threaded:
        raise AssertionError('Interpreter has an unexpected GIL mode')
    package = import_module('sqlaero')
    native = import_module('sqlaero._sqlaero')
    if bool(gil_enabled()) != before_import:
        raise AssertionError('Extension import changed the GIL mode')
    location = Path(cast(str, native.__file__)).resolve()
    package_location = Path(cast(str, package.__file__)).resolve()
    prefix = Path(sys.prefix).resolve()
    if not (location.is_relative_to(prefix) and package_location.is_relative_to(prefix)):
        raise AssertionError(location)
    if digest(location) != record['native_sha256']:
        raise AssertionError(location)
    if version('sqlaero') != record['version']:
        raise AssertionError('Installed version mismatch')
    package_files = distribution('sqlaero')
    metadata_file = next(file for file in package_files.files or ()
                         if str(file).endswith('.dist-info/METADATA'))
    license_root = Path(str(package_files.locate_file(metadata_file))).parent / 'licenses'
    for name, sha in license_materials().items():
        if digest(license_root / name) != sha:
            raise AssertionError(('Installed license differs from source', name))
    if libgcc := record.get('musl_libgcc'):
        libgcc = cast(dict[str, Any], libgcc)
        for name, sha in libgcc['license_files'].items():
            if digest(license_root / name) != sha:
                raise AssertionError(('Installed libgcc license differs from source', name))
        library = (location.parent.parent / libgcc['member']).resolve()
        if not (library.is_relative_to(prefix) and digest(library) == libgcc['sha256']):
            raise AssertionError(library)
        maps = Path('/proc/self/maps').read_text(encoding='utf-8').splitlines()
        loaded = {parts[5] for line in maps if len(parts := line.split(maxsplit=5)) == 6}
        if str(library) not in loaded:
            raise AssertionError(('Bundled libgcc is not loaded', library))
        libgcc['loaded_path'] = str(library)
    if record['python'] != f'cp{sys.version_info.major}{sys.version_info.minor}':
        raise AssertionError('Interpreter version mismatch')
    machine = platform.machine().lower()
    if machine not in ({'arm64', 'aarch64'} if str(record['platform']).endswith(('arm64', 'aarch64'))
                       else {'amd64', 'x86_64'}):
        raise AssertionError(machine)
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
    if digest(path) != expected:
        raise AssertionError('canonical sdist hash mismatch')
    sdist_record(path)
    if destination.exists():
        raise AssertionError(destination)
    destination.mkdir(parents=True)
    with tarfile.open(path) as archive:
        archive.extractall(destination, filter='data')
    roots = list(destination.iterdir())
    if not (len(roots) == 1 and roots[0].is_dir()):
        raise AssertionError(roots)
    if not (roots[0] / 'Cargo.lock').is_file():
        raise AssertionError('Missing Cargo.lock')
    if not (roots[0] / 'third-party/jiter/src/lib.rs').is_file():
        raise AssertionError('Missing vendored jiter')
    print(roots[0].resolve().as_posix())


def download(package_version: str, manifest_path: Path, destination: Path, output: Path) -> None:
    """Download this interpreter's PyPI wheel and require its tested hash.

    Index propagation receives the same six bounded attempts as the original
    release workflow. This operation never chooses an older version or builds
    a source fallback when the requested platform wheel is unavailable.
    """
    release: dict[str, Any] = json.loads(manifest_path.read_text(encoding='utf-8'))
    if not (package_version == release['version'] == release_version()):
        raise AssertionError('Release version mismatch')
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
    if len(wheels) != 1:
        raise AssertionError(wheels)
    wheel = wheels[0]
    record = next(row for row in release['wheels'] if row['file'] == wheel.name)
    if digest(wheel) != record['sha256']:
        raise AssertionError('PyPI wheel differs from the tested bundle')
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps({'index': 'https://pypi.org/simple', 'file': wheel.name,
                                  'sha256': record['sha256']}, indent=2) + '\n', encoding='utf-8')


def provider_gaps(target: str, free: bool) -> dict[str, str]:
    """Return the only missing wheels permitted by the platform and ABI."""
    unavailable: dict[str, str] = {}
    if target == 'windows-arm64':
        unavailable['pyarrow'] = 'NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64'
    if free:
        unavailable['polars'] = 'NO_FIXED_POLARS_RUNTIME_FREE_THREADED_ABI'
    return unavailable


def prepare_providers(identity: Path, output: Path) -> None:
    """Install the four frozen optional providers for this actual CI runtime.

    Known upstream wheel gaps remain explicit unavailable capabilities. An
    unexpected install/import failure is never downgraded to that state.
    """
    from importlib.util import find_spec
    record: dict[str, Any] = json.loads(identity.read_text(encoding='utf-8'))
    target = str(record['platform'])
    free = bool(sysconfig.get_config_var('Py_GIL_DISABLED'))
    if not (target in PLATFORM_TAGS and free == bool(record['free_threaded'])):
        raise AssertionError('Unexpected platform or ABI')
    gil = cast(Callable[[], bool], getattr(sys, '_is_gil_enabled'))
    if bool(gil()) is free:
        raise AssertionError('Unexpected GIL mode')
    packages = {'numpy': '2.5.4', 'pandas': '3.1.0', 'pyarrow': '26.0.0', 'polars': '2.1.0'}
    unavailable = provider_gaps(target, free)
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
        if not (actual == selected and before is after is not free):
            raise AssertionError((name, actual, before, after))
        loaded[name] = {'version': actual, 'gil_before': before, 'gil_after': after}
    for name in unavailable:
        if find_spec(name) is not None:
            raise AssertionError(('Unexpected provider changes the frozen capability context', name))
    result = {'platform': target, 'free_threaded': free, 'packages': loaded,
              'unavailable': unavailable, 'pip_report_sha256': digest(pip_report),
              'has_os_mkfifo': hasattr(os, 'mkfifo'),
              'has_socket_af_unix': hasattr(socket, 'AF_UNIX')}
    output.write_text(json.dumps(result, indent=2) + '\n', encoding='utf-8')
    print(json.dumps(result))


Identity = tuple[str, str]


# Independent JUnit identities include parameter IDs so a missing case cannot
# be offset by an extra pass in another module or build.
PROBE_CASES: set[Identity] = {
    ('tests.test_async_bridge', 'test_bound_loop_identity_and_local_completion'),
    ('tests.test_async_bridge', 'test_strong_fallback_is_collectible'),
    ('tests.test_async_bridge', 'test_pre_attach_cancel_and_reuse'),
    ('tests.test_async_bridge', 'test_acquire_once_and_warning'),
    ('tests.test_async_bridge', 'test_loop_close_discards_retry_with_live_task'),
    *(('tests.test_async_pool', f'test_notification_confirmation[{case}]')
      for case in ('before', 'after', 'exhaust', 'mixed', 'queued')),
    ('tests.test_async_bridge', 'test_exit_suppresses_unused_warning'),
    ('tests.test_async_bridge', 'test_cancel_between_notification_and_enter'),
    ('tests.test_async_bridge', 'test_callback_guards'),
    *(('tests.test_async_bridge', f'test_pending_row_context[{case}]')
      for case in ('utf8mb4', 'latin1')),
    *(('tests.test_async_bridge', f'test_native_rollover[{case}]')
      for case in ('numpy', 'pyarrow', 'pandas', 'polars')),
    ('tests.test_async_bridge', 'test_replay_and_cancel'),
    ('tests.test_async_bridge', 'test_timezone_and_binary'),
    ('tests.test_async_bridge', 'test_loopback_callback_guards'),
    *(('tests.test_async_bridge', f'test_provider_rollover_ownership[{case}]')
      for case in ('numpy', 'pandas', 'polars', 'pyarrow')),
    ('tests.test_async_bridge', 'test_pending_cancel_stops_before_third_conversion'),
    *(('tests.test_async_bridge', f'test_cancel_before_first_write_settles_once[{case}]')
      for case in ('True', 'False')),
    ('tests.test_async_bridge', 'test_arrow_export_and_release'),
    ('tests.test_async_bridge', 'test_sent_cancel_precedes_delayed_drop'),
    ('tests.test_async_bridge', 'test_later_attach_cancel_and_reuse'),
    ('tests.test_async_bridge', 'test_cancelled_arrow_releases_before_gc'),
    *(('tests.test_async_bridge', f'test_table_stream_survives_column_rollover[{case}]')
      for case in ('pyarrow', 'pandas', 'polars')),
    ('tests.test_async_bridge', 'test_arrow_capsule_observer_does_not_delay_release'),
    ('tests.test_async_bridge', 'test_cross_loop_exit_preserves_acquisition'),
    ('tests.test_async_bridge', 'test_dual_protocol_args_rejected_before_binding'),
    ('tests.test_async_bridge', 'test_cancelled_operation_cannot_restart'),
    ('tests.test_async_cancellation_matrix', 'test_late_open_after_reopen'),
    *(('tests.test_async_cancellation_matrix', f'test_local_grant_attachment[{case}]')
      for case in ('True', 'False')),
    *(('tests.test_async_connection', f'test_managed_entry_delivery[{case}]')
      for case in ('claim-False', 'claim-True')),
    *(('tests.test_async_cursor', f'test_arrow_released_with_retained_traceback[{case}]')
      for case in ('False-False', 'False-True', 'True-False', 'True-True')),
    *(('tests.test_async_lifecycle', f'test_attach_barrier[{case}]')
      for case in ('1-False', '1-True', '2-False', '2-True')),
    *(('tests.test_async_lifecycle', f'test_runner_shutdown[{case}]')
      for case in ('sigint', 'exit', 'closed')),
    ('tests.test_async_lifecycle', 'test_acquire_ownership'),
    ('tests.test_async_lifecycle', 'test_quiescent_forks'),
    ('tests.test_async_lifecycle', 'test_prepare_snapshot'),
    *(('tests.test_async_lifecycle', f'test_settlement[{case}]')
      for case in ('set', 'stream', 'sent', 'resume')),
    ('tests.test_async_lifecycle', 'test_tls_preflush'),
    ('tests.test_async_lifecycle', 'test_blocking_isolation'),
    *(('tests.test_async_lifecycle', f'test_cancel_after_wake[{case}]')
      for case in ('header', 'rows', 'SET @x=1', 'COMMIT')),
    *(('tests.test_async_lifecycle', f'test_stream_closed_loop[{case}]')
      for case in ('False', 'True')),
    *(('tests.test_async_lifecycle', f'test_ready_stream_ownership[{case}]')
      for case in ('close', 'interrupt', 'deliver')),
    ('tests.test_async_lifecycle', 'test_prepare_cancel_write_gate'),
    *(('tests.test_async_lifecycle', f'test_operation_releases_waiter_reference[{case}]')
      for case in ('deliver', 'cancel', 'clear')),
    ('tests.test_async_lifecycle', 'test_fork_ignores_unix_socket_pair'),
    ('tests.test_async_pool', 'test_cold_stats'),
    ('tests.test_async_pool', 'test_pool_notification_batch[closed]'),
    ('tests.test_async_pool', 'test_batch_retries_only_failed_item'),
    ('tests.test_async_pool', 'test_queue_wake_allocation_failure'),
    *(('tests.test_async_pool', f'test_pool_notification_batch_size[{case}]')
      for case in ('4', '5', '32')),
    *(('tests.test_async_pool', f'test_notification_mysql_smoke[{case}]')
      for case in ('84', '97')),
    ('tests.test_async_pool', 'test_pool_notification_batch_handle[drop]'),
    ('tests.test_async_pool', 'test_queue_wait_collects_nonweak_loop'),
    ('tests.test_async_pool', 'test_closed_receiver_relays_grant'),
    *(('tests.test_async_pool', f'test_closed_candidate_is_replaced_before_publication[{retire}]')
      for retire in ('immediate', 'before_probe', 'after_probe', 'unclaimed')),
    *(('tests.test_async_pool', f'test_failed_warmup_collects_nonweak_followers[{case}]')
      for case in ('1', '4')),
    ('tests.test_async_runtime', 'test_sync_never_starts_runtime'),
    ('tests.test_async_runtime', 'test_runtime_limits_and_reuse'),
    ('tests.test_async_runtime', 'test_two_forks_preserve_parent_socket_and_isolate_failure'),
    ('tests.test_async_runtime', 'test_shutdown_drains_attaching_notifier_and_seals_runtime'),
    ('tests.test_async_runtime', 'test_cold_start_inside_import_finder_does_not_block_other_starter'),
    ('tests.test_async_runtime', 'test_forked_child_runs_inherited_exit_hook_on_normal_exit'),
    *(('tests.test_async_runtime', f'test_shutdown_waits_for_loop_post[{case}]')
      for case in ('slow', 'fast', 'closed')),
    ('tests.test_async_runtime', 'test_pool_notification_recovery[True]'),
}

RELEASE_CASES: set[Identity] = {
    ('tests.test_error_catalog', 'test_check_requires_every_production_constructor'),
    ('tests.test_error_catalog', 'test_production_constructor_operands_and_forwarding'),
    ('tests.test_exception_contract', 'test_simultaneous_wrong_decode_code_fails_both_sides'),
    ('tests.test_entry_validation_contract', 'test_value_and_expression_pickle_contract'),
    *(('tests.test_entry_validation_contract', f'test_native_instance_pickle_contract[{asynchronous}]')
      for asynchronous in (False, True)),
    *(('tests.test_entry_validation_contract', f'test_binding_roots[{loaded}-{asynchronous}]')
      for loaded in (False, True) for asynchronous in (False, True)),
    *(('tests.test_exception_contract', f'test_prepared_call_parameter_count[{executed}-{asynchronous}]')
      for executed in (False, True) for asynchronous in (False, True)),
    ('tests.test_async_bridge', 'test_sync_converter_does_not_probe_instance_metadata'),
    ('tests.test_async_bridge', 'test_converter_wrappers_and_cycles'),
    ('tests.test_async_bridge', 'test_sync_converter_defers_inspect'),
    ('tests.test_async_bridge', 'test_repeated_cancel_waits_for_settlement'),
    ('tests.test_async_bridge', 'test_loaded_bridge_uses_current_hooks_without_imports'),
    *(('tests.test_async_bridge', f'test_bridge_import_fallback[{case}]')
      for case in (
          'blocked', 'missing', 'nonmodule', 'initializing', 'private_table', 'replace_entry',
          'replace_table', 'descriptor_error',
      )),
    *(('tests.test_async_bridge', f'test_sql_notification_retry_without_replay[{case}]')
      for case in ('False', 'True')),
    *(('tests.test_async_bridge', f'test_loop_close_discards_accepted_notification[{case}]')
      for case in (
          'False-0-False', 'False-0-True', 'False-1-False', 'False-1-True', 'True-0-False', 'True-0-True',
          'True-1-False', 'True-1-True',
      )),
    *(('tests.test_async_bridge', f'test_loop_close_settles_pending_pool_work[{case}-{cancel}]')
      for case in ('borrow', 'open', 'partial', 'handshake', 'initializing', 'ping', 'rollback', 'reset')
      for cancel in (False, True, 'before_reply')),
    *(('tests.test_async_cancellation_matrix', f'test_cancel_exit[{case}]')
      for case in (
          'transaction', 'pool_transaction', 'stream', 'pool_stream', 'direct', 'connection', 'clean',
          'dirty',
      )),
    *(('tests.test_async_cancellation_matrix', f'test_cancel_pool_shutdown[{case}]')
      for case in ('body', 'close', 'deadline')),
    ('tests.test_async_cancellation_matrix', 'test_cancel_before_and_after_send'),
    ('tests.test_async_cancellation_matrix', 'test_rollback_failure_preserves_primary'),
    *(('tests.test_async_cancellation_matrix', f'test_pool_transaction_reset_budget[{case}]')
      for case in ('2', '3')),
    *(('tests.test_async_cancellation_matrix', f'test_pool_transaction_closed_inside[{case}]')
      for case in ('False', 'True')),
    *(('tests.test_async_cancellation_matrix', f'test_queued_grant_expires_before_io[{case}]')
      for case in ('False', 'True')),
    ('tests.test_async_cancellation_matrix', 'test_return_local_errors'),
    ('tests.test_async_cancellation_matrix', 'test_savepoints'),
    *(('tests.test_async_cancellation_matrix', f'test_savepoint_refresh_or_ping_interruption[{case}]')
      for case in ('True-True', 'True-False', 'False-True', 'False-False')),
    *(('tests.test_async_cancellation_matrix', f'test_ping_after_deferred_statement_close[{case}]')
      for case in ('False', 'True')),
    *(('tests.test_async_cancellation_matrix', f'test_pool_ping_and_rollback_budget[{case}]')
      for case in ('True', 'False')),
    ('tests.test_async_cancellation_matrix', 'test_transaction_preflight_reuse'),
    *(('tests.test_async_cancellation_matrix', f'test_cancel_buffered_sibling[{case}]')
      for case in ('False-False', 'False-True', 'True-False', 'True-True')),
    *(('tests.test_async_cancellation_matrix', f'test_prepare_stage[{case}]')
      for case in (
          'execute-args0-False', 'execute-args0-True', 'executemany-args1-False', 'executemany-args1-True',
          'callproc-args2-False', 'callproc-args2-True',
      )),
    *(('tests.test_async_cancellation_matrix', f'test_parallel_open_eof[{case}]')
      for case in ('0-False', '0-True', '1-False', '1-True')),
    *(('tests.test_async_cancellation_matrix', f'test_pool_return_failure[{case}]')
      for case in (
          'False-err-2', 'False-err-3', 'False-eof-2', 'False-eof-3', 'False-timeout-2', 'False-timeout-3',
          'True-err-2', 'True-err-3', 'True-eof-2', 'True-eof-3', 'True-timeout-2', 'True-timeout-3',
      )),
    *(('tests.test_async_cancellation_matrix', f'test_pool_return_cancel[{case}]')
      for case in ('2', '3')),
    *(('tests.test_async_cancellation_matrix', f'test_call_delivery_deadline[{case}]')
      for case in (
          'init-False-False', 'init-False-True', 'init-True-False', 'init-True-True', 'business-False-False',
          'business-False-True', 'business-True-False', 'business-True-True', 'tail-False-False',
          'tail-False-True', 'tail-True-False', 'tail-True-True', 'output-False-False', 'output-False-True',
          'output-True-False', 'output-True-True',
      )),
    *(('tests.test_async_cancellation_matrix', f'test_acquire_timeout_after_io[{case}]')
      for case in ('False', 'True')),
    *(('tests.test_async_cancellation_matrix', f'test_call_rescue_diagnostic[{case}]')
      for case in ('ok-False', 'ok-True', 'err-False', 'err-True', 'disconnect-False', 'disconnect-True')),
    *(('tests.test_async_cancellation_matrix', f'test_streaming_call_close_deadline[{case}]')
      for case in ('business-False', 'business-True', 'output-False', 'output-True')),
    *(('tests.test_async_cancellation_matrix', f'test_streaming_call_output_visibility[{case}]')
      for case in ('False', 'True')),
    *(('tests.test_async_cancellation_matrix', f'test_local_grant_cancel_before_resume[{case}]')
      for case in ('None', '3.0')),
    *(('tests.test_async_cancellation_matrix', f'test_local_grant_revalidation[{case}]')
      for case in ('close', 'lifetime', 'idle', 'ping')),
    *(('tests.test_async_cancellation_matrix', f'test_pool_sent_cancel_settlement[{case}]')
      for case in ('False', 'True')),
    ('tests.test_async_cancellation_matrix', 'test_pool_unsent_cancel_settlement'),
    ('tests.test_async_cancellation_matrix', 'test_pool_ready_row_cancel_settlement'),
    *(('tests.test_async_cancellation_matrix', f'test_pool_failed_ping_settlement[{case}]')
      for case in ('False', 'True')),
    *(('tests.test_async_cancellation_matrix', f'test_pool_unclaimed_settlement[{case}]')
      for case in (
          'False-header', 'False-eof', 'False-timeout', 'False-ack', 'True-header', 'True-eof',
          'True-timeout', 'True-ack',
      )),
    *(('tests.test_async_cancellation_matrix', f'test_pool_reset_init_settlement[{case}]')
      for case in ('unit', 'confirmation')),
    *(('tests.test_async_cancellation_matrix', f'test_pool_local_settlement[{case}]')
      for case in ('truncate', 'timeout', 'cancel')),
    ('tests.test_async_connection', 'test_direct_acquisition'),
    ('tests.test_async_connection', 'test_unknown_transaction_status_is_probed'),
    *(('tests.test_async_connection', f'test_session[{case}]')
      for case in ('zlib-84', 'zlib-97', 'zstd-84', 'zstd-97')),
    *(('tests.test_async_connection', f'test_savepoints_after_duplicate_key[{case}]')
      for case in ('84', '97')),
    *(('tests.test_async_connection', f'test_managed_entry_delivery[{case}]')
      for case in ('cancel-False', 'cancel-True', 'before-False', 'before-True')),
    *(('tests.test_async_connection', f'test_managed_rollback_fact[{case}]')
      for case in (
          'before-False-False', 'before-False-True', 'before-True-False', 'before-True-True',
          'awaiting-False-False', 'awaiting-False-True', 'awaiting-True-False', 'awaiting-True-True',
          'server_err-False-False', 'server_err-False-True', 'server_err-True-False', 'server_err-True-True',
          'after-False-False', 'after-False-True', 'after-True-False', 'after-True-True',
      )),
    *(('tests.test_async_connection', f'test_managed_commit_error_keeps_rollback_fact[{case}]')
      for case in ('False', 'True')),
    *(('tests.test_async_connection', f'test_managed_rollback_local_failure[{case}]')
      for case in ('False', 'True')),
    *(('tests.test_async_connection', f'test_managed_drain_error_then_rollback[{case}]')
      for case in ('False', 'True')),
    *(('tests.test_async_connection', f'test_managed_rollback_interrupted[{case}]')
      for case in (
          'gc-False-False-False', 'gc-False-False-True', 'gc-False-True-False', 'gc-False-True-True',
          'gc-True-False-False', 'gc-True-False-True', 'gc-True-True-False', 'gc-True-True-True',
          'close-False-False-False', 'close-False-False-True', 'close-False-True-False',
          'close-False-True-True', 'close-True-False-False', 'close-True-False-True',
          'close-True-True-False', 'close-True-True-True', 'throw-False-False-False',
          'throw-False-False-True', 'throw-False-True-False', 'throw-False-True-True',
          'throw-True-False-False', 'throw-True-False-True', 'throw-True-True-False', 'throw-True-True-True',
      )),
    *(('tests.test_async_connection', f'test_managed_commit_busy_rollback[{case}]')
      for case in ('False', 'True')),
    *(('tests.test_async_connection', f'test_error_constructor_reenters_connection[{case}]')
      for case in ('1', '500', 'None')),
    *(('tests.test_async_connection', f'test_transaction_exit_control_flow[{commit}-{pooled}-{control}]')
      for commit in (False, True)
      for pooled in (False, True)
      for control in ('KeyboardInterrupt', 'SystemExit')),
    *(('tests.test_async_cursor', f'test_cursor_families[{case}]')
      for case in ('84', '97')),
    *(('tests.test_async_cursor', f'test_cursor_lifetime_and_cache[{case}]')
      for case in ('84', '97')),
    *(('tests.test_async_cursor', f'test_stream_pause_resume[{case}]')
      for case in ('84', '97')),
    *(('tests.test_async_cursor', f'test_multi_batch_callbacks[{case}]')
      for case in ('84', '97')),
    *(('tests.test_async_cursor', f'test_call_outputs[{case}]')
      for case in (
          '84-False-False', '84-False-True', '84-True-False', '84-True-True', '97-False-False',
          '97-False-True', '97-True-False', '97-True-True',
      )),
    *(('tests.test_async_cursor', f'test_local_sources[{case}]')
      for case in ('84', '97')),
    *(('tests.test_async_cursor', f'test_stream_exit_control_flow[{transaction}-{control}]')
      for transaction in (False, True)
      for control in ('KeyboardInterrupt', 'SystemExit')),
    ('tests.test_async_cursor', 'test_async_cursor_property_docs'),
    *(('tests.test_async_cursor', f'test_stream_cancel_exit[{case}]')
      for case in (
          'unused-True', 'unused-False', 'closed-True', 'closed-False', 'eof-True', 'eof-False',
          'before_send-True', 'before_send-False', 'unread-True', 'unread-False',
      )),
    *(('tests.test_async_cursor', f'test_idle_stream_cancel_preserves_busy_sibling[{case}]')
      for case in ('True', 'False')),
    *(('tests.test_async_cursor', f'test_async_args_before_refresh[{case}]')
      for case in ('False-False', 'False-True', 'True-False', 'True-True')),
    ('tests.test_async_cursor', 'test_load_local_preparation'),
    *(('tests.test_async_cursor', f'test_split_call_pause[{case}]')
      for case in (
          'close', 'context', 'pool_close', 'acquire', 'transaction', 'resume', 'cursor_close', 'fork',
      )),
    ('tests.test_async_lifecycle', 'test_fork_cancels_undelivered_operation'),
    ('tests.test_async_nogil', 'test_multiloop'),
    ('tests.test_async_nogil', 'test_multiloop_mysql'),
    ('tests.test_async_pool', 'test_leaked_checkout'),
    *(('tests.test_async_pool', f'test_pool_delivery[{case}]')
      for case in ('84', '97')),
    *(('tests.test_async_pool', f'test_pool_fork[{case}]')
      for case in ('84', '97')),
    *(('tests.test_async_pool', f'test_leak_from_thread_wakes_waiter[{case}]')
      for case in ('84', '97')),
    *(('tests.test_async_pool', f'test_pool_notification_batch[{case}]')
      for case in ('cancel', 'transient')),
    *(('tests.test_async_pool', f'test_pool_notification_batch_size[{case}]')
      for case in ('1', '33')),
    ('tests.test_async_pool', 'test_pool_notification_batch_handle[late]'),
    ('tests.test_async_pool', 'test_deep_close_preserves_queue_outcome'),
    ('tests.test_async_pool', 'test_pool_post_recovery'),
    *(('tests.test_async_pool', f'test_close_cancellation_accounting[{case}]')
      for case in ('caller', 'timeout', 'body')),
    ('tests.test_async_pool', 'test_open_failure_cancels_sibling_without_charging_caller'),
    *(('tests.test_async_pool', f'test_open_settlement_after_close[{cancel}-{initializing}]')
      for cancel in (False, True) for initializing in (False, True)),
    *(('tests.test_async_pool', f'test_pool_probe_before_start[{timeout}]')
      for timeout in (False, True)),
    ('tests.test_async_pool', 'test_cancel_inflight_pool_probe'),
    ('tests.test_async_pool', 'test_deep_local_return_preserves_task_wakeup'),
    ('tests.test_async_pool', 'test_idle_connection_collects_nonweak_loop'),
    *(('tests.test_async_pool', f'test_pool_transaction_reset_interruption[{command}-{control}]')
      for command in ('COMMIT', 'ROLLBACK')
      for control in ('KeyboardInterrupt', 'SystemExit', 'CancelledError', 'GeneratorExit')),
    *(('tests.test_async_pool', f'test_pool_scope_exit_control_flow[{scope}-{control}]')
      for scope in ('acquire', 'connection', 'transaction')
      for control in ('KeyboardInterrupt', 'SystemExit')),
    *(('tests.test_async_pool', f'test_pool_close_prioritizes_control_flow[{business}-{control}]')
      for business in (False, True)
      for control in ('KeyboardInterrupt', 'SystemExit')),
    ('tests.test_async_runtime', 'test_pool_notification_recovery[False]'),
    ('tests.test_pool', 'test_native_resources_reject_pickle'),
    ('tests.test_error_diagnostics', 'test_error_pickle_roundtrip'),
    ('tests.test_error_diagnostics', 'test_error_pickle_excludes_rollback_diagnostics'),
    ('tests.test_error_diagnostics', 'test_error_restore_payload_and_exports'),
    ('tests.test_async_connection', 'test_fixed_inputs_precede_closed_connection'),
    ('tests.test_async_connection', 'test_rollback_remote_failure_settles_checkout'),
    *(('tests.test_async_connection', f'test_scope_return_factory_failure_keeps_business_error[{case}]')
      for case in (False, True)),
    *(('tests.test_async_cursor', f'test_async_factory_checks_arguments_before_close[{case}]')
      for case in ('cursor', 'transaction')),
    ('tests.test_async_cursor', 'test_call_modes_are_frozen_at_first_await_before_refresh'),
    ('tests.test_async_cursor', 'test_closed_call_width_does_not_probe_numpy_subclasses'),
    *(('tests.test_async_cursor', f'test_closed_call_width_precedence[{case}]')
      for case in (
          'False-False-False', 'False-False-True', 'False-True-False', 'False-True-True',
          'True-False-False', 'True-False-True', 'True-True-False', 'True-True-True',
      )),
    ('tests.test_async_cursor', 'test_closed_stream_keeps_completed_rows_after_rejected_nextset'),
    ('tests.test_async_cursor', 'test_cursor_static_inputs_precede_closed_state'),
    *(('tests.test_async_cursor', f'test_scalar_call_width_precedes_refresh[{case}]')
      for case in (False, True)),
    ('tests.test_async_cursor', 'test_staged_header_after_close_preserves_the_buffered_batch_prefix'),
    *(('tests.test_async_pool', f'test_close_preserves_completed_failure_on_interruption[{case}]')
      for case in ('child', 'factory', 'parent')),
    *(('tests.test_async_pool', f'test_close_preserves_ordered_local_failures[{case}]')
      for case in (False, True)),
    ('tests.test_async_pool', 'test_late_close_failure_reaches_loop_handler'),
    ('tests.test_async_pool', 'test_open_rejects_follower_at_acquire_limit'),
    ('tests.test_async_pool', 'test_pool_bounds_and_deferred_transaction_state'),
}


WINDOWS_BASELINE = {
    ('tests.test_benchmark_parallel', name):
    'Parallel performance observations require POSIX resource snapshots and are measured on macOS'
    for name in WINDOWS_PARALLEL_NA
}
UNIX_BASELINE = {
    ('tests.test_public_connection', 'test_windows_unix_socket_is_rejected_without_tcp_fallback'):
    'Windows explicitly rejects the Unix-only transport',
}
WINDOWS_NA = {
    **{('tests.test_pool', name): reason for name, reason in WINDOWS_POOL_NA},
    **{('tests.test_tls_expansion', name): 'Unix socket transport is unavailable' for name in WINDOWS_TLS_UNIX_NA},
    **{('tests.test_async_pool', f'test_pool_fork[{label}]'): 'requires fork' for label in ('84', '97')},
    ('tests.test_async_cursor', 'test_split_call_pause[fork]'): 'requires fork',
    ('tests.test_async_lifecycle', 'test_fork_cancels_undelivered_operation'): 'requires fork',
    ('tests.test_async_lifecycle', 'test_fork_ignores_unix_socket_pair'): 'requires fork',
    ('tests.test_async_lifecycle', 'test_quiescent_forks'): 'requires fork',
    ('tests.test_async_runtime', 'test_two_forks_preserve_parent_socket_and_isolate_failure'):
    'requires os.register_at_fork',
    ('tests.test_async_runtime', 'test_forked_child_runs_inherited_exit_hook_on_normal_exit'):
    'requires os.register_at_fork',
}


def _all_skips(target: str | None, capabilities: dict[str, Any] | None) -> dict[Identity, str]:
    """Select exact JUnit identities and reasons from verified runtime capabilities."""
    windows = target in ('windows-x86_64', 'windows-arm64')
    allowed = (WINDOWS_BASELINE if windows else UNIX_BASELINE).copy()
    if capabilities is None:
        return allowed
    platform_name = capabilities['platform']
    free = capabilities['free_threaded']
    unavailable = capabilities['unavailable']
    if platform_name not in PLATFORMS or (target is not None and platform_name != target):
        raise AssertionError(('Invalid provider platform', platform_name, target))
    if type(free) is not bool or not isinstance(unavailable, dict):
        raise AssertionError('Invalid provider capabilities')
    if not free:
        nogil = {('tests.test_streaming_nogil', name) for name in NOGIL_ONLY_NA}
        nogil.update(RESOURCE_NOGIL_ONLY_NA)
        allowed.update(dict.fromkeys(nogil, 'requires a verified GIL-disabled package'))
    if windows:
        allowed.update(WINDOWS_NA)
        for flag, kind, primitive in (('has_os_mkfifo', 'fifo', 'os.mkfifo'),
                                      ('has_socket_af_unix', 'socket', 'socket.AF_UNIX')):
            if capabilities.get(flag) is False:
                for form in ('file', 'dir'):
                    name = f'test_special_ca_object_is_rejected_without_waiting_for_stream_contents[{kind}-{form}]'
                    allowed['tests.test_tls_material_boundaries', name] = f'CPython does not expose {primitive}'
    permitted = provider_gaps(platform_name, free)
    for provider, gap in cast(dict[str, str], unavailable).items():
        if provider not in permitted or gap != permitted[provider]:
            raise AssertionError(('Invalid provider gap', provider, gap))
        # Without Polars the entire module is skipped during collection.
        if provider == 'pyarrow' and 'polars' not in unavailable:
            for mode in ('success', 'early-schema-failure', 'repeat-consumption',
                         'cached-dictionary-success', 'cached-dictionary-encoding-failure'):
                name = f'test_c_array_consumption_owns_both_releases_on_every_exit[{mode}]'
                allowed['tests.test_polars_input', name] = 'C Array release observation needs both optional providers'
        for module in PROVIDER_COLLECTION_NA[provider]:
            allowed['', module] = 'collection skipped'
        allowed.update(dict.fromkeys(FEATURE_PROVIDER_NA[provider],
                                     f"could not import '{provider}': No module named '{provider}'"))
    return allowed


def allowed_skips(target: str | None, capabilities: dict[str, Any] | None, *,
                  probes: bool = False) -> dict[Identity, str]:
    """Return only the selected track's approved skips. Release is the default."""
    allowed = _all_skips(target, capabilities)
    return {case: reason for case, reason in allowed.items() if (case in PROBE_CASES) == probes}


def test_totals(path: Path, target: str | None = None, providers: Path | None = None, *,
                probes: bool = False, full_suite: bool = False) -> dict[str, int]:
    """Reconcile each suite with its actual cases and require at least one pass."""
    root = ElementTree.parse(path).getroot()
    capabilities = json.loads(providers.read_text(encoding='utf-8')) if providers is not None else None
    allowed = allowed_skips(target, capabilities, probes=probes)
    seen: set[Identity] = set()
    skipped: set[Identity] = set()
    fields = ('tests', 'failures', 'errors', 'skipped')

    def visit(suite: ElementTree.Element) -> dict[str, int]:
        totals: dict[str, int] = {field: 0 for field in fields}
        for child in suite:
            if child.tag in ('testsuite', 'testsuites'):
                nested = visit(child)
                for field in fields:
                    totals[field] += nested[field]
            elif child.tag == 'testcase' and suite.tag == 'testsuite':
                identity = (child.get('classname', ''), child.get('name', ''))
                if child.find('.//failure') is not None or child.find('.//error') is not None:
                    raise AssertionError(('Failed testcase', path, identity))
                omissions = child.findall('skipped')
                if omissions:
                    if len(omissions) != 1 or identity not in allowed or allowed[identity] != omissions[0].get('message'):
                        raise AssertionError(('Unexpected skipped requirement', path, identity, omissions[0].attrib))
                    if identity in skipped:
                        raise AssertionError(('Duplicate skipped requirement', path, identity))
                    skipped.add(identity)
                    totals['skipped'] += 1
                if identity in seen:
                    raise AssertionError(('Duplicate testcase', path, identity))
                seen.add(identity)
                totals['tests'] += 1
        if suite.tag == 'testsuite' or any(field in suite.attrib for field in fields):
            for field in fields:
                value = suite.get(field, '')
                if not re.fullmatch('[0-9]+', value) or int(value) != totals[field]:
                    raise AssertionError(('Inconsistent JUnit count', path, field, value, totals[field]))
        return totals

    if root.tag not in ('testsuite', 'testsuites'):
        raise AssertionError(('Unexpected JUnit root', path, root.tag))
    totals = visit(root)
    if totals['tests'] != sum(1 for _ in root.iter('testcase')) or totals['tests'] <= totals['skipped']:
        raise AssertionError(('Expected passing testcases in suites', path, totals))
    baseline = WINDOWS_BASELINE if target in ('windows-x86_64', 'windows-arm64') else UNIX_BASELINE
    if probes:
        if seen != PROBE_CASES or skipped != allowed.keys():
            raise AssertionError(('Incorrect probe suite', PROBE_CASES - seen, seen - PROBE_CASES,
                                  allowed.keys() - skipped))
    elif seen & PROBE_CASES:
        raise AssertionError(('Probe cases in release suite', seen & PROBE_CASES))
    if full_suite and not probes and not RELEASE_CASES <= seen:
        raise AssertionError(('Missing required cases', RELEASE_CASES - seen))
    if not probes and providers is not None and not skipped.issuperset(baseline):
        raise AssertionError(('Missing platform skips', path, baseline.keys() - skipped))
    return totals


def manifest(directory: Path, identities: Path, output: Path, free_threaded: bool = False) -> None:
    """Gate the selected exact runtime matrix and independent sdist evidence."""
    runtimes = RUNTIMES if free_threaded else tuple((python, python) for python in PYTHONS)
    expected = {(target, python, abi) for target in PLATFORMS for python, abi in runtimes}
    files = sorted(path for path in directory.iterdir() if path.is_file())
    wheels = [wheel_record(path) for path in files if path.suffix == '.whl']
    sdists = [path for path in files if path.name.endswith('.tar.gz')]
    if not (len(files) == len(expected) + 1 and len(wheels) == len(expected) and len(sdists) == 1):
        raise AssertionError([p.name for p in files])
    if sdists[0].name != f'sqlaero-{release_version()}.tar.gz':
        raise AssertionError('Unexpected sdist filename')
    source_record = sdist_record(sdists[0])
    if {(str(row['platform']), str(row['python']), str(row['abi'])) for row in wheels} != expected:
        raise AssertionError('Incomplete wheel matrix')
    source_hash = digest(sdists[0])
    materials = license_materials()
    evidence: list[dict[str, Any]] = []
    commits: set[str] = set()
    for kind in ('original', 'sdist'):
        paths = list(identities.rglob(f'{kind}-wheel-identity.json'))
        if len(paths) != len(expected):
            raise AssertionError((kind, paths))
        seen: set[tuple[str, str, str]] = set()
        for path in paths:
            record: dict[str, Any] = json.loads(path.read_text(encoding='utf-8'))
            key = (str(record['platform']), str(record['python']), str(record['abi']))
            if key in seen or key not in expected or record['kind'] != kind:
                raise AssertionError('Unexpected or duplicate wheel identity')
            seen.add(key)
            commits.add(str(record['source_commit']))
            if record['sdist_sha256'] != source_hash:
                raise AssertionError(path)
            notices_path = path.with_name(f'{kind}-notices.json')
            if not notices_path.is_file():
                raise AssertionError(('Missing native production-dependency evidence', notices_path))
            if digest(notices_path) != record['production_notices_sha256']:
                raise AssertionError(notices_path)
            notices = json.loads(notices_path.read_text(encoding='utf-8'))
            if set(notices['graphs']) != {RUST_TARGET_FOR_PLATFORM[key[0]]}:
                raise AssertionError(notices_path)
            if notices['cargo_lock_sha256'] != record['cargo_lock_sha256']:
                raise AssertionError(notices_path)
            if notices['license_files'] != materials:
                raise AssertionError(notices_path)
            if kind == 'original':
                match = next(row for row in wheels if (row['platform'], row['python'], row['abi']) == key)
                if not (match['sha256'] == record['sha256'] and match['native_sha256'] == record['native_sha256']):
                    raise AssertionError('Wheel identity hash mismatch')
            provider_path = path.with_name(f'{kind}-providers.json')
            if free_threaded and not provider_path.is_file():
                raise AssertionError(('40-runtime validation requires actual provider evidence', provider_path))
            provider_evidence = provider_path if provider_path.is_file() else None
            totals = test_totals(path.with_name(f'python-{kind}.xml'), target=key[0],
                                 providers=provider_evidence, full_suite=True)
            if provider_evidence is None:
                if totals['skipped'] != (len(WINDOWS_PARALLEL_NA) if key[0].startswith('windows-') else 1):
                    raise AssertionError((path, totals))
            free = key[2].endswith('t')
            if not (record['free_threaded'] is free and record['gil_enabled'] is (not free)):
                raise AssertionError(path)
            providers = None
            if provider_evidence is not None:
                providers = json.loads(provider_evidence.read_text(encoding='utf-8'))
                if providers['free_threaded'] is not free:
                    raise AssertionError(provider_evidence)
            evidence.append({'kind': kind, 'platform': key[0], 'python': key[1], 'abi': key[2],
                             'wheel_sha256': record['sha256'],
                             'tests': totals, 'providers': providers})
    if len(commits) != 1:
        raise AssertionError(commits)
    result = {'version': release_version(), 'source_commit': next(iter(commits)),
              'wheels': wheels, 'sdist': source_record, 'evidence': evidence}
    output.write_text(json.dumps(result, indent=2) + '\n', encoding='utf-8')
    print(f'Validated {len(expected)} original wheels, one sdist and '
          f'{2 * len(expected)} installed test identities: {output}')


def main() -> None:
    """Expose shared identity operations used by the existing workflows."""
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    probes = commands.add_parser('probe-results')
    probes.add_argument('--xml', type=Path, required=True)
    probes.add_argument('--providers', type=Path, required=True)
    probes.add_argument('--allow-skips', type=Path, required=True)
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
    if args.command == 'probe-results':
        capabilities = json.loads(args.providers.read_text(encoding='utf-8'))
        target = capabilities['platform']
        print(test_totals(args.xml, target, args.providers, probes=True))
        skips = allowed_skips(target, capabilities, probes=True)
        args.allow_skips.write_text(json.dumps([(*case, reason) for case, reason in skips.items()]),
                                    encoding='utf-8')
    elif args.command == 'identity':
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
