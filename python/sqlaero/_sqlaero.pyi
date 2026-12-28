"""Private native extension declarations."""

from collections.abc import AsyncIterator, Callable, Generator, Mapping
from datetime import datetime
from types import ModuleType
from typing import Any, Generic, Iterator, Literal, Never, Self, SupportsIndex, TypeAlias, TypeVar, final, overload
from .error_codes import SQLAeroErrorCode as SQLAeroErrorCode, MySQLErrorCode as MySQLErrorCode

_sqlfunc: ModuleType
_sqlintv: ModuleType
_sqltype: ModuleType

# Intervals share the native implementation but cannot fill ordinary scalar slots.
class _SQLFunction:
    def __reduce__(self) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...
    def __reduce_ex__(self, protocol: object, /) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...

class _SQLInterval:
    def __reduce__(self) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...
    def __reduce_ex__(self, protocol: object, /) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...

FunctionBase: TypeAlias = _SQLFunction
IntervalBase: TypeAlias = _SQLInterval

_CustomValueT = TypeVar("_CustomValueT")

@final
class CustomEscape(Generic[_CustomValueT]):
    """Convert one retained value to caller-supplied SQL text during text binding.

    Text execution and local previews call converter once per visited position
    with the original value. It must return a built-in str containing trusted
    SQL text. Use ordinary parameters for untrusted data. Native prepared
    execution rejects this wrapper before calling converter.

    Raises:
        ProgrammingError: Without ANSI_QUOTES, a fragment boundary joins a recognized
            _charset introducer directly to an opening double quote (65541).
    """
    def __init__(self, value: _CustomValueT,
                 converter: Callable[[_CustomValueT], str]) -> None:
        """Raises:
            TypeError: The converter is not callable.
        """
        ...
    @property
    def value(self) -> _CustomValueT: ...
    @property
    def converter(self) -> Callable[[_CustomValueT], str]: ...
    def __reduce__(self) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...
    def __reduce_ex__(self, protocol: object, /) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...

@final
class Column:
    """Reference one column, with separate optional qualifier components.

    A dot is part of the identifier. Pass table and database separately
    to qualify the column. A database qualifier requires a table qualifier.
    Use Column in SQL functions that accept a column or scalar expression.
    """
    @overload
    def __init__(self, name: str, *, table: None = None, database: None = None) -> None:
        """Raises:
            TypeError: Qualifiers must be strings or None.
            ValueError: A database lacks a table qualifier, or an identifier is empty or contains NUL.
        """
    @overload
    def __init__(self, name: str, *, table: str, database: str | None = None) -> None: ...
    def __reduce__(self) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...
    def __reduce_ex__(self, protocol: object, /) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...

@final
class JSON:
    """Wrap data as one lazy JSON text parameter.

    data and allow_nan are read-only; mutable contents may change between calls.
    Every Escape call serializes current contents, then applies the MySQL
    encoding and quoting. SQL determines server interpretation; this is not
    a SQL fragment or a native MySQL JSON parameter.

    allow_nan is an exact bool: True maps nonfinite float/Decimal to null;
    False raises ValueError. Real missing values remain null. Nested JSON
    wrappers are rejected. Keep mutable/provider storage stable during a call.
    During binding, request limits raise OperationalError (65538) and writer
    state failures raise InternalError (65547). Allocation raises MemoryError.
    Invalid Arrow UTF-8 raises ValueError with the byte offset.
    """
    def __new__(cls, data: object, *, allow_nan: bool = True) -> Self:
        """Raises:
            TypeError: allow_nan must be a bool.
        """
        ...
    @property
    def data(self) -> object:
        """Original read-only payload reference; underlying contents may change between calls."""
        ...
    @property
    def allow_nan(self) -> bool:
        """True maps nonfinite numbers to null; False raises ValueError."""
        ...
    def __reduce__(self) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...
    def __reduce_ex__(self, protocol: object, /) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...

def json_dumps(data: object, *, allow_nan: bool = True) -> bytes:
    """Return one complete compact UTF-8 JSON document as built-in bytes.

    Independent of Connection, SQL mode, SQL timeouts and packet quotas.
    allow_nan is an exact bool: True maps nonfinite float/Decimal to null;
    False raises ValueError. Real missing values remain null. Pass wrapped.data
    rather than a JSON wrapper. Subclasses use actual base storage.

    Decimal uses representation-preserving strings; temporal precision and
    array/object/table structure follow the documented target policy.
    Unsupported types raise TypeError; cycles, output depth and colliding keys
    raise ValueError; actual surrogate codepoints raise UnicodeEncodeError.
    Invalid Arrow UTF-8 raises ValueError with the byte offset. Local writer
    state failures raise RuntimeError and capacity or allocation failures raise
    MemoryError. The serializer creates no SQLAeroError.
    Original source/signal exceptions propagate; no partial document is returned.

    Keep mutable/provider storage stable. Native work checks signals
    cooperatively; necessary public source/ownership calls can be atomic.

    Raises:
        TypeError: A value is unsupported or allow_nan is not a bool.
        ValueError: Input violates the numeric, depth, key or UTF-8 policy.
        UnicodeEncodeError: A string contains a surrogate.
        RuntimeError: The local writer enters an invalid state.
        MemoryError: Capacity or allocation fails.
    """
    ...

@final
class ColumnInfo:
    """Immutable metadata for one column at its original result position."""
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    @property
    def index(self) -> int:
        """Zero-based original column position."""
        ...
    @property
    def key(self) -> str:
        """Unique exact lookup key; preparing it preserves original labels."""
        ...
    @property
    def name(self) -> str:
        """Actual query label including AS aliases and duplicates."""
        ...
    @property
    def original_name(self) -> str | None:
        """Original source column name when reported."""
        ...
    @property
    def table(self) -> str | None:
        """Query-visible source table or alias when reported."""
        ...
    @property
    def original_table(self) -> str | None:
        """Original physical table when reported."""
        ...
    @property
    def database(self) -> str | None:
        """Reported source schema or database."""
        ...
    @property
    def type_code(self) -> int:
        """Actual MySQL protocol field type, including unknown codes."""
        ...
    @property
    def type_name(self) -> str | None:
        """Known protocol type name, without reconstructing source DDL."""
        ...
    @property
    def column_length(self) -> int:
        """Server-declared display bytes; not characters or actual row size."""
        ...
    @property
    def precision(self) -> int | None:
        """Reliable Decimal precision, otherwise None."""
        ...
    @property
    def scale(self) -> int | None:
        """Applicable numeric fractional digits, otherwise None."""
        ...
    @property
    def is_unsigned(self) -> bool:
        """Whether UNSIGNED_FLAG applies to this numeric type."""
        ...
    @property
    def is_zerofill(self) -> bool:
        """Whether ZEROFILL_FLAG applies to this numeric type."""
        ...
    @property
    def fractional_seconds_precision(self) -> int | None:
        """Declared temporal fractional digits, or None."""
        ...
    @property
    def collation_id(self) -> int:
        """Actual protocol character_set/collation ID."""
        ...
    @property
    def collation_name(self) -> str | None:
        """Catalog collation name, or None for an unknown ID."""
        ...
    @property
    def charset_name(self) -> str | None:
        """Catalog charset name for this collation, or None."""
        ...
    @property
    def is_binary_string(self) -> bool:
        """Binary-encoded string family; textual _bin collations stay text."""
        ...
    @property
    def is_enum(self) -> bool:
        """Whether the actual protocol type or flags report ENUM."""
        ...
    @property
    def is_set(self) -> bool:
        """Whether the actual protocol type or flags report SET."""
        ...
    @property
    def is_nullable(self) -> bool:
        """Inverse of the server's NOT_NULL_FLAG."""
        ...
    @property
    def is_auto_increment(self) -> bool:
        """Whether AUTO_INCREMENT_FLAG is set."""
        ...
    @property
    def is_primary_key_part(self) -> bool:
        """Reported primary-key membership."""
        ...
    @property
    def is_unique_key_part(self) -> bool:
        """Reported unique-index membership, not per-column uniqueness."""
        ...
    @property
    def is_non_unique_key_part(self) -> bool:
        """Reported ordinary-index membership."""
        ...
    @property
    def flags(self) -> int:
        """Actual raw MySQL column flag bits."""
        ...
    @property
    def decimals(self) -> int:
        """Actual raw decimals/fractional-second byte."""
        ...
    @property
    def catalog(self) -> str:
        """Validated protocol catalog, def."""
        ...
    def __reduce__(self) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...
    def __reduce_ex__(self, protocol: object, /) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...

@final
class Columns:
    """Immutable ordered column metadata with exact unique-key lookup.

    A bool index or slice start, stop or step raises TypeError.
    """
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    def __len__(self) -> int: ...
    def __iter__(self) -> Iterator[ColumnInfo]:
        """Keep the columns alive and materialize each item on demand.

        Raises:
            MemoryError: An iterator or column could not be allocated.
        """
        ...
    @overload
    def __getitem__(self, key: int | str) -> ColumnInfo:
        """Raises:
            TypeError: The key or a slice component has an invalid type.
            IndexError: An integer index is outside the result.
            KeyError: A column key does not exist.
            ValueError: A slice step is zero.
        """
    @overload
    def __getitem__(self, key: slice) -> tuple[ColumnInfo, ...]: ...
    @property
    def names(self) -> tuple[str, ...]:
        """Ordered actual labels, preserving duplicates; cached once."""
        ...
    @property
    def keys(self) -> tuple[str, ...]:
        """Ordered unique access labels, generated only when requested."""
        ...
    def __reduce__(self) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...
    def __reduce_ex__(self, protocol: object, /) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...

Description = tuple[tuple[str, int, None, None, int | None, int | None, bool], ...]

class SQLAeroError(Exception):
    """Base exception with immutable message/code/source and lazy diagnostics.

    Omit message for args == () or pass an empty string for args == ('',).
    Read-only args excludes both keyword-only fields. An integer code excludes
    bool. The source flag accepts only bool or None. Invalid, unknown or
    duplicate keywords raise TypeError.
    """
    # BaseException declares a writable field. The native descriptor is read-only.
    args: tuple[str] | tuple[()]
    def __init__(self, message: str = '', *, code: int | None = None,
                 is_server_error: bool | None = None) -> None:
        """Raises:
            TypeError: A message, code or source flag has the wrong type.
        """
        ...
    @property
    def message(self) -> str: ...
    @property
    def code(self) -> int | None: ...
    @property
    def is_server_error(self) -> bool | None: ...
    @property
    def error_info(self) -> ErrorInfo:
        """Return a cached immutable snapshot; library-added facts refresh it.

        Previously returned snapshots remain unchanged. No server request is sent.
        """
        ...

@final
class ErrorInfo:
    """Read-only captured error facts, neither raisable nor constructible.

    Each node retains its own additional_errors. Shared causes and cycles
    survive capture. A secondary capture failure can leave a minimal leaf.
    """
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    @property
    def stage(self) -> str | None:
        """Actual handling stage, or None when unrecorded."""
        ...
    @property
    def exception_type(self) -> type[BaseException] | None:
        """Actual Python class; None for a pure Rust source node."""
        ...
    @property
    def native_type(self) -> str | None:
        """Reliable native type name, not a stable matching key."""
        ...
    @property
    def message(self) -> str:
        """Frozen original node message."""
        ...
    @property
    def code(self) -> int | None:
        """Actual library code belonging to this node alone."""
        ...
    @property
    def os_errno(self) -> int | None:
        """Actual OS number of this node, never inferred from text."""
        ...
    @property
    def is_server_error(self) -> bool | None:
        """Declared library origin; external/native nodes may be None."""
        ...
    @property
    def cause(self) -> ErrorInfo | None:
        """Actual explicit/native cause, preserving shared and cyclic edges."""
        ...
    @property
    def context(self) -> ErrorInfo | None:
        """Actual Python background, even when suppressed from display."""
        ...
    @property
    def suppress_context(self) -> bool:
        """Original Python implicit-context display suppression."""
        ...
    @property
    def traceback(self) -> str | None:
        """Lazily formatted captured stack/chain; no live frames are retained."""
        ...
    @property
    def notes(self) -> tuple[str, ...]:
        """Frozen ordered notes, unaffected by later exception changes."""
        ...
    @property
    def additional_errors(self) -> tuple[ErrorInfo, ...]:
        """Independent later failures in actual order, cached as a tuple."""
        ...

class InterfaceError(SQLAeroError):
    """Invalid client interface or session state."""
class InterfaceBusyError(InterfaceError):
    """An operation already owns the connection or cursor."""
class DatabaseError(SQLAeroError):
    """Base class for database and data-processing failures."""
class DataError(DatabaseError):
    """A supported value violates the data representation contract."""
class OperationalError(DatabaseError):
    """A transport, resource or operational failure."""
class OperationalTimeoutError(OperationalError):
    """A declared connection, operation or network deadline expired."""
class IntegrityError(DatabaseError):
    """A database integrity constraint was violated."""
class InternalError(DatabaseError):
    """A reliably identified internal driver or server condition failed."""
class ProgrammingError(DatabaseError):
    """A SQL command or binding contract was rejected."""
class NotSupportedError(DatabaseError):
    """An explicitly unsupported capability was requested."""
class SQLAeroWarning(Warning):
    """SQLAero's independent warning category."""

def _parse_size(value: str) -> int:
    """Parse a textual byte count using the shared native configuration parser."""
    ...
def _decode_json(data: bytes) -> Any:
    """Decode one complete JSON value with strict native numeric checks."""
    ...
def _encode_scalar(data: object, *, utc_confirmed: bool = True,
                   limit: int = 67108864, charset: str | None = None,
                   no_backslash: bool = False) -> bytes:
    """Exercise the real native scalar reader and SQL writer."""
    ...
def _encode_native_scalar(data: object, *, utc_confirmed: bool = True,
                          limit: int = 67108864, charset: str | None = None,
                          no_backslash: bool = False) -> bytes:
    """Exercise the production shared scalar contract through its SQL sink."""
    ...
def _encode_native_rows(data: object, *, many: bool = False, itemize: bool = True,
                       charset: str | None = None, no_backslash: bool = False) -> list[bytes]:
    """Observe each actual native parameter row without sending a request."""
    ...
def _escape_projection(data: object, *, many: bool = False, itemize: bool = True,
                       charset: str | None = None,
                       no_backslash: bool = False) -> str | tuple[str, ...] | list[str | tuple[str, ...]]:
    """Observe the real auxiliary projection; this is a private test boundary."""
    ...
@final
class _EncodedValue:
    """Own native diagnostic output without constructing Python SQL text."""
    def __len__(self) -> int: ...
    def to_bytes(self) -> bytes:
        """Copy bytes for an untimed output check."""
        ...
def _encode_value(data: object, *, no_backslash: bool = False) -> _EncodedValue:
    """Measure the production value visitor; SQL binding is a separate task."""
    ...
@final
class _ValueEncoder:
    """Retain prepared type and charset state for the production value visitor."""
    def encode(self, data: object) -> _EncodedValue: ...
    def encode_json(self, data: object, *, allow_nan: bool = True) -> _EncodedValue:
        """Measure JSON to a Rust owner, independently of SQL configuration."""
        ...
def _prepare_encoder(*, no_backslash: bool = False) -> _ValueEncoder:
    """Prepare the same immutable context used outside production traversal."""
    ...
def _decode_text(data: bytes, *, charset: str = "utf8mb4") -> str:
    """Exercise the native strict byte-to-Unicode conversion route."""
    ...
def _bind_sql(sql: str, args: object, *, many: bool = False,
              itemize: bool = True, charset: str | None = None,
              no_backslash: bool = False, ansi_quotes: bool = False,
              timeout_ns: int | None = None, limit: int = 67108864) -> list[bytes]:
    """Return actual COM_QUERY payloads from the incremental native binder."""
    ...

def _decode_field(type_code: int, data: bytes | None, *, collation_id: int = 255,
                  flags: int = 0, length: int = 0, decode_json: bool = False,
                  decode_set: bool = False, decode_bit: bool = False,
                  use_decimal: bool = True, use_timedelta: bool = True,
                  decode_text_strict: bool = True, decode_date_strict: bool = True) -> object:
    """Exercise the prepared native output action for real column metadata."""
    ...

def _decode_binary_field(type_code: int, data: bytes | None, *, collation_id: int = 255,
                         flags: int = 0, length: int = 0, decimals: int = 0,
                         decode_json: bool = False, decode_set: bool = False,
                         decode_bit: bool = False, use_decimal: bool = True,
                         use_timedelta: bool = True, decode_text_strict: bool = True,
                         decode_date_strict: bool = True) -> object:
    """Exercise the production binary field interpreter and final output policies."""
    ...

@final
class _Rows:
    """Private production buffered read component; Cursor embeds it in Rust."""
    def fetchone(self) -> tuple[object, ...] | None: ...
    def fetchmany(self, size: int | None = None) -> tuple[tuple[object, ...], ...]: ...
    def fetchall(self) -> tuple[tuple[object, ...], ...]: ...
    def close(self) -> None: ...
    def __iter__(self) -> _Rows: ...
    def __next__(self) -> tuple[object, ...]: ...
    @property
    def position(self) -> int: ...
    @property
    def closed(self) -> bool: ...
    @property
    def names(self) -> tuple[str, ...]: ...
    @property
    def columns(self) -> Columns: ...
    @property
    def description(self) -> Description | None: ...

def _rows_from_packets(packets: list[bytes], *, name_collation_id: int = 255,
                      decode_json: bool = False, decode_set: bool = False,
                      decode_bit: bool = False, use_decimal: bool = True,
                      use_timedelta: bool = True, decode_text_strict: bool = True,
                      decode_date_strict: bool = True) -> _Rows:
    """Load complete protocol packets into the same native buffered reader."""
    ...

from . import typing as _typing
from .typing import _ArrayInput  # pyright: ignore[reportPrivateUsage]
from .typing import EscapeInput as EscapeInput, PathInput as PathInput
from types import TracebackType

@final
class SSL:
    """Immutable native TLS configuration and construction-time PEM snapshot.

    ca_file, ca_dir and ca_data are mutually exclusive. CA bundles contain only
    CERTIFICATE sections; ordinary explanation text and comments are allowed.
    ca_mode None/replace uses custom roots alone when present; append combines
    custom roots with actual system trust. Unavailable system trust does not
    silently become custom-only validation. ca_mode does not itself enable TLS.

    cert_file/cert_data and key_file/key_data are independently exclusive, and
    certificate and key must be supplied together. Their sources may be mixed.
    Data arguments are PEM str/bytes, without path or DER guessing. Encrypted
    PKCS#8 keys use key_password and the existing native identity preparation.

    Version bounds are validated even with DISABLED mode, without enabling TLS.
    Explicit custom file/directory contents are saved during construction and
    are not reloaded. System trust follows native platform semantics.
    """
    def __init__(self, *, mode: Literal["DISABLED", "REQUIRED", "VERIFY_CA", "VERIFY_IDENTITY"] | None = None,
                 min_tls_version: Literal["TLSv1.2", "TLSv1.3"] | None = None,
                 max_tls_version: Literal["TLSv1.2", "TLSv1.3"] | None = None,
                 ca_file: PathInput | None = None,
                 ca_dir: PathInput | None = None,
                 ca_data: str | bytes | None = None,
                 ca_mode: Literal["replace", "append"] | None = None,
                 cert_file: PathInput | None = None,
                 cert_data: str | bytes | None = None,
                 key_file: PathInput | None = None,
                 key_data: str | bytes | None = None,
                 key_password: str | None = None,
                 server_name: str | None = None) -> None:
        """Raises:
            TypeError: A TLS option has the wrong type.
            ValueError: A token, version range, identity or trust configuration is invalid.
            OSError: A certificate, key or CA file cannot be read.
        """
        ...
    @property
    def min_tls_version(self) -> Literal["TLSv1.2", "TLSv1.3"]:
        """Normalized configured minimum; None input resolves to TLSv1.2.

        Read-only configuration, independent of any negotiated connection.
        """
        ...
    @property
    def max_tls_version(self) -> Literal["TLSv1.2", "TLSv1.3"] | None:
        """Read-only extra configured maximum, or None when no extra cap applies.

        None is not replaced with a negotiated version or a claimed TLSv1.3 cap.
        """
        ...
    def __repr__(self) -> str: ...


@final
class TLSInfo:
    """Read-only owned facts for an actual TLS connection, created internally.

    This object is not SSL configuration. It remains usable after Connection
    close or disposal; reading or displaying it performs no SQL or network I/O.
    """
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    @property
    def mode(self) -> Literal["REQUIRED", "VERIFY_CA", "VERIFY_IDENTITY"]:
        """Resolved policy actually used by this TLS connection."""
        ...
    @property
    def min_version(self) -> Literal["TLSv1.2", "TLSv1.3"]:
        """Normalized configured minimum, independent of the negotiated result."""
        ...
    @property
    def max_version(self) -> Literal["TLSv1.2", "TLSv1.3"] | None:
        """Extra configured maximum, or None when no extra maximum was selected."""
        ...
    @property
    def server_name(self) -> str | None:
        """Effective native DNS/IP target, or None for an unnamed Unix target.

        The verification guarantees follow mode; REQUIRED does not authenticate
        the peer's CA or name. Unix does not borrow the TCP host as its identity.
        """
        ...
    @property
    def version(self) -> Literal["TLSv1.2", "TLSv1.3"]:
        """Actual negotiated TLS protocol version."""
        ...
    @property
    def cipher(self) -> str:
        """Actual cipher suite's canonical IANA name."""
        ...
    @property
    def cipher_id(self) -> int:
        """Exact negotiated 16-bit cipher suite number, in 0..65535."""
        ...
    @property
    def session_reused(self) -> bool:
        """True only when the native TLS engine reports a resumed handshake."""
        ...
    @property
    def peer_certificates(self) -> tuple[TLSCertificate, ...]:
        """Immutable saved peer-sent certificate chain, in original order.

        This is the peer identity, not the verifier's constructed trust path.
        Each certificate can outlive this TLSInfo and its original Connection.
        """
        ...
    def __str__(self) -> str:
        """Multiline basic facts with a certificate-count summary, without parsing details."""
        ...
    def __repr__(self) -> str:
        """Compact basic facts and certificate count, without parsing certificate details."""
        ...
    def __reduce__(self) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...
    def __reduce_ex__(self, protocol: object, /) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...


@final
class TLSCertificate:
    """One independently owned, read-only peer certificate, created internally.

    Structured metadata is prepared only when a detail is requested. A content
    failure affects dependent properties; raw exports and SHA-256 remain
    independent of detail parsing. Native content failures raise DataError with
    TLS_CERTIFICATE_CONTENT; MemoryError and control exceptions keep their types.
    The original peer bytes remain usable after its TLSInfo/Connection is gone.

    Raises:
        TypeError: Pickling this native object is unsupported.
        DataError: A requested certificate detail has invalid content (65555).
    """
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    @property
    def subject(self) -> str:
        """Complete Subject DN with quoted, escaped decoded attribute values."""
        ...
    @property
    def issuer(self) -> str:
        """Complete Issuer DN, using the same display convention as subject."""
        ...
    @property
    def serial_number(self) -> int:
        """Exact ASN.1 serial INTEGER as an arbitrary-precision Python int."""
        ...
    @property
    def version(self) -> int:
        """Human X.509 version number; v3 is 3, independent of TLS version."""
        ...
    @property
    def not_before(self) -> datetime:
        """Absolute validity start as a timezone-aware datetime with timezone.utc."""
        ...
    @property
    def not_after(self) -> datetime:
        """Absolute validity end as a timezone-aware datetime with timezone.utc."""
        ...
    @property
    def dns_names(self) -> tuple[str, ...]:
        """SAN DNS names in original order, including duplicates and wildcard text.

        Missing DNS names give (); malformed dependent content raises DataError.
        """
        ...
    @property
    def ip_addresses(self) -> tuple[str, ...]:
        """Canonical SAN IPv4/IPv6 strings in original order, including duplicates.

        Missing IP addresses give (); malformed dependent content raises DataError.
        """
        ...
    @property
    def is_ca(self) -> bool:
        """The basicConstraints CA bit; absent is False, malformed raises DataError."""
        ...
    @property
    def signature_algorithm_oid(self) -> str:
        """Outer certificate signature algorithm's exact dotted-decimal OID."""
        ...
    @property
    def public_key_algorithm_oid(self) -> str:
        """SubjectPublicKeyInfo algorithm's exact dotted-decimal OID."""
        ...
    @property
    def fingerprint_sha256(self) -> str:
        """SHA-256 of original DER as 64 lowercase hex digits, computed lazily."""
        ...
    def to_der(self) -> bytes:
        """Return exact original peer DER, without requiring successful detail parsing.

        Raises:
            MemoryError: The certificate export cannot be allocated.
        """
        ...
    def to_pem(self) -> str:
        """Encode original DER as CERTIFICATE PEM: LF, 64-column Base64, final LF.

        Raises:
            MemoryError: The certificate export cannot be allocated.
        """
        ...
    def __str__(self) -> str:
        """Multiline twelve-field display; deterministic content failures use markers.

        Explicit display may parse details and compute the fingerprint, without
        expanding PEM. Multi-entry DNS/IP collections show their total count
        and complete-property name; empty or single-entry tuples remain exact.
        Resource and control exceptions propagate unchanged.
        """
        ...
    def __repr__(self) -> str:
        """Compact twelve-field display, with the same DNS/IP collection summaries."""
        ...
    def __reduce__(self) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...
    def __reduce_ex__(self, protocol: object, /) -> Never:
        """Raises:
            TypeError: This object cannot be pickled.
        """
        ...

_Algorithm: TypeAlias = Literal["zstd", "zlib", "uncompressed"]
_Algorithms: TypeAlias = _Algorithm | list[_Algorithm] | tuple[_Algorithm, ...]

@final
class Compression:
    """Immutable reusable compression permissions.

    Configuring permissions does not establish a negotiated connection.

    Omission permits only uncompressed transport. Supply a single lowercase
    algorithm or a nonempty list or tuple of algorithms. Duplicate names
    collapse into a permission set with no priority order. Explicit None is invalid.
    zstd_compression_level defaults to 3 and requires an int other than bool
    in 1..22 even when zstd is absent. SQLAero reads the stored integer
    value of subclasses without calling conversion hooks. The getter returns
    None when zstd is not permitted.
    """
    def __init__(self, *, algorithms: _Algorithms = "uncompressed",
                 zstd_compression_level: int = 3) -> None:
        """Raises:
            TypeError: Algorithms is None or a carrier, element or level has the wrong type.
            ValueError: The algorithm list is empty, a name is unknown or the level is outside 1..22.
        """
        ...
    @property
    def algorithms(self) -> tuple[_Algorithm, ...]:
        """Cached canonical permissions, or the single actual snapshot algorithm."""
        ...
    @property
    def zstd_compression_level(self) -> int | None:
        """Saved/applicable zstd level; None when algorithms does not contain zstd."""
        ...
    def __str__(self) -> str: ...
    def __repr__(self) -> str: ...

_SingleT = TypeVar("_SingleT", covariant=True)
_BatchT = TypeVar("_BatchT", covariant=True)
_ExecutionCountT = TypeVar("_ExecutionCountT", bound=int | None, covariant=True)
_CursorT = TypeVar("_CursorT", bound="_CursorCore[Any, Any, Any]", covariant=True)
_TupleFactory: TypeAlias = type[Cursor] | type[AsyncCursor] | type[SSCursor] | type[AsyncSSCursor] | type[tuple[Any, ...]] | None
_TupleBufferedFactory: TypeAlias = type[Cursor] | type[AsyncCursor] | type[tuple[Any, ...]] | None
_DictFactory: TypeAlias = type[DictCursor] | type[AsyncDictCursor] | type[SSDictCursor] | type[AsyncSSDictCursor] | type[dict[Any, Any]]
_DictBufferedFactory: TypeAlias = type[DictCursor] | type[AsyncDictCursor] | type[dict[Any, Any]]
_ArrowBufferedFactory: TypeAlias = type[ArrowCursor] | type[AsyncArrowCursor] | _typing.ArrowCursorSelector
_ArrowFactory: TypeAlias = _ArrowBufferedFactory | type[SSArrowCursor] | type[AsyncSSArrowCursor]
_PandasBufferedFactory: TypeAlias = type[PandasCursor] | type[AsyncPandasCursor] | _typing.PandasCursorSelector
_PandasFactory: TypeAlias = _PandasBufferedFactory | type[SSPandasCursor] | type[AsyncSSPandasCursor]
_PolarsBufferedFactory: TypeAlias = type[PolarsCursor] | type[AsyncPolarsCursor] | _typing.PolarsCursorSelector
_PolarsFactory: TypeAlias = _PolarsBufferedFactory | type[SSPolarsCursor] | type[AsyncSSPolarsCursor]

@final
class PoolStats:
    """Immutable point-in-time pool counters.

    Raises:
        TypeError: Pool statistics cannot be pickled.
    """
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    @property
    def total(self) -> int: ...
    @property
    def idle(self) -> int: ...
    @property
    def in_use(self) -> int: ...
    @property
    def connecting(self) -> int: ...
    @property
    def waiting(self) -> int:
        """Queued acquisitions only. Warmup followers share the limit but are excluded."""
        ...
    @property
    def acquires(self) -> int: ...
    @property
    def waits(self) -> int: ...
    @property
    def wait_seconds(self) -> float: ...
    @property
    def timeouts(self) -> int: ...
    @property
    def rejections(self) -> int: ...
    @property
    def cancellations(self) -> int: ...
    @property
    def connects(self) -> int: ...
    @property
    def connect_errors(self) -> int: ...
    @property
    def resets(self) -> int: ...
    @property
    def discards(self) -> int: ...
    @property
    def expirations(self) -> int: ...
    @property
    def leaks(self) -> int: ...

@final
class Pool:
    """A synchronous pool with lazy checkout and optional explicit warmup.

    Raises:
        TypeError: Pickling this native object is unsupported.
    """
    def __new__(cls, options: ConnectOptions, /, *, min_size: int = 1, max_size: int = 10,
                acquire_timeout: int | float | None = 30, max_idle_time: int | float | None = 600,
                max_lifetime: int | float | None = 3600, max_waiting: int | None = 1000) -> Self:
        """max_size accepts 1 through 65535. max_waiting defaults to 1000 and accepts
        0 through 65535 or None for unlimited waiting. Zero forbids queuing.
        Waiting acquisitions and followers of an active open share this limit.

        Raises:
            TypeError: Options or limits have the wrong type, including boolean sizes.
            ValueError: A limit is out of range or min_size exceeds max_size.
        """
        ...
    @property
    def options(self) -> ConnectOptions: ...
    @property
    def min_size(self) -> int: ...
    @property
    def max_size(self) -> int: ...
    @property
    def max_waiting(self) -> int | None: ...
    @property
    def closed(self) -> bool: ...
    @property
    def acquire_timeout(self) -> int | float | None: ...
    @property
    def max_idle_time(self) -> int | float | None: ...
    @property
    def max_lifetime(self) -> int | float | None: ...
    def open(self) -> None:
        """Concurrent callers follow one warmup. A rejected follower increments rejections.

        Raises:
            InterfaceError: The pool is closed or unavailable (65559).
            OperationalError: Queued acquisitions and warmup followers reach max_waiting (65558).
            OperationalError: Transport fails during connection setup (65548).
            NotSupportedError: The MySQL server version or a required feature is unsupported (65551).
            OperationalTimeoutError: A warmup connection reaches connect_timeout (65552).
            DatabaseError: Warmup cannot establish a session.
        """
        ...
    def close(self) -> None:
        """Raises:
            InternalError: Native session ownership is inconsistent (65547).
        """
        ...
    def acquire(self) -> Connection:
        """Raises:
            InterfaceError: The pool is closed or unavailable (65559).
            OperationalError: Queued acquisitions and warmup followers reach max_waiting (65558).
            OperationalError: Transport fails during connection setup (65548).
            NotSupportedError: The MySQL server version or a required feature is unsupported (65551).
            OperationalTimeoutError: A new connection reaches its connect_timeout first (65552)
                or the overall checkout reaches acquire_timeout first (65557).
            DatabaseError: A new session cannot be established.
        """
        ...
    def transaction(self) -> _PoolTransaction:
        """Create a scope now. Pool closure is checked on context entry, before checkout.

        Raises:
            InterfaceError: Entering the scope on a closed pool fails (65559).
        """
        ...
    def stats(self) -> PoolStats:
        """Raises:
            MemoryError: The snapshot cannot be allocated.
        """
        ...
    def __enter__(self) -> Self:
        """Concurrent callers follow one warmup. A rejected follower increments rejections.

        Raises:
            InterfaceError: The pool is closed or unavailable (65559).
            OperationalError: Queued acquisitions and warmup followers reach max_waiting (65558).
            OperationalError: Transport fails during connection setup (65548).
            NotSupportedError: The MySQL server version or a required feature is unsupported (65551).
            OperationalTimeoutError: A warmup connection reaches connect_timeout (65552).
            DatabaseError: Warmup cannot establish a session.
        """
        ...
    def __exit__(self, typ: object, value: object, traceback: object, /) -> None:
        """Raises:
            InternalError: Native session ownership is inconsistent (65547).
        """
        ...

@final
class _PoolTransaction:
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    def __enter__(self) -> Connection:
        """Raises:
            InterfaceError: The pool is closed or unavailable (65559).
            OperationalError: Queued acquisitions and warmup followers reach max_waiting (65558).
            OperationalError: Transport fails during connection setup (65548).
            NotSupportedError: The MySQL server version or a required feature is unsupported (65551).
            OperationalTimeoutError: A new connection reaches its connect_timeout first (65552)
                or the overall checkout reaches acquire_timeout first (65557).
            DatabaseError: A new session cannot be established.
            OperationalError: After sending, transport I/O fails (65548) or the response
                violates the packet protocol (65539).
            DatabaseError: Starting the transaction fails.
        """
        ...
    def __exit__(self, typ: object, value: object, traceback: object, /) -> bool:
        """Raises:
            OperationalError: During settlement or cleanup, transport fails (65548) or a
                response is malformed (65539) and no earlier error takes precedence.
            DatabaseError: Settlement or cleanup fails without an earlier primary error.
            InterfaceBusyError: Another operation owns the requested resource (65546).
        """
        ...


@final
class Connection:
    """Fully initialized synchronous MySQL connection. Commands share one native
    wire owner; buffered Cursor reads retain independent local ownership.

    Raises:
        TypeError: Pickling this native object is unsupported.
        InterfaceBusyError: Another operation owns the requested resource (65546).
        InterfaceError: The current session state forbids this operation (65537).
        InternalError: A poisoned session lock prevents safe reuse (65547).
    """
    def schedule_close(self) -> None:
        """Mark this connection for disposal when returned. Closed connections are unchanged.

        Raises:
            TypeError: An argument was supplied to this parameterless method.
        """
        ...
    @property
    def close_scheduled(self) -> bool: ...
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    @overload
    def cursor(self, cursor: _TupleFactory = None, *, streaming: Literal[True],
                   prepared: bool = False) -> SSCursor:
        """Create a cursor without sending SQL. Decode defaults are copied now. Later
        changes to the connection leave this cursor unchanged.

        Choose None (tuple rows), tuple, dict, a built-in SQLAero cursor class or the
        exact already imported pyarrow.Table, pandas.DataFrame or polars.DataFrame
        class. Selection imports no packages. streaming=None preserves the class mode
        (buffered by default). An exact bool selects streaming (True) or buffered
        (False) within the format. prepared requires an exact bool and fixes the
        cursor protocol to prepared (True) or text (False). Execution loads required
        packages on demand and checks minimum versions before sending SQL.

        Raises:
            TypeError: The selector, streaming flag or prepared flag is invalid.
            InterfaceError: The connection is closed (65537).
        """
        ...
    @overload
    def cursor(self, cursor: _TupleFactory = None, *, streaming: Literal[False],
                   prepared: bool = False) -> Cursor:
        ...
    @overload
    def cursor(self, cursor: _TupleBufferedFactory = None, *, streaming: None = None,
                   prepared: bool = False) -> Cursor:
        ...
    @overload
    def cursor(self, cursor: type[SSCursor] | type[AsyncSSCursor], *, streaming: None = None,
                   prepared: bool = False) -> SSCursor:
        ...
    @overload
    def cursor(self, cursor: _TupleFactory = None, *, streaming: bool | None = None,
                   prepared: bool = False) -> Cursor | SSCursor:
        ...
    @overload
    def cursor(self, cursor: _DictFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> SSDictCursor:
        ...
    @overload
    def cursor(self, cursor: _DictFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> DictCursor:
        ...
    @overload
    def cursor(self, cursor: _DictBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> DictCursor:
        ...
    @overload
    def cursor(self, cursor: type[SSDictCursor] | type[AsyncSSDictCursor], *, streaming: None = None,
                   prepared: bool = False) -> SSDictCursor:
        ...
    @overload
    def cursor(self, cursor: _DictFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> DictCursor | SSDictCursor:
        ...
    @overload
    def cursor(self, cursor: _ArrowFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> SSArrowCursor:
        ...
    @overload
    def cursor(self, cursor: _ArrowFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> ArrowCursor:
        ...
    @overload
    def cursor(self, cursor: _ArrowBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> ArrowCursor:
        ...
    @overload
    def cursor(self, cursor: type[SSArrowCursor] | type[AsyncSSArrowCursor], *, streaming: None = None,
                   prepared: bool = False) -> SSArrowCursor:
        ...
    @overload
    def cursor(self, cursor: _ArrowFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> ArrowCursor | SSArrowCursor:
        ...
    @overload
    def cursor(self, cursor: _PandasFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> SSPandasCursor:
        ...
    @overload
    def cursor(self, cursor: _PandasFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> PandasCursor:
        ...
    @overload
    def cursor(self, cursor: _PandasBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> PandasCursor:
        ...
    @overload
    def cursor(self, cursor: type[SSPandasCursor] | type[AsyncSSPandasCursor], *, streaming: None = None,
                   prepared: bool = False) -> SSPandasCursor:
        ...
    @overload
    def cursor(self, cursor: _PandasFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> PandasCursor | SSPandasCursor:
        ...
    @overload
    def cursor(self, cursor: _PolarsFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> SSPolarsCursor:
        ...
    @overload
    def cursor(self, cursor: _PolarsFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> PolarsCursor:
        ...
    @overload
    def cursor(self, cursor: _PolarsBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> PolarsCursor:
        ...
    @overload
    def cursor(self, cursor: type[SSPolarsCursor] | type[AsyncSSPolarsCursor], *, streaming: None = None,
                   prepared: bool = False) -> SSPolarsCursor:
        ...
    @overload
    def cursor(self, cursor: _PolarsFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> PolarsCursor | SSPolarsCursor:
        ...
    @overload
    def transaction(self, cursor: _TupleFactory = None, *, streaming: Literal[True],
                   prepared: bool = False) -> _Transaction[SSCursor]:
        """Return a managed transaction. Entry copies current decode defaults and checks
        required packages and minimum versions on demand before BEGIN.

        Choose None (tuple rows), tuple, dict, a built-in SQLAero cursor class or the
        exact already imported pyarrow.Table, pandas.DataFrame or polars.DataFrame
        class. Selection imports no packages. streaming=None preserves the class mode
        (buffered by default). An exact bool selects streaming (True) or buffered
        (False) within the format. prepared requires an exact bool and fixes the
        cursor protocol to prepared (True) or text (False). Existing transactions and
        managed scopes are rejected. Manual boundaries remain allowed. Exit drains the
        cursor, commits on success or rolls back on failure, then closes the cursor
        under the shared cleanup deadline. Only the current transaction is ended.

        Raises:
            TypeError: The selector, streaming flag or prepared flag is invalid.
            InterfaceError: The connection is closed (65537).
        """
        ...
    @overload
    def transaction(self, cursor: _TupleFactory = None, *, streaming: Literal[False],
                   prepared: bool = False) -> _Transaction[Cursor]:
        ...
    @overload
    def transaction(self, cursor: _TupleBufferedFactory = None, *, streaming: None = None,
                   prepared: bool = False) -> _Transaction[Cursor]:
        ...
    @overload
    def transaction(self, cursor: type[SSCursor] | type[AsyncSSCursor], *, streaming: None = None,
                   prepared: bool = False) -> _Transaction[SSCursor]:
        ...
    @overload
    def transaction(self, cursor: _TupleFactory = None, *, streaming: bool | None = None,
                   prepared: bool = False) -> _Transaction[Cursor | SSCursor]:
        ...
    @overload
    def transaction(self, cursor: _DictFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> _Transaction[SSDictCursor]:
        ...
    @overload
    def transaction(self, cursor: _DictFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> _Transaction[DictCursor]:
        ...
    @overload
    def transaction(self, cursor: _DictBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> _Transaction[DictCursor]:
        ...
    @overload
    def transaction(self, cursor: type[SSDictCursor] | type[AsyncSSDictCursor], *, streaming: None = None,
                   prepared: bool = False) -> _Transaction[SSDictCursor]:
        ...
    @overload
    def transaction(self, cursor: _DictFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> _Transaction[DictCursor | SSDictCursor]:
        ...
    @overload
    def transaction(self, cursor: _ArrowFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> _Transaction[SSArrowCursor]:
        ...
    @overload
    def transaction(self, cursor: _ArrowFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> _Transaction[ArrowCursor]:
        ...
    @overload
    def transaction(self, cursor: _ArrowBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> _Transaction[ArrowCursor]:
        ...
    @overload
    def transaction(self, cursor: type[SSArrowCursor] | type[AsyncSSArrowCursor], *, streaming: None = None,
                   prepared: bool = False) -> _Transaction[SSArrowCursor]:
        ...
    @overload
    def transaction(self, cursor: _ArrowFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> _Transaction[ArrowCursor | SSArrowCursor]:
        ...
    @overload
    def transaction(self, cursor: _PandasFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> _Transaction[SSPandasCursor]:
        ...
    @overload
    def transaction(self, cursor: _PandasFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> _Transaction[PandasCursor]:
        ...
    @overload
    def transaction(self, cursor: _PandasBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> _Transaction[PandasCursor]:
        ...
    @overload
    def transaction(self, cursor: type[SSPandasCursor] | type[AsyncSSPandasCursor], *, streaming: None = None,
                   prepared: bool = False) -> _Transaction[SSPandasCursor]:
        ...
    @overload
    def transaction(self, cursor: _PandasFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> _Transaction[PandasCursor | SSPandasCursor]:
        ...
    @overload
    def transaction(self, cursor: _PolarsFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> _Transaction[SSPolarsCursor]:
        ...
    @overload
    def transaction(self, cursor: _PolarsFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> _Transaction[PolarsCursor]:
        ...
    @overload
    def transaction(self, cursor: _PolarsBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> _Transaction[PolarsCursor]:
        ...
    @overload
    def transaction(self, cursor: type[SSPolarsCursor] | type[AsyncSSPolarsCursor], *, streaming: None = None,
                   prepared: bool = False) -> _Transaction[SSPolarsCursor]:
        ...
    @overload
    def transaction(self, cursor: _PolarsFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> _Transaction[PolarsCursor | SSPolarsCursor]:
        ...
    def close(self) -> None:
        """Return a pooled connection or retire a standalone connection.
        Pool cleanup uses connect_timeout. For standalone connections, an idle unread stream is
        retired locally without draining or sending a new command. On
        a synchronized idle channel, COM_QUIT is sent without a response.
        Only write_timeout and operation_timeout apply; read_timeout is not
        used. If both applicable limits are None, there is no library-imposed
        deadline. Sending failure still performs local transport cleanup and
        keeps the connection retired. Timeout or interruption grants no fresh
        network budget or cleanup grace. Repeated completed close returns None;
        overlapping operations raise InterfaceBusyError.

        Raises:
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            InternalError: Session ownership cannot be transferred safely (65547).
        """
        ...
    def begin(self) -> None:
        """Raises:
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    def commit(self) -> None:
        """Raises:
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    def rollback(self) -> None:
        """Raises:
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    def set_autocommit(self, enabled: bool) -> None:
        """Raises:
            TypeError: The switch requires an exact bool.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    def escape(self, data: EscapeInput, *, many: bool = False,
               itemize: bool = True) -> str | tuple[str, ...] | list[str | tuple[str, ...]]:
        """Project escaped values/rows/batches with strict bool role switches.

        Scalars stay str, parameter rows are tuple, and batches are list; these
        shapes depend on native input roles as well as many/itemize. None is
        SQL NULL. Empty roots, actual zero-position rows and Record roles retain
        their documented distinctions. No SQL template or network is involved.
        The latest complete confirmed native reference is captured once, even
        while busy, streaming, closed or current session facts are unknown.
        This local conversion does not inherit SQL timeouts or result-pool
        quotas. A charset that cannot represent the resulting display str
        losslessly raises ValueError; no target SQL has been executed.

        Raises:
            TypeError: An argument has the wrong type or the root is an AsyncIterable.
            ValueError: Deferred JSON serialization rejects a value, such as a non-finite
                number with allow_nan=False.
            DataError: Numeric range (65536) or nesting (65543) exceeds the input policy.
            ValueError: The escaped display cannot be represented losslessly.
            UnicodeEncodeError: Input text cannot be encoded in the selected character set.
            NotSupportedError: The character conversion route is unavailable (65540).
        """
        ...
    def create_savepoint(self, name: str) -> None:
        """Safely quote a nonempty raw name and send SAVEPOINT in the current transaction.

        No implicit BEGIN/COMMIT occurs. Success does not promise the marker was
        retained, especially with autocommit and no explicit transaction. Empty
        or NUL names raise ValueError, non-str raises TypeError. Str subclasses
        are read by base content. Other naming limits are decided by MySQL.

        Raises:
            TypeError: The name is not a string.
            ValueError: The name is empty or contains NUL.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    def rollback_to_savepoint(self, name: str) -> None:
        """Undo changes after a marker without ending the transaction; retain that marker.

        Later markers follow MySQL lifetime rules. Missing/expired markers keep
        the original server error. This neither begins nor commits a transaction.

        Raises:
            TypeError: The name is not a string.
            ValueError: The name is empty or contains NUL.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    def release_savepoint(self, name: str) -> None:
        """Release a marker without committing or rolling back its data changes.

        COMMIT, full ROLLBACK and applicable implicit-commit DDL remove markers.
        All three savepoint methods preserve Cursor results, obey normal command
        ownership/deadlines, and reject busy, unread-stream or closed sessions.

        Raises:
            TypeError: The name is not a string.
            ValueError: The name is empty or contains NUL.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    def show_warnings(self) -> tuple[tuple[str, int, str], ...]:
        """Query current diagnostics as ordered (Level, Code, Message) tuples; empty is ().

        This explicit request preserves every business Cursor result and position.
        It cannot restore diagnostics already replaced or not saved by MySQL.
        An Error-level diagnostic is a row, not a new exception. No preparatory
        SQL is sent to repair unknown session facts; decoding uses reliable
        metadata from this response or fails clearly. Normal busy/closed,
        deadlines and resource rules apply. Returned values remain independent.

        Raises:
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    def ping(self) -> bool:
        """Send COM_PING and return True on a successful response. Return False if the
        connection is closed, the peer disconnects or the probe times out. A busy
        connection raises InterfaceBusyError. Protocol errors propagate. This method
        never reconnects or replays SQL.

        Raises:
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: The peer returns an invalid protocol response (65539).
        """
        ...
    def __enter__(self) -> Connection:
        """Raises:
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
        """
        ...
    def __exit__(self, typ: object, value: object, traceback: object, /) -> bool:
        """Raises:
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            InternalError: Session ownership cannot be transferred safely (65547).
        """
        ...
    @property
    def closed(self) -> bool:
        """Irreversible local retirement, not server transaction confirmation."""
        ...
    @property
    def server_version(self) -> str:
        """Actual handshake version, still readable after close."""
        ...
    @property
    def connection_id(self) -> int:
        """Actual server connection identity, still readable after close."""
        ...
    @property
    def tls_info(self) -> TLSInfo | None:
        """Owned actual TLS facts, or None for plain transport; readable after close.

        Access performs no SQL or network I/O. The snapshot records negotiated
        facts and configured bounds; certificate details remain lazy.
        """
        ...
    @property
    def compression(self) -> Compression | None:
        """Cached actual zlib/zstd snapshot; None when transport is uncompressed.

        The input configuration is unchanged. Reading after close remains valid
        and does not query the server or retain the network transport.
        """
        ...
    @property
    def multi_statements(self) -> bool:
        """Confirmed multi-statement permission; unknown facts raise InterfaceError.

        Read-only and readable after close. This does not disable CALL results.

        Raises:
            InterfaceError: The session has no confirmed value (65537).
        """
        ...
    def set_multi_statements(self, enabled: bool) -> None:
        """Switch remote permission explicitly; exact bool only, success is None.

        Busy/closed rules apply even for a reliable same-value short circuit.
        Existing Cursor results and already running operations are unchanged.

        Raises:
            TypeError: The switch requires an exact bool.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    @property
    def local_infile(self) -> bool:
        """Confirmed client upload capability; read-only, still readable after close.

        This alone never authorizes a file or changes the server global option.
        """
        ...
    @property
    def net_read_timeout(self) -> int:
        """MySQL server-side SESSION whole seconds for waiting for more client upload data.

        connect(None) preserves and confirms the server default, not disables it.
        Cached reads send no SQL and remain readable after close. An unknown fact
        raises InterfaceError instead of returning stale data.

        Raises:
            InterfaceError: The session has no confirmed value (65537).
        """
        ...
    def set_net_read_timeout(self, value: int) -> None:
        """Set MySQL server-side SESSION net_read_timeout in positive whole seconds.

        Use int seconds. None, bool and other types raise TypeError. Nonpositive values raise
        ValueError. MySQL decides upper limits/normalization; actual confirmed values
        are cached. A change sends SET under the operation deadline. Reliable same
        values still check lifecycle/ownership, then send no SQL. Closed/busy calls
        raise InterfaceError/InterfaceBusyError; success returns None.

        Raises:
            TypeError: Expected whole seconds, excluding bool.
            ValueError: The timeout must be positive.
            OperationalError: The command exceeds the request limit (65538).
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    @property
    def net_write_timeout(self) -> int:
        """MySQL server-side SESSION whole seconds for writing result data to this client.

        connect(None) preserves and confirms the server default, not disables it.
        Cached reads send no SQL and remain readable after close. An unknown fact
        raises InterfaceError instead of returning stale data.

        Raises:
            InterfaceError: The session has no confirmed value (65537).
        """
        ...
    def set_net_write_timeout(self, value: int) -> None:
        """Set MySQL server-side SESSION net_write_timeout in positive whole seconds.

        Use int seconds. None, bool and other types raise TypeError. Nonpositive values raise
        ValueError. MySQL decides upper limits/normalization; actual confirmed values
        are cached. A change sends SET under the operation deadline. Reliable same
        values still check lifecycle/ownership, then send no SQL. Closed/busy calls
        raise InterfaceError/InterfaceBusyError; success returns None.

        Raises:
            TypeError: Expected whole seconds, excluding bool.
            ValueError: The timeout must be positive.
            OperationalError: The command exceeds the request limit (65538).
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    @property
    def wait_timeout(self) -> int:
        """MySQL server-side SESSION whole seconds for session idle time.

        connect(None) preserves and confirms the server default, not disables it.
        Cached reads send no SQL and remain readable after close. An unknown fact
        raises InterfaceError instead of returning stale data.

        Raises:
            InterfaceError: The session has no confirmed value (65537).
        """
        ...
    def set_wait_timeout(self, value: int) -> None:
        """Set MySQL server-side SESSION wait_timeout in positive whole seconds.

        Use int seconds. None, bool and other types raise TypeError. Nonpositive values raise
        ValueError. MySQL decides upper limits/normalization; actual confirmed values
        are cached. A change sends SET under the operation deadline. Reliable same
        values still check lifecycle/ownership, then send no SQL. Closed/busy calls
        raise InterfaceError/InterfaceBusyError; success returns None.

        Raises:
            TypeError: Expected whole seconds, excluding bool.
            ValueError: The timeout must be positive.
            OperationalError: The command exceeds the request limit (65538).
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    @property
    def innodb_lock_wait_timeout(self) -> int:
        """MySQL server-side SESSION whole seconds for an InnoDB row lock, not a metadata lock.

        connect(None) preserves and confirms the server default, not disables it.
        Cached reads send no SQL and remain readable after close. An unknown fact
        raises InterfaceError instead of returning stale data.

        Raises:
            InterfaceError: The session has no confirmed value (65537).
        """
        ...
    def set_innodb_lock_wait_timeout(self, value: int) -> None:
        """Set MySQL server-side SESSION innodb_lock_wait_timeout in positive whole seconds.

        Use int seconds. None, bool and other types raise TypeError. Nonpositive values raise
        ValueError. MySQL decides upper limits/normalization; actual confirmed values
        are cached. A change sends SET under the operation deadline. Reliable same
        values still check lifecycle/ownership, then send no SQL. Closed/busy calls
        raise InterfaceError/InterfaceBusyError; success returns None.

        Raises:
            TypeError: Expected whole seconds, excluding bool.
            ValueError: The timeout must be positive.
            OperationalError: The command exceeds the request limit (65538).
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    @property
    def autocommit(self) -> bool:
        """Last reliable MySQL autocommit fact; unknown raises InterfaceError.

        Raises:
            InterfaceError: The session has no confirmed value (65537).
        """
        ...
    @property
    def connect_timeout(self) -> int | float | None:
        """Client-side whole-call establishment seconds; default 10, None disables.

        Use int or float seconds. Boolean values and other types
        raise TypeError. Positive finite values round to nearest nanosecond with
        ties to even; values below 1 ns, zero and negative values raise ValueError.
        Covers preparation, dialing, authentication and initialization; no extra
        network cleanup grace. Read-only after creation, readable after close."""
        ...
    @property
    def read_timeout(self) -> int | float | None:
        """Client-side maximum network read wait without progress, in seconds.

        The default None disables this limit. Supply positive int or float seconds.
        SQLAero reads the stored value of subclasses. A bool or other invalid
        type raises TypeError. Invalid values raise ValueError.
        Actual progress restarts this interval; readiness
        does not. Local assignment sends no SQL and affects subsequent operations.
        An existing SS response retains its execute-time timeout snapshot.
        Not a total-response timer. Readable after close; modification then fails.
        Expiry does not establish SQL cancellation or confirmed rollback."""
        ...
    @read_timeout.setter
    def read_timeout(self, value: int | float | None) -> None:
        """Raises:
            TypeError: Expected numeric seconds or None, excluding bool.
            ValueError: The duration is outside the supported positive range.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def write_timeout(self) -> int | float | None:
        """Client-side maximum network write wait without progress, in seconds.

        The default None disables this limit. Supply positive int or float seconds.
        SQLAero reads the stored value of subclasses. A bool or other invalid
        type raises TypeError. Invalid values raise ValueError.
        Actual progress restarts this interval, not the
        total upload/operation deadline. Local assignment affects subsequent commands
        and sends no SQL. Saved value is readable after close; modification fails.
        An existing SS response retains its execute-time timeout snapshot.
        Expiry does not establish SQL cancellation or confirmed rollback."""
        ...
    @write_timeout.setter
    def write_timeout(self, value: int | float | None) -> None:
        """Raises:
            TypeError: Expected numeric seconds or None, excluding bool.
            ValueError: The duration is outside the supported positive range.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def operation_timeout(self) -> int | float | None:
        """Client-side total limit shared by an operation's batches, in seconds.

        The default None disables this limit. Supply positive int or float seconds.
        SQLAero reads the stored value of subclasses. A bool or other invalid
        type raises TypeError. Invalid values raise ValueError.
        Covers binding, necessary internal
        confirmation, sending, complete reception and state/result publication;
        progress does not reset it. Does not time buffered fetch or transaction-body
        user code. Assignment affects new operations without SQL; readable after
        close, modification fails. No new network cleanup grace or implied rollback."""
        ...
    @operation_timeout.setter
    def operation_timeout(self, value: int | float | None) -> None:
        """Raises:
            TypeError: Expected numeric seconds or None, excluding bool.
            ValueError: The duration is outside the supported positive range.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def tcp_keepalive(self) -> int | None: ...
    @property
    def max_allowed_packet(self) -> int:
        """Configured client logical-send byte limit, readable after close."""
        ...
    @property
    def max_received_packet(self) -> int:
        """Configured client logical-receive byte limit, readable after close."""
        ...
    @property
    def result_memory_limit(self) -> int:
        """Native per-result capacity limit in bytes, readable after close.
        The limit covers the construction peak, retained RowBatch buffers and
        buffers held by live failed-export tracebacks. Independent outputs leave
        connection accounting on successful handover.
        """
        ...
    @property
    def statement_cache_size(self) -> int:
        """Maximum SQL entries per physical connection (0 through 4096). Zero disables caching. Readable after close."""
        ...
    @property
    def total_result_memory_limit(self) -> int:
        """Aggregate native result capacity limit in bytes, readable after close.
        The limit covers the construction peak, retained RowBatch buffers and
        buffers held by live failed-export tracebacks. Independent outputs leave
        connection accounting on successful handover.
        """
        ...
    @property
    def decode_json(self) -> bool:
        """Default False. Row cursors return JSON text as str. True parses JSON fields
        into Python values. Malformed, incomplete or out-of-range JSON raises
        DataError without text fallback. TEXT is unaffected. All columnar cursors
        reject decode_json=True with NotSupportedError before sending SQL. Use
        decode_json=False for UTF-8 string columns or a row cursor for Python objects.
        SQL NULL remains None in rows and null in columns.

        With decode_json=True, invalid bytes in any supported character set
        raise DataError (65545) with UnicodeDecodeError as __cause__.

        This local default is copied only to new Cursors; existing Cursors and results
        do not change. Exact bool assignment only; other types raise TypeError. Reads
        and assignments send no SQL. Saved values remain readable after close, but
        assignment after close raises InterfaceError.

        Raises:
            DataError: Decoding a malformed JSON field fails at delivery (65545).
            NotSupportedError: Columnar execution requests decoded JSON (65556).
        """
        ...
    @decode_json.setter
    def decode_json(self, value: bool) -> None:
        """Columnar cursors reject decode_json=True before sending SQL.
        Use decode_json=False for columnar results.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_geometry(self) -> bool:
        """Default False returns GEOMETRY as bytes in rows and binary in columns. True returns a
        read-only Geometry in rows and Arrow struct<srid: uint32, wkb: binary> in
        columns.

        This local default is copied only to new Cursors; existing Cursors and results do not
        change. Exact bool assignment only; other types raise TypeError. Reads and
        assignments send no SQL. Saved values remain readable after close, but
        assignment after close raises InterfaceError.
        """
        ...
    @decode_geometry.setter
    def decode_geometry(self, value: bool) -> None:
        """Enable read-only Geometry in rows and Arrow struct<srid: uint32, wkb: binary>
        in columns.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_vector(self) -> bool:
        """Default False returns VECTOR as bytes in rows and binary in columns. True returns a
        read-only 1D numpy.ndarray[float32] in rows and checks NumPy before sending SQL.
        Columnar output uses Arrow list<float32> without requiring NumPy.
        Even for a columnar CALL, call_output_params uses row decoding and
        requires NumPy on first access to a native VECTOR output with
        decode_vector=True.

        This local default is copied only to new Cursors; existing Cursors and results do not
        change. Exact bool assignment only; other types raise TypeError. Reads and
        assignments send no SQL. Saved values remain readable after close, but
        assignment after close raises InterfaceError.
        """
        ...
    @decode_vector.setter
    def decode_vector(self, value: bool) -> None:
        """Enable a read-only 1D numpy.ndarray[float32] in rows or an Arrow
        list<float32> without requiring NumPy in columns. Even for a columnar
        CALL, call_output_params uses row decoding and requires NumPy on first
        access to a native VECTOR output with decode_vector=True.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_set(self) -> bool:
        """Default False returns SET text. With True, row cursors return an ordered
        tuple[str, ...] and columnar cursors return ordered list[str] values (Arrow
        list<utf8>).
        An empty raw SET field yields () in rows or [] in columns. Only
        comma-delimited empty members are preserved. SQL NULL remains None in rows
        and null in columns.

        This local default is copied only to new Cursors; existing Cursors and results
        do not change. Exact bool assignment only; other types raise TypeError. Reads
        and assignments send no SQL. Saved values remain readable after close, but
        assignment after close raises InterfaceError.
        """
        ...
    @decode_set.setter
    def decode_set(self, value: bool) -> None:
        """Enable tuple[str, ...] in rows and ordered list[str] in columns (Arrow
        list<utf8>). An empty raw SET field yields () in rows or [] in columns.
        Only comma-delimited empty members are preserved.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_bit(self) -> bool:
        """Default False preserves exact BIT bytes including leading zeros (bytes in
        rows, binary in columns). True interprets BIT as unsigned big-endian integers
        (int in rows, uint64 in columnar output), never bool. Invalid BIT contents
        raise DataError. SQL NULL remains None in rows and null in columns.

        This local default is copied only to new Cursors; existing Cursors and results
        do not change. Exact bool assignment only; other types raise TypeError. Reads
        and assignments send no SQL. Saved values remain readable after close, but
        assignment after close raises InterfaceError.
        """
        ...
    @decode_bit.setter
    def decode_bit(self, value: bool) -> None:
        """Enable unsigned big-endian integers (int in rows, uint64 in columnar
        output), never bool.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def use_decimal(self) -> bool:
        """Default True returns exact decimal.Decimal values in rows. Exact columnar
        output requires reliable precision and scale and uses Decimal128 up to
        precision 38 or Decimal256 up to 76. Polars cannot represent Decimal256. False
        uses correctly rounded binary64 (float in rows, float64 in columns),
        potentially losing precision. Invalid or non-finite values raise DataError.
        SQL NULL remains None in rows and null in columns.

        This local default is copied only to new Cursors; existing Cursors and results
        do not change. Exact bool assignment only; other types raise TypeError. Reads
        and assignments send no SQL. Saved values remain readable after close, but
        assignment after close raises InterfaceError.
        """
        ...
    @use_decimal.setter
    def use_decimal(self, value: bool) -> None:
        """Enable decimal.Decimal values in rows and Decimal128 up to precision
        38 or Decimal256 up to 76 in columns. Polars cannot represent Decimal256.
        Disable for float in rows, float64 in columns.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def use_timedelta(self) -> bool:
        """Default True returns MySQL TIME as datetime.timedelta in rows or duration[us]
        in columnar output, including negative and multi-day durations. With False,
        rows return datetime.time, Arrow and pandas use time64[us], and Polars uses
        Time (nanosecond storage, microsecond input precision). In this mode, negative
        values and durations of at least 24 hours raise DataError. SQL NULL remains
        None in rows and null in columns.

        This local default is copied only to new Cursors; existing Cursors and results
        do not change. Exact bool assignment only; other types raise TypeError. Reads
        and assignments send no SQL. Saved values remain readable after close, but
        assignment after close raises InterfaceError.
        """
        ...
    @use_timedelta.setter
    def use_timedelta(self, value: bool) -> None:
        """Disable for datetime.time where representable. Arrow and pandas use
        time64[us]. Polars uses Time (nanosecond storage, microsecond input precision).

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_text_strict(self) -> bool:
        """Default True raises UnicodeDecodeError for invalid text bytes in rows. False
        preserves undecodable bytes in rows through surrogateescape without
        replacement characters. All columnar text must be valid UTF-8 after decoding.
        Invalid text raises a decoding error even with False, with no surrogateescape
        fallback. Use CAST(... AS BINARY) for raw bytes. Binary fields and input
        encoding are unaffected. SQL NULL remains None in rows and null in columns.

        This local default is copied only to new Cursors; existing Cursors and results
        do not change. Exact bool assignment only; other types raise TypeError. Reads
        and assignments send no SQL. Saved values remain readable after close, but
        assignment after close raises InterfaceError.
        """
        ...
    @decode_text_strict.setter
    def decode_text_strict(self, value: bool) -> None:
        """Disable for surrogateescape in rows. Columns still require valid UTF-8.
        Use CAST(... AS BINARY) for raw bytes.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_date_strict(self) -> bool:
        """Default True raises DataError for zero or unrepresentable DATE/DATETIME
        values. With False, row cursors return str for these dates. Text protocol
        preserves the received spelling. Binary protocol formats the components using
        the reported fractional precision (e.g. '0000-00-00 00:00:00.000000' at
        precision 6). Inconsistent precision or components outside the canonical
        display format raise DataError. Malformed wire values still raise protocol
        errors. Valid row values retain date/datetime types. All columnar cursors
        strictly validate calendar dates and raise DataError for zero or
        unrepresentable dates without string fallback. Use CAST(... AS CHAR) for text
        or CAST(... AS BINARY) for bytes. TIME follows use_timedelta. SQL NULL remains
        None in rows and null in columns.

        This local default is copied only to new Cursors; existing Cursors and results
        do not change. Exact bool assignment only; other types raise TypeError. Reads
        and assignments send no SQL. Saved values remain readable after close, but
        assignment after close raises InterfaceError.
        """
        ...
    @decode_date_strict.setter
    def decode_date_strict(self, value: bool) -> None:
        """Disable so row cursors return str for invalid dates. Columns validate
        without string fallback. Use CAST(... AS BINARY) to preserve raw bytes.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...

_ParameterMode: TypeAlias = Literal["IN", "OUT", "INOUT"]

class _CursorCore(Generic[_SingleT, _BatchT, _ExecutionCountT]):
    """Shared operations for buffered and streaming cursors.

    Raises:
        TypeError: Pickling this native object is unsupported.
        InterfaceBusyError: Another operation owns the requested resource (65546).
        InterfaceError: The cursor is retired or a required connection is closed (65537).
        OperationalError: Reading or draining an unfinished stream encounters a transport
            failure (65548) or a malformed protocol packet (65539).
        SQLAeroError: A read reaches a saved failure in the response.
    """
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    def execute(self, sql: str, args: EscapeInput = ..., *, many: bool = False,
                itemize: bool = True) -> _ExecutionCountT:
        """Execute SQL using the native value encoder and positional binding.

        Escape validates supported built-in values, real approved subclasses,
        containers and optional NumPy/Pandas/PyArrow/Polars inputs at runtime.
        One-dimensional sources follow many/itemize; two-dimensional tables
        supply logical rows even when many=False. Optional providers are not
        imported by this API. bytearray and memoryview are not supported.

        Exact datetime.time values preserve their clock and microseconds;
        tzinfo is ignored without calling timezone methods. For example,
        00:30+01:00 is encoded as '00:30:00'. Aware datetime values instead
        follow the documented UTC conversion rule.

        Keep args and all nested mutable values unchanged until this call
        returns. Each constructed Rust request owns stable bytes; batch
        construction does not provide an atomic snapshot of all inputs.

        many/itemize are exact bool. Omitted args leaves raw template text
        unchanged; explicit None is one SQL NULL. Binding uses only positional
        %s. Ordinary text SQL may contain multiple statements when enabled;
        approved single VALUES shapes merge automatically within this call.
        This includes fixed literal/DEFAULT fields, multiple original groups,
        proven complete-row fragments, PARTITION/approved ROW forms, and fixed
        AS/ON DUPLICATE tails without active tail parameters. Other expressions
        or active-tail parameters retain ordinary per-source-row execution.
        Complete requests and all their result sets remain in server order.
        On batch success all planned requests have been sent. SS buffers earlier
        responses natively and only streams the last request, without delaying
        later SQL until nextset(). A whole template is repeated for each source;
        unsafe in-request binding-context changes fail before that request sends.
        No merge switch or execute-time adaptive measurement is provided.

        Merging keeps every original VALUES group together. Five one-group rows
        become one five-group statement when capacity permits; a capacity of two
        complete groups produces requests containing 2, 2 and 1 groups. Requests
        never split an original group. Fixed DEFAULT/expressions are evaluated by
        MySQL in the actual merged statements. Error/transaction boundaries,
        result-set counts, warnings and insert IDs follow those statements and
        server responses: merging is not identical to independent one-row SQL.
        A reliable count proves neither commit nor all-request success. Fewer
        requests alone are not a measured performance guarantee.

        Text parameter/percent directives after a statement changing sql_mode,
        the input charset/collation, or time_zone are rejected before sending.
        The same conservative boundary follows opaque CALL/EXECUTE statements.
        The suffix is not reinterpreted using guessed new quote or encoding
        rules. Execute and confirm the change separately, then bind the next
        request. Raw omitted-args SQL and settings unrelated to input binding
        remain supported. This does not predict arbitrary hidden routine
        mutations; do not change binding dependencies inside such a request.

        Buffered classes return the reliable sum of each actual request's first
        result count. SS returns None while a required contribution is unknown;
        None is neither zero rows nor execution failure. Current-set counts and
        batch_row_count are separate. SS fetches do not reset its operation
        budget; user time between calls is excluded from accumulated library time.

        An unread SS row result requires character_set_results to stay stable
        inside server routines/functions. Use Cursor/DictCursor for internal
        changes. Explicit settings before CALL or confirmed between sets remain
        supported. A change may only be reported at the real set terminator;
        detection raises NotSupportedError with actual received counts, and
        retires an unfinished response. It cannot detect the change at Header
        time or withdraw already delivered values/metadata. Early invalid
        metadata decoding can raise its original UnicodeDecodeError first.

        A prepared Cursor sends native scalar parameters at active %s positions,
        does not expand structural fragments or auto-merge VALUES, and does not
        enable public raw ? markers or split multiple SQL into prepared calls.
        Use load_local for an authorized LOAD DATA LOCAL INFILE.
        No automatic retry or replay occurs after execution may have begun.

        Raises:
            TypeError: An argument has the wrong type or the root is an AsyncIterable.
            ValueError: Deferred JSON serialization rejects a value, such as a non-finite
                number with allow_nan=False.
            DataError: Numeric range (65536) or nesting (65543) exceeds the input policy.
            OperationalError: A request or result exceeds its resource limit (65538).
            OperationalError: After sending, transport I/O fails (65548) or the response
                violates the packet protocol (65539).
            ModuleNotFoundError: A required optional output dependency is not installed.
            NotSupportedError: Before sending SQL, columnar preflight rejects decode_json=True
                or an incompatible output dependency (65556).
            UnicodeEncodeError: Input text cannot be encoded in the selected character set.
            NotSupportedError: The character set or protocol cannot represent this input (65540 or 65551).
            ProgrammingError: A template directive (65541) or parameter count (65542) is invalid.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    def load_local(self, sql: str, source: PathInput | bytes, args: EscapeInput = ...) -> int:
        """Upload one regular file or immutable bytes with a single text
        LOAD DATA LOCAL INFILE and return the affected row count.
        Requires local_infile=True. The SQL label never selects the source.
        Keep file contents stable until return. PathLike always means a path.

        Check sql, source and args in order. A prepared cursor fails before any
        path callback (NotSupportedError, 65551). Bytes supply data. A path
        protocol is invoked at most once.

        Raises:
            TypeError: An argument has the wrong type or the root is an AsyncIterable.
            ValueError: Deferred JSON serialization rejects a value, such as a non-finite
                number with allow_nan=False.
            ValueError: The source path is empty or contains NUL.
            FileNotFoundError: The source file does not exist.
            DataError: Numeric range (65536) or nesting (65543) exceeds the input policy.
            OperationalError: A request or result exceeds its resource limit (65538).
            OperationalError: After sending, transport I/O fails (65548) or the response
                violates the packet protocol (65539).
            ModuleNotFoundError: A required optional output dependency is not installed.
            NotSupportedError: Before sending SQL, columnar preflight rejects decode_json=True
                or an incompatible output dependency (65556).
            UnicodeEncodeError: Input text cannot be encoded in the selected character set.
            NotSupportedError: Prepared LOCAL or an unsupported upload was requested (65551).
            ProgrammingError: A template directive (65541) or parameter count (65542) is invalid.
            OSError: Opening or reading the authorized file fails.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    def executemany(self, sql: str, args: EscapeInput) -> _ExecutionCountT:
        """Execute a batch using execute's input and datetime.time rules.

        The same automatic VALUES merging, complete-group limits and actual
        statement/error/transaction/result semantics as execute apply.
        Keep args and all nested mutable values unchanged until this call
        returns. Each constructed Rust request owns stable bytes; batch
        construction does not provide an atomic snapshot of all inputs.

        Raises:
            TypeError: An argument has the wrong type or the root is an AsyncIterable.
            ValueError: Deferred JSON serialization rejects a value, such as a non-finite
                number with allow_nan=False.
            DataError: Numeric range (65536) or nesting (65543) exceeds the input policy.
            OperationalError: A request or result exceeds its resource limit (65538).
            OperationalError: After sending, transport I/O fails (65548) or the response
                violates the packet protocol (65539).
            ModuleNotFoundError: A required optional output dependency is not installed.
            NotSupportedError: Before sending SQL, columnar preflight rejects decode_json=True
                or an incompatible output dependency (65556).
            UnicodeEncodeError: Input text cannot be encoded in the selected character set.
            NotSupportedError: The character set or protocol cannot represent this input (65540 or 65551).
            ProgrammingError: A template directive (65541) or parameter count (65542) is invalid.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    def mogrify(self, sql: str, args: EscapeInput = ..., *, many: bool = False,
                itemize: bool = True) -> str | list[str]:
        """Preview every complete planned request without sending SQL or advancing results.

        One request returns str. Multiple requests return list[str] in send order,
        including automatic VALUES chunks or repeated full templates. The many
        flag alone does not determine the shape. Output is never truncated or
        joined into extra SQL. Omitted args and explicit None have their usual
        execute meanings. Unrepresentable lossless text raises ValueError.

        With prepared=True on the cursor, ordinary parameters use
        native parameter validation and wire limits. Displayed SQL length can
        differ from the native payload length. Both mogrify() and execute()
        reject Geometry locally with NotSupportedError (65551), even inside
        an expression.
        On MySQL 9.7, mogrify() renders a Vector containing subnormal float32
        values as STRING_TO_VECTOR(...) for display only. Do not replay it as
        text SQL. execute() sends the Vector as a binary MYSQL_TYPE_VECTOR
        parameter. On MySQL 8.4, both methods reject prepared Vector parameters
        locally with NotSupportedError (65551).

        Prepared previews can render SQL functions, intervals and CustomEscape
        as text, calling the converter once per visited position. Actual prepared
        execution rejects a row with structural parameters locally, before
        sending that row or invoking any converter for it. With executemany,
        earlier rows may already have executed. The transaction determines
        whether those rows have been committed.

        The preview captures the latest complete confirmed Connection state
        once, including encoding, SQL mode and logical send limit. Busy state,
        unread streams, closure and unknown current facts alone do not block it.
        It occupies no execution or fetch state and uses no SQL deadlines or
        result-memory quotas. Unsafe text-binding context changes within a
        request trigger the same local rejection as execute(), including in
        readable prepared previews. Later sends may differ if facts change.
        A preview does not confirm execution.

        Raises:
            TypeError: An argument has the wrong type or the root is an AsyncIterable.
            ValueError: Deferred JSON serialization rejects a value, such as a non-finite
                number with allow_nan=False.
            DataError: Numeric range (65536) or nesting (65543) exceeds the input policy.
            OperationalError: A request exceeds its resource limit (65538).
            UnicodeEncodeError: Input text cannot be encoded in the selected character set.
            NotSupportedError: The character set or protocol cannot represent this input (65540 or 65551).
            ProgrammingError: A template directive (65541) or parameter count (65542) is invalid.
            ValueError: The preview cannot be represented losslessly.
        """
        ...
    def callproc(self, proc_name: str, args: EscapeInput = (), *, database: str | None = None,
                 parameter_modes: list[_ParameterMode] | tuple[_ParameterMode, ...] | None = None) -> _ExecutionCountT:
        """Call one stored procedure and return its first public result count.

        proc_name/database are separately quoted raw identifiers; a dot in
        proc_name is not a database separator. Empty/NUL names fail locally.
        Omitted args=() means zero positions; explicit None is one NULL. Values
        use the shared Escape single-row contract; a multirow source is rejected.
        The input is unchanged and the procedure signature is not queried.

        parameter_modes is None (all IN), or a list/tuple of exact uppercase
        IN/OUT/INOUT strings, exactly one per argument. OUT requires a None
        placeholder: the literal Python None, not any other value which adapts
        to SQL NULL. INOUT accepts an initial value including None. A NULL value
        never infers a direction. Local direction-count mismatches and invalid
        OUT placeholders fail before target PREPARE/CALL. MySQL defines the
        actual signature; a detectable disagreement may be discovered after sending and does not
        cause automatic replay.

        Pure IN example: cur.callproc('report', (2026, 11)). For a procedure
        adjust(IN n, OUT result, INOUT counter), use
        cur.callproc('adjust', (5, None, 10), parameter_modes=('IN','OUT','INOUT')).
        parameter_modes=('IN',) mismatches this three-position row;
        (5, 7, 10) with OUT at position 1 is invalid because OUT must be None.

        Buffered results complete before return, so confirmed output is ready.
        SS keeps its early-return behavior and does not buffer rows merely to
        obtain OUT values. Only prepared SS callproc with explicitly declared
        OUT/INOUT may look ahead at most two native rows or to the set terminator
        to identify the real output flag. Ordinary queries, direct execute CALL
        and calls declaring no outputs still return at metadata headers.
        Finish every CALL set, including its final status,
        before reading output: while processing sets, iterate rows only when
        description is not None, then call nextset() until it returns None.
        Explicit close/context/transaction exit can also perform bounded finish.
        call_output_params then maps original OUT/INOUT positions to decoded
        values; None means unready and an empty mapping means confirmed no OUT.
        A None mapping value is a real SQL NULL. The property itself sends no SQL.

        Buffered usage (after a successful call, outputs are already confirmed):
            cur.callproc('adjust', (5, None, 10),
                         parameter_modes=('IN', 'OUT', 'INOUT'))
            outputs = cur.call_output_params  # keys 1 and 2, not the IN position

        SS usage, without forcing all rows into a Python collection:
            ss = conn.cursor(SSCursor)
            ss.callproc('adjust', (5, None, 10),
                        parameter_modes=('IN', 'OUT', 'INOUT'))
            while True:
                if ss.description is not None:
                    for row in ss:
                        consume(row)
                if ss.nextset() is None:
                    break
            outputs = ss.call_output_params

        Output uses actual server-field decode policy. The text user-variable
        bridge may return dates or JSON as strings. Prepared output can retain
        native date/JSON fields and then uses the corresponding Decode options.
        A text output field has its actual field type, not its procedure's
        declaration: a nonbinary text value '2024-02-29' stays str, and binary
        data stays bytes. decode_json does not infer JSON from ordinary text.
        Text user-variable assignment may lose declared precision/scale. With
        use_decimal=True, actual decimal payload '12.5' becomes Decimal('12.5');
        the driver does not restore a declared Decimal('12.50') or missing scale.

        The _sqlaero_call_ variable namespace is reserved; applications/routines
        must not read or write it. It is not isolation from deliberate access.
        Clearing a slot to NULL neither deletes it nor promises secure erasure.
        Text output management may add internal communication; prepared CALL
        uses native output metadata and creates no output user variables.
        Internal cleanup shares the remaining deadline, preserves the primary
        failure/real transaction facts and never silently replays the call.

        Directions are checked and frozen once in argument order. Width is checked
        as soon as it is known without invoking a provider early. A session refresh
        never rereads parameter_modes.

        Raises:
            TypeError: An argument has the wrong type or the root is an AsyncIterable.
            ValueError: Deferred JSON serialization rejects a value, such as a non-finite
                number with allow_nan=False.
            DataError: Numeric range (65536) or nesting (65543) exceeds the input policy.
            OperationalError: A request or result exceeds its resource limit (65538).
            OperationalError: After sending, transport I/O fails (65548) or the response
                violates the packet protocol (65539).
            ModuleNotFoundError: A required optional output dependency is not installed.
            NotSupportedError: Before sending SQL, columnar preflight rejects decode_json=True
                or an incompatible output dependency (65556).
            UnicodeEncodeError: Input text cannot be encoded in the selected character set.
            NotSupportedError: The character set or protocol cannot represent this input (65540 or 65551).
            ValueError: An identifier, direction, row shape or OUT placeholder is invalid.
            ProgrammingError: Prepared width or returned output count is invalid (65542).
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
        """
        ...
    def nextset(self) -> Literal[True] | None:
        """Discard unread current-set rows and switch in order; True or terminal None.

        An independent no-row OK is still a set. A trustworthy failure boundary
        raises its original error, never terminal None. Earlier complete sets
        remain readable according to the result/lifecycle rules.

        Raises:
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The current session state forbids this operation (65537).
            SQLAeroError: The read reaches a saved failure or cannot continue the stream.
        """
        ...
    def scroll(self, value: SupportsIndex, mode: Literal["relative", "absolute"] = "relative") -> None:
        """Move within the current set; success is None, invalid range is IndexError.

        value uses the integer index protocol, excluding bool at runtime. Valid
        positions include exact EOF and position zero for a zero-row SELECT.
        Buffered classes can move backward/forward, including after EOF. SS only
        moves forward; if its target exceeds EOF, actual skipped progress remains.
        Other failures during a real SS skip also retain consumed progress.
        Failed buffered range checks leave the position unchanged. No SQL replay,
        implicit nextset, extra cursor mode flag or silent clipping is performed.
        Index-protocol exceptions keep their original cause. If a normally
        returning protocol retires the Cursor, InterfaceError rejects navigation
        before committing a new position; it cannot return a false success.

        Raises:
            TypeError: The offset lacks a valid index protocol or mode is not text.
            ValueError: The mode is neither relative nor absolute.
            IndexError: The target lies outside the result.
            NotSupportedError: A streaming cursor would have to move backward (65551).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The current session state forbids this operation (65537).
            SQLAeroError: The read reaches a saved failure or cannot continue the stream.
        """
        ...
    def fetchone(self) -> _SingleT | None:
        """Return the next row in this Cursor format, or None when a valid result is exhausted.
        Buffered fetching remains valid after its Connection is closed,
        as long as this Cursor stays open, and needs no network access.
        SS may continue its original response; no SQL is reissued.

        Raises:
            DataError: A field cannot be decoded, including malformed JSON (65545).
            UnicodeDecodeError: Strict text decoding encounters invalid bytes.
            NotSupportedError: The requested output format cannot represent a field (65556).
            OperationalError: A result exceeds its resource limit (65538).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The current session state forbids this operation (65537).
            SQLAeroError: The read reaches a saved failure or cannot continue the stream.
        """
        ...
    def fetchmany(self, size: int | None = None) -> _BatchT:
        """Return at most size rows atomically. size=None uses arraysize (row default 1, columnar default 10_000).
        size=0 reads no packets and does not advance. At zero or EOF, row cursors return ()
        and columnar cursors return zero rows with the full schema.
        Zero preserves the position but still requires a current result.
        Failed conversion leaves the complete original position unchanged.
        An SS resource error states whether its native response was
        safely retained for an explicit smaller fetch or release of
        other result owners. No partial batch or fresh deadline is given.
        Unsafe receive failures instead retire the incomplete Connection.

        Raises:
            TypeError: Expected an integer size or None, excluding bool.
            ValueError: The size is negative.
            DataError: A field cannot be decoded, including malformed JSON (65545).
            UnicodeDecodeError: Strict text decoding encounters invalid bytes.
            NotSupportedError: The requested output format cannot represent a field (65556).
            OperationalError: A result exceeds its resource limit (65538).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The current session state forbids this operation (65537).
            SQLAeroError: The read reaches a saved failure or cannot continue the stream.
        """
        ...
    def fetchall(self) -> _BatchT:
        """Return all remaining rows in this Cursor format atomically.
        No SQL is reissued. SS follows fetchmany's explicit safe-resource
        continuation rule; failures never return a partial batch.

        Raises:
            DataError: A field cannot be decoded, including malformed JSON (65545).
            UnicodeDecodeError: Strict text decoding encounters invalid bytes.
            NotSupportedError: The requested output format cannot represent a field (65556).
            OperationalError: A result exceeds its resource limit (65538).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The current session state forbids this operation (65537).
            SQLAeroError: The read reaches a saved failure or cannot continue the stream.
        """
        ...
    def close(self) -> None:
        """Retire this Cursor; SS safely drains its unread response when permitted.

        Drain retains the original flow budget and does not grant fresh grace.
        Unrecoverable synchronization failure retires the connection. Known
        metadata/counts and confirmed call outputs remain locally readable.

        Raises:
            InterfaceBusyError: Another operation owns the requested resource (65546).
            SQLAeroError: Draining an unfinished stream fails.
        """
        ...
    def __iter__(self) -> Self:
        """Iterate one row at a time or in columnar batches of up to arraysize rows until StopIteration.
        """
        ...
    def __next__(self) -> _SingleT:
        """Iterate one row at a time or in columnar batches of up to arraysize rows until StopIteration.

        Raises:
            StopIteration: The result is exhausted.
            DataError: A field cannot be decoded, including malformed JSON (65545).
            UnicodeDecodeError: Strict text decoding encounters invalid bytes.
            NotSupportedError: The requested output format cannot represent a field (65556).
            OperationalError: A result exceeds its resource limit (65538).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The current session state forbids this operation (65537).
            SQLAeroError: The read reaches a saved failure or cannot continue the stream.
        """
        ...
    def __enter__(self) -> Self:
        """Raises:
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
        """
        ...
    def __exit__(self, typ: object, value: object, traceback: object, /) -> bool:
        """Raises:
            InterfaceBusyError: Another operation owns the requested resource (65546).
            SQLAeroError: Draining an unfinished stream fails.
        """
        ...
    @property
    def prepared(self) -> bool:
        """Creation-time protocol choice; read-only and readable after close."""
        ...
    @property
    def batch_row_count(self) -> int | None:
        """Reliable sum of the first result count of each actual user request.

        Applies to ordinary and batch calls. A required contribution which
        cannot be confirmed makes the total None; a genuine total of zero is 0.
        Confirmed prefix contributions are preserved in failure diagnostics.
        Failure of a later noncontributing set does not erase an already complete
        total. Additional sets/internal commands do not contribute. Fetch/nextset
        can finish a contribution, but never count it twice; reading this getter
        sends no SQL and does not drain results. The count is not proof of overall
        success or commit. This is separate from current-set row_count and remains
        readable after close without retaining row buffers. A new execution
        replaces it only at the real handoff; a pre-handoff local error preserves
        the previous value.
        """
        ...
    @property
    def call_output_params(self) -> Mapping[int, Any] | None:
        """Confirmed OUT/INOUT values by original callproc argument position; no I/O.

        None means not ready; a confirmed pure-IN call gives an empty read-only
        mapping. A contained None is SQL NULL. Direct execute CALL does not infer
        managed outputs. Decode errors retain actual policy failures; valid native
        outputs can first materialize after close. Old returned mappings remain
        independent after later calls, and reading this property never drains SS.
        Successful reads reuse the mapping. Confirmed outputs retain their
        execution-time settings and remain readable after failed cleanup.
        Even for a columnar CALL, call_output_params uses row decoding and
        requires NumPy on first access to a native VECTOR output with
        decode_vector=True.

        Raises:
            DataError: A field cannot be decoded, including malformed JSON (65545).
            UnicodeDecodeError: Strict text decoding encounters invalid bytes.
            NotSupportedError: The requested output format cannot represent a field (65556).
            OperationalError: A result exceeds its resource limit (65538).
        """
        ...
    @property
    def closed(self) -> bool:
        """Whether the cursor was retired or its streaming connection closed.

        Connection closure blocks new streaming commands, context entry and setters.
        Local reads can still deliver complete trusted rows and pending sets. Crossing
        a saved failure boundary raises the original error. Buffered cursors retain
        their own lifetime. Reading this flag sends no SQL.
        """
        ...
    @property
    def arraysize(self) -> int:
        """Positive fetchmany(None) size. Row cursors default to 1 (PEP 249), columnar cursors to 10_000.
        Reduce arraysize for wide rows to fit result_memory_limit and total_result_memory_limit.
        Local assignment sends no SQL, never changes existing decode
        policy, and fails after this Cursor is closed. Readable after close.
        """
        ...
    @arraysize.setter
    def arraysize(self, value: int) -> None:
        """Raises:
            TypeError: The size is not a non-boolean integer.
            ValueError: The size is not positive.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def rowcount(self) -> int:
        """Current-set row count, or PEP 249's -1 when unknown; readable after close."""
        ...
    @property
    def row_count(self) -> int | None:
        """Current-set row count, or None when unknown; readable after close."""
        ...
    @property
    def affected_rows(self) -> int | None:
        """Alias of row_count; readable after close."""
        ...
    @property
    def lastrowid(self) -> int | None:
        """Current-set actual insert ID, or None; readable after close."""
        ...
    @property
    def last_row_id(self) -> int | None:
        """Alias of lastrowid; readable after close."""
        ...
    @property
    def warning_count(self) -> int | None:
        """Current-set actual warning count, or None before reliable completion."""
        ...
    @property
    def columns(self) -> Columns:
        """Immutable execution-time metadata, available lazily after close."""
        ...
    @property
    def description(self) -> Description | None:
        """PEP 249 metadata, or None without a current row result."""
        ...
    @property
    def decode_json(self) -> bool:
        """Default False. Row cursors return JSON text as str. True parses JSON fields
        into Python values. Malformed, incomplete or out-of-range JSON raises
        DataError without text fallback. TEXT is unaffected. All columnar cursors
        reject decode_json=True with NotSupportedError before sending SQL. Use
        decode_json=False for UTF-8 string columns or a row cursor for Python objects.
        SQL NULL remains None in rows and null in columns.

        With decode_json=True, invalid bytes in any supported character set
        raise DataError (65545) with UnicodeDecodeError as __cause__.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool
        assignment only; other types raise TypeError. Reads and assignments send no
        SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.

        Raises:
            DataError: Decoding a malformed JSON field fails at delivery (65545).
            NotSupportedError: Columnar execution requests decoded JSON (65556).
        """
        ...
    @decode_json.setter
    def decode_json(self, value: bool) -> None:
        """Columnar cursors reject decode_json=True before sending SQL.
        Use decode_json=False for columnar results.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_geometry(self) -> bool:
        """Default False returns GEOMETRY as bytes in rows and binary in columns. True returns a
        read-only Geometry in rows and Arrow struct<srid: uint32, wkb: binary> in
        columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool
        assignment only; other types raise TypeError. Reads and assignments send no SQL.
        Saved values remain readable after close, but assignment after close raises
        InterfaceError.
        """
        ...
    @decode_geometry.setter
    def decode_geometry(self, value: bool) -> None:
        """Enable read-only Geometry in rows and Arrow struct<srid: uint32, wkb: binary>
        in columns.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_vector(self) -> bool:
        """Default False returns VECTOR as bytes in rows and binary in columns. True returns a
        read-only 1D numpy.ndarray[float32] in rows and checks NumPy before sending SQL.
        Columnar output uses Arrow list<float32> without requiring NumPy.
        Even for a columnar CALL, call_output_params uses row decoding and
        requires NumPy on first access to a native VECTOR output with
        decode_vector=True.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool
        assignment only; other types raise TypeError. Reads and assignments send no SQL.
        Saved values remain readable after close, but assignment after close raises
        InterfaceError.
        """
        ...
    @decode_vector.setter
    def decode_vector(self, value: bool) -> None:
        """Enable a read-only 1D numpy.ndarray[float32] in rows or an Arrow
        list<float32> without requiring NumPy in columns. Even for a columnar
        CALL, call_output_params uses row decoding and requires NumPy on first
        access to a native VECTOR output with decode_vector=True.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_set(self) -> bool:
        """Default False returns SET text. With True, row cursors return an ordered
        tuple[str, ...] and columnar cursors return ordered list[str] values (Arrow
        list<utf8>).
        An empty raw SET field yields () in rows or [] in columns. Only
        comma-delimited empty members are preserved. SQL NULL remains None in rows
        and null in columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool
        assignment only; other types raise TypeError. Reads and assignments send no
        SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @decode_set.setter
    def decode_set(self, value: bool) -> None:
        """Enable tuple[str, ...] in rows and ordered list[str] in columns (Arrow
        list<utf8>). An empty raw SET field yields () in rows or [] in columns.
        Only comma-delimited empty members are preserved.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_bit(self) -> bool:
        """Default False preserves exact BIT bytes including leading zeros (bytes in
        rows, binary in columns). True interprets BIT as unsigned big-endian integers
        (int in rows, uint64 in columnar output), never bool. Invalid BIT contents
        raise DataError. SQL NULL remains None in rows and null in columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool
        assignment only; other types raise TypeError. Reads and assignments send no
        SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @decode_bit.setter
    def decode_bit(self, value: bool) -> None:
        """Enable unsigned big-endian integers (int in rows, uint64 in columnar
        output), never bool.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def use_decimal(self) -> bool:
        """Default True returns exact decimal.Decimal values in rows. Exact columnar
        output requires reliable precision and scale and uses Decimal128 up to
        precision 38 or Decimal256 up to 76. Polars cannot represent Decimal256. False
        uses correctly rounded binary64 (float in rows, float64 in columns),
        potentially losing precision. Invalid or non-finite values raise DataError.
        SQL NULL remains None in rows and null in columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool
        assignment only; other types raise TypeError. Reads and assignments send no
        SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @use_decimal.setter
    def use_decimal(self, value: bool) -> None:
        """Enable decimal.Decimal values in rows and Decimal128 up to precision
        38 or Decimal256 up to 76 in columns. Polars cannot represent Decimal256.
        Disable for float in rows, float64 in columns.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def use_timedelta(self) -> bool:
        """Default True returns MySQL TIME as datetime.timedelta in rows or duration[us]
        in columnar output, including negative and multi-day durations. With False,
        rows return datetime.time, Arrow and pandas use time64[us], and Polars uses
        Time (nanosecond storage, microsecond input precision). In this mode, negative
        values and durations of at least 24 hours raise DataError. SQL NULL remains
        None in rows and null in columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool
        assignment only; other types raise TypeError. Reads and assignments send no
        SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @use_timedelta.setter
    def use_timedelta(self, value: bool) -> None:
        """Disable for datetime.time where representable. Arrow and pandas use
        time64[us]. Polars uses Time (nanosecond storage, microsecond input precision).

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_text_strict(self) -> bool:
        """Default True raises UnicodeDecodeError for invalid text bytes in rows. False
        preserves undecodable bytes in rows through surrogateescape without
        replacement characters. All columnar text must be valid UTF-8 after decoding.
        Invalid text raises a decoding error even with False, with no surrogateescape
        fallback. Use CAST(... AS BINARY) for raw bytes. Binary fields and input
        encoding are unaffected. SQL NULL remains None in rows and null in columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool
        assignment only; other types raise TypeError. Reads and assignments send no
        SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @decode_text_strict.setter
    def decode_text_strict(self, value: bool) -> None:
        """Disable for surrogateescape in rows. Columns still require valid UTF-8.
        Use CAST(... AS BINARY) for raw bytes.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_date_strict(self) -> bool:
        """Default True raises DataError for zero or unrepresentable DATE/DATETIME
        values. With False, row cursors return str for these dates. Text protocol
        preserves the received spelling. Binary protocol formats the components using
        the reported fractional precision (e.g. '0000-00-00 00:00:00.000000' at
        precision 6). Inconsistent precision or components outside the canonical
        display format raise DataError. Malformed wire values still raise protocol
        errors. Valid row values retain date/datetime types. All columnar cursors
        strictly validate calendar dates and raise DataError for zero or
        unrepresentable dates without string fallback. Use CAST(... AS CHAR) for text
        or CAST(... AS BINARY) for bytes. TIME follows use_timedelta. SQL NULL remains
        None in rows and null in columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool
        assignment only; other types raise TypeError. Reads and assignments send no
        SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @decode_date_strict.setter
    def decode_date_strict(self, value: bool) -> None:
        """Disable so row cursors return str for invalid dates. Columns validate
        without string fallback. Use CAST(... AS BINARY) to preserve raw bytes.

        Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...

@final
class Cursor(_CursorCore[tuple[object, ...], tuple[tuple[object, ...], ...], int]):
    """Independent buffered tuple rows; default Connection.cursor() result.

    Complete owned results remain locally fetchable after Connection close;
    this Cursor's own close forbids further fetch. Current-set rows remain
    available for backward scroll after EOF until abandoned or replaced.
    """

@final
class DictCursor(_CursorCore[dict[str, object], tuple[dict[str, object], ...], int]):
    """Buffered rows are independent mutable dicts using unique Columns.keys.

    Batch fetch outer containers remain tuple. Immutable key strings can be
    shared by result, and editing one row never changes another. The buffered
    lifetime/scroll rules are identical to the tuple row family.
    """

@final
class SSCursor(_CursorCore[tuple[object, ...], tuple[tuple[object, ...], ...], int | None]):
    """Forward-only tuple rows; a streaming request returns at complete metadata.

    No row is prefetched to learn its count. Prepared callproc with explicit
    OUT/INOUT alone may inspect up to two native rows for the real output flag.
    Unread response ownership prevents
    another command without blocking. Explicit close can drain safely; abandoning
    its last reader retires the connection. Connection close does not drain it.
    Server routines must keep character_set_results stable within an unread
    row result; execute documents detection limits and the buffered alternative.
    """

@final
class SSDictCursor(_CursorCore[dict[str, object], tuple[dict[str, object], ...], int | None]):
    """Forward-only independent dict rows; shares the SS lifetime/count contract.

    Per-row keys follow Columns.keys, batch fetch outer containers are tuple,
    and fetchall still materializes every remaining Python row.
    """


@final
class ArrowCursor(_CursorCore[Any, Any, int]):
    """Buffered pyarrow.Table results. Default arraysize = 10_000.
    fetchone() returns one row in this format or None at EOF.
    fetchmany() and fetchall() preserve the full schema for zero rows.
    Iteration yields batches of up to arraysize rows.
    Use decode_json=False for UTF-8 JSON strings. Text and calendar dates
    are always strict, even when row fallback options are enabled.
    """

@final
class SSArrowCursor(_CursorCore[Any, Any, int | None]):
    """Streaming pyarrow.Table results. Default arraysize = 10_000.
    fetchone() returns one row in this format or None at EOF.
    fetchmany() and fetchall() preserve the full schema for zero rows.
    Iteration yields batches of up to arraysize rows.
    Use decode_json=False for UTF-8 JSON strings. Text and calendar dates
    are always strict, even when row fallback options are enabled.
    """

@final
class PandasCursor(_CursorCore[Any, Any, int]):
    """Buffered pandas.DataFrame results. Default arraysize = 10_000.
    Requires pyarrow at runtime and uses only Arrow-backed dtypes.
    fetchone() returns one row in this format or None at EOF.
    fetchmany() and fetchall() preserve the full schema for zero rows.
    Iteration yields batches of up to arraysize rows.
    Use decode_json=False for UTF-8 JSON strings. Text and calendar dates
    are always strict, even when row fallback options are enabled.
    """

@final
class SSPandasCursor(_CursorCore[Any, Any, int | None]):
    """Streaming pandas.DataFrame results. Default arraysize = 10_000.
    Requires pyarrow at runtime and uses only Arrow-backed dtypes.
    fetchone() returns one row in this format or None at EOF.
    fetchmany() and fetchall() preserve the full schema for zero rows.
    Iteration yields batches of up to arraysize rows.
    Use decode_json=False for UTF-8 JSON strings. Text and calendar dates
    are always strict, even when row fallback options are enabled.
    """

@final
class PolarsCursor(_CursorCore[Any, Any, int]):
    """Buffered polars.DataFrame results. Default arraysize = 10_000.
    fetchone() returns one row in this format or None at EOF.
    fetchmany() and fetchall() preserve the full schema for zero rows.
    Iteration yields batches of up to arraysize rows.
    Use decode_json=False for UTF-8 JSON strings. Text and calendar dates
    are always strict, even when row fallback options are enabled.
    """

@final
class SSPolarsCursor(_CursorCore[Any, Any, int | None]):
    """Streaming polars.DataFrame results. Default arraysize = 10_000.
    fetchone() returns one row in this format or None at EOF.
    fetchmany() and fetchall() preserve the full schema for zero rows.
    Iteration yields batches of up to arraysize rows.
    Use decode_json=False for UTF-8 JSON strings. Text and calendar dates
    are always strict, even when row fallback options are enabled.
    """

@final
class Geometry:
    """Immutable MySQL geometry. Child geometries share the underlying WKB buffer."""
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    @classmethod
    def from_wkb(cls, wkb: bytes, srid: int = 0) -> Self:
        """Create a geometry from bytes containing two-dimensional OGC WKB.
        The SRID defaults to zero and must be a non-boolean int in 0..=4294967295.
        Validation checks structure only, preserving byte order and non-finite coordinates.

        Raises:
            TypeError: The payload or SRID has the wrong type.
            ValueError: The geometry is malformed or the SRID is out of range.
        """
        ...
    @classmethod
    def from_raw(cls, raw: bytes) -> Self:
        """Create a geometry from bytes containing a MySQL geometry field.
        Read one four-byte little-endian SRID followed by two-dimensional OGC WKB.
        Validation checks structure only, preserving byte order and non-finite coordinates.

        Raises:
            TypeError: The raw field is not bytes.
            ValueError: The raw field is truncated or contains malformed geometry data.
        """
        ...
    @property
    def srid(self) -> int:
        """Spatial reference identifier of the original field."""
        ...
    @property
    def geometry_type(self) -> Literal[
        "Point", "LineString", "Polygon", "MultiPoint", "MultiLineString",
        "MultiPolygon", "GeometryCollection",
    ]:
        """OGC geometry type name."""
        ...
    @property
    def wkb(self) -> bytes:
        """Original WKB without the MySQL SRID prefix."""
        ...
    @property
    def is_empty(self) -> bool:
        """Whether the geometry contains no coordinate pairs."""
        ...
    @property
    def coordinates(self) -> tuple[Any, ...] | None:
        """Nested coordinates, or None for a GeometryCollection."""
        ...
    @property
    def geometries(self) -> tuple[Geometry, ...]:
        """Immediate children, or an empty tuple for a simple geometry."""
        ...
    def __eq__(self, other: object, /) -> bool: ...
    def __ne__(self, other: object, /) -> bool: ...
    def __hash__(self) -> int: ...
    def __repr__(self) -> str: ...

@final
class Vector:
    """Immutable vector of 1 to 16,383 finite float32 values.

    Pass a Vector or an exact built-in list or tuple (no subclasses such as
    namedtuple). Elements must be finite ints or floats, excluding bool,
    Decimal and Fraction. If NumPy is already loaded, real NumPy scalars
    are also accepted as elements, and a one-dimensional real numeric
    ndarray can be passed directly.
    Vector(data) rejects array.array, bytearray and memoryview. Synchronize
    access to mutable buffers and convert their values to immutable bytes
    in little-endian float32 format before calling Vector.from_bytes(raw).
    Equality and hashing use the little-endian bytes, including signed zero.

    Raises:
        TypeError: An unsupported container or element was supplied.
        ValueError: A dimension or a float32 value is invalid.
    """
    def __new__(cls, data: Vector | list[Any] | tuple[object, ...] | _ArrayInput, /) -> Self:
        """Create and return a new object.  See help(type) for accurate signature."""
        ...
    @classmethod
    def from_bytes(cls, raw: bytes) -> Self:
        """Copy bytes containing finite little-endian float32 elements.

        Raises:
            TypeError: The payload must be bytes.
            ValueError: The length or a float32 value is invalid.
        """
        ...
    @property
    def dimension(self) -> int:
        """Number of float32 elements."""
        ...
    @property
    def bytes(self) -> bytes:
        """A copy of the little-endian float32 payload."""
        ...
    @property
    def values(self) -> tuple[float, ...]:
        """The float32 values as a lazily cached tuple of Python floats."""
        ...
    def to_numpy(self) -> Any:
        """Return a read-only one-dimensional NumPy float32 array backed by owned bytes.

        Raises:
            ModuleNotFoundError: NumPy is missing.
            ImportError: NumPy is too old or lacks a callable frombuffer or dtype.
        """
        ...
    def __len__(self) -> int:
        """Return len(self)."""
        ...
    def __eq__(self, other: object, /) -> bool:
        """Return self==value."""
        ...
    def __ne__(self, other: object, /) -> bool:
        """Return self!=value."""
        ...
    def __hash__(self) -> int:
        """Return hash(self)."""
        ...
    def __repr__(self) -> str:
        """Return repr(self)."""
        ...

@final
class ConnectOptions:
    """Immutable connection settings with reusable TLS and pinned key material."""
    def __init__(self, *,
        user: str,
        password: str | None = None,
        host: str = '127.0.0.1',
        port: int = 3306,
        database: str | None = None,
        unix_socket: PathInput | None = None,
        ssl: SSL | None = None,
        server_public_key: PathInput | bytes | None = None,
        compression: _Algorithms | Compression | None = None,
        multi_statements: bool = True,
        local_infile: bool = False,
        charset: str | None = None,
        collation: str | None = None,
        autocommit: bool = True,
        sql_mode: str | None = None,
        init_sql: str | list[str] | tuple[str, ...] | None = None,
        connect_timeout: int | float | None = 10,
        read_timeout: int | float | None = None,
        write_timeout: int | float | None = None,
        operation_timeout: int | float | None = None,
        tcp_keepalive: int | None = 60,
        net_read_timeout: int | None = None,
        net_write_timeout: int | None = None,
        wait_timeout: int | None = None,
        innodb_lock_wait_timeout: int | None = None,
        decode_json: bool = False,
        decode_geometry: bool = False,
        decode_vector: bool = False,
        decode_set: bool = False,
        decode_bit: bool = False,
        use_decimal: bool = True,
        use_timedelta: bool = True,
        decode_text_strict: bool = True,
        decode_date_strict: bool = True,
        max_allowed_packet: int | str = '64MB',
        max_received_packet: int | str = '64MB',
        result_memory_limit: int | str = '256MB',
        total_result_memory_limit: int | str = '512MB',
        statement_cache_size: int = 64,
    ) -> None:
        """Validate settings without opening a connection.

        Raises:
            TypeError: An option has the wrong type.
            ValueError: A token, range, option combination or static packet size is invalid.
            OSError: A configured key file cannot be read.
        """
    @classmethod
    def from_url(cls, url: str) -> Self:
        """Parse a mysql:// URL without connecting.

        Raises:
            TypeError: The URL is not a string.
            ValueError: The URL or its settings are invalid.
        """
    def replace(self, /, *,
        user: str = ...,
        password: str | None = ...,
        host: str = ...,
        port: int = ...,
        database: str | None = ...,
        unix_socket: PathInput | None = ...,
        ssl: SSL | None = ...,
        server_public_key: PathInput | bytes | None = ...,
        compression: _Algorithms | Compression | None = ...,
        multi_statements: bool = ...,
        local_infile: bool = ...,
        charset: str | None = ...,
        collation: str | None = ...,
        autocommit: bool = ...,
        sql_mode: str | None = ...,
        init_sql: str | list[str] | tuple[str, ...] | None = ...,
        connect_timeout: int | float | None = ...,
        read_timeout: int | float | None = ...,
        write_timeout: int | float | None = ...,
        operation_timeout: int | float | None = ...,
        tcp_keepalive: int | None = ...,
        net_read_timeout: int | None = ...,
        net_write_timeout: int | None = ...,
        wait_timeout: int | None = ...,
        innodb_lock_wait_timeout: int | None = ...,
        decode_json: bool = ...,
        decode_geometry: bool = ...,
        decode_vector: bool = ...,
        decode_set: bool = ...,
        decode_bit: bool = ...,
        use_decimal: bool = ...,
        use_timedelta: bool = ...,
        decode_text_strict: bool = ...,
        decode_date_strict: bool = ...,
        max_allowed_packet: int | str = ...,
        max_received_packet: int | str = ...,
        result_memory_limit: int | str = ...,
        total_result_memory_limit: int | str = ...,
        statement_cache_size: int = ...,
    ) -> Self:
        """Return independent options, retaining omitted fields.

        Raises:
            TypeError: An option has the wrong type.
            ValueError: A token, range, option combination or static packet size is invalid.
            OSError: A configured key file cannot be read.
        """
    def __replace__(self, /, *,
        user: str = ...,
        password: str | None = ...,
        host: str = ...,
        port: int = ...,
        database: str | None = ...,
        unix_socket: PathInput | None = ...,
        ssl: SSL | None = ...,
        server_public_key: PathInput | bytes | None = ...,
        compression: _Algorithms | Compression | None = ...,
        multi_statements: bool = ...,
        local_infile: bool = ...,
        charset: str | None = ...,
        collation: str | None = ...,
        autocommit: bool = ...,
        sql_mode: str | None = ...,
        init_sql: str | list[str] | tuple[str, ...] | None = ...,
        connect_timeout: int | float | None = ...,
        read_timeout: int | float | None = ...,
        write_timeout: int | float | None = ...,
        operation_timeout: int | float | None = ...,
        tcp_keepalive: int | None = ...,
        net_read_timeout: int | None = ...,
        net_write_timeout: int | None = ...,
        wait_timeout: int | None = ...,
        innodb_lock_wait_timeout: int | None = ...,
        decode_json: bool = ...,
        decode_geometry: bool = ...,
        decode_vector: bool = ...,
        decode_set: bool = ...,
        decode_bit: bool = ...,
        use_decimal: bool = ...,
        use_timedelta: bool = ...,
        decode_text_strict: bool = ...,
        decode_date_strict: bool = ...,
        max_allowed_packet: int | str = ...,
        max_received_packet: int | str = ...,
        result_memory_limit: int | str = ...,
        total_result_memory_limit: int | str = ...,
        statement_cache_size: int = ...,
    ) -> Self:
        """Return independent options, retaining omitted fields.

        Raises:
            TypeError: An option has the wrong type.
            ValueError: A token, range, option combination or static packet size is invalid.
            OSError: A configured key file cannot be read.
        """
    @property
    def user(self) -> str: ...
    @property
    def has_password(self) -> bool: ...
    @property
    def host(self) -> str | None: ...
    @property
    def port(self) -> int | None: ...
    @property
    def database(self) -> str | None: ...
    @property
    def unix_socket(self) -> str | None: ...
    @property
    def ssl(self) -> SSL | None: ...
    @property
    def has_server_public_key(self) -> bool: ...
    @property
    def compression(self) -> Compression | None: ...
    @property
    def multi_statements(self) -> bool: ...
    @property
    def local_infile(self) -> bool: ...
    @property
    def charset(self) -> str: ...
    @property
    def collation(self) -> str: ...
    @property
    def autocommit(self) -> bool: ...
    @property
    def sql_mode(self) -> str | None: ...
    @property
    def init_sql(self) -> tuple[str, ...]: ...
    @property
    def connect_timeout(self) -> int | float | None: ...
    @property
    def read_timeout(self) -> int | float | None: ...
    @property
    def write_timeout(self) -> int | float | None: ...
    @property
    def operation_timeout(self) -> int | float | None: ...
    @property
    def tcp_keepalive(self) -> int | None: ...
    @property
    def net_read_timeout(self) -> int | None: ...
    @property
    def net_write_timeout(self) -> int | None: ...
    @property
    def wait_timeout(self) -> int | None: ...
    @property
    def innodb_lock_wait_timeout(self) -> int | None: ...
    @property
    def decode_json(self) -> bool: ...
    @property
    def decode_geometry(self) -> bool: ...
    @property
    def decode_vector(self) -> bool: ...
    @property
    def decode_set(self) -> bool: ...
    @property
    def decode_bit(self) -> bool: ...
    @property
    def use_decimal(self) -> bool: ...
    @property
    def use_timedelta(self) -> bool: ...
    @property
    def decode_text_strict(self) -> bool: ...
    @property
    def decode_date_strict(self) -> bool: ...
    @property
    def max_allowed_packet(self) -> int: ...
    @property
    def max_received_packet(self) -> int: ...
    @property
    def result_memory_limit(self) -> int: ...
    @property
    def statement_cache_size(self) -> int:
        """Maximum SQL entries per physical connection (0 through 4096). Zero disables caching. Readable after close."""
        ...
    @property
    def total_result_memory_limit(self) -> int: ...

@overload
def connect(options: ConnectOptions, /) -> Connection:
    """Open a connection using only the supplied immutable options.

    Raises:
        TypeError: An option has the wrong type.
        ValueError: A token, range, option combination or static packet size is invalid.
        OSError: A configured key file cannot be read.
        OperationalTimeoutError: The connection deadline expires (65552).
        OperationalError: Transport (65548), TLS (65549) or authentication (65550) fails.
        NotSupportedError: The MySQL server version or a required feature is unsupported (65551).
        DatabaseError: MySQL rejects the connection or session setup.
    """
@overload
def connect(*,
    user: str,
    password: str | None = None,
    host: str = '127.0.0.1',
    port: int = 3306,
    database: str | None = None,
    unix_socket: PathInput | None = None,
    ssl: SSL | None = None,
    server_public_key: PathInput | bytes | None = None,
    compression: _Algorithms | Compression | None = None,
    multi_statements: bool = True,
    local_infile: bool = False,
    charset: str | None = None,
    collation: str | None = None,
    autocommit: bool = True,
    sql_mode: str | None = None,
    init_sql: str | list[str] | tuple[str, ...] | None = None,
    connect_timeout: int | float | None = 10,
    read_timeout: int | float | None = None,
    write_timeout: int | float | None = None,
    operation_timeout: int | float | None = None,
    tcp_keepalive: int | None = 60,
    net_read_timeout: int | None = None,
    net_write_timeout: int | None = None,
    wait_timeout: int | None = None,
    innodb_lock_wait_timeout: int | None = None,
    decode_json: bool = False,
    decode_geometry: bool = False,
    decode_vector: bool = False,
    decode_set: bool = False,
    decode_bit: bool = False,
    use_decimal: bool = True,
    use_timedelta: bool = True,
    decode_text_strict: bool = True,
    decode_date_strict: bool = True,
    max_allowed_packet: int | str = '64MB',
    max_received_packet: int | str = '64MB',
    result_memory_limit: int | str = '256MB',
    total_result_memory_limit: int | str = '512MB',
    statement_cache_size: int = 64,
) -> Connection:
    """Create and fully initialize a native sync MySQL connection.

    decode_geometry and decode_vector default to False and require exact bools.
    New cursors copy these defaults. In rows, True decodes GEOMETRY as Geometry
    and VECTOR as a read-only 1D NumPy float32 array. Columnar output uses an
    Arrow struct with srid and wkb fields and an Arrow list<float32>, respectively.
    False keeps the original bytes in rows and binary values in columns.

    tcp_keepalive accepts non-boolean int seconds from 1 through 32767 (default 60)
    or None to disable probes. The interval is 10 seconds with the OS retry count.
    Omit tcp_keepalive for Unix sockets.

    Client connect_timeout defaults to 10; read/write/operation_timeout to None.
    Use int or float seconds or None to disable the applicable client limit.
    Subclasses use their stored numeric value. Boolean values are rejected. Positive finite values
    must be at least 1 ns and round to nearest ns with ties to even. Integer
    seconds never pass through float. Getters return exact int for whole seconds,
    float for fractional seconds, and None when disabled. Type/value errors raise TypeError/ValueError.
    Establishment includes preparation/authentication/initialization; operation
    timeout covers later complete commands, not buffered fetch or transaction-body
    code. Progress restarts only read/write waits. No extra network cleanup grace
    or implied SQL cancellation/rollback follows expiry.

    MySQL server SESSION net_read_timeout (upload), net_write_timeout (download),
    wait_timeout (idle) and innodb_lock_wait_timeout (row lock) default to None:
    preserve then confirm their actual server values. Supplied positive non-boolean int values
    are initialized together where possible; MySQL decides upper normalization.
    Later remote changes use explicit set_* methods; local runtime timeouts use
    property assignment. See each property's precise lifecycle/unknown semantics.

    multi_statements defaults to True and accepts exact bool; switching later uses
    set_multi_statements(). local_infile defaults to False and accepts exact bool;
    an upload additionally needs an explicit load_local source.
    compression accepts one lowercase algorithm, a nonempty list or tuple,
    or a reusable Compression. Only the URL query accepts comma-separated names.
    None disables compression; only explicit uncompressed permission allows raw
    fallback. A shorthand zstd connection uses level 3. Actual negotiated facts
    are reported by Connection.compression, independently of input configuration.

    Explicit utf8mb3 is BMP-only UTF-8, including strict input/output boundaries.
    The historical utf8 and utf-8 aliases continue to select utf8mb4. Binary
    parameter and result roles do not become text because of charset selection.

    init_sql is None, one nonempty SQL str or a nonempty list/tuple of nonempty str.
    After normal initialization, every step and all its results complete under
    the original connect deadline and are discarded; strings are not split at
    semicolons. The final real settings and transaction are retained without an
    automatic commit/rollback. Required final UTC/session conditions still apply.
    A failed step stops later steps and does not undo already committed effects.

    server_public_key is an explicit trusted RSA SubjectPublicKeyInfo PEM source.
    str and PathLike represent paths; top-level bytes represent PEM contents,
    even when they look like a filename. PathLike returning bytes is still a
    path. None means no source. No guessing, arbitrary conversion, DER/PKCS#1/
    certificate extraction, aliases or network key fetching occurs. Explicit bad
    material fails preparation even if TLS/fast authentication would not use it.
    This key does not encrypt later SQL/results or authenticate the peer itself.
    """
    ...

@overload
def aconnect(options: ConnectOptions, /) -> _AsyncAcquire:
    """Use one positional ConnectOptions snapshot. Return a single-use acquisition without
    opening a socket. Await it on the running loop or use async with. Cancellation propagates
    and pending resources are released.

    The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap the
    call in async def before applying @retry.

    Raises:
        TypeError: An option has the wrong type.
        ValueError: A token, range, option combination or static packet size is invalid.
        OSError: A configured key file cannot be read.
        OperationalTimeoutError: The connection deadline expires (65552).
        OperationalError: Transport (65548), TLS (65549) or authentication (65550) fails.
        NotSupportedError: The MySQL server version or a required feature is unsupported (65551).
        DatabaseError: MySQL rejects the connection or session setup.
        InterfaceError: The acquisition runs on a foreign event loop (65560).
        CancelledError: The caller cancels acquisition.
    """
    ...
@overload
def aconnect(*,
    user: str,
    password: str | None = None,
    host: str = '127.0.0.1',
    port: int = 3306,
    database: str | None = None,
    unix_socket: PathInput | None = None,
    ssl: SSL | None = None,
    server_public_key: PathInput | bytes | None = None,
    compression: _Algorithms | Compression | None = None,
    multi_statements: bool = True,
    local_infile: bool = False,
    charset: str | None = None,
    collation: str | None = None,
    autocommit: bool = True,
    sql_mode: str | None = None,
    init_sql: str | list[str] | tuple[str, ...] | None = None,
    connect_timeout: int | float | None = 10,
    read_timeout: int | float | None = None,
    write_timeout: int | float | None = None,
    operation_timeout: int | float | None = None,
    tcp_keepalive: int | None = 60,
    net_read_timeout: int | None = None,
    net_write_timeout: int | None = None,
    wait_timeout: int | None = None,
    innodb_lock_wait_timeout: int | None = None,
    decode_json: bool = False,
    decode_geometry: bool = False,
    decode_vector: bool = False,
    decode_set: bool = False,
    decode_bit: bool = False,
    use_decimal: bool = True,
    use_timedelta: bool = True,
    decode_text_strict: bool = True,
    decode_date_strict: bool = True,
    max_allowed_packet: int | str = '64MB',
    max_received_packet: int | str = '64MB',
    result_memory_limit: int | str = '256MB',
    total_result_memory_limit: int | str = '512MB',
    statement_cache_size: int = 64,
) -> _AsyncAcquire:
    """Supply user and connection keywords as for connect. Timeouts are seconds and packet and
    memory limits accept byte counts or size strings. Invalid settings fail during
    preparation. Return a single-use acquisition without opening a socket. Await it on the
    running loop or use async with. Cancellation propagates and pending resources are
    released.

    The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap the
    call in async def before applying @retry.
    """
    ...

@final
class _AsyncAcquire:
    """Single-use acquisition from aconnect or AsyncPool.acquire. Await once and close explicitly
    in finally, or use async with for automatic cleanup. Reuse fails even after an
    unsuccessful acquisition.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.

    Raises:
        TypeError: Pickling this native object is unsupported.
        InterfaceError: The operation runs outside the owning event loop (65560).
    """
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    def __await__(self) -> Generator[Any, None, AsyncConnection]:
        """Consume the acquisition once and yield the connection on completion. Close that
        connection explicitly in finally when using await.

        Raises:
            InterfaceError: The pool is closed or unavailable (65559).
            OperationalError: Queued acquisitions and warmup followers reach max_waiting (65558).
            OperationalError: Transport fails during connection setup (65548).
            NotSupportedError: The MySQL server version or a required feature is unsupported (65551).
            OperationalTimeoutError: A new connection reaches its connect_timeout first (65552)
                or the overall checkout reaches acquire_timeout first (65557).
            DatabaseError: A new session cannot be established.
            InterfaceError: The acquisition has already been consumed (65537).
        """
        ...
    async def __aenter__(self) -> AsyncConnection:
        """Start acquisition on the running loop and return the connection. Reusing this owner
        fails. Cancellation abandons the pending acquisition.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            InterfaceError: The pool is closed or unavailable (65559).
            OperationalError: Queued acquisitions and warmup followers reach max_waiting (65558).
            OperationalError: Transport fails during connection setup (65548).
            NotSupportedError: The MySQL server version or a required feature is unsupported (65551).
            OperationalTimeoutError: A new connection reaches its connect_timeout first (65552)
                or the overall checkout reaches acquire_timeout first (65557).
            DatabaseError: A new session cannot be established.
            InterfaceError: The acquisition has already been consumed (65537).
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def __aexit__(self, typ: object, value: object, traceback: object, /) -> None:
        """Close or return the acquired connection. Pass the exception type, value and traceback
        positionally. Return None without suppressing the primary error. Cancellation skips
        network cleanup.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            OperationalError: During settlement or cleanup, transport fails (65548) or a
                response is malformed (65539) and no earlier error takes precedence.
            DatabaseError: Settlement or cleanup fails without an earlier primary error.
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...

_AsyncCursorT = TypeVar("_AsyncCursorT", bound="_AsyncCursorCore[Any, Any, Any]", covariant=True)

@final
class _AsyncTransaction(Generic[_AsyncCursorT]):
    """A single-use transaction on an existing connection. Entry yields the selected cursor. Exit
    closes the cursor and settles the transaction without closing a healthy connection.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.

    Raises:
        TypeError: Pickling this native object is unsupported.
        InterfaceError: The operation runs outside the owning event loop (65560).
    """
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    async def __aenter__(self) -> _AsyncCursorT:
        """Begin a transaction and return the selected cursor. Check output dependencies before
        BEGIN. A busy connection rejects entry.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            ModuleNotFoundError: A required optional output dependency is not installed.
            NotSupportedError: Before sending SQL, columnar preflight rejects decode_json=True
                or an incompatible output dependency (65556).
            OperationalError: After sending, transport I/O fails (65548) or the response
                violates the packet protocol (65539).
            DatabaseError: Starting the transaction fails.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def __aexit__(self, typ: object, value: object, traceback: object, /) -> None:
        """Close the cursor, commit on success or roll back on ordinary failure. Pass the
        exception type, value and traceback positionally. Return None without suppressing the
        primary error. Cancellation skips network cleanup.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            OperationalError: During settlement or cleanup, transport fails (65548) or a
                response is malformed (65539) and no earlier error takes precedence.
            DatabaseError: Settlement or cleanup fails without an earlier primary error.
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...

@final
class AsyncPool:
    """A pool bound to the first running event loop that uses it. Pass immutable options and size
    limits. Checkout is lazy and queued borrowers wait in FIFO order. Use separate checkouts
    for concurrent commands. A foreign loop raises InterfaceError. Closing wakes waiters and
    lets outstanding checkouts finish.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.

    Raises:
        TypeError: Pickling this native object is unsupported.
        InterfaceError: The operation runs outside the owning event loop (65560).
    """
    def __new__(cls, options: ConnectOptions, /, *, min_size: int = 1, max_size: int = 10,
                acquire_timeout: int | float | None = 30, max_idle_time: int | float | None = 600,
                max_lifetime: int | float | None = 3600, max_waiting: int | None = 1000) -> Self:
        """Create a lazy pool from positional options. Bound concurrent slots with max_size and
        queued borrowers with max_waiting. Time limits use seconds. Invalid limits fail before
        checkout.

        max_size accepts 1 through 65535. max_waiting defaults to 1000 and accepts
        0 through 65535 or None for unlimited waiting. Zero forbids queuing.
        Waiting acquisitions and followers of an active open share this limit.

        Raises:
            TypeError: Options or limits have the wrong type, including boolean sizes.
            ValueError: A limit is out of range or min_size exceeds max_size.
        """
        ...
    @property
    def options(self) -> ConnectOptions:
        """Immutable settings for every new physical connection. Reading this snapshot never
        starts a checkout.
        """
        ...
    @property
    def min_size(self) -> int:
        """Number of sessions requested by open during warmup. Lazy checkout does not require
        prior warmup.
        """
        ...
    @property
    def max_size(self) -> int:
        """Upper bound on pool slots, including connections in progress. Additional borrowers may
        have to queue.
        """
        ...
    @property
    def max_waiting(self) -> int | None:
        """Combined limit for queued acquisitions and warmup followers. None removes the cap.
        """
        ...
    @property
    def closed(self) -> bool:
        """Whether the pool has been sealed against new acquisitions. Existing borrowers may
        still be active.
        """
        ...
    @property
    def acquire_timeout(self) -> int | float | None:
        """Checkout budget in seconds, or None for no checkout deadline. This does not change
        command timeouts.
        """
        ...
    @property
    def max_idle_time(self) -> int | float | None:
        """Idle expiry threshold in seconds. None disables idle expiry without changing the
        lifetime limit.
        """
        ...
    @property
    def max_lifetime(self) -> int | float | None:
        """Maximum session age in seconds. None disables age expiry. An active borrower can still
        finish.
        """
        ...
    async def open(self) -> None:
        """Warm min_size connections concurrently and return None. Concurrent callers share the
        warmup on the owning loop. A failed warmup may be retried.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Concurrent callers follow one warmup. A rejected follower increments rejections.

        Raises:
            InterfaceError: The pool is closed or unavailable (65559).
            OperationalError: Queued acquisitions and warmup followers reach max_waiting (65558).
            OperationalError: Transport fails during connection setup (65548).
            NotSupportedError: The MySQL server version or a required feature is unsupported (65551).
            OperationalTimeoutError: A warmup connection reaches connect_timeout (65552).
            DatabaseError: Warmup cannot establish a session.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def close(self) -> None:
        """Permanently stop checkout, wake waiters and close idle sessions concurrently. Return
        None without waiting for borrowed sessions to finish. Cancellation propagates.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Ordinary remote idle QUIT failures discard the session. For control-flow
        exceptions that are not instances of Exception, a new exception in the
        parent task takes precedence, followed by a child task's exception other
        than cancellation. Child cancellation never overrides a primary error.
        Ordinary local failures propagate if there is no primary error. Otherwise,
        they are attached to it as diagnostics. Completed shutdown failures are
        retained in session order even on timeout or cancellation.

        Raises:
            InternalError: Native session ownership is inconsistent (65547).
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    def acquire(self) -> _AsyncAcquire:
        """Return a single-use acquisition. Await it or enter it with async with on the pool
        loop. Checkout can fail on timeout, queue rejection or closure.

        Raises:
            InterfaceError: The pool is closed or unavailable (65559).
            OperationalError: Queued acquisitions and warmup followers reach max_waiting (65558).
            OperationalError: Transport fails during connection setup (65548).
            NotSupportedError: The MySQL server version or a required feature is unsupported (65551).
            OperationalTimeoutError: A new connection reaches its connect_timeout first (65552)
                or the overall checkout reaches acquire_timeout first (65557).
            DatabaseError: A new session cannot be established.
        """
        ...
    def transaction(self) -> _AsyncPoolTransaction:
        """Return a single-use async context that checks out a connection and starts a
        transaction on entry. Exit returns the session after settlement or retires it.

        Create a scope now. Pool closure is checked on context entry, before checkout.

        Raises:
            InterfaceError: Entering the scope on a closed pool fails (65559).
        """
        ...
    def stats(self) -> PoolStats:
        """Return an immutable PoolStats snapshot without network I/O. Subsequent checkout and
        cancellation events do not change this snapshot.

        Raises:
            MemoryError: The snapshot cannot be allocated.
        """
        ...
    async def __aenter__(self) -> Self:
        """Await shared warmup and return this pool on its owning loop. A closed pool rejects
        entry.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Concurrent callers follow one warmup. A rejected follower increments rejections.

        Raises:
            InterfaceError: The pool is closed or unavailable (65559).
            OperationalError: Queued acquisitions and warmup followers reach max_waiting (65558).
            OperationalError: Transport fails during connection setup (65548).
            NotSupportedError: The MySQL server version or a required feature is unsupported (65551).
            OperationalTimeoutError: A warmup connection reaches connect_timeout (65552).
            DatabaseError: Warmup cannot establish a session.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def __aexit__(self, typ: object, value: object, traceback: object, /) -> None:
        """Seal the pool and release idle connections. Borrowed sessions may finish
        independently. Pass the exception type, value and traceback positionally. Return None
        without suppressing the primary error. Cancellation skips network cleanup.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Ordinary remote idle QUIT failures discard the session. For control-flow
        exceptions that are not instances of Exception, a new exception in the
        parent task takes precedence, followed by a child task's exception other
        than cancellation. Child cancellation never overrides a primary error.
        Ordinary local failures propagate if there is no primary error. Otherwise,
        they are attached to it as diagnostics. Completed shutdown failures are
        retained in session order even on timeout or cancellation.

        Raises:
            InternalError: Native session ownership is inconsistent (65547).
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...

@final
class _AsyncPoolTransaction:
    """A single-use checkout and transaction. Entry yields the borrowed connection. Exit settles
    the transaction and returns or retires the session.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.

    Raises:
        TypeError: Pickling this native object is unsupported.
        InterfaceError: The operation runs outside the owning event loop (65560).
    """
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    async def __aenter__(self) -> AsyncConnection:
        """Acquire a connection and begin a transaction. Return the connection only after
        successful entry. Failure releases or retires the checkout.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            InterfaceError: The pool is closed or unavailable (65559).
            OperationalError: Queued acquisitions and warmup followers reach max_waiting (65558).
            OperationalError: Transport fails during connection setup (65548).
            NotSupportedError: The MySQL server version or a required feature is unsupported (65551).
            OperationalTimeoutError: A new connection reaches its connect_timeout first (65552)
                or the overall checkout reaches acquire_timeout first (65557).
            DatabaseError: A new session cannot be established.
            OperationalError: After sending, transport I/O fails (65548) or the response
                violates the packet protocol (65539).
            DatabaseError: Starting the transaction fails.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def __aexit__(self, typ: object, value: object, traceback: object, /) -> None:
        """Commit on success or roll back on ordinary failure, then return or retire the
        checkout. Pass the exception type, value and traceback positionally. Return None
        without suppressing the primary error. Cancellation skips network cleanup.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            OperationalError: During settlement or cleanup, transport fails (65548) or a
                response is malformed (65539) and no earlier error takes precedence.
            DatabaseError: Settlement or cleanup fails without an earlier primary error.
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...


@final
class AsyncConnection:
    """A MySQL session bound to the acquiring event loop. A foreign loop raises InterfaceError
    and overlapping commands raise InterfaceBusyError immediately. Cancellation propagates and
    retires a session with an unconfirmed request. It cannot establish whether a commit
    succeeded.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.

    Raises:
        TypeError: Pickling this native object is unsupported.
        InterfaceBusyError: Another operation owns the requested resource (65546).
        InterfaceError: The current session state forbids this operation (65537).
        InternalError: A poisoned session lock prevents safe reuse (65547).
        InterfaceError: The operation runs outside the owning event loop (65560).
    """
    def schedule_close(self) -> None:
        """Mark this session for disposal on return without sending SQL. The operation is
        synchronous and has no effect after close.

        Raises:
            TypeError: An argument was supplied to this parameterless method.
        """
        ...
    @property
    def close_scheduled(self) -> bool:
        """Whether disposal on return was requested. This local flag does not confirm that the
        connection has closed.
        """
        ...
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    @overload
    def cursor(self, cursor: _TupleFactory = None, *, streaming: Literal[True],
                   prepared: bool = False) -> AsyncSSCursor:
        """Create a local cursor synchronously. The selector chooses row or columnar output,
        streaming overrides its mode and prepared selects the native protocol. Decode defaults
        are copied now. Selection imports no packages.

        Raises:
            TypeError: The selector, streaming flag or prepared flag is invalid.
            InterfaceError: The connection is closed (65537).
        """
        ...
    @overload
    def cursor(self, cursor: _TupleFactory = None, *, streaming: Literal[False],
                   prepared: bool = False) -> AsyncCursor: ...
    @overload
    def cursor(self, cursor: _TupleBufferedFactory = None, *, streaming: None = None,
                   prepared: bool = False) -> AsyncCursor: ...
    @overload
    def cursor(self, cursor: type[SSCursor] | type[AsyncSSCursor], *, streaming: None = None,
                   prepared: bool = False) -> AsyncSSCursor: ...
    @overload
    def cursor(self, cursor: _TupleFactory = None, *, streaming: bool | None = None,
                   prepared: bool = False) -> AsyncCursor | AsyncSSCursor: ...
    @overload
    def cursor(self, cursor: _DictFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> AsyncSSDictCursor: ...
    @overload
    def cursor(self, cursor: _DictFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> AsyncDictCursor: ...
    @overload
    def cursor(self, cursor: _DictBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> AsyncDictCursor: ...
    @overload
    def cursor(self, cursor: type[SSDictCursor] | type[AsyncSSDictCursor], *, streaming: None = None,
                   prepared: bool = False) -> AsyncSSDictCursor: ...
    @overload
    def cursor(self, cursor: _DictFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> AsyncDictCursor | AsyncSSDictCursor: ...
    @overload
    def cursor(self, cursor: _ArrowFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> AsyncSSArrowCursor: ...
    @overload
    def cursor(self, cursor: _ArrowFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> AsyncArrowCursor: ...
    @overload
    def cursor(self, cursor: _ArrowBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> AsyncArrowCursor: ...
    @overload
    def cursor(self, cursor: type[SSArrowCursor] | type[AsyncSSArrowCursor], *, streaming: None = None,
                   prepared: bool = False) -> AsyncSSArrowCursor: ...
    @overload
    def cursor(self, cursor: _ArrowFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> AsyncArrowCursor | AsyncSSArrowCursor: ...
    @overload
    def cursor(self, cursor: _PandasFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> AsyncSSPandasCursor: ...
    @overload
    def cursor(self, cursor: _PandasFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> AsyncPandasCursor: ...
    @overload
    def cursor(self, cursor: _PandasBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> AsyncPandasCursor: ...
    @overload
    def cursor(self, cursor: type[SSPandasCursor] | type[AsyncSSPandasCursor], *, streaming: None = None,
                   prepared: bool = False) -> AsyncSSPandasCursor: ...
    @overload
    def cursor(self, cursor: _PandasFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> AsyncPandasCursor | AsyncSSPandasCursor: ...
    @overload
    def cursor(self, cursor: _PolarsFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> AsyncSSPolarsCursor: ...
    @overload
    def cursor(self, cursor: _PolarsFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> AsyncPolarsCursor: ...
    @overload
    def cursor(self, cursor: _PolarsBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> AsyncPolarsCursor: ...
    @overload
    def cursor(self, cursor: type[SSPolarsCursor] | type[AsyncSSPolarsCursor], *, streaming: None = None,
                   prepared: bool = False) -> AsyncSSPolarsCursor: ...
    @overload
    def cursor(self, cursor: _PolarsFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> AsyncPolarsCursor | AsyncSSPolarsCursor: ...
    @overload
    def transaction(self, cursor: _TupleFactory = None, *, streaming: Literal[True],
                   prepared: bool = False) -> _AsyncTransaction[AsyncSSCursor]:
        """Return a single-use async transaction context for the selected cursor, streaming mode
        and prepared protocol. Entry copies decode defaults and checks output dependencies
        before BEGIN. Ordinary exceptions trigger rollback.

        Raises:
            TypeError: The selector, streaming flag or prepared flag is invalid.
            InterfaceError: The connection is closed (65537).
        """
        ...
    @overload
    def transaction(self, cursor: _TupleFactory = None, *, streaming: Literal[False],
                   prepared: bool = False) -> _AsyncTransaction[AsyncCursor]: ...
    @overload
    def transaction(self, cursor: _TupleBufferedFactory = None, *, streaming: None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncCursor]: ...
    @overload
    def transaction(self, cursor: type[SSCursor] | type[AsyncSSCursor], *, streaming: None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncSSCursor]: ...
    @overload
    def transaction(self, cursor: _TupleFactory = None, *, streaming: bool | None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncCursor | AsyncSSCursor]: ...
    @overload
    def transaction(self, cursor: _DictFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> _AsyncTransaction[AsyncSSDictCursor]: ...
    @overload
    def transaction(self, cursor: _DictFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> _AsyncTransaction[AsyncDictCursor]: ...
    @overload
    def transaction(self, cursor: _DictBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncDictCursor]: ...
    @overload
    def transaction(self, cursor: type[SSDictCursor] | type[AsyncSSDictCursor], *, streaming: None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncSSDictCursor]: ...
    @overload
    def transaction(self, cursor: _DictFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncDictCursor | AsyncSSDictCursor]: ...
    @overload
    def transaction(self, cursor: _ArrowFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> _AsyncTransaction[AsyncSSArrowCursor]: ...
    @overload
    def transaction(self, cursor: _ArrowFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> _AsyncTransaction[AsyncArrowCursor]: ...
    @overload
    def transaction(self, cursor: _ArrowBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncArrowCursor]: ...
    @overload
    def transaction(self, cursor: type[SSArrowCursor] | type[AsyncSSArrowCursor], *, streaming: None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncSSArrowCursor]: ...
    @overload
    def transaction(self, cursor: _ArrowFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncArrowCursor | AsyncSSArrowCursor]: ...
    @overload
    def transaction(self, cursor: _PandasFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> _AsyncTransaction[AsyncSSPandasCursor]: ...
    @overload
    def transaction(self, cursor: _PandasFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> _AsyncTransaction[AsyncPandasCursor]: ...
    @overload
    def transaction(self, cursor: _PandasBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncPandasCursor]: ...
    @overload
    def transaction(self, cursor: type[SSPandasCursor] | type[AsyncSSPandasCursor], *, streaming: None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncSSPandasCursor]: ...
    @overload
    def transaction(self, cursor: _PandasFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncPandasCursor | AsyncSSPandasCursor]: ...
    @overload
    def transaction(self, cursor: _PolarsFactory, *, streaming: Literal[True],
                   prepared: bool = False) -> _AsyncTransaction[AsyncSSPolarsCursor]: ...
    @overload
    def transaction(self, cursor: _PolarsFactory, *, streaming: Literal[False],
                   prepared: bool = False) -> _AsyncTransaction[AsyncPolarsCursor]: ...
    @overload
    def transaction(self, cursor: _PolarsBufferedFactory, *, streaming: None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncPolarsCursor]: ...
    @overload
    def transaction(self, cursor: type[SSPolarsCursor] | type[AsyncSSPolarsCursor], *, streaming: None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncSSPolarsCursor]: ...
    @overload
    def transaction(self, cursor: _PolarsFactory, *, streaming: bool | None = None,
                   prepared: bool = False) -> _AsyncTransaction[AsyncPolarsCursor | AsyncSSPolarsCursor]: ...
    async def close(self) -> None:
        """Return a pooled session or close a standalone connection and return None. Buffered
        cursors retain complete results. Cancellation skips network cleanup and retires
        sessions that require it.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        On pool return, ordinary remote ROLLBACK, RESET or initialization failures
        discard the session. A new control-flow exception that is not an instance
        of Exception takes precedence. Ordinary local or cleanup failures propagate
        if there is no primary error. Otherwise, they are attached to it as
        diagnostics.

        Raises:
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            InternalError: Session ownership cannot be transferred safely (65547).
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def begin(self) -> None:
        """Send START TRANSACTION and return None on confirmation. MySQL can commit an existing
        transaction when BEGIN is repeated.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def commit(self) -> None:
        """Commit the current transaction and return None on confirmation. Cancellation or a lost
        response cannot prove that the commit failed. Never replay automatically.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def rollback(self) -> None:
        """Roll back the current transaction and return None on confirmation. An earlier implicit
        commit cannot be undone.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def set_autocommit(self, enabled: bool) -> None:
        """Set session autocommit using an exact bool. Return None after confirmation. Enabling
        it may commit an active transaction.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            TypeError: The switch requires an exact bool.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    def escape(self, data: EscapeInput, *, many: bool = False,
               itemize: bool = True) -> str | tuple[str, ...] | list[str | tuple[str, ...]]:
        """Encode data synchronously without sending SQL. many selects batches and itemize
        controls positional expansion. Return a fragment, tuple or list matching the input
        shape. Unsupported inputs raise TypeError.

        Raises:
            TypeError: An argument has the wrong type or the root is an AsyncIterable.
            ValueError: Deferred JSON serialization rejects a value, such as a non-finite
                number with allow_nan=False.
            DataError: Numeric range (65536) or nesting (65543) exceeds the input policy.
            ValueError: The escaped display cannot be represented losslessly.
            UnicodeEncodeError: Input text cannot be encoded in the selected character set.
            NotSupportedError: The character conversion route is unavailable (65540).
        """
        ...
    async def create_savepoint(self, name: str) -> None:
        """Create or replace the quoted savepoint name and return None. MySQL determines whether
        it survives the current transaction boundary.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            TypeError: The name is not a string.
            ValueError: The name is empty or contains NUL.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def rollback_to_savepoint(self, name: str) -> None:
        """Roll back to the quoted name without ending the transaction. Return None or propagate
        the server error for an unknown savepoint.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            TypeError: The name is not a string.
            ValueError: The name is empty or contains NUL.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def release_savepoint(self, name: str) -> None:
        """Release the quoted name without committing. Return None or propagate the server error
        for an unknown savepoint.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            TypeError: The name is not a string.
            ValueError: The name is empty or contains NUL.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def show_warnings(self) -> tuple[tuple[str, int, str], ...]:
        """Send SHOW WARNINGS and return retained (level, code, message) tuples in server order.
        Existing cursor results are preserved. No history is reconstructed.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def ping(self) -> bool:
        """Send COM_PING and return True on a successful response. Return False if the
        connection is closed, the peer disconnects or the probe times out. A busy
        connection raises InterfaceBusyError. Protocol errors propagate. This method
        never reconnects or replays SQL.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: The peer returns an invalid protocol response (65539).
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def __aenter__(self) -> AsyncConnection:
        """Return this open connection on its owning loop. Entry does not begin a transaction.
        Closed connections raise InterfaceError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            InterfaceError: Invalid session state (65537) or a foreign event loop (65560).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def __aexit__(self, typ: object, value: object, traceback: object, /) -> None:
        """Close a standalone connection or return a pooled session. Pass the exception type,
        value and traceback positionally. Return None without suppressing the primary error.
        Cancellation skips network cleanup.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        On pool return, ordinary remote ROLLBACK, RESET or initialization failures
        discard the session. A new control-flow exception that is not an instance
        of Exception takes precedence. Ordinary local or cleanup failures propagate
        if there is no primary error. Otherwise, they are attached to it as
        diagnostics.

        Raises:
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            InternalError: Session ownership cannot be transferred safely (65547).
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    @property
    def closed(self) -> bool:
        """Irreversible local retirement, not server transaction confirmation. Reading this local
        value sends no SQL.
        """
        ...
    @property
    def server_version(self) -> str:
        """Actual handshake version, still readable after close. Reading this local value sends
        no SQL.
        """
        ...
    @property
    def connection_id(self) -> int:
        """Actual server connection identity, still readable after close. Reading this local
        value sends no SQL.
        """
        ...
    @property
    def tls_info(self) -> TLSInfo | None:
        """Owned actual TLS facts, or None for plain transport; readable after close.

        Access performs no SQL or network I/O. The snapshot records negotiated facts and
        configured bounds; certificate details remain lazy.
        """
        ...
    @property
    def compression(self) -> Compression | None:
        """Cached actual zlib/zstd snapshot; None when transport is uncompressed.

        The input configuration is unchanged. Reading after close remains valid and does not
        query the server or retain the network transport.
        """
        ...
    @property
    def multi_statements(self) -> bool:
        """Confirmed multi-statement permission; unknown facts raise InterfaceError.

        Read-only and readable after close. This does not disable CALL results.

        Raises:
            InterfaceError: The session has no confirmed value (65537).
        """
        ...
    async def set_multi_statements(self, enabled: bool) -> None:
        """Set text multi-statement permission with an exact bool and return None. The confirmed
        value changes only after successful COM_SET_OPTION.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            TypeError: The switch requires an exact bool.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    @property
    def local_infile(self) -> bool:
        """Confirmed client upload capability; read-only, still readable after close.

        This alone never authorizes a file or changes the server global option.
        """
        ...
    @property
    def net_read_timeout(self) -> int:
        """MySQL server-side SESSION whole seconds for waiting for more client upload data.

        Omitting the setting preserves the server default. Cached
        reads send no SQL and remain readable after close. An unknown fact raises
        InterfaceError instead of returning stale data.

        Raises:
            InterfaceError: The session has no confirmed value (65537).
        """
        ...
    async def set_net_read_timeout(self, value: int) -> None:
        """Set MySQL SESSION net_read_timeout in positive whole seconds. Return None on
        confirmation. Invalid values fail locally and server errors propagate.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            TypeError: Expected whole seconds, excluding bool.
            ValueError: The timeout must be positive.
            OperationalError: The command exceeds the request limit (65538).
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    @property
    def net_write_timeout(self) -> int:
        """MySQL server-side SESSION whole seconds for writing result data to this client.

        Omitting the setting preserves the server default. Cached
        reads send no SQL and remain readable after close. An unknown fact raises
        InterfaceError instead of returning stale data.

        Raises:
            InterfaceError: The session has no confirmed value (65537).
        """
        ...
    async def set_net_write_timeout(self, value: int) -> None:
        """Set MySQL SESSION net_write_timeout in positive whole seconds. Return None on
        confirmation. Invalid values fail locally and server errors propagate.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            TypeError: Expected whole seconds, excluding bool.
            ValueError: The timeout must be positive.
            OperationalError: The command exceeds the request limit (65538).
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    @property
    def wait_timeout(self) -> int:
        """MySQL server-side SESSION whole seconds for session idle time.

        Omitting the setting preserves the server default. Cached
        reads send no SQL and remain readable after close. An unknown fact raises
        InterfaceError instead of returning stale data.

        Raises:
            InterfaceError: The session has no confirmed value (65537).
        """
        ...
    async def set_wait_timeout(self, value: int) -> None:
        """Set MySQL SESSION wait_timeout in positive whole seconds. Return None on confirmation.
        Invalid values fail locally and server errors propagate.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            TypeError: Expected whole seconds, excluding bool.
            ValueError: The timeout must be positive.
            OperationalError: The command exceeds the request limit (65538).
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    @property
    def innodb_lock_wait_timeout(self) -> int:
        """MySQL server-side SESSION whole seconds for an InnoDB row lock, not a metadata lock.

        Omitting the setting preserves the server default. Cached
        reads send no SQL and remain readable after close. An unknown fact raises
        InterfaceError instead of returning stale data.

        Raises:
            InterfaceError: The session has no confirmed value (65537).
        """
        ...
    async def set_innodb_lock_wait_timeout(self, value: int) -> None:
        """Set MySQL SESSION innodb_lock_wait_timeout in positive whole seconds. Return None on
        confirmation. Invalid values fail locally and server errors propagate.

        Use the owning loop. Overlapping commands raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            TypeError: Expected whole seconds, excluding bool.
            ValueError: The timeout must be positive.
            OperationalError: The command exceeds the request limit (65538).
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalError: Transport or protocol processing fails (65548 or 65539).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    @property
    def autocommit(self) -> bool:
        """Last reliable MySQL autocommit fact; unknown raises InterfaceError. Reading this local
        value sends no SQL.

        Raises:
            InterfaceError: The session has no confirmed value (65537).
        """
        ...
    @property
    def connect_timeout(self) -> int | float | None:
        """Client-side whole-call establishment seconds; default 10, None disables.

        Use int or float seconds. Boolean values and other types raise
        TypeError. Positive finite values round to nearest nanosecond with ties to even;
        values below 1 ns, zero and negative values raise ValueError. Covers preparation,
        dialing, authentication and initialization; no extra network cleanup grace. Read-only
        after creation, readable after close.
        """
        ...
    @property
    def read_timeout(self) -> int | float | None:
        """Client-side maximum network read wait without progress, in seconds.

        The default None disables this limit. Supply positive int or float seconds.
        SQLAero reads the stored value of subclasses. A bool or other invalid
        type raises TypeError. Invalid values raise ValueError.
        Actual progress restarts this interval; readiness does not.
        Local assignment sends no SQL and affects subsequent operations. An existing SS
        response retains its execute-time timeout snapshot. Not a total-response timer.
        Readable after close; modification then fails. Expiry does not establish SQL
        cancellation or confirmed rollback.
        """
        ...
    @read_timeout.setter
    def read_timeout(self, value: int | float | None) -> None:
        """Raises:
            TypeError: Expected numeric seconds or None, excluding bool.
            ValueError: The duration is outside the supported positive range.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def write_timeout(self) -> int | float | None:
        """Client-side maximum network write wait without progress, in seconds.

        The default None disables this limit. Supply positive int or float seconds.
        SQLAero reads the stored value of subclasses. A bool or other invalid
        type raises TypeError. Invalid values raise ValueError.
        Actual progress restarts this interval, not the total
        upload/operation deadline. Local assignment affects subsequent commands and sends no
        SQL. Saved value is readable after close; modification fails. An existing SS response
        retains its execute-time timeout snapshot. Expiry does not establish SQL cancellation
        or confirmed rollback.
        """
        ...
    @write_timeout.setter
    def write_timeout(self, value: int | float | None) -> None:
        """Raises:
            TypeError: Expected numeric seconds or None, excluding bool.
            ValueError: The duration is outside the supported positive range.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def operation_timeout(self) -> int | float | None:
        """Client-side total limit shared by an operation's batches, in seconds.

        The default None disables this limit. Supply positive int or float seconds.
        SQLAero reads the stored value of subclasses. A bool or other invalid
        type raises TypeError. Invalid values raise ValueError.
        Covers binding, necessary internal confirmation, sending, complete
        reception and state/result publication; progress does not reset it. Does not time
        buffered fetch or transaction-body user code. Assignment affects new operations
        without SQL; readable after close, modification fails. No new network cleanup grace or
        implied rollback.
        """
        ...
    @operation_timeout.setter
    def operation_timeout(self, value: int | float | None) -> None:
        """Raises:
            TypeError: Expected numeric seconds or None, excluding bool.
            ValueError: The duration is outside the supported positive range.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def tcp_keepalive(self) -> int | None:
        """TCP idle seconds before probing, or None for Unix sockets or disabled probes. This
        read-only snapshot survives close.
        """
        ...
    @property
    def max_allowed_packet(self) -> int:
        """Configured client logical-send byte limit, readable after close. Reading this local
        value sends no SQL.
        """
        ...
    @property
    def max_received_packet(self) -> int:
        """Configured client logical-receive byte limit, readable after close. Reading this local
        value sends no SQL.
        """
        ...
    @property
    def result_memory_limit(self) -> int:
        """Native per-result capacity limit in bytes, readable after close. The limit covers the
        construction peak, retained RowBatch buffers and buffers held by live failed-export
        tracebacks. Independent outputs leave connection accounting on successful handover.
        """
        ...
    @property
    def statement_cache_size(self) -> int:
        """Maximum SQL entries per physical connection (0 through 4096). Zero disables caching. Readable after
        close. Reading this local value sends no SQL.
        """
        ...
    @property
    def total_result_memory_limit(self) -> int:
        """Aggregate native result capacity limit in bytes, readable after close. The limit
        covers the construction peak, retained RowBatch buffers and buffers held by live
        failed-export tracebacks. Independent outputs leave connection accounting on
        successful handover.
        """
        ...
    @property
    def decode_json(self) -> bool:
        """Default False. Row cursors return JSON text as str. True parses JSON fields into
        Python values. Malformed, incomplete or out-of-range JSON raises DataError without
        text fallback. TEXT is unaffected. All columnar cursors reject decode_json=True with
        NotSupportedError before sending SQL. Use decode_json=False for UTF-8 string columns
        or a row cursor for Python objects. SQL NULL remains None in rows and null in columns.

        With decode_json=True, invalid bytes in any supported character set
        raise DataError (65545) with UnicodeDecodeError as __cause__.

        This local default is copied only to new Cursors; existing Cursors and results do not
        change. Exact bool assignment only; other types raise TypeError. Reads and assignments
        send no SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.

        Raises:
            DataError: Decoding a malformed JSON field fails at delivery (65545).
            NotSupportedError: Columnar execution requests decoded JSON (65556).
        """
        ...
    @decode_json.setter
    def decode_json(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_geometry(self) -> bool:
        """Default False returns GEOMETRY as bytes in rows and binary in columns. True returns a
        read-only Geometry in rows and Arrow struct<srid: uint32, wkb: binary> in columns.

        This local default is copied only to new Cursors; existing Cursors and results do not
        change. Exact bool assignment only; other types raise TypeError. Reads and assignments
        send no SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @decode_geometry.setter
    def decode_geometry(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_vector(self) -> bool:
        """Default False returns VECTOR as bytes in rows and binary in columns. True returns a
        read-only 1D numpy.ndarray[float32] in rows and checks NumPy before sending SQL.
        Columnar output uses Arrow list<float32> without requiring NumPy. Even for a columnar
        CALL, call_output_params uses row decoding and requires NumPy on first access to a
        native VECTOR output with decode_vector=True.

        This local default is copied only to new Cursors; existing Cursors and results do not
        change. Exact bool assignment only; other types raise TypeError. Reads and assignments
        send no SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @decode_vector.setter
    def decode_vector(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_set(self) -> bool:
        """Default False returns SET text. With True, row cursors return an ordered tuple[str,
        ...] and columnar cursors return ordered list[str] values (Arrow list<utf8>). An empty
        raw SET field yields () in rows or [] in columns. Only comma-delimited empty members
        are preserved. SQL NULL remains None in rows and null in columns.

        This local default is copied only to new Cursors; existing Cursors and results do not
        change. Exact bool assignment only; other types raise TypeError. Reads and assignments
        send no SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @decode_set.setter
    def decode_set(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_bit(self) -> bool:
        """Default False preserves exact BIT bytes including leading zeros (bytes in rows, binary
        in columns). True interprets BIT as unsigned big-endian integers (int in rows, uint64
        in columnar output), never bool. Invalid BIT contents raise DataError. SQL NULL
        remains None in rows and null in columns.

        This local default is copied only to new Cursors; existing Cursors and results do not
        change. Exact bool assignment only; other types raise TypeError. Reads and assignments
        send no SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @decode_bit.setter
    def decode_bit(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def use_decimal(self) -> bool:
        """Default True returns exact decimal.Decimal values in rows. Exact columnar output
        requires reliable precision and scale and uses Decimal128 up to precision 38 or
        Decimal256 up to 76. Polars cannot represent Decimal256. False uses correctly rounded
        binary64 (float in rows, float64 in columns), potentially losing precision. Invalid or
        non-finite values raise DataError. SQL NULL remains None in rows and null in columns.

        This local default is copied only to new Cursors; existing Cursors and results do not
        change. Exact bool assignment only; other types raise TypeError. Reads and assignments
        send no SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @use_decimal.setter
    def use_decimal(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def use_timedelta(self) -> bool:
        """Default True returns MySQL TIME as datetime.timedelta in rows or duration[us] in
        columnar output, including negative and multi-day durations. With False, rows return
        datetime.time, Arrow and pandas use time64[us], and Polars uses Time (nanosecond
        storage, microsecond input precision). In this mode, negative values and durations of
        at least 24 hours raise DataError. SQL NULL remains None in rows and null in columns.

        This local default is copied only to new Cursors; existing Cursors and results do not
        change. Exact bool assignment only; other types raise TypeError. Reads and assignments
        send no SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @use_timedelta.setter
    def use_timedelta(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_text_strict(self) -> bool:
        """Default True raises UnicodeDecodeError for invalid text bytes in rows. False preserves
        undecodable bytes in rows through surrogateescape without replacement characters. All
        columnar text must be valid UTF-8 after decoding. Invalid text raises a decoding error
        even with False, with no surrogateescape fallback. Use CAST(... AS BINARY) for raw
        bytes. Binary fields and input encoding are unaffected. SQL NULL remains None in rows
        and null in columns.

        This local default is copied only to new Cursors; existing Cursors and results do not
        change. Exact bool assignment only; other types raise TypeError. Reads and assignments
        send no SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @decode_text_strict.setter
    def decode_text_strict(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_date_strict(self) -> bool:
        """Default True raises DataError for zero or unrepresentable DATE/DATETIME values. With
        False, row cursors return str for these dates. Text protocol preserves the received
        spelling. Binary protocol formats the components using the reported fractional
        precision (e.g. '0000-00-00 00:00:00.000000' at precision 6). Inconsistent precision
        or components outside the canonical display format raise DataError. Malformed wire
        values still raise protocol errors. Valid row values retain date/datetime types. All
        columnar cursors strictly validate calendar dates and raise DataError for zero or
        unrepresentable dates without string fallback. Use CAST(... AS CHAR) for text or
        CAST(... AS BINARY) for bytes. TIME follows use_timedelta. SQL NULL remains None in
        rows and null in columns.

        This local default is copied only to new Cursors; existing Cursors and results do not
        change. Exact bool assignment only; other types raise TypeError. Reads and assignments
        send no SQL. Saved values remain readable after close, but assignment after close
        raises InterfaceError.
        """
        ...
    @decode_date_strict.setter
    def decode_date_strict(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...

class _AsyncCursorCore(Generic[_SingleT, _BatchT, _ExecutionCountT]):
    """Shared cursor operations on the acquiring loop. Overlapping operations on this cursor
    raise InterfaceBusyError. Buffered reads keep their own position without taking the
    connection command lease. An incomplete stream depends on its original connection.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.

    Raises:
        TypeError: Pickling this native object is unsupported.
        InterfaceBusyError: Another operation owns the requested resource (65546).
        InterfaceError: The cursor is retired or a required connection is closed (65537).
        OperationalError: Reading or draining an unfinished stream encounters a transport
            failure (65548) or a malformed protocol packet (65539).
        SQLAeroError: A read reaches a saved failure in the response.
        InterfaceError: The operation runs outside the owning event loop (65560).
    """
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    async def execute(self, sql: str, args: EscapeInput = ..., *, many: bool = False,
                      itemize: bool = True) -> _ExecutionCountT:
        """Bind args to sql and return the first result count, or None for an unknown streaming
        count. many selects a batch and itemize controls positional expansion. Omitted args
        differ from an explicit SQL NULL. An unconfirmed request retires the session on
        cancellation.

        Use the owning loop. Overlapping operations on this cursor raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            TypeError: An argument has the wrong type or the root is an AsyncIterable.
            ValueError: Deferred JSON serialization rejects a value, such as a non-finite
                number with allow_nan=False.
            DataError: Numeric range (65536) or nesting (65543) exceeds the input policy.
            OperationalError: A request or result exceeds its resource limit (65538).
            OperationalError: After sending, transport I/O fails (65548) or the response
                violates the packet protocol (65539).
            ModuleNotFoundError: A required optional output dependency is not installed.
            NotSupportedError: Before sending SQL, columnar preflight rejects decode_json=True
                or an incompatible output dependency (65556).
            UnicodeEncodeError: Input text cannot be encoded in the selected character set.
            NotSupportedError: The character set or protocol cannot represent this input (65540 or 65551).
            ProgrammingError: A template directive (65541) or parameter count (65542) is invalid.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def load_local(self, sql: str, source: PathInput | bytes, args: EscapeInput = ...) -> int:
        """Upload a regular file path or immutable bytes for one LOAD DATA LOCAL statement. Bind
        args to sql and return the affected count. The connection must have opted into
        local_infile. Cancellation cannot undo received data.

        Use the owning loop. Overlapping operations on this cursor raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Check sql, source and args in order. A prepared cursor fails before any
        path callback (NotSupportedError, 65551). Bytes supply data. A path
        protocol is invoked at most once.

        Raises:
            TypeError: An argument has the wrong type or the root is an AsyncIterable.
            ValueError: Deferred JSON serialization rejects a value, such as a non-finite
                number with allow_nan=False.
            ValueError: The source path is empty or contains NUL.
            FileNotFoundError: The source file does not exist.
            DataError: Numeric range (65536) or nesting (65543) exceeds the input policy.
            OperationalError: A request or result exceeds its resource limit (65538).
            OperationalError: After sending, transport I/O fails (65548) or the response
                violates the packet protocol (65539).
            ModuleNotFoundError: A required optional output dependency is not installed.
            NotSupportedError: Before sending SQL, columnar preflight rejects decode_json=True
                or an incompatible output dependency (65556).
            UnicodeEncodeError: Input text cannot be encoded in the selected character set.
            NotSupportedError: Prepared LOCAL or an unsupported upload was requested (65551).
            ProgrammingError: A template directive (65541) or parameter count (65542) is invalid.
            OSError: Opening or reading the authorized file fails.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def executemany(self, sql: str, args: EscapeInput) -> _ExecutionCountT:
        """Execute sql with args as a batch using many=True and itemize=True. Return the first
        result count when known. Earlier requests may already have executed if a later request
        fails.

        Use the owning loop. Overlapping operations on this cursor raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            TypeError: An argument has the wrong type or the root is an AsyncIterable.
            ValueError: Deferred JSON serialization rejects a value, such as a non-finite
                number with allow_nan=False.
            DataError: Numeric range (65536) or nesting (65543) exceeds the input policy.
            OperationalError: A request or result exceeds its resource limit (65538).
            OperationalError: After sending, transport I/O fails (65548) or the response
                violates the packet protocol (65539).
            ModuleNotFoundError: A required optional output dependency is not installed.
            NotSupportedError: Before sending SQL, columnar preflight rejects decode_json=True
                or an incompatible output dependency (65556).
            UnicodeEncodeError: Input text cannot be encoded in the selected character set.
            NotSupportedError: The character set or protocol cannot represent this input (65540 or 65551).
            ProgrammingError: A template directive (65541) or parameter count (65542) is invalid.
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    def mogrify(self, sql: str, args: EscapeInput = ..., *, many: bool = False,
                itemize: bool = True) -> str | list[str]:
        """Preview sql with args using the same many and itemize rules as execute. Return one str
        or a list in request order without sending SQL or advancing the cursor. Prepared
        previews are for display only.

        Raises:
            TypeError: An argument has the wrong type or the root is an AsyncIterable.
            ValueError: Deferred JSON serialization rejects a value, such as a non-finite
                number with allow_nan=False.
            DataError: Numeric range (65536) or nesting (65543) exceeds the input policy.
            OperationalError: A request exceeds its resource limit (65538).
            UnicodeEncodeError: Input text cannot be encoded in the selected character set.
            NotSupportedError: The character set or protocol cannot represent this input (65540 or 65551).
            ProgrammingError: A template directive (65541) or parameter count (65542) is invalid.
            ValueError: The preview cannot be represented losslessly.
            InterfaceBusyError: Another operation owns this cursor (65546).
        """
        ...
    async def callproc(self, proc_name: str, args: EscapeInput = (), *, database: str | None = None,
                       parameter_modes: list[_ParameterMode] | tuple[_ParameterMode, ...] | None = None) -> _ExecutionCountT:
        """Call proc_name with one argument row and optional database qualifier. parameter_modes
        is a list or tuple of uppercase IN, OUT and INOUT strings, or None for all IN.
        OUT requires literal None. Return the first result count when known. Read
        confirmed outputs from call_output_params.

        Use the owning loop. Overlapping operations on this cursor raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Directions are checked and frozen once in argument order. Width is checked
        as soon as it is known without invoking a provider early. A session refresh
        never rereads parameter_modes.

        Raises:
            TypeError: An argument has the wrong type or the root is an AsyncIterable.
            ValueError: Deferred JSON serialization rejects a value, such as a non-finite
                number with allow_nan=False.
            DataError: Numeric range (65536) or nesting (65543) exceeds the input policy.
            OperationalError: A request or result exceeds its resource limit (65538).
            OperationalError: After sending, transport I/O fails (65548) or the response
                violates the packet protocol (65539).
            ModuleNotFoundError: A required optional output dependency is not installed.
            NotSupportedError: Before sending SQL, columnar preflight rejects decode_json=True
                or an incompatible output dependency (65556).
            UnicodeEncodeError: Input text cannot be encoded in the selected character set.
            NotSupportedError: The character set or protocol cannot represent this input (65540 or 65551).
            ValueError: An identifier, direction, row shape or OUT placeholder is invalid.
            ProgrammingError: Prepared width or returned output count is invalid (65542).
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            OperationalTimeoutError: The operation, read or write deadline expires (65544, 65553 or 65554).
            DatabaseError: MySQL rejects the command.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def nextset(self) -> Literal[True] | None:
        """Discard unread current-set rows and switch in order; True or terminal None.

        An independent no-row OK is still a set. A trustworthy failure boundary raises its
        original error, never terminal None. Earlier complete sets remain readable according
        to the result/lifecycle rules.

        Use the owning loop. Overlapping operations on this cursor raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The current session state forbids this operation (65537).
            SQLAeroError: The read reaches a saved failure or cannot continue the stream.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def scroll(self, value: SupportsIndex, mode: Literal["relative", "absolute"] = "relative") -> None:
        """Move within the current set; success is None, invalid range is IndexError.

        value uses the integer index protocol, excluding bool at runtime. Valid positions
        include exact EOF and position zero for a zero-row SELECT. Buffered classes can move
        backward/forward, including after EOF. SS only moves forward; if its target exceeds
        EOF, actual skipped progress remains. Other failures during a real SS skip also retain
        consumed progress. Failed buffered range checks leave the position unchanged. No SQL
        replay, implicit nextset, extra cursor mode flag or silent clipping is performed.
        Index-protocol exceptions keep their original cause. If a normally returning protocol
        retires the Cursor, InterfaceError rejects navigation before committing a new
        position; it cannot return a false success.

        Use the owning loop. Overlapping operations on this cursor raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            TypeError: The offset lacks a valid index protocol or mode is not text.
            ValueError: The mode is neither relative nor absolute.
            IndexError: The target lies outside the result.
            NotSupportedError: A streaming cursor would have to move backward (65551).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The current session state forbids this operation (65537).
            SQLAeroError: The read reaches a saved failure or cannot continue the stream.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def fetchone(self) -> _SingleT | None:
        """Return the next row in this Cursor format, or None when a valid result is exhausted.
        Buffered fetching remains valid after its Connection is closed, as long as this Cursor
        stays open, and needs no network access. SS may continue its original response; no SQL
        is reissued.

        Use the owning loop. Overlapping operations on this cursor raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            DataError: A field cannot be decoded, including malformed JSON (65545).
            UnicodeDecodeError: Strict text decoding encounters invalid bytes.
            NotSupportedError: The requested output format cannot represent a field (65556).
            OperationalError: A result exceeds its resource limit (65538).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The current session state forbids this operation (65537).
            SQLAeroError: The read reaches a saved failure or cannot continue the stream.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def fetchmany(self, size: int | None = None) -> _BatchT:
        """Return at most size rows atomically. size=None uses arraysize (row default 1, columnar
        default 10_000). size=0 reads no packets and does not advance. At zero or EOF, row
        cursors return () and columnar cursors return zero rows with the full schema. Zero
        preserves the position but still requires a current result. Failed conversion leaves
        the complete original position unchanged. An SS resource error states whether its
        native response was safely retained for an explicit smaller fetch or release of other
        result owners. No partial batch or fresh deadline is given. Unsafe receive failures
        instead retire the incomplete Connection.

        Use the owning loop. Overlapping operations on this cursor raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            TypeError: Expected an integer size or None, excluding bool.
            ValueError: The size is negative.
            DataError: A field cannot be decoded, including malformed JSON (65545).
            UnicodeDecodeError: Strict text decoding encounters invalid bytes.
            NotSupportedError: The requested output format cannot represent a field (65556).
            OperationalError: A result exceeds its resource limit (65538).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The current session state forbids this operation (65537).
            SQLAeroError: The read reaches a saved failure or cannot continue the stream.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def fetchall(self) -> _BatchT:
        """Return all remaining rows in this Cursor format atomically. No SQL is reissued. SS
        follows fetchmany's explicit safe-resource continuation rule; failures never return a
        partial batch.

        Use the owning loop. Overlapping operations on this cursor raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            DataError: A field cannot be decoded, including malformed JSON (65545).
            UnicodeDecodeError: Strict text decoding encounters invalid bytes.
            NotSupportedError: The requested output format cannot represent a field (65556).
            OperationalError: A result exceeds its resource limit (65538).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The current session state forbids this operation (65537).
            SQLAeroError: The read reaches a saved failure or cannot continue the stream.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def close(self) -> None:
        """Release this cursor and return None. Metadata remains readable but further fetches
        fail. Cancellation skips draining and retires an unsafe stream.

        Use the owning loop. Overlapping operations on this cursor raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            InterfaceBusyError: Another operation owns the requested resource (65546).
            SQLAeroError: Draining an unfinished stream fails.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    def __aiter__(self) -> Self:
        """Return this cursor as its own async iterator. Iteration shares the current fetch
        position and does not restart the result.

        Raises:
            InterfaceError: Iteration starts outside the owning event loop (65560).
        """
        ...
    async def __anext__(self) -> _SingleT:
        """Return the next row or a columnar batch of up to arraysize rows. Raise
        StopAsyncIteration at exhaustion. Streaming can require network reads.

        Use the owning loop. Overlapping operations on this cursor raise InterfaceBusyError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            StopAsyncIteration: The result is exhausted.
            DataError: A field cannot be decoded, including malformed JSON (65545).
            UnicodeDecodeError: Strict text decoding encounters invalid bytes.
            NotSupportedError: The requested output format cannot represent a field (65556).
            OperationalError: A result exceeds its resource limit (65538).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            InterfaceError: The current session state forbids this operation (65537).
            SQLAeroError: The read reaches a saved failure or cannot continue the stream.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def __aenter__(self) -> Self:
        """Return this open cursor on its owning loop without executing SQL. A closed cursor
        raises InterfaceError.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            InterfaceError: Invalid session state (65537) or a foreign event loop (65560).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            CancelledError: The caller cancels the operation.
        """
        ...
    async def __aexit__(self, typ: object, value: object, traceback: object, /) -> None:
        """Close the cursor and release its active stream. Pass the exception type, value and
        traceback positionally. Return None without suppressing the primary error.
        Cancellation skips network cleanup.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            InterfaceBusyError: Another operation owns the requested resource (65546).
            SQLAeroError: Draining an unfinished stream fails.
            InterfaceError: The operation runs outside the owning event loop (65560).
            CancelledError: The caller cancels the operation.
        """
        ...
    @property
    def prepared(self) -> bool:
        """Creation-time protocol choice; read-only and readable after close. Reading this local
        value sends no SQL.
        """
        ...
    @property
    def batch_row_count(self) -> int | None:
        """Reliable sum of the first result count of each actual user request.

        Applies to ordinary and batch calls. A required contribution which cannot be confirmed
        makes the total None; a genuine total of zero is 0. Confirmed prefix contributions are
        preserved in failure diagnostics. Failure of a later noncontributing set does not
        erase an already complete total. Additional sets/internal commands do not contribute.
        Fetch/nextset can finish a contribution, but never count it twice; reading this getter
        sends no SQL and does not drain results. The count is not proof of overall success or
        commit. This is separate from current-set row_count and remains readable after close
        without retaining row buffers. A new execution replaces it only at the real handoff; a
        pre-handoff local error preserves the previous value.
        """
        ...
    @property
    def call_output_params(self) -> Mapping[int, Any] | None:
        """Confirmed OUT/INOUT values by original callproc argument position; no I/O.

        None means not ready; a confirmed pure-IN call gives an empty read-only mapping. A
        contained None is SQL NULL. Direct execute CALL does not infer managed outputs. Decode
        errors retain actual policy failures; valid native outputs can first materialize after
        close. Old returned mappings remain independent after later calls, and reading this
        property never drains SS. Successful reads reuse the mapping. Confirmed outputs retain
        their execution-time settings and remain readable after failed cleanup. Even for a
        columnar CALL, call_output_params uses row decoding and requires NumPy on first access
        to a native VECTOR output with decode_vector=True.

        Raises:
            DataError: A field cannot be decoded, including malformed JSON (65545).
            UnicodeDecodeError: Strict text decoding encounters invalid bytes.
            NotSupportedError: The requested output format cannot represent a field (65556).
            OperationalError: A result exceeds its resource limit (65538).
        """
        ...
    @property
    def closed(self) -> bool:
        """Whether this Cursor itself has been permanently retired.
        """
        ...
    @property
    def arraysize(self) -> int:
        """Positive fetchmany(None) size. Row cursors default to 1 (PEP 249), columnar cursors to
        10_000. Reduce arraysize for wide rows to fit result_memory_limit and
        total_result_memory_limit. Local assignment sends no SQL, never changes existing
        decode policy, and fails after this Cursor is closed. Readable after close.
        """
        ...
    @arraysize.setter
    def arraysize(self, value: int) -> None:
        """Raises:
            TypeError: The size is not a non-boolean integer.
            ValueError: The size is not positive.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def rowcount(self) -> int:
        """Current-set row count, or PEP 249's -1 when unknown; readable after close. Reading
        this local value sends no SQL.
        """
        ...
    @property
    def row_count(self) -> int | None:
        """Current-set row count, or None when unknown; readable after close. Reading this local
        value sends no SQL.
        """
        ...
    @property
    def affected_rows(self) -> int | None:
        """Alias of row_count; readable after close. Reading this local value sends no SQL.
        """
        ...
    @property
    def lastrowid(self) -> int | None:
        """Current-set actual insert ID, or None; readable after close. Reading this local value
        sends no SQL.
        """
        ...
    @property
    def last_row_id(self) -> int | None:
        """Alias of lastrowid; readable after close. Reading this local value sends no SQL.
        """
        ...
    @property
    def warning_count(self) -> int | None:
        """Current-set actual warning count, or None before reliable completion. Reading this
        local value sends no SQL.
        """
        ...
    @property
    def columns(self) -> Columns:
        """Immutable execution-time metadata, available lazily after close. Reading this local
        value sends no SQL.
        """
        ...
    @property
    def description(self) -> Description | None:
        """PEP 249 metadata, or None without a current row result. Reading this local value sends
        no SQL.
        """
        ...
    @property
    def decode_json(self) -> bool:
        """Default False. Row cursors return JSON text as str. True parses JSON fields into
        Python values. Malformed, incomplete or out-of-range JSON raises DataError without
        text fallback. TEXT is unaffected. All columnar cursors reject decode_json=True with
        NotSupportedError before sending SQL. Use decode_json=False for UTF-8 string columns
        or a row cursor for Python objects. SQL NULL remains None in rows and null in columns.

        With decode_json=True, invalid bytes in any supported character set
        raise DataError (65545) with UnicodeDecodeError as __cause__.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool assignment
        only; other types raise TypeError. Reads and assignments send no SQL. Saved values
        remain readable after close, but assignment after close raises InterfaceError.

        Raises:
            DataError: Decoding a malformed JSON field fails at delivery (65545).
            NotSupportedError: Columnar execution requests decoded JSON (65556).
        """
        ...
    @decode_json.setter
    def decode_json(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_geometry(self) -> bool:
        """Default False returns GEOMETRY as bytes in rows and binary in columns. True returns a
        read-only Geometry in rows and Arrow struct<srid: uint32, wkb: binary> in columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool assignment
        only; other types raise TypeError. Reads and assignments send no SQL. Saved values
        remain readable after close, but assignment after close raises InterfaceError.
        """
        ...
    @decode_geometry.setter
    def decode_geometry(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_vector(self) -> bool:
        """Default False returns VECTOR as bytes in rows and binary in columns. True returns a
        read-only 1D numpy.ndarray[float32] in rows and checks NumPy before sending SQL.
        Columnar output uses Arrow list<float32> without requiring NumPy. Even for a columnar
        CALL, call_output_params uses row decoding and requires NumPy on first access to a
        native VECTOR output with decode_vector=True.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool assignment
        only; other types raise TypeError. Reads and assignments send no SQL. Saved values
        remain readable after close, but assignment after close raises InterfaceError.
        """
        ...
    @decode_vector.setter
    def decode_vector(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_set(self) -> bool:
        """Default False returns SET text. With True, row cursors return an ordered tuple[str,
        ...] and columnar cursors return ordered list[str] values (Arrow list<utf8>). An empty
        raw SET field yields () in rows or [] in columns. Only comma-delimited empty members
        are preserved. SQL NULL remains None in rows and null in columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool assignment
        only; other types raise TypeError. Reads and assignments send no SQL. Saved values
        remain readable after close, but assignment after close raises InterfaceError.
        """
        ...
    @decode_set.setter
    def decode_set(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_bit(self) -> bool:
        """Default False preserves exact BIT bytes including leading zeros (bytes in rows, binary
        in columns). True interprets BIT as unsigned big-endian integers (int in rows, uint64
        in columnar output), never bool. Invalid BIT contents raise DataError. SQL NULL
        remains None in rows and null in columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool assignment
        only; other types raise TypeError. Reads and assignments send no SQL. Saved values
        remain readable after close, but assignment after close raises InterfaceError.
        """
        ...
    @decode_bit.setter
    def decode_bit(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def use_decimal(self) -> bool:
        """Default True returns exact decimal.Decimal values in rows. Exact columnar output
        requires reliable precision and scale and uses Decimal128 up to precision 38 or
        Decimal256 up to 76. Polars cannot represent Decimal256. False uses correctly rounded
        binary64 (float in rows, float64 in columns), potentially losing precision. Invalid or
        non-finite values raise DataError. SQL NULL remains None in rows and null in columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool assignment
        only; other types raise TypeError. Reads and assignments send no SQL. Saved values
        remain readable after close, but assignment after close raises InterfaceError.
        """
        ...
    @use_decimal.setter
    def use_decimal(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def use_timedelta(self) -> bool:
        """Default True returns MySQL TIME as datetime.timedelta in rows or duration[us] in
        columnar output, including negative and multi-day durations. With False, rows return
        datetime.time, Arrow and pandas use time64[us], and Polars uses Time (nanosecond
        storage, microsecond input precision). In this mode, negative values and durations of
        at least 24 hours raise DataError. SQL NULL remains None in rows and null in columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool assignment
        only; other types raise TypeError. Reads and assignments send no SQL. Saved values
        remain readable after close, but assignment after close raises InterfaceError.
        """
        ...
    @use_timedelta.setter
    def use_timedelta(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_text_strict(self) -> bool:
        """Default True raises UnicodeDecodeError for invalid text bytes in rows. False preserves
        undecodable bytes in rows through surrogateescape without replacement characters. All
        columnar text must be valid UTF-8 after decoding. Invalid text raises a decoding error
        even with False, with no surrogateescape fallback. Use CAST(... AS BINARY) for raw
        bytes. Binary fields and input encoding are unaffected. SQL NULL remains None in rows
        and null in columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool assignment
        only; other types raise TypeError. Reads and assignments send no SQL. Saved values
        remain readable after close, but assignment after close raises InterfaceError.
        """
        ...
    @decode_text_strict.setter
    def decode_text_strict(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...
    @property
    def decode_date_strict(self) -> bool:
        """Default True raises DataError for zero or unrepresentable DATE/DATETIME values. With
        False, row cursors return str for these dates. Text protocol preserves the received
        spelling. Binary protocol formats the components using the reported fractional
        precision (e.g. '0000-00-00 00:00:00.000000' at precision 6). Inconsistent precision
        or components outside the canonical display format raise DataError. Malformed wire
        values still raise protocol errors. Valid row values retain date/datetime types. All
        columnar cursors strictly validate calendar dates and raise DataError for zero or
        unrepresentable dates without string fallback. Use CAST(... AS CHAR) for text or
        CAST(... AS BINARY) for bytes. TIME follows use_timedelta. SQL NULL remains None in
        rows and null in columns.

        The initial value is copied from Connection. Changes apply only to subsequent
        executions; existing results keep their execution-time snapshot. Exact bool assignment
        only; other types raise TypeError. Reads and assignments send no SQL. Saved values
        remain readable after close, but assignment after close raises InterfaceError.
        """
        ...
    @decode_date_strict.setter
    def decode_date_strict(self, value: bool) -> None:
        """Raises:
            TypeError: The setting requires an exact bool.
            InterfaceError: The target is closed (65537).
        """
        ...

@final
class AsyncCursor(_AsyncCursorCore[tuple[object, ...], tuple[tuple[object, ...], ...], int]):
    """Independent buffered tuple rows; default AsyncConnection.cursor() result.

    Complete owned results remain locally fetchable after Connection close; this Cursor's own
    close forbids further fetch. Current-set rows remain available for backward scroll after
    EOF until abandoned or replaced.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.
    """

@final
class AsyncDictCursor(_AsyncCursorCore[dict[str, object], tuple[dict[str, object], ...], int]):
    """Buffered rows are independent mutable dicts using unique Columns.keys.

    Batch fetch outer containers remain tuple. Immutable key strings can be shared by result,
    and editing one row never changes another. The buffered lifetime/scroll rules are
    identical to the tuple row family.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.
    """

@final
class AsyncSSCursor(_AsyncCursorCore[tuple[object, ...], tuple[tuple[object, ...], ...], int | None]):
    """Forward-only tuple rows; a streaming request returns at complete metadata.

    No row is prefetched to learn its count. Prepared callproc with explicit OUT/INOUT alone
    may inspect up to two native rows for the real output flag. Unread response ownership
    prevents another command without blocking. Explicit close can drain safely; abandoning its
    last reader retires the connection. Connection close does not drain it. Server routines
    must keep character_set_results stable within an unread row result.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.
    """

@final
class AsyncSSDictCursor(_AsyncCursorCore[dict[str, object], tuple[dict[str, object], ...], int | None]):
    """Forward-only independent dict rows; shares the SS lifetime/count contract.

    Per-row keys follow Columns.keys, batch fetch outer containers are tuple, and fetchall
    still materializes every remaining Python row.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.
    """


@final
class AsyncArrowCursor(_AsyncCursorCore[Any, Any, int]):
    """Buffered pyarrow.Table results. Default arraysize = 10_000. fetchone() returns one row in
    this format or None at EOF. fetchmany() and fetchall() preserve the full schema for zero
    rows. Async iteration yields batches of up to arraysize rows. Use decode_json=False for
    UTF-8 JSON strings. Text and calendar dates are always strict, even when row fallback
    options are enabled.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.
    """

@final
class AsyncSSArrowCursor(_AsyncCursorCore[Any, Any, int | None]):
    """Streaming pyarrow.Table results. Default arraysize = 10_000. fetchone() returns one row in
    this format or None at EOF. fetchmany() and fetchall() preserve the full schema for zero
    rows. Async iteration yields batches of up to arraysize rows. Use decode_json=False for
    UTF-8 JSON strings. Text and calendar dates are always strict, even when row fallback
    options are enabled.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.
    """

@final
class AsyncPandasCursor(_AsyncCursorCore[Any, Any, int]):
    """Buffered pandas.DataFrame results. Default arraysize = 10_000. Requires pyarrow at runtime
    and uses only Arrow-backed dtypes. fetchone() returns one row in this format or None at
    EOF. fetchmany() and fetchall() preserve the full schema for zero rows. Async iteration
    yields batches of up to arraysize rows. Use decode_json=False for UTF-8 JSON strings. Text
    and calendar dates are always strict, even when row fallback options are enabled.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.
    """

@final
class AsyncSSPandasCursor(_AsyncCursorCore[Any, Any, int | None]):
    """Streaming pandas.DataFrame results. Default arraysize = 10_000. Requires pyarrow at
    runtime and uses only Arrow-backed dtypes. fetchone() returns one row in this format or
    None at EOF. fetchmany() and fetchall() preserve the full schema for zero rows. Async
    iteration yields batches of up to arraysize rows. Use decode_json=False for UTF-8 JSON
    strings. Text and calendar dates are always strict, even when row fallback options are
    enabled.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.
    """

@final
class AsyncPolarsCursor(_AsyncCursorCore[Any, Any, int]):
    """Buffered polars.DataFrame results. Default arraysize = 10_000. fetchone() returns one row
    in this format or None at EOF. fetchmany() and fetchall() preserve the full schema for
    zero rows. Async iteration yields batches of up to arraysize rows. Use decode_json=False
    for UTF-8 JSON strings. Text and calendar dates are always strict, even when row fallback
    options are enabled.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.
    """

@final
class AsyncSSPolarsCursor(_AsyncCursorCore[Any, Any, int | None]):
    """Streaming polars.DataFrame results. Default arraysize = 10_000. fetchone() returns one row
    in this format or None at EOF. fetchmany() and fetchall() preserve the full schema for
    zero rows. Async iteration yields batches of up to arraysize rows. Use decode_json=False
    for UTF-8 JSON strings. Text and calendar dates are always strict, even when row fallback
    options are enabled.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.
    """

@final
class _Transaction(Generic[_CursorT]):
    """Private managed scope preserving its selected native Cursor type.

    Raises:
        TypeError: Pickling this native object is unsupported.
    """
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Only Connection.transaction can create this scope.
        """
        ...
    def __enter__(self) -> _CursorT:
        """Raises:
            InterfaceError: The current session state forbids this operation (65537).
            InterfaceBusyError: Another operation owns the requested resource (65546).
            ModuleNotFoundError: A required optional output dependency is not installed.
            NotSupportedError: Before sending SQL, columnar preflight rejects decode_json=True
                or an incompatible output dependency (65556).
            OperationalError: After sending, transport I/O fails (65548) or the response
                violates the packet protocol (65539).
            DatabaseError: Starting the transaction fails.
        """
        ...
    def __exit__(self, typ: object, value: object, traceback: object, /) -> bool:
        """Raises:
            OperationalError: During settlement or cleanup, transport fails (65548) or a
                response is malformed (65539) and no earlier error takes precedence.
            DatabaseError: Settlement or cleanup fails without an earlier primary error.
            InterfaceBusyError: Another operation owns the requested resource (65546).
        """
        ...


_ExceptionT = TypeVar("_ExceptionT", bound=Exception)
_CodeT = TypeVar("_CodeT", bound=int)
_Types: TypeAlias = type[Exception] | tuple[type[Exception], ...] | list[type[_ExceptionT]]
_Codes: TypeAlias = int | tuple[int, ...] | list[_CodeT]

@final
class RetryRule:
    """Require every specified condition to match the primary exception. Supply at least one
    nonempty condition. Codes match SQLAeroError codes only. Retry combines separate rules
    with OR.

    This object cannot be pickled. pickle raises TypeError.
    """
    @overload
    def __init__(self, *, error_types: _Types[_ExceptionT], error_codes: None = None) -> None:
        """Raises:
            TypeError: Conditions must contain exception classes or integer codes.
            ValueError: Supply at least one condition and no empty sequences.
        """
    @overload
    def __init__(self, *, error_types: None = None, error_codes: _Codes[_CodeT]) -> None: ...
    @overload
    def __init__(self, *, error_types: _Types[_ExceptionT], error_codes: _Codes[_CodeT]) -> None: ...
    @property
    def error_types(self) -> tuple[type[Exception], ...] | None:
        """Normalized classes, or None for no type constraint."""
        ...
    @property
    def error_codes(self) -> tuple[int, ...] | None:
        """Normalized plain integer codes, or None for no code constraint."""
        ...

@final
class Retry:
    """Reusable read-only policy with independent counters and backoff per traversal. Use for
    with a synchronous context or async for with async with. Only the caller can decide
    whether replay is safe.

    Numeric settings use the stored values of int and float subclasses.
    A bool is invalid for attempt counts and delays. wait_jitter requires bool.

    This object cannot be pickled. pickle raises TypeError.
    """
    def __init__(self, rule: RetryRule, /, *rules: RetryRule, max_attempts: int | None = 3,
                 wait_interval: int | float = 1.0, wait_multiplier: int | float = 1.0,
                 max_wait_interval: int | float = 10.0, wait_jitter: bool = False) -> None:
        """Raises:
            TypeError: A rule or numeric setting has the wrong type.
            ValueError: No rule was supplied or a setting is out of range.
        """
        ...
    def __iter__(self) -> Iterator[RetryAttempt]:
        """Yield independent attempts with backoff between retries.

        Raises:
            OSError: The system entropy source fails during jitter sampling.
            RuntimeError: Traversal state is invalid or jitter cannot be sampled.
        """
        ...
    def __aiter__(self) -> AsyncIterator[RetryAttempt]:
        """Yield attempts with asynchronous backoff.

        Raises:
            OSError: The system entropy source fails during jitter sampling.
            RuntimeError: Traversal state is invalid or jitter cannot be sampled.
        """
        ...
    @property
    def rules(self) -> tuple[RetryRule, ...]:
        """Immutable ORed rule tuple."""
        ...
    @property
    def max_attempts(self) -> int | None:
        """Attempts including the first; None is unlimited."""
        ...
    @property
    def wait_interval(self) -> int | float:
        """Nonnegative initial seconds; first attempt does not wait."""
        ...
    @property
    def wait_multiplier(self) -> int | float:
        """Finite multiplier >= 1; jitter does not change the base sequence."""
        ...
    @property
    def max_wait_interval(self) -> int | float:
        """Mandatory finite cap, applied to every retry delay."""
        ...
    @property
    def wait_jitter(self) -> bool:
        """Whether actual delays are uniform from zero through capped base."""
        ...

@final
class RetryAttempt:
    """One context yielded by Retry. Enter once using either context manager protocol,
    regardless of traversal mode. Success ends
    iteration and the final original exception propagates unchanged.

    This object cannot be pickled. pickle raises TypeError.

    Native async methods return Rust-backed awaitables. inspect.iscoroutinefunction returns
    False for these methods. Wrap the awaited call in async def before applying @retry.
    """
    def __new__(cls, _factory_only: Never, /) -> Self:
        """Raises:
            TypeError: Direct construction is unsupported.
        """
        ...
    def __enter__(self) -> RetryAttempt:
        """Enter once, regardless of how this attempt was yielded.

        Raises:
            RuntimeError: The attempt has already been entered.
        """
        ...
    def __exit__(self, typ: type[BaseException] | None,
                 value: BaseException | None, traceback: TracebackType | None, /) -> bool:
        """Raises:
            RuntimeError: The attempt was never entered.
            BaseException: An unmatched or final failure propagates unchanged.
        """
        ...
    async def __aenter__(self) -> RetryAttempt:
        """Return this attempt for one asynchronous context. Either traversal supports this entry.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            RuntimeError: The attempt has already been entered.
        """
        ...
    async def __aexit__(self, typ: type[BaseException] | None,
                        value: BaseException | None, traceback: TracebackType | None, /) -> bool:
        """Pass the exception type, value and traceback positionally. Return True only for a
        matching exception with another attempt available. Cancellation and final errors
        propagate unchanged.

        The Rust bridge returns an awaitable. inspect.iscoroutinefunction returns False. Wrap
        the call in async def before applying @retry.

        Raises:
            RuntimeError: The attempt was never entered.
            BaseException: An unmatched or final failure propagates unchanged.
        """
        ...
