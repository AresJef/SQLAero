"""Charset observations have separate frozen inputs and writable outputs."""

from pathlib import Path
import sys
from unittest.mock import Mock

import pytest

from tools import charset_tables


def test_default_paths(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(charset_tables, "ROOT", tmp_path)
    compile_masks = Mock()
    monkeypatch.setattr(charset_tables, "lexer_space", compile_masks)
    monkeypatch.setattr(sys, "argv", ["charset_tables.py", "--lexer"])
    charset_tables.main()
    output = tmp_path / ".local/charset-tables"
    compile_masks.assert_called_once_with(tmp_path / "evidence/rust-sync-kernel/charset", output.resolve())
    assert output.is_dir()
    assert not (tmp_path / "evidence").exists()


@pytest.mark.parametrize("relative", ["evidence", "Evidence/sub", "dist", "DIST/sub"])
def test_protected_output_rejected_before_creation(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, relative: str,
) -> None:
    monkeypatch.setattr(charset_tables, "ROOT", tmp_path)
    monkeypatch.setattr(sys, "argv", ["charset_tables.py", "--output-dir", str(tmp_path / relative)])
    with pytest.raises(ValueError, match="Protected output"):
        charset_tables.main()
    assert list(tmp_path.iterdir()) == []


def test_output_aliases(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(charset_tables, "ROOT", tmp_path)
    frozen = tmp_path / "evidence"
    frozen.mkdir()
    with pytest.raises(ValueError, match="Protected output"):
        charset_tables.checked_output_dir(frozen / "new")
    linked = tmp_path / "single-byte-identity.json"
    original = tmp_path / "original"
    original.touch()
    linked.hardlink_to(original)
    with pytest.raises(ValueError, match="Linked output"):
        charset_tables.output_file(tmp_path, linked.name)
    if sys.platform != "win32":
        # Windows symlink creation can require additional privileges.
        alias = tmp_path / "alias"
        alias.symlink_to(frozen, target_is_directory=True)
        with pytest.raises(ValueError, match="Protected output"):
            charset_tables.checked_output_dir(alias / "new")
        dangling = tmp_path / "lexer-space-identity.json"
        dangling.symlink_to(frozen / "missing")
        with pytest.raises(ValueError, match="Linked output"):
            charset_tables.output_file(tmp_path, dangling.name)
    assert list(frozen.iterdir()) == []


@pytest.mark.parametrize("filename", ["single_byte.rs", "lexer_space.rs"])
@pytest.mark.parametrize("link", ["hardlink", "symlink"] if sys.platform != "win32" else ["hardlink"])
def test_generated_source_rejects_links(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, filename: str, link: str,
) -> None:
    charset = tmp_path / "crates/sqlaero-core/src/charset"
    charset.mkdir(parents=True)
    original = tmp_path / "original"
    original.write_bytes(b"unchanged")
    source = charset / filename
    if link == "symlink":
        source.symlink_to(original)
    else:
        source.hardlink_to(original)
    names = charset_tables.single_byte_names()
    monkeypatch.setattr(charset_tables, "ROOT", tmp_path)
    if filename == "single_byte.rs":
        with pytest.raises(ValueError):
            charset_tables.emit(tmp_path, names, {name: [None] * 256 for name in names})
    else:
        monkeypatch.setattr(charset_tables, "single_byte_names", lambda: names)
        routes = names + "big5 cp932 eucjpms euckr gb18030 gb2312 gbk sjis ujis utf8mb4 ascii binary".split()
        observations = "".join(
            f"{name}\t{byte:02X}\t0\n" for name in routes for byte in range(256) if byte not in (10, 13)
        )
        for label in ("84", "97"):
            (tmp_path / f"lexer-space-mysql{label}.tsv").write_text(observations)
        with pytest.raises(ValueError):
            charset_tables.lexer_space(tmp_path, tmp_path)
    assert original.read_bytes() == b"unchanged"
