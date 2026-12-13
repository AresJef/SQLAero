# SQLAero 项目核心开发指令

SQLAero 是 Python 同步 MySQL 客户端（Rust 原生核心 + PyO3 / C shim 边界），支持常规 GIL（CPython 3.12–3.15）与自由线程（3.14t/3.15t），目标服务器 MySQL 8.4 / 9.7。用户最新明确指令优先。

## 本机开发入口

本机直接使用全局 `rustup`（由 [rust-toolchain.toml](rust-toolchain.toml) 自动锁定 Rust `1.99.1` / edition `2024`）、Node 与 `source .venv/bin/activate`；新检出按 [README 构建说明](README.md#build-from-source) 建环境，Orca 新建 worktree 由 [orca.yaml](orca.yaml) 自动准备隔离 `.venv`。稳态离线基线包见 [LOCAL.json](dist/local-development/LOCAL.json)（同版本号按构建号与 SHA-256 区分）。改 Python 或 Rust 源码后须重编安装再验证：日常快编用 `maturin develop --release --locked -m crates/sqlaero-python/Cargo.toml` 时须知其会覆写当前环境并在 `python/sqlaero/` 落地 `.so`（切回验包或恢复基线前须清掉该 `.so`）；正式验收、验包与比对 `LOCAL.json` 时，统一用 `maturin build --release --locked` 打 wheel 装入 `.local/` 隔离环境，并以 `python -I -B` 核对 `sqlaero._sqlaero.__file__` 与 SHA-256（勿设 `PYTHONPATH=python`）。

| 路径 | 职责与边界 |
|---|---|
| `python/sqlaero/` | 公开 Python API 与 `.pyi` 类型存根 |
| `crates/sqlaero-core/` | 纯 Rust 协议、认证、TLS/压缩、词法、会话、内存池与结果解码 |
| `crates/sqlaero-transcode/` | 纯 Rust 格式无关共享转码核心 |
| `crates/sqlaero-python/` | PyO3 绑定、C shim（`build.rs` + `cpython_shim.c`）、输入适配、游标控制与最终对象构建 |
| `tests/`、`tools/`、`data/` | 测试（含 `tests/typechecking/`）、隔离 MySQL 夹具、错误码/字符集校验、基准与验包工具 |
| `third-party/` | `[patch.crates-io]` 本地补丁依赖（`pyo3`、`jiter`、`pythoncapi-compat`）；`Cargo.toml` 精确钉版本并带 `--locked`，非明确需求勿改 |

工作区落位：新专项放 `tasks/<任务>/`；临时产出入 Git 忽略的 `.local/`；`evidence/` 只读保留。

## 改动路由与验证门禁

| 改动面 | 必读契约 / 必同步项 | 必跑命令 |
|---|---|---|
| Rust 核心（`core`/`transcode`） | 核对 `memory.rs` 限额与核心约束 #2/#6 | `cargo fmt --all --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo test -p sqlaero-core -p sqlaero-transcode --locked` |
| Python 绑定 / 公开 API / C shim | 同步公开 API、`.pyi`、`__all__`、英文 docstring 与 Python↔Rust 命名对应（如 `sqlfunc`/`sqlintv` ↔ `sql_func`/`sql_intv`）；核对 `build.rs`（CPython 3.12–3.15、仅 3.14t/3.15t 自由线程、Windows `Py_GIL_DISABLED`）及多 ABI `#[cfg]`；读 [边界扩展契约](docs/python-boundary-extension-contracts.md) | 重编安装（见上）、`pyright`、`python -m pytest -q`（含 `tests/typechecking/`、`test_public_typing.py`）。删兼容或跨 ABI 改动按影响面验证下限 3.12 与自由线程 3.14t/3.15t，普通 3.13 smoke 不代签。远端跨平台、多运行时验证经授权走 `ci.yml` 的 `workflow_dispatch` |
| Escape / Decode 扩展（含 DataFrame、Arrow、几何/向量） | 落实 E01–E12 / D01–D12、GIL/NoGIL 所有权，兼顾平台轮缺口（PyArrow 无 Win-ARM64 轮、Polars 无 NoGIL 轮） | 正/边界/负例测试 + 隔离双库 MySQL 实测 + `tests/test_architecture_purity.py` |
| `sqlfunc` / `sqlintv` / `CustomEscape` | 守[七项硬条件](docs/后续功能扩展讨论稿-20261111.md#sqlfunction-escape-contract)与 [CustomEscape 契约](docs/后续功能扩展讨论稿-20261111.md#custom-escape-contract) | 对应表达式、区间、回调与 prepared 回归 |
| 错误码 / 字符集 / 打包 | 同步 `data/error-catalog.json`、`tools/charset_tables.py`、`pyproject.toml`（`tool.maturin.include`）、`THIRD_PARTY_NOTICES.md`、`licenses/` | `python tools/error_catalog.py --check`、`pytest tests/test_error_catalog.py tests/test_release_artifacts.py` |
| 性能优化 / 退步分析 | 不跳过必要工作、不特判基准或跨调用缓存答案；测量须遵循公平配对、统计稳定与独立复测口径 | `python tools/benchmark.py list` |

- **编译、类型与自由线程门禁**：公开 Rust 项文档与 `unsafe` 块的 `// SAFETY:` 须用英文，Python 代码兼容 3.12 strict；严禁加 `#[allow]` / `# type: ignore` 绕过门禁。Rust 合法例外仅用 `#[expect(..., reason = "...")]`（跨平台或多 ABI 用 `#[cfg_attr(..., expect(...))]`）。人工复核须留意本地 `macro_rules!` 体内 panic 与模块内层 `#![allow(..., reason = "...")]` 的 Clippy 覆盖边界。3.14t/3.15t 自由线程须核启动、导入、实算三次 `sys._is_gil_enabled()` 均为 `False`。
- **隔离数据库与信号**：真实 MySQL 必经 `tools/mysql_fixture.py prepare/stop` 启停双库（8.4 + 9.7，设 `SQLAERO_TEST_MYSQL_ROOT`、`SQLAERO_NATIVE_MYSQL=1`、`SQLAERO_TEST_CALLPROC_PREFIX`，全量 TLS 测试加 `environment` 导出）；信号测试用 `python tests/_native_signal.py --pytest -q tests`。行为断言须用独立预期，验具体错误码、回调/发送次数与真实结果。

## 跨模块核心约束

1. **规范优先。** 以 MySQL 规范与已定契约判正确，不为继承旧客户端加兼容补丁。
2. **共享 Rust 核心，Python 止于边界。** 纯 Rust 核心零 Python 依赖/回调；sync 与未来 async 复用核心；GIL/NoGIL 同源同义；可选包零隐式导入（懒探测 + 轻量 Protocol）；平台薄适配止于边界。
3. **类型契约唯一。** Escape 统一输出值语义与绑定结构，执行器不维护第二份 Python 类型白名单。
4. **原生直写、按需输出。** 参数直写当前请求缓冲，结果按 fetch 惰性物化，避免逐值 Python SQL 串与无必要整批中间树。
5. **准备与动态校验分界。** 配置/模板/列策略准备后复用、依赖变才刷新；循环内保留实际边界、NULL 与动态合法性检查。
6. **所有权与可失败内存安全。** 借用、扩容、GIL 切换与交接须有有效拥有者，允许必要复制，不破坏已交付值或旧快照；原生分配走受控内存池与 `try_reserve`，禁 `panic` 跨 FFI。
7. **执行权与游标隔离。** 同连接命令串行，冲突立报 `InterfaceBusyError`；各 Cursor 独立保护结果与读位，已缓冲本地读取不占连接租约。
8. **状态单一权威。** Rust 会话存已确认事实；新命令取当前上下文，已产结果保持执行时快照；严格区分未发送、已确认与未知。
9. **接口契约严格可预期。** 本地配置用属性赋值、远端用显式方法，不改进行中操作或旧结果；严格区分未提供、`None`、空串、`0`、`False`，禁模糊兜底与任意 `str()`。
10. **主因与真实执行事实。** 对外传播一个主异常，清理失败补诊断不覆盖主因；未确认≠未执行、执行≠已提交，绝不自动重连或重放未知请求。
11. **简洁演进与反补丁。** 外严内简，保留外部输入、NoGIL、OOM、信号与热路径护栏，消除同层重复实现、死分支与过期兼容。
    遇架构、上游或 `third-party/` 审批阻碍，先停报请示，严禁外挂进程哨兵或绕路补丁。
    兼容分支以 `pyproject.toml`（CPython 3.12–3.15、3.14t/3.15t）与 MySQL 8.4/9.7 为界，写明退出条件。
    替代现成安全 API 的手写特化或新增 `unsafe` 须集中于边界模块，说明安全 API 缺失的具体语义或相对通用路径的配对实测收益。

## 后续功能范围与讨论边界

- **有效规格**：[连接重建定稿](docs/connection-reconstruction-research.md)（D01–D13）、[共享转码规范](docs/共享转码与Escape核心开发规范.md) + [全类型对照表](docs/共享转码MySQL与JSON全类型输出对照表-20261113.md)、[边界扩展契约](docs/python-boundary-extension-contracts.md)、[三项表达式规格](docs/后续功能扩展讨论稿-20261111.md)、[未来功能归档](docs/后续未实现功能复盘-20261111.md)。
- **路线与讨论**：下批输出能力（DataFrame / Arrow / 几何向量解码）按[未来功能归档](docs/后续未实现功能复盘-20261111.md#deferred-outputs-20261127)当前进度接续；永久取消项不实现/不主动重提（除非用户重开）；“未来保留”不展开；新需求逐题 A/B 确认后定稿。
- **表模型与视图三项强制提醒**：设计 `Table`/`Column` 提醒重议 [`JSON_TABLE`](docs/后续功能扩展讨论稿-20261111.md#json-table-revisit)；设计 `Column`/`Table`/`Database` 提醒重议 [`sqlaero.sqlschema`](docs/后续功能扩展讨论稿-20261111.md#python-rust-package-layout)；设计视图提醒重议 [`JSON_DUALITY_OBJECT`](docs/后续功能扩展讨论稿-20261111.md#json-duality-view-revisit)。
- **权责与证据红线**：
  - **必须先请示**：改公开 API/兼容契约/验收标准；增升依赖；改安全/权限边界或超任务预算；删除目录（按精确路径）、覆盖/还原未提交改动，或执行 Git 写入（提交/还原/切分支/推送/打 tag）与发包。
  - **严禁**：提交私密凭据、`.runtime/`、`.env` 或本地临时产物进 Git；连本机日常 MySQL；改写 `evidence/`。
  - **实测证据**：结论须绑定当前构建与 ABI，保留失败记录、禁未实跑宣称通过或拿旧构建成绩代签；交付时严格区分实跑、源码推断、未测与跳过，并明示已知边界或待拍板项。
