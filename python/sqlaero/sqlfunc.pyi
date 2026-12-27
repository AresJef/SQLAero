"""Concrete MySQL function expression classes.

Raises:
    TypeError: An operand has the wrong role, an optional argument skips a
        required predecessor, or an expression is pickled.
    ValueError: A keyword, range or combination is invalid. SQL keywords
        use uppercase spelling. Data conversion occurs during binding.
"""

from typing import Literal, TypeAlias, final, overload
from ._sql_roles import (
    SQLIdentifierInput as _Identifier, SQLIntervalInput as _Interval,
    SQLScalarInput as _Scalar, SQLValueInput as _Value,
)
from . import sqltype as _sqltype
from ._sqlaero import FunctionBase as _SQLFunction
from .sqltype import BINARY as _BinaryTarget, CHAR as _CharTarget
from .sqltype import _Target  # pyright: ignore[reportPrivateUsage]

__all__: list[str]

_SearchMode: TypeAlias = Literal[
    "IN NATURAL LANGUAGE MODE",
    "IN NATURAL LANGUAGE MODE WITH QUERY EXPANSION",
    "IN BOOLEAN MODE",
    "WITH QUERY EXPANSION",
]

_TimestampUnit: TypeAlias = Literal[
    "MICROSECOND",
    "SECOND",
    "MINUTE",
    "HOUR",
    "DAY",
    "WEEK",
    "MONTH",
    "QUARTER",
    "YEAR",
    "SQL_TSI_MICROSECOND",
    "SQL_TSI_SECOND",
    "SQL_TSI_MINUTE",
    "SQL_TSI_HOUR",
    "SQL_TSI_DAY",
    "SQL_TSI_WEEK",
    "SQL_TSI_MONTH",
    "SQL_TSI_QUARTER",
    "SQL_TSI_YEAR",
]

_ExtractUnit: TypeAlias = Literal[
    "MICROSECOND",
    "SECOND",
    "MINUTE",
    "HOUR",
    "DAY",
    "WEEK",
    "MONTH",
    "QUARTER",
    "YEAR",
    "SECOND_MICROSECOND",
    "MINUTE_MICROSECOND",
    "MINUTE_SECOND",
    "HOUR_MICROSECOND",
    "HOUR_SECOND",
    "HOUR_MINUTE",
    "DAY_MICROSECOND",
    "DAY_SECOND",
    "DAY_MINUTE",
    "DAY_HOUR",
    "YEAR_MONTH",
]

@final
class CAST(_SQLFunction):
    """Convert a value to the selected sqltype target."""
    @overload
    def __init__(self, value: _Scalar, target: _Target, *, at_utc: Literal[False] = False) -> None:
        """Raises:
            ValueError: UTC conversion requires DATETIME.
        """
    @overload
    def __init__(
        self, value: _Scalar, target: _sqltype.DATETIME | type[_sqltype.DATETIME],
        *, at_utc: bool,
    ) -> None: ...

@final
class CONVERT(_SQLFunction):
    """Convert with a sqltype target or transcode with a MySQL charset."""
    @overload
    def __init__(self, value: _Scalar, target: _Target, *, using: None = None) -> None:
        """Raises:
            TypeError: The conversion target or charset has the wrong type.
            ValueError: The charset is invalid, or both or neither conversion options were supplied.
        """
    @overload
    def __init__(self, value: _Scalar, *, using: str) -> None: ...

@final
class ABS(_SQLFunction):
    """Return the absolute value of a scalar expression."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class ACOS(_SQLFunction):
    """Return the inverse cosine in radians."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class ASIN(_SQLFunction):
    """Return the inverse sine in radians."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class ATAN(_SQLFunction):
    """Return the inverse tangent, optionally using point coordinates (x, y)."""
    def __init__(self, y: _Scalar, x: _Scalar = ...) -> None: ...

@final
class ATAN2(_SQLFunction):
    """Return the angle of the point (x, y) in radians."""
    def __init__(self, y: _Scalar, x: _Scalar) -> None: ...

@final
class BIT_COUNT(_SQLFunction):
    """Count the bits set in the supplied value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class CEIL(_SQLFunction):
    """Return the smallest integer greater than or equal to value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class CONV(_SQLFunction):
    """Convert a number between two bases and return text."""
    def __init__(self, value: _Scalar, from_base: _Scalar, to_base: _Scalar) -> None: ...

@final
class COS(_SQLFunction):
    """Return the cosine of an angle in radians."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class COT(_SQLFunction):
    """Return the cotangent of an angle in radians."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class CRC32(_SQLFunction):
    """Return the unsigned CRC-32 checksum of the argument."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class DEGREES(_SQLFunction):
    """Convert an angle from radians to degrees."""
    def __init__(self, radians: _Scalar) -> None: ...

@final
class EXP(_SQLFunction):
    """Return e raised to the given power."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class FLOOR(_SQLFunction):
    """Return the largest integer less than or equal to value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class LN(_SQLFunction):
    """Return the natural logarithm."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class LOG(_SQLFunction):
    """Return the natural logarithm with one argument or the logarithm of value in the supplied base."""
    def __init__(self, base_or_value: _Scalar, value: _Scalar = ...) -> None: ...

@final
class LOG10(_SQLFunction):
    """Return the base-ten logarithm."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class LOG2(_SQLFunction):
    """Return the base-two logarithm."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class MOD(_SQLFunction):
    """Return the remainder after dividing dividend by divisor."""
    def __init__(self, dividend: _Scalar, divisor: _Scalar) -> None: ...

@final
class PI(_SQLFunction):
    """Return the value of pi."""
    def __init__(self) -> None: ...

@final
class POW(_SQLFunction):
    """Raise base to the given exponent."""
    def __init__(self, base: _Scalar, exponent: _Scalar) -> None: ...

@final
class RADIANS(_SQLFunction):
    """Convert an angle from degrees to radians."""
    def __init__(self, degrees: _Scalar) -> None: ...

@final
class RAND(_SQLFunction):
    """Return a random value in [0, 1), optionally initializing the generator with a seed."""
    def __init__(self, seed: _Scalar = ...) -> None: ...

@final
class ROUND(_SQLFunction):
    """Round value to digits decimal places, defaulting to zero places."""
    def __init__(self, value: _Scalar, digits: _Scalar = ...) -> None: ...

@final
class SIGN(_SQLFunction):
    """Return -1, 0, or 1 according to the sign of value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class SIN(_SQLFunction):
    """Return the sine of an angle in radians."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class SQRT(_SQLFunction):
    """Return the square root."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class TAN(_SQLFunction):
    """Return the tangent of an angle in radians."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class TRUNCATE(_SQLFunction):
    """Truncate value to the given number of decimal places."""
    def __init__(self, value: _Scalar, digits: _Scalar) -> None: ...

@final
class DATE(_SQLFunction):
    """Extract the date part of a date or datetime expression."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class EXTRACT(_SQLFunction):
    """Extract the requested MySQL temporal unit from a scalar expression."""
    def __init__(self, unit: _ExtractUnit, value: _Scalar) -> None: ...

@final
class DATE_ADD(_SQLFunction):
    """Add one MySQL interval to a date or datetime expression."""
    def __init__(self, date: _Scalar, interval: _Interval) -> None: ...

@final
class SUM(_SQLFunction):
    """Sum a scalar expression over a group, with optional DISTINCT."""
    def __init__(self, value: _Scalar, *, distinct: bool = False) -> None: ...

@final
class ASCII(_SQLFunction):
    """Return the numeric code of the first byte of value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class BIN(_SQLFunction):
    """Return the binary digits of an integer as text."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class BIT_LENGTH(_SQLFunction):
    """Return the length of value in bits."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class CHAR(_SQLFunction):
    """Return characters represented by one or more numeric codes with an optional MySQL charset."""
    def __init__(self, code: _Scalar, *codes: _Scalar, using: str | None = None) -> None: ...

@final
class CHAR_LENGTH(_SQLFunction):
    """Return the length of value in characters."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class CONCAT(_SQLFunction):
    """Concatenate all supplied values as text or binary data."""
    def __init__(self, value: _Scalar, *values: _Scalar) -> None: ...

@final
class CONCAT_WS(_SQLFunction):
    """Join non-NULL values with separator."""
    def __init__(self, separator: _Scalar, value: _Scalar, *values: _Scalar) -> None: ...

@final
class ELT(_SQLFunction):
    """Select the value at a one-based index."""
    def __init__(self, index: _Scalar, value: _Scalar, *values: _Scalar) -> None: ...

@final
class EXPORT_SET(_SQLFunction):
    """Select on or off text for each bit and join the results."""
    @overload
    def __init__(self, bits: _Scalar, on: _Scalar, off: _Scalar, separator: _Scalar = ...) -> None: ...
    @overload
    def __init__(
        self, bits: _Scalar, on: _Scalar, off: _Scalar, separator: _Scalar, number_of_bits: _Scalar,
    ) -> None: ...

@final
class FIELD(_SQLFunction):
    """Return the one-based index of value among the remaining arguments."""
    def __init__(self, value: _Scalar, first: _Scalar, *values: _Scalar) -> None: ...

@final
class FIND_IN_SET(_SQLFunction):
    """Find the one-based position of value in a comma-separated string."""
    def __init__(self, value: _Scalar, string_list: _Scalar) -> None: ...

@final
class FORMAT(_SQLFunction):
    """Format a number with grouping separators and a specified scale."""
    def __init__(self, value: _Scalar, digits: _Scalar, locale: _Scalar = ...) -> None: ...

@final
class FROM_BASE64(_SQLFunction):
    """Decode a base64 string to binary data."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class HEX(_SQLFunction):
    """Return the hexadecimal representation of a number or byte string."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class INSERT(_SQLFunction):
    """Replace part of a string beginning at a one-based position."""
    def __init__(self, value: _Scalar, position: _Scalar, length: _Scalar, replacement: _Scalar) -> None: ...

@final
class INSTR(_SQLFunction):
    """Return the one-based position of substring in value or zero."""
    def __init__(self, value: _Scalar, substring: _Scalar) -> None: ...

@final
class LEFT(_SQLFunction):
    """Return the leftmost length characters."""
    def __init__(self, value: _Scalar, length: _Scalar) -> None: ...

@final
class LENGTH(_SQLFunction):
    """Return the length of value in bytes."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class LOCATE(_SQLFunction):
    """Find substring starting at an optional one-based position."""
    def __init__(self, substring: _Scalar, value: _Scalar, position: _Scalar = ...) -> None: ...

@final
class LOWER(_SQLFunction):
    """Convert text to lowercase using its character set."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class LPAD(_SQLFunction):
    """Pad or truncate value on the left to the requested character length."""
    def __init__(self, value: _Scalar, length: _Scalar, padding: _Scalar) -> None: ...

@final
class LTRIM(_SQLFunction):
    """Remove leading spaces."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class MAKE_SET(_SQLFunction):
    """Join values selected by the corresponding bits."""
    def __init__(self, bits: _Scalar, value: _Scalar, *values: _Scalar) -> None: ...

@final
class OCT(_SQLFunction):
    """Return the octal digits of an integer as text."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class ORD(_SQLFunction):
    """Return the combined byte code of the first character."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class POSITION(_SQLFunction):
    """Return the one-based position of substring within value, or zero."""
    def __init__(self, substring: _Scalar, value: _Scalar) -> None: ...

@final
class QUOTE(_SQLFunction):
    """Return the server's quoted SQL representation of a value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class REGEXP_INSTR(_SQLFunction):
    """Return a position of the requested regular expression match."""
    @overload
    def __init__(self, value: _Scalar, pattern: _Scalar, position: _Scalar = ...) -> None: ...
    @overload
    def __init__(
        self, value: _Scalar, pattern: _Scalar, position: _Scalar, occurrence: _Scalar, return_option: _Scalar = ...,
    ) -> None: ...
    @overload
    def __init__(
        self, value: _Scalar, pattern: _Scalar, position: _Scalar, occurrence: _Scalar, return_option: _Scalar, match_type: _Scalar,
    ) -> None: ...

@final
class REGEXP_LIKE(_SQLFunction):
    """Test whether value matches the regular expression."""
    def __init__(self, value: _Scalar, pattern: _Scalar, match_type: _Scalar = ...) -> None: ...

@final
class REGEXP_REPLACE(_SQLFunction):
    """Replace regular expression matches with the supplied text."""
    @overload
    def __init__(
        self, value: _Scalar, pattern: _Scalar, replacement: _Scalar, position: _Scalar = ...,
    ) -> None: ...
    @overload
    def __init__(
        self, value: _Scalar, pattern: _Scalar, replacement: _Scalar, position: _Scalar, occurrence: _Scalar, match_type: _Scalar = ...,
    ) -> None: ...

@final
class REGEXP_SUBSTR(_SQLFunction):
    """Return the requested regular expression match."""
    @overload
    def __init__(self, value: _Scalar, pattern: _Scalar, position: _Scalar = ...) -> None: ...
    @overload
    def __init__(
        self, value: _Scalar, pattern: _Scalar, position: _Scalar, occurrence: _Scalar, match_type: _Scalar = ...,
    ) -> None: ...

@final
class REPEAT(_SQLFunction):
    """Return count copies of value."""
    def __init__(self, value: _Scalar, count: _Scalar) -> None: ...

@final
class REPLACE(_SQLFunction):
    """Replace all occurrences of substring in value."""
    def __init__(self, value: _Scalar, substring: _Scalar, replacement: _Scalar) -> None: ...

@final
class REVERSE(_SQLFunction):
    """Return the characters in reverse order."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class RIGHT(_SQLFunction):
    """Return the rightmost length characters."""
    def __init__(self, value: _Scalar, length: _Scalar) -> None: ...

@final
class RPAD(_SQLFunction):
    """Pad or truncate value on the right to the requested character length."""
    def __init__(self, value: _Scalar, length: _Scalar, padding: _Scalar) -> None: ...

@final
class RTRIM(_SQLFunction):
    """Remove trailing spaces."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class SOUNDEX(_SQLFunction):
    """Return the MySQL Soundex code for value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class SPACE(_SQLFunction):
    """Return a string of count space characters."""
    def __init__(self, count: _Scalar) -> None: ...

@final
class STRCMP(_SQLFunction):
    """Compare strings using the effective collation."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class SUBSTRING(_SQLFunction):
    """Return characters beginning at the specified position."""
    def __init__(self, value: _Scalar, position: _Scalar, length: _Scalar = ...) -> None: ...

@final
class SUBSTRING_INDEX(_SQLFunction):
    """Return the portion before or after the requested delimiter occurrence."""
    def __init__(self, value: _Scalar, delimiter: _Scalar, count: _Scalar) -> None: ...

@final
class TO_BASE64(_SQLFunction):
    """Encode a value as base64 text."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class TRIM(_SQLFunction):
    """Remove a repeated prefix or suffix, defaulting to spaces on both sides."""
    def __init__(
        self, value: _Scalar, *, remove: _Scalar = ...,
        direction: Literal["BOTH", "LEADING", "TRAILING"] | None = None,
    ) -> None: ...

@final
class UNHEX(_SQLFunction):
    """Decode hexadecimal digits to binary data."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class UPPER(_SQLFunction):
    """Convert text to uppercase using its character set."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class AES_DECRYPT(_SQLFunction):
    """Decrypt AES ciphertext using the session's block mode and optional key derivation."""
    @overload
    def __init__(self, value: _Scalar, key: _Scalar, iv: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, value: _Scalar, key: _Scalar, iv: _Scalar, kdf: _Scalar, salt: _Scalar = ...) -> None: ...
    @overload
    def __init__(
        self, value: _Scalar, key: _Scalar, iv: _Scalar, kdf: _Scalar, salt: _Scalar, info_or_iterations: _Scalar,
    ) -> None: ...

@final
class AES_ENCRYPT(_SQLFunction):
    """Encrypt data using the session's block mode and optional key derivation."""
    @overload
    def __init__(self, value: _Scalar, key: _Scalar, iv: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, value: _Scalar, key: _Scalar, iv: _Scalar, kdf: _Scalar, salt: _Scalar = ...) -> None: ...
    @overload
    def __init__(
        self, value: _Scalar, key: _Scalar, iv: _Scalar, kdf: _Scalar, salt: _Scalar, info_or_iterations: _Scalar,
    ) -> None: ...

@final
class BIN_TO_UUID(_SQLFunction):
    """Convert a binary UUID to text, optionally reversing the time-field swap."""
    def __init__(self, value: _Scalar, swap_flag: _Scalar = ...) -> None: ...

@final
class CHARSET(_SQLFunction):
    """Return the character set of value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class COALESCE(_SQLFunction):
    """Return the first value that is not SQL NULL."""
    def __init__(self, value: _Scalar, *values: _Scalar) -> None: ...

@final
class COERCIBILITY(_SQLFunction):
    """Return the collation coercibility of value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class COLLATION(_SQLFunction):
    """Return the collation of value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class COMPRESS(_SQLFunction):
    """Compress value into MySQL's binary format."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class CONNECTION_ID(_SQLFunction):
    """Return the current server connection identifier."""
    def __init__(self) -> None: ...

@final
class CURRENT_ROLE(_SQLFunction):
    """Return the active roles of the current session."""
    def __init__(self) -> None: ...

@final
class CURRENT_USER(_SQLFunction):
    """Return the MySQL account used to check privileges."""
    def __init__(self) -> None: ...

@final
class DATABASE(_SQLFunction):
    """Return the current default database."""
    def __init__(self) -> None: ...

@final
class GREATEST(_SQLFunction):
    """Return the greatest value according to MySQL comparison rules."""
    def __init__(self, first: _Scalar, second: _Scalar, *values: _Scalar) -> None: ...

@final
class ICU_VERSION(_SQLFunction):
    """Return the ICU library version used by the server."""
    def __init__(self) -> None: ...

@final
class IF(_SQLFunction):
    """Select a value according to the SQL condition."""
    def __init__(self, condition: _Scalar, if_true: _Scalar, if_false: _Scalar) -> None: ...

@final
class IFNULL(_SQLFunction):
    """Return fallback when value is SQL NULL."""
    def __init__(self, value: _Scalar, fallback: _Scalar) -> None: ...

@final
class INET6_ATON(_SQLFunction):
    """Convert a text IPv4 or IPv6 address to binary."""
    def __init__(self, address: _Scalar) -> None: ...

@final
class INET6_NTOA(_SQLFunction):
    """Convert a binary IPv4 or IPv6 address to text."""
    def __init__(self, address: _Scalar) -> None: ...

@final
class INET_ATON(_SQLFunction):
    """Convert a text IPv4 address to an integer."""
    def __init__(self, address: _Scalar) -> None: ...

@final
class INET_NTOA(_SQLFunction):
    """Convert an integer IPv4 address to text."""
    def __init__(self, address: _Scalar) -> None: ...

@final
class INTERVAL(_SQLFunction):
    """Return the position of value among increasing numeric boundaries."""
    def __init__(self, value: _Scalar, first: _Scalar, *boundaries: _Scalar) -> None: ...

@final
class ISNULL(_SQLFunction):
    """Test whether value is SQL NULL."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class IS_IPV4(_SQLFunction):
    """Test whether address is valid IPv4 text."""
    def __init__(self, address: _Scalar) -> None: ...

@final
class IS_IPV4_COMPAT(_SQLFunction):
    """Test whether a binary address is IPv4-compatible IPv6."""
    def __init__(self, address: _Scalar) -> None: ...

@final
class IS_IPV4_MAPPED(_SQLFunction):
    """Test whether a binary address is IPv4-mapped IPv6."""
    def __init__(self, address: _Scalar) -> None: ...

@final
class IS_IPV6(_SQLFunction):
    """Test whether address is valid IPv6 text."""
    def __init__(self, address: _Scalar) -> None: ...

@final
class IS_UUID(_SQLFunction):
    """Test whether value is a valid MySQL UUID string."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class LAST_INSERT_ID(_SQLFunction):
    """Read the last insert ID or set it for the session when value is supplied."""
    def __init__(self, value: _Scalar = ...) -> None: ...

@final
class LEAST(_SQLFunction):
    """Return the least value according to MySQL comparison rules."""
    def __init__(self, first: _Scalar, second: _Scalar, *values: _Scalar) -> None: ...

@final
class NULLIF(_SQLFunction):
    """Return SQL NULL when left equals right, otherwise left."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class RANDOM_BYTES(_SQLFunction):
    """Return length random bytes from the server."""
    def __init__(self, length: _Scalar) -> None: ...

@final
class ROW_COUNT(_SQLFunction):
    """Return the affected row count from the preceding statement."""
    def __init__(self) -> None: ...

@final
class SHA2(_SQLFunction):
    """Return a hexadecimal SHA-2 digest using the specified digest width."""
    def __init__(self, value: _Scalar, bits: _Scalar) -> None: ...

@final
class UNCOMPRESS(_SQLFunction):
    """Decode MySQL compressed data to its original bytes."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class UNCOMPRESSED_LENGTH(_SQLFunction):
    """Return the original byte length of MySQL compressed data."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class USER(_SQLFunction):
    """Return the supplied client username and client host."""
    def __init__(self) -> None: ...

@final
class UUID(_SQLFunction):
    """Generate a version-1 UUID string when the server evaluates the expression."""
    def __init__(self) -> None: ...

@final
class UUID_SHORT(_SQLFunction):
    """Generate a server-based unsigned integer identifier."""
    def __init__(self) -> None: ...

@final
class UUID_TO_BIN(_SQLFunction):
    """Convert a UUID to binary, optionally swapping the time fields."""
    def __init__(self, value: _Scalar, swap_flag: _Scalar = ...) -> None: ...

@final
class VERSION(_SQLFunction):
    """Return the server's version string."""
    def __init__(self) -> None: ...

@final
class JSON_ARRAY(_SQLFunction):
    """Build a JSON array from zero or more SQL values."""
    def __init__(self, *values: _Scalar) -> None: ...

@final
class JSON_ARRAY_APPEND(_SQLFunction):
    """Append values to arrays at the specified JSON paths."""
    def __init__(self, document: _Scalar, path: _Scalar, value: _Scalar, *path_values: _Scalar) -> None: ...

@final
class JSON_ARRAY_INSERT(_SQLFunction):
    """Insert values at JSON array positions."""
    def __init__(self, document: _Scalar, path: _Scalar, value: _Scalar, *path_values: _Scalar) -> None: ...

@final
class JSON_INSERT(_SQLFunction):
    """Insert values at missing JSON paths."""
    def __init__(self, document: _Scalar, path: _Scalar, value: _Scalar, *path_values: _Scalar) -> None: ...

@final
class JSON_OBJECT(_SQLFunction):
    """Build a JSON object from alternating keys and values.

    The constructor checks the parity of the variadic tail at runtime.
    """
    @overload
    def __init__(self) -> None:
        """Raises:
            TypeError: Keys and values must occur in pairs.
        """
    @overload
    def __init__(self, key: _Scalar, value: _Scalar, /, *key_values: _Scalar) -> None: ...

@final
class JSON_REPLACE(_SQLFunction):
    """Replace values at existing JSON paths."""
    def __init__(self, document: _Scalar, path: _Scalar, value: _Scalar, *path_values: _Scalar) -> None: ...

@final
class JSON_SEARCH(_SQLFunction):
    """Find one or all matching strings in a JSON document."""
    @overload
    def __init__(self, document: _Scalar, mode: _Scalar, search: _Scalar) -> None:
        """Raises:
            TypeError: Paths require an explicit escape character or None.
            ValueError: The escape string exceeds one character.
        """
    @overload
    def __init__(
        self, document: _Scalar, mode: _Scalar, search: _Scalar, escape_char: str | None, *paths: _Scalar,
    ) -> None: ...

@final
class JSON_SET(_SQLFunction):
    """Insert or replace values at the specified JSON paths."""
    def __init__(self, document: _Scalar, path: _Scalar, value: _Scalar, *path_values: _Scalar) -> None: ...

_JsonDefault: TypeAlias = tuple[Literal["default"], str | int | float | None]
_JsonPolicy: TypeAlias = Literal["null", "error"] | _JsonDefault
_JsonValueType: TypeAlias = (
    _sqltype.FLOAT | _sqltype.DOUBLE | _sqltype.DECIMAL | _sqltype.SIGNED | _sqltype.UNSIGNED
    | _sqltype.DATE | _sqltype.TIME | _sqltype.DATETIME | _sqltype.YEAR | _sqltype.CHAR
)
_JsonValueTarget: TypeAlias = _JsonValueType | type[_JsonValueType] | type[_sqltype.JSON]

@final
class JSON_VALUE(_SQLFunction):
    """Extract a JSON scalar at a literal path, optionally with a conversion target."""
    @overload
    def __init__(
        self, document: _Scalar, path: str,
        *, returning: _JsonValueTarget | None = None,
        on_empty: Literal["null", "error"] | None = None, on_error: _JsonPolicy | None = None,
    ) -> None:
        """Raises:
            ValueError: A policy token is unknown or the target is unsupported.
            TypeError: A policy or default literal has the wrong type or structure.
        """
    @overload
    def __init__(
        self, document: _Scalar, path: str,
        *, returning: _JsonValueTarget | None = None,
        on_empty: _JsonDefault, on_error: _JsonPolicy | None = None,
    ) -> None: ...

@final
class JSON_CONTAINS(_SQLFunction):
    """Check whether a JSON document contains a candidate at an optional path."""
    def __init__(self, document: _Scalar, candidate: _Scalar, path: _Scalar = ...) -> None: ...

@final
class JSON_CONTAINS_PATH(_SQLFunction):
    """Check for data at one or all given JSON paths."""
    def __init__(self, document: _Scalar, mode: _Scalar, path: _Scalar, *paths: _Scalar) -> None: ...

@final
class JSON_DEPTH(_SQLFunction):
    """Return the maximum depth of a JSON document."""
    def __init__(self, document: _Scalar) -> None: ...

@final
class JSON_EXTRACT(_SQLFunction):
    """Extract JSON data at the specified paths."""
    def __init__(self, document: _Scalar, path: _Scalar, *paths: _Scalar) -> None: ...

@final
class JSON_KEYS(_SQLFunction):
    """Return the keys of a JSON object at an optional path."""
    def __init__(self, document: _Scalar, path: _Scalar = ...) -> None: ...

@final
class JSON_LENGTH(_SQLFunction):
    """Return the length of a JSON value at an optional path."""
    def __init__(self, document: _Scalar, path: _Scalar = ...) -> None: ...

@final
class JSON_MERGE_PATCH(_SQLFunction):
    """Merge JSON documents using JSON Merge Patch."""
    def __init__(self, document: _Scalar, other: _Scalar, *documents: _Scalar) -> None: ...

@final
class JSON_MERGE_PRESERVE(_SQLFunction):
    """Merge JSON documents while preserving conflicting values."""
    def __init__(self, document: _Scalar, other: _Scalar, *documents: _Scalar) -> None: ...

@final
class JSON_OVERLAPS(_SQLFunction):
    """Check whether JSON documents share an element or key-value pair."""
    def __init__(self, document: _Scalar, other: _Scalar) -> None: ...

@final
class JSON_PRETTY(_SQLFunction):
    """Return an indented representation of a JSON document."""
    def __init__(self, document: _Scalar) -> None: ...

@final
class JSON_QUOTE(_SQLFunction):
    """Quote a string as a JSON string literal."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class JSON_REMOVE(_SQLFunction):
    """Remove JSON values at the specified paths."""
    def __init__(self, document: _Scalar, path: _Scalar, *paths: _Scalar) -> None: ...

@final
class JSON_SCHEMA_VALID(_SQLFunction):
    """Check a JSON document against a JSON Schema."""
    def __init__(self, schema: _Scalar, document: _Scalar) -> None: ...

@final
class JSON_SCHEMA_VALIDATION_REPORT(_SQLFunction):
    """Return the JSON Schema validation report for a document."""
    def __init__(self, schema: _Scalar, document: _Scalar) -> None: ...

@final
class JSON_STORAGE_FREE(_SQLFunction):
    """Return bytes freed in a JSON column by in-place updates."""
    def __init__(self, document: _Scalar) -> None: ...

@final
class JSON_STORAGE_SIZE(_SQLFunction):
    """Return the binary storage size of a JSON document."""
    def __init__(self, document: _Scalar) -> None: ...

@final
class JSON_TYPE(_SQLFunction):
    """Return the type name of the JSON value."""
    def __init__(self, document: _Scalar) -> None: ...

@final
class JSON_UNQUOTE(_SQLFunction):
    """Unquote a JSON string to yield a SQL string."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class JSON_VALID(_SQLFunction):
    """Check whether a value is a valid JSON document."""
    def __init__(self, document: _Scalar) -> None: ...

@final
class ADDDATE(_SQLFunction):
    """Add a number of days or an explicit MySQL interval to a date."""
    def __init__(self, date: _Scalar, days: _Scalar | _Interval) -> None: ...

@final
class SUBDATE(_SQLFunction):
    """Subtract a number of days or an explicit MySQL interval from a date."""
    def __init__(self, date: _Scalar, days: _Scalar | _Interval) -> None: ...

@final
class DATE_SUB(_SQLFunction):
    """Subtract an explicit MySQL interval from a date or datetime."""
    def __init__(self, date: _Scalar, interval: _Interval) -> None: ...

@final
class GET_FORMAT(_SQLFunction):
    """Return a MySQL format string for the given temporal type and format name."""
    def __init__(self, type: Literal["DATE", "TIME", "DATETIME", "TIMESTAMP"], format: _Scalar) -> None: ...

@final
class TIMESTAMPADD(_SQLFunction):
    """Add an integer quantity in a selected unit to a temporal value."""
    def __init__(self, unit: _TimestampUnit, quantity: _Scalar, value: _Scalar) -> None: ...

@final
class TIMESTAMPDIFF(_SQLFunction):
    """Return end minus start as a count of completed units."""
    def __init__(self, unit: _TimestampUnit, start: _Scalar, end: _Scalar) -> None: ...

@final
class CURRENT_TIME(_SQLFunction):
    """Return the current session time with optional fractional precision."""
    def __init__(self, fsp: int | None = None) -> None: ...

@final
class CURRENT_TIMESTAMP(_SQLFunction):
    """Return the current session datetime with optional fractional precision."""
    def __init__(self, fsp: int | None = None) -> None: ...

@final
class NOW(_SQLFunction):
    """Return the session datetime at statement start with optional fractional precision."""
    def __init__(self, fsp: int | None = None) -> None: ...

@final
class SYSDATE(_SQLFunction):
    """Return the system datetime at invocation with optional fractional precision."""
    def __init__(self, fsp: int | None = None) -> None: ...

@final
class UTC_TIME(_SQLFunction):
    """Return the current UTC time with optional fractional precision."""
    def __init__(self, fsp: int | None = None) -> None: ...

@final
class UTC_TIMESTAMP(_SQLFunction):
    """Return the current UTC datetime with optional fractional precision."""
    def __init__(self, fsp: int | None = None) -> None: ...

@final
class ADDTIME(_SQLFunction):
    """Add a time value to a time or datetime."""
    def __init__(self, value: _Scalar, time: _Scalar) -> None: ...

@final
class CONVERT_TZ(_SQLFunction):
    """Convert a datetime from one time zone to another."""
    def __init__(self, value: _Scalar, from_zone: _Scalar, to_zone: _Scalar) -> None: ...

@final
class CURRENT_DATE(_SQLFunction):
    """Return the current date in the session time zone."""
    def __init__(self) -> None: ...

@final
class DATEDIFF(_SQLFunction):
    """Return left minus right as a difference in calendar days."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class DATE_FORMAT(_SQLFunction):
    """Format a date or datetime with a MySQL format string."""
    def __init__(self, value: _Scalar, format: _Scalar) -> None: ...

@final
class DAY(_SQLFunction):
    """Return the day of the month."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class DAYNAME(_SQLFunction):
    """Return the localized name of the weekday."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class DAYOFWEEK(_SQLFunction):
    """Return the weekday index, with Sunday as 1."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class DAYOFYEAR(_SQLFunction):
    """Return the day of the year starting at 1."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class FROM_DAYS(_SQLFunction):
    """Convert a MySQL day number to a date."""
    def __init__(self, days: _Scalar) -> None: ...

@final
class FROM_UNIXTIME(_SQLFunction):
    """Convert Unix epoch seconds to the session time zone, optionally formatting the result."""
    def __init__(self, seconds: _Scalar, format: _Scalar = ...) -> None: ...

@final
class HOUR(_SQLFunction):
    """Extract the hour component of a time or datetime."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class LAST_DAY(_SQLFunction):
    """Return the date of the last day of the input month."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class MAKEDATE(_SQLFunction):
    """Make a date from a year and day of the year."""
    def __init__(self, year: _Scalar, day_of_year: _Scalar) -> None: ...

@final
class MAKETIME(_SQLFunction):
    """Make a time from hours, minutes, and seconds."""
    def __init__(self, hour: _Scalar, minute: _Scalar, second: _Scalar) -> None: ...

@final
class MICROSECOND(_SQLFunction):
    """Extract the microsecond component of a temporal value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class MINUTE(_SQLFunction):
    """Extract the minute component of a temporal value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class MONTH(_SQLFunction):
    """Return the number of the month."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class MONTHNAME(_SQLFunction):
    """Return the localized name of the month."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class PERIOD_ADD(_SQLFunction):
    """Add months to a MySQL year-month period."""
    def __init__(self, period: _Scalar, months: _Scalar) -> None: ...

@final
class PERIOD_DIFF(_SQLFunction):
    """Return the difference in months between two year-month periods."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class QUARTER(_SQLFunction):
    """Return the quarter of the year."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class SECOND(_SQLFunction):
    """Extract the seconds component of a temporal value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class SEC_TO_TIME(_SQLFunction):
    """Convert a number of seconds to a MySQL time."""
    def __init__(self, seconds: _Scalar) -> None: ...

@final
class STR_TO_DATE(_SQLFunction):
    """Parse a string using a MySQL temporal format."""
    def __init__(self, value: _Scalar, format: _Scalar) -> None: ...

@final
class SUBTIME(_SQLFunction):
    """Subtract a time value from a time or datetime."""
    def __init__(self, value: _Scalar, time: _Scalar) -> None: ...

@final
class TIME(_SQLFunction):
    """Extract the time component of a temporal expression."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class TIMEDIFF(_SQLFunction):
    """Return the difference between two times or datetimes."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class TIMESTAMP(_SQLFunction):
    """Return a datetime, optionally adding a time value."""
    def __init__(self, value: _Scalar, time: _Scalar = ...) -> None: ...

@final
class TIME_FORMAT(_SQLFunction):
    """Format a time with a MySQL format string."""
    def __init__(self, value: _Scalar, format: _Scalar) -> None: ...

@final
class TIME_TO_SEC(_SQLFunction):
    """Convert a time to a number of seconds."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class TO_DAYS(_SQLFunction):
    """Return the MySQL day number for a date."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class TO_SECONDS(_SQLFunction):
    """Return the number of seconds since year zero."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class UNIX_TIMESTAMP(_SQLFunction):
    """Return Unix epoch seconds for a session datetime or for the current time."""
    def __init__(self, value: _Scalar = ...) -> None: ...

@final
class UTC_DATE(_SQLFunction):
    """Return the current date in UTC."""
    def __init__(self) -> None: ...

@final
class WEEK(_SQLFunction):
    """Return the week number using MySQL's optional week mode."""
    def __init__(self, value: _Scalar, mode: _Scalar = ...) -> None: ...

@final
class WEEKDAY(_SQLFunction):
    """Return the weekday index, with Monday as 0."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class WEEKOFYEAR(_SQLFunction):
    """Return the ISO week number of a date."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class YEAR(_SQLFunction):
    """Return the year of a date or datetime."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class YEARWEEK(_SQLFunction):
    """Return the corresponding year and week number using MySQL's optional week mode."""
    def __init__(self, value: _Scalar, mode: _Scalar = ...) -> None: ...

@final
class AVG(_SQLFunction):
    """Return the average of the group, optionally over distinct values."""
    def __init__(self, value: _Scalar, *, distinct: bool = False) -> None: ...

@final
class MAX(_SQLFunction):
    """Return the largest group value. DISTINCT does not affect the result."""
    def __init__(self, value: _Scalar, *, distinct: bool = False) -> None: ...

@final
class MIN(_SQLFunction):
    """Return the smallest group value. DISTINCT does not affect the result."""
    def __init__(self, value: _Scalar, *, distinct: bool = False) -> None: ...

@final
class COUNT(_SQLFunction):
    """Count all rows, non-NULL values, or distinct tuples of non-NULL values."""
    @overload
    def __init__(self, *, distinct: Literal[False] = False) -> None:
        """Raises:
            TypeError: DISTINCT requires operands and multiple operands require DISTINCT.
        """
    @overload
    def __init__(self, value: _Scalar, /, *, distinct: bool = False) -> None: ...
    @overload
    def __init__(self, value: _Scalar, second: _Scalar, /, *values: _Scalar, distinct: Literal[True]) -> None: ...

_SortKey = tuple[_Identifier, Literal["ASC", "DESC"]]

@final
class GROUP_CONCAT(_SQLFunction):
    """Concatenate non-NULL values with an optional explicit order and separator."""
    def __init__(
        self, value: _Scalar, *values: _Scalar, distinct: bool = False,
        order_by: list[_SortKey] | tuple[_SortKey, ...] | None = None,
        separator: str | None = None,
    ) -> None:
        """Raises:
            ValueError: The ordering sequence is empty or a direction is invalid.
            TypeError: An ordering item must pair a column with a direction.
        """

@final
class FIRST_VALUE(_SQLFunction):
    """Return the value for the first row of the window frame."""
    def __init__(self, value: _Scalar, *, null_treatment: Literal["RESPECT NULLS"] | None = None) -> None: ...

@final
class LAST_VALUE(_SQLFunction):
    """Return the value for the last row of the window frame."""
    def __init__(self, value: _Scalar, *, null_treatment: Literal["RESPECT NULLS"] | None = None) -> None: ...

@final
class LAG(_SQLFunction):
    """Return the value a given number of rows before the current row."""
    @overload
    def __init__(self, value: _Scalar, *, null_treatment: Literal["RESPECT NULLS"] | None = None) -> None:
        """Raises:
            TypeError: A default requires an explicit offset.
        """
    @overload
    def __init__(
        self, value: _Scalar, offset: int, default: _Scalar = ...,
        *, null_treatment: Literal["RESPECT NULLS"] | None = None,
    ) -> None: ...

@final
class LEAD(_SQLFunction):
    """Return the value a given number of rows after the current row."""
    @overload
    def __init__(self, value: _Scalar, *, null_treatment: Literal["RESPECT NULLS"] | None = None) -> None:
        """Raises:
            TypeError: A default requires an explicit offset.
        """
    @overload
    def __init__(
        self, value: _Scalar, offset: int, default: _Scalar = ...,
        *, null_treatment: Literal["RESPECT NULLS"] | None = None,
    ) -> None: ...

@final
class NTH_VALUE(_SQLFunction):
    """Return the value at a positive position within the window frame."""
    def __init__(
        self, value: _Scalar, position: int, *, from_position: Literal["FIRST"] | None = None,
        null_treatment: Literal["RESPECT NULLS"] | None = None,
    ) -> None: ...

@final
class NTILE(_SQLFunction):
    """Divide the partition into a positive number of ordered buckets."""
    def __init__(self, buckets: int) -> None: ...

@final
class ANY_VALUE(_SQLFunction):
    """Return a value without an ONLY_FULL_GROUP_BY check."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class BIT_AND(_SQLFunction):
    """Return the bitwise AND over the values in a group."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class BIT_OR(_SQLFunction):
    """Return the bitwise OR over the values in a group."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class BIT_XOR(_SQLFunction):
    """Return the bitwise XOR over the values in a group."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class GROUPING(_SQLFunction):
    """Return a bit mask identifying rollup values for the given grouping expressions."""
    def __init__(self, value: _Scalar, *values: _Scalar) -> None: ...

@final
class JSON_ARRAYAGG(_SQLFunction):
    """Aggregate the group values into one JSON array."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class JSON_OBJECTAGG(_SQLFunction):
    """Aggregate keys and values into one JSON object."""
    def __init__(self, key: _Scalar, value: _Scalar) -> None: ...

@final
class STDDEV_POP(_SQLFunction):
    """Return the population standard deviation of the group."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class STDDEV_SAMP(_SQLFunction):
    """Return the sample standard deviation of the group."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class VAR_POP(_SQLFunction):
    """Return the population variance of the group."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class VAR_SAMP(_SQLFunction):
    """Return the sample variance of the group."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class CUME_DIST(_SQLFunction):
    """Return the current row's cumulative distribution within the partition."""
    def __init__(self) -> None: ...

@final
class DENSE_RANK(_SQLFunction):
    """Return the peer-group rank without gaps."""
    def __init__(self) -> None: ...

@final
class PERCENT_RANK(_SQLFunction):
    """Return the current row's relative rank within its partition."""
    def __init__(self) -> None: ...

@final
class RANK(_SQLFunction):
    """Return the rank of the current row with gaps for peers."""
    def __init__(self) -> None: ...

@final
class ROW_NUMBER(_SQLFunction):
    """Return the sequential number of the current row in its partition."""
    def __init__(self) -> None: ...

@final
class GeometryCollection(_SQLFunction):
    """Construct a geometry collection, optionally with zero components."""
    def __init__(self, *geometries: _Scalar) -> None: ...

@final
class ST_Collect(_SQLFunction):
    """Collect geometries in a group or window, optionally removing duplicates."""
    def __init__(self, value: _Scalar, *, distinct: bool = False) -> None: ...

@final
class LineString(_SQLFunction):
    """Construct a line string from points or point WKB."""
    def __init__(self, point: _Scalar, *points: _Scalar) -> None: ...

@final
class MBRContains(_SQLFunction):
    """Test whether the outer bounding rectangle contains the inner rectangle."""
    def __init__(self, outer: _Scalar, inner: _Scalar) -> None: ...

@final
class MBRCoveredBy(_SQLFunction):
    """Test whether the inner bounding rectangle is covered by the outer rectangle."""
    def __init__(self, inner: _Scalar, outer: _Scalar) -> None: ...

@final
class MBRCovers(_SQLFunction):
    """Test whether the outer bounding rectangle covers the inner rectangle."""
    def __init__(self, outer: _Scalar, inner: _Scalar) -> None: ...

@final
class MBRDisjoint(_SQLFunction):
    """Test whether the bounding rectangles are disjoint."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class MBREquals(_SQLFunction):
    """Test whether the bounding rectangles are equal."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class MBRIntersects(_SQLFunction):
    """Test whether the bounding rectangles intersect."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class MBROverlaps(_SQLFunction):
    """Test whether the bounding rectangles overlap."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class MBRTouches(_SQLFunction):
    """Test whether the bounding rectangles touch."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class MBRWithin(_SQLFunction):
    """Test whether the inner bounding rectangle is within the outer rectangle."""
    def __init__(self, inner: _Scalar, outer: _Scalar) -> None: ...

@final
class MultiLineString(_SQLFunction):
    """Construct a multiline string from lines or line WKB."""
    def __init__(self, line: _Scalar, *lines: _Scalar) -> None: ...

@final
class MultiPoint(_SQLFunction):
    """Construct a multipoint from points or point WKB."""
    def __init__(self, point: _Scalar, *points: _Scalar) -> None: ...

@final
class MultiPolygon(_SQLFunction):
    """Construct a multipolygon from polygons or polygon WKB."""
    def __init__(self, polygon: _Scalar, *polygons: _Scalar) -> None: ...

@final
class Point(_SQLFunction):
    """Construct a point from its x and y coordinates."""
    def __init__(self, x: _Scalar, y: _Scalar) -> None: ...

@final
class Polygon(_SQLFunction):
    """Construct a polygon from its exterior ring and any interior rings."""
    def __init__(self, ring: _Scalar, *rings: _Scalar) -> None: ...

@final
class STRING_TO_VECTOR(_SQLFunction):
    """Convert a bracketed list of numbers to a MySQL vector."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class ST_Area(_SQLFunction):
    """Return the area of the polygon or multipolygon."""
    def __init__(self, geometry: _Scalar) -> None: ...

@final
class ST_AsBinary(_SQLFunction):
    """Convert a geometry to WKB, optionally specifying axis order."""
    def __init__(self, geometry: _Scalar, options: _Scalar = ...) -> None: ...

@final
class ST_AsGeoJSON(_SQLFunction):
    """Convert a geometry to GeoJSON with optional precision and formatting flags."""
    @overload
    def __init__(self, geometry: _Scalar, maximum_decimal_digits: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, geometry: _Scalar, maximum_decimal_digits: _Scalar, options: _Scalar) -> None: ...

@final
class ST_AsText(_SQLFunction):
    """Convert a geometry to WKT, optionally specifying axis order."""
    def __init__(self, geometry: _Scalar, options: _Scalar = ...) -> None: ...

@final
class ST_Buffer(_SQLFunction):
    """Return the areas within the distance using up to three buffer strategies."""
    @overload
    def __init__(self, geometry: _Scalar, distance: _Scalar, strategy1: _Scalar = ...) -> None: ...
    @overload
    def __init__(
        self, geometry: _Scalar, distance: _Scalar, strategy1: _Scalar, strategy2: _Scalar, strategy3: _Scalar = ...,
    ) -> None: ...

@final
class ST_Buffer_Strategy(_SQLFunction):
    """Construct a binary strategy for ST_Buffer."""
    def __init__(self, strategy: _Scalar, points_per_circle: _Scalar = ...) -> None: ...

@final
class ST_Centroid(_SQLFunction):
    """Return the centroid of the geometry."""
    def __init__(self, geometry: _Scalar) -> None: ...

@final
class ST_Contains(_SQLFunction):
    """Test whether the first geometry contains the second."""
    def __init__(self, outer: _Scalar, inner: _Scalar) -> None: ...

@final
class ST_ConvexHull(_SQLFunction):
    """Return the convex hull of the geometry."""
    def __init__(self, geometry: _Scalar) -> None: ...

@final
class ST_Crosses(_SQLFunction):
    """Test whether the geometries cross."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class ST_Difference(_SQLFunction):
    """Return the points of the first geometry outside the second."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class ST_Dimension(_SQLFunction):
    """Return the topological dimension of the geometry."""
    def __init__(self, geometry: _Scalar) -> None: ...

@final
class ST_Disjoint(_SQLFunction):
    """Test whether the geometries are disjoint."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class ST_Distance(_SQLFunction):
    """Return the shortest distance between geometries in the optional unit."""
    def __init__(self, left: _Scalar, right: _Scalar, unit: _Scalar = ...) -> None: ...

@final
class ST_Distance_Sphere(_SQLFunction):
    """Return spherical distance in metres, optionally specifying a radius."""
    def __init__(self, left: _Scalar, right: _Scalar, radius: _Scalar = ...) -> None: ...

@final
class ST_EndPoint(_SQLFunction):
    """Return the endpoint of the line."""
    def __init__(self, line: _Scalar) -> None: ...

@final
class ST_Envelope(_SQLFunction):
    """Return the minimum bounding geometry."""
    def __init__(self, geometry: _Scalar) -> None: ...

@final
class ST_Equals(_SQLFunction):
    """Test whether the geometries represent the same set of points."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class ST_ExteriorRing(_SQLFunction):
    """Return the exterior ring of the polygon."""
    def __init__(self, polygon: _Scalar) -> None: ...

@final
class ST_FrechetDistance(_SQLFunction):
    """Return the discrete Frechet distance between line geometries."""
    def __init__(self, left: _Scalar, right: _Scalar, unit: _Scalar = ...) -> None: ...

@final
class ST_GeoHash(_SQLFunction):
    """Encode a point or longitude and latitude as a geohash of the given maximum length."""
    def __init__(
        self,
        longitude_or_point: _Scalar,
        latitude_or_maximum_length: _Scalar,
        maximum_length: _Scalar = ...,
    ) -> None: ...

@final
class ST_GeomCollFromText(_SQLFunction):
    """Construct a geometry collection from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_GeomCollFromWKB(_SQLFunction):
    """Construct a geometry collection from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_GeomFromGeoJSON(_SQLFunction):
    """Convert a GeoJSON document into a geometry."""
    @overload
    def __init__(self, document: _Scalar, options: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, document: _Scalar, options: _Scalar, srid: _Scalar) -> None: ...

@final
class ST_GeomFromText(_SQLFunction):
    """Construct a geometry from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_GeomFromWKB(_SQLFunction):
    """Construct a geometry from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_GeometryN(_SQLFunction):
    """Return the geometry at the one-based collection position."""
    def __init__(self, collection: _Scalar, position: _Scalar) -> None: ...

@final
class ST_GeometryType(_SQLFunction):
    """Return the name of the geometry type."""
    def __init__(self, geometry: _Scalar) -> None: ...

@final
class ST_HausdorffDistance(_SQLFunction):
    """Return the discrete Hausdorff distance between geometries."""
    def __init__(self, left: _Scalar, right: _Scalar, unit: _Scalar = ...) -> None: ...

@final
class ST_InteriorRingN(_SQLFunction):
    """Return the interior ring at the one-based position."""
    def __init__(self, polygon: _Scalar, position: _Scalar) -> None: ...

@final
class ST_Intersection(_SQLFunction):
    """Return the intersection of two geometries."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class ST_Intersects(_SQLFunction):
    """Test whether the geometries intersect."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class ST_IsClosed(_SQLFunction):
    """Test whether the line or multiline is closed."""
    def __init__(self, geometry: _Scalar) -> None: ...

@final
class ST_IsEmpty(_SQLFunction):
    """Test whether the geometry is empty."""
    def __init__(self, geometry: _Scalar) -> None: ...

@final
class ST_IsSimple(_SQLFunction):
    """Test whether the geometry is simple."""
    def __init__(self, geometry: _Scalar) -> None: ...

@final
class ST_IsValid(_SQLFunction):
    """Test whether the geometry is valid."""
    def __init__(self, geometry: _Scalar) -> None: ...

@final
class ST_LatFromGeoHash(_SQLFunction):
    """Decode the latitude from a geohash."""
    def __init__(self, geohash: _Scalar) -> None: ...

@final
class ST_Latitude(_SQLFunction):
    """Get a geographic latitude or return a point with the given latitude."""
    def __init__(self, point: _Scalar, latitude: _Scalar = ...) -> None: ...

@final
class ST_Length(_SQLFunction):
    """Return the length of a line or multiline geometry."""
    def __init__(self, geometry: _Scalar, unit: _Scalar = ...) -> None: ...

@final
class ST_LineFromText(_SQLFunction):
    """Construct a line string from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_LineFromWKB(_SQLFunction):
    """Construct a line string from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_LineInterpolatePoint(_SQLFunction):
    """Return the point at a fraction of the line length."""
    def __init__(self, line: _Scalar, fraction: _Scalar) -> None: ...

@final
class ST_LineInterpolatePoints(_SQLFunction):
    """Return the points at successive fractions of the line length."""
    def __init__(self, line: _Scalar, fraction: _Scalar) -> None: ...

@final
class ST_LongFromGeoHash(_SQLFunction):
    """Decode the longitude from a geohash."""
    def __init__(self, geohash: _Scalar) -> None: ...

@final
class ST_Longitude(_SQLFunction):
    """Get a geographic longitude or return a point with the given longitude."""
    def __init__(self, point: _Scalar, longitude: _Scalar = ...) -> None: ...

@final
class ST_MLineFromText(_SQLFunction):
    """Construct a multiline string from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_MLineFromWKB(_SQLFunction):
    """Construct a multiline string from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_MPointFromText(_SQLFunction):
    """Construct a multipoint from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_MPointFromWKB(_SQLFunction):
    """Construct a multipoint from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_MPolyFromText(_SQLFunction):
    """Construct a multipolygon from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_MPolyFromWKB(_SQLFunction):
    """Construct a multipolygon from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_MakeEnvelope(_SQLFunction):
    """Return the envelope defined by two points."""
    def __init__(self, first_point: _Scalar, second_point: _Scalar) -> None: ...

@final
class ST_NumGeometries(_SQLFunction):
    """Return the number of geometries in the collection."""
    def __init__(self, collection: _Scalar) -> None: ...

@final
class ST_NumInteriorRings(_SQLFunction):
    """Return the number of interior rings in the polygon."""
    def __init__(self, polygon: _Scalar) -> None: ...

@final
class ST_NumPoints(_SQLFunction):
    """Return the number of points in the line."""
    def __init__(self, line: _Scalar) -> None: ...

@final
class ST_Overlaps(_SQLFunction):
    """Test whether the two shapes overlap."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class ST_PointAtDistance(_SQLFunction):
    """Return the point at a distance along the line."""
    def __init__(self, line: _Scalar, distance: _Scalar) -> None: ...

@final
class ST_PointFromGeoHash(_SQLFunction):
    """Decode a geohash into a point in the selected reference system."""
    def __init__(self, geohash: _Scalar, srid: _Scalar) -> None: ...

@final
class ST_PointFromText(_SQLFunction):
    """Construct a point from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_PointFromWKB(_SQLFunction):
    """Construct a point from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_PointN(_SQLFunction):
    """Return the point at the one-based position in the line."""
    def __init__(self, line: _Scalar, position: _Scalar) -> None: ...

@final
class ST_PolyFromText(_SQLFunction):
    """Construct a polygon from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_PolyFromWKB(_SQLFunction):
    """Construct a polygon from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_SRID(_SQLFunction):
    """Get the spatial reference ID or set it without transforming the coordinates."""
    def __init__(self, geometry: _Scalar, srid: _Scalar = ...) -> None: ...

@final
class ST_Simplify(_SQLFunction):
    """Simplify the geometry within the supplied distance."""
    def __init__(self, geometry: _Scalar, maximum_distance: _Scalar) -> None: ...

@final
class ST_StartPoint(_SQLFunction):
    """Return the start point of the line."""
    def __init__(self, line: _Scalar) -> None: ...

@final
class ST_SwapXY(_SQLFunction):
    """Return a copy with the x and y coordinates exchanged."""
    def __init__(self, geometry: _Scalar) -> None: ...

@final
class ST_SymDifference(_SQLFunction):
    """Return the points belonging to exactly one of the two geometries."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class ST_Touches(_SQLFunction):
    """Test whether the two geometries touch."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class ST_Transform(_SQLFunction):
    """Transform the geometry into the target reference system."""
    def __init__(self, geometry: _Scalar, target_srid: _Scalar) -> None: ...

@final
class ST_Union(_SQLFunction):
    """Return the union of the two geometries."""
    def __init__(self, left: _Scalar, right: _Scalar) -> None: ...

@final
class ST_Validate(_SQLFunction):
    """Return a valid geometry, or NULL if the geometry is invalid."""
    def __init__(self, geometry: _Scalar) -> None: ...

@final
class ST_Within(_SQLFunction):
    """Test whether the first geometry lies within the second."""
    def __init__(self, inner: _Scalar, outer: _Scalar) -> None: ...

@final
class ST_X(_SQLFunction):
    """Get the x coordinate or return a point with the given x coordinate."""
    def __init__(self, point: _Scalar, x: _Scalar = ...) -> None: ...

@final
class ST_Y(_SQLFunction):
    """Get the y coordinate or return a point with the given y coordinate."""
    def __init__(self, point: _Scalar, y: _Scalar = ...) -> None: ...

@final
class VECTOR_DIM(_SQLFunction):
    """Return the number of entries in a MySQL vector."""
    def __init__(self, vector: _Scalar) -> None: ...

@final
class VECTOR_TO_STRING(_SQLFunction):
    """Return the textual representation of a MySQL vector."""
    def __init__(self, vector: _Scalar) -> None: ...

@final
class CEILING(_SQLFunction):
    """Return the smallest integer greater than or equal to value."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class CHARACTER_LENGTH(_SQLFunction):
    """Return the length of value in characters."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class CURDATE(_SQLFunction):
    """Return the current date in the session time zone."""
    def __init__(self) -> None: ...

@final
class CURTIME(_SQLFunction):
    """Return the current session time with optional fractional precision."""
    def __init__(self, fsp: int | None = None) -> None: ...

@final
class DAYOFMONTH(_SQLFunction):
    """Return the day of the month."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class FROM_VECTOR(_SQLFunction):
    """Return the textual representation of a MySQL vector."""
    def __init__(self, vector: _Scalar) -> None: ...

@final
class GeomCollection(_SQLFunction):
    """Construct a geometry collection, optionally with zero components."""
    def __init__(self, *geometries: _Scalar) -> None: ...

@final
class LCASE(_SQLFunction):
    """Convert text to lowercase using its character set."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class LOCALTIME(_SQLFunction):
    """Return the session datetime at statement start with optional fractional precision."""
    def __init__(self, fsp: int | None = None) -> None: ...

@final
class LOCALTIMESTAMP(_SQLFunction):
    """Return the session datetime at statement start with optional fractional precision."""
    def __init__(self, fsp: int | None = None) -> None: ...

@final
class MID(_SQLFunction):
    """Return characters beginning at the specified position."""
    def __init__(self, value: _Scalar, position: _Scalar, length: _Scalar = ...) -> None: ...

@final
class OCTET_LENGTH(_SQLFunction):
    """Return the length of value in bytes."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class POWER(_SQLFunction):
    """Raise base to the given exponent."""
    def __init__(self, base: _Scalar, exponent: _Scalar) -> None: ...

@final
class SCHEMA(_SQLFunction):
    """Return the current default database."""
    def __init__(self) -> None: ...

@final
class SESSION_USER(_SQLFunction):
    """Return the supplied client username and client host."""
    def __init__(self) -> None: ...

@final
class ST_AsWKB(_SQLFunction):
    """Convert a geometry to WKB, optionally specifying axis order."""
    def __init__(self, geometry: _Scalar, options: _Scalar = ...) -> None: ...

@final
class ST_AsWKT(_SQLFunction):
    """Convert a geometry to WKT, optionally specifying axis order."""
    def __init__(self, geometry: _Scalar, options: _Scalar = ...) -> None: ...

@final
class ST_GeomCollFromTxt(_SQLFunction):
    """Construct a geometry collection from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_GeometryCollectionFromText(_SQLFunction):
    """Construct a geometry collection from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_GeometryCollectionFromWKB(_SQLFunction):
    """Construct a geometry collection from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_GeometryFromText(_SQLFunction):
    """Construct a geometry from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_GeometryFromWKB(_SQLFunction):
    """Construct a geometry from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_LineStringFromText(_SQLFunction):
    """Construct a line string from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_LineStringFromWKB(_SQLFunction):
    """Construct a line string from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_MultiLineStringFromText(_SQLFunction):
    """Construct a multiline string from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_MultiLineStringFromWKB(_SQLFunction):
    """Construct a multiline string from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_MultiPointFromText(_SQLFunction):
    """Construct a multipoint from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_MultiPointFromWKB(_SQLFunction):
    """Construct a multipoint from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_MultiPolygonFromText(_SQLFunction):
    """Construct a multipolygon from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_MultiPolygonFromWKB(_SQLFunction):
    """Construct a multipolygon from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_NumInteriorRing(_SQLFunction):
    """Return the number of interior rings in the polygon."""
    def __init__(self, polygon: _Scalar) -> None: ...

@final
class ST_PolygonFromText(_SQLFunction):
    """Construct a polygon from WKT."""
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkt: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class ST_PolygonFromWKB(_SQLFunction):
    """Construct a polygon from WKB."""
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, wkb: _Scalar, srid: _Scalar, options: _Scalar) -> None: ...

@final
class STD(_SQLFunction):
    """Return the population standard deviation of the group."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class STDDEV(_SQLFunction):
    """Return the population standard deviation of the group."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class SUBSTR(_SQLFunction):
    """Return characters beginning at the specified position."""
    def __init__(self, value: _Scalar, position: _Scalar, length: _Scalar = ...) -> None: ...

@final
class SYSTEM_USER(_SQLFunction):
    """Return the supplied client username and client host."""
    def __init__(self) -> None: ...

@final
class TO_VECTOR(_SQLFunction):
    """Convert a bracketed list of numbers to a MySQL vector."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class UCASE(_SQLFunction):
    """Convert text to uppercase using its character set."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class VARIANCE(_SQLFunction):
    """Return the population variance of the group."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class DEFAULT(_SQLFunction):
    """Return the declared default of a referenced column."""
    def __init__(self, column: _Identifier) -> None: ...

@final
class VALUES(_SQLFunction):
    """Reference the proposed input column in INSERT ON DUPLICATE KEY UPDATE."""
    def __init__(self, column: _Identifier) -> None: ...

@final
class MATCH(_SQLFunction):
    """Match one or more indexed columns against a full-text search value."""
    def __init__(
        self, columns: list[_Identifier] | tuple[_Identifier, ...], search: _Value,
        *, mode: _SearchMode | None = None,
    ) -> None: ...

@final
class NAME_CONST(_SQLFunction):
    """Return a literal and give its result column the supplied literal name."""
    def __init__(self, name: str, value: str | bytes | int | float | None) -> None: ...

@final
class WEIGHT_STRING(_SQLFunction):
    """Return a binary collation weight with an optional CHAR(N) or BINARY(N) target."""
    def __init__(self, value: _Scalar, target: _CharTarget | _BinaryTarget | None = None) -> None: ...

@final
class BENCHMARK(_SQLFunction):
    """Evaluate an expression repeatedly on the server and return zero."""
    def __init__(self, count: _Scalar, expression: _Scalar) -> None: ...

@final
class ETAG(_SQLFunction):
    """Compute a 128-bit row hash from one or more values; requires server support."""
    def __init__(self, value: _Scalar, *values: _Scalar) -> None: ...

@final
class ExtractValue(_SQLFunction):
    """Extract XML text matching an XPath expression."""
    def __init__(self, document: _Scalar, xpath: _Scalar) -> None: ...

@final
class FORMAT_BYTES(_SQLFunction):
    """Convert a byte count to a human-readable string."""
    def __init__(self, bytes: _Scalar) -> None: ...

@final
class FORMAT_PICO_TIME(_SQLFunction):
    """Convert a duration in picoseconds to a human-readable string."""
    def __init__(self, picoseconds: _Scalar) -> None: ...

@final
class FOUND_ROWS(_SQLFunction):
    """Return the row count from the preceding SELECT. This function is deprecated."""
    def __init__(self) -> None: ...

@final
class GET_LOCK(_SQLFunction):
    """Acquire a server-named lock for the current session."""
    def __init__(self, name: _Scalar, timeout: _Scalar) -> None: ...

@final
class IS_FREE_LOCK(_SQLFunction):
    """Test whether a server-named lock is free."""
    def __init__(self, name: _Scalar) -> None: ...

@final
class IS_USED_LOCK(_SQLFunction):
    """Return the connection identifier holding a server-named lock."""
    def __init__(self, name: _Scalar) -> None: ...

@final
class JSON_MERGE(_SQLFunction):
    """Merge JSON documents and preserve conflicting values using the deprecated SQL name."""
    def __init__(self, document: _Scalar, other: _Scalar, *documents: _Scalar) -> None: ...

@final
class LOAD_FILE(_SQLFunction):
    """Read a server-local file subject to FILE privilege and secure_file_priv."""
    def __init__(self, path: _Scalar) -> None: ...

@final
class MD5(_SQLFunction):
    """Return the hexadecimal MD5 digest. Recent MySQL versions require the legacy hashing component."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class PS_CURRENT_THREAD_ID(_SQLFunction):
    """Return the Performance Schema thread identifier for the current session."""
    def __init__(self) -> None: ...

@final
class PS_THREAD_ID(_SQLFunction):
    """Return the Performance Schema thread identifier for a connection."""
    def __init__(self, connection_id: _Scalar) -> None: ...

@final
class RELEASE_ALL_LOCKS(_SQLFunction):
    """Release all named locks held by the current session."""
    def __init__(self) -> None: ...

@final
class RELEASE_LOCK(_SQLFunction):
    """Release a named lock held by the current session."""
    def __init__(self, name: _Scalar) -> None: ...

@final
class ROLES_GRAPHML(_SQLFunction):
    """Return enabled and accessible roles in GraphML, subject to server privileges."""
    def __init__(self) -> None: ...

@final
class SHA(_SQLFunction):
    """Return the hexadecimal SHA-1 digest. Recent MySQL versions require the legacy hashing component."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class SHA1(_SQLFunction):
    """Return the hexadecimal SHA-1 digest. Recent MySQL versions require the legacy hashing component."""
    def __init__(self, value: _Scalar) -> None: ...

@final
class SLEEP(_SQLFunction):
    """Pause the server session for the supplied duration in seconds."""
    def __init__(self, seconds: _Scalar) -> None: ...

@final
class STATEMENT_DIGEST(_SQLFunction):
    """Return the normalized digest hash of one SQL statement."""
    def __init__(self, statement: _Scalar) -> None: ...

@final
class STATEMENT_DIGEST_TEXT(_SQLFunction):
    """Return the normalized text used to digest one SQL statement."""
    def __init__(self, statement: _Scalar) -> None: ...

@final
class UpdateXML(_SQLFunction):
    """Replace the XML fragment matching an XPath expression."""
    def __init__(self, document: _Scalar, xpath: _Scalar, replacement: _Scalar) -> None: ...

@final
class VALIDATE_PASSWORD_STRENGTH(_SQLFunction):
    """Return the password score from the server's validation component."""
    def __init__(self, password: _Scalar) -> None: ...

@final
class VERSION_WITH_UPDATE(_SQLFunction):
    """Return the four-part server version where the server supports it."""
    def __init__(self) -> None: ...

@final
class MASTER_POS_WAIT(_SQLFunction):
    """Wait for a replica to reach a source binlog position using the deprecated name."""
    @overload
    def __init__(self, log_name: _Scalar, log_pos: _Scalar, timeout: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, log_name: _Scalar, log_pos: _Scalar, timeout: _Scalar, channel: _Scalar) -> None: ...

@final
class SOURCE_POS_WAIT(_SQLFunction):
    """Wait for a replica to reach a source binlog position."""
    @overload
    def __init__(self, log_name: _Scalar, log_pos: _Scalar, timeout: _Scalar = ...) -> None: ...
    @overload
    def __init__(self, log_name: _Scalar, log_pos: _Scalar, timeout: _Scalar, channel: _Scalar) -> None: ...

@final
class WAIT_FOR_EXECUTED_GTID_SET(_SQLFunction):
    """Wait until the local server has executed the given GTID set."""
    def __init__(self, gtid_set: _Scalar, timeout: _Scalar = ...) -> None: ...

@final
class asynchronous_connection_failover_add_managed(_SQLFunction):
    """Add a managed group to a replication channel's asynchronous source list."""
    def __init__(
        self,
        channel: _Scalar,
        managed_type: _Scalar,
        managed_name: _Scalar,
        host: _Scalar,
        port: _Scalar,
        network_namespace: _Scalar,
        primary_weight: _Scalar,
        secondary_weight: _Scalar,
    ) -> None: ...

@final
class asynchronous_connection_failover_add_source(_SQLFunction):
    """Add one source to a replication channel's asynchronous source list."""
    def __init__(
        self,
        channel: _Scalar,
        host: _Scalar,
        port: _Scalar,
        network_namespace: _Scalar,
        weight: _Scalar,
    ) -> None: ...

@final
class asynchronous_connection_failover_delete_managed(_SQLFunction):
    """Remove a managed group from a replication channel's asynchronous source list."""
    def __init__(self, channel: _Scalar, managed_name: _Scalar) -> None: ...

@final
class asynchronous_connection_failover_delete_source(_SQLFunction):
    """Remove a source from a replication channel's asynchronous source list."""
    def __init__(
        self,
        channel: _Scalar,
        host: _Scalar,
        port: _Scalar,
        network_namespace: _Scalar,
    ) -> None: ...

@final
class asynchronous_connection_failover_reset(_SQLFunction):
    """Clear asynchronous failover settings on a server outside a replication group."""
    def __init__(self) -> None: ...

@final
class group_replication_disable_member_action(_SQLFunction):
    """Disable a member action for the specified group replication event."""
    def __init__(self, name: _Scalar, event: _Scalar) -> None: ...

@final
class group_replication_enable_member_action(_SQLFunction):
    """Enable a member action for the specified group replication event."""
    def __init__(self, name: _Scalar, event: _Scalar) -> None: ...

@final
class group_replication_get_communication_protocol(_SQLFunction):
    """Return the communication protocol version used by the replication group."""
    def __init__(self) -> None: ...

@final
class group_replication_get_write_concurrency(_SQLFunction):
    """Return the group replication maximum number of consensus instances in progress."""
    def __init__(self) -> None: ...

@final
class group_replication_reset_member_actions(_SQLFunction):
    """Restore default member actions on a server outside a replication group."""
    def __init__(self) -> None: ...

@final
class group_replication_set_as_primary(_SQLFunction):
    """Appoint a replication group member as primary, optionally with a transaction timeout."""
    def __init__(self, member_uuid: _Scalar, timeout: _Scalar = ...) -> None: ...

@final
class group_replication_set_communication_protocol(_SQLFunction):
    """Set the replication group's communication protocol to the supplied server version."""
    def __init__(self, version: _Scalar) -> None: ...

@final
class group_replication_set_write_concurrency(_SQLFunction):
    """Set the group replication maximum number of consensus instances in progress."""
    def __init__(self, concurrency: _Scalar) -> None: ...

@final
class group_replication_switch_to_multi_primary_mode(_SQLFunction):
    """Switch a running replication group into multi-primary mode."""
    def __init__(self) -> None: ...

@final
class group_replication_switch_to_single_primary_mode(_SQLFunction):
    """Switch to single-primary mode, optionally selecting a member by UUID."""
    def __init__(self, member_uuid: _Scalar = ...) -> None: ...
