# SQLAero 项目核心开发指令

SQLAero 是 Python 同步与原生 asyncio MySQL 客户端（Rust 原生核心 + PyO3 / C shim 边界），支持常规 GIL（CPython 3.13–3.15）与自由线程（3.14t/3.15t），目标服务器 MySQL 8.4 / 9.7。用户最新明确指令优先。

## 本机开发入口

本机直接使用全局 `rustup`（由 [rust-toolchain.toml](rust-toolchain.toml) 自动锁定 Rust `1.99.1` / edition `2024`）、Node 与 `source .venv/bin/activate`；新检出按 [README 构建说明](README.md#build-from-source) 建环境。Orca 新建 worktree 时由 [orca.yaml](orca.yaml) 尝试准备隔离 `.venv`。

Git 忽略的 `dist/` 不跨 worktree 共享，新检出无需离线基线清单 `dist/local-development/LOCAL.json`。比对父工作区时须显式只读引用该清单，按提交、构建号区分同版本构建并核验 SHA-256。

改 Python 或 Rust 源码后须重编安装再验证。日常快编、清理源码树扩展与正式隔离 wheel 的路径和 SHA-256 核验见[测试规范](docs/testing.md)。

| 路径 | 职责边界与稳定共享底座 |
|---|---|
| `python/sqlaero/` | 公开 Python API 与 `.pyi` 类型存根 |
| `crates/sqlaero-core/` | 纯 Rust 协议、认证、TLS/压缩、词法、会话与执行。共享 `memory.rs`（`Pool`/`Scope`/`Buffer` 限额）、`error.rs`（主因与错误码）、`charset/`、`bind/`、`result::{decode,geometry,vector}`、`json.rs`、`transport::deadline` |
| `crates/sqlaero-transcode/` | 格式无关的纯 Rust 原语，包括 `buffer` 检容写入、`scan` 便携 SWAR、`stack`、数值、十进制、日期与 UTF-8 处理 |
| `crates/sqlaero-python/` | PyO3 绑定。全体 `crates/sqlaero-python/src/**/*.rs` 均无小版本 `Py_3_1x` 分支，C 兼容逻辑留在 `input/cpython_shim.c` |
| 原生异步 | `python/sqlaero/_async_bridge.py` 与 `crates/sqlaero-python/src/{async_rt,async_bridge,async_connection,async_cursor,async_pool,async_transaction}.rs` |
| 绑定共享模块 | `providers.rs`（探测可选包时不隐式导入，保存执行期快照）、`control.rs`（信号、期限与回调重检）、`errors.rs`（`memory_error` 不另构诊断消息，`ErrorInfo` 提供错误快照）、`config.rs`（`Argument<'py>` 严格解析） |
| 输入与写端 | `input/` 适配输入，`target/{mysql,json}/` 禁用 `unsafe` 和 `ffi`，MySQL 经 `ParameterSink` 统一四个写端 |
| 输出与读取 | `output/`（含 `columnar/`、`geometry.rs`）与 `reader.rs` 不依赖 `input/`。新纯逻辑、中性与输出模块默认 `#![deny(unsafe_code)]` |
| `tests/`、`tools/`、`data/` | 测试（含 `tests/typechecking/`）、隔离 MySQL 夹具、错误码/字符集校验、基准与验包工具 |
| `third-party/` | `[patch.crates-io]` 仅含 `pyo3` 与 `jiter`，`pythoncapi-compat` 是 `crates/sqlaero-python/build.rs` 引用的 C 头文件目录。依赖精确钉版，使用锁文件加 `--locked`，非明确需求勿改 |

`tasks/<任务>/` 只存活跃专项，结项清理。禁止提交本机绝对路径或历史死计划。临时产出入 Git 忽略的 `.local/`，`evidence/` 只读保留。

## 改动路由与验证门禁

在仓库根目录激活隔离 `.venv` 后执行下表命令。`tools/test_hygiene.py` 提供 `check`、`self-test`、`verify-cargo`、`verify-junit`、`verify-nogil`。分层命令、环境变量与跳过规则以[测试规范](docs/testing.md)为准。

远端工作流须经授权触发。`ci.yml` 跑轻量原生探针，`gil-nogil-validation.yml` 跑全量 40 路构建与验包，`release.yml` 手动发布（必传 `build_run_id` 与 `expected_sha`），`pypi-verify.yml` 独立只读核验 PyPI 包。

| 改动面 | 必读契约 / 必同步项 | 必跑命令 |
|---|---|---|
| Rust 核心（`core`/`transcode`） | 核对 `memory.rs` 限额与核心约束 #2/#6 | `cargo fmt --all --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、按[离线测试](docs/testing.md#offline-layers)用 `verify-cargo` 验收两包 |
| Python 绑定 / 公开 API / C shim | 同步公开 API、`.pyi`、`__all__`、英文 docstring 与 Python↔Rust 命名对应（如 `sqlfunc`/`sqlintv`/`sqltype` ↔ `sql_func`/`sql_intv`/`sql_type`）。优先复用 `py_util.rs`、`config.rs`、`providers.rs`，新纯逻辑、中性与输出模块默认 `#![deny(unsafe_code)]`。核对 `build.rs`（CPython 3.13–3.15、仅 3.14t/3.15t 自由线程、Windows `Py_GIL_DISABLED`）及多 ABI `#[cfg]`；读 [边界扩展契约](docs/python-boundary-extension-contracts.md) | 重编安装（见上）、`pyright`、`python -m pytest -q`（含 `tests/test_async_*.py`、`test_public_typing.py` 与 `tests/typechecking/` 下的 `async_positive.py`、`async_negative.py.txt`）。删兼容或跨 ABI 改动按影响面验证下限 3.13、上限 3.15 与自由线程 3.14t/3.15t，单一普通 3.13 GIL smoke 不能替代多 ABI 与自由线程验证。 |
| Escape / Decode 扩展（含 DataFrame、Arrow、几何/向量） | Escape 写回守 E01–E12、[共享转码规范](docs/共享转码与Escape核心开发规范.md)与[全类型对照表](docs/共享转码MySQL与JSON全类型输出对照表-20261113.md)。解码与列式输出守 Decode D01–D12、[查询交付契约](docs/python-boundary-extension-contracts.md#result-delivery)、[README 列式/解码说明](README.md#columnar-results-and-field-decoding)与 [`_sqlaero.pyi`](python/sqlaero/_sqlaero.pyi)。两者均落实 GIL/NoGIL 所有权，兼顾平台轮缺口（PyArrow 无 Win-ARM64 轮、Polars 无 NoGIL 轮） | 正/边界/负例测试 + 隔离双库 MySQL 实测 + `python -m pytest -q tests/test_architecture_purity.py` |
| `sqlfunc` / `sqlintv` / `CustomEscape` | 守[七项硬条件](docs/后续功能扩展讨论稿-20261111.md#sqlfunction-escape-contract)与 [CustomEscape 契约](docs/后续功能扩展讨论稿-20261111.md#custom-escape-contract) | 对应表达式、区间、回调与 prepared 回归 |
| 错误码 / 字符集 / 打包 | 核对[字符集实现路线](docs/charset-implementation-routes.md)，同步 `data/error-catalog.json`、`tools/charset_tables.py`、`pyproject.toml`（`tool.maturin.include`）、`THIRD_PARTY_NOTICES.md`、`licenses/` | `python tools/error_catalog.py --check`、`python -m pytest -q tests/test_error_catalog.py tests/test_release_artifacts.py` |
| 性能优化 / 退步分析 | 不跳过必要工作、不特判基准或跨调用缓存答案；测量须遵循公平配对、统计稳定与独立复测口径 | `python tools/benchmark.py list` |
| 文档与规范改动 | 保持单一权威来源、零死链，保留 `README.md` 中唯一的 [JSON input guide](docs/shared-transcode-json.md) 链接与唯一可执行表达式示例 | `python -m pytest -q tests/test_architecture_purity.py tests/test_release_artifacts.py` |

- **编译、类型与自由线程门禁**：公开 Rust 项文档与 `unsafe` 块的 `// SAFETY:` 须用英文，Python 代码兼容 3.13 strict；严禁加 `#[allow]` / `# type: ignore` 绕过门禁。Rust 合法例外仅用 `#[expect(..., reason = "...")]`（跨平台或多 ABI 用 `#[cfg_attr(..., expect(...))]`）。人工复核须留意本地 `macro_rules!` 体内 panic 与模块内层 `#![allow(..., reason = "...")]` 的 Clippy 覆盖边界。3.14t/3.15t 自由线程须核启动、导入、实算三次 `sys._is_gil_enabled()` 均为 `False`。
- **隔离数据库与信号**：按[测试规范](docs/testing.md)启停独占双库并使用信号启动器。行为断言须用独立预期，验具体错误码、回调/发送次数与真实结果。

## 跨模块核心约束

1. **规范优先。** 以 MySQL 规范与已定契约判正确，不为继承旧客户端加兼容补丁。
2. **共享 Rust 核心，Python 止于边界。** 纯 Rust 核心零 Python 依赖/回调；sync 与原生 async 共用核心；GIL/NoGIL 同源同义；普通导入、输入探测与选择器识别不隐式导入可选包，显式输出按契约在发 SQL 前按需加载，CALL 映射首次读取特例见查询交付契约；平台薄适配止于边界。
3. **类型契约唯一。** Escape 统一输出值语义与绑定结构，执行器不维护第二份 Python 类型白名单。
4. **原生直写、按需输出。** 参数直写当前请求缓冲，结果按 fetch 惰性物化，避免逐值 Python SQL 串与无必要整批中间树。
5. **准备与动态校验分界。** 配置/模板/列策略仅在拥有者、输入范围与上下文仍有效时复用已验证事实，依赖变化时才刷新；循环内保留实际边界、NULL 与动态合法性检查。
6. **所有权与可失败内存安全。** 借用、扩容、GIL 切换与交接须有有效拥有者，允许必要复制，不破坏已交付值或旧快照；原生分配走受控内存池与 `try_reserve`，禁 `panic` 跨 FFI。
7. **执行权与游标隔离。** 同连接命令串行，冲突立报 `InterfaceBusyError`；各 Cursor 独立保护结果与读位，已缓冲本地读取不占连接租约。
8. **状态单一权威。** Rust 会话存已确认事实；新命令取当前上下文，已产结果保持执行时快照；严格区分未发送、已确认与未知。
9. **接口契约严格可预期。** 本地配置用属性赋值、远端用显式方法，不改进行中操作或旧结果；严格区分未提供、`None`、空串、`0`、`False`，禁模糊兜底与任意 `str()`。
10. **主因与真实执行事实。** 对外传播一个主异常，清理失败补诊断不覆盖主因；未确认≠未执行、执行≠已提交，绝不自动重连或重放未知请求。
11. **简洁演进与反补丁。** 消除同层重复实现、死分支与过期兼容。

    - **共享优先、删除冗余。** 改动前先查共享底座地图与已有实现。语义、所有权、错误顺序与依赖方向相同时，优先提取紧凑共享原语或类型化 Rust 枚举。禁跨模块复制微调、传字符串化异常哨兵或堆叠无实质转发层。
    - **外严内简。** 守住外部输入、第三方回调前后重检、NoGIL 所有权、OOM/`try_reserve`、信号、期限与实测热路护栏。边界已验证并冻结为 `Geometry`、`Vector`、`ColumnarPlan`、`Context` 等强类型 Rust 不变量的事实，只在同一有效期内免重复判断。仍检查写端目标能力、动态限额、回调与期限，禁层间冗余兜底或新旧双轨并存。
    - **克制手写特化。** 优先用标准库、已有 crate 与 `py_util.rs` 可失败构造，生产路径禁绕过 `py_util` 调用会因 OOM panic 的 PyO3 构造器。手写特化、C shim 或新增 `unsafe` 必须集中于边界模块，并说明安全 API 缺失的具体语义或提供相对通用路径的配对实测收益。
    - **清除包袱、不打补丁。** 兼容分支以 `pyproject.toml`（CPython 3.13–3.15、3.14t/3.15t）与 MySQL 8.4/9.7 为界，写明退出条件。遇架构、上游或 `third-party/` 阻碍先停报请示，严禁外挂进程哨兵或绕路补丁。特性交付或重构须同批删净被替代路径、过时状态声明与死链接，文档禁写一次性工单编号。

## 后续功能范围与讨论边界

- **有效活规格**：[共享转码规范](docs/共享转码与Escape核心开发规范.md) + [全类型对照表](docs/共享转码MySQL与JSON全类型输出对照表-20261113.md)、[边界扩展契约](docs/python-boundary-extension-contracts.md)、[三项表达式规格](docs/后续功能扩展讨论稿-20261111.md)、[字符集实现路线](docs/charset-implementation-routes.md)、[Rust 边界与类型规范](docs/rust-boundary-and-typing-standards.md)。
- **历史定稿基线**：[连接重建定稿](docs/connection-reconstruction-research.md) 的连接内核 D01–D13 与边界契约 Decode D01–D12 分属两套编号。
- **未来范围与永久取消护栏**：见[未来功能归档](docs/后续未实现功能复盘-20261111.md)。永久取消项不实现/不主动重提（除非用户重开）；“未来保留”不展开；新需求逐题 A/B 确认后定稿。
- **表模型与视图三项强制提醒**：设计 `Table`/`Column` 提醒重议 [`JSON_TABLE`](docs/后续功能扩展讨论稿-20261111.md#json-table-revisit)；设计 `Column`/`Table`/`Database` 提醒重议 [`sqlaero.sqlschema`](docs/后续功能扩展讨论稿-20261111.md#python-rust-package-layout)；设计视图提醒重议 [`JSON_DUALITY_OBJECT`](docs/后续功能扩展讨论稿-20261111.md#json-duality-view-revisit)。
- **权责与证据红线**：
  - **必须先请示**：改公开 API/兼容契约/验收标准；增升依赖；改安全/权限边界或超任务预算；删除目录（按精确路径）、覆盖/还原未提交改动，或执行 Git 写入（提交/还原/切分支/推送/打 tag）与发包。
  - **严禁**：提交私密凭据、`.runtime/`、`.env` 或本地临时产物进 Git；连本机日常 MySQL；改写 `evidence/`。
  - **实测证据**：结论须绑定当前构建与 ABI，保留失败记录、禁未实跑宣称通过或拿旧构建成绩代签；交付时严格区分实跑、源码推断、未测与跳过，并明示已知边界或待拍板项。
