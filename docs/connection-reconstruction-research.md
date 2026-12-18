# SQLAero Rust sync内核：D01–D13已确认规格与启动前核对

**历史定稿基线**（原更新时间：2026-10-26T01:08:43+08:00，Asia/Shanghai）。本文保存连接重建内核 D01–D13 的首版决策。下文的“当前”、首版限制、授权和验收状态均指当时，历史出处仅供追溯。连接题号与 Decode D01–D12 分属两套编号。

现行开发从[项目核心指令](../AGENTS.md)进入。输入与写端查[共享转码规范](共享转码与Escape核心开发规范.md)和[全类型对照表](共享转码MySQL与JSON全类型输出对照表-20261113.md)，查询交付查[边界扩展契约](python-boundary-extension-contracts.md)与[列式与解码说明](../README.md#columnar-results-and-field-decoding)，字符集查[字符集实现路线](charset-implementation-routes.md)。

**当时状态：首版Rust sync已完成实现并以v0.2.0a1实际发行；原72小时项目已结束，首次cp313完整验证在发行后补齐的历史事实保留。** 完整审计（历史出处 `SQLAero-Rust-sync-规格符合性与实现质量审计-20261026.md`）随后确认F01–F18，不能继续把原“100分”当作全部规格均已满足。本轮审计修复计划（历史出处 `../tasks/rust-sync-audit-remediation/plan.md`）使用独立的原24小时预算，修复工作与最终功能／性能／安装验收分别记录，未重新发行；PyPI仍为原包。本文的具体值、API及首版边界保持不变，设计确认和正确实例本身不替代实际证据。已选版本、运行配置和真实身份由原执行记录及本轮计划引用，不再记为尚无驱动／尚未启动。

原项目全量复核、计时／发布分工和当时集中授权范围见定稿复核与集中授权（历史出处 `定稿复核与集中授权.md`）。C01／C02及A01–A08只属于已结束的原项目，不自动授权本次重新发行；不重问已确认的类型、值语义、预算、质量及退步门槛。

历史范围索引 `首版不纳入功能清单-D01-D12.md` 与回退快照 `archive/D01-D12审校前快照-20261025.zip` 仅作出处记录。

## 历史题号与职责

| 板块 | 最终负责的内容 | 设计状态 |
| --- | --- | --- |
| [D01](#d01) | 首版功能范围、里程碑和明确排除 | 40项已确认 |
| [D02](#d02) | Python公共入口、签名、返回及使用方式 | 31项＋事务5子项已确认 |
| [D03](#d03) | Rust内核边界、依赖复用及未来async接口 | 16项已确认 |
| [D04](#d04) | 数据流、拥有关系、缓冲、GIL及同步保护 | 17项已确认 |
| [D05](#d05) | 连接、路径、字符集及请求／结果资源限额 | 22项已确认 |
| [D06](#d06) | TLS、认证、凭据及失败安全 | 24项已确认 |
| [D07](#d07) | escape输入类型、值语义及序列结构 | 20项有效决定；memoryview两题取消 |
| [D08](#d08) | SQL词法、参数绑定、合并、分块及部分执行 | 28项已确认 |
| [D09](#d09) | 结果存储、decode、Columns／ColumnInfo及缓存 | 28项及相关子项已确认 |
| [D10](#d10) | 会话事实、必要确认和事务控制 | 20项及相关子项已确认 |
| [D11](#d11) | 异常、ErrorInfo、超时、关闭及独立retry契约 | 设计契约已定；完整目录及逐码修正的当前证据见本轮修复计划 |
| [D12](#d12) | 正确性、性能、资源、类型文档和交付验收 | 24项及相关子项已确认 |
| [D13](#d13-frontier) | 运行版本、依赖接线、构建分发和实施安排 | 已确认工程政策及72小时预算；技术核实、运行参数冻结、正式T0和实际权限分别按Q27落实 |

### 跨章归位

| 内容 | 规则的唯一位置 | 其他板块的职责 |
| --- | --- | --- |
| escape类型和值、many／itemize结构 | D07；SQL绑定及空行／批量实例归D08 | D01只声明范围，D02只声明API，不增加execute类型白名单 |
| description、29项ColumnInfo、唯一key、索引／切片、缓存快照 | D09-Q19–Q25 | D02-Q20保留公开接口及引用 |
| SET空成员、JSON数字／完整解析 | D09-Q07、Q13 | 原D09-Q27子题入口保留；Q27集中正确实例 |
| 会话／事务、必要变量追踪和失效确认 | D10 | 配置归D05，服务端超时输入／接口归D11-Q23，共用权威响应更新 |
| 错误树、code／来源、ErrorInfo、单主异常及阶段收尾 | D11-Q01–Q22 | Cursor／transaction章节说明调用流程并引用，不并存另一套异常形态 |
| 八项超时、截止与关闭后的读写 | D11-Q23–Q31 | D05只列连接配置位置；D09保留结果拥有关系与本地读取条件 |
| 采用、退步阈值、采样质量、连续补缺及有效证据复用 | D12-Q15–Q24 | 核心指令只规定执行原则，不将旧实验协议参数自动继承到新项目 |
| Python／平台范围、实际依赖、包布局、发布和预算 | D13 | 研究报告只作带日期的取证；执行计划落实步骤和实际证据，不覆盖D01–D12契约 |

## 冻结参考与前期调研依据

以下是2026-10-20源码调研形成的固定记录，不是本次重新查询“最新版本”或重新完成运行验证。

### SQLCyCli冻结

冻结官方PyPI SQLCyCli **2.3.1**（发布于2026-06-25）。来源及96个文件哈希（历史出处 `../reference/sqlcycli-2.3.1/freeze.json`）、SHA256SUMS（历史出处 `../reference/sqlcycli-2.3.1/SHA256SUMS`）及冻结说明（历史出处 `../reference/sqlcycli-2.3.1/README.md`）保留；sdist SHA-256为`542a78fad58b607ca76b7c44029e18e26b51708da933d0cdd08b5945f4a717ba`。解包源码只读，冻结时未构建／安装。本机参考checkout当时HEAD为`aa666c6a179ab020cb8a3616734ca284623c45f2`，64个相关源码／声明／stub与发行包逐字节一致；该记录不声明本机checkout此刻仍未变化。

实际连接工厂是_connect.py（历史出处 `../reference/sqlcycli-2.3.1/source/src/sqlcycli/_connect.py`），主要驱动在connection.py（历史出处 `../reference/sqlcycli-2.3.1/source/src/sqlcycli/connection.py`）。已阅读其公共声明和实际连接／Cursor链路，以及protocol、_auth、_ssl、charset、utils、transcode、errors、retry；aio/connection及aio/pool用于分析共享／I/O边界。生成C文件保留，不重复通读；sqlfunc／sqlintvl仅涉及转义基础，不包含全部函数包装体系。

原版链路为Python escape结果→Python SQL格式化→编码→COM_QUERY→逐值Python decode。新内核改为边界适配→Rust绑定／writer直写请求→Rust协议／原生结果→按需最终Python输出。解码与转义独立成模块，但不因此增加Python中转。旧超时含义、legacy EOF、TLS默认和认证插件不机械照搬，均按D05／D06／D09／D11的最终契约实施。

### 成熟Rust源码参考

| 调研版本 | 固定源码提交 | 主要用途 |
| --- | --- | --- |
| mysql 28.0.4 | `31171dde890f361033903e84e78c5f54a499c8d3` | 阻塞传输、握手、认证、协议及结果生命周期 |
| mysql_async 0.37.1 | `ce4b27698c50fb945d8c9ff8c40a2a646be50b12` | async I/O、共同codec接线、取消及资源生命周期 |
| mysql_common 0.38.2 | `0648371c42d84e5334d219f4af9dde7c3d14530d` | 受检协议解析、分片／序号和认证计算组件 |
| sqlx-mysql 0.9.0 | `003b698e99e024f3621b8043a2426fde5b741171` | 连续缓冲、字段偏移、借用和结果归属 |

它们是社区成熟实现，不是Oracle官方Rust驱动。其中mysql_common 0.38.2已按D13-Q10选为首版底层依赖，其余完整驱动仅作源码参考；研究源码身份不等于已构建产物。[mysql连接](https://github.com/blackbeam/rust-mysql-simple/blob/31171dde890f361033903e84e78c5f54a499c8d3/src/conn/mod.rs)、[mysql_async I/O](https://github.com/blackbeam/mysql_async/blob/ce4b27698c50fb945d8c9ff8c40a2a646be50b12/src/io/mod.rs)、[mysql_common codec](https://github.com/blackbeam/rust_mysql_common/blob/0648371c42d84e5334d219f4af9dde7c3d14530d/src/proto/codec/mod.rs)、[认证组件](https://github.com/blackbeam/rust_mysql_common/blob/0648371c42d84e5334d219f4af9dde7c3d14530d/src/auth/plugins/mod.rs)及[SQLx行布局](https://github.com/launchbadge/sqlx/blob/003b698e99e024f3621b8043a2426fde5b741171/sqlx-mysql/src/protocol/row.rs)提供具体源码依据。

mysql 28.0.4与mysql_async 0.37.1分别声明mysql_common 0.37.0／0.37.1范围；单独研究的0.38.2不能因“更新”直接混入同一类型体系。已选择自有精简核心并优先复用公开底层组件；实际依赖版本／feature、TLS及Python桥接等在D13确定并实际构建。当前sync无需Tokio；未来async运行时未锁定。

<a id="d01"></a>
## D01 首版范围与完成边界


<a id="d01-q01"></a>
### D01-Q01 第一版是“连接演示”，还是“可实际使用的基础驱动”？

首版交付可安装、可实际操控目标MySQL的sync客户端；内部建连示例只是里程碑，不能代替完整首版和D12验收。

<a id="d01-q02"></a>
### D01-Q02 第一版优先服务哪类真实工作负载？

优先完成普通应用的参数化读写、查询和事务，不以基础版为由缩小D12的适用规模；池和外部表格直接输入等边界见排除清单。

<a id="d01-q03"></a>
### D01-Q03 是否分内部里程碑推进，第一版必须在哪一步才算完成？

里程碑为连接闭环→参数化读写／Rust结果／Python tuple→首版全部能力→同一最终产物验收交付。获准里程碑不重复请求阶段批准。

<a id="d01-q04"></a>
### D01-Q04 功能基线与深度性能优化按什么顺序进行？

从起点采用直接、安全的Rust数据流，以轻量测量选择实现；建立正确完整的自身基线后优化实测慢点。合格改进及时进入当前最佳并保留回退，不堆积未决候选；采用和退步标准唯一见D12-Q20。

<a id="d01-q05"></a>
### D01-Q05 首版需要哪些连接传输方式？

首版同时支持TCP和Unix socket。选择／冲突及统一路径规则见D05-Q03／Q04；失败不自动换通道。

<a id="d01-q06"></a>
### D01-Q06 首版认证支持做到什么范围？

完整支持caching_sha2_password快认证、完整认证及切换到该受支持插件。其余插件、动态加载和自定义认证回调不纳入；安全通道、RSA和完整流程见D06。

<a id="d01-q07"></a>
### D01-Q07 首版是否必须支持TLS安全连接？

首版包含TLS、可信证书链和目标身份验证；按D06模式执行，无法满足所选安全条件即失败，不静默降级。

<a id="d01-q08"></a>
### D01-Q08 普通单条SQL如何统一执行并处理响应？

用户编写SQL并通过Cursor.execute执行，不设置SQL动词白名单。协议响应区分行结果、成功状态及服务器错误；查询获取列与数据，写入／DDL读取实际状态，SQL语法和约束由MySQL判定。

<a id="d01-q09"></a>
### D01-Q09 参数化执行是否为首版必须功能？

首版必须支持SQL与escape参数结合。绑定器按SQL和参数位置推进，escape直接写当前Rust请求，不经过逐值Python SQL字符串；精确契约见D07、D08。

<a id="d01-q10"></a>
### D01-Q10 首版需要哪些连接与会话配置能力？

只提供已确认能力的明确连接参数：D05配置／资源、D06安全、D09解码、D10会话、D11客户端及四项服务端超时。无通用配置字典、初始化SQL回调或未批准字段。

<a id="d01-q11"></a>
### D01-Q11 首批标量输入需要覆盖哪些类型家族？

首版12种精确标量及精确list／tuple的唯一类型表在D07-Q21；memoryview不支持。非有限数、值域、负零和日期时间按D07，不沿用旧实验版不同语义。

<a id="d01-q12"></a>
### D01-Q12 参数结构、escape输出与Rust执行链路如何配合？

escape统一给出值语义和单值／参数行／批次形状，执行器不再按Python类名维护另一份白名单。list／tuple、many／itemize完整规则见D07-Q17／Q18、D08-Q06–Q11；只支持位置绑定，不支持命名绑定。

<a id="d01-q13"></a>
### D01-Q13 NumPy、Pandas、Polars、PyArrow是否第一版直接输入？

NumPy、Pandas、Polars、PyArrow直接输入不纳入首版；experimental已有支持不自动进入新内核。未来获准类型复用现有适配契约、writer及行组装。

<a id="d01-q14"></a>
### D01-Q14 首版是否覆盖子类和自定义对象转换？

首版不以isinstance或任意__str__／__int__／迭代钩子自动接入子类、自定义对象。明确批准的PathLike和tzinfo偏移协议仅在输入边界处理，不扩大为核心Python回调。

<a id="d01-q15"></a>
### D01-Q15 首版是否公开独立escape／mogrify等辅助能力？

首版不公开独立escape或mogrify／SQL预览；两者为明确后续必做能力，未来复用同一绑定／writer与真实会话上下文。

<a id="d01-q16"></a>
### D01-Q16 JSON、RawText、SQLFunction、SQLInterval等专用包装是否首版接入？

JSON、RawText、SQLFunction、SQLInterval输入包装不纳入首版；普通字符串仍为数据，合法表达式写入SQL模板。JSON结果解码由D09单独支持。

<a id="d01-q17"></a>
### D01-Q17 首批结果解码要覆盖哪些数据库类型家族？

首版解码覆盖整数／YEAR、浮点、DECIMAL、文本／ENUM／SET／JSON、二进制／BIT、NULL及日期时间七类。唯一准确映射和可选转换见D09-Q01–Q14；设计例子不是运行证据。

<a id="d01-q18"></a>
### D01-Q18 首版提供哪些结果行形式？

> 现已提供 Arrow、Pandas、Polars 列式游标及流式游标，见[列式与解码说明](../README.md#columnar-results-and-field-decoding)与[查询交付契约](python-boundary-extension-contracts.md#result-delivery)。

首版普通行仅tuple；dict、DataFrame、Arrow输出是明确后续必做能力，具体库与类型另定。未来直接从Rust结果构造，不强制先经过Python tuple。

<a id="d01-q19"></a>
### D01-Q19 首版是否同时提供fetchone／fetchmany／fetchall能力？

提供fetchone／fetchmany／fetchall及迭代，共享读取位置；接口和空结果见D02-Q14–Q18，失败原子性见D09-Q15。

<a id="d01-q20"></a>
### D01-Q20 首版使用buffered还是同时提供streaming结果？

采用有界buffered：execute完整消费当前响应至Rust后返回，fetch按需生成Python。fetchmany不是网络streaming，资源边界按D05和D09。

<a id="d01-q21"></a>
### D01-Q21 首版需要暴露哪些执行和结果元信息？

保留列元信息、行数／影响数、插入ID和警告数；列快照归D09，计数／别名归D02-Q21／Q22及D08-Q13–Q16。不自动SHOW WARNINGS。

<a id="d01-q22"></a>
### D01-Q22 首版是否允许同一连接创建多个Cursor？

同Connection多个Cursor各有原生结果及位置，共享会话、事务和唯一服务器命令执行权。独立本地fetch按D04-Q13保护，不代表多条物理连接或独立事务。

<a id="d01-q23"></a>
### D01-Q23 原生prepared statement是否首版必交付？

首版使用COM_QUERY；服务端COM_STMT_PREPARE／EXECUTE及二进制参数／结果协议延期，批次内模板分析及布局复用照常实现。

<a id="d01-q24"></a>
### D01-Q24 基础批量参数执行是否首版纳入？

Rust推进批量、适用SQL合并及按行分块；many=True不承诺单包或隐式事务。根空参数集合按D08的零参数匹配规则处理；空序列片段保留其独立结构含义。

<a id="d01-q25"></a>
### D01-Q25 多行INSERT拼接／批量融合优化是否首版必须？

自动合并的唯一准确清单归D08-Q18，包括INSERT／REPLACE、VALUE／VALUES、已定修饰词／标识符、固定重复键更新及AS new／AS new(x,y)。其他合法模板逐行，不因不能优化而拒绝执行。

<a id="d01-q26"></a>
### D01-Q26 基本事务是否首版必须支持？

提供begin／commit／rollback与transaction上下文；公共入口见D02，会话及手动分段归D10，异常与收尾归D11。

<a id="d01-q27"></a>
### D01-Q27 保存点与嵌套事务便利接口是否首版纳入？

不提供保存点专用API或嵌套transaction；合适事务内通过普通execute发合法SAVEPOINT等SQL仍交服务器处理。

<a id="d01-q28"></a>
### D01-Q28 单次请求多条SQL是否首版开放？

不协商CLIENT_MULTI_STATEMENTS，无开启入口，不按分号拆SQL。合法字符串中的分号及单语句末尾分号不因此被禁用；多VALUES是一条SQL。

<a id="d01-q29"></a>
### D01-Q29 存储过程、nextset和多结果公开接口是否首版纳入？

不提供完整存储过程、callproc、nextset或公开多结果管理。意外多结果按D08-Q24在原边界内安全排空至同步或关闭并报不支持，不只交第一份结果就称成功。

<a id="d01-q30"></a>
### D01-Q30 LOAD DATA LOCAL INFILE等文件上传能力是否首版开放？

禁用LOCAL客户端文件上传，不宣告能力、不因服务端文件名读取本机。非LOCAL服务器文件SQL仍由服务器处理；安全边界见D06-Q22。

<a id="d01-q31"></a>
### D01-Q31 连接池是否首版必交付？

首版无连接池或隐含借还；应用显式创建并复用独立Connection。

<a id="d01-q32"></a>
### D01-Q32 自动重连与自动重试是否首版提供？

无原对象重连、额外自动建连重试、SQL重放或事务自动恢复；提供D02-Q30的显式ping() -> bool，仅探活、不重连、不自动放在execute前。独立retry按D13-Q15随首版交付，契约见D11-Q33–Q36，不属于execute内部自动重试。

<a id="d01-q33"></a>
### D01-Q33 配置文件、连接URL和环境变量读取是否首版提供？

不自动读取option文件、URL或环境变量连接配置。平台信任等安全组件的真实行为按D06／D13说明，不混同应用配置来源。

<a id="d01-q34"></a>
### D01-Q34 用户注册转换器、认证插件或生命周期回调是否首版开放？

不提供用户converter、认证、初始化及生命周期注册钩子；不能把任意Python回调藏进纯Rust核心。

<a id="d01-q35"></a>
### D01-Q35 协议压缩、额外缓存等连接层优化是否首版必做？

不提供协议压缩及通用跨execute模板缓存；保留同一批次布局复用与安全工作缓冲复用。

<a id="d01-q36"></a>
### D01-Q36 首版承诺什么线程与并行使用范围？

独立连接可并行，同连接服务器命令串行，冲突立即InterfaceBusyError而不隐含排队。空闲连接可顺序跨线程交接；同Cursor与独立buffered fetch按D04／D11分层保护。

<a id="d01-q37"></a>
### D01-Q37 大参数、大结果与资源上限是否首版必须明确？

发送逻辑消息、接收单消息、单结果及单Connection聚合结果内存分别有界；按D05核算真实容量、索引、元信息和临时增长，不以RSS监控替代。

<a id="d01-q38"></a>
### D01-Q38 首版提供到什么程度的诊断与日志？

错误及最小诊断统一归D11，保存实际阶段与执行／事务／连接事实，不默认附参数／完整SQL，不建设额外追踪框架。

<a id="d01-q39"></a>
### D01-Q39 首版需要哪些真实验证，才可以称为完成？

完成须有真实MySQL正确性、安全及完整性能证据；定向保护关键错误／协议边界。正式验收规则见D12，实施环境及采样参数留D13。

<a id="d01-q40"></a>
### D01-Q40 第一版最终交付必须包含哪些可用成果？

交付安装包、源码与锁定依赖身份、准确.pyi和英文文档、实例、逐项结果／证据、限制及回退；首次实际GitHub／PyPI发行及安装核验按D13-Q26完成。构建分发政策和72小时预算已定，技术接线、真实权限及正式启动核对归D13-Q27。

<a id="d02"></a>
## D02 Python公共接口


<a id="d02-q01"></a>
### D02-Q01 使用connect()工厂，还是直接构造Connection？

connect工厂创建Connection，公开Connection类型用于注解／识别；不另承诺直接构造入口。Python配置在入口成为Rust拥有的数据。

<a id="d02-q02"></a>
### D02-Q02 connect()返回前完成建连，还是返回延迟建连的Connection？

connect同步完成握手、必要TLS／认证及会话准备后才返回；不延迟到第一次execute，失败不交付半初始化对象。Connection上下文见Q26。

<a id="d02-q03"></a>
### D02-Q03 连接参数全部仅允许关键字，还是允许一组位置参数？

connect配置全部keyword-only；未知参数TypeError，不通过宽泛kwargs吞掉。以下只汇总各权威题已经确认的参数，不增加新配置或改变None／显式提供的含义；运行时说明和.pyi按同一契约实现。

~~~python
def connect(
    *,
    user: str,
    host: str = "127.0.0.1",
    port: int = 3306,
    unix_socket: PathInput | None = None,
    password: str | None = None,
    database: str | None = None,
    charset: str | None = None,
    collation: str | None = None,
    ssl: SSL | None = None,
    server_public_key_path: PathInput | None = None,
    autocommit: bool = True,
    sql_mode: str | None = None,
    connect_timeout: int | None = 10,
    read_timeout: int | None = None,
    write_timeout: int | None = None,
    operation_timeout: int | None = None,
    tcp_keepalive: int | None = 60,
    net_read_timeout: int | None = None,
    net_write_timeout: int | None = None,
    wait_timeout: int | None = None,
    innodb_lock_wait_timeout: int | None = None,
    max_allowed_packet: int | str = "64MB",
    max_received_packet: int | str = "64MB",
    result_memory_limit: int | str = "256MB",
    total_result_memory_limit: int | str = "512MB",
    decode_json: bool = False,
    decode_set: bool = False,
    decode_bit: bool = False,
    use_decimal: bool = True,
    use_timedelta: bool = True,
    decode_text_strict: bool = True,
    decode_date_strict: bool = True,
) -> Connection: ...
~~~

这是设计签名，不是现有可运行代码。PathInput按D05-Q04／D13-Q05-S02公开；具体类型／取值约束仍按所属题目。host／port的省略与显式传入须由真实参数解析保留，以执行D05-Q03的通道冲突规则；不能因公开展示默认值就丢失此区别。charset／collation均None时采用D05默认组合，仅提供一项按已定目录补齐；ssl=None按通道选择D06默认策略。

<a id="d02-q04"></a>
### D02-Q04 基础连接字段采用哪些正式名称，是否提供同义别名？

基础字段host、port、user、password、database、unix_socket；无db／passwd别名。输入／默认／冲突详见D05。

<a id="d02-q05"></a>
### D02-Q05 首版是否公开可复用的连接配置对象？

不公开ConnectOptions；应用可自行字典解包。Rust保存原生配置，不保留Python字典；未来配置类按实际需求扩展。

<a id="d02-q06"></a>
### D02-Q06 conn.cursor()直接返回Cursor，还是返回CursorManager？

connection.cursor()直接返回Cursor并支持with，无CursorManager或acquire别名。选择器见Q26-T02；七项解码选项及复制／生效边界归D09-Q07／Q08。

<a id="d02-q07"></a>
### D02-Q07 SQL执行只公开在Cursor，还是Connection也提供快捷execute？

用户SQL只通过Cursor.execute／executemany，无Connection.execute／query快捷入口；连接本身提供已定会话、事务和连接操作。

<a id="d02-q08"></a>
### D02-Q08 SQL模板只接收str，还是也接收已编码bytes？

> 现行绑定拒绝可变 `bytearray`，见[共享转码规范](共享转码与Escape核心开发规范.md)与[全类型对照表](共享转码MySQL与JSON全类型输出对照表-20261113.md)。

sql只接受str，拒绝bytes模板及任意str转换；绑定值bytes／bytearray仍支持。严格编码与定位按D07-Q06。

<a id="d02-q09"></a>
### D02-Q09 execute的参数名、默认值和控制开关怎样暴露？

公开调用形式：
~~~python
def execute(
    self: Cursor,
    sql: str,
    args: EscapeInput = ...,
    *,
    many: bool = False,
    itemize: bool = True,
) -> int: ...
~~~
sql／args可位置或关键字，many／itemize仅关键字且严格bool。省略号只是存根缺省表示；实际入口按D04-Q17保留是否传入args，不用None混同，绑定API在D13落实。

<a id="d02-q10"></a>
### D02-Q10 没有传args，与显式args=None，是否必须区分？

未传args按原SQL执行、不处理%s／%%模板；显式None为一个NULL。根空序列的零位置／整体片段角色按D08-Q10／Q27，不按占位符数量猜形状。

<a id="d02-q11"></a>
### D02-Q11 除many=True外，是否提供executemany便利方法？

executemany(sql,args)等价execute(sql,args,many=True,itemize=True)，共用绑定、总截止、分块、错误及空集合语义，无平行实现。

<a id="d02-q12"></a>
### D02-Q12 单次execute返回影响／结果行数，还是返回Cursor以便链式调用？

全部成功返回实际计数int；失败抛异常，不返回False、部分成功数或Cursor链式接口。

<a id="d02-q13"></a>
### D02-Q13 批量成功时返回合计整数，还是公开BatchResult对象？

批量计数取实际响应并按D08汇总；失败保留真实已确认进度，不公开BatchResult，不以输入长度推算affected rows或已提交记录。

<a id="d02-q14"></a>
### D02-Q14 fetchone读尽时返回None，还是抛StopIteration？

fetchone() -> tuple[object, ...] | None；有效结果耗尽None，SQL NULL行是(None,)。无当前行结果InterfaceError，迭代耗尽StopIteration。

<a id="d02-q15"></a>
### D02-Q15 fetchmany默认取多少行，arraysize如何生效？

fetchmany(size: int | None = None)返回tuple行组成的tuple；None用arraysize，默认1。arraysize严格正int，size允许0但仍检查当前行结果和Cursor；0不推进。拒绝bool、负值及非法类型。

<a id="d02-q16"></a>
### D02-Q16 fetchmany／fetchall的外层使用tuple，还是list？

fetchall() -> tuple[tuple[object, ...], ...]，取剩余行，耗尽空tuple；不返回list或重新查询。

<a id="d02-q17"></a>
### D02-Q17 首版Cursor是否支持for迭代？

iter(cursor)是自身，next按当前位置取tuple行，耗尽StopIteration；与所有fetch共享位置，break不重置。

<a id="d02-q18"></a>
### D02-Q18 没有执行过SQL／当前无行结果集时，读取如何表现？

未执行或仅状态时fetch／next报InterfaceError；合法零行查询有列信息，返回None／空tuple／StopIteration。不能把两类无行混同。

<a id="d02-q19"></a>
### D02-Q19 同一个Cursor再次execute，是否直接替换尚未读完的旧结果？

精确切换点唯一见D08-Q21：首个完整请求进入发送步骤前清旧结果／缓存，此前本地失败保留旧结果和位置；开始发送后失败不恢复旧操作。其他Cursor及外部不可变快照不变。

<a id="d02-q20"></a>
### D02-Q20 description、columns与ColumnInfo如何分工？

只读description采用PEP 249七项tuple，columns为不可变Columns序列，提供names、keys和ColumnInfo。无行结果时description=None、columns为空；合法零行查询保留列。字段排序、key、索引／切片及缓存的唯一详细定义迁至D09-Q19–Q25。

<a id="d02-q21"></a>
### D02-Q21 影响行数、插入ID、警告数采用哪些属性名及归属？

只读rowcount、lastrowid、warning_count；提供row_count／affected_rows和last_row_id别名。已知计数共享同一事实；未知值见Q22，批量来源见D08。内部事务／PING等不覆盖用户Cursor状态。

<a id="d02-q22"></a>
### D02-Q22 尚无结果或信息不可用时，元信息返回None、-1还是0？

rowcount未知为-1；row_count／affected_rows未知为None，已知0均为0。lastrowid／last_row_id无可用ID或响应原始ID为0时None；warning_count未知None、已知0仍为0。批量成功时行数／警告累计，ID取末次实际命令，不推算连续自增范围。失败调用与旧结果的切换、整体计数未知及确认前缀诊断，统一见D08-Q21／Q22；不能将部分成功计数作为整次调用结果。

<a id="d02-q23"></a>
### D02-Q23 Connection／Cursor的close返回什么，重复关闭怎样表达？

两种close成功返回None；首次关闭收尾完成后重复调用幂等，真正重叠的关闭仍按D11报忙，不能只因closed=True就提前返回成功。Cursor.close仅关闭自身；Connection.close终止共享传输，新命令不可再发；实际关闭失败、缓存及旧结果读取边界归D11-Q27–Q31。

<a id="d02-q24"></a>
### D02-Q24 关闭状态使用.closed属性，还是.closed()方法？

Connection／Cursor的closed是只读bool属性，无I/O；False不保证网络健康，关闭不可逆，原对象不重开。

<a id="d02-q25"></a>
### D02-Q25 Cursor是否直接支持with，退出时影响哪些对象？

with connection.cursor(...) as cur进入返回自身，退出只关闭Cursor，不自动控制事务。主要错误／清理优先级唯一见D11-Q16–Q22。

<a id="d02-q26"></a>
### D02-Q26 Connection的with只管理关闭，还是也自动提交／回滚？

with connect(...) as conn返回同一Connection，退出关闭，不自动提交；服务器结束未提交事务不冒充客户端确认ROLLBACK。事务管理使用conn.transaction(...)。

<a id="d02-q26-t01"></a>
#### D02-Q26-T01 transaction()如何划分事务与连接生命周期？

transaction先确认START TRANSACTION，再交Cursor执行正文；正常出口确认COMMIT后关闭本次Cursor，健康Connection继续可用。异常、未知及清理细则归D11-Q18–Q22。

<a id="d02-q26-t02"></a>
#### D02-Q26-T02 cursor()与transaction()如何共用Cursor类／结果类型选择参数？

> 现已提供 Arrow、Pandas、Polars 列式游标及流式游标，见[列式与解码说明](../README.md#columnar-results-and-field-decoding)与[查询交付契约](python-boundary-extension-contracts.md#result-delivery)。

cursor／transaction可位置或关键字传可选cursor选择器；省略、None、本库Cursor类、tuple类型标记均选普通Cursor。库内身份映射一次到Rust输出格式，不运行用户构造钩子。首版不接收dict／DataFrame标记，未来同步准确Cursor及fetch注解。

<a id="d02-q26-t03"></a>
#### D02-Q26-T03 事务异常退出及COMMIT／ROLLBACK结果未知时怎样处理？

正文、事务控制及清理可能接续失败；只传播一个主异常。主异常属于SQLAeroError时，后续独立失败经error.error_info.additional_errors读取；标准／用户原异常保持原身份，只补必要notes，不强加ErrorInfo。完整逐场景表、主次和未知事实归D11-Q15–Q22。

<a id="d02-q26-t04"></a>
#### D02-Q26-T04 进入transaction()时，连接上已有事务怎么办？

已有活动事务或transaction作用域时本地拒绝进入，不发BEGIN、不接管原事务、不执行正文。复用已确认状态和本地作用域标记，无额外检查查询；可靠性见D10-Q09／Q13／Q14，错误按D11为InterfaceError。

<a id="d02-q26-t05"></a>
#### D02-Q26-T05 transaction作用域内能否手动commit／rollback／begin？

进入后允许手动commit／rollback／begin及继续SQL／改autocommit；作用域不等于单一原子事务。正常出口提交当时事务，异常传播按安全条件回滚当时事务，最后关闭Cursor；已提交A不因B失败回滚。手动边界／DDL／捕获错误归D10-Q08–Q12。

<a id="d02-q27"></a>
### D02-Q27 begin／commit／rollback的成功返回是什么？

begin／commit／rollback成功None，失败或结果未知抛异常；按D10-Q10实际发送命令，无事务重复结束也不凭本地标记省请求；原始SQL保持MySQL语义。

<a id="d02-q28"></a>
### D02-Q28 autocommit如何读取及运行时切换？

autocommit只读bool；set_autocommit(enabled: bool) -> None严格内置bool。可靠同值且完成必要检查可省请求，改变须服务端确认；语义和失效规则见D10-Q07–Q09。

<a id="d02-q29"></a>
### D02-Q29 首版是否公开最小的只读连接身份信息？

只读server_version: str与connection_id: int，来自握手，无额外查询；关闭后保留本次连接身份，不代表仍存活。

<a id="d02-q30"></a>
### D02-Q30 首版是否提供只探活、不重连的ping？

ping() -> bool主动COM_PING：可信正常响应True；已关闭、约定断线／探活超时False，先作废不安全连接。忙冲突、协议／程序错误和中断仍抛异常；不全捕获成False。无重连参数、不重放、不自动在execute前探活，不重置事务；细则见D11。

<a id="d02-q31"></a>
### D02-Q31 Python异常家族与公开入口

errors公开D11-Q02异常树和SQLAeroWarning；主异常只读message、code、is_server_error、error_info。标准／用户错误与中断保留，完整码表、单主异常及retry唯一由D11定义。

<a id="d03"></a>
## D03 Rust内核架构、依赖与复用


<a id="d03-q01"></a>
### D03-Q01 自己掌握精简驱动核心，还是封装完整的现成Rust MySQL驱动？

采用自有精简会话／执行核心，掌握escape／绑定、请求、结果布局及decode；协议、认证、TLS、密码学优先复用成熟公开组件。不封装两套完整驱动作为产品后端，不预建切换框架，不据“自行实现”宣称更快。参考源码身份见文首来源表。

<a id="d03-q02"></a>
### D03-Q02 成熟协议和安全组件复用到哪一层？

优先复用mysql_common公开codec／packets／auth等适用能力，包括帧、握手／OK／ERR／列定义和认证计算；TLS／密码学交成熟组件。本项目负责能力协商、消息顺序、认证切换、截止、状态及失败收尾。调用认证组件不等于服务器已确认认证完成，依赖的额外功能不自动成为本库能力。

<a id="d03-q03"></a>
### D03-Q03 纯Rust核心与Python绑定怎样划分crate？

同一Cargo workspace内先设纯Rust核心与Python绑定两个包：绑定依赖核心，核心不依赖PyO3。内部职责用module组织，不一模块一crate；同进程链接，不引入进程通信。名称按[D13-Q04](#d13-q04)，构建配置由D13后续题目落实，分crate本身不保证零开销。

<a id="d03-q04"></a>
### D03-Q04 内部模块怎样划分，依赖方向是什么？

| 所属 | 职责 | 边界 |
| --- | --- | --- |
| Rust／PyO3绑定 | 公共类、输入reader、最终Python值／异常、按需缓存 | 不执行网络，不把Python对象传进核心 |
| 核心配置 | 参数／路径／大小归一化 | 动态事实由会话持有 |
| 会话／执行器 | 建连、命令、事务、关闭及权威状态 | 编排下层能力，不复制另一会话 |
| SQL绑定／分块 | 扫描、位置推进、已定合并及按行分块 | 调writer直接写当前请求 |
| escape writer | 准确值、编码、SQL模式下的字节写入 | 不依赖Cursor或Python |
| 协议／认证 | 公开成熟包能力和认证计算 | 不反向依赖执行器 |
| 传输 | TCP／Unix／TLS实际读写与等待 | 不解释SQL |
| 结果／decode | 原生存储、字段边界及准确解析 | 最终Python对象留输出边界 |
| 错误 | 原生错误和必要事实 | Python异常在出口形成 |

会话／执行器依赖SQL、协议、传输、结果能力；SQL调用writer，结果调用decode；底层不反向依赖绑定／Cursor。文件可按真实规模合并，普通函数直接调用，不为分层额外加转发层、trait或逐值容器。

~~~mermaid
flowchart LR
    P[Python输入] --> B[Rust绑定reader]
    B --> W[绑定器与escape writer]
    W --> R[Rust自有请求]
    R --> N[协议与sync传输]
    N --> M[(MySQL)]
    M --> N
    N --> S[Rust结果与列策略]
    S --> D[decode与输出边界]
    D --> O[最终Python值或异常]
~~~

<a id="d03-q05"></a>
### D03-Q05 Python数据读取和Rust escape编码怎样分工？

绑定reader驱动增量读取，将一个值或必要小单元的准确原生数据／安全视图交核心绑定器与writer，直接追加当前请求。核心不获取下一行的Python回调，不先物化整批通用Value树；必要快照仍执行。

例：SELECT %s,%s配(42,"Alice")直接构建同一Rust请求的整数和文本片段，不先创建两份Python SQL字符串。未来类型符合已有值／形状契约时局部扩展适配，新增语义才扩展必要契约。

<a id="d03-q06"></a>
### D03-Q06 跨模块传递什么类型，是否直接使用上游Value／Row？

只为实际边界定义必要的请求字节、绑定形状、编码上下文、结果／字段视图和结构化错误。机器值直接传值，精确Decimal等用准确表示；适用上游公开类型可局部直接复用，不强制全链路Value／Row或整批装箱。

例：Decimal("1234567890.123456789")不能先变f64；字段范围必须关联有效存储拥有者，不能只传悬空指针。

<a id="d03-q07"></a>
### D03-Q07 Connection、执行器、Cursor和结果分别由谁持有？

共享Rust连接状态拥有会话、协议和传输；各Cursor持有自己的原生结果、读取位置及必要连接引用。执行完成后移交结果所有权或安全拥有者句柄，不设置无必要的连接集中结果登记框架。

例：A查询1、B查询2后，两者仍各读自己的结果；命令执行都经过同一连接执行权，不能靠独立Cursor锁绕过忙状态。

<a id="d03-q08"></a>
### D03-Q08 会话事实、编码上下文和Cursor结果在哪里更新？

Rust共享会话是当前状态唯一权威。操作取得执行权后取本命令一致上下文；响应更新可确认事实。用户Cursor计数／元信息与内部事务／PING命令分离，已缓冲结果保持自身解码上下文。Python元信息缓存从对应不可变结果快照生成，不维护各Cursor“当前会话”副本或全局失效框架。

<a id="d03-q09"></a>
### D03-Q09 共享流程与阻塞／异步I/O怎样拆开？

sync与未来async共享SQL／writer、协议编解码、认证计算及必要步骤状态、会话更新、结果／decode和错误规则；分别用阻塞或异步I/O推进。允许少量清晰的流程控制差异，不为消除文本重复预建整个驱动的通用动作状态机、宏引擎或线程池伪异步。首版不实现async，也不选定Tokio。

<a id="d03-q10"></a>
### D03-Q10 TCP、Unix socket和TLS怎样接入sync传输？

TCP、适用目标上的Unix及TLS统一提供实际字节收发能力，建连或TLS升级时选择传输形态。协议负责分帧／序号和消息边界，传输处理部分读写、flush、时间约束及实际错误；不能假设一次read是完整包。escape／decode不因传输另建实现，TLS顺序按D06，平台通道边界见D05-Q02／Q03。

<a id="d03-q11"></a>
### D03-Q11 哪里使用具体类型、泛型、枚举或动态派发？

逐值热路径优先普通函数、具体类型或必要静态派发；有限模式在连接、列或批次边界准备后复用。传输等异构边界允许小枚举、必要泛型或局部动态派发，不把差异传播到每个值。必要NULL／长度／合法性检查仍在实际循环执行；具体选择以安全、维护及实测成本判断，不逐项请求用户审批。

<a id="d03-q12"></a>
### D03-Q12 请求、收包与结果缓冲怎样交接和复用？

优先移交有效原生存储所有权／共享拥有者；活跃结果保留的空间不得被新请求覆盖。请求及接收工作区仅在引用使用结束后复用；跨协议块整理等必要复制允许。元信息独立保活，不因旧Columns仍在就保留所有旧行。具体Vec／Bytes、布局和缩容阈值由实现选择，不预建全局内存池。

<a id="d03-q13"></a>
### D03-Q13 怎样使用上游接口，避免补丁层和长期fork？

维护一套共享Rust核心，操作系统、CPU架构和Python版本差异优先由标准库及成熟公开组件承担。直接用适合的公开上游接口，仅在真实能力／语义差异做集中、很薄的传输、绑定或构建适配；能在编译期、初始化或建连边界确定的选择不散入逐值热路径。平台能力不同须清晰表达，支持声明依实际目标验收，不承诺所有目标具有同一种本地通道，也不复制多套SQL／escape／decode核心。

本库专用、可同源实现的逻辑按自身数据流设计；成熟依赖可以因平台差异、正确性／安全或可维护性而采用，不只以平台差异作为唯一准入理由。先用已选组件形成真实调用路径和首版基线，在计划内结合必要功能／性能验证检查适配、分配／复制及维护成本。能够自写不证明更快或更安全，组件成熟也不自动证明满足本库契约；依赖数量减少不单独作为替换收益。

遇已复现功能／安全或实测性能阻碍，先核对公开低层接口、适用修复版本，再用有界、定向小原型评估最小替代。验证须能改变采用决定、完整成本装得下原预算及必要交付；不为选库预建两套完整后端或默认重写全部协议／JSON解析器。拟改变已定依赖路线时，提交具体收益、正确性／安全证据、维护与重验成本一同讨论；通过既定取舍后替换受影响路径并移除被替代实现。不默认长期fork，有限依赖修改仍说明身份、许可和升级／安全维护成本，遵循当时授权与预算。

<a id="d03-q14"></a>
### D03-Q14 怎样参考experimental并实现正式核心？

experimental是经验／算法及约定速度参照，正式结构、返回类型和依赖不受旧实现牵制。按新内核的MySQL语义、所有权与完整数据流采用或重写直接安全代码，不以保留函数／移植数量为目标。冻结官方与experimental v23保持原样，新的正确性和性能须实际验证。

<a id="d03-q15"></a>
### D03-Q15 依赖、feature、版本与来源怎样固定？

只选满足首版能力、平台、安全及维护的一组兼容依赖／必要feature；核心不因依赖图引入PyO3，sync不提前引入async运行时。开发方案在实施授权前必须明确各角色实际采用的成熟Rust库、版本／feature及主要替代方案的取舍，D13-Q10–Q13分别定案，Q27统一复核组合；不能把研究时列出的若干库名当作已完成选型。

> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

free-threaded／NoGIL是已明确的后续实现目标，首版不实施；当前架构和依赖选择须提前保留可维护接入路径，不仅将它列作可有可无的选型加分。结合未来async复用，纯Rust组件核对实际使用的拥有关系、线程要求及共享状态；Python边界组件核对对应版本的free-threaded接口／ABI能力、依赖限制和迁移成本。不因使用Rust或PyO3便宣称整个扩展已支持NoGIL，不以GIL作为原生共享状态的永久同步前提；优先有清晰支持或可维护迁移路径的组合。遇当前功能／精度／安全／性能与后续目标的真实冲突，给出具体替代及成本取舍再决定，不静默放弃NoGIL目标或牺牲当前契约，也不为预留提前实施首版外路径／空壳框架。首版运行时范围归D13-Q01。

Cargo.toml声明范围／feature，workspace Cargo.lock纳入版本管理，正式产物记录实际解析、feature、目标和工具链身份。方案阶段明确组合及尚需实际验证的事项；首次获准实施薄片验证实际可构建性，未通过时按既定规则调整，不在当前讨论阶段擅自构建。研究版本不是已冻结构建组合。

优先公开发行版，必要Git来源固定commit并保留许可／来源；跟进真实安全或API需求，不自动追latest。核对feature合并及有实际影响的重复依赖，不穷举组合或以all-features掩盖缺项。

<a id="d03-q16"></a>
### D03-Q16 本板块怎样判定讨论完成，后续怎样衔接？

架构设计已确认；模块职责、依赖、输入到结果的数据流及所有权可以解释。具体结构体／helper不必预先穷尽，依赖／构建选型与实施安排留D13。获准实施后先跑通建连→参数化执行→Rust结果→Python tuple→事务／关闭，再扩展首版；设计定稿不等于实现验收。

<a id="d04"></a>
## D04 数据流、拥有关系与GIL


<a id="d04-q01"></a>
### D04-Q01 不可变str／bytes编码前优先安全借用，还是先复制？

不可变str／bytes在所选解释器和PyO3保证的有效生命周期内保活并安全借用，直接编码到Rust自有请求；必要转码／快照允许分配。网络阶段不依赖Python视图，不把Python str内存假定为连接编码，也不将不可变源规则套到可变嵌套元素。

<a id="d04-q02"></a>
### D04-Q02 bytearray怎样保持读取期间安全？

> 现行绑定拒绝可变 `bytearray`，见[共享转码规范](共享转码与Escape核心开发规范.md)与[全类型对照表](共享转码MySQL与JSON全类型输出对照表-20261113.md)。

精确bytearray在地址／内容稳定且满足Rust别名规则的保护区段直接读写入请求。常规GIL构建须持GIL、不执行Python或释放GIL，且无并发原生写入；离开保护或接口只安全提供副本时按单值取必要原生快照，不深复制整批。结束借用后才执行可重入Python或网络阶段；不扩展到任意buffer或memoryview。

<a id="d04-q03"></a>
### D04-Q03 list／tuple及嵌套元素的引用怎样保持有效？

边界保活精确list／tuple，逐项读取并立即编码；安全借用适用时直接用，可能重入、延长存活或接口要求时保留必要元素强引用。嵌套元素各守自身安全契约，不因外层tuple不可变就认定所有内容稳定；不全量复制容器或读取私有布局省引用。

<a id="d04-q04"></a>
### D04-Q04 批量输入的一致性以整次调用还是当前请求为单位？

当前已构建的Rust请求字节是稳定单元，后续块回到合法输入阶段再准备；不承诺函数入口的整批快照。调用方须在整个execute／executemany返回前保持容器及可变嵌套内容不变。违反约定不能成为失效指针或省边界检查的理由；不承诺检测所有修改，不为此深复制、预扫描或建通用锁框架。

<a id="d04-q05"></a>
### D04-Q05 分块时谁保留Python输入，谁推进Rust请求？

绑定层在整次调用期间持有Python输入必要引用和原生行／元素进度；受保护读取后驱动核心绑定器／writer构建当前块。核心只处理原生请求、响应、I/O和状态，不持有Python迭代器或调用取下一行回调。

流程：边界准备块1→核心收发／确认→边界准备块2→核心执行→返回汇总；分块不是新Python调用或隐式提交。

<a id="d04-q06"></a>
### D04-Q06 哪些阶段附着解释器，哪些阶段释放GIL？

读取Python、依赖Python存储的临时视图及最终对象／异常构造时附着解释器；当前请求已原生拥有后，释放GIL完成同步网络等待及适合连续运行的原生处理。下一块／输出时恢复。按阶段切换，不逐值反复切GIL；首版保持sync，不新增后台线程或Tokio。

<a id="d04-q07"></a>
### D04-Q07 值怎样准确交给writer而不构建整棵通用Value树？

reader交付准确原生值、分量或有效视图，writer直接追加字节；无需通用Value树、逐值装箱和中间Python SQL结果。Decimal不经过f64，整数不为统一表示丢精度。类型与结构契约见D07，API的参数形状见D08。

<a id="d04-q08"></a>
### D04-Q08 缓冲扩容、移动或跨块时，字段视图怎样保持有效？

跨步骤片段用明确拥有者加有效范围／索引或既有安全共享视图；临时切片只在有效借用期使用。缓冲扩容后重新从当前存储取得范围，不保留旧地址；清空／复用后旧范围失效。移动Vec所有权不当然移动其堆分配，不为所有权交接无条件复制。

<a id="d04-q09"></a>
### D04-Q09 原生结果字节、字段位置与列元数据怎样共同保活？

原生结果拥有行字节、必要定位及解码依据；列元信息独立不可变，由结果和列对象按需共享。Columns／ColumnInfo不反向持有整个Cursor、连接或行存储。旧元信息外部引用保持有效，已无使用者的旧行可释放，核算规则见D09-Q25／Q26。

<a id="d04-q10"></a>
### D04-Q10 协议解析、字段decode与Python物化分别何时发生？

接收时完成必要协议结构／字段边界及终止状态检查，完整消费响应后才发布execute成功。字段通常在fetch所需行上按列策略解析，必要原生预解析允许；最终Python值可紧邻decode构造。不能把未读网络响应或协议校验推到fetch，也不强制先构造所有字段的通用对象／副本。

<a id="d04-q11"></a>
### D04-Q11 Python输出如何按需创建，并独立于可复用Rust工作区？

最终Python tuple及字段对象须拥有自身值／数据或有效引用，不伪装借用Rust临时／可复用工作区。允许必要输出复制和安全复用不可变对象引用；未请求行不物化。保存first_row后执行新查询、释放Rust结果或关闭连接，first_row仍准确有效。

<a id="d04-q12"></a>
### D04-Q12 Python包装对象与Rust连接／Cursor状态的生命周期怎样对应？

Connection包装持有权威Rust连接状态的安全拥有引用；Cursor包装持有自身状态及同一连接的必要引用。Rust拥有关系保护存储，显式closed状态控制是否还能执行；不能用Python父对象地址或裸指针保活。Cursor.close不关闭健康连接或其他Cursor；其他关闭与读取边界归D11。

<a id="d04-q13"></a>
### D04-Q13 释放GIL后，连接执行权及同一Cursor访问怎样保护？

连接执行权覆盖上下文取得、必要准备、整次分块、收发、状态和失败收尾，不因切GIL或换块释放给另一命令。冲突execute／ping／事务控制立即报忙；同Cursor重叠execute／fetch／close也按操作保护。

其他Cursor的独立buffered fetch只需自身保护，不无故持连接大锁。不得持GIL等待另一执行者归还GIL或连接锁；具体原语按实际所有权选择，不固定Arc／Mutex配方或无依据unsafe Send／Sync。transaction整个Python正文不长期占有命令执行权。

<a id="d04-q14"></a>
### D04-Q14 输入失败、Rust执行失败或中断时，哪些资源必须释放？

普通内存、引用、buffer导出和操作保护按Rust作用域／拥有者释放；Python引用操作限合法解释器状态。可报告失败的网络／协议清理显式执行，不藏进析构。当前构建失败不发不完整SQL，既有确认前缀不伪装未执行；先处理协议／连接状态再释放busy。

完整服务器ERR不必无条件断线；部分发送、未完整响应或中断无法证明同步时按D11作废。主因保留，后续失败只补诊断。

<a id="d04-q15"></a>
### D04-Q15 原生指针与unsafe使用的准入和隔离边界是什么？

公开安全接口优先；FFI必需或有具体证据的直接路径可局部unsafe，明确必要性／收益、有效拥有者、GIL／别名／长度／重入条件及维护成本，并写清英文Safety／SAFETY注释。不要以unsafe为默认提速开关，也不以安全为由堆重复检查；验证与真实改动相称且计入预算。

<a id="d04-q16"></a>
### D04-Q16 临时快照、工作容量及活跃结果怎样计入内存边界？

核算同一时段实际存活的输入暂存、请求／协议工作区、收包、定位、解码依据、活跃结果、元信息及输出构造空间；共享底层只计一次，真实副本、预留容量与扩容峰值都考虑。公开四项限额的精确范围由D05／D09决定，不能统称全进程RSS限制。合理保留常规容量，在自然边界释放闲置异常大峰值，不每字段缩容。

<a id="d04-q17"></a>
### D04-Q17 本板块怎样判定讨论完成，并衔接D05？

本板块拥有／借用／GIL／并发／失败及unsafe设计已确认。入口须区分未传args和显式None，准确绑定解析API依D13选定版本落实；不靠默认None丢失存在性。后续具体值语义、限额、decode和生命周期分别按其所属板块，不在本节复制第二份规则。

<a id="d05"></a>
## D05 连接配置、网络与资源限额


<a id="d05-q01"></a>
### D05-Q01 首版以哪个MySQL服务器版本作为实现和验收基线？

正式支持及验收MySQL 8.4 LTS、9.7 LTS，同一Rust内核按实际协议能力处理必要差异，不维护双内核或逐值版本分支。其他MySQL系列／MariaDB／TiDB不纳入保证；不要求仅按版本号一律拒连，但真实能力／安全条件仍必须满足。版本依据为原讨论固定的官方资料，不将研究日期的“最新”写成永久事实。

<a id="d05-q02"></a>
### D05-Q02 客户端平台如何划分，如何避免承诺未验证环境？

首版客户端在macOS开发、构建和验收，TCP及Unix均覆盖。源码从首版起按D03-Q13保持共享核心，由成熟组件承担系统差异；Linux／Windows实际构建、必要适配、分发及平台验证在首版完成后推进，不因此预先维护多套内核。macOS客户端连接Linux服务器不代表Linux客户端已验证；具体macOS架构／系统范围见D13-Q03。

<a id="d05-q03"></a>
### D05-Q03 TCP与Unix socket如何选择，默认地址及冲突怎样处理？

默认TCP host=127.0.0.1、port=3306；显式unix_socket选择该路径，host／port应省略。socket与任一显式TCP字段同时传入时报参数冲突，即使该值等于默认值；省略后应用的默认不算显式冲突。localhost仍按TCP解析，不找socket；失败不换通道。

TCP为跨平台共同通道，Unix socket用于适用的macOS／Linux。已确认的未来Windows边界为TCP，不随本方案接入named pipe／shared memory；合法配置显式选择本库当前目标不支持的unix_socket通道时，网络前报NotSupportedError，使用本库客户端code、is_server_error=False，信息说明不支持的通道及TCP替代入口。参数类型／互斥错误仍按原契约；不按Windows版本号猜测支持，不探测后静默换通道。该边界表示本库MySQL传输准入，不表示所有Windows版本均无AF_UNIX能力。

正确实例：Windows客户端用host="127.0.0.1"、port=3306连接本机MySQL仍走TCP；显式给unix_socket路径则按上述能力边界拒绝。Named Pipe不纳入本库支持范围，也不列为后续待接入功能；shared memory仍不在本版范围。

<a id="d05-q04"></a>
### D05-Q04 地址、端口和socket路径接受哪些形式，入口检查到什么程度？

host非空str，无URL／内嵌端口／NUL；IPv6不带URL方括号。port为1–65535的int，拒绝bool、数字字符串和显式None；host显式None也拒绝。

所有实际路径参数统一接受str、pathlib.Path、os.PathLike[str]／os.PathLike[bytes]，不另开放裸bytes入口。边界通过标准路径协议一次转为无损Rust PathBuf／OsString，后续用Path API，不强制UTF-8、不任意str转换、不字符串拼分隔符。拒绝空文件系统表示／NUL，保留相对路径、符号链接和..语义；不自动canonicalize、展开~／环境变量或改到项目目录。相对路径按实际使用时进程目录；存在／权限交真实打开／连接报告，避免先查存在的竞争。

PathLike协议只在合法Python入口调用；SQL、主机和数据库名称不是路径。本契约不自行增加CA目录等未批准参数。

<a id="d05-q05"></a>
### D05-Q05 DNS、IPv4／IPv6和多个解析地址怎样处理？

IP直接处理，主机名用成熟系统解析，按返回顺序在同次connect总截止内尝试IPv4／IPv6可用地址；TCP成功后进入TLS／认证，后续安全／认证失败不换地址重试。保留原预期身份，不用解析所得IP替换域名验证。无自建DNS缓存、并发竞速或重连框架。

<a id="d05-q06"></a>
### D05-Q06 首版需要哪些TCP选项，哪些保持系统默认？

TCP 建连时启用 TCP_NODELAY。`tcp_keepalive` 接受 1–32767 的内置整数，默认空闲 60 秒后首次探测，间隔固定 10 秒，次数沿用系统默认；传 `None` 关闭探测。Unix 路径与显式 TCP 参数互斥，Unix 连接读回 `None`。连接关闭后仍可读取该只读属性。没有后台心跳或 SQL 保活。仍按完整请求／协议块收发，不逐字段系统调用；keepalive不替代ping、超时或服务器空闲超时，也不保证快速断线检测。

系统管理员通过 `sysctl` 调整探测次数会改变检测时间。对端崩溃或重启后若返回 TCP RST，连接可立即报错。发送中的数据未获确认时由 TCP 重传计时器处理，应用可用 `write_timeout` 限制无进展的写等待。

<a id="d05-q07"></a>
### D05-Q07 user和password哪些必填，缺省与空值怎样解释？

user必填非空str，不默认系统账号／root；password: str | None=None，None表示未提供密码，仍参与正式认证并由服务器决定。提供密码时必须非空str，不strip或隐式转换。身份字段NUL／编码及秘密生命周期见D06-Q19／Q20；密码None与execute的SQL NULL无关。

<a id="d05-q08"></a>
### D05-Q08 初始database的缺省、空字符串和设置时机怎样确定？

database: str | None=None；None不选择初始库，非空str要求connect成功前选定该库；空串／错误类型拒绝。优先复用登录协议已生效选择，否则使用必要协议能力，不重复USE。不存在／无权限按真实错误终止建连。

<a id="d05-q09"></a>
### D05-Q09 首版字符集支持到哪里，怎样保持SQL和参数同一编码？

> 现行配置支持显式选择 `utf8mb3` 及其排序规则，仅限 BMP，见[字符集实现路线](charset-implementation-routes.md)。

维护一份来源可追溯、按8.4／9.7核对的原生charset／collation目录及编码映射，覆盖两目标允许的客户端连接字符集，但排除utf8mb3。目录真实collation ID必须与MySQL匹配，不能用数组位置或截断编号；名称入目录与Rust实际编码器能力分别验收。

入口去外围ASCII空白、ASCII大小写不敏感查表；空名、未知名、错误类型及不合法组合拒绝。仅批准utf8／utf-8→utf8mb4别名；显式utf8mb3及其collation拒绝，不替换旧utf8_*前缀。ucs2／utf16／utf16le／utf32按协议不能作客户端连接编码，元数据目录可保留其真实信息。

配置一次选择编码器，SQL模板与文本参数融合严格编码和实际转义模式写当前Rust请求，不逐值查目录、调用Python codec或把完整Python SQL再转码。目录默认、参数组合见Q10；运行中实际编码角色归D10-Q05，结果名称／数据各按D09解释。参考SQLCyCli的独立管理概念，不继承其旧表排列编号、空串缺省和collation单传缺陷。

<a id="d05-q10"></a>
### D05-Q10 collation怎样配置，如何与字符集匹配？

charset: str | None=None、collation: str | None=None：

| 实际提供情况 | 解析 |
| --- | --- |
| 两者省略／None | utf8mb4／utf8mb4_0900_ai_ci |
| 仅charset | 本库已核定该字符集的默认collation；utf8mb4及其别名固定0900_ai_ci |
| 仅collation | 由目录反推唯一所属charset |
| 两者均提供 | 严格核对归属并保留显式选择，不互相覆盖 |

默认映射按支持目标核对后随库固定，不临时跟随任意服务器自定义默认；本地合法但服务器不支持时初始化失败，不静默改组。设置连接collation不改表／列既有collation，客户端不实现排序算法。

例：latin1或仅latin1_swedish_ci都得到latin1／latin1_swedish_ci；" UTF-8 "得到utf8mb4／0900_ai_ci；可显式选utf8mb4_0900_as_cs或utf8mb4_bin。general_ci为PAD SPACE、0900_ai_ci为NO PAD，尾空格比较语义不同，不因此删数据或未经测量声称某一更快。

<a id="d05-q11"></a>
### D05-Q11 除核心字段外，首版允许哪些初始化配置入口？

初始化仅通过已定专用参数，无init_command／init_sql、任意session_variables字典或Python回调。SQL模式、UTC／autocommit归D10；SSL归D06；七项本地解码参数归D09；四项服务端超时归D11。专用初始化由Rust完成并确认后才交付Connection，应用自定义SQL在connect后普通execute。

<a id="d05-q12"></a>
### D05-Q12 协议capability由谁决定，用户能否直接传任意位掩码？

Rust按服务器能力、本版实现和用户配置协商capability，只声明实际可履行的能力；首版无原始client_flags参数。必要能力缺失明确失败，可选替代必须成熟且有验证，不为连接成功降低安全策略。首版不协商压缩、LOCAL上传或多语句。

<a id="d05-q13"></a>
### D05-Q13 是否启用CLIENT_FOUND_ROWS，UPDATE行数怎样解释？

不启用CLIENT_FOUND_ROWS，无found_rows选项；UPDATE采用服务器实际改变行数。服务器affected-rows不等于输入行数，REPLACE／重复键更新沿真实响应。例如原值Alice更新为Alice通常0，改Bob通常1；不在客户端重算或推断。

<a id="d05-q14"></a>
### D05-Q14 connect返回前需要完成哪些步骤，怎样减少重复通信？

建连顺序：配置归一化→TCP／Unix→初始握手与能力→必要TLS升级→认证最终确认→补齐未在登录中生效的数据库／编码与会话初始化→取得必要状态／限额→返回Ready。已有可确认信息直接复用，必要设置和读取尽量安全合并，不开启多语句、不多发ping／示例SELECT，也不为少往返跳过依赖或安全步骤。失败清理归D11。

<a id="d05-q15"></a>
### D05-Q15 max_allowed_packet等必要状态何时读取、缓存和更新？

Rust会话保存必要状态及来源：握手版本／ID／能力，确认后的编码和SQL模式／事务状态，当前会话max_allowed_packet等。正常响应及专用方法更新可确认事实；安全关键事实失效时按D10受控确认或拒绝，不永远信旧值，不每SQL／逐行轮询。服务端同名限额、客户端配置和协议限制分别保存；握手客户端max-packet字段不是服务器真实上限，全局修改也不自动等于当前会话改变。

<a id="d05-q16"></a>
### D05-Q16 客户端、服务器与协议的消息／请求上限怎样组合？

有效发送上限取客户端配置、适用服务器接收限制、MySQL逻辑消息及实现安全上限的最小值，全部换算到同一逻辑载荷口径。COM_QUERY计1命令字节＋编码／转义后的SQL前缀、行、分隔和后缀；其他已协商开销也计入，物理帧头另按帧计算。用受检长度／增长运算，不信远端声明直接分配。

接收单消息与整份结果内存各有独立限额；不能靠物理分帧绕过逻辑硬上限，也不以Python字符数或原始值长度判断。精确阈值见Q21。

<a id="d05-q17"></a>
### D05-Q17 批量SQL的软目标与单行超限怎样配合？

Rust内部可按小规模实测选择低于硬上限的组批目标，不公开batch_target_bytes、不冻结讨论用1MiB。按实际字节增量加入完整行；正常换块尽量复用已编码越界行。单行超软目标但完整请求满足硬上限可单发；单行加命令／模板后超硬上限报错，不拆值或半行，不为估长无界分配。只改写已批准轮廓，不额外控制事务。

<a id="d05-q18"></a>
### D05-Q18 单个buffered结果怎样限制，计入哪些数据？

result_memory_limit约束单Cursor当前buffered原生结果：实际行存储、定位、必要上下文／元信息管理容量及真实临时增长，不只累计wire长度。预留空间计入，共享分配不重复；自然分配／移交／释放边界增量核算，不读每字段RSS。用户持有的最终Python值不属于此原生上限，超限不静默交前缀结果。

<a id="d05-q19"></a>
### D05-Q19 同一连接多个Cursor同时保留结果，是否需要聚合边界？

total_result_memory_limit只约束同一Connection关联的活跃原生结果合计，不是所有连接或进程总量；与单结果限额同时生效。新结果超额明确失败，不覆盖／淘汰其他Cursor有效结果；只有实际释放的容量才返还。已导出独立元信息及已返回Python对象的精确归属见D09-Q25／Q26。

<a id="d05-q20"></a>
### D05-Q20 工作缓冲如何复用，怎样避免永久保留异常峰值？

复用必要工作容量，在自然空闲／结果交接边界释放无必要的大峰值；有效长度归零不等于容量释放。首版不增加公开缩容阈值、内存池、RSS监控或每字段回收框架；活跃借用／结果拥有的空间不能清空复用。

<a id="d05-q21"></a>
### D05-Q21 最终公开哪些限额参数，默认值、单位和合法范围是什么？

四项仅connect创建时设置，建立后固定，同名只读属性返回规范化Python int字节数，不返回原字符串或服务器有效上限。

| 参数 | 精确对象 | 默认 | 合法范围 |
| --- | --- | --- | --- |
| max_allowed_packet | 客户端完整发送逻辑请求，含命令与编码SQL，不修改服务器变量 | "64MB"＝67,108,864 | 1–1GiB |
| max_received_packet | 客户端接收单逻辑消息，非物理帧／整个结果集 | "64MB"＝67,108,864 | 1–1GiB |
| result_memory_limit | 单Cursor当前受管理原生结果 | "256MB"＝268,435,456 | 1–sys.maxsize |
| total_result_memory_limit | 单Connection活跃原生结果合计 | "512MB"＝536,870,912 | 1–sys.maxsize |

共用配置模块的size.rs：int为字节；str数字部分为非负十进制整数，不经float。无后缀／B为字节，K／KB／KiB、M／MB／MiB、G／GB／GiB分别为1024、1024²、1024³；单位ASCII大小写不敏感，允许首尾及数值与单位间空白。错误文法／未知单位／整数溢出拒绝，字段再检查范围。解析器可表达0，但这四项不接受0、负数、bool、float、None或超范围，不以零表示无限。

限额不预分配、不保证大值能申请；两种内存限额无需大小排序，较小聚合值可先约束，不自动联动放宽。例："16K"／"16KB"／"16KiB"／16384均为16384；"2GB"对packet超范围，但在可表示时可用于内存限额。客户端配置不覆盖服务器更低边界；旧MAX_STATEMENT_LENGTH=1_024_000不作为新默认或由连接max_allowed_packet计算的事实。

<a id="d05-q22"></a>
### D05-Q22 怎样完成配置契约，并进入D06认证／TLS？

本板块配置及资源契约已确认；安全材料归D06，实际值／绑定归D07／D08，原生结果归D09，动态状态归D10，超时／超限后收尾归D11。参数默认和严格类型须汇入D13签名及D12验收；不因文档完成生成实现空壳。

<a id="d06"></a>
## D06 认证、TLS与安全


<a id="d06-q01"></a>
### D06-Q01 TCP连接默认采用什么TLS安全策略？

TCP默认VERIFY_IDENTITY：先TLS，验证可信证书链及目标身份，任一失败终止连接，不自动转明文或跳过校验。IP目标按IP身份校验，不因localhost而豁免。

<a id="d06-q02"></a>
### D06-Q02 Unix socket默认是否另加TLS，显式要求时怎样处理？

Unix默认本地通道DISABLED，不额外TLS；用户明确配置TLS则在Unix字节流上执行同一成熟TLS升级和所选验证，失败不忽略、不换TCP。VERIFY_IDENTITY必须提供明确server_name，socket路径及未选择TCP默认host不作证书身份。

<a id="d06-q03"></a>
### D06-Q03 首版允许显式选择哪些TLS模式？

| mode | TLS | 证书链可信 | 目标身份 |
| --- | --- | --- | --- |
| VERIFY_IDENTITY | 要求 | 要求 | 要求 |
| VERIFY_CA | 要求 | 要求 | 不要求 |
| REQUIRED | 要求 | 不要求 | 不要求 |
| DISABLED | 不使用 | 不执行 | 不执行 |

无PREFERRED或失败自动降级。较弱模式只能用户显式选；RSA完整认证仅保护密码交换，不能把裸TCP称为TLS安全连接。

<a id="d06-q04"></a>
### D06-Q04 SSL配置类怎样统一校验并交给Rust连接使用？

connect只接收ssl: SSL | None=None，None按通道默认；显式配置用本库SSL，不重复接受独立TLS参数、字典、bool或Python SSLContext。SSL是Rust扩展不可变配置／材料对象，构造参数为mode、min_tls_version、ca_file、cert_file、key_file、key_password、server_name；构造参数不自动意味着逐项公开getter。mode None按端点默认，字符串按外围ASCII空白和ASCII大小写归一匹配四项，不依赖SSL对象真假值决定是否启用TLS。

构造时校验明确输入／组合、统一路径并读取解析显式材料；依端点才能判断的组合在网络前完成。多个连接可共享Rust不可变材料，但各自独立握手并验证真实目标；每次SQL不重新读文件。无setter／可变底层context／自动文件重读，变更创建新SSL；不在repr／错误暴露秘密。内部成熟Rust TLS上下文不等于引入Python对象到核心。

<a id="d06-q05"></a>
### D06-Q05 允许哪些TLS版本，是否公开底层密码套件调节？

首版TLS1.2／1.3，默认协商共同最高版本，安全下限1.2；min_tls_version: str | None=None，None归一1.2，1.3则只准1.3。无精确／最高版本或任意cipher字符串参数，密码套件用成熟组件安全默认。

仅SSL构造时解析：去外围ASCII空白，识别大小写不敏感TLS／TLSv可选前缀及其后空格／制表，剩余严格1.2／1.3。接受"TLS 1.3"、"TLSv1.3"、"1.3"，拒绝数字／bool、未知版本及版本号内部空白。保存原生强类型版本，适用时复用组件类型；不在后续SQL解析，也不把最低配置冒充实际协商版本。

<a id="d06-q06"></a>
### D06-Q06 没有显式CA文件时，可信根来自哪里？

无自定义CA时用成熟组件接入操作系统信任及适用平台信任约束；仅导出根证书不能直接声称完整系统验证语义。准备／缓存复用组件能力，每次握手仍验证，不在SQL枚举CA、不建后台根更新器。组件可能联网或受环境影响，D13须准确核对显式配置／吊销和截止契约，不将候选能力称已接入。

<a id="d06-q07"></a>
### D06-Q07 自定义CA怎样传入，与系统根是什么关系？

ca_file: PathInput | None=None，统一路径；一个PEM文件可含多张CA。提供时只信此集合，替代系统根，不悄悄追加或失败回退。不可读／无有效CA明确报错。仅适用VERIFY_CA／VERIFY_IDENTITY，与REQUIRED／DISABLED组合拒绝；mode=None的端点相关组合在网络前校验一次。

<a id="d06-q08"></a>
### D06-Q08 是否支持客户端证书，证书与私钥怎样配对？

cert_file／key_file均默认None，必须同时提供；客户端证书链／私钥解析并核对配对后供握手使用，均使用统一路径。客户端身份证明与ca_file验证服务器是不同职责，不替代MySQL账号认证；适用启用TLS的三模式，与DISABLED冲突。文件改变创建新SSL，已有共享材料不受影响。

<a id="d06-q09"></a>
### D06-Q09 服务器身份按原始主机名还是解析后的IP校验？

TCP默认以配置host构成DNS／IP预期身份，解析IP只拨号，不用中间别名／反向DNS／服务端自报名称替代。IP按成熟验证器的IP SAN规则，DNS通配符／用途／证书匹配由成熟组件处理，不自写匹配器或额外网络探测。VERIFY_CA／REQUIRED不暗中升级为身份验证。

<a id="d06-q10"></a>
### D06-Q10 拨号地址与预期证书身份不同，是否提供显式覆盖？

SSL.server_name: str | None=None显式覆盖预期DNS／IP身份及适用SNI，不改变拨号端点／账号，不额外解析DNS。拒绝空串、URL、端口、路径、用户通配符及非法类型。DNS可作SNI，IP不写DNS型SNI；DISABLED组合拒绝。Unix VERIFY_IDENTITY缺server_name在网络前报错。

例：拨号192.0.2.10、server_name="db.example.com"时验证后者；失败不退回IP重试或降级。

<a id="d06-q11"></a>
### D06-Q11 证书验证失败和吊销检查采用什么边界？

按所选模式保留成熟验证器的证书有效性／用途／身份及现有吊销能力；组件报告撤销或验证失败即失败，不绕过。首版不额外要求每次取得在线CRL／OCSP答复，也不把未知说成未撤销，不自建下载／缓存／后台验证系统。成熟后端可能联网，真实能力及与总截止的关系在D13核对，不能承诺未经验证的统一平台行为。

<a id="d06-q12"></a>
### D06-Q12 证书／私钥采用哪些格式，何时读取和释放？

材料均PEM：ca_file为X.509集合，cert_file为叶证书在前的客户端链；key_file支持成熟组件可用的未加密PKCS#8／RSA PKCS#1／EC SEC1及现代PBES2加密PKCS#8。按内容识别，不靠扩展名；不增加DER／PFX／旧式加密PEM或弱密码算法。

加密私钥要求非空str key_password，未加密应None，无key_file也不得传口令。口令原样严格UTF-8一次编码，不strip，不交互／回调／猜空密码；解密、解析、配对交成熟组件，算法及feature由D13固定。口令只在准备阶段使用，不保存Python口令引用、不提供key_password getter，repr及错误不含口令／私钥。准备后只保留必要可复用签名材料，按最后拥有者生命周期释放；项目可控秘密临时缓冲及时清理，不能声称擦掉调用者Python str或所有第三方副本。

<a id="d06-q13"></a>
### D06-Q13 服务端提出认证插件时，客户端怎样选择和拒绝？

客户端声明已支持的caching_sha2_password。初始服务端插件提示未必是账号最终要求，不仅凭提示拒绝；按协议声明／必要AuthSwitch获取有效数据。实际切换至该插件用新挑战继续；实际要求其他未支持插件则明确失败关闭。不轮询算法、不动态加载／安装、不回调Python，不暴露认证载荷。

<a id="d06-q14"></a>
### D06-Q14 缓存快认证和完整认证怎样构成同一条正确路径？

快认证提示不是最终完成；必须等待合法最终OK／ERR。完整认证请求也不等于密码错误，按实际TLS／本地Unix／可信RSA条件交换后等待最终响应；安全／协议／传输错误可本地失败。最终认证OK之后还要完成会话准备。无客户端认证结果缓存、强制仅快／仅完整开关或额外重连。

<a id="d06-q15"></a>
### D06-Q15 完整认证何时允许发送密码内容？

TLS建立且所选验证通过后，可在TLS内发送协议要求的完整密码；REQUIRED不冒充已验证身份。默认Unix本地通道按协议允许完整交换，显式TLS要求仍先满足。裸TCP包括localhost不得直接发送明文完整密码，须走可信RSA或失败；不能因TLS失败改RSA绕过原要求。密码不走SQL escape。

<a id="d06-q16"></a>
### D06-Q16 未加密TCP是否支持RSA完整认证？

显式未加密TCP需要完整认证时，以本次挑战和可信服务器公钥复用成熟RSA计算并等待最终OK／ERR；不自写密码算法、不跨连接复用密文。公钥／安全条件不足即失败，缓存快认证不多做RSA。RSA只保护认证密码，不加密后续SQL／结果，不自动证明服务器身份。

<a id="d06-q17"></a>
### D06-Q17 RSA服务器公钥由谁提供，能否自动从网络获取并信任？

connect的server_public_key_path: PathInput | None=None只接受用户可信部署的PEM SubjectPublicKeyInfo RSA公钥文件。无默认路径、网络自动取钥／TOFU、原始公钥bytes入口或全局监听。显式文件建连准备时读取解析一次，即使本次热认证／TLS未用也不能忽略坏配置；下一次新连接可重新准备。服务器文件名不授权打开本机。

None不强制RSA，真正裸TCP完整认证需要而未提供时失败。正确解析不代表与真实服务器匹配，认证仍依据实际响应；该字段独立于SSL证书／私钥。

<a id="d06-q18"></a>
### D06-Q18 AuthSwitch、AuthMoreData和异常认证响应怎样处理？

认证使用精简原生阶段状态及直接分支，复用受检公开组件核对序号、长度、挑战、AuthSwitch／AuthMoreData和最终OK／ERR。解析成功还必须符合当前阶段；不能仅凭首字节或组件返回值认定整条认证成功，不为此构建通用动作引擎。

快认证成功提示仍等最终确认，合法直接OK及无密码分支按协议处理。等待最终结果时不无条件接受重新开始、重复切换或退回旧阶段；未知信号、非法字段／序号／阶段、不完整包遇真实EOF或超限明确失败。正常TCP短读由收包继续补齐，不直接当作截断错误。

全部认证共用原建连截止，新消息不重置，也不自定“最多N轮”代替协议与截止；不额外ping／SQL。服务端主动送来的公钥不因此成为可信材料。RSA输入、填充及随机源按MySQL规范及固定成熟组件验证，不自行实现密码学；首版插件、安全条件和失败收尾保持D06其他题目约定。

<a id="d06-q19"></a>
### D06-Q19 用户、密码和数据库在认证阶段如何编码并处理特殊字符？

user／database按握手宣告的实际字符集严格编码，协议ID及最终设置不能截断或假定生效；不能表示时失败，不临时换编码／拼USE补救。password固定严格UTF-8一次编码，快／TLS／Unix／RSA分支用同一内容；这是本库str契约，不宣称所有MySQL客户端必须如此。

三种身份字段均拒绝内嵌NUL；终止／长度字段由协议生成。不strip、改大小写／Unicode规范化或走SQL escape，无法严格编码报错；password=None为无密码合法响应、database=None不选库，均非SQL NULL。秘密及错误披露按Q20和D11。

<a id="d06-q20"></a>
### D06-Q20 凭据在Rust中保存多久，怎样避免额外泄露和复制？

数据库密码仅在认证仍需时由Rust持有，认证完成／失败／中断及时清理项目可控秘密缓冲，不为重连长期保留。TLS签名材料按最后拥有者生命周期，不随某次密码清理使其他连接失效；RSA公钥非秘密。使用成熟擦除／秘密类型但不承诺清除调用方Python字符串、组件所有副本或交换区；repr及诊断不主动附秘密。

<a id="d06-q21"></a>
### D06-Q21 TLS／认证失败怎样收尾，与D11异常契约怎样衔接？

建连最外层保留主要错误，按顺序执行必要显式失败清理，随后独立失败补诊断；Rust拥有者／Drop兜底普通资源释放。一次清理失败不能阻止其他资源释放，也不新增通用清理框架。保持原总截止，不重连／另发业务SQL或延长恢复等待；共享SSL材料不因本次失败被作废。

<a id="d06-q22"></a>
### D06-Q22 服务端数据能否触发本机文件读取、上传或动态插件？

仅按用户明确配置读取本地证书／密钥等，不把服务端文件名／插件名当打开本机、安装或加载的授权。无LOCAL能力／上传处理器；意外请求按实际同步阶段失败或关闭。成熟系统信任读取仍按Q06／Q11；非LOCAL服务器文件SQL不因此被禁止。

<a id="d06-q23"></a>
### D06-Q23 认证与TLS怎样保护性能、供async复用，是否公开只读连接信息？

Connection公开只读ssl_mode为四种规范Literal之一，tls_version为Literal["TLSv1.2","TLSv1.3"] | None，取成功建连的实际政策／协商值。访问无I/O、按需复用Python表示，关闭后保留；None表示未启用TLS，不能拿最低版本配置冒充实际结果。

配置／路径／材料按准备边界复用，sync及未来async共享，连接握手／验证与TLS记录开销不能省略或宣称零成本。无证书导出、可变context或跨连接自建会话缓存。

<a id="d06-q24"></a>
### D06-Q24 怎样完成本板块并交接D07，必要验收如何归属？

本板块政策、字段与生命周期已确认。D13仍须锁定满足两通道、信任、密码格式、MySQL认证及PyO3组合的实际依赖／feature；D12取得必要正常与失败证据。设计和链接不构成已安装／构建／连接通过。

<a id="d07"></a>
## D07 escape类型、值语义与结构


<a id="d07-q01"></a>
### D07-Q01 float与Decimal的所有非有限值怎样处理？

float的NaN／±Infinity及Decimal的NaN／sNaN／±Infinity（含符号／诊断数字NaN）统一直接写SQL NULL；不先做会触发sNaN运算的转换，不钳位。字符串"NaN"仍是文本，有限越界值按各自规则报错而非NULL。

<a id="d07-q02"></a>
### D07-Q02 Python任意精度整数支持到什么范围？

准确整数范围为−(10**65−1)至10**65−1，符号不计位数。常见值i64／u64原生快路，更大值用有限精确大整数路径，写无引号无指数十进制，不先转float或Python SQL字符串；超界本地DataError。目标列是否能保存交MySQL，不把BIGINT列范围当全部SQL精确数范围。

例：2**63及10**30准确写出，10**65为66位而拒绝。

<a id="d07-q03"></a>
### D07-Q03 有限float如何保留binary64值及SQL数值类别？

有限float使用成熟原生formatter生成可往返binary64的短文本，已有指数沿用，无指数补e0以保留MySQL近似数类别。例0.1可写0.1e0，1.0可写1.0e0；具体等值字符格式由writer决定，不冻结指数补零风格。非有限值见Q01，目标SQL／列存储和服务端解析须实际验证。

<a id="d07-q04"></a>
### D07-Q04 有限Decimal的精度、指数和范围怎样界定？

> 现行 [全类型对照表](共享转码MySQL与JSON全类型输出对照表-20261113.md) 的 DEC01=A 保留 Decimal 小数尾零，包括负零的小数位。

有限Decimal按准确系数／指数无损规范化，只去不改变值的冗余小数尾零，展开为无指数精确十进制；不得经f64、受Python context舍入的normalize／quantize。必要整数位＋必要小数位≤65，必要小数位≤30；小于1的书写零不占整数位，零不因极端指数展开长串。超界DataError，不舍入／截断／NULL；该本地政策不保证目标列足够宽。

例1234.5600→1234.56，1E−3→0.001，1E+3→1000；1E−30接受，1E−31和1E+65拒绝。

<a id="d07-q05"></a>
### D07-Q05 float与Decimal的负零保留到什么程度？

> 现行 [全类型对照表](共享转码MySQL与JSON全类型输出对照表-20261113.md) 的 DEC01=A 保留 Decimal 小数尾零，包括负零的小数位。

编码保留源负零符号：float -0.0可写`-0.0e0`，Decimal("-0.00")可写`-0`；生成的SQL使用ASCII减号，去尾零不去符号。MySQL存储／表达式是否保留符号按真实返回验证，不能由本地文本保号推定完整往返。

<a id="d07-q06"></a>
### D07-Q06 str的编码、无法表示字符及异常Unicode怎样处理？

str保留原字符、空白和空值，按真实目标字符集严格编码／转义并直写Rust请求；无隐式strip、Unicode规范化、日期／数字猜测、ignore／replace。无法表示或孤立代理字符按D11抛UnicodeEncodeError，保留其原生诊断。

输入定位唯一见D11-Q11：原args路径、0基Python字符半开区间、码点／编码／原因；字节到字符换算只在失败路径。例latin1编码args[1][1]="Café😀"时指出字符[4,5)的U+1F600，而非UTF-8偏移5。当前失败块不发送，既有批量确认前缀保持。

<a id="d07-q07"></a>
### D07-Q07 引号、反斜杠、NUL和LIKE通配符有什么区别？

文本统一单引号字面量，按实际NO_BACKSLASH_ESCAPES和多字节字符边界保留引号、反斜杠、换行／回车及NUL；不能把多字节内部字节当独立字符或套认证字段NUL禁令。常规模式反斜杠按规则转义，NO_BACKSLASH_ESCAPES下保留反斜杠、单引号加倍；模式在字符循环外选定，scanner与writer共用当前上下文。

LIKE的%／_保留用户模式含义，不自动变成字面匹配，无首版LIKE辅助函数；需要字面匹配由用户SQL ESCAPE表达。数据里的%s／%%不再作为模板扫描。正斜杠／//与反斜杠转义无关。

<a id="d07-q08"></a>
### D07-Q08 bytes／bytearray使用哪一种二进制SQL表示？

> 现行绑定拒绝可变 `bytearray`，见[共享转码规范](共享转码与Escape核心开发规范.md)与[全类型对照表](共享转码MySQL与JSON全类型输出对照表-20261113.md)。

bytes／bytearray统一写CAST(X'...' AS BINARY)，不带长度N；空值CAST(X'' AS BINARY)，NULL另为None。原顺序、NUL和任意字节完整保留，不文本解码或逐值创建Python SQL字符串；安全读取按D04。

十六进制载荷安全且不依赖文本反斜杠；CAST用于普通二进制字符串语义，不声称是额外防注入措施。裸X'...'数值上下文语义不同，本版不作默认；原始N字节表达成本为2N+19，计入实际请求限额。例b"12"在SELECT %s+0中字符串转换为12，裸X'3132'的数值为12594；BLOB／VARBINARY存实际字节，目标列转换仍由MySQL决定。

<a id="d07-q09"></a>
### D07-Q09 memoryview维度与元素格式

memoryview不支持，作为标量或嵌套元素均按不支持类型拒绝，不隐式bytes／tobytes兜底。本编号保留作排除清单引用，不计有效任务。

<a id="d07-q10"></a>
### D07-Q10 memoryview连续性与释放状态

> 现行绑定拒绝可变 `bytearray`，见[共享转码规范](共享转码与Escape核心开发规范.md)与[全类型对照表](共享转码MySQL与JSON全类型输出对照表-20261113.md)。

memoryview的连续／步长／释放状态适配与专用验证不实施。本编号随Q09取消并保留引用；bytes／bytearray不受影响。

<a id="d07-q11"></a>
### D07-Q11 date及不带时区datetime是否限制为MySQL列的范围？

date和naive datetime保留Python合法源分量，不因早于MySQL列文档年份范围而本地拒绝、修复或NULL。原生格式至少四位年，日期／时间准确写出；目标SQL／列及模式是否接受由MySQL决定，不预查schema或承诺超范围可原值存储。

例date(1,1,1)写'0001-01-01'；datetime(2024,1,2,3,4,5)写'2024-01-02 03:04:05'。

<a id="d07-q12"></a>
### D07-Q12 带时区datetime采用UTC、本地钟面还是拒绝？

aware datetime按有效utcoffset归一同一时刻UTC，再写不带时区后缀的日期时间文本；naive原钟面不变。偏移协议返回None按naive，返回timedelta须绝对值＜24小时，含秒／微秒；DST已在偏移内，不再加一次，fold须准确。协议失败保留原错误，不能忽略时区。

偏移读取在获准Python输入边界，支持遵循tzinfo协议的提供者，不限timezone／ZoneInfo白名单；精确datetime不授权datetime子类。标准库及常见库优先安全公开原生读取，UTC可零偏移快路，固定偏移仅在语义确实不变时复用；ZoneInfo按日期／fold取得偏移，不用首项偏移处理跨DST，不私读每库版本布局，不绕过自定义协议及异常。Rust用安全整数日期／微秒运算直接写入，不浮点timestamp、不经astimezone中间Python datetime／SQL字符串。

会话已可靠确认UTC才允许实际遇到的aware输入；非UTC或未知按D10-Q03／Q14、D11报清晰InterfaceError，不逐值查库／整批预扫描或暗中改回。此规则也作用于实际用于DATETIME的aware参数。

允许换算派生年0000或10000：源年1–9999、合法偏移最多跨相邻一天，采用前推公历、安全整数和完整年份，不构造超Python范围中间对象。例0001-01-01 00:30+01:00→'0000-12-31 23:30:00'；9999-12-31 23:30−01:00→'10000-01-01 00:30:00'，不保证MySQL日期列接受。

未来获准带时区DatetimeIndex／Polars列保持同一UTC规则：已有UTC整数刻度按真实单位直接使用，非带时区数据不因此猜作UTC。本项不提前接入第三方类型；定向完整成本测量覆盖UTC、固定偏移、ZoneInfo冬夏／fold及实际候选，不另建时区工具。

<a id="d07-q13"></a>
### D07-Q13 datetime.time携带时区时如何解释？

datetime.time无论附不附tzinfo都保留时分秒／微秒钟面，不UTC转换、不写时区后缀。不调用utcoffset／dst／tzname／astimezone或为被舍弃时区额外分类，因此这些方法即使会失败也不被触发。

例00:30+01:00仍'00:30:00'，不是前日23:30；它与datetime的绝对时刻规则有意不同，公开文档须说明。

<a id="d07-q14"></a>
### D07-Q14 timedelta表示MySQL时间／时长，还是数值秒？

timedelta输出带必要负号／微秒的完整时长字符串，天数合并总小时，小时至少两位，可超过24且不取模。符号先按完整时长确定，以足够宽安全整数分解，不直接拼负days与正seconds，不能假设总微秒总在i64内。

例1天1秒→'24:00:01'；90分钟→'01:30:00'；−1微秒→'-00:00:00.000001'。

<a id="d07-q15"></a>
### D07-Q15 超出MySQL TIME值域的timedelta怎样处理？

完整合法timedelta均准确表达，不额外按MySQL TIME列端点拒绝、钳位、截断或NULL。例1000小时写'1000:00:00'；超范围存TIME可能按实际SQL模式报错／截到端点，文本用途仍可合法。覆盖极大正负值与负微秒的安全整数路径，目标存储不承诺无损。

<a id="d07-q16"></a>
### D07-Q16 微秒精度、目标字段fsp及舍入由谁负责？

源日期时间／timedelta微秒完整表达，零小数可省、等值尾零可简化，不预先按目标fsp舍入或查列。MySQL TIME／DATETIME／TIMESTAMP fsp=0–6，较低精度默认可能舍入且无警告，TIME_TRUNCATE_FRACTIONAL可截断；客户端准确写出不等于字段保存所有微秒。

例.123789进DATETIME(3)默认可成.124，截断模式可成.123；这是服务器行为，不改源writer。decode收到小数的整数换算见D09-Q11。

<a id="d07-q17"></a>
### D07-Q17 list／tuple怎样表达序列边界，哪些层级属于绑定器？

序列保留顺序与实际嵌套；适配提供单值／参数行／批次边界，绑定器匹配位置，writer写叶子及片段括号／逗号，不按占位符数量猜平铺或打包。

例execute("SELECT %s,%s",(1,2))是两个位置；execute("SELECT 1 IN %s",((1,2),))是一位置内含片段；itemize=False时(1,2)整体占一个位置。list与tuple在相同层级同义，完整开关组合归D08-Q10。

<a id="d07-q18"></a>
### D07-Q18 空list／tuple、空批次与NULL如何区分？

空值按结构角色区分：根参数集合为零个位置，模板有绑定位置则本地不匹配，无位置执行一次；many=True的根空list／tuple始终按此规则。many=False且itemize=False则根空序列是一个整体片段，写()；非空批次[()]中的内层空序列也按当前itemize决定零位置或一个()片段。None是一个NULL，空文本／bytes另有值语义。

execute／executemany共用D08-Q10／Q27真值及示例；一次真实执行取实际计数，不固定0。IN ()可能被服务器拒绝，INSERT INTO t () VALUES ()可能为默认行，客户端不把全部空片段一律禁止。

<a id="d07-q19"></a>
### D07-Q19 混合类型与不规则嵌套支持到哪一层？

支持矩阵内的值可混合，片段保留不规则嵌套，不补NULL、压平或丢元素。每一参数行仍须匹配模板位置数，允许不规则片段不等于缺参数行也合法。

例((1,2),(3,4))在合适单片段位置写((1,2),(3,4))；改为(3,)仍如实写出，由服务器判断相应SQL列数，不自动修复。

<a id="d07-q20"></a>
### D07-Q20 循环引用、重复引用及嵌套深度怎样区分？

遍历当前活跃容器路径识别真循环，退出即移出；不能全局“见过即拒绝”，相同非循环容器可多次引用。精确list／tuple最多64层，从args根每进入容器加1，批次外层／行均计，标量和兄弟／后续行不累计；第65层本地DataError。检查融入现有遍历，不预扫描／整树复制，固定数字不代替Rust栈安全。

例a.append(a)拒绝；shared=[1,2]、[shared,shared]允许。

<a id="d07-q21"></a>
### D07-Q21 怎样把各类型规则收敛成同一writer与失败契约？

唯一类型及值语义表：

> 现行绑定拒绝可变 `bytearray`，见[共享转码规范](共享转码与Escape核心开发规范.md)与[全类型对照表](共享转码MySQL与JSON全类型输出对照表-20261113.md)。

| 精确类型 | 语义及核心路径 |
| --- | --- |
| NoneType | NULL |
| bool | 原生布尔等值字面量，不走int子类分派 |
| int | Q02精确65位边界、64位快路 |
| float | 有限binary64／负零，非有限NULL |
| decimal.Decimal | 精确规范化及Q04边界，非有限NULL |
| str | 严格实际编码／模式、完整文本 |
| bytes／bytearray | CAST十六进制二进制，后者按D04保护 |
| datetime.date | 原日期 |
| datetime.datetime | naive钟面／aware UTC及派生年份 |
| datetime.time | 原钟面／微秒，忽略时区 |
| datetime.timedelta | 完整带符号总小时／微秒 |
| list／tuple（结构） | 原顺序嵌套、角色、循环及64层 |

由reader精确读取／已批准协议适配，writer直接写Rust请求，绑定器处理位置及完整请求，协议处理真实进度；不增加第二份类型表。错误类别、字段／源定位统一归D11-Q06／Q11，失败块不发送，已确认前缀及未知保持事实。

<a id="d07-q22"></a>
### D07-Q22 本板块完成后交给D08什么，如何避免重复决定？

首版20个有效细项已确认，Q09／Q10为取消编号。D08承接形状、词法、合并、分块和计数，D09承接输出，D10承接真实会话，D11承接错误，D12承接验证，D13承接依赖／实施；交接不改变既定类型或重开已决定语义。

<a id="d08"></a>
## D08 SQL扫描、绑定与批量执行


<a id="d08-q01"></a>
### D08-Q01 引号、引用标识符及普通注释中的%s怎样处理？

显式args路径仅在SQL代码区域将小写%s识别为位置；单引号、双引号、反引号及普通注释内原样保留、不消费参数。词法依真实编码、ANSI_QUOTES和NO_BACKSLASH_ESCAPES，不能只搜字符对／数引号。

例SELECT '%s' AS label,%s配[7]→SELECT '%s' AS label,7；只有引号内%s却给[7]会数量不匹配。双引号在ANSI_QUOTES下是标识符，仍不绑定，但服务器查询含义不同。

<a id="d08-q02"></a>
### D08-Q02 字面百分号、%%及其他格式标记采用什么规则？

显式提供args（包括零参数集合）才启用模板：活动区域从左到右一次消费%s和%%，分别绑定与输出一个%；其他普通%原样保留。%%s生成%s不二次扫描，%%%s为字面%后跟绑定。%d／%f／%S不是额外格式指令；活动%(name)s明确不支持。

保护区域百分号不还原，数据输出不再模板扫描。未传args时连%%也原文发送。例SELECT 10 %% %s配[3]→SELECT 10 % 3。

<a id="d08-q03"></a>
### D08-Q03 MySQL可执行注释和优化器提示中的绑定是否支持？

固定MySQL可执行注释／hint可原样使用，注释外正常绑定；显式args模板试图在/*!...*/或/*+...*/内部使用模板绑定指令时本地ProgrammingError并定位，不消耗参数或漏发未绑定位置。不能安全确认合并轮廓则逐行，不因支持固定注释就扩大合并或实现完整版本条件解析。

<a id="d08-q04"></a>
### D08-Q04 批次中会话词法或编码上下文变化时，已解析布局怎样处理？

同批次复用模板布局／编码固定片段；实际响应确认相关编码／词法状态变化后，下一请求只更新受影响准备。无关事务／警告不令布局重做，未知安全关键状态按D10确认／拒绝。不跨调用缓存，也不使用调用开始的过时状态到底。

例many逐行SET SESSION sql_mode=%s时，第一条改变模式，第二条须按新上下文绑定。

<a id="d08-q05"></a>
### D08-Q05 无法可靠识别绑定位置时，本地拒绝还是交给服务器？

客户端只保证准确完成绑定，其他SQL语法交MySQL。无法可靠识别／消费位置、数量不符或特殊注释内部绑定等在发送前ProgrammingError并定位；能够准确完成全部绑定时，不仅因引号未闭合而额外拒绝／修复。无args原SQL不额外做完整词法检查，但编码／限额／协议检查仍保留。

例SELECT %s,'unfinished配[7]可绑定后交服务器；SELECT 'unfinished,%s配[7]没有活动位置而本地不匹配。注入防护依赖模板／值分离及真实模式下writer，不依赖证明整个SQL语法正确。

<a id="d08-q06"></a>
### D08-Q06 一行的参数数量什么时候检查，怎样避免无用转换？

取得当前模式的原生绑定形状／当前行位置数，先与活动占位符数匹配，再读取编码叶子值；明显错误行不做无用转换，不全批预查。长度／类型／循环／编码安全仍在实际遍历完成。

执行器消费escape结构契约，不按Python类名或无条件len(args)判断；未来矩形DataFrame可一次给行宽，不能用len(df)行数匹配列位置，也不要求先转Python行tuple。此为可扩展契约，不批准首版第三方输入。

<a id="d08-q07"></a>
### D08-Q07 many=True直接收到一个标量时，视为一行还是结构错误？

many=True收到已支持标量视为一行一个值，str／bytes不拆字符，None为NULL。一个标量配两个位置仍先不匹配；无需构造Python单元素容器或新增执行器类型分支。

<a id="d08-q08"></a>
### D08-Q08 many=True的平铺list／tuple如何按共用契约分行？

itemize=True：many=False的[1,2]是同一行两位置；many=True则外层两行各一位置。[(1,"A"),(2,"B")]在many=True下是两行各两位置。原顺序及层级固定，不根据SQL位置数改变形状；网络命令数另由合并／分块决定。

<a id="d08-q09"></a>
### D08-Q09 批次允许单值行与单元素行容器混用吗？

many=True／itemize=True允许[1,(2,),[3]]混合外形，三行各宽1。改中间为(2,3)则该行按数量不匹配停止，不统一外形预扫描，不自动拆／压平／丢值；此前已确认前缀照实报告。

<a id="d08-q10"></a>
### D08-Q10 many=True与itemize=False同时使用时，每行怎样绑定？

many负责外层分行，itemize负责当前行是否拆位置：

| 输入／角色 | many=False,itemize=True | many=False,itemize=False | many=True,itemize=True | many=True,itemize=False |
| --- | --- | --- | --- | --- |
| 支持标量v | 一行一位置v | 一行一位置v | 一行一位置v | 一行一位置v |
| 非空序列[1,2] | 一行两位置 | 一行一个(1,2)片段 | 两行各一位置 | 两行各一位置 |
| [(1,"A"),(2,"B")] | 一行两个嵌套片段 | 一行一个完整嵌套片段 | 两行各两位置 | 两行各一个序列片段 |
| 根空[]／() | 零位置 | 一位置空片段() | 零位置 | 零位置 |

非空批次[()]：True下是一行零位置，False下是一行一个()片段。零位置模板无活动绑定则执行一次，有位置则匹配错误。False的VALUES %s整体行模板可普通逐行执行，首版不自动合并；不能因many为True忽略itemize或按SQL猜打包。

<a id="d08-q11"></a>
### D08-Q11 后续行数量不匹配或为空行，是全批预查还是读到时处理？

逐行／逐块推进时检查当前行，不先浅查全批后再重走。例UPDATE两位置配[(10,1),(20,)]，第一行可已确认，第二行才不匹配；不宣称整批未执行。已有可靠矩形行宽可一次匹配复用。

非空批次[(),()]在many=True／itemize=True中含两个零参数行，无位置模板执行两次；根[]同模板只执行一次；itemize=False内层空行按一个片段，不丢行。

<a id="d08-q12"></a>
### D08-Q12 不属于INSERT合并的SQL，many是否允许逐次执行查询及其他语句？

many可用于SELECT、UPDATE等普通合法SQL，按原模板依序执行，每条完整响应／状态后才推进下一条。不自动改写IN／UNION或拼多语句，不增加动词白名单。

<a id="d08-q13"></a>
### D08-Q13 批量查询成功后，fetch保留哪份结果，返回计数是什么？

批量全部成功返回各实际命令计数之和；查询按各次真实结果行数合计，行数属性同合计，但fetch／列元信息只保留末次结果。中间结果按Q26消费释放，不拼接、不nextset。

例SELECT %s AS value配[1,2]、many=True，两次各一行时返回2，fetchall为((2,),)。末次零行仍保留末次列，不回退前面非空结果；失败不返回部分合计冒充成功。

<a id="d08-q14"></a>
### D08-Q14 批量中最后一次只有状态、前面却有行结果时，保留什么？

末次仅状态：清前面行，description=None、columns为空、names／keys=()，fetch报无当前行结果。末次合法零行查询：列仍在，fetchone=None、fetchmany／all=()、next=StopIteration。累计计数不代表当前可fetch行数或已提交。

<a id="d08-q15"></a>
### D08-Q15 批量lastrowid／last_row_id以哪一次真实响应为准？

lastrowid／last_row_id取最后一个实际执行命令响应的非零insert ID，无可用ID／0为None，不保留前块ID或推算逐行连续值。两块101、201→201；101、0→None。多行INSERT响应可能是该命令首个生成ID，属性名不保证整批最后一行ID。

<a id="d08-q16"></a>
### D08-Q16 批量warning_count累计还是只保留末次？

warning_count累计每条实际命令报告一次的警告数，不按输入行重复、不把响应中多个包重复计数。2、0→2，2、3→5，明确全0→0；未知不造0。无自动SHOW WARNINGS或警告升级异常，不承诺事后恢复所有前块详情。

<a id="d08-q17"></a>
### D08-Q17 首版是否提供显式强制逐行的选择？

无merge等公开开关。满足已批准安全轮廓的批量自动合并，其余逐行；用户需要明确两条命令可分别execute。合并改变语句边界、出错范围、ID等可观察语义，不保证所有场景等价于逐行，按实际响应报告。

<a id="d08-q18"></a>
### D08-Q18 合并识别及分块的完整边界怎样落实？

唯一首版自动合并清单：

| 层级 | 范围 |
| --- | --- |
| 必须覆盖 | INSERT／INSERT IGNORE／REPLACE，VALUE／VALUES，目标版本合法的常见优先级修饰词，可选列名及限定／引用标识符；一组仅位置参数的可重复行；无独立绑定参数的ON DUPLICATE KEY UPDATE固定后缀、AS new／AS new(x,y)及其合法组合 |
| 不自动合并、后续再议 | 行内DEFAULT／常量／函数等表达式，VALUES %s整体行，前后缀独立绑定参数 |
| 普通逐行 | INSERT...SELECT／SET、UPDATE／DELETE及不能证明安全的其他轮廓 |

固定后缀可含合法引用／表达式，“固定”是相对输入行无额外参数，不是仅常量；每块保留原前缀／后缀及适用末尾分号一次。引号、空白、注释及SQL模式需同一准确词法；不复制旧正则宽松误匹配，不建完整SQL AST。

实施时公平比较自写Rust扫描与初始化预编译复用的Rust正则，双方包含同等必要词法校验，比较完整识别和代表端到端成本后仅保留一个生产主实现。批次一次分析、以范围／偏移保存布局，逐行／分块复用，不每次编译正则或把全文转大写。新增轮廓局限此模块，不改变writer／协议职责。

请求按目标编码后的命令＋模板＋完整行＋逗号＋后缀计限额，恰等硬上限可接受；一行完整请求超硬限额拒绝，不能靠物理分帧绕过。正常换块只按完整行；超内部软目标但合法单行可单发。例两行(7,"Ada")／(8,"Lin")可生成：
~~~sql
INSERT INTO demo(id,name) VALUES (7,'Ada'),(8,'Lin')
AS new(x,y) ON DUPLICATE KEY UPDATE name=new.y
~~~
目标服务器语法仍须合法，分块每块重带相同固定后缀；无隐藏BEGIN／COMMIT。

<a id="d08-q19"></a>
### D08-Q19 后续行编码失败时，当前块里尚未发送的好行要不要继续发？

发现后续行绑定／编码／硬超限错误后，丢弃当前尚未发送块，不继续发送其中已编码好行，停止后续并抛错；前面已确认块保持事实。正常下一行放不进但可单独发送的换块不属于此错误。

例前100行已确认，101–110仅缓冲，111行编码失败：后两组均不发送；不能把110行算已执行或说前100已自动回滚。

<a id="d08-q20"></a>
### D08-Q20 行顺序、越界行复用及类型转换次数怎样保持一致？

原顺序推进，不排序／去重。正常换块在上下文有效且有界的前提下复用跨界行已编码部分及必要转换结果，不为估长和新块重复转义同一输入位置；不为一次编码而越过硬限额无界暂存。前块执行改变相关编码／模式则只更新受影响内容，不能发送旧字节。相同对象出现在不同位置仍是不同输入项，不按身份缓存答案。

<a id="d08-q21"></a>
### D08-Q21 批量执行什么时候正式替换Cursor旧结果？

先完成必要本地检查、首个完整用户SQL请求构建及发送前置条件；该用户请求准备进入发送步骤时清当前旧结果／Python缓存并切到新执行。D10必要的内部只读状态确认不触发这次切换，也不覆盖用户Cursor的结果或计数。切换不是首字节到达或执行成功证据；此前失败保留旧结果和位置，进入新执行后错误不恢复旧查询，外部独立快照仍有效。

本次调用的最后结果及元信息在整次execute／executemany成功时才对本Cursor发布。中间查询响应仅供内部完整处理／计数；后续失败时不发布其行数据或列对象冒充调用结果，当前保持无行结果，详细空状态见D09-Q25。

<a id="d08-q22"></a>
### D08-Q22 失败时提供哪些已确认进度，怎样区分行数与请求数？

失败保留最小原生摘要：确认命令数及其源行范围、适用累计计数；当前出错／未知命令范围和阶段；必要原args路径。公开形式唯一由D11-Q10–Q14规定，通过message／notes，不加BatchResult或进度属性。

已按Q21进入新执行后，execute／executemany最终失败，无论失败来自后续本地处理、服务器ERR还是结果未知，公开整体计数统一为：rowcount=-1；row_count／affected_rows、lastrowid／last_row_id及warning_count=None。此前完整确认的前缀及实际affected rows／插入ID／警告等必要事实保留在异常诊断，不把它们发布成整次调用的成功计数。尚未进入新执行的本地前置失败保留旧结果、旧位置和旧计数。

例前100行确认、下一请求失败：整体计数仍未知，异常说明确认范围及其真实计数。源输入100行不等于affected rows必为100。execute已经成功、之后本地fetch转换失败，沿D09读取原子性处理，不反向清除已确认的成功执行计数。

例0:100确认、100:200已进入发送但无完整响应、200:300未发送；后两者不能合并称已成功或未执行。命令数、源行数、affected rows与提交数是不同事实。

<a id="d08-q23"></a>
### D08-Q23 合并SQL收到服务器ERR时，哪些执行事实不能推断？

完整当前ERR与未获完整响应的未知必须区分；前块OK不自动等于最终提交。普通重复键、死锁、锁等待超时及非事务表有不同回滚范围，沿D10／D11真实事实处理。停止后续块，不推算失败块精确成功行，不自动COMMIT／ROLLBACK／重放；显式transaction另按其出口契约。

<a id="d08-q24"></a>
### D08-Q24 意外收到多个结果时，怎样保持协议同步？

识别意外后续结果／终止状态时，在原命令截止和资源边界内安全消费并丢弃剩余响应，确认同步后仍报NotSupportedError，不只交第一份称成功；不能安全排空则作废关闭。无新恢复等待窗、额外SQL或后续批次；遇真实错误保留D11优先级，不为多结果构建公共管理框架。

<a id="d08-q25"></a>
### D08-Q25 取消／超时及本地错误如何在批次中定位并收尾？

在请求准备／发送交接、响应完成、阻塞I/O及持续较长本地处理的有界分段检查中断／剩余时间；不逐字节／每普通字段读时钟或回Python。整次批量和必要内部确认共用D11截止，不每块重置。发送前失败保旧结果，发送后无完整确认保未知，前块事实不抹掉；不把取消视为服务器已停止、不自动重发。

<a id="d08-q26"></a>
### D08-Q26 逐行查询被后续结果替换时，怎样控制中间结果内存？

已知仍有后续命令的中间查询，复用协议路径完整消费、计数、更新状态并有界释放行，不构造整份中间buffered结果或Python值；末次正常buffered。单消息、安全结构和实际存活容量仍受限，不能因最终丢弃忽略坏响应。后续失败不恢复已丢弃中间结果。

<a id="d08-q27"></a>
### D08-Q27 哪些正确实例足以把本板块的规则说清楚？

以下16组是已确认规则的集中正确实例，不表示固定测试数或完整笛卡尔积。表内SQL是绑定设计预期，真实命令数仍受合并／分块条件约束，服务器语法、列范围及实际成功须在D12验证。

| 实例组 | 调用或具体条件 | 已定预期及阶段 | 依据 |
| --- | --- | --- | --- |
| 01 参数存在性 | `execute("SELECT %s")`与`execute("SELECT %s", None)` | 前者未传args，原文发送、由服务器判断；后者绑定一个NULL，形成SELECT NULL。不能把显式None当省略args | D02-Q10、Q01／Q02／Q07 |
| 02 根空参数集合 | `execute("SELECT 1", [], many=True)`；`execute("SELECT %s", [], many=True)`，含等价executemany入口 | 前者按零参数执行一次；后者首包前报数量不匹配。many=True的根空集合不因itemize=False改成一个空片段；默认many=False／itemize=True同按零参数匹配 | D07-Q18、Q06／Q10 |
| 03 单次的两种itemize | `(1, 2)`配SELECT %s,%s、many=False／itemize=True；同一输入配SELECT 1 IN %s、itemize=False | 前者拆为两个位置；后者绑定一个整体(1,2)片段。不能按SQL所需数量倒推或改变输入形状；标量仍为一个完整值 | Q06–Q08、D07-Q17 |
| 04 批次的两种itemize | `[(1, 'A'), (2, 'B')]`、many=True；True配VALUES (%s,%s)，False配VALUES %s | True为两行各两个位置，符合已定轮廓时可合并；False为两行各一个完整行片段，首版按原模板逐行执行。两种开关共同覆盖Q03组的四种组合，不生成Python SQL中间值 | Q10、Q17／Q18 |
| 05 空序列片段 | `execute("INSERT INTO t () VALUES %s", [], itemize=False)`；非空批次`[()]`且many=True | 单次整体空序列写()；批次False下该行是一个()片段，True下该行是零个位置参数，按模板匹配。不能丢行或补NULL，最终SQL与表约束由服务器判断 | D07-Q18、Q10 |
| 06 混合行形状 | `[1, (2,), [3]]`配一个位置、many=True；若第二行改为(2,3) | 前者每行宽度均1，依次执行；后者第二行数量不匹配，按增量进度停止，不为检查形状预走整批，不把此前已执行命令说成未执行 | Q06／Q09／Q11 |
| 07 保护区域与特殊注释 | `execute("SELECT '%s', %s", [7])`；带参模板的注释／引号区域 | 普通字符串里的%s保留，活动位置绑定7；双引号／反引号及普通注释按实际词法保护。带参时可执行注释／hint内部绑定首版明确拒绝，外部绑定按既定规则处理 | Q01／Q03／Q04 |
| 08 百分号与命名绑定 | `execute("SELECT 10 %% %s", [3])`；活动位置出现`%(name)s` | 前者一次扫描形成SELECT 10 % 3；保护区域的百分号不改写，%%s不二次扫描为绑定。命名绑定本地明确不支持；%d等不新增格式转换含义 | Q02 |
| 09 引号未闭合的分工 | `execute("SELECT %s,'unfinished", [7])`；`execute("SELECT 'unfinished,%s", [7])` | 前者唯一活动位置可准确绑定，剩余语法交MySQL；后者%s处于未闭合保护区域，零个活动位置与一个参数不匹配，首包前报错。不得把本地绑定器扩大成完整SQL语法检查器 | Q05 |
| 10 合并与固定后缀 | 已批准INSERT／REPLACE单行模板，带固定ON DUPLICATE／AS别名后缀 | 限额内合并完整行，每块保留完整前后缀；超出首版合并轮廓的合法模板逐行执行，不扩大VALUES %s等范围。扫描／Rust正则使用同一正确性要求，实施时比较后保留合适实现 | D08-Q17／Q18 |
| 11 字节限额与换块 | 加下一行后当前块放不下；或单行本身超限 | 按实际编码／转义字节及完整请求开销判断。合法完整单行超软目标但未超硬限额可单发；单行硬超限沿Q19失败。正常换块复用安全且上下文仍适用的编码内容，不重复转换、不拆半行、不借网络分帧绕过硬限额 | D05-Q16／Q17、Q18–Q20 |
| 12 查询计数与最后结果 | `execute("SELECT %s AS value", [1, 2, 3], many=True)`，三条均成功且各返回1行 | 返回3、行数属性为3，fetchall仅为((3,),)，列信息对应最后结果；前两份响应完整处理后释放行内容。最后合法零行结果仍保留列信息，最后仅有状态按Q14，不回退旧非空结果 | Q12–Q14、Q26 |
| 13 命令级ID与警告 | 两条实际命令分别报告ID 101、0；警告分别报告2、0 | 最终插入ID为None，警告累计2。合并命令按实际响应贡献一次，不能按输入行数复制计数；不查询额外SQL补ID或警告正文 | Q15／Q16 |
| 14 本地失败与旧结果 | 首请求转义失败；或前100行已确认、101–110行尚未发送、111行转义失败 | 首请求尚未正式进入发送步骤时保留旧结果、读取位置及计数；后一个场景丢弃当前未发送块，整体计数未知，前块事实及111行位置写入异常；不继续发送好行，不恢复旧操作 | Q19／Q21／Q22 |
| 15 服务器错误与结果未知 | 前块OK，当前块收到ERR；或进入发送后没有完整响应 | 两者都停止后续块；前者报告真实服务器错误，后者保留当前结果未知。已确认响应历史不等于已提交记录，execute不自动控制事务或重放，transaction沿既定收尾规则 | Q22／Q23、D10／D11事务契约 |
| 16 多结果与取消／截止 | 意外识别后续结果；或构建／等待／后块推进时发生中断或截止 | 多结果在原边界内安全排空后报不支持，无法确认同步则关闭；中断按阶段及必要有界分段检查，整次共用截止，不把部分进度当成功返回。错误只说明实际可确认的位置／阶段，准确机制由D11统一 | Q24／Q25 |

值精度、循环／64层及各题完整契约直接引用D07和本章，不为示例维护第二套类型规则或测量程序。

<a id="d08-q28"></a>
### D08-Q28 完成清单及后续板块如何交接？

执行／绑定28项设计已确认。形状来源由D07统一，结果映射归D09，会话更新归D10，准确错误和截止归D11，正确性及性能证据归D12，最终工程／冻结参数归D13。普通实现细节不逐项审批，不因交接额外扩大类型或合并范围。

<a id="d09"></a>
## D09 结果存储、decode与列元信息


<a id="d09-q01"></a>
### D09-Q01 没有专门解码规则的结果类型，返回原始bytes还是明确拒绝？

正常文本行结构和字段边界已验证、但无专用语义decoder的类型，非NULL返回完整协议内容bytes，NULL返回None；保留实际type_code，未知type_name为None。不是数据库底层存储格式承诺，不用于掩盖已支持类型的坏数字、未知编码或损坏协议。例原字段01 02 FF→b"\x01\x02\xff"，空内容仍b""。

<a id="d09-q02"></a>
### D09-Q02 整数、unsigned与YEAR的边界怎样准确解码？

整数族及YEAR直接从安全字段字节按实际signed／unsigned范围解析，输出准确Python int，不经float／Python str；TINYINT(1)不自动bool，YEAR不自动date。支持signed BIGINT −2**63至2**63−1与unsigned至2**64−1；非法文本／范围报D11内容错误，不夹取或用bytes回退。

<a id="d09-q03"></a>
### D09-Q03 FLOAT字段转成Python float时，以哪一层精度为准？

FLOAT和DOUBLE直接按收到的完整数值文本正确舍入解析为f64，不再f32量化，也不承诺还原服务器未发送的存储位。例FLOAT文本0.1→Python float 0.1，而非强制0.10000000149011612。共享底层parser可供use_decimal=False，合法性边界仍按列保留；负零在收到且可表达时保留，非法／溢出／异常非有限结果报错，真实NULL另为None。

<a id="d09-q04"></a>
### D09-Q04 DECIMAL是否保留协议文本的小数位表达？

use_decimal=True默认准确构造Decimal并保留服务器返回的小数位／尾零，不受调用方context舍入、不从f64反构造；1.2300→Decimal("1.2300")，不承诺恢复最初插入文本。False直接用Q03原生f64解析，允许精度／尾零损失，不先建Decimal或逐值Python字符串中转。该选项只影响结果DECIMAL／NEWDECIMAL，不改变D07输入规范化。

<a id="d09-q05"></a>
### D09-Q05 二进制字符串与BIT如何保留原始字段内容？

BINARY／VARBINARY／BLOB返回完整bytes，保留NUL／填充／空值，不因可解码就变str。BIT默认同bytes，decode_bit=True直接读无符号大端位值为int，BIT(1)也不bool，范围覆盖BIT(64)，检查实际长度／位宽；不先造bytes再转换。例05→5，01 02→258，全64位1→18446744073709551615。最终bytes独立有效，不借用可复用接收工作区。

<a id="d09-q06"></a>
### D09-Q06 NULL、空文本、空字节与读尽怎样区分？

协议NULL→字段None，空文本→""，空二进制→b""，不凭长度猜NULL。有NULL行是(None,)，不是fetchone读尽None；一行NULL的fetchall为((None,),)，耗尽才()。开启JSON的null也为字段None，开启SET的零成员为字段()，行仍(None,)／((),)。合法零行结果与未执行／仅状态的InterfaceError分开。

<a id="d09-q07"></a>
### D09-Q07 文本分类与JSON／SET／BIT／DECIMAL的可选解码怎样控制？

按真实类型、标志、collation及结果上下文建立文本／二进制策略；CHAR／VARCHAR／TEXT／ENUM为str，ENUM不限一个字符／单词；不trim／猜内容。utf8mb4_bin仍是文本排序规则，不能看见binary或BINARY_FLAG就一律bytes。

七项均为connect专用bool参数，以及Connection／Cursor同名可读写属性：

| 选项 | 默认 | False | True |
| --- | --- | --- | --- |
| decode_json | False | JSON原文本str | 对应Python dict／list／标量／None |
| decode_set | False | SET原文本str | 有序tuple[str,...] |
| decode_bit | False | BIT原始bytes | 准确无符号int |
| use_decimal | True | DECIMAL直接f64→float | 准确Decimal及返回尾零 |
| use_timedelta | True | 非负一天内TIME→time，否则DataError | 完整timedelta |
| decode_text_strict | True | 适用编码surrogateescape | Unicode严格解码 |
| decode_date_strict | True | 日期内容不可转换时完整str回退 | 必须能成为约定date／datetime |

SQL NULL始终None。边界严格仅内置bool，不接受0／1、None、字符串、第三方布尔或__bool__转换；非法赋值TypeError且原值／旧结果不变，后续核心只用Rust bool。

Connection保存新Cursor默认，创建时复制后独立；修改Connection不追溯已有Cursor，修改Cursor只影响后续新执行。cursor／transaction共用规则，结果固定本次execute选项，不在fetch读当前可变属性；无需服务端SET或通信。

所有属性由原生getset提供清晰native English运行时docstring及.pyi getter／setter：默认、两方向、精度／错误、快照和作用域。不限Python内置property；实际安装后的help／编辑器悬浮在D12／D13核对。

<a id="d09-q27-s01"></a>
**SET文本语义（原D09-Q27-S01，归入本类型规则）。** True仅拆分实际服务器文本，空文本→()，非空按逗号保序且保留可见空片段，不生成set／额外schema查询。SET('', 'red')可能把未选、只选空成员都返回空文，把red与空成员+red都返回red；不可从该文本恢复位图。SET('red','')返回red,时保留('red','')，不删尾空成员。False保原文也无法恢复不可见信息；这是明确文本能力边界，不是已验证数据库结果。

<a id="d09-q08"></a>
### D09-Q08 文本字段出现非法编码序列时怎样处理？

decode_text_strict=True按已确定编码严格解码，非法字节／不完整序列抛标准UnicodeDecodeError并按D11定位。False仅对已知适用编码surrogateescape，不猜另一编码、不替换／丢弃／NULL；未知编码仍报错。特殊代理码点在Python str中合法，不能伪造非法Rust str；输出可逆性不保证D07严格输入可重写或普通JSON导出可接受。

例UTF-8字节41 FF 42：True报[1,2)错误，False为A、U+DCFF、B。只涉及值转换而协议同步时不无故断连接；已有结果快照不因改选项立即改变，读取位置见Q15／Q16。

<a id="d09-q09"></a>
### D09-Q09 零日期、非法日历值与损坏文本的回退边界是什么？

decode_date_strict=True默认：正常DATE→date，DATETIME／TIMESTAMP→datetime；零日期、不完整日期、非法日历或其他不能转换内容报本地DataError，不能说全部在MySQL中非法。False仅在完整字段和协议有效时保留全部原文str，不修复／补零／丢微秒／NULL；正常日期仍按对象返回。

例0000-00-00、2026-02-31、2026-10-、not-a-date：True错误，False同文str；2024-02-29两者date。文本编码单独按decode_text_strict；通信截断／越界不凭回退编造原文，TIME不继承此开关。

<a id="d09-q10"></a>
### D09-Q10 DATETIME与TIMESTAMP输出是否附带时区？

DATETIME／TIMESTAMP按服务器返回年月日和钟面微秒生成naive datetime（tzinfo=None），不猜电脑时区、不附UTC、不额外查时区或再次换算。TIMESTAMP已由服务器按会话时区输出，DATETIME不作相同存储转换；默认UTC与aware输入的闭环归D10。

例服务端2026-10-23 12:00:00.123456→datetime(2026,10,23,12,0,0,123456)，不能额外加减8小时。不同连接会话时区下读改写要按真实输入规则，naive对象不自动保存来源时区。

<a id="d09-q11"></a>
### D09-Q11 日期时间的秒小数及微秒怎样保留？

秒小数0–6位用整数乘10幂准确变微秒，不float乘除、不另舍入／截断；.1→100000，.123→123000，.000001→1，.123456→123456。对象不保留原文位宽，列fsp另由元信息表示。超过6位或格式不符不静默截断；日期按Q09严格／原文，TIME按Q12报错，协议损坏始终报错。

<a id="d09-q12"></a>
### D09-Q12 TIME怎样保持负值、跨日及秒小数，并可选返回time？

use_timedelta=True默认将合法TIME完整转timedelta，含负号、跨日、微秒，不对24小时取模／按时区转换。False只接受可表示的一天内非负time（tzinfo=None）；负值、≥24h、坏格式或范围报DataError，不回退str／timedelta，不受decode_date_strict影响。

| 实际TIME | True | False |
| --- | --- | --- |
| 00:00:00 | timedelta(0) | time(0,0) |
| 23:59:59.999999 | 等值timedelta | time(23,59,59,999999) |
| 25:00:00 | timedelta(hours=25) | DataError |
| -00:00:00.000001 | timedelta(microseconds=-1) | DataError |
| NULL | None | None |

按列选定策略，Rust安全整数直接解析并构造最终类型，不先生成timedelta再time或Python文本。

<a id="d09-q13"></a>
### D09-Q13 列策略、字段视图与本结果上下文怎样一次建立并复用？

接收列定义后，按实际类型／unsigned／编码／精度与本次七项选项快照准备列策略，随原生结果复用，不从第一行Python值猜类型、不逐单元查目录。每值仍检查NULL、范围、格式及实际内容；同JSON列各行可为不同JSON类型。字段视图由正确拥有者保活，Python只在输出边界构造。

JSON采用jiter的Rust／PyO3 PythonParse直达最终Python对象，调用和依赖放绑定／输出crate；纯Rust协议／结果核心无PyO3。必要转码复用已有编码能力，无先造Python JSON字符串、第二次解析验证或整棵Rust Value树；具体版本／feature兼容由D13固定。

<a id="d09-q27-s02"></a>
**JSON数字（原D09-Q27-S02）。** 无小数点／指数的整数准确为Python int，不先f64或限于64位；小数／指数按binary64正确舍入，允许精度损失和带符号下溢，超有限范围报DataError。整数−0为0；−0.0保持负零，1e−400／−1e−400可为±0，1e400报错；9007199254740993准确int，同带.0可舍入9007199254740992.0。NaN／Infinity扩展拒绝，不套输入escape的非有限→NULL；仅关闭allow_inf_nan不证明指数溢出已处理，固定jiter后须验证并作必要最小原生适配。

<a id="d09-q27-s03"></a>
**JSON完整性及资源（原D09-Q27-S03）。** 一个字段恰好一个完整JSON值，允许规定空白；拒绝截断、第二顶层值、非空白尾随、注释／尾逗号／自动修复，不启用partial或用surrogateescape修坏JSON。两个双引号表示合法空JSON字符串，零字节字段是错误。实际重复key最后值生效，沿收到文本顺序，不排序或声称恢复入库前顺序。

复用消息及原生结果限额，不宣称封顶Python对象树／RSS；可捕获MemoryError保持。保留固定jiter的递归／数字资源防护，D13记录真实上限／口径并核对MySQL合法返回及本节数值契约；不套D07的64层／65位、不新增JSON限额参数或二次树计费。若实际入口不满足契约，报告具体差距后最小处理，不能默降支持。解析失败清理未交付输出并保留读取起点，不自动重发SQL。

<a id="d09-q14"></a>
### D09-Q14 execute成功与按需decode失败怎样分别呈现？

execute成功表示响应的协议／资源／状态处理完成，不表示全部Python字段已构造或事务已提交。必要提前原生解析允许，但通常内容转换在fetch实际需要时暴露；不为统一报错时机全量物化或重复扫描。

纯值转换失败不自动关闭已同步健康连接，也不否认SQL执行；传播出transaction仍走真实异常出口。错误类别／定位归D11，位置及临时值规则见Q15–Q17。

<a id="d09-q15"></a>
### D09-Q15 fetchone遇到字段转换错误，读取位置是否推进？

fetchone整行所有字段及tuple成功才提交下一行位置；失败保留本行，不交部分字段、不跳行／内部重试／重发。直接再读仍面对同一坏行；可以停止／替换结果或由应用改策略后重执行，单改Cursor属性不改变旧结果。无首版scroll／跳过接口。

<a id="d09-q16"></a>
### D09-Q16 fetchmany／fetchall中途失败，整次读取位置怎样提交？

fetchmany／fetchall本次全部行及外层tuple成功后一次提交位置；中途失败释放未交付输出，保留调用起点。此前其他成功调用不回退；临时位置可承担原子提交，不复制整份原生结果。本次成功交付前仍可能要读的行不能提前回收。

例起点三行12h、13h、25h，time策略fetchmany(3)失败后，fetchone仍从12h开始。

<a id="d09-q17"></a>
### D09-Q17 Python输出分配失败或fetch被中断怎样清理？

可正常传播的分配失败或中断，清理本次未交付Python引用／临时值，保留调用起点和所需原生行；先前输出仍有效。保留原MemoryError／用户中断，不包装成普通数据错误／耗尽，不自动重试；清理诊断失败不覆盖主因，纯本地失败不无故断健康连接。

<a id="d09-q18"></a>
### D09-Q18 已消费的原生行存储何时释放？

成功提交位置后，在原生自然块／拥有者边界及时回收已消费且无人需要的行；同一分配还有未读或失败恢复所需内容则保留，不搬移剩余数据只为逐行释放。仍是完整buffered接收，不承诺减少execute峰值。行释放不清列元信息／计数，不使已返回Python值或旧快照失效。

<a id="d09-q19"></a>
### D09-Q19 列名与来源字符串使用什么编码解释？

> 现行配置支持显式选择 `utf8mb3` 及其排序规则，仅限 BMP，见[字符集实现路线](charset-implementation-routes.md)。

名称按本结果真实元信息传输编码解释，不总假定UTF-8，也不拿业务列的binary编码解释name／table。character_set_results=NULL等不转码时按适用character_set_system元信息规则，不重新开放utf8mb3连接配置。坏字符按本结果decode_text_strict，未知编码／损坏协议不猜。

同一名称原生解析、按需Python转换复用，旧快照保留原编码，无属性查询往返。例BLOB payload AS 数据：字段bytes，columns.names仍为("数据",)。

<a id="d09-q20"></a>
### D09-Q20 ColumnInfo派生数值与编码属性在什么情况下可提供？

Columns项为只读ColumnInfo。以下29项顺序固定，先身份／来源，再类型／数值、编码／语义、约束／索引、原始协议：

| 序号 | 字段 | 类型 | 含义 |
| --- | --- | --- | --- |
| 1 | index | int | 本结果0基列位置 |
| 2 | key | str | 本结果内唯一访问键 |
| 3 | name | str | 服务端结果标签／AS别名 |
| 4 | original_name | str或None | 可靠原列名，无则None |
| 5 | table | str或None | 查询表名／别名，无则None |
| 6 | original_table | str或None | 可靠原表名，无则None |
| 7 | database | str或None | 来源schema，无则None |
| 8 | type_code | int | 实际MySQL协议类型码 |
| 9 | type_name | str或None | 已识别协议类型名，不猜DDL |
| 10 | column_length | int | 服务端预报显示字节长度 |
| 11 | precision | int或None | 可靠且适用的数值精度 |
| 12 | scale | int或None | 可靠且适用的小数位 |
| 13 | is_unsigned | bool | 适用unsigned标志 |
| 14 | is_zerofill | bool | 适用zerofill标志 |
| 15 | fractional_seconds_precision | int或None | 可靠TIME／DATETIME／TIMESTAMP秒小数位0–6 |
| 16 | collation_id | int | 实际协议character_set字段的collation编号 |
| 17 | collation_name | str或None | 同源目录识别的名称 |
| 18 | charset_name | str或None | 对应字符集名 |
| 19 | is_binary_string | bool | 类型与binary编码共同判定的二进制字符串 |
| 20 | is_enum | bool | 实际类型／标志表明ENUM |
| 21 | is_set | bool | 实际类型／标志表明SET |
| 22 | is_nullable | bool | NOT_NULL_FLAG的反义 |
| 23 | is_auto_increment | bool | 服务端报告自增标志 |
| 24 | is_primary_key_part | bool | 服务端报告主键成员 |
| 25 | is_unique_key_part | bool | 服务端报告唯一索引成员 |
| 26 | is_non_unique_key_part | bool | 服务端报告普通索引成员 |
| 27 | flags | int | 原始标志位 |
| 28 | decimals | int | 原始decimals字节／标记 |
| 29 | catalog | str | 协议catalog |

这是查询结果元信息，不是完整表schema；不额外查默认值／注释／DDL／枚举成员或扫描实际值。原始值保留，可靠派生才提供，可选未知／不适用None。column_length不是实际字符数、当前值长度或磁盘大小；索引成员不保证本列单独唯一。

NEWDECIMAL可靠时scale按元信息，precision扣适用符号／小数点占位计算，不能直接用column_length。整数／YEAR scale=0，precision不凭显示宽度猜；FLOAT／DOUBLE precision不冒充十进制精度，scale只有明确适用固定小数位时提供；decimals=31等特殊标记不能作31位小数。fsp只用于适用时间类型，与当前值尾零／输出选项无关。

保留未知collation_id，名称未知None；需要解码时另按可靠编码判断，不猜UTF-8。is_binary_string不只看BINARY_FLAG，不把数字／JSON／BIT全算bytes。各字段准确类型、MySQL来源、单位／None及生命周期写入英文运行时docstring和.pyi，不能只有Rust注释。

<a id="d09-q21"></a>
### D09-Q21 description七项怎样由同一元信息准确生成？

description为只读tuple[tuple[七项],...]，每列顺序固定name、type_code、display_size、internal_size、precision、scale、null_ok。前二必需，其余无有意义值则None；name同ColumnInfo.name，type_code实际整数，precision／scale／null_ok复用Q20，不拿显示宽度假充内部大小或扫描值求最大宽。

未执行／仅状态为None，合法零行SELECT仍有描述，读尽不清空。与Columns共一份Rust元信息，各自按需缓存，不先生成所有ColumnInfo才构造description。例可靠DECIMAL(10,2)非空列price可为("price",实际码,None,None,10,2,False)。这是PEP 249的description约定，不宣称整体DB-API完全合规。

<a id="d09-q22"></a>
### D09-Q22 重复列名、AS别名及全局key碰撞怎样保持既定规则？

name／names和description保留真实标签、AS及重复；key／keys只作当前结果唯一访问，不重排列或改原标签。唯一标签原样保留。重复标签组：同一来源候选保留标签；多来源的有表成员用协议table／别名＋点＋标签，无表保留标签；候选重复才按原顺序全部加.1／.2。来源区分schema和查询别名，同物理表自连接别名不同；不扫描SQL或退回original_name替代AS。

全局先保留原本唯一标签及其他不冲突唯一候选，编号避开保留／已用键，必要跳号，不把重复裸标签也全部预留。键可含点，是访问标记不是可逆SQL路径；完整来源另读属性。

| SELECT列示意 | names | keys |
| --- | --- | --- |
| u.id AS user_id | `("user_id",)` | `("user_id",)` |
| u.id,u.id | `("id","id")` | `("id.1","id.2")` |
| u.id,o.id | `("id","id")` | `("u.id","o.id")` |
| u.id,o.id,o.id | `("id","id","id")` | `("u.id","o.id.1","o.id.2")` |
| u.id,1 AS id | `("id","id")` | `("u.id","id")` |
| u.id,u.id,1 AS id | `("id","id","id")` | `("u.id.1","u.id.2","id")` |
| 1 AS x,2 AS x | `("x","x")` | `("x.1","x.2")` |
| u.id AS x,o.code AS x | `("x","x")` | `("u.x","o.x")` |
| u.id,u.id,1 AS `id.1` | `("id","id","id.1")` | `("id.2","id.3","id.1")` |
| u.id,o.id,1 AS `u.id` | `("id","id","u.id")` | `("u.id.1","o.id","u.id")` |

含点AS标签实际SQL须正确引用；表为元信息示意，不省略真实SQL语法要求。例columns[0]和columns["u.id"]同项，columns["id"]若非实际key则KeyError，不返回第一列。键精确区分大小写，不提供原标签歧义fallback。

<a id="d09-q23"></a>
### D09-Q23 Columns首版是否支持切片？

Columns不可变，支持len／迭代、整数／唯一str key和slice；整数负索引遵循序列，越界IndexError，缺key KeyError，非法索引TypeError；不支持append／赋值修改。只读names和keys均为tuple[str, ...]，与结果列顺序一致；无列时len=0、迭代为空、names=keys=()，整数／名称查找仍按相应错误处理。

slice返回tuple[ColumnInfo,...]，不另建Columns、不重编号／重命名，复用原项和快照；支持省略／负界／正负步长，越界裁切、空选()、步长0 ValueError。例[1:3]保原index1、2，[::-1]反序，[99:]为空。pyi重载精确区分int／str与slice返回，不让切片触发不必要的全部key生成。

<a id="d09-q24"></a>
### D09-Q24 唯一key及查找结构何时生成？

仅取columns、len／迭代、整数／slice项或name／names／description不触发全量key。首次ColumnInfo.key、Columns.keys或str查找，才按本快照所有列统一生成完整确定key，必要查找结构随后复用；不按访问顺序／切片范围局部消歧。

Rust派生与Python物化分开：只请求一key只物化对应str，实际keys访问才构造有序tuple；所有缓存完整成功才发布，失败不交半套结果／无限重试，无通用跨结果缓存框架。

<a id="d09-q25"></a>
### D09-Q25 元信息缓存与旧快照怎样跨新查询保持有效？

每个结果拥有独立不可变Rust元信息及编码／选项依据；Columns、ColumnInfo、切片与已生成names／keys／description解释该快照。Python缓存留绑定／包装侧，不进入纯Rust核心；已生成表示复用，未请求不全物化。

Cursor换结果仅解除自己的旧引用，外部旧对象保有必要原生拥有者；最后拥有者释放时Rust回收，不靠Python定期GC扫描Rust字段。独立Python纯值可自行存活，不强制固定原生快照；不能保活整个Cursor／连接／旧行。

首个用户SQL请求进入发送步骤前失败，保留旧当前结果；按D08-Q21切换后先进入无当前行结果状态，整次调用成功才发布最终快照。切换后失败仍保持columns为空、names／keys=()、description=None，fetch／next报InterfaceError；不能发布本批次较早成功查询的中间结果，也不恢复前次操作。整体失败计数另按D08-Q22。

状态型成功同样没有行列信息；有效零行查询及正常读尽仍保列。例旧列a保存后新查b：成功时当前b、旧对象仍a，后改编码不重解旧名；若新调用切换后失败，当前为空、旧对象仍a。Cursor.close直接读取信息的矩阵见D11，不与独立快照混同。

<a id="d09-q26"></a>
### D09-Q26 本地fetch与其他Cursor的网络操作如何隔离？

独立buffered fetch只用本Cursor结果、起点、快照及保护；可与同连接另一Cursor的网络命令独立推进，不逐字段抢连接执行权。各Cursor本地读取也各守自身保护，Python输出仍遵循解释器约束；同Cursor重叠修改／fetch或同连接冲突网络命令立即报忙。

分配／回收在自然拥有者边界更新必要额度，共享不重复计，外部独立列快照不固定整份行。无后台线程、全局结果表或逐单元查询／监控。

<a id="d09-q27"></a>
### D09-Q27 哪些代表实例足以核对decode准确性、状态与性能边界？

本题集中保留正常返回、失败读取、元信息／状态的已确认正确实例；不指定新增测试数量／笛卡尔积，不能把设计预期标成实测PASS。SET／JSON的详细值与解析规则已归入Q07／Q13，原D09-Q27-S01–S03锚点保留在对应位置。

<a id="d09-q27-s04"></a>
**A. 正常类型与七个选项的代表实例**

| 来源／设置及代表内容 | 已定Python输出与应核对的边界 | 既定依据 |
| --- | --- | --- |
| signed／unsigned BIGINT极值、YEAR 2026 | -9223372036854775808／18446744073709551615／2026均为准确int，不经float；非法范围不能借bytes回退掩盖 | Q01／Q02 |
| FLOAT／DOUBLE文本0.1及-0.0 | 直接解释为binary64 Python float，保留可表达负零；不额外量化f32；非法文本、溢出或异常非有限输出报错 | Q03 |
| DECIMAL完整文本1.2300，use_decimal分别True／False | Decimal('1.2300')／float 1.23；准确路径不受调用方低精度context无意舍入，不经f64反构造 | Q04／Q07 |
| BLOB内容00、41、FF；BIT内容05，decode_bit分别False／True | BLOB始终b'\x00A\xff'；BIT为b'\x05'／int 5；64位全1准确为18446744073709551615；NULL始终None | Q05 |
| 实际JSON列对象／数组／标量，decode_json分别False／True；普通TEXT内容像JSON | JSON原文本str／对应Python值；TEXT仍为str；JSON整数／小数／指数、负零、完整性及重复key直接沿Q13详例 | Q07、Q13 |
| SET文本red,blue／空文本／red,，decode_set分别False／True | False保留文本；True分别('red', 'blue')／()／('red', '')；不可见空成员不猜补 | Q06／Q07 |
| 已知UTF-8文本字节41、FF、42，decode_text_strict分别True／False | True明确定位解码错误；False为含A、U+DCFF、B的str；已知适用编码下可逆保留，不放宽JSON／协议 | Q08 |
| DATE有效2024-02-29及零日期0000-00-00，decode_date_strict分别True／False | 有效值两者均为date(2024, 2, 29)；零日期True报错，False保留完整同文str；损坏协议不回退 | Q09 |
| DATETIME／TIMESTAMP文本2026-10-23 12:34:56.123456；秒小数.1／.000001 | datetime(2026, 10, 23, 12, 34, 56, 123456)，tzinfo=None；.1为100000微秒、.000001为1微秒，均整数换算，不再次按时区改钟面 | Q10／Q11 |
| TIME文本12:34:56.123456及-25:00:00，use_timedelta分别True／False | 前者为对应timedelta／无时区time；后者True为timedelta(hours=-25)、False报错，不取模或继承日期回退 | Q12 |
| SQL NULL、空文本、空bytes、JSON null、SET零成员 | 字段分别None／''／b''／None／()；有效单字段行仍由外层tuple承载，例如(None,)与((),)，不误作读尽 | Q06／Q07／Q13 |
| 行结构有效但无专用decoder的类型，字段字节01、02、FF | 返回原始协议内容b'\x01\x02\xff'，NULL为None；实际type_code保留，不声称已解读几何等专用语义 | Q01 |

**B. 选项与失败读取的代表实例**

| 操作／前提 | 已定行为、暴露阶段与读取位置 | 既定依据 |
| --- | --- | --- |
| 为任一七个属性赋整数1／字符串'False'；Connection、已有Cursor及已执行结果分别改变设置 | 参数／setter处TypeError且旧值不变；Connection只影响新Cursor，Cursor设置只影响之后的新执行；已执行结果始终按原快照解码，不因fetch时当前开关改变而混用 | Q07–Q12 |
| 正常先fetchone取得第1行，随后第2行值转换失败 | 第1行已交付且位置不回退；第2行在fetch报错并停在该行，不返回部分字段，不自行重发SQL | Q14／Q15 |
| fetchmany(3)／fetchall从调用起点生成部分行后，遇到坏JSON／非法日期等值错误 | 释放本次未交付的临时输出，保留本次调用开始位置及仍需读取的原生行；不返回部分成功行，不撤销此前成功调用 | Q16 |
| fetch构造发生可正常捕获的MemoryError／KeyboardInterrupt | 清理本次未返回对象，保留调用起点，原主异常身份保持；单纯输出失败不无依据关闭同步的健康连接，不自动重试 | Q17 |
| 已有合法零行SELECT／正常读尽；尚无结果或状态型SQL后fetch | 有结果读尽：fetchone为None，fetchmany／fetchall为()，迭代为StopIteration；无结果时fetch报错，fetchmany(0)也须检查状态 | Q06 |

**C. 元信息、所有权与并发的代表实例**

| 前提／操作 | 已定输出及状态边界 | 既定依据 |
| --- | --- | --- |
| DECIMAL(10,2)／DATETIME(3)的可靠元信息；浮点decimals特殊值31；未知collation编号 | precision=10及scale=2／fractional_seconds_precision=3；31作为原始值保留，不猜scale=31；未知编码名称为None、原编号仍保留，实际解码错误另按契约 | Q19／Q20 |
| SELECT u.id, o.id及u.id, u.id, 1 AS `id.1`的元信息；按位置／key／slice访问 | names保留重复标签；前例keys为('u.id', 'o.id')；后例避让为('id.2', 'id.3', 'id.1')。切片返回原ColumnInfo的tuple且不改index／key；整数越界IndexError、缺key为KeyError、slice步长0为ValueError；其余命名详例直接引用Q22／Q23 | Q22／Q23 |
| 只读取names／description／按整数取得列；随后首次读单个key／keys；保存旧查询a的列对象后执行查询b | 普通访问不先生成整套keys；key需求按本快照全部列统一派生，Python单str／tuple按需复用。当前元信息变为b，旧快照仍为a且不固定全部旧行；description为PEP规定七项，正常读尽不清空元信息；新执行切换及失败空状态按Q25／D08 | Q21／Q24／Q25 |
| 成功消费自然存储块；或A本地fetch同时B在同连接进行网络命令 | 仅回收已无人需要的已消费块；失败调用仍需的行保留。A使用独立完整结果，不逐字段争用连接网络执行权；同Cursor重叠修改及同连接冲突网络命令按既定规则报忙，Python出口仍受解释器约束 | Q18／Q26 |

英文运行时docstring／.pyi、七属性和类型重载沿权威题；D12复用这些代表边界取得实际输出、错误、所有权及包含最终Python对象构造的性能证据，D13固定依赖实际能力。

<a id="d09-q28"></a>
### D09-Q28 完成清单与D10／D11／D12／D13怎样交接？

28项及关联S01–S04设计已确认。结果／fetch／列接口以本章为准，D10管理会话，D11管理异常和关闭，D12落实验收，D13核对jiter／PyO3真实范围及工程；没有新类型、运行时或实施自动授权。

<a id="d10"></a>
## D10 会话状态与事务


<a id="d10-q01"></a>
### D10-Q01 建连完成时，默认把会话time_zone设为UTC吗？

connect认证后由Rust将本会话time_zone设'+00:00'并确认后返回，尽量与其他允许赋值合并为单条SET，减少往返而不开多语句；HandshakeResponse不能代替这个设置。用固定偏移避免依赖命名时区表，不修改电脑／服务器GLOBAL／其他连接时区，也不每SQL重复SET。

TIMESTAMP及NOW等按本会话UTC解释／显示；DATE／TIME／DATETIME不因此自动换算。aware 12:00+08:00输入转04:00 UTC，naive 12:00仍是12:00，不猜客户端本地来源。不是通用init_command：配置由Rust生成、确认，普通SQL内核复用，不无条件额外commit。

<a id="d10-q02"></a>
### D10-Q02 首版是否公开time_zone配置，接受哪些值？

首版不公开time_zone连接参数，默认统一UTC；用户可按Q03显式SQL修改，不暗中每次恢复UTC。未来参数扩展须另定与输入语义的配合。

<a id="d10-q03"></a>
### D10-Q03 用户手写SET time_zone后，怎样保证输入与结果语义清晰？

允许用户成功SET改变时区并可靠更新；遇需自动归UTC的aware datetime，仅当前会话已可靠确认UTC才发送，否则相关请求前InterfaceError，说明状态／源位置／原因及安全恢复。即使实际参数用于DATETIME也同一限制，不能靠猜目标列豁免；naive和time原钟面规则不变。

复用必要会话上下文，在实际datetime路径轻量判断，无整批预扫描／逐参数查询／监控框架。未知依赖按Q14一次最小确认；确认仍非UTC／未知则拒绝，不自动改回或重发。SYSTEM或某地区目前恰好零偏移不等于可靠恒UTC。旧结果保执行快照，已有确认批量前缀不抹掉。

<a id="d10-q04"></a>
### D10-Q04 sql_mode建连继承还是指定，运行时变化如何作用于绑定？

提供专用sql_mode: str | None=None建连参数，Rust初始化安全设置并确认；无通用init_command／会话字典。None保留服务器模式，不默加减严格规则；显式值与空串语义见S01。运行中可靠模式变化只影响后续请求，scanner与writer必须一致，旧结果快照不变；未知状态按Q14，不能猜旧转义安全。

<a id="d10-q04-s01"></a>
#### D10-Q04-S01 sql_mode参数接收什么，空字符串表示什么？

None为不设置／保留当前模式；非空str按MySQL逗号分隔模式组合显式设置；空字符串明确清空会话全部模式，包含严格模式，不叫恢复默认。无list／tuple／配置类入口，不把空白文本悄悄作None或额外批准空白清空快捷语义。

安全绑定／编码，不拼用户模式作可执行SQL，不维护另一套随版本变化的模式大全；未知／不适用模式由MySQL返回。例None、"STRICT_TRANS_TABLES,NO_ENGINE_SUBSTITUTION"、""分别保留、指定、清空。

<a id="d10-q05"></a>
### D10-Q05 手写SET NAMES或结果编码变化，怎样与既定目录和旧结果衔接？

权威状态分别管理character_set_client、character_set_connection／collation_connection、character_set_results的实际发送／转换／接收职责。可靠变化后只更新相关上下文，不见结果编码变就一起改发送编码。旧buffered数据／名称保原编码解释；NULL／binary不转码也不表示所有内容改bytes，按D09分别处理。

utf8／utf-8别名仅本库配置入口，不改用户SQL SET NAMES utf8或把真实utf8mb3冒充utf8mb4。必要编码不支持／不可靠则对受影响操作明确报错，不猜／替换／改回，已成功SET与客户端后续不能处理分开说明。

例A缓存utf8mb4结果、B成功SET NAMES latin1，A旧结果不变，后续新请求用可靠新状态；只SET character_set_results不改client。

<a id="d10-q06"></a>
### D10-Q06 USE及当前数据库改变，需要保存哪些状态？

Rust内部维护已确认当前库名、已确认未选库、未知三种事实，按登录选择／可靠schema追踪更新，不凭拟发USE更新、不每SQL查DATABASE()／解析完整USE语法。未知当前库不阻断不依赖它的安全操作；失败影响按Q15。

旧ColumnInfo.database仍描述原结果来源；选择库不等同于改变编码。本题不增加公开Connection.database或select_db。例初始app_a后USE app_b确认，后续未限定表由服务器选app_b，旧来源仍app_a。

<a id="d10-q07"></a>
### D10-Q07 autocommit的初始默认值是什么？

autocommit: bool=True，严格内置bool，无None跟随服务器模式；connect建立／确认该值后才交付。此默认不同于PEP 249默认关闭，须明确说明，不宣称整库完全DB-API合规。显式事务仍有效，不在每execute后额外commit；many分块不自动原子，前块可能已提交。

<a id="d10-q08"></a>
### D10-Q08 set_autocommit怎样确认成功，切换有何事务副作用？

set_autocommit严格bool，完成必要开放／busy及执行权检查；可靠确认同目标值则省SET／额外查询，不当作探活。真正改变安全发SET、确认后更新；未知不能凭历史值同值省请求，不自动重放。

False→True按MySQL提交当前活动事务；True→False本身不因此提交；True→True不额外提交显式事务。transaction内允许主动切换，不拒绝或自动恢复／补BEGIN；前段已提交不能被后续回滚撤销。

<a id="d10-q09"></a>
### D10-Q09 自动提交、服务器事务及本地transaction作用域怎样分别表示？

三项分别保存：

| 事实 | 归属／含义 |
| --- | --- |
| autocommit模式 | 可靠开／关或未知；True不证明无事务 |
| 服务器实际事务 | 已完成命令边界确认的有／无／未知；ERR不自动刷新 |
| 本地transaction作用域 | Rust进入／退出所有权占用，不由COMMIT清零 |

例默认True／无事务／无作用域；进入后True／有事务／有作用域；块内commit后True／无事务／仍有作用域。作用域不长期持网络执行权；无需另建状态机框架、历史或Python状态对象。

<a id="d10-q10"></a>
### D10-Q10 begin／commit／rollback重复调用及手写等价SQL怎样处理？

begin()真实发送START TRANSACTION；已有事务时按MySQL先提交旧事务再开新事务，不套transaction进入的本地拒绝。commit()／rollback()分别实际发送COMMIT AND NO CHAIN NO RELEASE、ROLLBACK AND NO CHAIN NO RELEASE，无事务重复调用也按响应返回，不仅凭本地标记省请求；无额外前置COMMIT／查询。

手写SQL保持CHAIN／RELEASE等原文语义，不自动补NO条款；共用状态解析，用户execute更新其Cursor结果，内部控制不覆盖用户结果。例begin→写A→begin→写B→rollback，A已提交，B回滚，不是嵌套。

<a id="d10-q11"></a>
### D10-Q11 transaction内手动分段、捕获错误及多Cursor怎样配合？

transaction内手动提交／回滚／再begin及改autocommit按真实边界执行，作用域占用仍在；正常出口提交当时事务，传播异常按D11回滚当时事务，不撤销历史提交。业务自行捕获而不再传播的错误不触发额外强制全块回滚；捕获也不恢复已失效连接／已被死锁回滚的事务。

同Connection其他Cursor参与同一事务并串行命令，退出仅清本次transaction创建Cursor，不关别的Cursor或伪称各自事务。示例：普通重复键只回滚失败语句的已确认场景中，捕获后正常出口可提交其余成功语句；死锁已回滚整事务则不能假设先前A仍会提交。

<a id="d10-q12"></a>
### D10-Q12 DDL、SET等隐式提交及不可回滚副作用怎样报告？

允许事务块中合法DDL／SET，不额外拦截、自动补事务或恢复原边界。普通CREATE／ALTER等可隐式提交，临时表CREATE／DROP不作相同隐式提交但本身也未必可ROLLBACK；非事务引擎副作用不能撤销。SET autocommit=1的提交条件按Q08，不把所有SET作提交。

SQL报错可能发生在隐式提交之后；只有可靠事实才能说明提交／回滚，不能因ERR声称原修改都可回滚或原子DDL可由用户ROLLBACK撤销。无自动补偿、SQL全语义框架或schema查询。

<a id="d10-q13"></a>
### D10-Q13 哪些响应状态或会话追踪信息作为可靠来源？

协商CLIENT_SESSION_TRACK，准备并确认必要系统变量及schema追踪。正常OK／终止响应status_flags提供适用autocommit／IN_TRANS／NO_BACKSLASH_ESCAPES；定向变量为time_zone、sql_mode、character_set_client／connection／results、collation_connection，以及D11的net_read_timeout、net_write_timeout、wait_timeout、innodb_lock_wait_timeout。当前库取可靠schema块；不默认全变量、GTID／事务特征追踪。

仅实际返回且可证明的变化更新；一般变化提示不等于全部新值，ERR不含OK式状态。初始必要事实仍须确认，无逐SQL固定查询、后台监控或Python状态对象。自动提交／事务／作用域沿Q09分别维护，不把追踪设置本身纳名单就当永不失效。

<a id="d10-q14"></a>
### D10-Q14 任意用户SQL可能改变必要状态时，何时受控刷新？

沿S01的保留配置使用契约及S02的有据、有界最小确认。合法业务SET变化照常支持，不建立全SQL拦截器。正常可信路径无额外查询；不承诺任意破坏追踪后仍无条件同步，也不把一次当前读数当永久追踪修复。

<a id="d10-q14-s01"></a>
#### D10-Q14-S01 驱动依赖的会话追踪配置，是否保留给驱动管理？

本库实际依赖的session_track_system_variables名单、session_track_schema等由驱动管理，用户不得主动／间接破坏；只限必要配置，不禁业务time_zone／sql_mode／编码变化。客户端不承诺预先拦截或同响应检测所有破坏；有据发现则失效受影响事实并说明已执行情况，不沿用旧值、悄悄重装或为检测每SQL查询。

<a id="d10-q14-s02"></a>
#### D10-Q14-S02 在协议安全、确有依赖缺口时，是否自动完成一次最小确认？

当下一操作确实依赖已知未知／失效状态，且前响应完整、协议同步、连接可用并有执行权时，自动在同一操作截止内作一次必要只读确认；安全可合并缺口一并取，确认后按真实值继续或拒绝。失败／仍未知／时间不足清晰报错，不重复碰运气。

不重发原SQL、不改业务值、不重装被破坏的追踪，不用会话读数倒推丢失COMMIT结局。无关未知不阻断安全操作；协议／编码不安全不盲发确认。内部确认不覆盖用户Cursor结果／计数，其真实通信及可能改变服务器诊断区须说明。

<a id="d10-q15"></a>
### D10-Q15 服务端ERR后，哪些会话或事务事实仍可相信？

完整ERR后按可靠错误语义及上下文分别保留、更新或失效事实；不能因ERR就确认无事务／UTC／全会话状态，不能可靠界定影响时扩大到必要相关字段。普通SQL错误不自动使传输失效，也不每ERR全量查询。

InnoDB普通重复键可仅回滚语句、死锁可整事务回滚；锁等待超时受innodb_rollback_on_timeout影响，不靠同一类异常一概断言。可能先隐式提交的DDL报错亦不等于旧事务仍可回滚。原ERR码／SQLSTATE／消息保留，主次异常按D11。

<a id="d10-q16"></a>
### D10-Q16 结果未知或必要状态无法确认时，下一操作怎样处理？

本地未发送错误且协议健康保留连接，既有批量确认前缀仍在。协议安全仅缺必要状态按Q14一次确认，仍不明只拒绝依赖操作。部分发送／未完整响应或事务结束确认丢失而不能安全复用时，当前收尾即禁用并释放TCP／Unix／TLS，不等用户close或GC，也不清busy后继续收命令。

不盲发COM_QUIT／ROLLBACK挽救不同步流，不自动重连／重放；关闭不等于取得提交／回滚确认。已有独立Python值及元信息保持有效，Cursor旧buffered使用矩阵归D11。

<a id="d10-q17"></a>
### D10-Q17 批量分块与已有结果，何时使用新的会话状态？

每实际命令完整响应与必要状态更新后才准备下一请求；同次批量也用可靠新状态，上下文不变复用布局／编码行，只有相关变化才更新。解码七选项固定execute快照，每份结果保存实际接收编码；后改属性／SET或另一Cursor执行不重解旧结果。批量仍只保末次结果，不因状态规则增加全批结果容器。

<a id="d10-q18"></a>
### D10-Q18 共享会话状态怎样在命令边界发布和复用？

持执行权完成响应解析、可靠变化／未知／失效发布后，才推进下一块或交接；不能发布半更新组合或只清busy留伪健康。已有保护足够，无全量状态复制／通用版本框架。

立即报忙＝新调用本地抛InterfaceBusyError，不发送、不等待／排队、不取消原操作、不关闭健康连接；A结束后由应用重新发起B。独立buffered fetch及不可变元信息不争网络执行权，整个transaction正文也不持命令锁。

<a id="d10-q19"></a>
### D10-Q19 用哪些代表行为核对本板块？

核对八类真实行为：初始化／UTC；业务会话与库变化；autocommit／直接控制；作用域及多Cursor真实事务；完整ERR；未知与失效；批量换块；共享状态交接／旧结果。每项说明服务器事实、Rust所知和Python可见结果；用例按真实分支安排并复用有效证据，不固定八条测试或作全部参数笛卡尔积。

<a id="d10-q20"></a>
### D10-Q20 完成清单及D11／D12／D13怎样交接？

20项及关联子题设计已确认。D11负责错误、时间和生命周期，D12负责实际证据，D13负责固定组件和实施。状态的唯一语义仍在本章，不复制到接口或验收章再维护一份。

<a id="d11"></a>
## D11 异常、超时、生命周期与独立retry


<a id="d11-q01"></a>
### D11-Q01 普通API参数的类型／取值错误

- 普通公开参数类型不符抛TypeError；类型正确但取值不符合已定要求抛ValueError。有更准确的标准异常时保留其适用语义。
- TypeError／ValueError及标准／用户原异常不属于本库SQLAeroError契约，不添加code、is_server_error或error_info，不通过包装或多继承强行纳入库家族。MemoryError、KeyboardInterrupt等保留原身份。
- 数据库运行、对象状态、绑定、escape和decode按Q04–Q07分别分类，不能仅因发生在客户端就归ValueError。
- 正确实例：set_autocommit(1)因需要内置bool而抛TypeError，本次设置不发送；set_autocommit(False)通过类型检查后仍须遵守实际连接状态。批量后段发生参数错误时，不据异常类别断言全批从未执行。
- 实施验收：类型／值错误分类、原异常身份和原生诊断保持；有效输入行为不因诊断改变，不给标准异常增加库字段。


<a id="d11-q02"></a>
### D11-Q02 公开异常类树与导出

```text
BaseException
└── Exception
    ├── SQLAeroError
    │   ├── InterfaceError
    │   │   └── InterfaceBusyError
    │   └── DatabaseError
    │       ├── DataError
    │       ├── OperationalError
    │       │   └── OperationalTimeoutError
    │       ├── IntegrityError
    │       ├── InternalError
    │       ├── ProgrammingError
    │       └── NotSupportedError
    └── Warning
        └── SQLAeroWarning
```

- 上述11个库异常类（包含SQLAeroError根类）及SQLAeroWarning在sqlaero.errors命名空间公开，包名按D13-Q04。普通标准异常与用户业务异常保持原样。
- OperationalTimeoutError只继承OperationalError，可由OperationalError／DatabaseError／SQLAeroError／Exception捕获，不由内置TimeoutError或OSError捕获；其底层cause的类型不会改变外层继承。
- InterfaceBusyError只继承InterfaceError，表达已确认的重叠冲突；新操作不发送、不排队、不取消原操作。
- SQLAeroWarning直接继承内置Warning，能由标准warnings机制按该类过滤；不承担库异常的code／来源契约。服务器警告继续由warning_count表示，不因此自动warnings.warn或发送SHOW WARNINGS。
- 不导出Error、BusyError、库TimeoutError等别名；不为每个错误码增加异常类。不凭相似类名宣称完整DB-API合规。
- 实施验收：逐类核对名称、直接基类、捕获关系、警告独立性和实际导出；建立涵盖全部已纳入功能真实失败的同一错误清单；Rust出口、Python类型、英文docstring及.pyi一致。


<a id="d11-q03"></a>
### D11-Q03 完整MySQL错误码映射与未知码回退

- 目标为支持版本MySQL 8.4／9.7中全部能够通过协议ERR返回的服务端错误码，包括适用的共享全局码。仅用于日志的MY编号、其他客户端库CR编号及普通Warning／Note不冒充协议ERR；某编号若确可通过ERR返回，即使符号包含WARN也纳入。
- 在获准实施时冻结官方目录／源码身份，逐码记录编号、官方符号、适用SQLSTATE、精确公开异常类和依据；相同语义共用实现，同码版本差异明确处理。一个“版本＋code”只有一个确定分类，已知码遗漏为0。
- Rust静态映射、两套公开枚举及可读清单使用同一维护来源；完整已知码映射优先于SQLSTATE，已知遗漏不是正常fallback。
- 有效但未在维护目录内的新增／未知码，仅按下列SQLSTATE前两字符回退；其余、通用、缺失或无适用规则者为DatabaseError。所有分支保留实际code、SQLSTATE和原消息，is_server_error=True。

| 未知码的SQLSTATE类别 | 回退异常 |
| --- | --- |
| 08 | OperationalError |
| 0A | NotSupportedError |
| 22 | DataError |
| 23 | IntegrityError |
| 42 | ProgrammingError |
| 其他／无适用信息 | DatabaseError |

- 不按错误编号大小、英文消息或宽泛数字段推断类别。未知码不要求成为公开枚举成员，也不能因枚举未定义而丢失原码；仅在错误路径查询静态映射。
- 正确实例：已知1062按明确映射为IntegrityError；未知有效码且SQLSTATE为23000时回退IntegrityError，HY000／40001／无SQLSTATE时为DatabaseError。1205保留实际服务端码与来源，其精确异常类随逐码清单落实；不冒充客户端截止编号。
- 实施验收：目标集合100%映射、分类和清单一致、未知回退五项与默认分支准确；代表性ERR验证接线与原始信息，无须逐码制造真实数据库故障。映射未完成时不得宣称全映射验收通过。


<a id="d11-q04"></a>
### D11-Q04 建连、认证、TLS、I/O及协议运行失败

| 实际失败 | 公开类别 | 编号／来源及行为 |
| --- | --- | --- |
| DNS失败、连接被拒绝或网络不可达 | OperationalError | 本库自有码、False，保留真实阶段／系统原因 |
| TLS握手、证书或主机名验证失败 | OperationalError | 本库自有码、False，不降级明文 |
| 实际I/O断线、EOF或连接重置 | OperationalError | 本库自有码、False，保留实际请求／响应进度 |
| 本库截止到期 | OperationalTimeoutError | 本库自有码、False，不据此推断SQL未执行 |
| 对端报文格式、长度、序号或结构无效，无法安全继续 | OperationalError | 本库自有码、False，不信任损坏ERR字段 |
| 明确不支持必要的协议／认证能力 | NotSupportedError | 本地识别用本库自有码、False；与损坏报文区分 |
| 有证据证明本库状态／逻辑不变量违反 | InternalError | 本库自有码、False；不掩盖普通运行失败 |
| 任意阶段收到完整有效服务端ERR，包括认证拒绝 | Q03映射／回退 | 保留实际MySQL码、消息及True |

- 错误类别不单独决定关闭、回滚或重试；按既定真实协议／事务状态收尾，不自动重连或重放。标准／用户原异常保持。
- D02-Q30的ping特殊布尔出口保持：已约定的关闭、明确断线或探活超时返回False；忙冲突、协议异常、程序错误和用户中断按原契约抛错，不宽泛吞掉所有OperationalError。
- 实施验收：代表性运行失败、有效ERR、内部故障与既定特殊返回正确；主code／来源及底层原因不丢失。准确截止和Rust出口分别续Q23–Q24、Q32。


<a id="d11-q05"></a>
### D11-Q05 对象／结果／会话前置条件失败

| 已确定的拒绝情形 | 公开类别 | 行为 |
| --- | --- | --- |
| Connection／Cursor冲突操作重叠 | InterfaceBusyError | 新操作不发送、不排队、不取消原操作 |
| 对已关闭对象调用要求开放的方法 | InterfaceError | 不发送；只读属性／旧结果的准确访问矩阵续Q30 |
| 无行结果而fetch／next | InterfaceError | 未执行或DML／DDL无行结果；与合法空SELECT或读尽区分 |
| transaction进入时已有活动事务／作用域 | InterfaceError | 本地拒绝，不发BEGIN、不执行块、不改旧事务 |
| aware datetime要求UTC而会话已知非UTC或无法可靠确认 | InterfaceError | 说明状态及源位置，本次含该值请求不发送；既有批量前缀保持 |

- 均使用实际本地自有码与False。必要确认遇到真实通信失败时保留Q04运行错误，不改称前置条件错误。
- 正确实例：新Cursor或UPDATE后fetchone抛InterfaceError；合法0行SELECT的fetchone为None、fetchall为()、next抛StopIteration。重复close及关闭后ping等既定例外保持，不扩大拒绝范围。
- 实施验收：状态分支与分类准确，不额外探测或改变原连接／事务／读取位置；关闭矩阵见D11-Q27–Q31。


<a id="d11-q06"></a>
### D11-Q06 escape、绑定与输入编码失败

| 实际失败 | 公开类别 | 边界 |
| --- | --- | --- |
| 普通API参数类型／取值不符合要求 | TypeError／ValueError | 标准异常，不加库字段 |
| 未支持的直接类型、子类或实际元素类型 | TypeError | 不隐式str／迭代转换，保留可确定源路径 |
| 支持数值超过D07批准的整数／Decimal等表达边界 | DataError | 本地code、False；不增加目标列日期／时长范围拒绝 |
| 真循环或超过已定64层容器上限 | DataError | 本地code、False；无环重复引用仍允许 |
| 参数数量、D08必要模板词法或绑定结构不符合 | ProgrammingError | 本地code、False；不做完整SQL语义验证 |
| SQL／文本参数无法按已知编码无损表示 | UnicodeEncodeError | 保留encoding、object、start、end、reason原生诊断 |
| 获准输入边界回调的原异常或真实MemoryError／KeyboardInterrupt | 原异常 | 不统一包装，必要背景走notes |

- 当前构建失败不发送残缺请求；先前批量成功前缀不被抹掉。编码字符区间按原Python字符串0基半开范围，必要字节到字符换算仅在失败时进行。
- 实施验收：与D07／D08已定值、结构、循环／深度和源定位一致；code／来源只赋予库异常，原异常和已确认执行事实保持。资源限额分类续Q26。


<a id="d11-q07"></a>
### D11-Q07 decode、JSON、Python物化与协议错误

| 实际失败 | 公开类别 | 边界 |
| --- | --- | --- |
| 数值字段格式／范围错误，或严格日期无法成为约定date／datetime | DataError | 本地code、False；SQL NULL、合法零值和获准原文回退不算错误 |
| use_timedelta=False而合法TIME为负或超过time表示范围 | DataError | 输出类型不能承载，不否认SQL已执行 |
| decode_json=True而JSON语法／完整性／数字范围不合D09 | DataError | 仅内容错误；不回退str、不接受部分解析 |
| 已知编码下严格文本字节非法 | UnicodeDecodeError | 保留标准诊断，不加库字段 |
| Python物化真实发生MemoryError／可传播中断 | 原异常 | 清理未交付临时值，保留fetch调用起点 |
| 收包断线、截断、序号／长度／字段边界损坏 | Q04的OperationalError；本库截止为其超时子类 | 依真实阶段处理，不套文本／日期宽容回退 |
| 有证据证明本库逻辑不变量失败 | InternalError | 与普通坏字段及任意依赖库错误区分 |

- 仅完整同步结果中的内容／Python转换失败不自动关闭健康连接、不重发SQL；异常传播到transaction出口时仍按既定事务规则收尾。
- fetchone整行成功才推进；fetchmany／fetchall整次构造成功才提交位置。未知MySQL值类型的原始bytes回退保持；decode_text_strict=False与decode_date_strict=False仅适用D09各自批准的回退，不放宽JSON／TIME／协议。
- 实施验收：分类、原异常、读取位置、已有值政策和SQL成功事实均保持；错误桥接按实际jiter／PyO3能力验证，不重复解析一遍JSON，也不在成功循环加诊断采集。


<a id="d11-q08"></a>
### D11-Q08 异常构造、args、消息和只读属性

```python
class SQLAeroError(Exception):
    def __init__(
        self,
        message: str = '',
        *,
        code: int | None = None,
        is_server_error: bool | None = None,
    ) -> None: ...
```

上述为公开构造签名说明，全部子类一致。只提供这三个构造参数；error_info及additional_errors不是构造参数。

| 主异常自定义属性 | 类型 | 契约 |
| --- | --- | --- |
| message | str | 原始主消息，默认空串，不含展示前缀 |
| code | int \| None | 普通整数编号或手工未提供的None |
| is_server_error | bool \| None | 直接来源／手工声明，None表示未声明 |
| error_info | ErrorInfo | 按需形成并缓存的只读主诊断快照；本库新增真实诊断后的更新规则见Q17-S02 |

- 三个快捷值与主ErrorInfo对应值共用一份权威数据；读取快捷值不强制生成完整Python诊断对象。后续独立错误的唯一公开路径为error.error_info.additional_errors，不在主异常增加同名别名。
- message只接受str，不隐式str转换，显式None不合法。code接受None或int／IntEnum，排除bool，保存为普通Python int；手工整数不按协议u16或Rust i64范围截断。is_server_error只接受None或内置bool，拒绝0／1及字符串。
- 手工构造只检查参数结构和类型，不检查编号范围、枚举登记、code／来源／异常类语义配对，也不推断或改写声明。驱动自产完整性另按Q09执行；例如用户手工声明code=1062、is_server_error=False可以构造，不代表驱动会这样映射服务端重复键错误。
- 未提供message实参时args=()；明确提供message，包括空串或message关键字时args=(message,)。省略时message仍为''。args只保存消息，不加入code、来源、原值或诊断；不承诺任意多个位置参数或复制／序列化能力。
- 四项自定义属性和本库异常的args只读：赋值／删除AttributeError，tuple元素修改TypeError，原值保持。Python原生__traceback__、__cause__、__context__、add_note等机制不冻结；标准／用户原异常不改。
- 只读是本库接口约定，不是防反射安全保证。详细诊断不增加sqlstate、os_errno、stage、operation、execution_state、completed_rows或transaction_outcome等主属性，也不增加替代字典／全局旁路表。

| 构造示例（设计，未运行） | args | str／print的文本主体 |
| --- | --- | --- |
| SQLAeroError() | () | 空字符串 |
| SQLAeroError('') | ('',) | 空字符串 |
| SQLAeroError('Failure') | ('Failure',) | Failure |
| IntegrityError('Duplicate entry', code=1062, is_server_error=True) | ('Duplicate entry',) | Server Error [1062]: Duplicate entry |
| SQLAeroError('Failure', code=1062) | ('Failure',) | Error [1062]: Failure |
| SQLAeroError('Failure', is_server_error=False) | ('Failure',) | Client Error: Failure |

- str来源True为Server Error，False为Client Error；仅code时为Error [code]，仅来源省略编号，两者均无时仅message。空message不加多余冒号，全部缺省为''；未知来源不当作客户端。print仅按Python规则添加换行，notes不自动进入单独str／print。
- 实施验收：全部11类签名、严格类型、缺省／显式空消息、args、只读、来源展示、快捷值一致及按需诊断行为准确；英文运行时docstring、.pyi和Rust出口一致。拒绝未公开关键字，保持原生链／notes能力。


<a id="d11-q09"></a>
### D11-Q09 code、直接来源、原始编号及公开枚举

<a id="d11-q09-s03"></a>

- 适用范围是SQLAeroError及全部子类，标准／用户原异常和独立SQLAeroWarning不增加共同字段。公开手工构造可缺省为None；驱动自产库异常必须有实际int code和实际bool is_server_error。
- 有效服务端ERR：保留实际2字节无符号MySQL编号，is_server_error=True；未知有效码也如此。仅写日志的MY编号、其他客户端库编号不混入收到的ERR。
- 客户端库错误：code为大于65535的已登记固定正整数，is_server_error=False。本库19个实际编号65536–65554已在[唯一目录](../data/error-catalog.json)登记，说明见[错误码清单](error-codes.md)；其他示例数字不构成指派；不借用OS errno或其他库编号，不回收旧code表达无关含义。
- 来源表示当前错误的直接报告来源，不是最终物理归责，也不证明SQL未执行／已回滚或可重试。服务器关闭而客户端只收到EOF时，报告的是本地通信错误及False；数据源来自服务器但客户端decode失败，同样可为False。
- 每个主／次级错误保留自己的code和来源，不能被后续rollback／close或底层原因覆盖；内部生成的编号／来源必须一致，用户手工构造不受此语义配对限制。
- SQLSTATE保存实际ERR携带值供Q03回退和必要notes使用；缺失不反查补造，不公开主异常sqlstate或在ErrorInfo增加该字段。真实OS编号保存在对应原生原因和ErrorInfo.os_errno，只取该节点已有值，不从当前last_os_error、别的节点或消息猜测。

**公开错误码枚举及逐成员说明**

- 在sqlaero.errors命名空间公开SQLAeroErrorCode与MySQLErrorCode两套Python IntEnum，分别描述本库客户端自有码和MySQL服务端协议码，均为必要公共API。它们不只是Rust内部枚举，也不同于sqlaero.typing.ErrorCodesInput类型别名；用户可直接将两套枚举成员用于Q34的retry规则。error.code始终为普通int或None，不因已知／未知枚举成员而改变返回类型。
- 本库成员使用清晰英文大写下划线名称；MySQL成员沿用可用的官方符号和原编号，例如MySQLErrorCode.ER_DUP_ENTRY为1062。本地具体成员与编号待唯一维护清单冻结，不用示意成员代替完成。
- 每个公开成员逐一提供英文说明：编号、含义／触发条件、来源、实际映射的精确异常类及必要版本条件；不能只给枚举类总说明或泛写SQLAeroError。成员说明不增加运行时exception_type等属性。
- Rust内部枚举／静态表、Python公开枚举及可读清单共用维护来源，不手工维护多份不同编号，不在每次调用重建目录，不公开成熟依赖的内部类型充当本库接口。
- 实施验收：驱动自产编号／来源完整且准确、未知码保留、跨附加诊断不改主值、全部应公开成员存在且逐项说明；类型、值、精确映射、.pyi及英文文档一致。全码表未完成不得宣称验收通过。


<a id="d11-q10"></a>
### D11-Q10 阶段、操作和执行事实

- Rust内部保留必要阶段、公开操作名和真实命令事实；主异常通过message／notes说明，不增加对应公开属性、执行状态枚举或替代context容器。ErrorInfo.stage按Q17保留。
- 操作用用户可识别的cursor.execute、cursor.fetchall、connection.commit、connect等入口说明；阶段按check、connect、bind、send、receive、decode、begin、commit、rollback等真实上下文表达，不泄露内部函数路径或用.__enter__／.__exit__作公开阶段。关闭诊断区分cursor.close与connection.close；完整阶段词表随后续真实场景落实。
- 区分明确未发送、完整成功、有效ERR、结果未知和无适用命令；当前命令不是整个批量或事务。错误响应不保证零副作用，成功响应不等于事务提交，完整响应后的Python物化失败不改写SQL成功事实。
- MySQL原message保持，必要背景走notes；内部阶段／位置未知不猜测，不为诊断新增查询、重发或成功路径追踪。独立retry的匹配契约见Q33–Q35，首版不解析文字自动恢复。


<a id="d11-q11"></a>
### D11-Q11 输入定位与有限原值展示

- 位置指向原SQL模板和用户args，使用0基索引／半开字符区间；args[2][1]等路径不随合并SQL或分块漂移。不能把生成SQL字节偏移、局部块序号或含糊服务器位置冒充准确源位置。
- 说明采用“位置＋必要类型／原值摘要＋原因”，仅格式化实际出错值。不增加input_path等属性；程序分类使用code／来源，执行事实按Q10内部保存及文字诊断，不依赖不存在的公开execution_state。
- 短数值、日期和Decimal等可安全简短表示者可展示；长str／bytes使用转义预览，最多160个显示字符并明确标注截断，可靠时说明原长度。容器只说明必要类型、已知长度和实际出错元素；循环／深度错误不递归展开，不执行任意用户repr回调。
- 编码失败保留UnicodeEncodeError原类型及encoding／object／start／end／reason；原字符串字符范围为0基半开区间，必要字节换算只在失败时进行。额外源路径进入notes，不包装或新增标准异常字段。
- aware datetime会话条件错误使用InterfaceError，说明已知非UTC或无法确认、实际源位置、原因及当前含该值请求未发送；已确认批量前缀不抹掉，不为诊断重查状态或转换整批。
- 已知密码／认证材料不输出，不附完整args／SQL；截断不等于业务数据脱敏，MySQL原消息和标准异常原诊断仍保持。摘要失败不能覆盖主错，args中不增加独立原值元素。
- 正确实例：cursor.execute failed while binding args[2][1]: Decimal('1E+100') exceeds the supported range. 未知位置不编造。
- 实施验收：嵌套路径、源字符区间、分块定位、160字符预览、安全边界、诊断失败保原错和成功路径无全量采集；公开签名／.pyi不增加定位字段。


<a id="d11-q12"></a>
### D11-Q12 结果位置及字段诊断

- 解码行号从当前整个结果集起点按0基累计，不从本次fetch重新计数，也不是数据库主键／物理行位置。新结果从0开始，已保存诊断不随后续执行漂移。
- 列说明采用0基column索引和可靠唯一key，例如column[2] (key='u.created_at')；复用Rust元信息及既有命名规则。无可靠key只显示确定索引，不构造完整Python Columns／重查服务器／强行解码坏元信息。
- 正确实例：已成功读取前100行，fetchmany(10)内第5行失败，报row[104]，不是row[4]；整个调用失败仍停在读取起点100。
- 原字段按Q11有限摘要，位置进入message／notes，不加row_index／column_index字段。标准UnicodeDecodeError保持原诊断，MySQL原消息不改；元信息或摘要失败不能掩盖原错。
- 实施验收：跨fetch的绝对索引、重复列key、缺失元信息、原异常／读取位置保持和无额外通信。


<a id="d11-q13"></a>
### D11-Q13 批量部分执行与计数

- Rust保存本次调用已确认执行的连续源输入前缀、当前命令及源范围，通过message／notes说明；不公开completed_rows、进度容器、BatchResult或全量历史日志。
- 已escape／缓冲不算服务器确认执行。示例：args[0:100]已确认，args[100:110]仅缓冲，处理args[110]失败，前缀仍为100，不是110；源位置不改成块内序号。
- 源输入数量、MySQL affected rows和提交／持久化是不同事实。只累加实际确认的响应，不按源行数推算affected rows或插入ID，不把未知置0；已有前缀不等于已提交。
- 当前请求等待中断则保留未知及相关范围，不自动从前缀后重发。失败／回滚不抹掉实际执行历史，也不虚称整批成功或零执行。
- 实施验收：确认前缀、未发送缓冲、未知命令、计数归属及主错不变；标准／用户异常只加必要notes。独立retry遵循Q33–Q35，不自动从已确认前缀续发SQL，不能把测试队列断点恢复混为产品自动恢复。
- 公开计数按D08-Q22：已进入新执行但调用失败时整体未知，确认前缀只作异常诊断；发送前本地失败保留旧计数，成功execute后的fetch转换失败不改成功计数。


<a id="d11-q14"></a>
### D11-Q14 事务与连接事实的保存和呈现

| 实际证据 | 必须保留的说明 |
| --- | --- |
| COMMIT确认成功、随后清理失败 | 提交已确认，不改称提交失败或未知 |
| ROLLBACK确认成功 | 当前事务可撤销范围内回滚已确认，不承诺撤销此前提交或外部副作用 |
| 控制动作收到有效ERR | 保留实际错误及可靠状态，不伪称成功 |
| 可能已执行而确认丢失 | 结果未知，不写成未执行、已回滚或零影响 |
| 控制动作未尝试 | 说明未尝试及实际原因，不制造失败异常 |

- Rust保存必要事实用于正确收尾和文字诊断；主异常仍只有Q08四项属性，ErrorInfo只含Q17十三项字段。公开接口不承诺自动事务恢复，也不解析文字决定重放。
- 按Rust可靠状态说明连接保留可复用、已关闭／失效或无法确认；不为诊断ping／查询，也不把本地可复用当作未来网络必健康。完整同步响应后纯Python转换失败不自动关闭健康连接。
- 手动commit／rollback／begin、DDL隐式提交、非事务写入及外部副作用均按真实范围说明，不建立全量事务历史或把整个with包装成原子事务。
- 实施验收：事实与错误分别保存；原异常、主code／来源、既有链及后续独立失败均保持，未知不升级为确认。


<a id="d11-q15"></a>
### D11-Q15 标准／用户原异常的附加说明

- 保留原对象、类型、message、args、traceback及原cause／context，不包装为库异常或由本库生成ExceptionGroup，不给标准／用户异常强加error_info等属性。
- 每个真实库处理边界，把本次新增且相关的诊断合成一条多行note，按“事务收尾→资源清理→最终状态”组织。既有notes保持原内容／顺序；跨越另一个真实边界出现新事实可再加一条，不保证异常一生只有一条note。
- 示例note按行包含SQLAero context:、Transaction: rollback confirmed.、Cleanup: cursor close failed: ...、Connection: closed. 只写实际发生／确认的情况，不为格式补造状态。
- notes在标准完整traceback显示，单独str／print不自动显示；不解析自然语言作业务分支。若主异常属于本库，结构化后续错误另经error.error_info.additional_errors读取；标准／用户主异常没有这个接口。
- 无必要信息、不能附注或诊断构建失败时保持原主错，不增加全局旁路表或日志器。Python版本支持在D13落实，不为本题增加兼容层。
- 实施验收：原身份／原链／旧notes不变，每个边界只追加自己的必要块，次序准确、无虚构，附注失败不覆盖主错。


<a id="d11-q16"></a>
### D11-Q16 唯一主异常的选择

| 实际控制流程 | 最终主异常 | 后续处理 |
| --- | --- | --- |
| 仍在向外传播的业务／SQL异常，随后回滚／清理失败 | 原业务／SQL异常 | 后续独立失败按顺序附加 |
| BEGIN／进入准备失败，代码块未开始 | 首个必要启动／准备错误 | 后续收尾不覆盖，不虚构块已执行 |
| 代码块正常结束，COMMIT失败／未知 | 实际提交错误 | 后续回滚／清理不覆盖 |
| 无上述主错，仅资源清理失败 | 首个实际清理错误 | 其余独立清理失败附加 |
| 业务错误已被用户捕获、不再传播 | 当前流程新发生的实际错误 | 不复活旧业务错误；正常块出口走提交路径 |

- 优先级不按异常继承、code大小、来源或最后发生者决定。cause属于同一失败的原因，不重复计独立操作；成功／未知／未尝试是事实，不制造假异常条目。
- 本库不为多错误自动生成ExceptionGroup或统一包装；用户自己抛出的ExceptionGroup仍按原对象传播。后续错误不覆盖主类型、code、来源或原链。
- 实施验收：唯一主异常、原捕获关系、实际事件顺序、独立失败与原因区分、已确认事实保持。


<a id="d11-q17"></a>
### D11-Q17 统一ErrorInfo诊断接口

主入口、快照字段、原因／附加错误关系及展示由以下S01–S06共同定义；标准／用户原主异常的不同处理见Q15。
<a id="d11-q17-s01"></a>
#### D11-Q17-S01 诊断对象的职责与类型

- ErrorInfo是普通只读诊断快照，不继承Exception，不可raise，不增加异常树分支。保存约定字段与真实原因／堆栈，不承诺任意用户异常全部自定义属性或可重新抛出的次级原对象。
- 原生记录保存在Rust，Python出口按需生成。仅真实失败时采集必要诊断，不为成功调用逐值创建对象；诊断构建失败不能替换原主异常，不承诺低内存下无限完整保存。
- 归属沿D03：核心只持有原生错误与执行事实；Python异常类、Python链／堆栈快照及所需引用由Rust编写的绑定层采集和拥有，不把PyErr／Python对象引入纯Rust核心，也不为诊断新增跨模块中转框架。


<a id="d11-q17-s02"></a>
#### D11-Q17-S02 主入口与捕获时点

- 主入口为error.error_info，后续独立失败为error.error_info.additional_errors；三个快捷值message／code／is_server_error与主诊断共用权威数据，不维持可漂移副本。
- 主异常自身的Python堆栈、链和notes在当前诊断内容首次读取error_info时形成快照并缓存，包含读取前已形成的传播现场。没有本库新增诊断时，重复读取复用当前已生成对象；已返回快照永不因后续传播、原异常修改或新清理错误而变化。
- 本库在后续真实处理边界新增独立失败、必要notes或已确认的事务／清理事实后，解除主异常对旧诊断表示的当前缓存引用；下次读取按新的完整诊断内容生成并缓存新快照。旧对象若仍被用户持有继续有效，不原地追加其notes／additional_errors。没有必要的新事实不反复作废，不为用户任意属性变更设置监控或在成功路径维护通用版本系统。
- 次级失败发生时立即保存必要现场，不等读取主入口再采集。已有次级快照不因主入口被读取而重采；详细traceback文本首次读取该字段时格式化并缓存。
- 刷新复用已捕获的不可变现场，不重新采集已经离开的次级异常现场。同一次新快照仍遵守S05的真实共享／循环关系；不要求不同时间取得的新旧快照复用同一Python诊断节点，也不为复用修改旧快照。
- 手工构造、尚无实际库操作／Python堆栈的错误也可读取error_info，对应stage=None、traceback=None；未发生的现场不编造。主异常原生traceback及Python机制继续正常使用。

正确实例：业务except中保存saved=error.error_info后重新抛出原异常，transaction退出又发生ROLLBACK失败。最终读取current=error.error_info时，current包含实际回滚失败；saved仍为此前内容，主异常仍是原对象。此后没有新诊断，再读复用current，附加错误不重复计入。

error_info运行时docstring及.pyi须明确：

> Return an immutable diagnostic snapshot. Repeated reads reuse the cached snapshot while SQLAero has recorded no new diagnostic information. If a later handling stage records additional errors or relevant facts, the next read returns an updated snapshot. Previously returned snapshots remain unchanged. Reading this property sends no request to the server.


<a id="d11-q17-s03"></a>
#### D11-Q17-S03 十三项只读字段

| 字段 | 类型 | 定稿含义 |
| --- | --- | --- |
| stage | str \| None | 可靠的实际阶段字符串；关闭使用cursor.close／connection.close，rollback等按实际含义；无真实阶段为None，完整词表随后续场景落实 |
| exception_type | type[BaseException] \| None | 已有Python异常的实际类；从未映射为Python异常的纯Rust节点为None |
| native_type | str \| None | 可可靠确认的原生类型标识；仅诊断用途，未知为None，不作为稳定业务分类键 |
| message | str | 原节点可用消息的快照，不改变主异常args |
| code | int \| None | SQLAeroError节点的实际code／手工缺省值；标准／外部／纯Rust原因无本库编号时None |
| os_errno | int \| None | 本节点已有的真实系统错误码；不读取其他节点或全局last_os_error补造 |
| is_server_error | bool \| None | SQLAeroError节点的实际来源声明；外部／标准／纯Rust原因未有本库声明时None，不能冒充False |
| cause | ErrorInfo \| None | 实际明确原因／Rust下层原因的快照，缺失为None |
| context | ErrorInfo \| None | Python在处理另一个异常时形成的真实背景，不自动等同直接原因 |
| suppress_context | bool | 原异常的隐式context默认展示抑制标记，不删除已捕获关系 |
| traceback | str \| None | 有真实Python堆栈时，本节点及已捕获Python链的可读文本，按cause／context抑制规则显示并保留适用notes；按需格式化缓存，无真实Python堆栈为None |
| notes | tuple[str, ...] | 捕获时点的附注，保序，无则()，不随原异常后来修改漂移 |
| additional_errors | tuple[ErrorInfo, ...] | 后续独立操作失败的快照，按实际发生顺序，无则()；原因／背景不会自动加入 |

- 不在主异常或ErrorInfo增加sqlstate、operation、execution_state、completed_rows、transaction_outcome等字段；其必要内部事实按Q09–Q14处理。ErrorInfo.stage是str，不公开ErrorStage枚举或自由设置接口。
- 实施验收：十三项类型、只读、无值、节点来源／编号归属、主快捷值一致及抓取时点准确；不会为了读取属性通信或新增诊断采集。


<a id="d11-q17-s04"></a>
#### D11-Q17-S04 集合、读取与复用

- additional_errors为只读tuple[ErrorInfo, ...]，支持len、迭代、整数索引及tuple原生切片，越界IndexError；不增加名称查找或append／remove接口。
- 同一不可变快照内首次访问按需生成tuple和ErrorInfo，重复读取复用已生成对象；字段不可由用户改写。本库后来新增诊断时按S02生成新的主快照及必要表示，不能把新错误追加到旧tuple。已捕获的次级现场不重采，不为重复读取复制全部文本或通信，不新增专用格式化入口。
- item是诊断对象而不是异常实例；判断Python错误类别需在exception_type非None后使用issubclass，不用isinstance(item, OperationalError)。纯Rust节点可读取可靠native_type／os_errno。
- additional_errors只记录后续独立失败；原因或context即使指向某个失败，也不凭关系自动多计一次。标准／用户主异常不获得这个集合接口。


<a id="d11-q17-s05"></a>
#### D11-Q17-S05 原因、背景、共享／循环及原生诊断

- cause与context独立保存，二者可同时存在、相同或不同；同次捕获指向相同原因时复用节点。suppress_context保存原值。详细Python展示优先显式cause；无cause且未抑制时展示context；from None不删除实际已捕获context。
- 保留已捕获的真实共享和循环关系；沿当前展示路径再次遇到同一节点时停止展开并明确循环，不为去重将真实边置None。主节点出现在次级链中只保存必要节点诊断，不沿additional_errors复制整组记录；不保留原主／次级异常实例作为诊断快照条目。
- 不长期持有活动frame、局部变量、整份Connection／Cursor或大结果。内部拥有关系须能释放共享／循环诊断，不能形成Rust强引用自环；不引入节点ID、通用错误图或日志框架。
- 复用TracebackException／StackSummary等成熟快照／排版能力，capture_locals=False，实际不可变内容按本契约保存。标准实现可能因已见集合省略关系，不能直接把其内部布局当作完整共享／循环保留；capture_locals=False也不自动冻结可变notes。
- Rust节点通过真实source链保留原因，已有I/O错误的raw_os_error读取本节点编号，不从消息猜测；无法可靠确认动态原生类型时native_type=None。纯Rust节点不制造Python异常类、context、调用帧或额外Rust backtrace采集。
- 实施验收：线性链、相同原因共享、真实循环、context回指主错、cause／context同时相同／不同、from None、notes及Rust原因有／无系统编号均符合真实关系；展示可结束、缓存可复用、对象可释放、主错不变。


<a id="d11-q17-s06"></a>
#### D11-Q17-S06 str／print及repr

- str(info)／print(info)为单行摘要，顺序为类型标签、stage、code、is_server_error、message；消息换行／控制字符可见转义，原message不改。可空值显示None，不将未知来源写成False，不自动递归倾倒traceback、cause或其他独立失败。
- 格式示例：OperationalTimeoutError [stage=rollback, code=100101, is_server_error=False]: Timed out waiting for ROLLBACK response。100101仅说明格式，不是已分配本地编号。
- repr(info)为紧凑、带类型名／字段名和转义字符串的调试表示，例如ErrorInfo(stage='rollback', exception_type=errors.OperationalTimeoutError, code=100101, is_server_error=False, message='Timed out waiting for ROLLBACK response')；不输出内存地址、不递归展开整链，不承诺可执行构造或序列化。
- exception_type=None时，有可靠native_type用它作类型标签，未知则明确为原生错误；repr保留必要native_type／os_errno。无真实Python堆栈时traceback=None，不伪造。
- 实施验收：摘要／repr与字段一致、单行转义、非ASCII、空值及纯Rust节点不失真；打印不修改记录、不重采、不通信、不新增敏感内容。


<a id="d11-q18"></a>
### D11-Q18 普通Cursor／Connection上下文

普通Cursor上下文仅关闭本次Cursor，不隐式提交／回滚或关闭共享Connection；普通Connection上下文关闭该连接，不代替transaction的显式事务语义。

| 上下文与实际结果 | 向外结果 | 错误信息及职责 |
| --- | --- | --- |
| Cursor块正常结束，关闭成功 | 正常退出 | 关闭本次Cursor，Connection保持按实际状态可用；无隐式事务控制 |
| Cursor块正常结束，关闭失败 | 抛出关闭失败 | 没有更早仍在传播的错误，实际清理失败为主异常 |
| Cursor块业务／SQL异常，关闭成功 | 原异常继续传播 | 保持原身份、类型、args、原链及traceback |
| Cursor块业务／SQL异常，关闭也失败 | 原异常继续传播 | 关闭失败按真实cursor.close阶段保存；不覆盖原主错 |
| Connection块正常结束，关闭成功 | 正常退出 | 连接关闭，不为普通with额外COMMIT／ROLLBACK |
| Connection块正常结束，关闭失败 | 抛出关闭失败 | 实际connection.close失败为主异常；连接可用性按实际安全状态判断 |
| Connection块业务／SQL异常，关闭成功 | 原异常继续传播 | 保持原异常，Connection按已确认关闭结果处理 |
| Connection块业务／SQL异常，关闭也失败 | 原异常继续传播 | 保存实际connection.close附加失败及最终状态，不覆盖主错 |

- 库主错后续独立失败经error.error_info.additional_errors读取，标准／用户主错只附必要notes；原类型、args、traceback、原因链保持。块内已被捕获且不再传播的旧错误不复活，后来的实际错误按Q16选择。
- 成功进入前发生失败由进入过程自行清理，不等待不会被调用的__exit__。准确close状态及截止见D11-Q24、Q27–Q31。
- 实施验收：表内八类出口、普通上下文与transaction职责、唯一主错及真实状态一致。


<a id="d11-q19"></a>
### D11-Q19 transaction进入失败

transaction成功开启后才进入用户块；进入失败由进入过程自行收尾。

| 真实情形 | 向外错误 | 请求、结果与收尾 |
| --- | --- | --- |
| 已有活动事务／transaction作用域，或连接已关闭等本地条件不满足 | InterfaceError；冲突忙状态为InterfaceBusyError | 本地拒绝，不发送新的BEGIN，不执行代码块，不改变既有事务；使用已确认的自有码与来源False |
| 本地参数／准备失败，能确认BEGIN尚未发送 | 按原分类保留TypeError／ValueError、真实MemoryError或相应库异常 | 不执行代码块、不虚构事务已开启；仅清理本次已取得资源，清理错误不覆盖准备错误 |
| BEGIN收到完整有效的服务端ERR | 既定MySQL码表／回退映射对应的异常 | 保留原MySQL编号、消息及来源True；不执行代码块。按可靠响应及实际会话状态处理，不能因一份完整ERR就一概禁用连接 |
| BEGIN已进入发送且无法排除已执行，随后断线／超时，未获得完整确认 | OperationalError；本库截止到期为OperationalTimeoutError | 不执行代码块，说明事务开启结果未知；不能声称未开启或已回滚，不自动重发BEGIN或重连。协议／状态不能安全确认时禁用并释放传输，不盲发ROLLBACK |
| BEGIN已确认成功，但进入前后续本地准备失败（若实际发生） | 保留该准备失败的原异常及既定类别 | 不执行代码块。连接仍安全可通信时按已有规则尝试ROLLBACK，记录实际成功／失败／未知，再清理本次资源；不可安全发送时直接禁用并关闭。后续回滚／关闭错误不得覆盖准备主错 |

- 后续独立错误按既定结构／notes保留；未创建Cursor不造关闭错误，回滚确认等成功事实不造异常条目。本地准备顺序由实现按既有安全、直接原则安排，不增加接口审批或监控。
- 正确实例：已有活动事务时新BEGIN与块内SQL都未发送；BEGIN已发出而响应丢失时块内SQL未执行，但BEGIN结果未知，两者不能混称全过程未发送。
- 实施验收：本地拒绝、未发送、有效ERR、开启未知及确认后准备失败分别准确，原主错和旧事务不被错误覆盖。


<a id="d11-q20"></a>
### D11-Q20 正常块退出的COMMIT与后续失败

代码块正常结束只决定进入提交路径，不代表提交已确认；内部事务命令不覆盖最后一次用户SQL的Cursor结果。

| 实际证据与收尾 | 对外主异常／结果 | 实际事务与连接处理 |
| --- | --- | --- |
| COMMIT已确认成功，Cursor清理成功 | 正常退出 | 本次提交已确认，关闭本次Cursor，保留健康Connection |
| COMMIT已确认成功，但Cursor清理失败 | 清理失败成为主异常 | 必须说明提交已确认，不能改称提交失败／未知，不因清理错误重发COMMIT或ROLLBACK；连接可用性按实际影响判断 |
| COMMIT明确失败且确认没有完成提交，安全ROLLBACK又确认成功 | 原COMMIT异常 | 说明提交失败、后续回滚已确认；关闭Cursor，最终协议／会话仍健康时保留Connection，不将transaction改为成功 |
| COMMIT明确失败，随后ROLLBACK失败／未知或不能安全发送 | 原COMMIT异常 | 实际回滚失败为附加错误，未尝试／结果未知作为事实说明；禁用并关闭不安全Connection，清理Cursor，后续错误不覆盖提交错误 |
| COMMIT可能已生效但没有可信完整响应 | 原提交阶段运行异常；本库截止到期为OperationalTimeoutError | 明确提交结果未知，禁用并释放连接、清理Cursor；不重发COMMIT，不重放业务块，不以另一次ROLLBACK证明原提交没生效 |
| 能确认COMMIT根本尚未发送就发生本地错误 | 保留该实际错误及既定类别 | 说明本次COMMIT未发送，不伪称提交结果未知；仅在原时间／安全边界内有条件回滚，否则禁用并关闭，收尾失败不覆盖主错 |

- 服务端ERR保留原code／消息／True及实际映射；本地通信／协议失败与本库截止分别按Q04处理。COMMIT为首个失败的必要控制动作时保留它为主错，后续独立ROLLBACK／关闭失败按顺序附加。
- 正确实例：COMMIT可能已生效而响应丢失，只报告未知，不重做INSERT；COMMIT已确认而Cursor关闭失败，则报清理错误并保留已提交事实。
- 确认只涉及当前实际事务，不把块内手动提交、DDL、非事务副作用包装成整块原子性。实施核对表内六类路径、主错、真实事实和安全收尾。


<a id="d11-q21"></a>
### D11-Q21 业务／SQL异常后的ROLLBACK

仍向外传播的业务／SQL异常始终为主错；仅在协议、安全与既定时间边界允许时尝试结束当前事务。

| 真实回滚／清理结果 | 最终向外主异常 | 事实、附加错误及连接处理 |
| --- | --- | --- |
| ROLLBACK已确认，Cursor关闭成功 | 原业务／SQL异常 | 补充本次回滚已确认，关闭本次Cursor；保留最终健康Connection，不将业务失败改成成功 |
| ROLLBACK已确认，Cursor关闭失败 | 原业务／SQL异常 | 回滚成功事实不变，cursor.close失败另行保存；本地清理错误不无依据断开健康会话，连接按实际影响判断 |
| ROLLBACK收到明确失败 | 原业务／SQL异常 | 保存真实回滚错误的类型、code／来源及诊断；不得声称回滚完成，禁用并关闭不安全连接，清理Cursor |
| ROLLBACK可能已执行，但断线／超时、没有完整确认 | 原业务／SQL异常 | 说明回滚结果未知，保存实际运行失败；禁用并关闭连接、清理Cursor，不重发回滚或声称关闭等于取得回滚确认 |
| 连接已失效／协议不安全，或既定时间边界不允许安全发送，未尝试ROLLBACK | 原业务／SQL异常 | 明确回滚未尝试及实际原因，禁用并关闭失效／不安全连接；没有真实回滚失败就不造一个失败条目，已有真实错误按实际保留 |

- 真实ROLLBACK／Cursor／Connection独立失败按发生顺序进入库主错error_info.additional_errors；标准／用户主错保持原对象及原链，只加必要notes。网络cause不重复计成第二个独立操作。
- 回滚只确认当前可撤销范围，不撤销先前手动提交、DDL隐式提交、非事务表或外部副作用；未尝试、未知、已确认分别表达。关闭连接不等于取得回滚确认。
- 业务错误已被用户捕获且不再传播时，出口走Q20，不复活旧错。实施核对表内五类路径及原类型／code／来源／状态不被覆盖。


<a id="d11-q22"></a>
### D11-Q22 事务已确认结束后的清理失败

| 实际情形 | 最终向外结果 | 诊断与收尾 |
| --- | --- | --- |
| COMMIT已确认且全部必要清理成功 | 正常退出 | 关闭本次Cursor并保留健康Connection |
| COMMIT已确认、没有更早主错，但清理失败 | 首个实际清理错误为主异常 | 明确提交已确认；其余实际清理失败按顺序附加，不重发COMMIT／ROLLBACK |
| ROLLBACK已确认、已有业务／SQL或提交主错，清理又失败 | 原主异常继续传播 | 保留已确认回滚事实；清理失败按cursor.close／connection.close分别记录，不覆盖原主错 |
| 同次收尾发生多个独立清理失败 | 有更早主错则保留它，否则以首个清理错误为主 | 后续失败依真实发生顺序保存，保留各自原因；不改成ExceptionGroup或只留下最后一个错误 |

- 清理失败的本次Cursor禁止继续使用，继续释放确有必要且仍可释放的资源；已尝试不冒称已全部释放。已独立交付的Python行值／Columns快照保持自身拥有关系。
- 本地Cursor释放错误不无依据断开健康共享会话；传输／协议或必要会话安全无法确认则禁用并释放连接。原本要求关闭Connection时，关闭失败不使其恢复可复用；准确closed及关闭访问矩阵续Q26–Q30。
- 后续错误结构与notes沿Q15–Q17，成功提交／回滚和释放状态只是事实，不新增事务状态属性。实施核对确认事实、多个清理失败顺序、主错不变和资源有效性。

**错误设计的实施来源与共同验收边界**

- [Python异常、原生链及类型规则](https://docs.python.org/3.13/library/exceptions.html)、[PEP 678附注](https://peps.python.org/pep-0678/)、[traceback快照](https://docs.python.org/3.13/library/traceback.html#traceback.TracebackException)、[IntEnum](https://docs.python.org/3.13/library/enum.html#enum.IntEnum)。本库只读args和精确来源等是本库契约，不冒称PEP强制。
- [MySQL ERR结构](https://dev.mysql.com/doc/dev/mysql-server/latest/page_protocol_basic_err_packet.html)、[8.4错误参考](https://dev.mysql.com/doc/mysql-errors/8.4/en/server-error-reference.html)、[9.7错误参考](https://dev.mysql.com/doc/mysql-errors/9.7/en/server-error-reference.html)、[Connector/Python分类参考](https://dev.mysql.com/doc/connector-python/en/connector-python-api-errors.html)。实际冻结目标集合、逐码语义修正和版本证据见完整审计第9节及本轮修复计划，不以生成一致性代替语义验收。
- [Rust Error::source](https://doc.rust-lang.org/std/error/trait.Error.html#method.source)、[I/O raw_os_error](https://doc.rust-lang.org/std/io/struct.Error.html#method.raw_os_error)、[CPython traceback实现](https://github.com/python/cpython/blob/3.13/Lib/traceback.py)仅提供可复用机制，不能代替本库关系保留、身份、所有权及输出契约的核对。
- 后续在获准实施内复用现有测试验证表内真实分类、构造／展示、13项诊断、多阶段错误和资源边界；Rust、英文运行时docstring、.pyi及实际输出一致。只补对应证据，不因文档整理启动实现、构建、数据库探测、性能采集或新测试框架。


<a id="d11-q23"></a>
### D11-Q23 超时配置

<a id="d11-q23-s01"></a>
<a id="d11-q23-s02"></a>
<a id="d11-q23-s03"></a>
<a id="d11-q23-s04"></a>
<a id="d11-q23-s05"></a>
<a id="d11-q23-s06"></a>

八项均为Connection配置，普通数值为正int整秒，拒绝bool／float／字符串／0／负数；类型错误TypeError、非法数值ValueError，配置创建／赋值边界一次校验。客户端时长无自定业务天数上限，但必须安全表示Duration／截止，不截断为无限；服务端只做共同基本输入／安全读取，不维护逐平台上限，实际MySQL可接受、调整警告或拒绝，缓存实际确认值。

| 所属 | 配置 | 建连默认 | None | 运行期入口 |
| --- | --- | --- | --- | --- |
| Client | connect_timeout | 10 | 不设本项总限时 | 创建后只读 |
| Client | read_timeout | None | 不设连续无读取进展等待限制 | 属性赋值 |
| Client | write_timeout | None | 不设连续无写入进展等待限制 | 属性赋值 |
| Client | operation_timeout | None | 不设本次完整命令总限时 | 属性赋值 |
| Server SESSION | net_read_timeout | None | 建连不覆盖，仍读取实际值 | 只读属性＋set_net_read_timeout |
| Server SESSION | net_write_timeout | None | 同上 | 只读属性＋set_net_write_timeout |
| Server SESSION | wait_timeout | None | 同上 | 只读属性＋set_wait_timeout |
| Server SESSION | innodb_lock_wait_timeout | None | 同上 | 只读属性＋set_innodb_lock_wait_timeout |

服务端set方法必须正int，None TypeError；成功None，可靠同值完成生命周期／执行权检查后可省请求，未知不凭历史值省。初始四值无论是否覆盖都须确认，尽量合并UTC等SET／必要读取；运行中专用SET或可追踪用户SQL共用D10权威响应更新，普通SELECT不自动返回全变量，不能把请求值当实际值。缓存无自动过期，必要未知按既有D10规则，关闭后见Q30，不增加独立监控／恢复API。

客户端三项运行期只在Connection，无Cursor或单次execute覆盖；新操作取当时配置，已开始不受中途赋值影响。服务端network方向与客户端相反：net_read等客户端上传，net_write向客户端写；wait_timeout是会话空闲，innodb_lock_wait_timeout是行锁而非元数据锁。八值不一律取最小，各按适用阶段，先发生者亦不证明SQL取消／事务回滚。无max_execution_time／lock_wait_timeout／interactive_timeout专用入口；客户端connect_timeout不改服务器GLOBAL同名变量。

本地运行期配置用属性赋值，远端改变用显式set方法，均需英文运行时docstring及.pyi逐项说明Client-side／MySQL server-side、whole seconds、默认／None／错误、生效时机、网络副作用／可靠缓存及关闭后行为；不能仅类级注释。精确计时归Q24。

各入口英文说明分别落实实际用途，核心语义如下；connect参数说明不能原样附带不适用的“运行期属性赋值”，并须按Q30补齐关闭后行为及Raises。

| 配置 | 英文首句 |
| --- | --- |
| connect_timeout | Client-side connection-establishment timeout, in whole seconds. |
| read_timeout | Maximum time, in whole seconds, that a client-side network read may wait without progress. |
| write_timeout | Maximum time, in whole seconds, that a client-side network write may wait without progress. |
| operation_timeout | Client-side total timeout for one operation, in whole seconds, shared by all batches of that operation. |
| net_read_timeout | MySQL server-side session timeout, in whole seconds, for waiting for more data from this client. |
| net_write_timeout | MySQL server-side session timeout, in whole seconds, for writing data to this client. |
| wait_timeout | MySQL server-side session idle timeout, in whole seconds. |
| innodb_lock_wait_timeout | MySQL server-side session timeout, in whole seconds, for waiting for an InnoDB row lock. |

read_timeout运行期属性：

> Maximum time, in whole seconds, that a client-side network read may wait without progress. This includes waiting for the first server response. Read progress allows a new wait interval; an interrupted wait without progress does not restart that interval. This limit does not cap the total time required to receive a response. The applicable connection or operation deadline remains in force and may expire sooner. None disables this read-wait limit; the default is None. Assigning this property updates local configuration for subsequent operations and sends no request to the server. Accepts a positive integer or None; bool is not accepted.

write_timeout运行期属性：

> Maximum time, in whole seconds, that a client-side network write may wait without progress. Write progress allows a new wait interval; an interrupted wait without progress does not restart that interval. This limit does not cap the total time required to send a request. The applicable connection or operation deadline remains in force and may expire sooner. None disables this write-wait limit; the default is None. Assigning this property updates local configuration for subsequent operations and sends no request to the server. Accepts a positive integer or None; bool is not accepted.

operation_timeout运行期属性：

> Maximum total duration, in whole seconds, of one command operation. For execute(), the deadline starts before SQL binding and escaping and covers preparation, required internal state confirmation, all request batches, response reception, and completion of result and session-state handling. Read or write progress does not restart this deadline. This setting does not time local fetching or conversion of an already buffered result, or the user code inside a transaction block. None disables this limit; the default is None. Assigning this property updates local configuration for subsequent operations and sends no request to the server. Once the deadline expires, the operation is not given an additional network cleanup period. Necessary local cleanup still runs. Expiry does not imply server-side cancellation or confirmed rollback.

connect_timeout也须明确总截止耗尽后不另加网络收尾宽限，必要本地释放仍执行；及时返回能力只按实际验证范围说明。

<a id="d11-q24"></a>
### D11-Q24 超时如何覆盖阶段、整次批量、内部确认及清理？

<a id="d11-q24-s01"></a>
<a id="d11-q24-s02"></a>
<a id="d11-q24-s03"></a>
<a id="d11-q24-s04"></a>

| 调用／边界 | 单调总截止与适用限制 |
| --- | --- |
| connect | 基本配置检查后、实际准备／DNS前固定connect_timeout，覆盖DNS、地址尝试、TCP／Unix、TLS／认证、初始化及必要初值确认至Ready；不再获得operation_timeout完整预算 |
| execute／executemany | 基本入口检查且取得执行权后、绑定／escape前固定operation_timeout，覆盖必要读取／模板／状态确认、所有块收发、结果／会话处理及返回准备 |
| begin／commit／rollback／ping／set_* | 每次独立命令按Connection当时配置，必要内部确认沿该命令原截止 |
| 正常独立Connection.close | Q27的write_timeout及operation_timeout |
| 已buffered的本地fetch／行迭代 | 不另起上述网络命令超时，也不延续旧execute截止 |
| transaction整个用户正文 | 不设整块operation_timeout，其中各命令各自计时 |

配置快照只建立一次，换阶段／地址／块／网络进展不刷新总截止。read_timeout／write_timeout分别限制一次连续无实际读取／写入进展等待，首个响应等待也属于读；有字节进展后可开启新等待区间，无进展的中断重等不重置。不是整份响应／请求传输总时限，每次实际等待同时受I/O额度和当前总截止余额较早者约束；本地已有缓冲处理仍受总限时但不算独立网络等待。

例read_timeout=5、无operation_timeout，服务器每3秒给数据、12秒完成可接收；operation_timeout=10则进展也不延长至12秒。总5秒内本地2秒＋网络4秒不算按时；connect10秒的DNS用3秒后只余7秒。DNS计入不等于系统阻塞调用可即时打断，成熟接口的实际返回能力由D13／D12验证并如实文档，不自建常驻DNS框架。

到总截止无额外网络收尾宽限，不等原响应、补救SQL或换名重开预算；必要本地释放／错误构造仍耗时，不承诺瞬时抢占。未发或已完整同步且可靠安全时保留连接；不同步则禁用释放，未知不改已取消／回滚。协议安全时上下文按自身职责发起的独立事务退出命令仍有自身命令截止，但不准重放原业务／未知COMMIT。ping约定探活超时仍False；有效服务端ERR不改成本地到期。

<a id="d11-q25"></a>
### D11-Q25 KeyboardInterrupt等中断怎样响应并安全收尾？

<a id="d11-q25-s01"></a>
<a id="d11-q25-s02"></a>

在绑定安全边界、长原生处理的有界批次及可返回的网络等待提供Python待决信号检查机会，不能只等整SQL结束；共享纯Rust核心不依赖Python信号。不得覆盖用户全局处理器、逐字段回调／读钟或把释放GIL称已实现及时中断；具体成熟等待／检查间隔按D13及D12确认。

保留KeyboardInterrupt及用户处理器实际异常；处理器正常返回不造中断，遵守主解释器主线程限制，不承诺Ctrl+C可强停任意线程。识别中断后不为保连接继续等响应、额外取消／确认或开恢复窗；未发／已同步可安全保留，发送接收未同步则禁用及时释放，不把本地断开称服务器已取消。

纯本地fetch清未交付对象、保调用起点和所需行；已交付值、既有确认前缀及真实未知保持。完成必要状态及本地收尾后只释放本次执行权，不遗留busy、不清别的操作保护；失效不因释放busy恢复。

<a id="d11-q26"></a>
### D11-Q26 请求／结果／聚合内存超限及分配失败怎样处理？

<a id="d11-q26-s01"></a>
<a id="d11-q26-s02"></a>

运行期主动触发四限额统一OperationalError、本地固定code、is_server_error=False；message说明哪项、有效上限及可靠实际／所需大小，未完整取得不为诊断继续读或把下界冒充最终总量。与配置TypeError／ValueError、实际服务端ERR和真实可传播MemoryError分开，不加新异常类。

发送前触限／分配失败且协议健康不发当前块，保连接及旧结果边界；接收未同步触max_received_packet／结果或聚合限额，不继续排空，清本次部分结果、禁用释放传输；已同步的本地构造失败不无故断连接。部分结果不可fetch／伪装成功，不淘汰其他Cursor／已交付对象，真实释放才返还额度。fetch内存失败保原MemoryError及调用起点；不承诺任意进程OOM可恢复，也不把原生限额称Python树／RSS上限。按Q25完成必要状态后释放本次保护。

<a id="d11-q27"></a>
### D11-Q27 Connection.close在空闲、事务内及已失效时怎样结束？

<a id="d11-q27-s01"></a>
<a id="d11-q27-s02"></a>
<a id="d11-q27-s03"></a>

安全同步且无服务器命令时，正常独立Connection.close先尝试COM_QUIT并释放本地传输，不等业务／事务响应、不另COMMIT／ROLLBACK／查询。写入失败／超时也继续可行本地释放，并按主次规则报告；不安全／已失效或已到期中断收尾直接本地释放，不盲发通知。

复用write_timeout与operation_timeout，基本检查、取得执行权后准备退出通知前固定本次截止，发送／flush进展不重置；read_timeout不适用。两项None时无额外库级关闭截止，可能长等，不设close_timeout／固定小宽限，也不让异常业务close重开恢复预算。

closed从Q30的不可逆本地关闭阶段起为True，失败不复活；不证明所有资源或远端事务已结束。第一次收尾完成后再次close无动作None，不重试上次清理。活动事务本身不改变close职责；提前close后transaction无法再控制原会话，按真实主错／InterfaceError，不伪装提交成功。原未确认提交／回滚不因close变确定。

close英文说明保留以下关键边界：

> Sending COM_QUIT uses the connection's write_timeout and operation_timeout. No separate close timeout is imposed. If both settings are None, sending the quit notification has no library-imposed deadline. The read timeout does not apply to this send. Local cleanup still runs after a send failure or timeout. Cleanup of an expired or interrupted command does not receive a new network deadline through close().

<a id="d11-q28"></a>
### D11-Q28 Cursor.close怎样释放结果、缓存及自身状态？

Cursor.close仅本地释放自己不需的原生行、临时Python输出及可释放拥有引用，不发服务器游标命令／事务控制、不关健康共享Connection／其他Cursor。保留当前可信列元信息、六项计数及本地配置供Q30只读查看，不为列快照固定整份行。

正常None／幂等，清理失败后本Cursor禁用，继续可行释放，主次规则不变。外部行值及列快照独立有效，只有实际释放容量才返额度，无逐字段回收／额外登记框架。

<a id="d11-q29"></a>
### D11-Q29 操作正在执行时调用close，怎样处理？

<a id="d11-q29-s01"></a>
<a id="d11-q29-s02"></a>

| 真实重叠 | 处理 |
| --- | --- |
| Connection.close与同连接服务器命令 | 新close立即InterfaceBusyError，不动原流／状态，不等、不取消 |
| Cursor.close与自身execute／fetch等冲突 | 同上，不提前清结果／closed |
| 空闲B.close与另一Cursor A网络命令 | 允许独立本地关闭B，不争服务器命令执行权 |
| Connection.close与已开始、已取得结果拥有引用的纯本地fetch | 无服务器命令时允许关闭，fetch凭自身存储及保护完成／按原失败位置收尾 |
| 同对象两close真实重叠 | 首次仍持关闭保护时忙；首次完成后才幂等None |

安全同步与入口先后必须明确，不靠GIL代替Rust所有权；不增加关闭队列／逐行连接状态轮询或整份结果复制。忙拒绝不使原开放对象closed=True，不取消原操作。

<a id="d11-q30"></a>
### D11-Q30 关闭／失效后，哪些方法和属性仍可访问？

<a id="d11-q30-s01"></a>
<a id="d11-q30-s02"></a>
<a id="d11-q30-s03"></a>
<a id="d11-q30-s04"></a>
<a id="d11-q30-s05"></a>
<a id="d11-q30-s06"></a>
<a id="d11-q30-s07"></a>
<a id="d11-q30-s08"></a>
<a id="d11-q30-s09"></a>
<a id="d11-q30-s10"></a>

关闭／永久停用后，已有且仍可靠的公开本地信息统一允许读，无网络、无历史恢复、无需提前物化全部Python表示；关闭过程中也可凭必要短暂同步安全读，不等网络完成，不承诺多属性读取为跨字段原子快照。

| 对象／状态 | 允许／拒绝的准确边界 |
| --- | --- |
| Connection停用，已有Cursor自身开放可用并持完整可信结果 | 可按原位置新发起fetch／迭代，不联网／重连；无结果／半份失败结果仍不可读 |
| Cursor自身关闭／永久禁用 | 不再execute／fetch；当前有效列元信息、执行状态、本地配置保留 |
| 当前列元信息 | description、Columns及names／keys、29项ColumnInfo、索引／slice按原快照；无行结果None／空Columns，合法零行仍有列，未生成表示可关闭后首次生成 |
| 当前六计数 | rowcount／row_count／affected_rows、lastrowid／last_row_id、warning_count保原已知／未知，不清零、不恢复旧操作、不把close当提交 |
| Connection本地配置 | 4超时、4资源限额、7解码默认可读，仍为本地配置 |
| Connection建连身份／TLS | server_version／connection_id／ssl_mode／tls_version保本次连接事实，不证明存活 |
| Connection SESSION | autocommit及4服务端超时仅最后仍可靠确认缓存可读；已未知InterfaceError，不用None／0／旧值替代，不补查询 |
| Cursor本地配置 | 7解码bool及arraysize可读，不能由当前配置推定旧结果采用它 |
| 外部已取得Python值／列对象 | 自身拥有关系持续有效，不因父对象close清零 |
| 停用Connection.cursor()／新命令／远端设置 | InterfaceError，不创建／发送／重连；同值SET也不绕开放检查 |
| 已关闭ping／重复close | ping约定False；首次关闭完成后重复close为None |

18个本地可写入口（Connection的3客户端超时＋7解码，Cursor的7解码＋arraysize），在目标对象自身关闭／禁用后合法赋值也InterfaceError，保持原值，错误明确对象／属性及closed／retired原因。父Connection停用不等于Cursor关闭：可用Cursor仍可改arraysize等本地配置，但旧结果解码快照不变。

close通过冲突检查、取得保护并正式进入不可逆关闭阶段即自身closed=True，通知／释放可尚未完成；真正重叠close仍忙，不能见True就早返幂等成功。失败不复活，无公开closing／额外状态镜像。原不可靠缓存不因关闭恢复可靠。

例三行先取(1,)，关conn后开放cur.fetchall可得((2,),(3,))；关cur后fetch拒绝，但当前列和计数可读。cur关闭后改arraysize说明“Cannot modify Cursor.arraysize because this cursor is closed. Its saved value remains readable.”，不只含糊invalid state。

各属性英文docstring／.pyi分别说明可靠本地读取、原类型／None／未知、关闭中读取与对象归属；不能把这一规则扩为所有connect字段自动公开或网络状态实时保证。下列核心英文说明分别用于closed和本地fetch：

> True means this object has been permanently retired locally. It becomes True when close() enters its irreversible closing phase, before cleanup necessarily finishes. It does not confirm that all resources have been released or that a server-side transaction has ended.

> A complete buffered result can still be fetched after its connection has been closed or retired, provided this cursor remains open and usable. Fetching reads the cursor's local result; it does not reconnect or execute SQL again.

<a id="d11-q31"></a>
### D11-Q31 Python回收、Rust Drop及自动清理怎样配合？

<a id="d11-q31-s01"></a>
<a id="d11-q31-s02"></a>
<a id="d11-q31-s03"></a>
<a id="d11-q31-s04"></a>

自动回收只按真实拥有关系释放本地传输／内存，不发COM_QUIT／COMMIT／ROLLBACK、不等网络、不重连。显式close保持Q27，删除一个Python变量不代表最后原生拥有者已释放；Cursor／操作仍需资源就保活，不制造强引用环。元信息只保必要快照，容量实际释放才归还。

已有真实可报告回收错误且安全Python绑定上下文可用时，先做可行本地释放，再在不持关键清理锁的位置尽力走标准unraisable机制；不是向无关业务抛异常，不替换正在传播主因。核心／Drop不为诊断主动进Python，无安全上下文／解释器退出则本地释放优先，不建报告队列、线程或退出钩子，不承诺强制进程终止仍能析构。正常可失败路径用Result而非panic／unwrap，不能捏造底层未提供的释放结果。

<a id="d11-q32"></a>
### D11-Q32 Rust原生错误怎样高效映射为Python异常？

Rust失败处保存准确分类、原code／来源、真实source和必要执行事实，先做状态／安全收尾，再由绑定出口构造Python主异常；核心不贯穿PyErr，成功字段循环不建错误／堆栈／ErrorInfo。标准／用户原异常在边界保留，不解析message决定分类。

ErrorInfo和主快捷值复用权威数据，原生原因无凭据就不造Python类／帧／backtrace；次级现场发生时捕获，主快照按Q17-S02按需生成／在新增真实诊断后刷新，详细traceback在对应快照首次访问时格式化。读取error_info自身失败可报真实MemoryError，但不替换原主异常对象；主Python异常尚不能创建时只传播真实可用标准错误，不伪造已建主错。无异常预分配池、旁路表、整份结果复制或网络诊断；未知／确认事实不因桥接失败重置。

<a id="d11-q33"></a>
### D11-Q33 独立retry由谁选择，重放的单位是什么？

<a id="d11-q33-s01"></a>
<a id="d11-q33-s02"></a>
<a id="d11-q33-s03"></a>
<a id="d11-q33-s04"></a>
<a id="d11-q33-s05"></a>

独立retry是用户外层策略，不嵌入execute或transaction，不自动重连／回放SQL。装饰器重调整个函数，for＋with重做显式代码块；用户负责可重放输入、每次连接／事务及外部副作用。仅类型／code命中不证明已提交／未知操作安全，库不分析任意函数、解析错误文字或建全历史证明安全。

只匹配当前传播主异常，不扫描cause／context／additional_errors，不为匹配物化ErrorInfo。至少一条显式规则，无默认“可重试”清单；类型／code和次数／等待见Q34／Q35。D13-Q15确认的独立retry已随原首版交付；当前修复仅保护既定匹配、次数／等待和类型契约，实际状态见本轮审计修复计划。

优先少缩进的标准写法：
~~~python
from collections.abc import Callable

def process(open_connection: Callable[[], Connection], rule: RetryRule) -> None:
    for attempt in Retry(rule):
        with attempt, open_connection() as conn, conn.transaction() as cur:
            cur.execute("UPDATE items SET processed=%s WHERE id=%s", (True, 7))
~~~
退出先事务、再连接、最后attempt匹配；普通单独with不能跳回代码块首，无第三套融合入口或连接提供器。失败连接的替代由用户本次业务创建，不恢复旧事务。

<a id="d11-q34"></a>
### D11-Q34 独立retry模块的接口、次数语义及连接责任是什么？

<a id="d11-q34-s01"></a>
<a id="d11-q34-s02"></a>
<a id="d11-q34-s03"></a>
<a id="d11-q34-s04"></a>
<a id="d11-q34-s05"></a>
<a id="d11-q34-s06"></a>
<a id="d11-q34-s07"></a>
<a id="d11-q34-s08"></a>
<a id="d11-q34-s09"></a>
<a id="d11-q34-s10"></a>
<a id="d11-q34-s11"></a>
<a id="d11-q34-s12"></a>
<a id="d11-q34-s13"></a>
<a id="d11-q34-s14"></a>
<a id="d11-q34-s15"></a>

公共名retry（装饰器）、Retry（可复用只读配置）、RetryRule（只读条件）、RetryAttempt（Retry产出的上下文，无公共构造）。两入口以*rules接收至少一条规则，集合用*matching_rules展开，控制参数keyword-only。

每条规则的error_types可单个Exception子类或其tuple／list，继承匹配；error_codes可int／IntEnum单值或tuple／list，排除bool、归一普通int。不要求编号登记／范围／类别语义配对。code条件仅对SQLAeroError实例读取其实际code；标准／用户原异常即使有同名code属性也不纳入该条件，不取OSError.errno或解析消息、不新增标准异常字段。仅类型规则仍可匹配已批准的普通Exception及其子类。

None是不提供该条件，显式空集合即使另一条件有效仍ValueError；两条件皆无也ValueError，坏元素TypeError并定位。创建一次归一，后改输入list不改变规则。

一条规则：所列类型任一命中AND所列code任一命中；只提供一条件仅看该条件。多条规则OR，不按元素位置配对，命中多条也只一次匹配。例规则1 OperationalError且codes=(1213,)，规则2仅IntegrityError，则后者任意code可匹配，不被规则1集合限制。只匹配普通Exception范围，控制流中断不被重试。

max_attempts默认3，含首次；内置int 1至2**64−1或None不限，0／负／越界ValueError，bool／float／其他类型TypeError。换连接不重置次数；成功／不匹配／用户中断按契约结束，未用次数不强跑。规则只保存条件，Retry每次遍历及装饰器每次调用各有独立状态，不能共享计数／退避进度。

<a id="d11-q35"></a>
### D11-Q35 retry等待、时间职责、结束异常及多次诊断怎样确定？

<a id="d11-q35-s01"></a>
<a id="d11-q35-s02-a"></a>
<a id="d11-q35-s02-b"></a>
<a id="d11-q35-s02-c1"></a>
<a id="d11-q35-s02-c2"></a>
<a id="d11-q35-s02-d"></a>
<a id="d11-q35-s03"></a>
<a id="d11-q35-s04"></a>
<a id="d11-q35-s05"></a>
<a id="d11-q35-s06"></a>
<a id="d11-q35-s07-a"></a>
<a id="d11-q35-s07-b"></a>
<a id="d11-q35-s07-c"></a>
<a id="d11-q35-s07-d"></a>

两入口共用以下配置，创建时一次校验：

| 参数 | 默认／类型 | 边界 |
| --- | --- | --- |
| max_attempts | int或None＝3 | Q34包含首次，None不限 |
| wait_interval | int或float＝1.0秒 | 有限非负，允许小数和0 |
| wait_multiplier | int或float＝1.0 | 有限且≥1；1固定，大于1指数 |
| max_wait_interval | int或float＝10.0秒 | 有限非负，可小数／0，必须有上限，不接受None |
| wait_jitter | bool＝False | 仅内置bool |

数值只接内置int／float且排除bool；错误类型TypeError，负值／NaN／Inf／不可安全表示ValueError。只在可继续失败间等待，首次／成功／耗尽后不等；0跳主动等待，无隐藏最小sleep。每次基准先按固定／指数安全推进并限幅，包括首次／固定模式，再可在[0,b]均匀随机，下一基准不拿随机结果继续乘；上限比初始小也限幅而不拒绝。例1秒、倍率2、上限10→1,2,4,8,10,10；0始终0。计划上限不保证实际调度准时。

不提供max_duration／retry总截止；Connection只限制其中各数据库命令，不强制任意函数／attempt／整个事务正文时间。无限次数不带隐含总时限。最后失败直接抛最后同一原主异常，保其类型／code／traceback／原诊断，不包装“耗尽”、不追加重试notes、不积累跨attempt历史／原因链／additional_errors；成功返回原值，未匹配即传播。

Retry只读rules、max_attempts、wait_interval、wait_multiplier、max_wait_interval、wait_jitter，分别为tuple规则、int或None、三个int或float及bool；RetryRule只读error_types／error_codes为归一tuple或None。RetryAttempt.__enter__返回自身，__exit__仅符合继续条件且次数尚可时抑制，成功使外循环结束，不匹配／耗尽／控制流中断保原异常。

完整设计签名如下；ErrorTypesInput／ErrorCodesInput的具体类型组合如下定义，公开路径按D13-Q05-S02为sqlaero.typing；D13-Q15已确认两者随首版独立retry模块提供：
~~~python
from __future__ import annotations
from collections.abc import Callable, Iterator
from types import TracebackType
from typing import ParamSpec, TypeAlias, TypeVar

ErrorTypesInput: TypeAlias = (
    type[Exception] | tuple[type[Exception], ...] | list[type[Exception]]
)
ErrorCodesInput: TypeAlias = int | tuple[int, ...] | list[int]
P = ParamSpec("P")
R = TypeVar("R")

class RetryRule:
    def __init__(
        self, *, error_types: ErrorTypesInput | None = None,
        error_codes: ErrorCodesInput | None = None,
    ) -> None: ...

class RetryAttempt:
    # Instances are produced by Retry; no public constructor is provided.
    def __enter__(self) -> RetryAttempt: ...
    def __exit__(
        self, exc_type: type[BaseException] | None,
        exc: BaseException | None, traceback: TracebackType | None,
    ) -> bool: ...

class Retry:
    def __init__(
        self, *rules: RetryRule, max_attempts: int | None = 3,
        wait_interval: int | float = 1.0, wait_multiplier: int | float = 1.0,
        max_wait_interval: int | float = 10.0, wait_jitter: bool = False,
    ) -> None: ...
    def __iter__(self) -> Iterator[RetryAttempt]: ...

def retry(
    *rules: RetryRule, max_attempts: int | None = 3,
    wait_interval: int | float = 1.0, wait_multiplier: int | float = 1.0,
    max_wait_interval: int | float = 10.0, wait_jitter: bool = False,
) -> Callable[[Callable[P, R]], Callable[P, R]]: ...
~~~
所有类／property／参数有英文运行时docstring和准确.pyi；装饰器必须ParamSpec保原参数、TypeVar关联返回，不降为Any／宽泛Callable。从实际安装包跨模块导入，用调用表达式推断／assert_type及错误实参核对；只有__annotations__／运行签名／消费端手写注解不算通过。例被装饰get_count(user_id:int,*,strict:bool=True)->int跨模块仍推断int，传str报静态类型错误。

<a id="d11-q36"></a>
### D11-Q36 用哪些实例、英文文档与类型声明完成本板块并交接？

错误树、构造、13项ErrorInfo、单主异常、超时／中断／关闭矩阵及独立retry设计已确认。Q03完整逐码目录明确是获准实施后的必做交付，目录尚未产出，不豁免、不以代表性ERR代替全静态覆盖。设计确认与实际目录产出分别报告，不能以设计定稿宣称已有实现验收。

D12承接真实分类／错误边界／安全／性能及装饰后类型验证，D13承接固定依赖、枚举同源维护、公开导出、打包和实施预算。无需为每码制造数据库故障，也不因整理再造工具或重复规范。

<a id="d12"></a>
## D12 验证、性能与验收


<a id="d12-q01"></a>
### D12-Q01 日常联调和快测优先使用哪个MySQL系列？

8.4作为日常联调／定向快测主环境，9.7按真实差异及时交叉验证；最终同一产物两系列均完成必要核心验收，一支不能代替另一支。具体维护版本／部署由D13固定，不等交付才首次核对9.7。

<a id="d12-q02"></a>
### D12-Q02 两版本核心验收及认证／TLS／传输差异如何组成必要矩阵？

两目标各验证连接／初始化、参数化执行、结果／元信息、事务及关闭核心闭环；认证／TLS／传输按真实适用分支覆盖，版本不适用说明依据。共用纯Rust机制可复用有效证据，但代表性真实接线不可省；不机械复制全部配置笛卡尔积，按版本／配置／身份准确报告。

<a id="d12-q03"></a>
### D12-Q03 测试数据库及数据如何隔离和复用？

复用专用MySQL实例，每整轮创建独立命名测试库，轮内复用数据并按用例必要重置；不是每样本／SQL／attempt建库。只清本轮获准对象，不碰业务库／他人数据或将管理凭据写结果。账号权限、精确部署和准备成本在D13实施安排中落实。

<a id="d12-q04"></a>
### D12-Q04 正确性判据及参考库对照范围如何确定？

正确性以MySQL规范、标准和实际客户端能正确操控MySQL为准，结合已定Python契约。用独立明确输入／值／异常预期、真实服务端状态及必要协议证据；不能仅同一实现写后读回证明无误，也不强制与SQLCyCli同SQL字符文本。冻结官方仅用于有决策价值的疑点／诊断，不默认每轮全矩阵依赖，不继承其错误或旧兼容补丁。

<a id="d12-q05"></a>
### D12-Q05 连接、认证／TLS、初始化与关闭如何验收？

正常及典型失败用真实MySQL；难稳定制造的认证错序、截断／非法报文，用固定输入和定向Rust测试保护阶段、解析和收尾，不自建通用模拟服务器。覆盖TCP／Unix及适用TLS／可信RSA、快／完整认证／切换、初始化生效、真实可执行和失败关闭；失败不返回伪Ready或降级。共享证据有效即复用，模拟不能代真实可用性。

<a id="d12-q06"></a>
### D12-Q06 首版escape类型及边界如何覆盖？

固定代表／边界／错误用例为基础，固定种子、有数量／深度／时间上限生成样本补充文本、数值和list／tuple组合，失败保存实际输入／种子，不换种子忽略。覆盖D07全部批准类型／值域、非有限NULL／负零／精度、编码／模式／二进制、日期／时区／微秒／极端时长及64／65层、循环／共享引用；不加第三方或memoryview。

本地writer准确表达与目标列范围／模式造成的服务端转换分开核验；不把任何SQL片段都要求可执行，不另建模糊测试框架。

<a id="d12-q07"></a>
### D12-Q07 SQL扫描、绑定、批量合并与分块怎样验收？

复用D08的集中实例，保护活动／保护区词法、百分号／命名拒绝、特殊注释、坏SQL职责、所有形状／空值、合并／回退、字节计限／完整行、ID／警告／末次结果及失败进度。扫描／Rust正则使用同等正确性口径再比较，不能省校验取快。

失败公开状态须区分三个边界：首个用户SQL发送前失败保留旧结果／计数，内部状态确认不提前清除；进入新执行后失败，当前无行结果／列信息，整体计数按D08-Q22未知、确认前缀在异常；execute成功后fetch失败只回滚本次读取位置，不清除成功执行计数。批量中间查询不得在后续失败时成为公开结果。不能仅检查异常文本而漏掉Cursor属性。

大多数逻辑分块用小但合法客户端限额验证前／恰／超边界、前后缀、跨界行复用和失败停止；另保留少量真实MySQL物理帧边界及必要实际大请求，不改小物理常量冒充真实帧。小限额功能用例不作正式性能默认。

<a id="d12-q08"></a>
### D12-Q08 结果解码、严格／回退选项及Python输出怎样验收？

共用decode及必要Python出口覆盖全部批准类型、相关七选项、精度和错误；四种fetch／迭代用精简混合行、空／边界及中途失败集合保护各自形状和位置，不把每类型复制四套或乘七开关全排列。真实MySQL验证字段接线，明确原字节样本补具体坏内容；整行／整次成功提交、原异常和输出生命周期均须实际证明。

<a id="d12-q09"></a>
### D12-Q09 列信息、唯一key、惰性缓存和旧快照怎样验收？

真实列定义接线＋固定元信息预期覆盖29字段／None、七项description、唯一key的AS／来源／混合全局碰撞、整数／key／slice及错误、惰性缓存与旧快照。加少量固定种子、有步数／数量／时间上限访问序列补交互顺序，不替代固定预期；失败保存实际顺序。验证只保元信息不固定整个Cursor／行，不能靠业务手动gc.collect才正确，无通用访问框架。

<a id="d12-q10"></a>
### D12-Q10 Cursor、事务及提交结果未知怎样验收？

真实事务／多Cursor／手动分段／捕获和传播错误／DDL按D10、D11验证，困难发送／确认丢失复用定向I/O状态测试，不新建网络故障平台。独立观察连接同轮复用、保持autocommit且不留跨用例活动读快照，核对提交可见、回滚不可见；不能只读被测连接自身未提交值。

未知提交用例验证当时客户端如实未知／不重放／禁用；测试后来查到实际结果不能倒改原调用证据。观察仅验收，不混目标性能或产品常规每SQL。

<a id="d12-q11"></a>
### D12-Q11 错误全映射、唯一主异常及ErrorInfo怎样验收？

D11是唯一错误规范。静态完整已知ERR目录＋同源映射／两枚举／逐成员说明100%核对，分类依据独立明确，不能用被测表自身生成预期或代表ERR代全部目录；代表真实ERR验证接线，无须每码造故障。

完整验证11异常继承／构造／只读／args／展示、标准原异常、主次选择、13字段／抓取时机、共享／循环／from None、可释放拥有关系及诊断失败不盖主因。结构／语义断言为主，稳定格式准确检查，少量代表str／repr／堆栈全文预期；仅规范化实际环境路径／行号等，不抹code／来源／顺序／事实求通过。不引入快照框架或大量重复全文记录。

加入同一真实错误链的缓存边界实例：提前取得主ErrorInfo，再新增回滚／清理诊断，最终新快照完整、旧快照不变；无新事实重复读复用，已捕获次级现场不重采、附加错误不重复，主异常类型／身份／code及真实原因关系保持。

<a id="d12-q12"></a>
### D12-Q12 超时、配置同步与关闭后行为怎样验收？

截止算术／余额／分块不重置用确定单调时点及定向I/O输入；必要真实等待验证读写及总截止实际接线，不能互相完全替代。按D11验证八超时类型／默认／None、属性和远端方法、变更时机／定向同步、到期无额外网络宽限、关闭可读／拒写和Connection停用后完整本地fetch。

实际时序预先固定合理调度／本地清理余量，不要求瞬间返回或拿纳秒单位冒充精度，不扩大配置限时／挑选重跑；产品真实错误与外部干扰分开。无公开时钟参数／通用调度器，已有有效检查复用。

<a id="d12-q13"></a>
### D12-Q13 中断、资源限额及异常输入／响应怎样验收？

按实际阶段覆盖中断、四限额、可传播分配失败、异常输入／响应和保护释放；真实SIGINT／自定义处理器用独立测试子进程主线程实际执行，外层有固定总时限及失败处理，不能只主动raise或杀进程就称响应中断通过。普通资源／报文检查不因此全另起进程。

小限额／固定Rust输入优先，真实物理帧证据保持。MemoryError用定向可报告失败，不耗尽整机证明任意OOM恢复；正确主因、fetch起点、其他有效结果／快照、真实额度和不遗留busy均按D11，不再造取消／恶意服务器平台。

<a id="d12-q14"></a>
### D12-Q14 独立retry及跨模块类型声明怎样验收？

当前实际公开接口均从待交付安装包跨模块核对运行导出、签名、读写性／None、重载、英文docstring和.pyi。D13-Q18已确认以Pyright为唯一主类型检查器，具体版本在实施前固定；精简消费示例检验调用表达式推断／错误实参，保留轻量真实编辑器悬浮核对，不维护第二套强制检查配置。

独立retry按D13-Q15随首版交付，验证AND／OR／继承、仅SQLAeroError适用code条件、两个入口、独立状态、次数／等待／0／小数／jitter、最后原异常／无历史及ParamSpec返回保持；无限测试用有限成功／中断出口，不真无限跑。

<a id="d12-q15"></a>
### D12-Q15 正式性能判断以哪个版本为参照？

escape主要速度参照为已采用experimental v23：rust-reference-lifecycle-v23-20261020，标准产物experimental/rust/list_rust.so登记SHA256为6d7ede93b2bf6cbd8eaee42a9aa89dcc5092a3bf69378a95b37f718ec155fb30。正式前重核实际路径／加载／环境／身份，不从归档摘要取旧时间。旧runner和历史原始计时已删除，须取得同轮有效数据；入口依其README的escape_common／escape_common_items／escape_list_items按任务匹配。

新SQLAero完整正确可用基线冻结后，成为后续迭代和现有性能保护基准，保留回退；escape仍报告v23位置，完整新API不虚构experimental没有的驱动基线。冻结官方及其他库不是默认主要速度参照或额外全矩阵任务。

相同已批准Python输入／值和结构工作量：v23生成其Python SQL结果，新路径完成真实Rust转义／请求内容，包含必要读取／检查／转换，不为对照多造Python SQL字符串。清楚披露产出边界差异，架构省对象可算实际路径收益，但不称纯writer算法同倍率提升。无法同值任务比较者单列，不少做工作、复制旧错误或跳过v23对照。

<a id="d12-q16"></a>
### D12-Q16 哪些计时边界作为正式性能判断？

正式两层：

| 层 | 完整计时边界 |
| --- | --- |
| escape对v23 | 已准备Python输入进入真实调用→各自完整契约产物形成；含必要适配／校验／分配／缓冲及输出构造，准备输入在外 |
| 新驱动API对自身基线 | connect、参数化／批量execute、execute＋约定fetch、纯本地fetch等代表任务各按真实开始／完成点，含必要网络／服务器等待和最终Python输出 |

输入／分配复用、产物消费／释放按真实用途事先对齐，不偷偷移必要工作出计时。扫描／writer／decode／物化等局部仅为能改变决定的热点诊断，分段相加不代真实端到端，也不每候选维护所有局部成绩。网络正常等待不套CPU密集off-CPU规则删掉。

escape测量使用同一真实适配／writer路径的内部测试边界；测量辅助不构成首版公开escape／mogrify接口，不为对照改变产品输出或另造Python SQL字符串路径。

<a id="d12-q17"></a>
### D12-Q17 性能场景采用哪些数据与规模？

适用容器元素数N或写入／查询行数R正式覆盖1／100／1000／10000，10000不是可选补测。标量／建连等不适用任务不机械套四档；字符串长度L、列数C、内层调用n和样本组g分别记录。

类型代表覆盖12标量的实际独立快路／变体，list／tuple纯类型、少量mixed／嵌套，重复与不同内容；短ASCII／非ASCII／转义／长文本和二进制固定真实长度／编码字节。完整API选合并与回退、相同提交范围、窄／宽行及有实际成本的解码选项。按分支取代表，不乘所有变体／形状／档位，不看到成绩再换输入。最终清单D13正式前冻结，不编造场景总数。

<a id="d12-q18"></a>
### D12-Q18 性能环境、状态和预热怎样固定？

正式前固定硬件／系统、Python／编译／依赖及实际产物，MySQL／传输／TLS／字符集／模式／UTC／事务／解码、表索引／缓存和输入数据状态。工作量／提交／消费一致，不只一方预建必要产物；准备观察连接在目标外，目标所需握手／初始化／分配必须计时。

固定预热后表现为主，新进程首次额外成本仅实际能改决定才诊断；connect仍每次真实新建。预热每进程／场景少量调用与墙钟双上限，并核整轮累计额度，最小代表单元核成本后冻结；目标是必要初始化，不先测稳定／等整机空闲。不每组重复加载全套或通过加正式量稀释预热占比，已有效准备及时复用，真实新进程仍做必要准备。

默认正常GC，准备顺序双方可比，不选择性collect／关闭或筛掉正常GC。分别记加载、准备、预热、校准／预试、采集耗时，校准不充正式样本；先核最小完整采集单元，再有界预试和成本可行性，失败有据处理，不无限热身／建框架。

<a id="d12-q19"></a>
### D12-Q19 采样、统计与质量如何确定？

覆盖、组质量、统计充分性／可靠性和性能分别判断。全部合格快慢数据保留，观察／统计／落盘在目标计时外，正常任务的分配／GC／网络等待计入。主统计量、共同调用数、组／周期配额和质量阈值须有界预试后正式前冻结；方法和实际参数未因设计确认就自动固定，细则见S01–S03。

<a id="d12-q19-s01"></a>
#### D12-Q19-S01 每个场景的主要速度倍率怎样汇总？

每完整合格组先按真实调用数取得t=T/n，算r_g=t_ref/t_new；主倍率是全部合格r_g中位数，>1新版本快。另报各方累计T／n、平均／中位单次、全部范围／波动和进程变化；不能换成倍率均值或挑最快组。

例1.18、1.20、1.60主值1.20，1.60仍保留；这不指定正式组数或充分性。主估计量正式前固定，不据成绩换算法，主值有提升不代表所有门槛通过。

<a id="d12-q19-s02"></a>
#### D12-Q19-S02 调用次数、配对数量和真实进程重复怎样控制？

同一场景双方用相同冻结n，校准最快方的计时精度／边界、慢方和整组跨度；不同场景n可不同，长任务足够可n=1。紧邻AB／BA平衡，最终合格槽及真实进程周期配额预先平衡，拒绝组从原槽补；不能仅平衡尝试或拼异时单方。

须有真实进程重复，周期由可靠性／成本预试冻结，进程内准备复用，不每组起进程或把同PID改名独立周期。n、组、周期与输入10000规模独立；内层循环不是独立重复。易测项不统一过采，难测有据增加成本，不同时无依据拉高n和组数。

辅助统计优先复用完整组／进程，若用统计批次记录组数k、批数b及边界，不新增k×b重复工作／改变主中位或权重。预试不正式，正式后按Q21处理有据调整，不追着胜负增减配额。

<a id="d12-q19-s03"></a>
#### D12-Q19-S03 质量与统计稳定性怎样判定？

| 层 | 判断 |
| --- | --- |
| 身份／程序／正确性 | 输入、加载、单位、工作量错误记ERROR，修复后再测，不当CPU忙无限重试 |
| 计时／证据 | 单调计时、真实分辨率／读取跨度／批长经校准，必需指标缺失不能作0，诊断指标不可临时升硬门槛 |
| CPU密集escape | 复用实际线程适用已校准代理及冻结误差／阈值，不默认零切换或持续空闲，不宣称消除全部频率／缓存噪声 |
| 网络完整任务 | 正常服务器／网络等待、GC、分配保留，不用off-CPU删自身成本 |
| 复现／充分性 | 完整组质量／跨度和配额，以及真实进程相关重复满足冻结要求，不能以内循环虚构独立，也不能总体中位掩盖周期可信相反结论 |
| 性能 | 用S01主倍率及Q20门槛，全部有效值／负面证据保留 |

可靠性以能否判断主倍率相对门槛为核心：用适合配对中位数／进程相关结构的不确定性区间，结合真实复现与充分性；不另设统一低离散度硬门槛。宽区间已可靠越过门槛可明确方向并披露幅度不集中，不能说每次耗时稳定。原始min/max不是CI、均值CI不替中位CI，全观测都快也不自动充分。

区间方法、置信水平、独立单位／周期数、质量和充分性数值在预试／正式前及D13预算内固定，不搬旧r5／5%波动／250ms或追溯改判旧结果。方法／数据不足或区间跨目标INCONCLUSIVE，不杜撰精度／联合全矩阵保证，不能反复看成绩补到偶然通过。

<a id="d12-q20"></a>
### D12-Q20 性能目标、保护及采用标准如何确定？

正确性／精度／安全／维护和工作量先满足；可靠正收益按价值采用，收益及逐项保护共同决定，不凭总体分数／未知业务权重掩盖代价。S01是唯一1%／5%分档，S02定义采用与当前最佳；两者不是可任选的不同政策。

<a id="d12-q20-s01"></a>
#### D12-Q20-S01 每个场景允许多少性能退步？

耗时改善g=1−t_new/t_ref，退步d=t_new/t_ref−1，倍率r=t_ref/t_new，因此g=1−1/r。指当前候选对同一参照、事先登记且有价值的目标；不借其他版本／无关任务或事后挑极端获胜场景抬档，不把小收益相加成5%。

| 有效目标收益证据 | 每个必要保护场景允许耗时增加 |
| --- | --- |
| 无可靠正收益 | 无收益档位可据，不因不退步就采用 |
| 有可靠正收益，但未可靠达到5% | ≤1% |
| 已可靠达到／超过5% | ≤5%，仍逐项披露 |

若目标有效倍率区间[L,U]只有L≥1/0.95，才可5%档；中心降6%而可靠最低仅4%仍1%档，严格档已够决定就不为争宽档盲补。保护阈值1/(1+d)：1%约0.990099、5%约0.952381；保护区间下界≥阈值通过，上界＜阈值可信超界，跨界未明。1%／5%是耗时代价，不是波动阈值。

冻结／已采用基线保护不能靠滚动换有利参照累计绕过；escape另报v23位置，完整API无基线不伪造。复用有效证据，不默认每候选追加两份全矩阵；原始范围和绝对代价都披露。

<a id="d12-q20-s02"></a>
#### D12-Q20-S02 达到什么收益才值得采用？

不设一刀切最低改善比例；可靠小收益若绝对节省及简单维护值得、且满足S01严格保护可采用，收益极小却需复杂特例或无可靠收益则停止，不为证明微优无限采样。登记重点路径须有实现评估及采用／保留决定，不能仅跑测试就称优化。

必要保护均按适用门槛明确、验证及身份通过后及时进当前最佳并保回退；候选先定向，最终组合做同产物验收，不每小改全矩阵。超界不自动采用，应量化具体成本和建议交用户决定；必要未明不当持平。功能基线可保存但无收益就如实标记，未过完整门槛不宣称项目验收。

<a id="d12-q21"></a>
### D12-Q21 遇到干扰或统计未明时如何有限恢复？

一个可持续、可保存恢复的外层队列推进正式采集；每个完整配对组按冻结质量判断，仅当前无效组原槽回队，既有合格组和其他场景保留，不因单次CPU波动重跑整轮。配额是合格组／顺序／真实周期，不是失败attempt或n次内部调用。

~~~text
恢复已核验完整组、原缺口及总预算
while 仍有必要配额缺口：
    核算下一完整组、保存与收尾能装入余额
    按原顺序槽／真实进程周期选择缺口
    暂时明确不可测：短等待／有上限退避后继续，不忙等
    每方：前快照 → 单调计时n次完整调用 → 后快照
    必需接口／身份／单位／程序错误：隔离并诊断
    成员或整组质量不足：本组不计，原槽回队
    全组合格：保存双方时间／n／快照／判断／身份，推进配额
    持续同因失败：停止原配置，进入有据有限恢复
收齐后分别判断覆盖、质量、充分性／可靠性、收益及保护
~~~

完整组是提交／恢复单位，按冻结间隔持久化并核验后计进度；记录场景／输入／配置、双方T及T/n、角色、顺序／实际PID／周期和组跨度。不为n次内部调用逐次昂贵观察。合格慢值完整保留，筛选依据是预定质量而不是时间／胜负，网络自身等待和正常GC不算默认干扰。无效至少按各角色实际执行数、顺序／位置及原因汇总，必要详情有限保存；未执行成员不计拒绝，没有逐尝试记录不得称全保留。

单worker时限／一次等待不是整个项目终止条件；原预算／权限内自动续接补缺，真实进程重复不能改名伪装。收齐但未明先保数据，核批长／边界／跨度／进程／预热／工具成本，有具体假设才调整，不为了性能PASS无限补。

D13-Q23已确认有限自主恢复政策；实施计划落实可自主的共同批长／n、平衡组／周期和必要短准备范围、共用恢复额度、检查点／成本／退出条件。最终计划确认后，范围内普通补缺和有据恢复不逐项问小授权；不能由此放宽正确性／质量／收益／保护或总预算。更换配置前固定问题集和校准，独立身份、完整替换指定场景所有必要双方／顺序／周期，差了也采用，旧失败保留；不同配置不拼一批／凑配额。未受影响证据须代码／产物／输入输出／runner／环境／边界／目标和有效性匹配，公共代码改动不能借参数局部复用例外。

持续故障停该配置，但仍评估其他有据、获准且装得下验收交付的动作；只有用户暂停／结束、总预算、必要授权或无有据路径才安全保存当前最佳／回退／缺口和恢复点。现存experimental旧runner及原始计时已删除，仅复用AGENTS、Noise规则与可用能力；必要最小采集入口按已观察障碍核成本，不重建旧大型框架。

<a id="d12-q22"></a>
### D12-Q22 分配、复制、内存与资源成本要检查到什么程度？

代表性大输入／结果、多Cursor、释放／旧快照用已有计数和有界重复核占用、必要复制及释放趋势。修改所有权／buffer或实测有问题才定向profiler；不每类型／候选全allocation矩阵。原生额度、Python对象、RSS分开，剖析时间不作正常速度；一次RSS差或缓存未归还不直接认泄漏。足以改变决定就止，不为图表扩工具，必要安全复制仍允许。

<a id="d12-q23"></a>
### D12-Q23 最终验收怎样复用已有证据？

最终身份冻结后核必要清单，直接计入同产物／环境／配置有效的已完成证据，只补缺失／失效／实际受影响项；模块代码及依赖未变可复用模块证据，但必要安装包／最终集成和端到端不能被替代。旧二进制时间不改名成新产物，验收期间再改要更新影响和必要证据。两MySQL核心、完整码目录及Q21替换规则保持，不因复用降覆盖或造第二套台账。

<a id="d12-q24"></a>
### D12-Q24 最终报告与交付怎样组织？

简明主报告＋完整逐项表＋必要原始证据引用，统一交付索引：最终源码／构建／产物与采用组合，已实现／延期；escape对v23与自身增量、完整API自身对照；每项类型／规模／模式、双方每调用时间、倍率／绝对相对变化、有效区间／范围及保护判断；重要收益、可信退步、未明和维护／资源成本；两版本功能／安全／码表／类型的实际验收；构建／复测／回退／环境和准确缺口；实际有效用时、主要区间与结束事实。

覆盖、质量、统计可靠和性能分别报告，原FAIL／INCONCLUSIVE／ERROR及具体用户例外不改写。必要门槛实际通过才宣称完成，简明不等于删逐项代价／证据或虚称保留未记录attempt；D13负责实际打包／导出。D12的24项是设计确认，不是新驱动实现、采样冻结或运行验收。

<a id="d13-frontier"></a>
## D13 工程接线、构建交付与实施安排

### 定稿效力与工程状态

D01–D12及用户后续明确决定是D13的前提；工程接线不得默改已定范围、值语义、安全、接口和验收。每项规则保留一个权威位置，跨章内容归回所属题目，原锚点保留引用；历史调查和讨论快照仅用于来源／回退，不作为并行指令。

已确认的产品和工程选择不再投票。版本、公开API、许可、最低系统、实际工具／发布权限等可核实事实由主窗口完成；只有确需改变既定规则或使用用户资源的真实取舍才集中询问。有界预试才能产生的运行数值，在获准实施后、正式采集前冻结，不凭空填数，也不称其为缺少用户产品决定。

首版排除与后续承诺的唯一索引为首版不纳入功能清单（历史出处 `首版不纳入功能清单-D01-D12.md`）。同一能力只登记一次；明确延期、未来必做、安全政策、未决技术事实和必做但未实现的交付分开，范围改变时原位同步。

72小时总预算、正式启动起算口径及A01–A08已确认；实施及暂停的当前状态由唯一执行台账第9节维护，不在规格另记一份预算。执行自主性、30分钟纠偏／汇报及有限恢复分别沿AGENTS.md、Q23／Q25；已授权的普通选择和补缺不重复询问，等待局部决定不阻断其他已获授权工作。本轮不开子agent。已确认的计时／发布分工和集中授权清单见定稿复核与集中授权（历史出处 `定稿复核与集中授权.md`），不因续接重复索取同一授权。

### 具体问题与依赖顺序

本表保存已确认与尚待落实的工程状态，不能把一个题号等同一次用户投票。已有功能、数值和验收规则只引用其唯一归属章节；具体依赖版本须与真实构建结果相符。

> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

| 题号 | 需要补齐的事项 | 已有边界／本题职责 |
| --- | --- | --- |
| [D13-Q01](#d13-q01) | 首版Python运行时是否只承诺常规GIL构建，free-threaded何时纳入？ | 已确认：常规GIL版CPython；free-threaded后续专项接入，安全约束保持 |
| [D13-Q02](#d13-q02) | 首版支持哪些CPython版本，最低版本及正式测试范围是什么？ | 已确认：常规GIL版3.12／3.13／3.14／3.15，最低3.12；实际构建／验收待实施 |
| [D13-Q03](#d13-q03) | macOS首发覆盖哪些架构及最低系统版本？ | S01确认arm64，S02确认按依赖组合确定下限，S03共享核心及Windows边界已定；最低系统具体值待落实 |
| [D13-Q04](#d13-q04) | Python发行名、import包名及两个Rust crate如何命名？ | 已确认：发行／import均sqlaero，核心sqlaero-core，绑定sqlaero-python |
| [D13-Q05](#d13-q05) | 已定公共类、枚举、类型别名和模块如何导出？ | S01确认常用六项顶层导出及errors；S02确认四个公共别名归sqlaero.typing，retry两项随其发布 |
| [D13-Q06](#d13-q06) | 使用逐CPython版本扩展，还是采用适用的稳定ABI？ | 已确认：同源、按CPython 3.12–3.15分别构建；首版不提供abi3／abi3t通用包 |
| [D13-Q07](#d13-q07) | 采用什么构建／打包方式，交付wheel、源码包及开发安装到什么程度？ | 三项均已确认：Maturin、分离布局、开发直接安装及正式wheel验收；dist/交付，发布规则归Q26 |
| [D13-Q08](#d13-q08) | Rust工具链、最低Rust版本、依赖锁定及复现构建如何管理？ | S01政策已确认；执行选定Rust 1.99.1／edition 2024，实际工具及全图构建归P01；lock规则继承D03 |
| [D13-Q09](#d13-q09) | 发布构建如何设置优化和CPU目标？ | 已确认：opt-level=3、thin LTO、codegen-units=1，共用可分发目标基线及unwind；实际构建成本和性能待验证 |
| [D13-Q10](#d13-q10) | mysql_common等公共协议／认证组件选用什么版本及feature？ | 已确认首版先依赖0.38.2；在真实路径验证适配及性能，有具体证据再讨论最小替代；最小feature及认证边界保持，最终依赖图待Q27核对 |
| [D13-Q11](#d13-q11) | TLS、信任根、RSA及加密私钥由什么成熟组件接线？ | S01／S02已认可rustls及配套成熟组件依赖方向与职责；完整解析／feature和实际接线仍须验证，不因缺项缩D06范围 |
| [D13-Q12](#d13-q12) | PyO3与jiter怎样组成可构建的边界依赖？ | 已确认保留PyO3 0.29.2／jiter 0.17.0，开发中验证实际契约与适配；有具体证据再讨论局部自研，完整数值／资源及构建待落实 |
| [D13-Q13](#d13-q13) | 完整字符集目录及实际编码／解码器怎样生成、核对和接线？ | 已确认：原生UTF-8路径，其他编码优先encoding_rs 0.8.42，MySQL专用映射集中处理；完整逐编码路由仍须核对，不缩D05／D09范围 |
| [D13-Q14](#d13-q14) | 错误码目录、枚举与映射怎样保持单一来源，如何核对依赖许可？ | 已确认独立声明表为唯一人工维护源，轻量生成静态映射／两枚举／类型说明和清单；完整目录及许可核验仍待实施 |
| [D13-Q15](#d13-q15) | 独立retry模块是否随首版发布？ | 已确认：首版提供RetryRule／retry／Retry／RetryAttempt及对应类型别名；不增加execute隐式重试 |
| [D13-Q16](#d13-q16) | 两条已定MySQL目标线使用哪些维护版本及配置完成验证？ | 当前分发候选已核实8.4.13／9.7.4；正式下载／运行身份在执行时冻结，不把网页元数据当本机验证 |
| [D13-Q17](#d13-q17) | 使用何种实际数据库环境、测试账号及隔离数据？ | 已确认；只读核查后选Homebrew原生程序、独立数据／端口／socket，搭建留执行阶段，准备计入预算 |
| [D13-Q18](#d13-q18) | .pyi、主类型检查器、英文文档和安装后实例如何验证？ | 已确认：Pyright为唯一主检查器，具体版本待固定；D12文档、安装后实例及类型保真保持 |
| [D13-Q19](#d13-q19) | 具体实施薄片、依赖次序和功能基线检查点怎样安排？ | 继承D01先完整正确可用基线、再深度优化；主窗口按Q25落实执行步骤，不重开范围 |
| [D13-Q20](#d13-q20) | 哪些代表场景进入正式功能／性能清单？ | 依D12独立分支及适用四档登记，按真实任务比较；具体清单正式前冻结 |
| [D13-Q21](#d13-q21) | 配对中位数的区间、置信水平、独立单位及充分性采用什么具体方法？ | S01已确认逐场景95%双侧区间，D12估计量及1%／5%保护不变；具体相关结构／算法及充分性仍须在正式前固定 |
| [D13-Q22](#d13-q22) | 预热、计时误差、质量判定及实际采样配额怎样有界校准后冻结？ | 运行数值留获准实施预试，计入预算；不用旧r5、零切换或统一低离散度取代D12定稿 |
| [D13-Q23](#d13-q23) | 哪些有限诊断／采样恢复可预授权，额度和退出条件是什么？ | 已确认：最终计划列明范围／共用额度后自主有限恢复，减少打扰；具体数值随Q25落实，D12门槛及停止作用域保持 |
| [D13-Q24](#d13-q24) | 当前最佳、回退、证据索引与唯一执行台账放在哪里？ | 同一执行计划记录进度和身份，证据按运行保存；不重建测量框架或重复管理系统 |
| [D13-Q25](#d13-q25) | 实施总预算、正式T0、各步时间及验收／交付预留怎样确定？ | 总预算已确认72小时，阶段重排为62小时工作＋10小时未分配修复余量；原C01／A01–A08及正式T0已登记，原72小时项目已结束；当前修复另按原24小时台账 |
| [D13-Q26](#d13-q26) | 最终交付以及GitHub／Actions／PyPI发布怎样落实？ | S01–S03均已确认：tag自动发行、版本Markdown、alpha首发及首次实际发行纳入交付；当前候选0.2.0a1，实际身份／权限及版本可用性待落实 |
| [D13-Q27](#d13-q27) | 启动前怎样核对所有未决项、最终依赖组合、可执行计划和正式授权？ | 技术核实、获准准备、运行冻结和用户授权分别核对；已确认不重问，未核实不称就绪 |

### 启动前待办的处理方式

| 类别 | 对应题目 | 当前处理 |
| --- | --- | --- |
| 已确认规格 | Q01–Q18中已确认的运行范围、组件职责、构建／模块政策，以及Q21／Q23／Q25／Q26 | 直接执行，不重问，也不冒称已通过实际构建／运行 |
| 主窗口核实 | Q03、Q08、Q10–Q14、Q16–Q18、Q26 | 回填工具／系统具体版本、完整依赖／feature／许可、逐编码路线和实际身份；发现真实契约冲突才提交决定 |
| 按已有规则安排 | Q19／Q20／Q24 | 落实薄片、覆盖清单和唯一执行记录；不新增产品范围或重复台账 |
| 运行中冻结 | Q21／Q22／Q23 | 在获准实施的预算内校准、预试，再冻结正式参数及有据恢复边界；不让主窗口该核实的事实变成用户投票 |
| 已批准权限与实际能力 | Q25／Q26／Q27 | A01–A08及发布委托已批准；执行时核实实际登录／工具权限，不把授权当作环境或运行已经就绪 |

<a id="d13-q01"></a>
### D13-Q01 首版Python运行时是否只承诺常规GIL构建？

> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

**已确认：首版正式支持CPython常规GIL构建；free-threaded／NoGIL版本明确要在后续实现，本版不实现。** 本题只确定运行时种类及后续方向；具体CPython版本、ABI及macOS架构分别在Q02／Q06／Q03处理，不从本题推导未确认的版本范围或后续实施时间。

按D04已定边界在读取／借用及最终输出阶段正确附着解释器，在纯Rust网络等待及适合的原生区段释放GIL；Connection／Cursor仍按既定规则保护，不把GIL当连接执行锁。保留安全的拥有关系和局部同步，不能将“能够import”当作free-threaded支持或线程安全的证明；首版不声明该运行时受支持，不为它维护第二套读取／保护路径。具体未支持运行时的构建／安装边界由Q06／Q07落实，不能静默宣称已通过验收。

后续NoGIL目标现在就影响架构与依赖选型，执行D03-Q15；不改变本题首版范围，不为它现在维护第二套内核。PyO3等组件的默认模块声明也不能代替本项目自己的并发安全、实际ABI及运行验证，实际声明／安装边界在Q06／Q07确定。

正确实例：常规GIL版Python中的同步execute在Rust网络等待期间按既定边界释放GIL；这与将同一扩展正式用于free-threaded Python是不同的支持承诺。本项确认不代表已构建或运行验证。

<a id="d13-q02"></a>
### D13-Q02 首版支持哪些CPython版本？

> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

**已确认：首版正式支持常规GIL版CPython 3.12、3.13、3.14、3.15，最低3.12。** 这是实施及验收目标，不表示当前新驱动已经构建或验证通过。不纳入PyPy、GraalPy或free-threaded；CPython 3.11及更早不在首版保证范围，新小版本须核对后再明确纳入，不能仅因高于最低版本就自动算已支持。

四个系列共用同一套纯Rust连接、协议、SQL绑定、writer及decode核心；版本适配集中在Python边界，优先由成熟PyO3公开接口承担。能在编译期或模块初始化确定的版本选择，不放进逐值循环重复判断。少数新增接口可使用等价边界实现，不为支持3.12统一取消后续版本已有的有效快路，也不无实测承诺各版本耗时完全相同。如发现必须新增显著不同的版本专用路径，应说明原因和完整成本再决定，不维护多套驱动内核。

v23对照及首轮优化以3.13作为主要测量解释器系列；每次对照双方使用相同的实际解释器及已固定环境，不能把跨Python版本差异算成实现收益。v23构建环境（历史出处 `../experimental/rust/build-environment.json`）记录的3.13.3是既有身份，不要求新驱动永远使用该修补版本；正式开发解释器及各系列实际修补版本在实施前核对冻结。每个正式支持系列均须有真实构建和必要验证，不能仅填包元数据；具体覆盖矩阵、适用性能检查和完整成本归Q20／Q25，不默认对所有组合重复全矩阵。

依据：[Python版本状态](https://devguide.python.org/versions/)、[PyO3正式支持范围](https://pyo3.rs/v0.29.2/)、[3.13新增C API](https://docs.python.org/3.13/whatsnew/3.13.html)。实际PyO3／jiter组合与ABI方式仍按Q12／Q06核查确定，依赖声明不替代本项目验收。

正确实例：同一份核心源码分别服务3.12和3.15的绑定构建，执行、转义和值语义相同；版本专属原生读取选择留在绑定层。使用3.13作v23对照不代替3.12／3.14／3.15的必要支持验证。

<a id="d13-q03"></a>
### D13-Q03 macOS首发覆盖哪些架构及最低系统版本？

继承D05-Q02：首版macOS开发、构建和验收，Linux／Windows后续适配。本题补macOS实际支持范围，并在S03确定跨平台核心原则及通道边界；架构和最低系统是不同决定，分S01／S02逐项确认。当前主机只读识别为arm64、macOS 27.0.1，不能由一台主机的事实推导其他环境已验证。

<a id="d13-q03-s01"></a>
#### D13-Q03-S01 首版只覆盖Apple Silicon，还是同时覆盖Intel Mac？

**已确认：首版正式覆盖Apple Silicon原生arm64。** 共用一套Rust核心，不按架构复制功能内核；Intel Mac当前列后续适配方向，不因当前范围而刻意写入arm64专用结构。S03专题已取得Intel共享源码及上游目标支持的静态依据；实际目标构建／运行尚未完成，不将调查当作已纳入首版保证。

[Rust官方目标说明](https://doc.rust-lang.org/rustc/platform-support/apple-darwin.html)提供aarch64-apple-darwin与x86_64-apple-darwin。存在编译目标、能够交叉编译、Rosetta运行及Intel原生验证是不同证据，不能互相冒充。具体包形式归Q07，系统版本归S02。

正确实例：arm64 Python加载arm64扩展在Apple Silicon上原生运行；“首版macOS支持”不能被写成已保证Intel Mac可用。最低系统版本尚未在本小问决定。

<a id="d13-q03-s02"></a>
#### D13-Q03-S02 首版支持的最低macOS版本是什么，怎样取得运行证据？

**已确认：按最终Python／Rust／SDK及成熟依赖组合的共同可维护下限确定最低macOS，不为降低系统下限另外维护旧OS兼容代码。** 当前确定的是选择政策，具体版本号及实际验证范围尚未确定；待Q08及Q10–Q13的组合落实后回本题补齐，并纳入Q27启动前核对。

核对完整必要依赖的部署目标，区分二进制可部署下限与本项目已验证范围；不把开发机系统版本自动设为产品最低版本，也不把rustc单独支持的最低版本当成整个组合已验收。具体运行证据、可用环境及完整成本按D12和实施计划落实，没有对应证据时如实限定支持声明，不用已选政策冒充构建或运行通过。

正确实例：假设最终必要组合最低要求macOS 13，则采用13作为候选部署下限并取得相应运行证据，不为回到11叠加兼容层。13仅用于说明本规则，不是已确定的实际最低版本。

<a id="d13-q03-s03"></a>
#### D13-Q03-S03 如何由成熟Rust组件承担跨平台差异，尽量只维护一套源码？

**已确认：维护一套共享Rust核心，系统差异优先交标准库及成熟公开组件；必要薄适配集中在传输、绑定或构建边界。** 原则已融合现有核心指令第2条，唯一架构规则见D03-Q13／Q15；不重复新增原则或在此维护另一套细则。能编译期或边界确定的选择不散入SQL／escape／decode热路径，安全、准确性及正式支持声明仍依原规格。

**Windows通道边界明确采用共同TCP方案。** Unix socket用于适用的macOS／Linux；Named Pipe不纳入本库支持范围，也不列为后续待接入功能。显式选择不支持的unix_socket时，在网络前清晰拒绝，不按Windows版本号猜测或自动换通道；参数及异常的唯一规则见D05-Q03。Windows本身具备AF_UNIX能力与本库MySQL通道准入是不同问题，不预建未使用适配。

> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

专题报告（历史出处 `跨平台可构建性调研-D01-D13.md`）已完成D01–D12逐章取证和建议归属。TLS／系统信任及密钥组件已按Q11确认职责，编码方向按Q13、Python／JSON组合按Q12确认；实际feature解析、完整能力及运行接线仍待验证，不能把选型确认当作已构建通过。全部成熟组件最后由Q27汇总核对，规划阶段明确实际采用组合及取舍；NoGIL是已明确的后续实现目标，当前选型与架构须保留路径，首版仍是Q01的常规GIL范围。

Intel x86_64有同源构建依据，架构及依赖选择保留该方向；当前正式范围仍按S01为arm64，不重复询问已确认范围。S02最低macOS选择政策已确认，具体版本随依赖组合落实；Q04命名已确认，当前讨论入口按页首状态。

前期跨平台调查已于2026-10-25 19:48:21–20:28:13完成，实际39分52秒；来源、限制及逐章证据见跨平台报告（历史出处 `跨平台可构建性调研-D01-D13.md`）。其原始执行记录保存在本次审校前快照（历史出处 `archive/讨论定稿全量复核前快照-20261026T000242.zip`），仅作历史溯源；不把当时未定的预算、组件或讨论入口当作当前指令，不转移其未用调查额度。

完整错误码目录、实际依赖／编码能力、安装接口及两目标MySQL运行验收仍须按对应工程职责取得证据；不因规格定稿省略，也不再次询问已确认的交付范围。

<a id="d13-q04"></a>
### D13-Q04 Python发行名、import包名及两个Rust crate如何命名？

**已确认：统一采用SQLAero项目名称，不在公开包名附加sync阶段后缀。**

| 用途 | 确定名称 |
| --- | --- |
| Python发行名 | sqlaero |
| Python import包名 | sqlaero |
| 纯Rust核心包 | sqlaero-core |
| Python绑定包 | sqlaero-python |

> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

继承D03-Q03：同一workspace内两个crate，绑定依赖核心；普通职责仍按module组织，不增加额外crate或进程通信。名称与项目一致，为后续async／NoGIL扩展保留统一名称，不提前决定未来API或改变首版范围。

正确实例：用户使用import sqlaero。实际公开成员与导入路径归Q05，编译扩展内部名称及打包接线归Q07；本题确定项目命名，不表示已完成外部发行名注册或发布。

<a id="d13-q05"></a>
### D13-Q05 已定公共类、枚举、类型别名和模块如何导出？

本题继承D02／D06／D09／D11的已确认公开能力，只决定导出组织，不重新开放功能。D11已确定errors命名空间，随Q04包名落实为sqlaero.errors：已有异常树、SQLAeroWarning、ErrorInfo、SQLAeroErrorCode及MySQLErrorCode按所属契约公开，不重新投票或增加旧别名。独立retry按Q15随首版交付，导出保持D11接口；原A01–A08的首次实施已经结束并实际发行；本轮修复不重新发行，旧发布授权不扩展到本轮。

<a id="d13-q05-s01"></a>
#### D13-Q05-S01 常用入口与公共类从包顶层导出，还是按功能子模块导入？

**已确认：connect、Connection、Cursor、SSL、Columns及ColumnInfo从sqlaero包顶层导出。** 用户可写from sqlaero import connect, Connection, Cursor, SSL, Columns, ColumnInfo；创建／只读／生命周期规则保持，不因允许导入某类而新增公共构造。

错误、错误码及诊断类型仍按D11从sqlaero.errors导入，不在顶层重复导出全部异常和错误码。不另维护connection／cursor／ssl／columns等同义公共导入路径；内部编译扩展及实现模块不是由此批准的公共API。

导出复用同一实现及类型身份，不新增逐值代理、包装类或复制对象；Rust内核数据流保持。实际导出、文档与.pyi须一致并随实现验证，不把本题设计确认当作已经安装可用。正确实例：from sqlaero import connect, SSL；from sqlaero.errors import OperationalError, ErrorInfo, MySQLErrorCode。

<a id="d13-q05-s02"></a>
#### D13-Q05-S02 类型别名是否作为稳定公共API导出，哪些名称需要固定？

**已确认：公开四个有实际复用价值的输入类型别名，统一放在sqlaero.typing。**

| 公开名称 | 含义及唯一类型来源 | 提供时点 |
| --- | --- | --- |
| EscapeInput | 已批准的转义输入组合，准确展开按D07 | 随首版核心接口 |
| PathInput | 已批准路径输入组合，按D05-Q04 | 随首版核心接口 |
| ErrorTypesInput | retry规则接收的异常类型或类型集合，按D11-Q34／Q35 | 按Q15随首版retry提供 |
| ErrorCodesInput | retry规则接收的错误码或错误码集合，按D11-Q34／Q35 | 按Q15随首版retry提供 |

类型别名服务应用类型标注与文档，不是新输入类、转换器或校验器；不增加实际支持类型，不代替参数自身的None、严格类型及取值约束，不在escape循环追加检查。内部泛型参数及实现辅助名不公开，不扩展成类型框架。Q15已确认首版retry，后两个别名随相应实际模块一并交付，不提供空壳能力。

公开别名须实际可导入，运行导出、.pyi、英文说明及实际输入契约保持一致，不能只在存根声明一个运行时不存在的公共名称。正确实例：from sqlaero.typing import EscapeInput, PathInput可供应用封装复用；PathInput不将裸bytes变成合法路径输入，isinstance也不替代已定入口校验。正式验证按D12及Q18执行，本题不代表已经实现。

<a id="d13-q06"></a>
### D13-Q06 使用逐CPython版本扩展，还是采用适用的稳定ABI？

> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

**已确认：同一套源码分别为常规GIL版CPython 3.12、3.13、3.14、3.15构建对应扩展。** 首版同一macOS／arm64目标形成四种次版本产物；不为每个修补版本维护一套源码或安装包，不维护四份驱动核心。实际编译与安装仍需匹配目标构建条件，具体支持及验证范围按Q01／Q02／Q03和D12落实；依据[CPython ABI说明](https://docs.python.org/3.15/c-api/stable.html)。

绑定层优先使用成熟PyO3公开接口及实际版本可用的优化，纯Rust核心和公共API保持同源；不自写解释器私有布局或按版本复制驱动。首版不启用abi3／abi3t稳定ABI构建，不另外维护通用包路线；具体构建／安装及必要验证成本纳入后续计划。

本选择保留Python输入读取和最终对象构造的优化空间，不等于已有实测证明逐版本产物必然更快。[PyO3构建指引](https://pyo3.rs/v0.29.2/building-and-distribution.html#py_limited_apiabi3abi3t)说明Limited API对部分优化的限制；不因作出本决定额外启动ABI对照构建或测试。

> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

正确实例：3.13与3.14使用各自适配产物，用户都写import sqlaero，并共用相同SQL／escape／decode逻辑。未来NoGIL的ABI和安全能力随实际组件另行落实；普通abi3不自动覆盖NoGIL，3.15的abi3t也不能替代首版3.12–3.15的全部构建。后续NoGIL明确要实现、本版不实施的边界保持，不将本次产物选择固化为永不调整的架构原则。

<a id="d13-q07"></a>
### D13-Q07 采用什么构建／打包方式，交付产物及开发安装到什么程度？

分为工具、包布局与产物／开发安装三个小问。继承双crate、公开名称／导出、逐CPython版本构建及D12安装后真实验收。用户已明确要求未来通过GitHub Actions自动构建各正式支持组合的wheel与源码分发包并发布到PyPI，作为必须实现的发布目标，唯一发布规则及待定事项归Q26；不再将是否提供此能力列作可选。当前只确定方案，不创建产品目录、安装依赖或执行构建；具体工具版本在实施前随最终组合固定。

<a id="d13-q07-s01"></a>
#### D13-Q07-S01 使用Maturin，还是setuptools-rust组织构建和打包？

**已确认：使用Maturin作为pyproject.toml构建后端及开发构建工具。** 驱动Cargo编译绑定crate和所依赖的纯Rust核心，再将扩展、必要Python导出、.pyi及类型标记打包；不同时维护setuptools-rust后端或自行编写平台链接框架。依据[Maturin说明](https://www.maturin.rs/)及[混合包／类型信息布局](https://www.maturin.rs/project_layout.html)。

Maturin已具备用户要求的GitHub Actions接入能力：[官方分发指引](https://www.maturin.rs/distribution.html#github-actions)提供生成workflow的入口，[PyO3/maturin-action](https://github.com/PyO3/maturin-action)用于在runner执行实际Maturin命令。项目编写／维护workflow，由Actions按明确的Python／平台／架构矩阵编排，Maturin负责构建；不开发自有CI调度或发布框架。具体构建、分发、PyPI职责及当前／后续平台范围统一按Q26。

本选择符合新Rust／PyO3项目的直接工作流，不改变运行期SQL／escape／decode实现，也不为打包在热路径增加Python转发；工具选择本身不作为运行性能收益。生成模板需按实际版本、Q06及支持矩阵收敛，不直接把模板的默认ABI、全部平台、latest或发布触发当作已确认配置。

正确实例：未来获准实施后，Actions选择目标解释器／runner，由Maturin构建绑定，Cargo将共享核心链接入扩展；用户最终仍import sqlaero。Maturin属于开发／构建依赖，安装好wheel的用户运行库不需要调用它；源码安装的构建依赖按S03说明。具体工具版本和参数在启动前随最终组合固定，不因本题确认立即创建或运行workflow。

<a id="d13-q07-s02"></a>
#### D13-Q07-S02 Python包、两个Rust crate及私有编译扩展怎样布局？

**已确认：分开的Python源码目录与Cargo workspace布局，私有编译扩展名为sqlaero._sqlaero。** 继承D03双crate和Q04／Q05命名及导出，保持单一编译扩展、纯Rust核心不依赖Python，以及Python边界直接进入Rust的要求。

仓库根保存Cargo.toml／Cargo.lock及pyproject.toml；两个crate放在crates/sqlaero-core和crates/sqlaero-python，Python包放在python/sqlaero。纯Rust核心作为绑定依赖链接，不另发布第二个Python包。具体模块在获准实施且确有内容时建立，不提前创建未实现功能空壳。

确定的产品文件归属如下，是待实现布局，不表示当前已经创建：

~~~text
SQLAero/
├── Cargo.toml
├── Cargo.lock
├── pyproject.toml
├── crates/
│   ├── sqlaero-core/       # Pure Rust core crate
│   └── sqlaero-python/     # PyO3 boundary crate
└── python/
    └── sqlaero/
        ├── __init__.py
        ├── __init__.pyi
        ├── errors.py       # Public errors, diagnostics and error-code enums
        ├── errors.pyi      # Includes both public IntEnum declarations
        ├── typing.py
        ├── _sqlaero.pyi
        └── py.typed
~~~

__init__.py仅导出Q05确定的同一批Rust函数与类，errors.py组织已有异常树、SQLAeroWarning、ErrorInfo及MySQLErrorCode／SQLAeroErrorCode两套Python IntEnum的公共导出，errors.pyi明确声明这些类型及成员。两套枚举是必需公开内容，不因目录图没有单列enum文件而遗漏；完整编号、来源及逐成员说明唯一归D11-Q03／Q09，同源维护方式归Q14，不在此手写第二份错误码表。

typing.py定义Q05-S02的公共类型别名，其中ErrorCodesInput仅描述retry可接受的类型组合，不是上述任意一套错误码枚举。retry规则的error_codes可直接接收两套IntEnum的成员，规则创建时按D11-Q34归一为整数；不要求用户手工记编号，也不为每次匹配扫描完整枚举目录。两套错误码枚举随核心错误API提供，独立retry及其类型别名按Q15随首版交付。

Python导出文件不通过包装函数再次调用execute／escape／decode；实际类方法、输入reader与最终对象构造在Rust绑定，连接和数据处理在纯Rust核心。.pyi提供准确类型声明，py.typed标明包提供类型信息；声明和实际身份按Q18验证。编译产物由工具装入私有模块位置，不手工复制成多份产品实现，也不将二进制作为源码文件纳入版本管理。

本布局将产品包与仓库工作目录分开，并用[Maturin官方布局指引](https://www.maturin.rs/project_layout.html)支持的python-source及私有模块接线；不增加运行期转发层，不以文件夹排列宣称性能收益。按Q06构建、Q26产物清单交付。

正确实例：用户from sqlaero import connect, Cursor、from sqlaero.errors import MySQLErrorCode, SQLAeroErrorCode，以及from sqlaero.typing import PathInput；无需导入sqlaero._sqlaero或知道Rust crate位置。完整调用直接进入Rust，不因少量导出／类型文件增加逐值Python中间对象。本题确认不代表错误码完整目录或新驱动实现已完成。

<a id="d13-q07-s03"></a>
#### D13-Q07-S03 wheel、源码包和开发安装分别交付到什么程度？

> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

**已确认：开发用Maturin直接构建／安装，正式交付从最终wheel安装验收，分发产物统一放dist/。** Q01／Q02／Q06及Q26确定常规GIL版CPython 3.12–3.15、首版macOS arm64及逐版本wheel／一份sdist；源码、锁定身份、准确类型／英文文档和真实安装验证按D01-Q40及D12执行，发布执行归Q26。

开发迭代在独立开发虚拟环境用Maturin直接构建／安装，例如配置落实后的maturin develop --release，优先在Q02的3.13主开发环境完成定向检查。Rust代码变化后显式重建，并在新测试进程核对实际加载身份；不开发热重载系统，也不为每个小改动重建全部解释器环境。性能测量使用release产物，必要debug诊断不冒充产品性能成绩。

正式组合确定后，以同源配置为各已承诺解释器构建release wheel，安装到独立验收环境验证实际包的导出、类型、行为及必要集成；完整成本在实施计划预留，直接复用仍有效且未受影响的D12证据。不能只以develop环境可import代替最终wheel验证。sdist另核对必要源码及构建完整性，按约定环境完成所需重建验证，不机械复制所有无关组合。

本地正式交付统一放dist/：同一版本、首版macOS arm64的四种解释器wheel及一份sdist；对应源码／lock／构建身份、文档和证据依D01-Q40／D12／Q24组织。Cargo中间产物和缓存留target/，不混进分发目录；保留采用产物与必要回退，但不把旧包混入本次待发布集合。未来Actions复用同一构建配置和产物范围，不另维护一套实现。

开发安装与正式产物验证各承担对应职责，减少小迭代重复打包，保留正式验收。[Maturin官方用法](https://www.maturin.rs/#usage)区分develop直接安装与build生成wheel，也明确develop不覆盖完整wheel安装的所有行为；Rust变更必须重新编译，不能把develop当作Rust源码自动热更新。

正确实例：修改reader后，在主开发环境重建release扩展并用新进程做相称验证；最终冻结时生成正式wheel，从独立环境安装同一wheel核对公共接口和必要端到端证据。GitHub／PyPI上传沿Q26使用已验证的产物，不在上传时另建未验二进制。当前确认的是交付契约，未执行构建或创建产物。

<a id="d13-q08"></a>
### D13-Q08 Rust工具链、最低Rust版本及冻结构建如何管理？

Cargo.toml范围／feature、workspace Cargo.lock入库及实际构建身份记录继承D03-Q15，不重复请求批准。执行选定Rust 1.99.1、edition 2024；依据[官方发布记录](https://doc.rust-lang.org/releases.html)采用包含macOS链接等修正的稳定修补版，不改变已定单工具链政策。实际工具、全依赖图／feature及构建证明按执行计划P01（历史出处 `../tasks/rust-sync-kernel/plan.md#3-起点事实与工程接线`）取得，不能用版本清单冒充已安装／冻结成功，当前不安装或构建。

<a id="d13-q08-s01"></a>
#### D13-Q08-S01 首版只保证一套固定稳定Rust工具链，还是额外支持较旧的最低版本？

**已确认：固定一版与最终依赖组合兼容的稳定Rust，开发、CI及正式构建共用；首版MSRV采用同一已验证版本。** 不额外承诺更旧编译器的兼容或增加相应维护分支；执行选定1.99.1，P01实际构建后落实对应工具与MSRV证据，确有兼容阻碍按既定依赖规则处理。

正式构建工具链与源码构建最低Rust版本（MSRV）是不同概念，本版对两者选择同一版本。仓库以[rust-toolchain.toml](https://rust-lang.github.io/rustup/overrides.html#the-toolchain-file)指定工具链，以[Cargo rust-version](https://doc.rust-lang.org/cargo/reference/rust-version.html)声明支持下限，并核对实际加载身份。安装预编译wheel不要求用户编译Rust；本决定不创建配置文件或安装工具链。

<a id="d13-q09"></a>
### D13-Q09 发布构建怎样兼顾运行速度、可分发性和迭代成本？

本题在组件职责确定后补齐正式构建配置；首版架构／平台范围继承Q03，具体工具链数字及最低系统要求随Q27核查，不重新讨论支持矩阵。

**已确认：以opt-level=3、lto="thin"、codegen-units=1作为首版release起点。** 偏重运行期优化，同时采用Thin LTO而非默认增加完整LTO／PGO调优流程。减少代码生成单元和跨crate优化可能改善产物性能，也可能增加编译／链接时间；没有本项目构建与测量证据前，不宣称此配置一定最快。实际成本纳入总预算，复用增量修改未受影响的构建缓存，不反复清理后全量重编译。

构建与验证遵循以下规则：

- 正式wheel按aarch64-apple-darwin及确认的最低系统基线生成，不全局指定target-cpu=native或仅本机CPU可用的指令。成熟组件已有的安全运行期CPU分派可保留，核对其回退与实际构建条件；不因开发机能运行便扩大公开支持声明。
- 保持panic="unwind"，普通可预期失败用Result并按D11输出。unwind为清理及绑定边界的适用拦截保留条件，不承诺所有panic可恢复；不以panic="abort"缩小产物而让异常路径直接终止Python宿主进程。既定受检长度／偏移／分配运算及协议检查保持，不以编译选项取消安全契约。
- 功能调试按需要使用适用构建；用于正式性能结论的主环境release产物与待分发产物保持相同有效优化／CPU配置及实际身份。既定逐Python版本wheel验收保持；不同构建配置的时间不混合，配置变化按实际影响更新必要证据。
- 先完成可用基线与实际慢点优化，不默认穷举编译参数。若本配置实际拖慢迭代或不能改善运行，以有界、能改变决定的检查处理；成本及必要重验装入余额后才调整，额外调优不挤占验收与交付。

依据：[Cargo profiles](https://doc.rust-lang.org/cargo/reference/profiles.html)说明优化等级、LTO、代码生成单元及panic策略的取舍；[rustc目标CPU选项](https://doc.rust-lang.org/rustc/codegen-options/index.html#target-cpu)说明native跟随构建机器。当前构建方向已确认，未创建Cargo配置、构建产物或测量其收益。

<a id="d13-q10"></a>
### D13-Q10 公共协议／认证组件采用什么组合？

**已确认：mysql_common 0.38.2公开发行版，按D03-Q02复用适用的codec、packets及认证计算。** 本项目仍拥有精简会话／执行核心、SQL绑定、请求与结果布局；不引入mysql／mysql_async／SQLx完整驱动后端，不强制经过通用Value／Row中间树。纯Rust协议组件不依赖Python，后续async可复用这些共同能力，sync不因此引入Tokio。

2026-10-25只读核查的[固定Cargo.toml](https://github.com/blackbeam/rust_mysql_common/blob/0648371c42d84e5334d219f4af9dde7c3d14530d/Cargo.toml)对应0.38.2、edition 2024、MIT OR Apache-2.0。关闭默认derive及C zlib相关feature，只开实际所需；其flate2依赖本身仍存在，需通过Cargo feature统一明确一个成熟纯Rust后端，不能误写成关闭默认feature即可完全移除压缩依赖。候选[flate2 1.1.10的rust_backend](https://docs.rs/crate/flate2/1.1.10/features)使用miniz_oxide；最终图／feature统一在Q27核对和冻结。依赖内有压缩代码不表示本库协商压缩，D06首版能力范围不变。

认证有明确接入约束：[caching_sha2_password固定源码](https://github.com/blackbeam/rust_mysql_common/blob/0648371c42d84e5334d219f4af9dde7c3d14530d/src/auth/plugins/caching_sha2_password.rs)在裸TCP完整认证且未给定公钥时会请求服务器公钥。本库不得原样进入该分支；复用公开scramble计算及适用认证能力，按D06在认证分支边界确认安全通道或可信本地公钥，不自动取钥、不接受服务端临时公钥作为可信材料。最终认证OK／ERR仍由本库确认，调用组件成功不等于认证完成。RSA具体组件与密钥处理归Q11，不因本题默认采用任何未核对的加密实现。

**采用与验证规则已确认：首版先依赖mysql_common；当前没有本项目实测及安全验证证据证明自研同时更快、更安全，不据“可以同源自写”撤销该选择。** 在实际接入及基线验证中检查公开接口、真实分配／复制和协议／数据布局适配；发现具体阻碍才按D03-Q13做最小替代验证、提交证据讨论，不默认完整重写，也不为比较保留两套生产后端。准确性、安全和既定性能保护不降低。

本题目前只有静态来源／接口证据，未解析实际Cargo依赖图、构建、连接或测量；固定发行依赖的完整许可和组合核查归Q14／Q27。已选组件不是永久不可替换的约束，替换以真实证据和已确认决定为准。

<a id="d13-q11"></a>
### D13-Q11 TLS、系统信任与密钥处理采用什么组合？

本题落实D06四模式、两通道、系统／显式CA、客户端密钥及可信RSA认证；不会因选择TLS库自动视为全部满足。rustls主引擎已确定，配套密码学provider、材料解析／解密和RSA组件及feature按S02确认，Q27核对完整组合；不在方案里留下“实施时随便选”的依赖空项。

<a id="d13-q11-s01"></a>
#### D13-Q11-S01 TLS主引擎采用什么实现？

**已确认：采用rustls 0.23.46作为共同TLS协议引擎。** 它提供TLS1.2／1.3及与网络I/O分离的ClientConnection，适合TCP／Unix和未来async复用；不因使用该库引入Tokio。密码学provider仍用成熟公开实现并显式固定，不能将“TLS主体是Rust”写成传递依赖都没有C／汇编。四模式及安全默认按D06原约定落实，无性能实测前不宣称一定比另一库更快。[固定API](https://docs.rs/rustls/0.23.46/rustls/)与[feature清单](https://github.com/rustls/rustls/blob/v/0.23.46/rustls/Cargo.toml)提供选型依据。

> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

选型理由是贴合既有协议／I/O边界及同源核心，减少额外OpenSSL安装、版本／链接和分发组合的维护。选定引擎不自动证明本项目安全、性能或未来NoGIL已验收，也不代替系统信任政策接线。

**系统信任的实际接线依据。** 默认身份验证可选rustls-platform-verifier 0.7.1，其[固定清单](https://github.com/rustls/rustls-platform-verifier/blob/v/0.7.1/rustls-platform-verifier/Cargo.toml)要求rustls 0.23.27兼容范围及Apple security-framework 3.5兼容范围，可与上述候选统一核对。其[Apple公开实现](https://github.com/rustls/rustls-platform-verifier/blob/v/0.7.1/rustls-platform-verifier/src/verification/apple.rs)固定传主机名，extra_roots是追加；不能用它冒充VERIFY_CA不验名或显式CA替换。

macOS特殊模式有成熟公开接口可供最小接线：[security-framework 3.7.0的SecPolicy](https://docs.rs/security-framework/3.7.0/security_framework/policy/struct.SecPolicy.html)提供可选hostname的SSL政策，[SecTrust](https://docs.rs/security-framework/3.7.0/security_framework/trust/struct.SecTrust.html)提供显式anchor及only开关、OCSP资料和系统评估。方案方向是由这些成熟API完成验证，项目仅集中接线，不复制密码学／证书算法、不使用测试专属root覆盖或吞掉名称错误。涉及其他平台的薄接线在未来正式支持时落实，不预建第二套TLS／SQL核心；系统调用联网／不可抢占的截止边界保持D06／D11。如实际能力或成本不满足原契约，再提交具体取舍，不能仅以可选参数签名就宣布完整行为已验证。

S01主引擎及S02的成熟组件依赖方向已确认；实际构建、接口接线与握手行为仍须验证，不改变D06任何既定模式／信任／密钥格式。

<a id="d13-q11-s02"></a>
#### D13-Q11-S02 配套密码学、系统验证和材料处理怎样组成一套依赖？

**已确认配套成熟组件的方向与职责：沿rustls默认的aws-lc-rs密码学方向，同时复用其公开RSA加密接口；系统信任与材料处理采用下表。** 表中版本作为当前采用组合纳入Q27完整解析／feature核对，尚未生成Cargo.lock或通过实际构建。按D03-Q13在真实使用中验证适配效果；具体缺口以证据讨论最小替代，不将成熟组件本身当作验收证明。

| 职责 | 采用建议 | 接线与feature边界 |
| --- | --- | --- |
| TLS密码学及可信RSA认证 | aws-lc-rs 1.18.0 | 显式选rustls的aws_lc_rs provider，普通非FIPS构建，保留成熟安全算法默认；不启用未用的实验、测试或旧DES能力。RSA复用公开SPKI／OAEP接口，不再为同一职责另接一套RSA实现 |
| 默认系统身份验证 | rustls-platform-verifier 0.7.1 | 系统CA＋VERIFY_IDENTITY使用公开Verifier；不启用dbg／ffi-testing／证书内容日志，不将extra_roots误作替代系统CA |
| macOS特殊信任政策 | security-framework 3.7.0 | Apple目标的薄接线；VERIFY_CA以无hostname的SSL政策验证链，显式CA设置anchors并only=true，VERIFY_IDENTITY仍验证目标身份；时间、用途及适用吊销交系统评估，实际分支必须验证 |
| 普通PEM、证书及未加密密钥表示 | rustls-pki-types 1.15.1 | 统一适用的证书／SPKI／PKCS#8／PKCS#1／SEC1表示及PEM读取，复用rustls公开类型；其PEM SectionKind不包含加密私钥，不能只调普通PrivateKeyDer读取就宣称完整支持 |
| 加密PKCS#8 | pkcs8 0.11.0 | 使用std／pem／encryption公开能力，现代PBES2的PBKDF2＋SHA-2或scrypt，以及AES-128／192／256-CBC；不启用DES／3DES／sha1-insecure。按材料内容进入对应解析路径，解密后交既有provider，不调用Python或外部openssl程序 |
| 项目可控秘密缓冲 | zeroize 1.9.1 | 复用Zeroizing及实际拥有者生命周期；准备材料、数据库密码及认证临时缓冲按D06释放，不承诺清除调用者Python字符串／所有第三方副本 |

> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

**公开兼容依据。** rustls 0.23.46的[工作区清单](https://github.com/rustls/rustls/blob/v/0.23.46/Cargo.toml)要求aws-lc-rs 1.18兼容范围、pki-types 1.12兼容范围及zeroize 1.8兼容范围；平台验证器的固定清单要求security-framework 3.5兼容范围，以上候选落在其声明范围内。最终依赖解析及feature统一仍由Q27核对。aws-lc-rs普通构建需要C／C++编译器，当前[平台说明](https://aws.github.io/aws-lc-rs/platform_support.html)覆盖macOS arm64／x86_64及相关Linux／Windows目标；不据此声明SQLAero已通过这些平台验收。原生组件不持有Python对象，可为未来NoGIL保留接线方向，实际线程、拥有关系及运行验证不能省略。

**RSA复用范围。** [PublicEncryptingKey::from_der](https://docs.rs/aws-lc-rs/1.18.0/aws_lc_rs/rsa/struct.PublicEncryptingKey.html)读取SPKI DER，[OaepPublicEncryptingKey](https://docs.rs/aws-lc-rs/1.18.0/aws_lc_rs/rsa/struct.OaepPublicEncryptingKey.html)提供OAEP及SHA1／MGF1SHA1方案。认证准备、挑战异或及载荷／输出限额按MySQL协议，密码学与安全随机数交组件；不因为认证需要协议指定SHA-1就开启私钥文件的旧加密方案。不自动取钥，最终认证响应及原截止保持。Oracle [8.4客户端认证源码](https://github.com/mysql/mysql-server/blob/8.4/sql-common/client_authentication.cc)使用RSA OAEP；实现验收仍需与两目标服务器实际互通，不能只比较随机密文是否相同。

**普通密钥与配对。** rustls固定provider的[公开入口](https://github.com/rustls/rustls/blob/v/0.23.46/rustls/src/crypto/aws_lc_rs/sign.rs)支持适用PKCS#8、RSA PKCS#1和EC SEC1；通过公开load_private_key／SigningKey接入，不依赖doc-hidden内部结构。[CertifiedKey::from_der](https://github.com/rustls/rustls/blob/v/0.23.46/rustls/src/crypto/signer.rs)会接受“配对状态未知”，本库须在D06已约定的准备阶段显式取得keys_match成功，不把便利构造成功当作已配对。坏格式、错误口令、不支持算法或不配对给出清晰配置错误，按D11不泄露秘密，不在每条SQL重复解析。PBES2算法／feature依据[pkcs8文档](https://docs.rs/pkcs8/0.11.0/pkcs8/)与[固定清单](https://github.com/RustCrypto/formats/blob/pkcs8/v0.11.0/pkcs8/Cargo.toml)，普通PEM的限制依据[SectionKind](https://docs.rs/rustls-pki-types/1.15.1/rustls_pki_types/pem/enum.SectionKind.html)。

该组合复用已用于TLS的密码学组件并减少另一套RSA接线，不在未实测时承诺更快；若出现具体平台／构建／接口障碍，再按D03-Q13评估替代，不预建或并存多套后端。

本次确认只涉及组件与职责及有据取舍政策；系统信任内部联网／不可抢占的截止、REQUIRED仍验证握手签名及四模式语义继承D06／D11。当前未建立系统专用适配、解析用户密钥或运行加密／连接测试，完整许可、底层版本与构建身份随Q14／Q27落实。

<a id="d13-q12"></a>
### D13-Q12 Python边界与JSON采用什么匹配组合？

**已确认：PyO3 0.29.2与jiter 0.17.0，全部Python依赖只进入sqlaero-python绑定／输出crate。** jiter采用已定PythonParse直达最终Python对象的方向；不在纯Rust核心引入Python对象，也不改为Python json调用或整棵Rust JSON Value中转。采用兼容公开发行组合，不因单个库更新便新增适配补丁。

匹配依据：[jiter 0.17.0工作区清单](https://github.com/pydantic/jiter/blob/v0.17.0/Cargo.toml)明确pyo3／pyo3-build-config的0.29.2依赖及Rust 1.88下限；[jiter自身feature](https://github.com/pydantic/jiter/blob/v0.17.0/crates/jiter/Cargo.toml)提供python和num-bigint。显式使用这两项，不为本路径启用serde，保持准确大整数；PyO3启用实际宏／扩展所需能力，不开abi3／abi3t或未使用的集成功能。最终同进程只解析一套匹配的PyO3／FFI组合，不把先前研究用的0.30.1与要求0.29系列的jiter Python接口强行混用。

> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

[PyO3 0.29变更记录](https://github.com/PyO3/pyo3/blob/v0.29.2/CHANGELOG.md)已明确引入Python 3.15支持；所选系列具备覆盖Q02常规GIL版3.12–3.15的上游路径，实际本项目四版构建／安装仍待实施。[0.29.2 free-threading指引](https://pyo3.rs/v0.29.2/free-threading.html)也提供后续free-threaded接入路径；该系列已不支持3.13t，未来具体运行版本须按当时明确范围验证，不能把这条限制误读为常规GIL版3.13不支持。组件声明及默认gil_used行为不代替本项目并发审查，首版范围按Q01保持。

**已确认保留jiter作为首版依赖，并在实际接入中验证准确性、完整调用性能及适配／维护成本；它不是因跨平台而必须采用，也不是永久不可替换。** 若公开入口不能很好服务已定数据流，先核对可用低层接口和最小原生适配；确有证据支持局部自研更合适时，按D03-Q13提交收益、契约及维护成本一同讨论，决定后再调整D09／本题，不默认另写完整解析器。

版本匹配和采用决定**尚不代表jiter已完整满足D09-Q13**。数字溢出／下溢、完整文档解析、递归／数字资源口径须核对实际公开入口并按既定值契约验收；allow_inf_nan=False不自动证明1e400会拒绝，不用两遍解析补检查，也不静默降低准确性。jiter的Rust下限只约束该组件，不冒充全依赖图或最终工具链已定。

<a id="d13-q13"></a>
### D13-Q13 字符集目录与原生编码转换怎样接入？

**已确认：MySQL目录和专用映射由本库统一管理；UTF-8使用直接原生路径，其他编码优先复用encoding_rs 0.8.42，经核对无法直接覆盖的部分采用共同的原生映射／局部实现。** 不因组件缺项缩小D05已批准范围，不调用Python codec或各操作系统的iconv，不默认重写整套通用编码库。本题确认职责与首选组件，不能当作全部MySQL编码已经匹配、构建或验收。

| 部分 | 建议职责与接线 |
| --- | --- |
| MySQL charset／collation目录 | 维护可追溯的版本化数据及生成结果，以两条目标线的官方资料和实际服务器元数据核对名称、默认项、真实ID、归属及客户端可用性；开发／维护时更新，普通安装、连接及SQL请求不下载或重建目录。目录规则沿D05-Q09／Q10，不实现数据库排序算法 |
| 默认utf8mb4及ASCII快路 | 直接复用Rust原生处理和已定边界适配，融合文本编码、escape及当前请求写入；不为走统一组件而增加一次完整文本转换。其他单字节／多字节编码的ASCII段仅在其实际映射允许时复用快路 |
| 已证明匹配的旧编码 | 优先使用encoding_rs 0.8.42公开的无替换增量接口；初始采用default-features=false、alloc，不默认开启额外快速表、serde或实验性feature。完整依赖图归Q27；性能调优按实测及预算决定 |
| 组件缺失或存在MySQL映射差异的编码 | 在同一编码模块选择独立原生路由，复用经核对的共同表及必要算法；不伪装成相近名称的编码，不修改／fork组件内部。执行计划P01.2须在依赖该能力的实现前逐项明确路由、数据来源与许可，实际双向能力在对应实现步骤验证；未覆盖项是待解决契约，不能静默删范围 |
| 错误和最终Python输出 | 编码失败、严格解码、适用的surrogateescape及源定位继承D09／D11；特殊代理码点只在最终Python输出边界表示，不伪造非法Rust str |

**静态依据及实际缺口。** [encoding_rs 0.8.42文档](https://docs.rs/encoding_rs/0.8.42/encoding_rs/)明确按Web Encoding Standard定义编码及别名；其Big5、EUC-KR、Shift_JIS分别采用相应扩展变体，不能直接把MySQL名字交给for_label便认为一致。简单encode／decode还可能采用HTML数字引用／替换字符；SQL路径必须使用无替换接口并处理实际错误，不吞错、不自动识别或去除作为数据的BOM。[固定清单](https://github.com/hsivonen/encoding_rs/blob/v0.8.42/Cargo.toml)提供alloc及相关feature，Rust下限1.88；这不是全项目最终工具链声明。

> 现行配置支持显式选择 `utf8mb3` 及其排序规则，仅限 BMP，见[字符集实现路线](charset-implementation-routes.md)。

例如MySQL官方把[latin1定义为cp1252并明确未定义位置的映射](https://dev.mysql.com/doc/refman/8.4/en/charset-we-sets.html)，不能机械套Python的同名latin1；sjis／cp932等也须分别核对有效序列及双向映射。成熟组件对不上的部分不靠运行时反复尝试不同codec补救。utf8mb3排除及ucs2／utf16／utf16le／utf32不可用作客户端编码均沿D05，不重新投票。

**执行成本。** 配置或已确认会话上下文变化时选择发送编码器；结果元信息确定后为列选择适用解码路径，循环只运行已选转换，不按元素重新查名称目录。实际编码角色沿D10-Q05，旧结果继续使用执行快照。多字节字符边界、NO_BACKSLASH_ESCAPES与实际字节限额沿D07／D08，不把编码后字节机械逐字节转义。该模块是共同Rust代码，不依赖OS本地locale，未来async可复用；不持有Python对象的核心不等于已经通过NoGIL验收。

全量自研不作为首版默认路线，避免额外承担全部多字节算法、映射数据及维护；实际接入遇到具体问题时，按D03-Q13用证据讨论最小替代，不并行建设两套完整编码器。

本题的完成要求是“目录覆盖”与“实际双向编码能力”分别有据：列明全部已批准编码的实际路由、来源／许可和组件版本／feature；实施时验证真实可表示值、非法／截断序列、标准错误位置、适用宽容输出及两条服务器线的往返语义，并复用既有性能验收代表场景。当前公开资料与职责选型已确认，未生成码表、实现转换、安装依赖或运行测试。

<a id="d13-q14"></a>
### D13-Q14 错误码怎样同源维护，依赖许可怎样核对？

D11-Q03／Q09已确定完整ERR覆盖、精确异常类、未知码SQLSTATE回退、本地固定编号及两套公开IntEnum。本题直接继承，不重新讨论错误树、code命名或回退规则；只落实维护载体、派生文件和发布核对。官方目录／源码属于版本化证据输入，本库分类和英文说明是审核后的维护内容，不因能提取编号就认为分类正确。

**已确认：以一份独立声明式目录作为唯一人工维护源。** 目录包含来源／版本、编号、官方或本库符号、适用SQLSTATE、精确异常类、分类依据及逐成员英文说明；服务端与本地码分区管理。具体文件格式在实现时选用现有工具可以直接读取的简单格式，不为目录设计通用schema框架。

由一个轻量维护入口生成Rust静态分类表、Python的MySQLErrorCode／SQLAeroErrorCode、对应.pyi声明与逐成员说明，以及可读完整清单。派生文件随版本保存，普通安装／构建／运行不联网抓表、不调用生成器；目录变更及发布检查核对生成结果，避免手改多份。生成入口不负责猜测分类，不扩展成采集／审批／管理服务；源码包包含必要目录、生成入口和派生结果，使维护与构建可复现。

独立目录便于大量条目及版本差异审阅，Rust代码和Python类型／文档使用派生结果，不增加第二份人工维护目录。此选择解决一致性与维护问题，不宣称本身比其他同源静态生成方式运行更快。

来源核对使用固定身份的两目标线官方目录／源码，包含D11要求的适用共享全局码；[MySQL的客户端消息源](https://github.com/mysql/mysql-server/blob/8.4/share/messages_to_clients.txt)本身说明了共享全局码另有来源，不能只读这一个文件便称完整。纳入协议ERR的集合及分类要有独立核对依据，不能用同一生成器生成被测表和全部预期后自证。代表真实ERR验证接线，不为每个编号造数据库故障。收到的实际消息保持原样，不用目录说明替换服务器消息；仅错误路径查询分类表，未知码继续保留实际编号。

依赖许可随实际版本／feature／传递依赖和分发内容核对，覆盖Q13所需映射数据来源；保留适用的来源、版权与许可说明，并核对wheel／sdist中的必要材料。当前仓库LICENSE为MIT，当前讨论不修改它；不因某个直接依赖声明宽松许可证便断言完整组合可发布。真实许可冲突及影响由主窗口给出具体依据与替代，再交用户决定，不让用户逐个判断普通许可元数据。当前尚未生成完整依赖图或完成此项核验。

例：目录中的ER_DUP_ENTRY／1062对应IntegrityError，同一条维护数据派生Rust分类、MySQLErrorCode成员及英文说明；运行收到1062后，主异常的code仍为普通整数1062、is_server_error=True。本地编号及范围继承D11，不在本题临时指派数字。选择维护方式不等于码表、分类或发布许可已经验收。

<a id="d13-q15"></a>
### D13-Q15 独立retry模块是否随首版发布？

**已确认：首版包含独立sqlaero.retry模块。** 提供D11已定的retry装饰器、Retry、RetryRule及RetryAttempt，并在sqlaero.typing提供ErrorTypesInput／ErrorCodesInput。规则匹配、等待、异常及类型保真契约直接继承D11，不重新设计重试机制。

开发与验收成本纳入实施总计划；execute自身不自动重试或重连。两套错误码枚举随核心API提供。当前是交付范围确认，未启动实现或发布。

<a id="d13-q16"></a>
### D13-Q16 两条MySQL目标线使用什么维护版本？

2026-10-25只读核查：MySQL官方当前下载页分别列出[8.4.13 LTS](https://dev.mysql.com/downloads/mysql/8.4.html)及[9.7.4 LTS](https://dev.mysql.com/downloads/mysql/9.7.html)。Homebrew的[mysql@8.4](https://formulae.brew.sh/formula/mysql@8.4)及[mysql@9.7](https://formulae.brew.sh/formula/mysql@9.7)分别提供这两个版本的Apple Silicon二进制bottle，含本机对应系统系列。按D05-Q01两条目标线选择这两个维护版本作为当前准备候选，不改长期支持范围。

实际准备时登记formula／revision、来源及bottle／依赖身份，核对mysqld实际版本和连接后服务器身份再冻结环境；若分发已变化，先核查变化再更新准备记录，不把当前网页元数据或浮动latest当成已安装、已测试身份。Homebrew是其自行构建的分发，存在打包配置及补丁，不称为Oracle原样发布二进制。当前尚未下载或运行服务器。

<a id="d13-q17"></a>
### D13-Q17 使用何种数据库环境、测试账号及隔离数据？

**已确认：由项目管理独立、可重建的专用MySQL测试实例及数据，环境准备、配置和验证由主窗口负责。** 用于D05已定两条目标线及必要的设置／故障测试，独立管理实例、数据、账号和配置，不借用或修改用户业务数据库，不要求用户自行编写初始化SQL或负责日常搭建。

选定部署方案：使用本机已有Homebrew获取Q16的版本化原生程序，由测试任务按需启动两个互相独立的实例；首版不为此安装Docker／虚拟机。必须实际覆盖D05／D12要求的TCP／Unix socket／TLS、认证、状态与事务等场景，不能仅因TCP能通就忽略其余必要验收。准备时间计入实施总预算，复用成熟部署能力，不自建测试环境管理框架。

<a id="d13-q17-s01"></a>
#### D13-Q17-S01 本机核查、实例隔离与执行期准备

核查记录（2026-10-25T22:13:36+08:00）：本机Darwin arm64、macOS 27.0.1，用户501；Homebrew 6.0.21位于当时 Homebrew 前缀下的 `bin/brew`。当前PATH及已查常见安装位置未发现mysql／mysqld；未发现Docker、Podman、Colima、Lima命令及常见容器应用。工作卷约542GiB可用；lsof未显示本会话可见的3306／33060及拟用13384／13397监听。ps进程枚举被本会话权限阻止，因此不声称整机无MySQL进程，端口也未被预留，真正启动前仍核对冲突。没有读取密码或连接已有数据库。

| 项目 | 执行方案 |
| --- | --- |
| 程序与启动 | 通过Homebrew版本化路径分别调用mysqld，不切换全局默认mysql、不使用brew services注册常驻／开机服务。已核对本机brew install支持--skip-post-install；安装期跳过MySQL默认post-install，实例由本项目显式初始化，避免使用公式默认的共用var/mysql。Homebrew自身软件／依赖安装变更在执行时明确，不声称安装完全没有包管理影响。 |
| 数据与配置 | 8.4与9.7的datadir、配置、PID、日志、tmp分别独立，禁止同目录升级／交叉启动。活动InnoDB数据放本机专用临时目录，例如当时系统临时目录下按用户隔离的 `sqlaero-mysql-<uid>/`下版本子目录，避免把运行中的数据库文件放进本仓库目录；该目录是可重建运行状态，不是唯一成果保存位置。 |
| 通道 | 常规测试绑定本机回环，拟用TCP端口13384／13397；Unix socket使用同一专用目录下84.sock／97.sock等短路径，启动前核对实际长度和占用。IPv6及其他必要分支用相应受控配置验证。端口是计划值，不是当前已占用／已可连接地址。 |
| 隔离 | mysqld显式使用本项目独立配置，避免读入用户全局my.cnf；MySQL X等无关监听不启动。初始化账号仅负责本实例准备，产品测试用独立测试账号；证书／私钥与凭据放本地运行目录，不写入Git或系统信任库。 |
| 可重建 | 在现有测试目录保存精简配置、必要初始化SQL及调用说明；实际版本／产物／配置身份纳入现有唯一环境记录。使用mysqld、mysql、mysqladmin等成熟命令完成准备和受控关闭，不建设环境管理服务或重复台账。重建只处理明确归本任务的实例目录，不删除用户其他数据。 |
| 执行顺序 | 正式启动项目后，准备可与实现交错推进，例如复用构建等待时间；不增加子agent，也不提前启动驱动开发。功能验证按需使用两条目标线，正式性能测量按冻结规则控制当次运行实例及负载，避免无关实例启动／初始化污染采集。 |

[MySQL多实例文档](https://dev.mysql.com/doc/refman/9.7/en/multiple-servers.html)明确各实例的datadir、socket、port、PID及日志隔离；[Homebrew公式](https://github.com/Homebrew/homebrew-core/blob/HEAD/Formula/m/mysql@8.4.rb)也有独立测试目录、端口、socket及显式配置参数的成熟示例。具体启动配置按实际版本核验，不复制其空密码测试账户为本项目默认策略。

执行期就绪判定：安装／加载身份明确；本项目两套数据目录独立初始化；两版本分别真实完成TCP、Unix socket和必要TLS握手／查询；测试账号与配置可用；一次受控重建／重启恢复已记录数据与设置。该判定验证环境，不冒充新驱动已通过产品验收。当前完成的是只读核查和部署定案，尚未安装、初始化、启动或连接数据库；具体包安装／目录权限及连通性留获准实施时验证。

<a id="d13-q18"></a>
### D13-Q18 采用什么主类型检查器，怎样验证类型与文档？

**已确认：Pyright作为唯一主类型检查器，实际兼容版本在Q27前固定。** D12-Q14规定的导出、签名、可读写属性、None、重载、英文docstring、.pyi及装饰器签名／返回类型保真保持，不增加mypy为第二套强制验收。

采用精简消费示例，从实际安装的wheel读取.pyi／py.typed，核对合法调用、错误实参及类型推断，不靠源码树偶然可见而通过；[Pyright类型桩文档](https://github.com/microsoft/pyright/blob/main/docs/type-stubs.md)说明.pyi的接口职责及解析优先级。保留轻量实际编辑器悬浮核对，静态检查通过不能代替真实显示证据。工具仅用于开发验收，不增加产品运行期开销。

正确实例：经retry装饰的函数仍显示其原有参数和返回类型，合法调用通过，错误实参被检查器识别；实际安装环境中的悬浮提示与已定接口一致。当前未安装或运行检查器。

<a id="d13-q19"></a>
### D13-Q19 怎样把已确认规格落实为可执行薄片？

依Q25的P01–P08及R保持唯一72小时安排：先安装／构建最小通路，提前核实安全接线和完整编码路线；连接闭环后贯通参数化请求、原生结果与最终tuple；随实际依赖落地基础错误、状态和额度，再闭合完整事务／诊断／retry。模块的正确性、类型和文档随实现取得证据，不等末尾集中补写。

主窗口在正式执行计划中把近期工作拆为通常1–2小时的可交付薄片，记录依赖、目标预算、验收证据和局部停止范围；远期也保留成果和预算。P06取得完整正确基线后才进入深度优化，P07合格改进滚动进入当前最佳；P08保留实际分发和发布成本。阶段软额度可在总额内有据调配，不增加产品功能、不把单个配置失败升级为整项目停止。

<a id="d13-q20"></a>
### D13-Q20 具体覆盖和性能场景由谁整理，何时固定？

由主窗口按D12各题建立同一验收索引：执行计划第5／6节（历史出处 `../tasks/rust-sync-kernel/plan.md#5-必要验证覆盖与方法`）已列规格题号／真实分支、输入／规模／模式及实际调用边界，实施时补具体预期、环境和证据位置。功能覆盖首版已批准能力及真实错误边界，性能覆盖适用1／100／1000／10000、v23可同值比较的escape任务和新API自身基线；网络及CPU密集任务各按原口径判断。

具体代表组合随真实接口和可用基线整理，在正式采集前冻结；不预编场景总数、不乘全部参数笛卡尔积、不根据胜负删换输入。清单是主窗口的实施工作，不再要求用户逐场景投票；实际需要新增范围或改变验收时才集中说明。

<a id="d13-q21"></a>
### D13-Q21 性能判定的置信水平与相关样本怎样处理？

D12-Q19／Q20的配对倍率中位数、真实进程重复、收益／保护分档和全部合格快慢值保留均已确定。本题补实际统计方案，不重新设置统一离散度阈值，不用最小／最大值或均值区间替代主中位数的不确定性区间。

<a id="d13-q21-s01"></a>
#### D13-Q21-S01 逐场景区间采用多高的置信水平？

**已确认：逐场景采用95%双侧置信区间。** 结合D12要求的真实重复和充分性判断方向，作为可靠性与采集成本之间的起点。它表达在适用抽样假设下该区间构造方法的长期覆盖率目标，不是“本次结论95%必然正确”，也不保证全部场景联合达到95%。不据最终结果临时改成单侧、改置信度或更换估计量；不表示删除5%样本。D12的1%／5%保护门槛不变，置信水平与允许退步比例分别处理。

具体方法拟在计时外对全部合格配对组形成的主中位数做相关结构适用的重采样区间；真实进程周期／必要独立时间块作为整块处理，保留块内配对与顺序关系，不把内层n次调用或同进程组当作大量独立实验。新PID本身不是统计独立性的证明。周期数量、实际相关结构、区间算法／随机种子／重采样次数和充分性须在有界预试后、正式前一起冻结，方法失效或信息不足保持INCONCLUSIVE，不返回伪精确区间。

优先用已有成熟统计实现做少量适配，不开发统计框架；[SciPy bootstrap文档](https://docs.scipy.org/doc/scipy/reference/generated/scipy.stats.bootstrap.html)提供配对重采样、可配置置信水平和区间方法的公开能力，但默认逐观测重采样不能直接当作本项目的进程簇处理。其文档默认次数／方法不是本项目已定配置，当前不增加产品运行依赖或安装测试工具。统计重采样复用已采集记录，不代表重新调用escape同样多次，也不能代替不足的真实重复。

正式量、判定时点及可追加／完整替换路径预先固定；不反复查看区间再补到偶然通过。区间即使较宽，只要整体位于所需门槛允许的一侧并满足复现／充分性要求，就可按D12明确方向、披露幅度；区间横跨门槛或真实进程给出可信相反结论时仍为未明。当前置信水平已确认，实际采样量、方法及数值仍须按实施预算、校准与预试落实，不能冒充已冻结。

<a id="d13-q22"></a>
### D13-Q22 采样数值怎样在有界预试后冻结？

依D12-Q18／Q19／Q21，先核最小完整单元的输入、真实加载、边界、成组保存和读回，再有界校准计时分辨率／快照跨度及快慢双方的实际批长。预热、校准、预试和正式采集分记成本；用代表难易项确认整轮、必要修复及交付能装入余额，随后固定共同调用数、顺序槽、真实进程周期、正式配额、质量规则、区间算法／种子／重采样与判定时点。

数值由实际可测性和成本产生，不沿用旧r5或凭空设零切换、固定250ms／统一低离散度门槛；没有真实预试不标“已经冻结”。GC、输入准备、计时边界和任务工作量先按D12保持；改变冻结语义必须有已获授权的范围，不能借调参删掉自身成本。恢复范围和共同成本按Q23登记，已合格慢值和原失败保留。

<a id="d13-q23"></a>
### D13-Q23 有限诊断与采样恢复怎样授权？

**已确认：最终实施计划明确参数范围和共用额度后，主窗口在原总预算内自主执行有据的有限诊断／采样恢复，不反复请求普通小授权。** D12-Q21的原配置自动补缺、完整组提交、受影响场景完整替换、有效证据复用和局部停止作用域直接继承；性能／质量门槛保持，不能以授权调整为由挑胜负或无限补到PASS。

计划须列明可自主的共同批长／调用次数、平衡顺序槽／真实进程周期及必要短准备范围，共用恢复额度、触发证据、完整成本和退出条件；具体数值随Q25预算及必要预试落实，最终计划统一确认，不把政策批准冒充所有数值已经冻结。范围内执行前固定替换集、配置和身份，失败及更差结果保留；不任意改变GC、进程上下文或质量规则。

“最终计划统一确认”指核对已定政策及实际授权，不要求用户代定每个运行参数。权限具备后，主窗口按预试证据在已授权边界内登记／冻结普通数值，无新实质冲突不增加例行审批；超出真实授权或改变硬边界才提交决定。

高度自动化、减少打扰是本项目已确认执行要求：普通技术选择、已授权补缺与范围内恢复由主窗口完成，短等待、单worker时限或局部失败不自动要求用户说“继续”。按AGENTS.md统一自查规则，每30个有效经过分钟主动对照当前目标、计划和验收缺口，判断最近工作是否带来真实实现／验证进展、当前路径是否合理，以及测试／工具工作是否挤占核心推进和交付时间。发现偏离即在已授权边界内收敛、换方法或停止无效路径，并落实调整后简短汇报；不能只报数量、状态或推迟预计完成时间。汇报包含成果依据、方向判断、下一有限动作及预算，仍不构成例行审批；连续同因失败及时按有限诊断规则处理，不等固定周期或靠原样重跑碰运气。

仅在缺必要权限、需要改变功能／安全／验收硬边界、超出预授权范围或总预算不足等真实决定时集中提问，附事实、影响、成本及明确建议。等待某项决定时继续不受影响且已获授权的工作；已确认事项不因重启／续接／改名再问。不能以减少打扰为由默增预算、降标、扩功能、提前开发或发布；最终发布按Q26-S01由已获A08授权的主窗口代表维护者推送tag，不再要求第二次批准。

<a id="d13-q24"></a>
### D13-Q24 当前最佳、回退、证据和恢复点怎样保存？

已创建tasks/rust-sync-kernel/plan.md（历史出处 `../tasks/rust-sync-kernel/plan.md`）作为唯一执行计划／台账，包含32个稳定步骤、固定验收权重及预算、验证与采集／有限恢复安排；正式执行时原位记录实际合并区间、已用／余额、当前最佳及回退的源码／配置／产物身份、有效证据和下一动作。当前未启动实施，不能把计划创建当作产品验收。规格仍在本文件，核心原则仍在AGENTS.md，不复制第二份有效规则。

实际原始记录及报告按运行身份放`evidence/rust-sync-kernel/`，最终wheel／sdist放`dist/`；只是不同数据职责，不各自复制项目进度。暂停／中断在同一台账写清安全状态、进程／实例、已核实完整组、未决事项及准确计时，恢复直接沿用，不重复开发或无理由重测有效项。

本轮工作版本只保留一个当前最佳及必要回退，局部候选定向验证后及时采用／撤回；最终身份明确后按D12补受影响证据。Git操作、远端同步及发行另按集中授权核实，不能因写明路径就认为已创建文件、提交或发布。

<a id="d13-q25"></a>
### D13-Q25 总预算与可执行安排怎样落实？

**原首版项目采用72个有效经过小时，分配为62小时工作＋10小时未分配修复余量，现已结束。** 原预算建议已被本安排替换，不并存另一套有效总额。预算覆盖正式启动后的必要计划调整、核查、环境准备、实现、模块验证、基线、深度优化、有限恢复、最终验收、文档及已确认的首次实际发行；并行区间不重复累计。当时启动前审校及执行细节收口按C01单列；正式T0及实际区间已登记于原执行台账。下表保留原项目预算政策，不重置已用时间；当前审计修复的原24小时、有效区间及余额唯一见修复计划。

> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

范围保持已确认的完整sync首版：TCP／Unix、四种TLS模式及认证／密钥处理、12标量与list／tuple原生直写、扫描／位置绑定／合并分块、原生buffered结果／按需Python输出、列快照、会话／事务／超时、完整错误目录及独立retry，两目标MySQL、四版CPython、安装与类型文档及首次发行。现有规格、公开组件和experimental的有效读取经验直接复用；原首版已建立自己的runner及冻结成绩；旧实验计时不冒署新版本。当前修复仍以实际源码／产物及采样身份判定证据适用性。预算增加不扩大到async、NoGIL或延期平台。

| 阶段 | 交付成果 | 目标预算 | 必须包含的成本与完成点 |
| --- | --- | --- | --- |
| P01 | 最终计划、依赖／编码路线和环境准备 | 4小时 | 补齐启动前事实与依赖选择；获准实施后验证实际构建、安装通路和专用双实例。公开接口或编码路线确有冲突时尽早明确，不等完整实现后才发现 |
| P02 | 安全连接与协议闭环 | 10小时 | TCP／Unix、TLS／系统信任／密钥／认证、收发、初始化和关闭，包含适用正常／失败分支的模块验证及真实安全连接闭环 |
| P03 | 参数化执行、escape与批量处理 | 8小时 | 已定输入、严格编码／转义、位置扫描绑定、合并／回退／分块，连同正确性、精度及有决策价值的性能快测 |
| P04 | Rust结果、decode与列快照 | 6小时 | 原生缓冲／额度、值映射与七选项、tuple物化／读取原子性、Columns／ColumnInfo，包含必要输出／拥有关系检查 |
| P05 | 会话、事务、超时、错误与retry | 8小时 | 状态同步／必要确认、事务与主次错误、完整码表／枚举、诊断快照及独立retry，包含对应跨模块验证 |
| P06 | 完整功能基线及起点成绩 | 8小时 | 补齐两服务器线必要功能／安全证据；最小完整单元校准、预试及正式冻结；完成v23位置和自身API起点测量，保存基线／回退／身份 |
| P07 | 基于实测慢点的深度优化 | 10小时 | 选择实际热点、小范围改动、定向保护、采用或撤回；有效方法有据迁移，合格收益滚动进入当前最佳，所有触发的重验成本计入 |
| P08 | 最终保护、安装分发与交付 | 8小时 | 最终组合必要保护及核对；四版wheel和sdist实际构建／安装、类型／文档、Actions及首次GitHub／PyPI发行／安装核验，复用有效模块证据 |
| R | 未分配修复余量 | 10小时 | 用于已观察到的依赖／编码／安全接线、统计取证或构建分发缺口；全程按需调配，不是默认排在最后的一项任务，动用后转入具体步骤 |
| 合计 | 完整已定首版及交付 | 72小时 | 62小时工作安排，10小时未分配余量 |

各阶段按本表的最终额度安排；不保留已被72小时总额替代的建议预算或增量分配作为另一套指令。实现模块的原有直接路径继续复用，不把额度用于扩大功能、重复审查或重建测量／管理框架。

**依赖与检查点。** 先做可安装最小通路与符合D06的安全连接闭环，再打通参数化SQL→Rust结果→Python tuple，逐步补齐首版全部契约。基础错误类型、会话响应解析及资源拥有关系随其实际依赖提前落地，P05承担相关完整契约的闭合；阶段是预算归属，不表示之前不能写必要基础。模块文档／类型声明和定向测试随实现完成。P06冻结正确完整基线后才进入P07深度优化，P08针对同一最终组合及实际分发产物闭合必要验收，不把全部测试拖到最后。

多小时阶段在最终执行计划中拆为通常1–2小时、具有具体可交付结果的小步骤；快速优化实验在足够作决定的最小证据点就采用／撤回，不需要耗满工作包。每步保留稳定ID、原预算、实际区间、差额、有效证据、当前目标与下一动作。阶段时间是可调配软目标，单配置或候选停止后继续核算其他获准动作，不以某阶段次数／时间用完自动终止整个项目；72小时总额保持硬约束。

**优化与修复分配。** P07的10小时包含选点、改动、构建、定向测量及所需保护，不是额外获得10小时纯编码。按实测成本和价值优先推进原生读取／writer、批量执行、decode／物化或完整链路热点，不预设每个方向必须花满；无可靠收益、不可接受代价或无新信息就停止该路线。每次新候选先核算触发的全部重验和保存成本，验收可闭合才进入当前最佳，不能最后留下未决候选堆。95%逐场景区间、收益／1%或5%保护、正确性／精度及安全标准不变。

**交付预留和R。** 在开始可选优化前，必须保证剩余必要工作、按实际更新的P08成本及尚需修复空间能装入余额。阶段提前完成可在既定范围内调配节省时间，不能挤掉必要交付；R只按具体证据缺口和下一有限动作分配，不预先花在追加功能或无依据补测。分配出去的余量转入步骤后不重复保留；始终满足已用＋剩余安排＋未分配余量≤72小时。实际构建／采集成本偏离时即时纠偏并更新预测，不到最后才报告不足，也不默增预算。

Q19–Q24的具体步骤、必要覆盖、采集方法／预试范围、有限恢复及唯一台账／当前最佳／回退位置已纳入执行计划（历史出处 `../tasks/rust-sync-kernel/plan.md`）。本表只维护72小时阶段分配，不复制逐步台账。完整依赖图与逐编码静态路线按P01取得，实际编码实现及正式采样分别在后续对应步骤验证；预试前不冒称实际采样数值已经冻结。

**授权与计时状态。** 用户已确认C01：正式T0从明确启动实施时起算，启动后的规划、阅读、准备、构建、正常等待、测试、诊断、记录和交付全部计入72小时；本次启动前审校22分51秒及授权记录单列，不扣入正式总额。暂停及无独立推进的必要等待按既定口径排除，普通工具等待计入；续接不刷新已用和总额。实际T0、暂停区间及剩余预算唯一见执行台账第9节，不能从本章预算政策重新起算。

A01–A08及C02发布委托已明确批准，完整对象／动作／限制见集中授权记录（历史出处 `定稿复核与集中授权.md`）。上述原项目实施已实际启动和结束，记录不构成当前重新发行授权；任何后续任务按其当前授权、范围和真实平台权限执行。每30个有效经过分钟自查、纠偏并汇报，超时／重复失败及时检查。范围、安全、验收或总预算发生真实冲突才集中提交决定，不因授权而默增预算或降标。

<a id="d13-q26"></a>
### D13-Q26 最终交付以及GitHub／Actions／PyPI发布怎样落实？

**已确认的发布目标：本轮完整交付包含GitHub源码／版本发布、GitHub Actions自动构建分发产物，以及首次实际PyPI发行与安装核验。** 正式入口及说明来源归S01，alpha首发政策与当前候选归S02，完整交付终点归S03。本地origin指向https://github.com/AresJef/SQLAero.git，对应发行项目为PyPI的SQLAero／sqlaero；这只是已核对的目标身份，不证明当前会话具有写权限。原v0.2.0a1已实际构建并发行，原wheel验证顺序偏差及后补证据如实保留；下面保留当时的发布契约，不授权本轮重新上传或改写原tag。

工作流分工和产物规则如下，不在Q07重复维护另一套发布约定：

1. GitHub保存相应产品源码及workflow；同一发布版本固定源码、依赖、构建配置和目标身份。仓库范围与发布入口按实际项目落实，不擅自上传当前本地内容。
> 现已支持 CPython 3.14t/3.15t 自由线程构建，见[项目核心指令](../AGENTS.md)。

2. Actions按已确认支持矩阵启动构建任务，调用Maturin／Cargo。当前首版范围仍为macOS原生arm64及常规GIL版CPython 3.12–3.15；之后Linux／Windows／Intel等目标在实际支持和验收落实后扩展同一矩阵，不因CI能够编译就提前声明受支持。未来NoGIL按既定后续目标增加对应构建类别，当前不预建未使用任务。
3. 同一发布生成各目标wheel及一份完整必要源码的sdist。按明确清单包含新产品的源码、构建元数据、必要类型／资源及许可；不把experimental、冻结第三方参考或调研归档等非产品资料整份混入分发包。源码包须能按约定条件重新构建，不以GitHub默认源码压缩包代替已核对的sdist。
4. 对实际待发布产物完成D12及本题确定的安装／功能／类型等必要检查，汇总通过的同一产物后上传，不在发布阶段另建未验证二进制。具体CI验证覆盖沿已定门槛合理安排，不把共享runner成绩自动当正式性能证明，也不机械对每次提交重跑所有性能矩阵。
5. GitHub发布与PyPI发布使用同一版本及已核对产物身份；触发条件、失败处理和必要凭据权限须明确。发布能力需要一次实际工作流及发布／安装证据，不能只以生成YAML或本地Maturin命令存在判完成。

[Maturin分发指引](https://www.maturin.rs/distribution.html#github-actions)及[官方Action](https://github.com/PyO3/maturin-action)提供成熟接线；发布到PyPI复用成熟上传步骤，不自建协议。已确认采用[PyPI Trusted Publishing](https://docs.pypi.org/trusted-publishers/using-a-publisher/)，用GitHub OIDC及限定的发布job权限替代长期账号凭据；真实仓库／项目／workflow身份须在执行前配置并验证，不将生成模板的token默认值当定稿。Action和工具版本随最终组合固定。

后续核对真实发布时点、仓库／PyPI项目身份、所支持矩阵、产物检查和权限配置；GitHub／Actions／PyPI目标及S01已定政策不再重问。D12完整交付及真实验收要求保持，讨论不启动实施或外部写入。

<a id="d13-q26-s01"></a>
#### D13-Q26-S01 正式发布的触发、发布说明与自动执行规则

**已确认：主窗口已获A08授权，代表维护者推送本轮发布版本tag，GitHub Actions自动构建／检查，通过后自动发布GitHub Release及PyPI；发布说明采用每个版本一份Markdown，无第二次人工确认。** 版本号、tag及源码身份必须一致；正式发布以tag push为唯一触发源，不另以release published重复触发同一发行。首次版本政策和当前候选归S02，实际可用身份在发布前核实。

主窗口在发布前必要验收通过、实际权限和源码／版本／说明身份核对后，提交并推送本轮发布代码与说明，再把发行tag指向该提交；无需用户再次手动触发。说明文件按`docs/releases/<tag>.md`组织，例如S02当前候选v0.2.0a1对应docs/releases/v0.2.0a1.md。工作流取该tag所指的源码及说明，正式创建Release时通过成熟GitHub CLI的[--notes-file](https://cli.github.com/manual/gh_release_create)读取正文，标题使用相应发行名／版本。不以自动PR清单或tag简短信息覆盖作者所写正文，不建立额外说明生成框架。

固定流程：

1. 推送约定发布tag，启动单一发行工作流；核对tag／版本、实际源码、说明文件及冻结依赖／构建配置。
2. 按已承诺支持范围生成wheel和sdist，完成实际安装、功能／集成、类型及D12规定的必要发布检查。正式性能证据沿已定验收复用，普通共享runner的计时不能自动替代。
3. 所有必要检查通过，自动创建GitHub Release，填入Markdown正文并上传同一批已验产物，随后自动上传PyPI。发布job依赖必要检查全部成功，不配置第二次人工部署审批，维护者不必测试后再点一次批准。
4. Trusted Publishing／OIDC及限定发布job权限按实际项目身份接线；不存长期PyPI账号token。A06–A08的操作范围已获批准，实际账号／平台能力及本轮发布前置条件仍须验证；不能把已获授权当作已经接线或发布成功。
5. 构建或检查失败不进入正式发布步骤；PyPI实际接收成功后才报告该平台发布成功。GitHub与PyPI是两个外部系统，若前者完成而后者上传失败，如实报告部分完成，不重建另一份未验产物冒充原发行。

正确实例：采用S02候选版本时，作者将docs/releases/v0.2.0a1.md随代码提交，推送指向该提交的v0.2.0a1；Actions通过必要检查后，以该文件正文自动发布。任一必要测试失败则不发布PyPI，也不要求作者在成功路径再审批。当前只保存已确认规格，尚未创建说明文件、workflow、tag或产物。

<a id="d13-q26-s02"></a>
#### D13-Q26-S02 首个重构版本采用预发布还是正式版本标识？

**已确认：首个Rust重构发行采用alpha预发布标识，当前候选Python版本0.2.0a1。** 对应tag v0.2.0a1及docs/releases/v0.2.0a1.md；PyPI元数据与GitHub pre-release标识按同一逻辑版本一致表达。预发布用于明确新内核的初次公开阶段，不减少已约定功能、安全、精度、性能保护或交付验收，不借alpha名义发布未通过必要验收的候选。

2026-10-25核查[现有PyPI项目](https://pypi.org/project/SQLAero/)已有旧Cython派生版0.1.0a1；旧页面及其声明不是新Rust内核的设计或验收证据。实际项目权限与新版本可用性在发布前核实，不能重用旧发行身份。当前版本候选不代表已完成账号权限或可上传验证。

[Python版本规范](https://packaging.python.org/en/latest/specifications/version-specifiers/#pre-releases)规定a／b／rc预发布段；Rust／Python构建元数据按各自格式表达同一版本，不机械要求两个生态的字符串完全相同。后续根据实际验证和使用反馈推进正式版本，不在本轮预先增加下一版任务。

<a id="d13-q26-s03"></a>
#### D13-Q26-S03 首次实际发行是否纳入本轮完整交付？

**已确认：本地完整验收、Actions接线、首次实际GitHub／PyPI发行及发行包安装核验，一并纳入本轮完整交付。** Q25须预留实现、权限接线、真实工作流及上传／安装核验的完整成本；Q27统一核对后才启动，不以当前政策确认提前执行外部写入。

仓库／项目实际写入能力仍须核实，A06–A08及发布委托已经获准；最终由主窗口按S01推送本轮发行tag，成功路径没有第二次人工审批。只有实际发布／安装证据齐备才把发布目标记完成；发布前置条件或实际外部能力尚未满足时如实保留待发布状态，不把本地wheel交付或workflow文件存在冒充已验收自动发行。所需信息和权限集中一次说明，已确认身份不反复询问。

<a id="d13-q27"></a>
### D13-Q27 怎样完成启动前的统一核对？

按下列不同性质收口，不把所有未完成工作都交给用户，也不把已经授权当作实际能力或验收已经通过：

1. **已确认设计：** 直接继承D01–D12及本章已经确认的政策，不再开放同一问题。完整connect签名汇总在D02-Q03，其他接口和数值仍引用所属题目。
2. **主窗口技术核实：** 明确实际工具／系统版本、依赖／feature／许可组合、逐编码路线、TLS／密钥与JSON入口能力；核实GitHub／PyPI目标、版本可用性和当前账号实际权限。可由文档／源码确定的先做；依赖安装、构建或真实运行才能证明的列为准备阶段证据，不能声称已完成。
3. **执行安排：** 唯一执行计划（历史出处 `../tasks/rust-sync-kernel/plan.md`）已落实32个步骤、预算／100分必要验收、覆盖、工程接线、预试／恢复范围、当前最佳／回退及发行顺序；保留8小时最终验收／交付和10小时未分配修复余量。具体采样数值按Q21／Q22在P06真实预试后冻结，工具／完整依赖图和逐编码静态路线在P01核实；不是启动前凭空填数的用户决定。
4. **集中权限及分工：** 根据定稿复核与集中授权（历史出处 `定稿复核与集中授权.md`）沿用已批准C01／C02及A01–A08的对象、动作和限制；不重复询问同一许可，也不把本次授权本身当作正式启动。实际账号／工具能力不足时说明具体缺口。
5. **正式启动：** 有明确启动指令才登记T0并执行；全部必需准备在相关实施前取得证据。若确认后没有新实质冲突，不再增加一轮例行审批；真实权限缺失、硬边界变化或预算不足才集中报告，其他获准工作继续。

本题不以“清单存在”宣称就绪。具体依赖、编码或系统能力与原契约确有冲突时，先给事实、最小替代及成本；普通实现选择由主窗口负责，不能让用户逐个代做技术核实。

## 定稿核对与历史来源

本轮全量复核对象为AGENTS.md的十四条核心约束、D01–D13全部规格、首版排除索引及跨平台取证报告；具体修正、仍需核实的技术事项与集中授权见定稿复核与集中授权（历史出处 `定稿复核与集中授权.md`）。文档一致性检查不代替产品实现或实际验收。

历史仅保留回退入口：原始讨论快照（历史出处 `archive/D01-D12审校前快照-20261025.zip`）、首轮定稿快照（历史出处 `archive/D01-D12首轮定稿快照-20261025T190759.zip`）及本轮复核前快照（历史出处 `archive/讨论定稿全量复核前快照-20261026T000242.zip`）。过去审校的时间、内容哈希、题号数量和中途状态留在归档，不与当前规则并排作为执行要求。已确认的失败计数及ErrorInfo快照刷新规则分别由D08-Q22、D11-Q17-S02唯一维护。
