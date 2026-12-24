"""Offset-preserving Rust mask with optional string contents keyed by offset."""

import re

RUST_NON_CODE = re.compile(
    r'//[^\n]*|/\*|\b(?:br|cr|r)(?P<hashes>\#*)"'
    r"""|(?:\b[bc])?"(?:[^"\\]|\\[\s\S])*"|(?:\bb)?'(?:[^'\\\n]|\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|[^\n]))'"""
)
BLOCK_BOUNDARY = re.compile(r"/\*|\*/")


def rust_code(source: str, strings: dict[int, str] | None = None) -> str:
    """Mask comments and literals while preserving source offsets."""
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
        parts.append(re.sub(r"[^\n]", " ", source[token.start():end]))
        offset = end
    parts.append(source[offset:])
    return "".join(parts)
