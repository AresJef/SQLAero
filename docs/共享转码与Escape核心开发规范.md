# SQLAero 共享转码与 Escape 核心开发规范

创建于 2026-11-14，最近维护于 2026-12-16（Asia/Shanghai）。本文是**本板块的核心开发规范与扩展契约**。源码、安装包与运行验收状态见项目台账和对应产物的报告。

<a id="paired-specs"></a>
## 1. 本文件与全类型表必须成对使用

本板块的日常开发、审查和后续扩展，从以下两份文件进入。两份文件放在同一 `docs` 目录，各自只有一个维护版本，不复制第二份类型表。

| 文件 | 唯一职责 | 使用方式 |
| --- | --- | --- |
| **本文：核心开发规范** | 说明架构、职责、读取／写出契约、统一性、安全、性能与扩展方法；归纳当前已确认的共同规则 | 判断一个实现是否遵守本板块的核心设计，以及新增能力应该修改哪一层 |
| **[MySQL与JSON全类型输出对照表](共享转码MySQL与JSON全类型输出对照表-20261113.md)** | 保留每个具体输入类型的准入、真实子类、普通／特殊值、结构、错误和可复现验收示例 | 判断某个输入在 MySQL 与 JSON 下究竟应该输出什么，不能以本文的概括代替逐类型边界 |

架构与共同规则沿用已批准的共享转码与 JSON 输入定稿，逐类型决定见配套的全类型表。整理时对照表包含 **114 个目录条目、985 条类型示例**；数字用于核对本次文档身份，不是永久限制，未来增补必须按真实内容更新。

**共同权威规则：** 用户最新明确决定优先；随后核对已批准修订和有效项目契约。最终讨论稿仅作历史出处，下文对应章节号用于追溯。本文与对照表是相互补充的规格，不能机械规定“某份文件永远压过另一份”。发现冲突时追查决定来源，不能用现有代码、旧测试或历史“已通过”反向修改要求。新增真正的行为选择须先确认；能由既定规则明确推导的纠错直接原位同步。

本文区分两类内容：第2–4、9–11节主要规定长期架构与工程原则；第5–8、12节同时记录**当前版本**的结构、格式、范围及门槛。深度数字、类型目录和阶段排除项可经明确决定修改，不把它们误写成永远不可改变的架构规律。细项定位见第13节。

项目级约束继续以[项目核心开发指令](../AGENTS.md)为准。本文细化其中与本板块有关的要求，不建立另一套状态、错误、执行或预算权威。

<a id="priorities"></a>
## 2. 目标与优先级

**一句话目标：安全、准确地读取一次 Python 实际数据，以统一原生契约交给选定目标，直接写出该目标需要的结果；新增来源不扩散到执行器，新增目标不复制 Python 读取体系。**

准确性、GIL／NoGIL 安全和已确认语义是前提。在此前提下，优先级为：

1. **先落实共享架构。** 这是独立架构重构，允许重写受影响的旧接口，不能以改动少为由永久保留错误边界或双重链路；也不扩大为无关网络／事务系统重写。
2. **在该架构内实现非常高的性能。** 完整迁移合格快路，以实际数据证明代价和收益。不能为形式统一、少几行代码或更漂亮的抽象放弃有价值的专用实现。
3. **在前两项成立后尽可能精简。** 消除被替代路径、重复判断和无收益的中间层，使维护集中；安全检查和有证据的快路不是应删的冗余。

这三个目标不能互相替代：架构完成不等于提速，代码可运行不等于符合规格，测试全绿不等于语义正确，代码更短不等于更安全。优化不得改变数据、跳过必要工作、识别基准特殊输入或缓存跨调用答案来制造收益。

<a id="architecture"></a>
## 3. 架构与稳定接合边界

### 3.1 各层职责

| 层 | 应当负责 | 不应承担 |
| --- | --- | --- |
| **共同 Python 输入适配，位于 PyO3 绑定边界** | 实际类型／provider 识别，模块／解释器拥有的缓存，安全读取基类实际存储，必要来源协议，拥有与来源位置 | SQL 模板、会话政策、JSON 标点、第二份目标私有 Python 类型目录 |
| **独立内部 Rust library crate** | 无 Python 对象的原生值／结构契约、通用算法、适用写出原语及进度／失败事实 | PyO3 对象、Python 回调、MySQL 会话／网络、对具体目标实现的反向依赖 |
| **MySQL 目标** | 独立准入、值政策、根／行绑定；text 字面量与 prepared 参数的各自编码；消费既有连接上下文 | 再识别 Python 类型，遍历 JSON 内部对象，按输入类型伪造结果字段类型 |
| **JSON 目标** | 独立准入、值与 key 映射、结构和格式；Rust JSON writer | 数据库 I/O、Connection 字符集／SQL mode、任意对象 fallback、SQL 原始片段 |
| **两个出口及其绑定** | `json_dumps` 生成最终 Python bytes；`JSON(...)` 的原生 JSON 文本作为一个 MySQL 文本参数接入 | 为复用公共函数而让 SQL 内部先产生 Python str／bytes，再读回 Rust |
| **既有操作控制与执行链** | 权威生命周期、实际操作期限、网络请求、会话事实、执行前缀、原异常与诊断交付 | 新建转码专用状态权威，逐 Python 类型适配执行或错误溯源 |

内部 library crate 属于同一 Cargo workspace，不是另一个 PyPI 包，不要求每种格式各建 crate，也不新增公共插件体系。具体 crate 名、trait 签名与文件数量由实施按上述边界决定。

```mermaid
flowchart TD
    P["Python 输入"] --> A["共同输入适配：识别、读取、拥有"]
    A --> N["共同原生值／结构／有界块"]
    N --> M["MySQL 准入与值政策"]
    N --> J["JSON 准入与值政策"]
    M --> MW["text／prepared writer"]
    J --> JW["Rust JSON writer"]
    W["共同缓冲、扫描、数字与边界原语"] -.-> MW
    W -.-> JW
    MW --> R["既有 Rust 请求／执行链"]
    JW --> B["json_dumps：最终 UTF8 bytes"]
    JW --> T["JSON 包装：原生 UTF8 文本"]
    T -->|"一个文本数据参数"| M
```

图中的两目标是选择关系：普通 MySQL 输入不额外运行 JSON；公共 JSON 不运行 SQL。`JSON(...)` 才需要 JSON 序列化及 SQL 参数编码两种不同工作，不能为追求“只写一次”省略其中一层。

**当前物理模块落位与硬边界（三板块单向依赖）**

- **顶层共享基础设施**位于 `crates/sqlaero-python/src/`，包括执行与回调控制 `control.rs`、Python 通用操作 `py_util.rs`、共享类型 `types.rs` 和集中构造内部状态错误（`internal_state`）的 `errors.rs`。`preview.rs` 生成有界 Escape 预览，`errors/saved.rs` 保存有界失败事实，`errors/diagnostics.rs` 构造不可变错误快照。`config.rs` 严格解析配置、路径与 TLS 材料，`connect_options.rs` 解析连接关键字并封装可复用的不可变配置。`providers.rs` 负责可选包探测与执行期输出 API 快照，`vector.rs` 持有显式 Vector 标量。结果与输出层的 `output.rs`、`output/columnar/`（列构造与桥接）、`output/geometry.rs`、`reader.rs`／`reader/`、`call_output.rs`、`metadata.rs` 与上述 `errors/diagnostics.rs` 均零依赖 `input/`。
- **原生异步边界**同在绑定层。`async_connection.rs`、`async_cursor.rs`、`async_transaction.rs` 和 `async_pool.rs` 分管连接、游标、事务与池。`async_bridge.rs` 将 Python 输入与结果交付留在事件循环上，只有原生请求进入 `async_rt.rs` 管理的执行器。
- **左翼只读工具箱**位于 `crates/sqlaero-python/src/input/`，通过 `cpython_shim.c` 和 `integer.rs`、`unicode.rs`、`temporal.rs`、`decimal.rs`、`dict.rs`、`sequence.rs` 读取 Python 值。`async_iterable.rs` 分阶段检查根参数，拒绝异步可迭代输入。通用来源、标量和记录读取由 `scalar_source.rs`、`primitive.rs`、`record.rs` 等承接。`numpy/`、`pandas/`、`arrow/`、`polars.rs` 的适配器通过 `cell.rs` 的 `ProviderSink` 与 `NativeError` 交付数据与错误，包括适用的 `ChunkRef` 和 `TextReference`。换包时的当前行保留已迁到 MySQL 写端的 `rollover.rs`。输入层零 `sqlaero_core`、零 `target::`、零 `crate::output`、零 `RefCell`、零目标包装器，Rust 源码无小版本 `#[cfg(Py_3_1x)]` 分支，`PY_VERSION_HEX` 仅用于 C shim 中的 3.14t 兼容分支，`PyDict_Next` 只允许出现在 C shim 中。
- **中枢格式无关转码核心**位于 `crates/sqlaero-transcode/`，提供 `ScalarRef`、`ChunkRef`、`Validity`、`DecimalDigits`、`Consumer`、`StackBuf`、`scan.rs` 的通用便携 `u64` SWAR 扫描原语，以及共享数字和日期原语。中枢零 Python／PyO3 依赖、零 MySQL／JSON 规则或目标专用投影。`scan_mysql_text` 和 `scan_json_text` 已分别迁回 `sqlaero-core` 的 `charset/codec.rs` 与 `json.rs`。
- **右翼 MySQL 写端**以 `crates/sqlaero-python/src/target/mysql.rs` 为入口，按 `mysql/` 下的 `binding.rs`、`rollover.rs`、`command.rs`、`text.rs`、`json.rs`、`column.rs`、`sql_func/`、`sql_intv.rs`、`sql_type.rs`、`custom_escape.rs`、`scalar.rs`、`sink.rs`、`cell.rs`、`probe.rs` 等模块处理 MySQL text／prepared 准入、编码与换包。`sink.rs` 的 `ParameterSink` 统一参数写入。连接字符集与 `NO_BACKSLASH_ESCAPES` 属于 MySQL 写端。
- **右翼 JSON 写端**以 `crates/sqlaero-python/src/target/json.rs` 为入口，与 `json/` 下的 `keys.rs`、`output.rs`、`source.rs` 和 `wrapper.rs` 共同负责 JSON 准入、键处理及 UTF-8 写出，零 MySQL 依赖。两个写端各自持有目标策略及缓存，均零 `unsafe`、零 `pyo3::ffi`、零 `Py_GIL_DISABLED`、零 `with_critical_section`。`json/output.rs` 定义 `Utf8Sink`。独立 `json_dumps` 使用 `BufferedSink` 缓冲 UTF-8 输出。绑定 `JSON(...)` 时，`mysql/json.rs` 的 `MysqlUtf8Sink` 按连接编码核算包预算，在满足分段条件的 `utf8mb4` 路径上流式写入 `ParameterSink`，其余路径按完整文本编码。
- **纯 Rust 写出支撑**位于 `crates/sqlaero-core/src/`。`bind/scalar.rs` 和 `bind/temporal.rs` 实现 MySQL 标量与时间投影。`json.rs`／`json/` 负责 JSON 写出，零 `crate::` 引用。`charset/codec.rs` 处理连接编码与文本转义，`charset/` 零 `crate::bind` 依赖。

[架构纯洁门禁](../tests/test_architecture_purity.py)检查共享转码、输入读取与透明解包、可选包探测、结果与输出、JSON 和 MySQL 写端的依赖边界，以及核心 JSON 与字符集解耦。检查还覆盖 Python ABI 条件分支、公开 Python 代码的类型忽略注释和开发文档源码路径。

### 3.2 共同核心交付事实，目标决定含义

共同读取保留实际值与必要结构事实：整数幅值／符号，浮点真实二进制值，Decimal 系数／符号／指数／scale，日历字段或 ticks／单位／倍率／精度／实际时区事实，顺序／轴／shape／字段序／键值，dtype、缺失来源，以及安全有效的长度、拥有和借用边界。

**共同层不预先套目标政策：** 不先按 MySQL 截断精度、转 UTC、平均换算期间、丢弃字典键或把非有限值变为 NULL；也不先把一切变成 JSON 形状。读取只取得本次目标实际需要的事实，MySQL 不因 JSON 需要名字而承担无用的名称转换。真实缺失的识别与“不读取无效 payload”仍是共同安全事实。

目标对来源明确准入并映射，不能因某种原生类别已有 writer 就自动开放所有 Python 来源。已有共同契约能表示的新来源通常只需增加读取及目标许可／映射；确实新增语义时才扩展原生契约和对应 writer。已有可靠来源事实足以判定目标拒绝时，先拒绝，不提前运行无用协议或昂贵转换；为确认真实来源／schema 必需的安全访问仍须执行。

### 3.3 即时消费与原生直写

- 原生值、栈上事实、结构事件或有界块交给选定目标即时消费，不强制建立整批通用值树、逐值持久中间对象或另一套 Python 容器。
- MySQL text／prepared writer **直接消费新共同契约**，撤掉被替代的旧 `ValueRef／ValueSink` 必经接合接口；复用其合格算法，不把“复用”解释成旧结构必须永久保留。
- 共同基础可复用容量检查、缓冲追加、适用扫描／数字／日历算法；MySQL 和 JSON 保持各自 writer，不合成一个到处判断格式的多模式 writer。
- 常用值的格式和宽度已由适用目标的规则确定时，优先将已知字节直接写入目标缓冲区。可以一次安全确认完整跨度时，合并逐字段通用格式化、容量检查和追加。整体检查仍须覆盖实际输出宽度、分配失败、边界诊断及发布原子性，宽值和长工作继续按各自的有界规则处理。
- 目标预选，热点静态分派优先；必要动态边界允许保留。以真实内联、代码体积和测量判断，不把消灭 `dyn` 当目标。
- 根策略、schema 和当前可知布局可准备复用；小标量保持直接路径，不为每次调用构造复杂布局，不预扫未来行或提前触发其协议。
- 必要的当前元素拥有、局部复制、prepared 长度缓冲、失败原子性缓冲及最终 Python 输出分配均允许。禁止的是无必要中转，不是所有复制；“即时”不等于裸借用，“原生”不等于绝对零复制。
- 调用入口传入既有操作的轻量控制视图／明确参数，遍历状态局部拥有；不让所有调用强制经过独立 `TranscodeSession` 驱动，不为共享能力新增第二套状态或期限。

<a id="source-contract"></a>
## 4. Python 类型接入的唯一规则

### 4.1 识别一次，读取真实基值

已准家族的真实子类使用**受支持基类的实际存储和值**；不因覆写 `__int__`、`__index__`、`__float__`、`__str__`、`__bytes__`、迭代、下标、展示或 provider 访问属性而改用另一套值。不能先调用覆写转换，再声称结果仍是原值；也不为取得替代值先构造一个基类副本。真实基类规则同样适用于 MySQL 与 JSON。

此规则不是接收任意鸭子类型：必须是真实来源，具有合格、可安全访问的基类存储。`__class__` 伪装、仅有同名方法／导出接口、未知 dtype 或任意 `__index__` 对象不会因此自动准入。家族内已获准真实子类不逐个登记；provider 是否真的允许构造实例、版本和存储资格仍须验证。

必要的 `tzinfo`、合法 provider 导出等协议沿各自契约调用，受第9节统一保护；“不执行改值覆写”不等于取消必要协议。`struct_time` 六分量／实际偏移的已准整数协议是明确特例，不能推广成所有配置或来源自动 `int()`。公开 `many／itemize／allow_nan` 等严格 bool，与数据值的真实子类支持是两回事。

不为未知对象兜底 `str()`、遍历任意 iterable、调用任意 JSON 方法、猜编码或隐式安装 provider。基础类型不强制导入 NumPy／Pandas／Arrow／Polars。

### 4.2 实际存储与物理包装

来源已发生的构造、溢出、padding、精度或单位变化不能靠记住用户最初的表达式恢复。应先核对实际实例、值、dtype、单位、倍率、shape、字段和版本，再决定预期。源库构造失败、本库输入拒绝、MySQL 执行失败是三类不同事实。

slice／stride／endian／offset／view／mask／dictionary／chunk／Object 不另造值政策：在合格存储和目标许可内还原同一逻辑叶值，再由目标统一写出。不能为了统一先把所有来源转 Arrow、Python list、DataFrame 或完整树；原生 typed／C Data 快路按契约迁移，必要局部复制保留。

### 4.3 缺失识别先后次序

1. 先确认真实来源、合格 schema、拥有／长度／shape 等必要安全条件。外层 mask／validity 已表明缺失时，不读取无效 payload。
2. 对已识别的 NumPy `datetime64／timedelta64` 安全存储，取得实际有效 ticks 后，**先识别源 NaT，再检查仅适用于有限值的单位和正倍率**。NaT 的 ps／fs／as／generic／零倍率元数据特例，标量和数组均按表保留；SQL NULL、JSON null，`allow_nan=False` 也不拒绝真正缺失。
3. 有限 ps／fs／as／generic／零倍率值仍拒绝。混合数组不能因前项 NaT 掩盖后项不支持的有限值。例外不放开 complex、JSON binary、未知 schema 或未准来源；Arrow 有效最小整数不冒充 NumPy NaT。

完整校验顺序和 fixture 见[全类型表](共享转码MySQL与JSON全类型输出对照表-20261113.md)对应类型及补充五。空／全 null 不能把未支持 schema 变为支持；父 null 也不能令程序读取无效子值。

### 4.4 完整名称是值事实，不能用 C 字符串猜长度

JSON 实际需要对象 key 时取得**带长度的完整名称**，包含内嵌 NUL，按实际位置／嵌套路径与原生值对应。Arrow C Data 的 `ArrowSchema.name` 本身不能独立证明 NUL 后内容完整；应结合合法来源能力取得名字，稳定 schema 可在本次调用准备复用，值仍走合格原生／C Data 快路。MySQL 位置路径不额外做 JSON 名称处理，也不为此强制 Polars 依赖 Python PyArrow。

`"a\0x"` 与 `"a\0y"` 是不同名称，正确 JSON 是 `[{"a\u0000x":7,"a\u0000y":8}]`，不能截断、覆盖或错误判重。表格与嵌套 Struct 一致；真正重复名必须报错。只对实际输出对象的名称做 JSON key 校验：零行表、不输出子对象的父 null 不做无用转换；零字段有效记录为 `{}`，安全与 schema 检查不取消。

来源是否允许这样的构造按真实 provider／版本确认；无法安全取得完整名字时保留证据并处理该具体边界，不能静默拒绝全部 NUL 名称或改读不稳定私有内存。来源边界和完整名称 fixture 见[全类型表](共享转码MySQL与JSON全类型输出对照表-20261113.md)的完整字段名条款和补充五。

<a id="uniformity"></a>
## 5. “统一”必须有准确的比较单位

判断统一前，先固定：**逻辑类型、实际值及保留的精度／表示、结构角色、目标与选项，以及 MySQL 的有效编码／会话条件。** 同一条件下的等价来源应沿同一映射；不同条件不能为了表面相同强制改值。

| 应统一的内容 | 必须保留的差异 |
| --- | --- |
| 同类实际整数、浮点、Decimal、日期／时间／时长、文本和缺失的目标政策 | f32 的 0.1 与 f64 的 0.1 可能不是同一精确二进制值；Decimal 的 1.20 与 1.2 表示不同 |
| 根／嵌套／Object／表格单元／mask／dictionary／chunk／合格真实子类中的同一叶值 | 根绑定角色与嵌套值不同；一维系列、单条记录、真正二维表格不同 |
| 同一目标内的准确值和结构规则；MySQL text／prepared 共用值政策 | MySQL 与 JSON 语法不同；text／prepared 线协议、服务端表达式元信息及最终 Python 类型可不同 |
| 固定时长按实际时长一致；同类日期时间按实际精度处理 | 日历 Y／M 期间不是固定秒；普通 Date 不是 datetime64[D]；独立 Time 不是 Duration |
| 同类具名记录字段对象与一维值数组规则 | `struct_time` 是十一字段对象，普通九元 tuple 是数组；dict 与 dict_items 各自保留含义 |

共同读取事实、根／行规划、目标格式、服务端执行／返回元信息是四个不同层次。输出表中的 MySQL 值片段不是数据库最终存储值，JSON 文档中的完整数值也不保证 MySQL 原生 JSON 能无损保存。不能按原入参伪造响应类型，不能为统一结果表面类型暗加 SQL CAST／改写；既已批准的二进制值编码等必要表示继续按原契约使用。

客户端负责安全访问、准确编码、参数／模板匹配及已确认本库政策；字段类型、低 fsp、列范围、SQL mode、表达式转换和服务器最终接受情况交 MySQL。不能以“交服务器”为由取消客户端安全边界，也不自建一套未经批准的服务器字段校验。普通 str、bytes、SQL 模板、已生成 JSON 文本不按内容猜成数值／时间／结构再改写。

<a id="layout"></a>
## 6. 当前结构与根／行契约

### 6.1 MySQL：结构事实与 many／itemize 分离

| 根角色 | `many=False` | `many=True` |
| --- | --- | --- |
| 标量、`struct_time`、显式单值包装、普通 0D 数组值 | 一个值 | 仍一个值 |
| 一条 record／有字段 void／结构化 0D，以及 tuple／namedtuple 的根字段序列 | 顶层各字段形成一行参数 | 各顶层字段分别进入共同单行解释 |
| 普通一维序列、Series／Index／独立数组、已准一维记录／Struct 系列 | 外层元素共同组成一行；记录元素保留结构参数 | 每个外层元素分别进入共同单行解释 |
| 真正二维数组、DataFrame、Arrow Table／RecordBatch | 按实际行列形成批次 | 相同，不能抹掉天然行列 |
| 映射、视图、集合 | 按既定 values／keys／items 投影或实际顺序形成一行 | 对该外层元素逐一做共同单行解释 |

**单行解释只展开一层：** 标量／父 null 为一个参数，合法 record／Struct 按字段序，合法行容器按位置，dict 按 values。行内字段再有结构时保留为该字段的复合值，不递归摊平成更多列。父 null 的一个 NULL 与有效记录的多个 null 字段不能互换。占位符仍按实际宽度检查，不补列、不删行、不修 SQL。

例如实际两条 `(7,"ab")、(8,"cd")` 的一维记录序列，MySQL helper 在四组合下分别为：

| many／itemize | `escape` 的公开 Python 形状与内容 |
| --- | --- |
| False／True | `("(7,'ab')", "(8,'cd')")` |
| True／True | `[("7", "'ab'"), ("8", "'cd'")]` |
| False／False | `"((7,'ab'),(8,'cd'))"` |
| True／False | `["(7,'ab')", "(8,'cd')"]` |

`itemize` 只控制行内拆分，不吞掉真实批次外层。根标量 helper 始终 str；单字段标量行的公开形式按已有规则可为 str，不能从公开字符串反推内部位置数。单条 record 的 `many=True` 与 `[record]` 的 `many=True` 是不同根角色。NumPy 结构化 1D、Arrow StructArray、Polars Struct Series 都是一维记录序列，不是因存在字段就自动变成 DataFrame。

普通 0D Object 保留一个值的边界，内部装容器也不重新规划根参数；应用显式取出 `box[()]` 后作为新根才另做规划。JSON wrapper 同样始终一个值。当前 MySQL 普通数组接收 0D／1D／2D，结构化数组接收 0D／1D；更高维不静默展平。JSON 的轴规则独立。

**空输入是绑定语义，不能只改显示：** 空根序列在 False／True 下为一行零参数 `()`，False／False 下为一个空结构片段 `"()"`；空根批次在 True 下为 `[()]`，遵循既定零参数调用一次规则。实际 `[()]` 在 True／False 下为 `["()"]`，与空外层不同。真正零行表按空根批次，真实 N 行零列表则保留 N 行，随 itemize 成 N 个 `()` 或 `"()"`。零参数有活动占位符时本地报数量错误；一个空结构片段须占一个位置，不能通过原样发送未绑定 SQL 绕过检查。

execute／executemany／escape／mogrify 消费同一根／行规划；helper 是本地输出，不是线协议或执行成功证明。prepared 仍每位置一个合格单值，不把完整 List／Struct／空结构片段伪装成原生标量；合法零参数调用仍走零参数协议。OUT 的占位前提必须在**原始来源仍可辨识时**验证字面 `None`，NaT、非有限数、`JSON(None)` 等适配成 NULL 不得绕过。

### 6.2 JSON：数据结构不受 SQL 参数布局影响

| 逻辑结构 | 当前 JSON 布局 |
| --- | --- |
| 普通 list／tuple、range、集合、keys／values 视图、一维 ndarray、Series、Index、Arrow／Polars 一维系列 | 值数组；Series 的 index／name 不输出；集合不排序或承诺稳定顺序 |
| dict | 对象，完整键值对；SQL 仍只取 values |
| dict_items | 配对数组 `[[key,value],…]`；这里的 key 是数组元素，按值许可，不套对象 key 白名单 |
| 合格 namedtuple、record、有字段 void、结构化 0D、Struct | 字段对象；零字段 `{}`；普通 tuple 不按内容猜字段 |
| 一维记录系列／ND 结构化数组 | 各轴保留，每条记录为字段对象；零维记录不伪造数组轴 |
| DataFrame／Table／RecordBatch | 按行 `list[dict]`，列名作 key，不输出行 index；零行 `[]`，N 行零列为 N 个 `{}` |
| 普通 ND 数组、嵌套 List／Array、MultiIndex | 保留值的实际嵌套与轴；MultiIndex 每项为标签值数组，不导出 levels／codes |
| Dictionary／Categorical／chunk | 还原实际逻辑标签；每 chunk 使用自己的字典，chunk 不增加 JSON 数组层或数据行 |
| Object／mask／父 null | Object 叶递归走同一读取；缺失为 null；父 null 不输出有效对象，也不读取子 payload |

所有实际生成的对象 key 共用一套规则：合格文本、整数、UUID 及已批准真实子类，按基值规范化为字符串，整数 key 同样不套 SQL 65 位或浮点精度限制。bool、浮点、Decimal、日期／时间／时长、tuple、缺失／非有限等不能隐式作 key，按类型错误拒绝。比较**最终完整 Unicode key**，碰撞 ValueError，不覆盖、改名、丢弃或排序；`1` 与 `"1"` 会碰撞，大小写和不同 Unicode 规范形式不擅自合并。名称按实际生成需要检查，安全／schema 准入仍不能省略。

<a id="value-policies"></a>
## 7. 当前同类值政策

以下是全类型表的共同归纳，具体来源、边界和可复现输入仍以该表逐类型说明为准。禁止只看本节概括而忽略对应类型表的拒绝条件。

### 7.1 数值、文本、二进制与透明值

| 家族 | MySQL | JSON |
| --- | --- | --- |
| 真正缺失／None | NULL；保留源身份供 OUT 等前置规则使用 | null，不受 allow_nan=False 拒绝 |
| bool | 既定布尔数值表示 | true／false，与整数分类分开 |
| 有限整数 | 准确数值与既定 SQL 必要位数政策 | 准确整数，不套 SQL 65 位或 JavaScript 53 位上限，不转 float |
| 有限 f16／f32／f64 | 实际二进制值准确编码；文本按已有浮点类别规则，无指数才追加 e0 | 准确提升／往返格式，保留负零，不使用 NumPy 短 str 冒充准确值，不附 SQL e0 规则 |
| NaN／±Infinity：float、Decimal 及已准来源 | 沿既定普通 SQL 非有限值 NULL 政策 | allow_nan=True 默认 null；False 为 ValueError，不输出非标准 NaN／Infinity token |
| 有限 Decimal | 不经 float，准确普通十进制，保留小数尾零及既定 65 必要位判断 | JSON 字符串，保留符号／系数／指数所代表的表示；不用线程 decimal context |
| 文本 | 按有效连接编码及 SQL mode 正确写出 | 固定 UTF8，必要 JSON 转义，不猜文档／数字／日期，不规范化字符 |
| bytes／binary schema | 既定二进制 text 表示／prepared 参数 | 拒绝，不猜编码、不自动 hex／Base64；空／全 null 的未准 binary schema 也不放行 |
| UUID | 规范文本 | 同一规范文本；实际对象 key 也按该规则并判重 |
| Enum／Flag | 普通成员在当前值位置展开真实 member value；IntEnum／StrEnum／IntFlag 基类优先 | 相同读取优先级，随后按 JSON 值政策；不按 name／展示文本写入 |

Decimal 的具体 JSON 形式沿 J03-Q01：指数不大于0且 adjusted exponent 不小于-6时普通小数，否则科学形式，固定大写 `E`；源 scale／尾零／负零保留，不按 precision 人工补位。MySQL 的必要位数判断与 JSON 字符串范围独立，不能因 JSON 接收就自动放宽 SQL，也不能先把 JSON Decimal 过一遍 SQL 限制。

所有**实际源代理码点**在 JSON 字符串值和对象 key 中明确报 Unicode 编码错误，包括恰好成对的代理码点；不合并、修复、替换或丢弃。正常 emoji 和真实非 BMP 字符照常输出，用户文字中的反斜线不被二次解释。普通 SQL 字符串的既有编码政策不被 JSON 严格政策替换。

Enum 展开不重新规划根参数行，仍受来源许可、循环／有界工作、单位置契约和目标许可。不能借一个透明包装开放任意对象转换，或让长透明链绕过中断和栈安全。

### 7.2 日期、日期时间、钟面、固定时长、日历期间

共同读取保留完整实际日历／ticks／单位倍率／精度和必要偏移事实。**MySQL 统一在目标内截到微秒；JSON 保留已准来源完整精度。** 不能用 MySQL 已归一化的字符串生成 JSON，也不能以 JSON 格式替代 SQL 编码。

| 家族 | MySQL 当前政策 | JSON 当前政策 |
| --- | --- | --- |
| 真正 Date | 年月日 | 年月日；不因 datetime64[D] 补午夜而扩大为 datetime |
| datetime／Timestamp／datetime64 | 日期时间；aware 沿既定 UTC 政策；text／prepared 在客户端截微秒 | 完整年月日T时分秒；保留实际偏移；NumPy 粗单位 Y／M／W／D 也补齐午夜 HMS |
| Python time | 既定钟面，不凭空补日期转 UTC；忽略其 SQL 不使用的时区信息 | 基类钟面＋合法实际偏移；utcoffset(None) 为 None 时按 naive，不猜日期 |
| 原生 Arrow／Polars Time | 保留符号与总 HMS，不额外限一日；截微秒；不取模、夹值或转来源类别 | 完整精度带符号扩展 HMS，不改写成 Duration；它是本库字符串格式，不保证通用钟面解析器接受 |
| 固定 timedelta／Timedelta／timedelta64／Duration | 同一真实时长同一政策，按幅值去掉微秒以下再恢复符号 | msgspec 风格仅天 D／秒 S；90秒 PT90S，1天90秒 P1DT90S，零 P0D，负号放在 P 前 |
| timedelta64[Y／M] 日历期间 | 保留既有平均换算政策，在 MySQL 目标内计算后按固定时长输出 | 保留原期间单位及合法倍率，PnY／PnM；零 P0Y／P0M，不冒称固定秒 |

时间写出还须同时满足：

- **截断而非舍入。** text／prepared 同一客户端政策，不读取／修改服务器 fraction mode。负时长向零，截为零不保留负号；负 epoch 先按日历秒及非负小数分解再截断，不能对负时间点简单朝零取整而改到另一秒。近午夜不因截断进位。
- **位数由实际值决定。** MySQL 文本零小数省略，非零固定6位；JSON 日期时间／钟面零省略、准确微秒6位、真实亚微秒9位；JSON 固定时长小数无损裁尾零。不是按来源类型强写不同尾数，普通字符串内容也不被截断。
- **年份统一。** 两目标年份绝对值最少四位；正年无加号，负年有负号；宽年完整写出，不保留来源无意义位宽，也不为调用 Python datetime 收窄到1–9999。不能准确表示／计算时明确失败，不能溢出、钳制或编造。
- **偏移准确。** JSON 真实零偏移用 `+00:00`，不用 Z；其余合法偏移保留 `±HH:MM[:SS[.fraction]]`，不舍入、不猜 naive。aware 同一瞬间不同原偏移的 JSON 字符串可以不同。必要 tzinfo 协议仍受保护。
- **协议与服务器分开。** prepared 在合格原生时间表示内使用原生编码，超出其表示时沿已准准确文本退路；不伪装成不准确窄值。低于6位的目标列仍可能由 MySQL 再转换；已复现的特定 prepared CAST 服务端异常不增加客户端 SQL 补丁。不能把“客户端截微秒”宣传为所有 SQL 表达式均无服务器差异。

### 7.3 struct_time 保留独立语义与无偏移快路

JSON 固定十一字段，顺序为 `tm_year、tm_mon、tm_mday、tm_hour、tm_min、tm_sec、tm_wday、tm_yday、tm_isdst、tm_zone、tm_gmtoff`。前九项来自实际序列槽位，后两项来自合格公开属性，不能从普通 tuple 下标9／10猜。原值依 JSON 目录递归；额外属性 None 输出 null，0 不等于 None。不推断名称与偏移、不重算星期、不转 UTC，不新增强制 str／int 转换。

MySQL 按实际 `tm_gmtoff is None` 分支：

- **None：** 原六分量快路，真实 int 基值／合法整数协议；拒绝负日历分量，其他非负但非法的日历分量交 MySQL。跳过新增偏移／严格日历／UTC状态检查和运算，不读取未用 tm_zone／后三项；必要来源安全及中断不省。
- **非 None，含0：** 验证整数秒协议、严格位于(-86400,86400)的偏移、可准确计算的合法日历与既有 UTC 会话安全；再用源日历减偏移。0校验后可省算术，不能按 False 误入 None 快路。闰秒、非法日历和不准确范围明确拒绝，不忽略偏移或自动修复。

复用原生 checked 日历与既有 UTC 能力，不调用 mktime／本机时区、不按 isdst 再调一次、不增查询。两目标只共享来源事实，不把 MySQL UTC 结果覆盖 JSON 原始十一字段。

<a id="spatial-scalars"></a>
### 7.4 显式 Geometry 与 Vector 标量写回

`Geometry` 和 `Vector` 各占一个 MySQL 值槽。解码选项不改变普通 `bytes` 或裸 `ndarray` 的结构角色。构造、协议及回读差异见[显式标量对照表](共享转码MySQL与JSON全类型输出对照表-20261113.md#spatial-scalars)。JSON 包装到实际序列化时才检查，两个 JSON 出口都拒绝这两类值并抛出 `TypeError`。

- **分派与冷准备**。[行绑定](../crates/sqlaero-python/src/target/mysql/binding/rows.rs)在根和行形状探测时复用[标量分派](../crates/sqlaero-python/src/target/mysql/scalar.rs)的精确类型判断，跳过无关 provider 的 `mysql_source` 冷准备。两者均为值，不能当作 SQL 结构。[Geometry](../crates/sqlaero-python/src/output/geometry.rs)提供 SRID 和原序 WKB，[中性 Vector 模块](../crates/sqlaero-python/src/vector.rs)持有有限小端 binary32 数据。只有 MySQL 的 `write_extended` 分派其写法，`sqlaero-transcode` 的 `ScalarRef` 不引入这两个类型、协议或 Python 依赖。
- **输入所有权**。`Vector(data)` 接受已有的 Vector、精确内置 `list` 或 `tuple`（不接受子类，包括 namedtuple 实例），也接受已加载 NumPy 的一维实数数组。整数直接按完整幅值舍入到 float32，避免经 float64 二次舍入。排除 bool、`array.array`、`bytearray` 和 `memoryview`。可变缓冲由调用方同步访问并转成不可变的小端 float32 `bytes`，再传给 `Vector.from_bytes`。
- **四个写入端与预览**。[ParameterSink](../crates/sqlaero-python/src/target/mysql/sink.rs)由文本 TextSink、原生预处理 Parameters、[预览 DisplaySink](../crates/sqlaero-python/src/target/mysql/binding/prepared_display.rs) 和 [OUT 槽 DiscardValue](../crates/sqlaero-python/src/target/mysql/binding.rs) 实现。OUT 仍校验来源并丢弃读值。预览直接槽先走原生能力与容量校验，表达式内嵌保持预处理上下文且不重复占槽。两路都拒绝 Geometry。9.7 原生 Vector 槽允许次正规数，其预览仅供展示，不能作为文本 SQL 重放。
- **分段与中断**。绑定层沿用原预算，WKB 先核对展开总宽度，再按 `WORK_BYTES` 分段写十六进制并按展开量累计计账。文本 Vector 按 4096 字节分段预检次正规数，再分段格式化。原生 Vector 最多 65,532 字节，计账后有界整片写入。检查点覆盖连续中等值，纯 Rust 核心只负责校验与编码。
- **文本 CALL 单包限额**。[CALL 绑定](../crates/sqlaero-python/src/target/mysql/binding/call.rs)保留两包共用的 `2L` 暂存上限。IN 计入 CALL，INOUT 计入 SET，各自从单包上限 `L` 扣除固定开销和已写值。逐槽以 `min(2L, 已暂存长度 + 目标命令剩余额度)` 限制写入，超单包在大额预分配前报 `OperationalError`（65538），允许两个合法命令合计超过 `L`。

<a id="json-boundary"></a>
## 8. JSON 的两个出口和 SQL 接合

### 8.1 当前公开契约

```python
import sqlaero

wrapped = sqlaero.JSON({"id": 7}, allow_nan=True)
data = wrapped.data             # Original object reference; read-only property.
policy = wrapped.allow_nan      # Read-only strict bool configuration.
document = sqlaero.json_dumps(data, allow_nan=policy)
# document is builtin bytes: b'{"id":7}'
```

当前形参为 `JSON(data, *, allow_nan=True)` 和 `json_dumps(data, *, allow_nan=True)`；`data` 同时是公开首参数及只读属性名（用户2026-11-15最新明确决定），不保留 `obj` 参数别名。data 必传，None 是有效值。构造 wrapper 只持有引用并校验配置，不提前遍历或序列化；底层对象可在调用之间修改，每次实际调用重新读取，不能缓存旧答案。

`json_dumps` 返回**内置 UTF8 bytes**；紧凑输出，保持来源顺序，无 encoding／ensure_ascii／indent／separators／sort_keys／default／公开 max_depth／max_size 参数。公共根入口拒绝 wrapper，内容内部也拒绝嵌套 wrapper，实际序列化时报 TypeError 并定位；显式 `wrapped.data` 配合所需选项才是原始数据入口。普通 str 不自动 parse。

JSON serializer 由本库 Rust 实现；优先复用 Rust 标准库和项目已具备的合格小组件，不新增序列化生产依赖或借 Python callable 完成整份工作。orjson 作为算法／性能参照，不能代替本库已定语义；借鉴思路与直接移植源码要区分，移植须保留实际文件许可、来源与修改记录。既有 jiter decoder 保持职责，不把解码模块冒充 serializer 或顺便重写。

### 8.2 文本语义与内存载体分开

JSON 始终先按同一 JSON 政策形成**语义为文本的 Rust UTF8 内容或有界片段**。Vec<u8> 等载体不能使它变成普通二进制参数。公共出口生成最终 Python bytes；SQL 出口直接接原生 MySQL writer，不调用公共 Python 函数、不重新遍历对象或序列化第二次。

MySQL writer 再按实际连接编码、SQL mode 和 text／prepared 完成**一个文本数据参数**的编码。可分段融合，必要长度、拥有和原子性缓冲允许；不强制完整双份副本，也不承诺零缓冲。JSON 序列化不依赖 Connection；非 UTF8 连接不能表示内容时明确编码报错，不自动改 ASCII 转义、问号、字符集或 SQL。

`JSON(容器)` 的内容无论是表格还是数组，都不改变 SQL 根参数形状。`None` 是 SQL NULL；`JSON(None)` 是文本 `null`；`JSON("null")` 的文档是 JSON 字符串 `"null"`。三者不能混为一种值。

wrapper 不把任意 SQL 位置变成 MySQL 原生 JSON 表达式：JSON 列／接收文档的函数按自身契约解析，JSON_ARRAY 等接收普通 SQL 值的位置可能把它当字符串。需要原生嵌套 JSON 值时，由应用在 SQL 中显式选用适用的 `CAST(%s AS JSON)` 等表达式；库不偷偷补 CAST。serializer 输出完整值、服务器能接收、服务器能无损保存是三项独立判断。

### 8.3 输出原子性与当前资源规则

直接写本次私有输出；失败时按真实复用需要回滚到安全点或丢弃整个未发布输出。不为每个小值强制独立事务缓冲，但不能交付半份公共 JSON 或发送尚未完成的本次请求。此前已经发送／确认的 SQL 前缀事实按实际保留，不能声称整个批次从未执行。

当前 JSON 输出容器深度上限为64：根标量0，根数组／对象1；表格外数组＋行对象按实际输出层计。物理 chunk／字典、SQL 批次和透明包装不虚增 JSON 深度；透明链也不能因此无限递归或逃过工作量保护。循环 ValueError，共享但不成环的子对象可重复输出。

无小固定文档字节配额，不因超过64MiB就拒绝；仍需 checked 长度／容量、真实分配失败、信号和安全保护。可报告的容量／分配失败沿 MemoryError，不承诺能捕获操作系统直接终止进程的全部 OOM。公共 JSON 没有 SQL 期限／Connection 结果配额；wrapper 消费真实入口的既有控制与请求限制，本地 helper 仍保持本地性质。

<a id="safety"></a>
## 9. GIL／NoGIL、拥有、重入及诊断

### 9.1 安全不依赖“多数时候有 GIL”

- Python 对象访问保持解释器附着；NoGIL 的附着不等于获得全局互斥。纯 Rust 工作只有在拥有／稳定性已证明且无需 Python 时，才按收益有界脱离。不能逐小值反复脱离，或为了脱离先物化整批数据。
- 共同原生契约不得留住 PyObject、Python 回调或在拥有者失效后继续使用的地址；借用必须受有效拥有与保护区段约束。释放、扩容、GIL 切换和 provider 资源交接均核对真实生命周期。
- tuple 可有合格借用，但不视为深不可变；可变容器取得当前元素的必要拥有／局部快照，不强制每层浅复制或整树深复制，也不承诺跨层原子快照。循环检测使用正确的源身份。
- 外部 NumPy／memmap／Arrow／其他存储须符合来源稳定或所有写者共同同步契约。GIL、只读标志、持引用、库单方加锁或先 copy，都不能自动排除违规并发写、resize、unmap／truncate 的数据竞争。保留已批准上游边界，不宣传对任意失效指针安全。

### 9.2 需要回调时由共同边界保护

必要 Python 协议统一经绑定层保护：进入前确认条件，调用期间不持冲突借用／锁，成功返回后按入口重检生命周期、来源和动态条件，再提交位置或结果；失败保留原异常优先。回调可能关闭连接、退休 Cursor、改变来源或重入，不能只在调用前检查。不能跨调用缓存用户协议结果，普通标量不新增无用回调。

同一 JSON wrapper 可在合法稳定输入下重叠使用：wrapper 只存引用／配置，遍历、输出、循环栈和控制状态归每次操作，不加共享答案缓存、全局工作区或 wrapper 忙锁。此规则不改变 Connection 上命令串行及冲突立即报忙，也不授权 unsafe Send／Sync 或放松来源并发契约。

### 9.3 长工作与错误溯源统一实现

工作量跨嵌套和来源累计；长字符串、大整数算法、复杂扫描、透明 Enum 链、空 chunk／schema 遍历也要在有界窗口返回绑定边界，执行已有信号／原期限／生命周期检查。不能只按叶子数量计数，也不能仅在一个可能长时间运行的 API 前后检查；已批准的必要 Decimal、Arrow／Polars名称及C Data来源交接边界见下文，其他工作不自动获得例外。窗口据实测确定，旧常数不冻结成永久架构，也不新建监控系统或第二套期限。

<a id="decimal-source-boundary"></a>
**Decimal 公开来源读取的有限例外（2026-11-14 用户确认 A）。** 保留全部已准 Decimal 及真实子类；允许调用一次标准 Decimal 基类的公开读取协议取得完整来源快照。该次 CPython 内部系数处理无法由 SQLAero 分段中断，不能宣称全程纯 Rust 或完全可中断。调用前后检查原期限和生命周期；之后的 Rust 解析、算法、目标写出及最终发布继续按有界工作检查。不执行子类覆写、不读取私有内存、不丢失系数、scale 或负零；比较基类 `as_tuple` 与基类文本快照的实际成本后选择实现。此例外只覆盖必要来源调用，不扩大到其他类型、Rust 长算法、性能门槛或统计未明的采用。

<a id="arrow-name-source-boundary"></a>
**Arrow 完整字段名公开读取的有限例外（2026-11-14 用户确认 A）。** 每个实际需要的 PyArrow 字段名及 Polars 表格列名允许通过公开接口取得一次完整快照；该次来源调用内部的完整复制／解码无法由 SQLAero 分段中断。调用前后检查原期限和生命周期；之后的名称校验、判重、写出及发布继续分段检查。稳定 schema 在本次调用内复用完整名称，保留内嵌 NUL；PyArrow零行或父null不为JSON读取名称，MySQL位置路径不增加JSON名称工作；Polars另有下述必要导出安全预检。Polars 例外另由用户于2026-11-14确认A：JSON所需表格列名每列快照一次，嵌套Struct已有Python字段名直接复用，不额外复制；必要导出安全预检按下条执行。不读取私有布局，不截断、覆盖或错误判重，不把此例外扩成其他长算法或整份数据转换的许可。

<a id="cdata-source-boundary"></a>
**必要C Data来源交接的有限例外（2026-11-14 用户确认A）。** 仅针对已准标准CPU provider及合格基类实际存储路径中必要的C Data capsule／owner／schema／下一原生chunk／释放交接调用，允许外部实现内部是一次无法由SQLAero分段的来源调用；不宣称可即时抢占。可抛错入口前后仍检查原期限和生命周期，源失败保留原异常，释放不覆盖主因。不扩展到任意自定义producer／回调、to_pylist／tolist／to_numpy整份数值物化，也不豁免本库能控制的Rust schema遍历、原生复制／对齐、大整数、文本／JSON写出及最终发布。原Polars NUL限制、外部稳定／共同同步契约、预算与1%／5%门槛保持。批准来源边界不表示内部Rust长工作或产品验收已经完成。

<a id="polars-nul-export-boundary"></a>
**Polars原生导出的NUL名称来源限制（2026-11-14 用户确认A）。** 已核实Polars2.1.0的C Data导出会因Series名称、表格列名或嵌套Struct字段名中的NUL触发不可展开的Rust panic并中止进程；requested_schema不能规避，cast改名会改变字段值，不能采用。本轮在调用这种导出前明确抛TypeError，说明来源位置与上游原因；不截断名称、不改值、不执行危险导出。此必要来源安全预检也覆盖MySQL、零行及父null，优先于JSON是否实际输出名称；名称快照仍前后检查原期限／生命周期，随后NUL扫描等工作分段检查，JSON复用已取得名称。纯Object来源如果不调用该原生导出，不因无关NUL名称被拒绝；文本值里的NUL正常处理。PyArrow完整NUL名称、判重和原值政策保持。这是当前Polars原生通路的获批支持限制，不把源构造成功等同于安全导出成功，也不扩成其他provider的拒绝规则；未来改变该限制需重新核实来源能力。

原生层返回可定位的结构事实、进度和失败原因；共同绑定层补根参数、行／字段／数组路径及真实来源边界，传播 Python 原异常。避免逐类型自建错误适配、逐值路径字符串分配、持有整份参数／回溯或无界历史。能说明问题的有界原值／类型上下文可保留，敏感／巨大值按既有诊断政策处理，不能只抛“转换失败”。

库自身异常继续沿既有主异常、code／来源、ErrorInfo／additional_errors 契约；标准 Python／来源异常不为了统一而改造成另一个原因。普通清理失败不覆盖主因，异步退出或关闭时新抛出的取消等控制流异常优先于普通异常，详见[主异常规则](errors.md#one-propagated-primary-error)与[异步连接池清理](errors.md#async-pool-cleanup)。执行与提交、已发送与已确认、未知与未执行分开；不重置耗时、不自动重放。转码失败原子性只保护尚未发布输出，不能抹去已确认执行事实或破坏旧可信结果／快照。

<a id="performance"></a>
## 10. 性能、迁移与工程判断

### 10.1 需要保护的完整成本

保留精确标量、tuple 借用、typed 数组、provider 原生块、ASCII／Unicode 连续扫描、数字格式化及安全融合等合格快路。减少重复识别、无用字段访问、整批预扫、逐单元堆分配、中间 Python SQL 字符串和整份复制；必要安全工作不能删除。

从类型识别、schema／dtype／字段读取一直核对到转换、扫描、格式化、复制和写出。已经取得的稳定事实在同一所有者、实际 schema、目标配置和有效范围内优先复用；数据变化、生命周期变化或回调可能影响事实时，在原安全边界重新核实。写入顺序、源值精度、实际子类、GIL／NoGIL、拥有权、信号和原期限继续按各自契约处理。每次优化在项目证据中注明工作发生在每值、每行或每批，写明改前、改后次数及对应实测；仅有源码推断时注明尚未测量。

读取、provider 冷准备、必要协议／快照、根布局、JSON writer、JSON→SQL 编码、最终 Python bytes 分配分别看，也看实际端到端。内部 Rust 输出与 orjson 的最终 Python bytes 计时边界不同，不直接混比；新语义多写尾零／字段或改变结构时，不能用不同数据量的成绩假装同义提速。无测量不承诺纳秒、百分比或 NoGIL 自动加速。

### 10.2 基线、门槛与证据

实施时重新核实当时已批准起点 B0、阶段 B*、候选源码、编译配置、native／wheel 哈希、实际加载、ABI、provider 与输入输出身份。讨论引用的历史 `324b0ab…` 是旧能力／兼容证据，不能自动作为未来全部工程的永久基线。最终组合与固定起点直接比较，不能串乘阶段倍率掩盖累计代价。

当前沿用既定分档：候选没有可靠达到5%的实际提速时，适用保护场景耗时增量不超过1%；可靠达到5%提速后才适用5%保护线。新增功能、NoGIL 支持、架构完成本身不算提速。逐场景及最终组合按有效计划判定，不能按平均收益掩盖必须单独保护的退步。

复用现有测量工具、冻结计时／采样／校准规则和适用 Budget／Noise 规则；不因新文档／Skill 重置次数、预算或协议。覆盖、组质量、统计可靠性、性能方向分开判断，完整配对组循环补缺，保留全部合格快慢值及原 FAIL／INCONCLUSIVE。历史批准采用只绑定其明确场景、源码／产物与条件，不改写统计结论，不变成未来代价豁免。

**正式性能在本机 macOS，GitHub Actions 用于跨平台构建、真实安装、功能／并发验收。** 可选 provider 的平台／Python／NoGIL 可用性另核实，不用核心支持声明代替其真实可安装性。

**双锚点与三级漏斗验收口径**

日常性能配对以 CPython 3.15（GIL）和 3.15t（NoGIL）为双锚点，优先维护跨版本共用实现，避免为单个小版本堆叠条件编译补丁。兼容与功能回归继续覆盖 CPython 3.13–3.15 GIL 和 3.14t／3.15t NoGIL 的完整支持矩阵。

性能验证依次进行单板块局部定向配对、集成协同验证、全家族双锚点终考。每场景初测后最多额外补测 2 次，仍未决的场景保留 `U`。双锚点的目标保护线是保护场景中经两轮确认的 `>1%` 退步为零。维护者可书面签收经证据确认属于非缺陷的跨层结构常数或代码布局权衡。每项例外须绑定具体提交、场景、ABI、比较基线和两轮证据，原始测量、统计判定和保护线结论照实保留。仅在有简洁且无需增加维护负担的候选方案时，对剩余差距做定点诊断和单因素隔离筛优。

### 10.3 迁移与局部问题处理

先用最小双目标链验证契约，再按来源分组迁移，最终迁完全部应保留 MySQL 来源、结构和合格快路，并接入本轮明确批准的语义／来源扩展；不能用代表类型通过代替完整交付，也不能长期并存被替代旧链。移走共同基础还须保护既有 decoder／结果链，不能顺带重写它们。

已有功能优先保护；明确批准的新规则才改变对应旧行为。未覆盖但能从最终设计**确定**推导的冲突由主 agent 核对后处理；真正不确定、会改变范围／安全／兼容保证的事项集中询问，不能把一般 approve 扩大为子 agent 自行决定语义。

每次优化先找具体根因和一个可验证假设，小步开发、定向验证，合格收益及时保留，失败有限撤回／换路。局部失败／统计未明只隔离其影响，不自动停止整个项目；在已批预算内评估有依据的最小续接，同时保留最终验收和交付时间。不得无限补测、默降门槛或消耗余额开展无关功能。执行安排以有效项目计划为准，本文不新增授权。

组合优化时优先保留已验证的收益。发现新增代价，先根据同包证据定位受影响的共用路径，修正后同时复验收益与代价。需要拆分时保留可独立成立的改进，并在最终组合工件上直接核对共同效果。明确记录无法同时成立的切片、原判定及其取舍依据。

<a id="extension-acceptance"></a>
## 11. 新类型／新目标的开发与验收方法

### 11.1 改动应该落在哪里

| 变化 | 正确落点 | 应避免 |
| --- | --- | --- |
| 新 Python 类型，逻辑值已有共同契约 | 共同来源识别／安全 reader；各目标明确准入与映射；类型表示例和对应回归 | 执行器、每个 writer 或错误模块各加一次 isinstance／dtype 白名单 |
| 新存储形态但同一逻辑值 | 来源拥有／访问／块适配，复用同一原生消费和目标值政策 | 先转 Python／统一 Arrow，或按 provider 复制一份格式规则 |
| 已有值的新输出格式或准入变化 | 对应目标政策／writer，以及双文件和公开说明 | 改共同原值、另一目标或无关网络状态 |
| 真正全新语义 | 先明确原生事实与目标行为，再扩必要契约、读取及 writer | 为“永远只改一个文件”把新语义藏在字符串／Python 对象里 |
| 新数据库／格式目标 | 消费已有共同事实，新增目标准入／政策／writer；I/O 另按其项目设计 | 复制 Python 类型读取目录或让共同核心依赖后端 |

上述“集中维护”是职责承诺，不是新增任何语义永远只改一个源文件。未来 SQLite／PostgreSQL 可复用该方向，但本轮不实现这些驱动、网络或事务功能。

### 11.2 每次扩展必须回答的检查单

1. **来源是什么：** 实际家族／版本、合格基类存储、真实子类、dtype／单位／精度／shape／字段／mask／拥有；未知来源及源构造失败在哪里拒绝。
2. **值是什么：** 源实际值是否完整保留；缺失、非有限、padding、字段名、时间偏移、物理字典与轴是否区分；能否复用已有原生语义。
3. **目标如何接收：** MySQL 和 JSON 分别支持／拒绝／如何写；根／行／nested／Object／表格／chunk 下同义行为；是否影响 prepared、OUT、VALUES、请求长度或执行前缀。
4. **访问为何安全：** GIL／NoGIL、owner／借用、所有写者同步、必要回调、成功后重检、原异常、长单值中断、checked 容量／分配和失败原子性。
5. **维护是否集中：** 是否增加第二识别器、丢语义的公共中间模型、无用整批物化或 per-type 错误架构；已有 writer／快路能否复用，替代旧路径何时移除。
6. **预期如何独立得出：** 更新对照表对应类型、特殊值、空／null、根／嵌套和可复现 fixture；预期来自已定政策及标准／独立计算，不能从当前 writer 输出生成同一份“期望”。
7. **怎样证明可用：** 来源可构造、接口存在、运行成功、值／数据库结果正确、安全、性能是不同证据；新增或受影响测试要能发现真实回归，不只断言文件结构或测试名。
8. **怎样完成交付：** 同步核心规范、类型表、必要决定及 runtime／.pyi／英文 docstring；完成适用功能、GIL／NoGIL、性能及平台安装验收，记录真实身份和限制。实际编辑器悬浮不属于本轮要求。

### 11.3 已列后续验收必须继续保留

| 独立审查验收ID | 不得遗漏的证明 | 对应本规范 |
| --- | --- | --- |
| V01 | 真实可构造子类及改值／抛错覆写不能改变基值；必要协议单列 | 第4、9节 |
| V02 | NaT 单位／倍率先行、有限拒绝、精确浮点位型、越界构造、宽日期／Decimal256、NUL／padding | 第4、7节及类型表补充五 |
| V03 | 完整 NUL 名称／真重复、表格／Struct／父 null／零行／零字段，与原生值正确接合 | 第4.4、6.2节 |
| V04 | owner／共同同步、回调重入和生命周期、原异常、长文本／整数／透明链／分配失败 | 第9节 |
| V05 | 两 MySQL 版本 text／prepared／helper、±900ns、负 epoch／近午夜、低 fsp／两模式／CAST分辨 | 第7.2–7.3节 |
| V06 | many×itemize、record／0D／空批次／父null／异宽行／chunk、真实绑定／VALUES／OUT／前缀 | 第6节 |
| V07 | 两 JSON 出口、严格选项、wrapper 拒绝、两层编码／非UTF8、深度／循环、失败原子性 | 第8–9节 |
| V08 | 有效 B0／B*／候选身份、同义负载与计时边界、全部受影响保护及原 R／U | 第10节 |

2026-11-14 的规格校对仅覆盖文档与部分来源 fixture。源实例构造、文档 JSON 能解析、静态语法正确，均不能替代 reader／writer、数据库执行、并发或性能验证。输入与来源版本见类型表补充五，验收结论须对应实际构建。

<a id="current-scope"></a>
## 12. 当前范围与保留边界

本规范覆盖共享转码架构、MySQL 写入策略与 JSON wrapper／json_dumps。输入来源覆盖标准 Python、NumPy、Pandas、CPU Arrow、Polars 的已准家族、dtype、结构及真实子类，完整目录只在对照表维护。支持目标不能从114条目录标题直接推断，每条的拒绝行、版本／存储条件同样属于契约。

- bytearray、memoryview 已明确不支持，不重新列为本轮候选。
- 不接受任意 iterable／iterator／generator、未知对象的自动转换、无资格的协议伪装；没有通用 JSON default／序列化回调。
- dataclass／Pydantic BaseModel 本轮不接入；不因装饰或模型名取消一个对象本来已经合格的受支持基类路径，也不由此增加模型字段导出。
- longdouble／float128 精度族、Polars Int128 等按当前暂缓范围保留；complex、无字段 void、未准物理 nested Object、独立 Arrow Scalar、未知／未准 Arrow schema、GPU 等不暗中放开。精确清单和目标维度按对照表确定，最终讨论稿 7.4、8.4、9.76 仅作历史出处，不能以本概括替代许可表。
- 当前源码已支持 [CustomEscape、SQLFunction 和 SQLInterval](后续功能扩展讨论稿-20261111.md)、[列式输出与几何／向量解码](python-boundary-extension-contracts.md#result-delivery)及[显式标量写回](#spatial-scalars)。JSON 内输入 DataFrame 与查询结果输出各守对应契约。RawText 仍暂缓，其他驱动不在本规范扩展范围内。
- 不新增 JSON parser／反序列化公开入口、排版／排序／编码配置，不替换既有 jiter decoder。具体新增能力须另按相应范围确认。

这些是当前项目选择，除明确取消项外不作为永远禁止扩展的架构原则；只有新明确决定才能修改。讨论收口与文档维护不等于产品实施、安装依赖、运行数据库／测量／CI、创建子agent或发布已获授权。后续按当时批准的实施计划、总预算与权限推进，不继承已结束项目余额或发行授权。

<a id="traceability"></a>
## 13. 定稿追溯与双文件维护

以下是**归纳位置索引**，沿用原决定ID，不新建另一套决策编号或管理台账。每个ID的完整条件、具体来源和示例仍追查原定稿／对照表；本索引表示其规范落点，不表示实现通过。

| 已确认ID／组 | 本规范落点 | 原定稿位置 |
| --- | --- | --- |
| C01、C04 | 3.2、4、11 | 讨论稿第9节、9.3；子类补充8.2 |
| C02、C03、C05、C06、C07、C08 | 3、4.2 | 9.1–9.7；共同事实9.46 |
| C09、C10 | 9–11 | 9.8–9.9及第10节 |
| M01、M02、M03、M04、M05 | 3、5–8、9 | 9.10–9.15；时间9.80；结构8.10–8.15 |
| J01、J02、J08、J10、J11 | 8–9 | 9.21、9.24–9.36、9.58、9.76 |
| J03、J04、J05、J06 | 7 | 9.22–9.23、9.37–9.44、9.55–9.59、9.78–9.80 |
| J07、J09 | 4.4、6.2 | 8.12、9.60–9.76 |
| G01、G02、G03、G04、G05、G06、G07 | 9–11 | 9.16–9.20、9.32、9.45及第10节 |
| T01、T02、T03、T08、T14、T15、T16、T23、T36 | 4、7.1 | 7.1–7.2、8.3、8.6及对应类型表 |
| T04、T05、T17、T18、T24 | 4.3、7.2 | 9.37–9.59、9.80及对应类型表 |
| T06、T07、T09、T10、T11、T12、T13 | 6、7.3 | 8.10–8.14、9.47–9.50、9.81 |
| T19、T20、T21、T22 | 4、6 | 9.63–9.64、9.82–9.83 |
| T25、T26、T27、T28 | 4、6 | 9.65–9.68、9.70–9.75、9.85 |
| T29、T30、T31、T32 | 4、6–7 | 9.69、9.73、9.75–9.76、9.86 |
| T33、T34、T35 | 4、6–7 | 9.73–9.76、9.86 |
| S01、S02、S03、S04、S05、S06、S07、S08、S09、S10 | 4.1、7.3 | 8.2；按家族的真实子类资格／两目标许可 |
| DEC01、KEY01、KEY02、CON02 | 6.2、7.1 | 8.3、9.59、9.72、9.81 |
| NP01、NP02、NP03、NP04、NP05、NP06、NP07、NP08、NP09、NP10 | 4、6、12 | 8.4、8.10–8.12、9.82–9.83 |
| PD01、PD02、PD03、AR01 | 4、6、7.2 | 8.5、9.85–9.86 |
| PL01、PL02、UUID01、UUID02、EN01、EN02 | 4、7.1、12 | 8.6、9.76 |
| DC01、PM01 | 12 | 8.7；DC02–DC06已撤回，不恢复为待题 |
| 六项一致性：结构／many、0D Object、具名对象、struct_time、dict_items、协议结果 | 5–7 | 8.10–8.15；类型表4.7–4.8 |
| J01-Q01–Q03、J02-Q01–Q07、J10-Q01 | 8 | 6.5–6.7及对应第9节定稿 |
| J03-Q01、J04-Q01–Q05、J05-Q01、M02-Q01／Q02 | 7 | 数字／时间对应第9节；最新MySQL截断9.80 |
| J09-Q01–Q07、TABLE-Q01–Q04、VECTOR-Q01–Q06、J07-R01、J07-R02-Q01–Q03 | 4.4、6.2 | 9.62、9.70–9.76；Series最终值数组按9.74，具名记录最终字段对象按8.12 |
| T31-Q01、T32-Q01、T35-Q01 | 4、6、12 | 9.76完整合格dtype／递归／Object范围 |
| 规格整改F01–F04、后续V01–V08 | 4.3–4.4、7、11.3 | 讨论稿9.11／9.51／8.12／第10节及类型表补充五 |

主目录33项 C／M／J／G，加36组 T，是69主项；附件36项、六板块及子题是交叉细化，不能机械相加充当互不重叠的新要求数。CON01／AR02是说明，不把它们算作未确认问题。全类型表的114目录和各归档组继续按原ID维护，别名／存储家族不无据拆成新类型。

**维护时同步三件事：** 共同原则或目标政策变化，修改本文对应规则；输入输出或边界变化，原位更新唯一类型表及其fixture／交叉引用；新决定补记批准依据，最终讨论稿仅作历史出处。既有审查报告、原服务器实测及冻结源码／产物身份保留原样，规格修正不把历史失败变成通过。

本节的历史提炼基于 2026-11-14 整改后的两份规格，依据为当日的共享转码与 JSON 规格独立审查报告及规格整改验证记录。旧记录对应当时的文件哈希和文档级验证，当前源码、安装包与运行验收以对应版本的报告为准。

**本次文档校对口径：** 核对69主项／36附件项在本文的追溯落点和V01–V08，确认原114类型的985条示例逐格不变；复核类型示例JSON列中的703份完整JSON字面量、UTF8／重复key、Python示例静态语法、Markdown表格列数及本地链接／显式锚点。两份原规格仅增加导航，历史审查及整改证据未改。此为文档级验证，不是产品或未来所有输入的通过保证。
