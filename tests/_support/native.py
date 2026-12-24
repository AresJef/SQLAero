"""Lazy access to installed native probes."""

from __future__ import annotations

from importlib import import_module
from typing import Any, TYPE_CHECKING

if TYPE_CHECKING:
    from sqlaero import Compression


def plan(sql: str, *args: object, **options: Any) -> list[tuple[bytes, int, int, bool]]:
    return getattr(import_module("sqlaero._sqlaero"), "_plan_sql")(sql, *args, **options)


def configured(**values: Any) -> "Compression":
    return getattr(import_module("sqlaero._sqlaero"), "Compression")(**values)


def prepared(value: object = None) -> tuple[tuple[str, ...], int]:
    return getattr(import_module("sqlaero._sqlaero"), "_parse_compression")(value)


def decode(source: list[bytes], **options: Any) -> tuple[tuple[str, int, str], ...]:
    return getattr(import_module("sqlaero._sqlaero"), "_warnings_from_packets")(source, **options)
