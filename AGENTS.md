# SQLAero 仓内执行指令

## 权限与范围

用户最新明确指令优先。改公开 API、兼容契约、验收标准、安全或权限、增升依赖、超预算、覆盖或还原未提交改动、删目录（报精确路径）、Git 写入与发包均先请示。
执行 Agent 禁自主推送或触发远端工作流。`ci.yml` 跑轻量原生探针，`gil-nogil-validation.yml` 跑全量构建验包，`release.yml` 手动发布必传 `build_run_id` 与 `expected_sha`，`pypi-verify.yml` 只读验包。

禁碰本机日常 MySQL，`evidence/` 只读。凭据、环境文件、临时与构建产物、本机绝对路径禁入 Git。临时产出放 `.local/`，`tasks/<任务>/` 仅留活跃专项，结项按权限清理。文档禁写一次性工单号。

[连接重建](docs/connection-reconstruction-research.md) D01–D13 与 Decode D01–D12 分开编号。[33 项永久取消](docs/后续未实现功能复盘-20261111.md)仅用户重开才讨论，未来保留不展开，新需求逐题 A/B 确认。
设计时必须提醒重议：

- `Table`/`Column` → [JSON_TABLE](docs/后续功能扩展讨论稿-20261111.md#json-table-revisit)
- `Column`/`Table`/`Database` → [sqlaero.sqlschema](docs/后续功能扩展讨论稿-20261111.md#python-rust-package-layout)
- 视图 → [JSON_DUALITY_OBJECT](docs/后续功能扩展讨论稿-20261111.md#json-duality-view-revisit)

## 环境、工件与复用

仓根用全局 `rustup`（`rust-toolchain.toml` 锁 Rust，`Cargo.toml` edition 2024）、Node 和 `source .venv/bin/activate`。Orca 由 `orca.yaml` 尝试准备隔离环境，缺失按[源码构建](README.md#build-from-source)建立。
`dist/` 不跨 worktree。比对父工作区时显式只读引用 `dist/local-development/LOCAL.json`，核提交、构建号与 SHA-256。
改依赖先批，精确锁版，用 `--locked`。`third-party/` 中 `[patch.crates-io]` 仅含 `pyo3`、`jiter`，`pythoncapi-compat` 供 `build.rs` 取 C 头。遇架构、上游或第三方阻碍停报，禁绕路补丁。

改 Python/Rust 源码必重编安装。快编 `maturin develop --release --locked -m crates/sqlaero-python/Cargo.toml` 后，切验包或恢复前清理 `python/sqlaero/*.so`。
正式验收用 `maturin build --release --locked` 装入 `.local/` 隔离环境，`python -I -B` 核 `sqlaero._sqlaero.__file__`与 SHA-256，禁设 `PYTHONPATH=python`。发布轮与 [`--features internal-probes` 探针轮](docs/testing.md#release-and-internal-probe-wheels)分目录、分环境、分报告。
删兼容或跨 ABI 须验 CPython 3.13/3.15 与 3.14t/3.15t，自由线程核启动、导入、实算三次 `sys._is_gil_enabled() == False`。

先复用 `crates/sqlaero-core/src/` 的 `memory.rs`、`pool.rs`、`session/cache.rs`、`transport/tls/materials.rs`、`transport::deadline`、`charset/`、`bind/`、`result/`、`json.rs` 与格式无关的 `sqlaero-transcode`。`error.rs` 由 `tools/error_catalog.py` 从 `data/error-catalog.json` 生成，禁手改。
`crates/sqlaero-python/src/` 优先用 `py_util.rs`、`config.rs`、`providers.rs`、`control.rs`、`errors.rs`、`errors/{saved,diagnostics}.rs`、`preview.rs`、`input/async_iterable.rs`、`ParameterSink`。
`.rs` 禁 `Py_3_1x` 分支，C 兼容集中于 `input/cpython_shim.c`。`target/{mysql,json}/` 禁 `unsafe`/`ffi`，`output/` 与 `reader.rs` 不依赖 `input/`，纯逻辑、中性与输出模块默认 `#![deny(unsafe_code)]`。

## 核心原则

[权威全文](docs/project-principles.md)与下列底线同号。

1. 同步与原生异步分轨共享纯 Rust 核心，Python 不复制状态机，探测不隐式导入可选包。
2. 依 MySQL 与冻结契约零回调前置校验，本地属性、远端显式方法，未传、`None`、空、零与 `False` 不混用。
3. 输入读一次真实值，按目标原生直写，结果按需物化，禁第二份类型白名单。
4. 远程默认验 TLS 链与主机，密钥不外泄，上传逐次授权，数据不作语法。
5. 会话只认已确认事实，旧结果保快照，回调前后重检，未知请求不自动重连或重放，执行不等于提交。
6. 本地与数据库异常分层，回调原错透传，普通清理不盖主因，新控制流不吞。
7. GIL/NoGIL 同源，借用须有主，峰值计额，分配用 `try_reserve` 与 `py_util` 可失败构造，禁 panic 跨 FFI。
8. 同连接冲突立报 `InterfaceBusyError`，游标独立，缓冲读取不占连接，取消不新增网络等待。
9. 反补丁，共享同义逻辑，同批删旧，兼容写退出条件，特化须有安全缺口或配对实测收益。
10. 正确性优先，公平配对并独立复测，禁特判基准、省校验或跨调用缓存答案。
11. 用独立预期验真包、失败与并发边界，核错误码、回调及发送次数，禁旧证据代签。

## 改动路由

命中取并集。[快反馈定向验](docs/testing.md#quick-checks)按风险选序，不能替代专项与总门禁。

| 改动面与必读契约 | 快反馈定向验 | 命中专项交付必跑项 |
|---|---|---|
| Rust 下沉、异步、探针[机检](docs/rust-boundary-and-typing-standards.md#machine-guards) | [纯洁与类型](docs/testing.md#quick-rust) | 核心、绑定按影响分轨验 |
| 底座与[资源硬顶](docs/rust-boundary-and-typing-standards.md#resource-bounds) | [分配与回收](docs/testing.md#quick-resources) | 受影响编解码与提供方边界测试 |
| 公开入口、`.pyi`、C shim [校验顺序](docs/python-boundary-extension-contracts.md#validation-order) | [参数与异步](docs/testing.md#quick-entry) | 绑定门禁，核 `build.rs` 与 Windows `Py_GIL_DISABLED` |
| [异常出口](docs/errors.md#one-propagated-primary-error)与[异步清理](docs/errors.md#async-pool-cleanup) | [异常守卫](docs/testing.md#quick-errors) | 隔离双库跑 `tests/test_confirmed_failure_boundaries.py` |
| [共享转码规范](docs/共享转码与Escape核心开发规范.md)、[类型表](docs/共享转码MySQL与JSON全类型输出对照表-20261113.md)、[Escape E01–E12](docs/python-boundary-extension-contracts.md#2-escape-输入类型的规则断言)、[Decode D01–D12](docs/python-boundary-extension-contracts.md#3-decode-结果类型的规则断言)、[查询交付](docs/python-boundary-extension-contracts.md#result-delivery) | [列式](README.md#columnar-results-and-field-decoding)、几何、向量 | 正例、边界、负例与隔离双库实测、纯洁门禁 |
| [三表达式](docs/后续功能扩展讨论稿-20261111.md#sqlfunction-escape-contract)与 [CustomEscape](docs/后续功能扩展讨论稿-20261111.md#custom-escape-contract) | 表达式、区间、回调 | 对应回归及 prepared 回归 |
| 错误码、[字符集](docs/charset-implementation-routes.md)、打包 | 同步注册表、`tools/charset_tables.py`、`pyproject.toml` 的 `tool.maturin.include`、`THIRD_PARTY_NOTICES.md` 与 `licenses/` | `python -I -B tools/error_catalog.py --check` 及 `tests/test_error_catalog.py`、`tests/test_release_artifacts.py`、`tests/test_charset_tables.py` |
| 性能 | 定位退步 | `python tools/benchmark.py list`，异步用 `tools/benchmark_async.py`，配对复测 |
| 文档与规范 | 查链接、锚点与单源 | 纯洁与制品门禁，改指令先加载 `agent-instruction-docs` 并跑 `audit_instructions.py` |

## 交付总门禁与停报

仓根按改动面跑全并核退出码 0，按[测试规范](docs/testing.md)启停独占双库、使用信号启动器并核跳过项。

- 核心跑 `cargo fmt --all --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings`（`crates/sqlaero-python/clippy.toml` 禁 `PyOnceLock`、`OnceLock::get_or_init`）。
  再跑 `python -I -B tools/test_hygiene.py verify-cargo --require-target sqlaero_core --require-target sqlaero_transcode --cmd cargo test -p sqlaero-core -p sqlaero-transcode --locked`。
- 绑定重编安装后跑 `pyright` strict、`python tests/_native_signal.py --pytest -q tests`，含公开类型正负样例，发布与探针分轨。PyArrow 无 Win-ARM64 轮，Polars 无 NoGIL 轮。
- 纯洁与制品跑 `python -I -B tools/test_hygiene.py check` 和 `python -m pytest -q tests/test_architecture_purity.py tests/test_release_artifacts.py`。保留 README 唯一 [JSON input guide](docs/shared-transcode-json.md) 链接与唯一可执行表达式示例。

公开 Rust 项文档与 `unsafe` 的 `// SAFETY:` 用英文。禁用 `#[allow]`、`# type: ignore` 绕检，例外仅 `#[expect(..., reason = "...")]` 或跨平台/ABI 的 `#[cfg_attr(..., expect(...))]`。人工查本地 `macro_rules!` 内 panic 与模块内层 `#![allow]`。
同步 API、`.pyi`、`__all__`、英文 docstring 与 `sqlfunc/sqlintv/sqltype` ↔ `sql_func/sql_intv/sql_type` 命名。

`tools/benchmark.py` 或 `tools/benchmark_async.py` 测量或隔离 MySQL 8.4/9.7 双库全测期间，同机禁并行编测。遇既有红灯、缺环境或夹具、权限不足立即停报受阻范围与已有证据，禁删断言或静默跳过。区分实跑、源码推断、未测与跳过，绑定 commit、wheel、ABI、SHA-256。
