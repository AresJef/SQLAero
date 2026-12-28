# Testing SQLAero

Aligned with **test-craft v1.0.0**.

Run commands from the repository root with the locked Rust toolchain and a
supported CPython. Use a build with `_testcapi` for allocation-failure tests.
Install [development requirements](../requirements-dev.txt) and the provider
packages for the selected ABI. Use the signal launcher even on Windows, where
it isolates real console events from the shell and the CI runner.

## Build and package identity

For a quick edit cycle, run
`maturin develop --release --locked -m crates/sqlaero-python/Cargo.toml`.
This replaces the active installation and leaves a native library under
`python/sqlaero/`. Remove that generated extension before switching to
installed-package verification or restoring a baseline. Rebuild after source
changes. Never point `PYTHONPATH` at the source package for acceptance tests.

For acceptance, use an empty wheel directory and a fresh environment for
each ABI. Record the commit, interpreter, extension path and digest together.
The following POSIX commands compare installed bytes with the wheel.

```sh
maturin build --release --locked --out .local/wheel
python -m venv .local/installed
source .local/installed/bin/activate
python -m pip install -r requirements-dev.txt .local/wheel/*.whl
export SQLAERO_VERIFY_INSTALLED_WHEEL=1
python -I -B - <<'PY'
import hashlib, pathlib, sys, sysconfig, zipfile
import sqlaero._sqlaero as native
path = pathlib.Path(native.__file__).resolve()
wheel, = pathlib.Path(".local/wheel").glob("*.whl")
digest = hashlib.sha256(path.read_bytes()).hexdigest()
print(sys.version, sysconfig.get_config_var("SOABI"), path, digest)
with zipfile.ZipFile(wheel) as archive:
    if not path.is_relative_to(pathlib.Path(sys.prefix).resolve()) or digest != hashlib.sha256(
        archive.read("sqlaero/" + path.name)
    ).hexdigest():
        raise SystemExit("installed extension mismatch")
PY
```

## Release and internal probe wheels

Follow the [Rust boundary and typing standards](rust-boundary-and-typing-standards.md).
Use separate environments, wheel directories and JUnit reports for the two
tracks on each ABI. Run the default wheel above without `--internal-probes`.
Pytest checks all five native symbols before collection and selects only
the matching cases. A mismatched wheel is an error even for a partial run.

For a complete release run with the owned servers below, record the
installed identity and provider capabilities before testing. Validate the
combined release XML with `test_totals` and the independent skip policy.

```sh
python tools/release_artifacts.py identity --kind original --wheel .local/wheel/*.whl --output .local/release/identity.json
python tools/release_artifacts.py providers --identity .local/release/identity.json --output .local/release/providers.json
python tests/_native_signal.py --pytest -q tests --junitxml=.local/release/tests.xml
python - <<'PY'
import json
from pathlib import Path
from tools.release_artifacts import allowed_skips, test_totals
root = Path(".local/release")
providers = root / "providers.json"
caps = json.loads(providers.read_text())
target = caps["platform"]
print(test_totals(root / "tests.xml", target, providers, full_suite=True))
rows = [[*case, reason] for case, reason in allowed_skips(target, caps).items()]
(root / "skips.json").write_text(json.dumps(rows))
PY
python -I -B tools/test_hygiene.py verify-junit --xml .local/release/tests.xml --allow-skips-json .local/release/skips.json
```

With the same ABI and owned servers, use a fresh environment for probes.
Run each command only after its predecessor succeeds. Keep these wheels
out of the release directory.

```sh
python -m venv .local/probe-env
source .local/probe-env/bin/activate
python -m pip install -r requirements-dev.txt
maturin build --release --locked --features internal-probes --interpreter python --out .local/probe-wheels
python -m pip install --no-deps .local/probe-wheels/*.whl
python tools/release_artifacts.py identity --kind original --wheel .local/probe-wheels/*.whl --output .local/probes/identity.json
python tools/release_artifacts.py providers --identity .local/probes/identity.json --output .local/probes/providers.json
python tests/_native_signal.py --pytest -q --internal-probes tests/test_async_*.py --junitxml=.local/probes/tests.xml
python tools/release_artifacts.py probe-results --xml .local/probes/tests.xml --providers .local/probes/providers.json --allow-skips .local/probes/skips.json
python -I -B tools/test_hygiene.py verify-junit --xml .local/probes/tests.xml --allow-skips-json .local/probes/skips.json
```

The standalone reader defaults to release even without a checkout.
`probes=True` requires the exact probe set. `probe-results` applies this
policy and writes only the platform and provider skips for that track.
Never combine the two reports or their skip lists.

## Offline layers

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
python -I -B tools/test_hygiene.py verify-cargo --require-target sqlaero_core --require-target sqlaero_transcode --cmd cargo test -p sqlaero-core -p sqlaero-transcode --locked
pyright
```

<a id="quick-checks"></a>

### Fast-feedback bundles

Run the command inside the shell function with `tests` for the full quick
selection. On POSIX, define the function once and pass the paths in a bundle
to `quick_offline`. On other shells, substitute those paths for `"$@"` directly.
Combine bundles when a change crosses boundaries. These checks give early
feedback and do not replace the [delivery gates](../AGENTS.md).

```sh
quick_offline() {
    python tests/_native_signal.py --pytest -q -m "not mysql and not nogil and not benchmark_tool and not live_net and not heavy" "$@"
}
quick_offline tests
```

Run heavy offline tests separately with
`python tests/_native_signal.py --pytest -q -m "heavy and not mysql and not nogil and not benchmark_tool and not live_net" tests`.
For a single full offline run, remove `and not heavy` from the quick command.

<a id="quick-rust"></a>

#### Rust boundaries and public typing

Run the format, Clippy and Cargo checks above for core or transcode changes.
For [binding guards](rust-boundary-and-typing-standards.md#machine-guards),
run `pyright` and select `tests/test_architecture_purity.py tests/test_public_typing.py tests/test_configuration_and_cursor_typing.py`.

<a id="quick-resources"></a>

#### Resource limits and ownership

For [limits and accounting](rust-boundary-and-typing-standards.md#resource-bounds),
select `tests/test_connect_options.py tests/test_result_allocation_boundaries.py tests/test_columnar_memory_and_ss.py tests/test_streaming_resource_recovery.py tests/test_statement_cache.py`.
Include the affected codec or provider tests from the resource tables.

<a id="quick-entry"></a>

#### Argument validation and operation entry

For [validation order](python-boundary-extension-contracts.md#validation-order),
select `tests/test_entry_validation_contract.py tests/test_connect_options.py tests/test_async_connection.py tests/test_async_pool.py tests/test_async_cursor.py`.

<a id="quick-errors"></a>

#### Exceptions and cleanup

For [primary failures](errors.md#one-propagated-primary-error) and
[async cleanup](errors.md#async-pool-cleanup), select
`tests/test_exception_contract.py tests/test_error_constructor.py tests/test_error_diagnostics.py tests/test_async_cancellation_matrix.py`.

For delivery, also run [test_confirmed_failure_boundaries.py](../tests/test_confirmed_failure_boundaries.py)
against both [exclusive MySQL fixtures](#owned-mysql-fixtures). The offline
filter excludes every test in that file.

### Required delivery checks for error codes, character sets and packaging

A change to any of these areas requires all three commands in addition to
the applicable delivery gates.

```sh
python -I -B tools/error_catalog.py --check
python -m pytest -q tests/test_error_catalog.py tests/test_release_artifacts.py
python tests/_native_signal.py --pytest -q tests/test_charset_tables.py
```

### Embedded Rust tests

The embedded Rust tests need a regular CPython development library and NumPy
in the selected environment. Install NumPy separately if needed. Use the
[CI build step](../.github/workflows/ci.yml) on Windows. On POSIX, link the
test executable to the interpreter library and select the exact Cargo artifact.
Keep the same shell for the ignored CALL tests below.

```sh
mkdir -p .local
export PYO3_PYTHON="$(python -c 'import sys; print(sys.executable)')"
library=$(python -c 'import pathlib, sysconfig as s; print(pathlib.Path(s.get_config_var("PYTHONFRAMEWORKPREFIX") or s.get_config_var("LIBDIR")) / s.get_config_var("LDLIBRARY"))')
cargo rustc --locked -p sqlaero-python --profile test --lib --message-format=json-render-diagnostics -- -C "link-arg=$library" > .local/embedded.jsonl
SQLAERO_EMBEDDED_TEST_BIN=$(python - <<'PY'
import json
with open(".local/embedded.jsonl") as lines:
    binary, = (a["executable"] for a in map(json.loads, lines)
               if a["reason"] == "compiler-artifact" and a["target"]["name"] == "_sqlaero"
               and a["profile"]["test"] and a["executable"])
print(binary)
PY
)
embedded_tests() {
    PYTHONHOME="$(python -c 'import sys; print(sys.base_prefix)')" \
    PYTHONPATH="$(python -c 'import os, sysconfig; print(os.pathsep.join(dict.fromkeys(sysconfig.get_path(k) for k in ("purelib", "platlib"))))')" \
    python -I -B tools/test_hygiene.py verify-cargo --require-target _sqlaero --cmd "$SQLAERO_EMBEDDED_TEST_BIN" "$@"
}
embedded_tests --test-threads=1
```

The default `cargo rustc --profile test --lib` build omits `internal-probes`,
and current CI probe wheels omit Rust `cfg(test)`. Neither compiles or runs the
`#[cfg(all(test, feature = "internal-probes"))]` intersection. It contains three
standalone tests, `final_post_races_acknowledgement_and_cancellation` and
`unexpected_probe_fault_signals_internal_error` in
[async_fault_tests.rs](../crates/sqlaero-python/src/async_fault_tests.rs) and
`bridge_handoff_sizes` in [async_bridge.rs](../crates/sqlaero-python/src/async_bridge.rs).
The same gap covers only the `batch_probe` / `_async_exit_test` branches within
`physical_handoff_and_cleanup_diagnostics`, not that entire test. This coverage
note requires no CI expansion.

## Owned MySQL fixtures

Use dedicated MySQL 8.4 and 9.7 installations. On macOS the fixture can locate
Homebrew `mysql@8.4`, `mysql@9.7` and `openssl@4`. Elsewhere select native
installations with `SQLAERO_MYSQL_84_ROOT` and `SQLAERO_MYSQL_97_ROOT`.
`SQLAERO_OPENSSL` selects the OpenSSL executable. Never use a daily server.

Every fixture command requires a private `SQLAERO_TEST_MYSQL_ROOT`. There is
no shared default. For `prepare`, explicitly set `SQLAERO_TEST_MYSQL_PORT_84`
and `SQLAERO_TEST_MYSQL_PORT_97` to distinct, unused loopback ports.
The fixture rejects concurrent preparation or reuse of an active instance
under the same root. Keep the servers running for the selected layers and
always run `stop` on exit. It verifies worktree ownership before shutdown
and succeeds when no instances are running.

```sh
export SQLAERO_TEST_MYSQL_ROOT="$(mktemp -d)"
export SQLAERO_TEST_MYSQL_PORT_84=40384 SQLAERO_TEST_MYSQL_PORT_97=40397
export SQLAERO_NATIVE_MYSQL=1 SQLAERO_TEST_CALLPROC_PREFIX=local_call
trap 'python tools/mysql_fixture.py stop' EXIT
python tools/mysql_fixture.py prepare
python tools/mysql_fixture.py environment --output "$SQLAERO_TEST_MYSQL_ROOT/fixture.env"
set -a
. "$SQLAERO_TEST_MYSQL_ROOT/fixture.env"
set +a
python tests/_native_signal.py --pytest -q -m "mysql and not serial and not benchmark_tool and not nogil and not live_net" tests
python tests/_native_signal.py --pytest -q -m "mysql and serial and not benchmark_tool and not nogil and not live_net" tests
```

Run serial tests without competing clients. To run both MySQL groups together
with the full offline suite (including heavy tests), use
`python tests/_native_signal.py --pytest -q -m "not nogil and not benchmark_tool and not live_net" tests`.
The root selects fixture state and credentials. Set `SQLAERO_NATIVE_MYSQL=1`
to match the native CI environment and use a unique routine prefix to isolate
CALL names. The environment
export authorizes certificate changes only when `SQLAERO_TEST_MUTABLE_TLS_ROOT`
matches that root. `SQLAERO_TEST_TLS` overrides the Rust certificate directory
(default `tls` under the root). Set `SQLAERO_TEST_CALL_FLOW_TCP=1` to exercise
TCP for embedded CALL tests on Unix. Windows already uses TCP.

## Other layers and skip policy

- On both CPython 3.14t and 3.15t, build and install the matching wheel.
  Run `python -I -B tools/test_hygiene.py verify-nogil --python "$(command -v python)" --expect-site-packages --wheel .local/wheel/*.whl`
  and `python tests/_native_signal.py --pytest -q -m nogil tests` with owned
  fixtures. The GIL must be off at startup, after import and after computation.
- Install all supported providers for the full run. Exercise missing optional
  packages in a separate environment with the same wheel. Run
  `python tests/_native_signal.py --pytest -q -rs -m "optional_provider and not mysql and not nogil" tests`
  and inspect the individual skip reasons. Check the provider
  manifest against `tools/release_artifacts.py` before accepting a missing
  wheel (including PyArrow on Windows ARM64 and Polars on free-threaded builds).
  Platform skips require the exact node and reason. A missing fixture, an
  unexpected provider gap or an empty selection cannot certify a layer.
- Run `python tests/_native_signal.py --pytest -q -m benchmark_tool tests` with
  owned fixtures for tool and recipe checks. The installed-wheel flag also
  verifies the package location in the TLS recipe. PR probes omit the
  eight concurrent performance trials but retain the Windows parallel-tool skip baseline.
- Reserve external `live_net` probes for full validation with outbound TLS and
  native system trust. The Rust commands below own the public endpoint tests.
  Set `SQLAERO_TEST_CHARSETS` to the frozen observation directory for the
  read-only codec matrix. Charset generation reads saved inputs through
  `--input-dir` and writes observations and identities to `.local/charset-tables`
  by default. Regeneration can replace Rust tables and is separate from testing.

## Rust ignored tests

Each row owns all listed functions in that file. Run the entire target with
one test thread. The embedded command uses the executable selected above.

| Layer | Source under crates | Command | Functions |
|---|---|---|---|
| Owned fixtures | `sqlaero-core/src/transport/tls/info.rs` | `cargo test -p sqlaero-core --lib transport::tls:: --locked -- --ignored --test-threads=1` | `complete_and_resumed_engine_snapshots_own_original_peer_material` |
| Owned fixtures | `sqlaero-core/src/transport/tls.rs` | `cargo test -p sqlaero-core --lib transport::tls:: --locked -- --ignored --test-threads=1` | `explicit_roots_keep_platform_ssl_name_usage_and_time_policy`, `appended_roots_preserve_native_name_usage_time_and_unknown_root_rejections` |
| Saved observations | `sqlaero-core/tests/codec_matrix.rs` | `cargo test -p sqlaero-core --test codec_matrix --locked -- --ignored --test-threads=1` | `strict_native_routes_match_all_observed_multibyte_values_and_canonical_encodings`, `all_single_byte_positions_match_actual_server_values_and_reverse_choices` |
| Owned fixtures | `sqlaero-core/tests/component_contracts.rs` | `cargo test -p sqlaero-core --test component_contracts --locked -- --ignored --test-threads=1` | `encrypted_pkcs8_and_positive_key_matching_use_public_interfaces`, `declared_pem_formats_and_modern_encryption_are_decoded_natively`, `explicit_roots_replace_the_store_and_system_verifier_constructs`, `apple_ca_only_policy_validates_without_a_hostname` |
| Owned fixtures | `sqlaero-core/tests/establish.rs` | `cargo test -p sqlaero-core --test establish --locked -- --ignored --test-threads=1` | `real_cold_and_warm_authentication_uses_the_same_native_path`, `invalid_identity_and_unsafe_full_authentication_fail_without_downgrade`, `encrypted_client_key_is_used_when_mysql_requires_x509`, `tls12_negotiates_and_tls13_minimum_never_downgrades`, `native_call_preserves_all_sets_and_the_terminal_ok_on_the_same_channel`, `pooled_results_release_rows_without_invalidating_metadata_and_discard_boundedly`, `json_results_expose_actual_metadata_and_transmitted_encoding`, `native_queries_keep_empty_null_unicode_large_rows_and_recover_after_server_err`, `initialization_confirms_utc_encoding_timeouts_and_server_limit`, `command_ownership_and_close_preserve_confirmed_local_facts`, `native_numeric_literals_keep_mysql_approximate_and_exact_categories`, `all_client_charsets_quote_complete_values_in_both_real_sql_modes`, `native_template_and_value_writers_keep_sql_data_separate_on_the_server`, `dash_comment_space_classification_matches_mysql_for_supported_encodings`, `tracked_session_roles_change_independently_after_actual_confirmations`, `actual_error_text_bytes_under_results_encodings_are_preserved`, `pooled_reset_replays_settings_database_and_tracking_on_the_same_wire`, `standalone_handoff_cannot_restore_pool_eligibility_through_reset`, `dirty_requests_are_isolated_even_if_mysql_omits_tracking`, `clean_commands_and_transaction_status_do_not_require_reset`, `uncertain_null_schema_and_invalid_delivery_are_never_published`, `prepared_execution_and_late_cursor_release_follow_the_physical_owner`, `pending_dial_does_not_evict_live_idle_connection`, `reset_restores_both_multi_statement_modes_before_reuse`, `init_schema_is_a_delivery_baseline_not_a_login_default` |
| Owned fixtures | `sqlaero-core/tests/local_infile_native.rs` | `cargo test -p sqlaero-core --test local_infile_native --locked -- --ignored --test-threads=1` | `real_local_uses_only_the_opened_source_and_preserves_actual_final_responses` |
| Owned fixtures | `sqlaero-core/tests/managed_outputs_native.rs` | `cargo test -p sqlaero-core --test managed_outputs_native --locked -- --ignored --test-threads=1` | `real_managed_call_retains_business_sets_output_status_tracking_and_tail` |
| Owned fixtures | `sqlaero-core/tests/prepared_protocol.rs` | `cargo test -p sqlaero-core --test prepared_protocol --locked -- --ignored --test-threads=1` | `real_prepared_parameters_preserve_native_values_long_chunks_and_reusable_handles`, `real_binary_select_uses_native_fields_and_server_current_metadata`, `real_prepared_call_preserves_business_sets_out_marker_and_final_status`, `real_compression_preserves_text_prepared_tls_and_actual_negotiated_status` |
| Owned fixtures | `sqlaero-core/tests/protocol_wire.rs` | `cargo test -p sqlaero-core --test protocol_wire --locked -- --ignored --test-threads=1` | `both_mysql_lines_provide_a_valid_protocol_10_greeting` |
| Owned fixtures | `sqlaero-core/tests/stream_native.rs` | `cargo test -p sqlaero-core --test stream_native --locked -- --ignored --test-threads=1` | `real_stream_text_binary_and_multiple_sets_share_the_original_channel`, `real_stream_prepared_call_reports_only_actual_out_parameter_markers`, `real_set_option_changes_multi_sql_without_affecting_calls_or_transaction_status` |
| live_net | `sqlaero-core/tests/system_trust.rs` | `cargo test -p sqlaero-core --test system_trust --locked -- --ignored --test-threads=1` | `system_ca_and_identity_policies_accept_the_real_pypi_certificate` |
| live_net | `sqlaero-core/tests/tls_append.rs` | `cargo test -p sqlaero-core --test tls_append --locked -- --ignored --test-threads=1` | `appended_private_roots_retain_a_real_public_ca_path` |
| Owned fixtures | `sqlaero-python/src/call/flow.rs` | `embedded_tests call::flow::tests:: --ignored --test-threads=1` | `real_text_combined_split_and_prepared_preserve_business_output_and_cleanup`, `real_call_error_cleans_once_and_cleanup_error_preserves_confirmed_values`, `capacity_preflight_splits_without_toggling_multi_statements`, `private_codec_changes_do_not_reinterpret_the_public_header`, `in_only_calls_do_not_allocate_slots_and_prepared_direction_mismatch_is_late`, `compressed_call_sequences_reuse_the_common_driver` |

## Hygiene and evidence

Run the static check before committing and calibrate the checker after edits.
Capture the actual runner status immediately, including failures.

Offline runs, [ci.yml](../.github/workflows/ci.yml),
[gil-nogil-validation.yml](../.github/workflows/gil-nogil-validation.yml)
and [linux_wheel.sh](../tools/linux_wheel.sh) use
`python -I -B tools/test_hygiene.py verify-cargo --require-target TARGET --cmd COMMAND`
for Cargo and embedded test runs. Place all verifier options, including
`--json`, before `--cmd`. For the Cargo commands in the ignored-test table,
use this prefix with `sqlaero_core` for `--lib` or the target named by
`--test`. The `embedded_tests` function already requires `_sqlaero`.
Define [`quick_offline`](#quick-checks) in the same shell before collecting JUnit evidence.

```sh
python -I -B tools/test_hygiene.py check
python -I -B tools/test_hygiene.py --self-test
python -O -I -S -B tools/test_hygiene.py --self-test
mkdir -p .local
# POSIX with all applicable provider wheels installed.
python - <<'PY'
import json
from pathlib import Path
from tools.release_artifacts import UNIX_BASELINE
rows = [[module, name, reason] for (module, name), reason in UNIX_BASELINE.items()]
Path(".local/approved-skips.json").write_text(json.dumps(rows), encoding="utf-8")
PY
status=0
quick_offline --junitxml=.local/offline.xml tests || status=$?
python -I -B tools/test_hygiene.py verify-junit --xml .local/offline.xml --runner-exit "$status" --allow-skips-json .local/approved-skips.json
```

Supply an independently reviewed JSON list of exact `[classname, name, message]`
triples for the selected platform, or omit the skip option when none apply.
For archived Rust logs use `verify-cargo --input FILE --runner-exit STATUS`.
Require each intended target with `--require-target`. A headerless saved log
uses `binary`. Counts exclude explicit Rust NA markers. Keep failed logs,
investigate the first failure and rerun the affected layer. If a test exposes
a production defect, stop and get the source fixed before claiming a pass.
Never relax assertions, add broad exemptions or treat skipped cases as passes.

### 5A traceability

For every deletion, merge or rename, record one row per collected case,
including parameter IDs. Compare both collections and account for every
addition and removal. Merge only after comparing the independent expected
values, effects, error order, ownership and recovery behavior.

| Original file and node | Input and preconditions | Destination file and node | Preserved assertions and merge rationale | Run, ABI and evidence |
|---|---|---|---|---|
| Old parameterized ID | Fixture and boundary | New parameterized ID | Exact result and side effects | Command, counts and log |
