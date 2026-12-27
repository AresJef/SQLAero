"""Offset-preserving Rust mask with optional string contents keyed by offset."""

import re
from collections.abc import Callable, Iterator

RUST_NON_CODE = re.compile(
    r'//[^\n]*|/\*|\b(?:br|cr|r)(?P<hashes>\#*)"'
    r"""|(?:\b[bc])?"(?:[^"\\]|\\[\s\S])*"|(?:\bb)?'(?:[^'\\\n]|\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|[^\n]))'"""
)
BLOCK_BOUNDARY = re.compile(r"/\*|\*/")


def rust_code(source: str, strings: dict[int, str] | None = None) -> str:
    """Mask comments and literals while preserving source offsets."""
    return _mask(source, strings, keep_literals=False)


def _mask(source: str, strings: dict[int, str] | None, *, keep_literals: bool) -> str:
    parts: list[str] = []
    offset = 0
    while (token := RUST_NON_CODE.search(source, offset)) is not None:
        end = token.end()
        if token.group() == "/*":
            depth = 1
            for boundary in BLOCK_BOUNDARY.finditer(source, end):
                depth += 1 if boundary.group() == "/*" else -1
                if depth == 0:
                    end = boundary.end()
                    break
            else:
                end = len(source)
        elif (hashes := token.group("hashes")) is not None:
            closing = '"' + hashes
            close_at = source.find(closing, end)
            end = len(source) if close_at == -1 else close_at + len(closing)
        if strings is not None and '"' in token.group() and not token.group().startswith(("//", "'", "b'")):
            literal = source[token.start():end]
            strings[token.start()] = literal[literal.index('"') + 1:literal.rindex('"')]
        parts.append(source[offset:token.start()])
        start = token.start()
        if keep_literals and not token.group().startswith("/"):
            # Retain a single opaque token even for a literal-only argument.
            parts.append("0")
            start += 1
        parts.append(re.sub(r"[^\n]", " ", source[start:end]))
        offset = end
    parts.append(source[offset:])
    return "".join(parts)


_PAIRS = {"(": ")", "[": "]", "{": "}"}
_DELIMITER = re.compile(r"[(){}\[\]]")


def matching_delimiter(code: str, opening: int) -> int:
    """Return the matching closing index in masked code, or raise ValueError."""
    if not 0 <= opening < len(code) or code[opening] not in _PAIRS:
        raise ValueError(f"expected opening delimiter at {opening}")
    stack = [_PAIRS[code[opening]]]
    for token in _DELIMITER.finditer(code, opening + 1):
        char = token.group()
        if char in _PAIRS:
            stack.append(_PAIRS[char])
        elif char != stack.pop():
            raise ValueError(f"mismatched delimiter at {token.start()}")
        elif not stack:
            return token.start()
    raise ValueError(f"unclosed delimiter at {opening}")


_TOKEN = re.compile(r"(?:'|r#)?\w+|::|->|=>|<<|>>|==|!=|<=|>=|&&|\|\||\S")


def _tokens(code: str, start: int) -> Iterator[tuple[str, int, int]]:
    """Yield tokens with balanced groups represented by their opening token."""
    while match := _TOKEN.search(code, start):
        token = match.group()
        start = match.end()
        if token in _PAIRS:
            start = matching_delimiter(code, match.start()) + 1
        yield token, match.start(), start


def split_arguments(code: str, opening: int, *, types: bool = False) -> list[tuple[int, int]]:
    """Return half-open argument spans, including surrounding trivia.

    Use rust_mask(..., keep_literals=True) for lists containing literal values.
    Bracket groups are opaque. At list level recognize Rust type annotations,
    qualified paths, turbofish and closure parameters. Set types=True for
    macro lists of bare types (where < is generic). Raise ValueError on
    malformed delimiters instead of returning a partial list.
    """
    closing = matching_delimiter(code, opening)
    spans: list[tuple[int, int]] = []
    start = opening + 1
    angles = 0
    closure = False
    in_type = types
    in_cast = False
    closure_prefix = True
    previous = ""
    for token, pos, end in _tokens(code, start):
        if pos == closing:
            if angles or closure:
                raise ValueError(f"unclosed generic or closure at {opening}")
            if previous:
                spans.append((start, pos))
            break
        if token in ("<", "<<") and (angles or in_type or in_cast or previous in ("", "::", "for")):
            angles += len(token)
        elif token in (">", ">>") and angles:
            angles -= len(token)
        elif not angles:
            if token == "|" and (closure or closure_prefix):
                closure = not closure
                in_type = False
                in_cast = False
            elif token == "as":
                in_cast = True
            elif token in (":", "->"):
                in_type = True
            elif token == "," and not closure:
                spans.append((start, pos))
                start = end
                in_type = types
                in_cast = False
                closure_prefix = True
                previous = ""
                continue
            elif token == "=":
                in_type = False
                in_cast = False
            elif token in ("*", "&", "&&"):
                # A cast target may start with a pointer or reference.
                if previous not in ("as", "&", "&&", "mut", "const") and not previous.startswith("'"):
                    in_cast = False
            elif token in ("+", "-", "/", "%", "^", "|", "||", "==", "!=", "<=", ">=", ">", ">>"):
                in_cast = False
        if token not in ("&", "&&", "mut", "move", "async", "return"):
            closure_prefix = False
        previous = token
    return spans


_ATTRIBUTE = re.compile(r"#\s*\[")
_MACRO = re.compile(r"\bmacro_rules\s*!\s*(?P<name>(?:r#)?\w+)\s*(?P<opening>[({\[])")
_TERMINATOR = re.compile(r"\s*[;,]")
_CONTROL = re.compile(r"(?:if|while|for|loop|match)\b")
_ELSE = re.compile(r"\s*else\b")
_PATTERN_END = re.compile(r"\s*(?:=(?!=|>)|in\b)")
_SEMICOLON_ITEM = re.compile(r"(?:pub(?:\s*\([^)]*\))?\s+)?(?:type|let|const|static)\b")
_ITEM = re.compile(r"#\s*\[|\bmacro_rules\s*!")


def _item_end(code: str, start: int) -> int:
    """Find the end of a gated item, statement, field or variant."""
    # Conditions are expressions. Comparisons and let bindings do not
    # introduce generic arguments or semicolon-terminated initializers.
    control = _CONTROL.match(code, start)
    # A where clause or type alias may have ungrouped commas before its
    # body or semicolon. In a field or variant list the comma ends the item.
    comma_ends_item = _SEMICOLON_ITEM.match(code, start) is None
    initializer = False
    angles = 0
    for token, pos, end in _tokens(code, start):
        if token in (")", "]", "}"):
            return pos
        if control:
            if token != "{":
                continue
            if control.group() == "if" and _ELSE.match(code, end):
                continue
            # A destructuring pattern may itself contain a braced group.
            if _PATTERN_END.match(code, end):
                continue
            break
        if token == ";":
            return end
        if token == "where" and not angles:
            comma_ends_item = False
        if token in ("<", "<<") and not initializer:
            angles += len(token)
        elif token in (">", ">>") and angles:
            angles -= len(token)
        elif not angles:
            if token == "=":
                initializer = True
            elif token == "{" and not initializer:
                break
            elif token == "," and comma_ends_item:
                return end
    else:
        return len(code)
    terminator = _TERMINATOR.match(code, end)
    return terminator.end() if terminator else end


def rust_mask(
    source: str,
    *,
    mask_tests: bool = True,
    exclude_cfg: Callable[[str], bool] | None = None,
    mask_macros: bool | Callable[[str], bool] = False,
    keep_literals: bool = False,
) -> str:
    """Mask selected Rust regions while preserving character and newline offsets.

    By default exclude #[test] and #[cfg(test)] items. The optional predicate
    receives each other cfg condition as original source, without parentheses.
    No platform or feature evaluation is implicit. Macro masking applies to
    macro_rules! definitions only and accepts a bool or a name predicate.
    Literal markers use '0' at the token start.
    """
    code = _mask(source, None, keep_literals=keep_literals)
    parts: list[str] = []
    cursor = 0
    offset = 0
    while match := _ITEM.search(code, offset):
        start = match.start()
        offset = start
        exclude = False
        while attr := _ATTRIBUTE.match(code, offset):
            close = matching_delimiter(code, attr.end() - 1)
            body = code[attr.end():close]
            if mask_tests and body.strip() == "test":
                exclude = True
            elif cfg := re.fullmatch(r"\s*cfg\s*\((.*)\)\s*", body, re.DOTALL):
                if mask_tests and re.fullmatch(r"\s*test\s*,?\s*", cfg[1]):
                    exclude = True
                elif exclude_cfg is not None:
                    condition = source[attr.end() + cfg.start(1):attr.end() + cfg.end(1)]
                    exclude |= exclude_cfg(condition.strip())
            offset = close + 1
            while offset < len(code) and code[offset].isspace():
                offset += 1
        if macro := _MACRO.match(code, offset):
            offset = matching_delimiter(code, macro.start("opening")) + 1
            if terminator := _TERMINATOR.match(code, offset):
                offset = terminator.end()
            exclude |= mask_macros(macro["name"]) if callable(mask_macros) else mask_macros
        elif exclude:
            offset = _item_end(code, offset)
        elif offset == start:
            offset = match.end()
        if exclude:
            parts.append(code[cursor:start])
            parts.append(re.sub(r"[^\n]", " ", code[start:offset]))
            cursor = offset
    parts.append(code[cursor:])
    return "".join(parts)
