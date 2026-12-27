"""Replication signatures and execution against a standalone MySQL server."""

from collections.abc import Callable
from importlib import import_module
from inspect import signature
from typing import Any, cast

import pytest
from sqlaero import Connection, sqlfunc
from sqlaero.errors import SQLAeroError
from sqlaero.typing import EscapeInput

from tests._support.mysql_env import connection as connection, requires_mysql


MEMBER = "f2a34740-cc6b-41d7-89d5-e28e360e8b84"
CHANNEL = "sqlaero"
ACTION = "mysql_disable_super_read_only_if_primary"
EVENT = "AFTER_PRIMARY_ELECTION"

CASES: tuple[tuple[str, tuple[object, ...], str], ...] = (
    ("asynchronous_connection_failover_add_managed", (CHANNEL, "GroupReplication", MEMBER, "127.0.0.1", 1, "", 80, 60),
     "asynchronous_connection_failover_add_managed('sqlaero','GroupReplication','f2a34740-cc6b-41d7-89d5-e28e360e8b84','127.0.0.1',1,'',80,60)"),
    ("asynchronous_connection_failover_add_source", (CHANNEL, "127.0.0.1", 1, "", 60),
     "asynchronous_connection_failover_add_source('sqlaero','127.0.0.1',1,'',60)"),
    ("asynchronous_connection_failover_delete_managed", (CHANNEL, MEMBER),
     "asynchronous_connection_failover_delete_managed('sqlaero','f2a34740-cc6b-41d7-89d5-e28e360e8b84')"),
    ("asynchronous_connection_failover_delete_source", (CHANNEL, "127.0.0.1", 1, ""),
     "asynchronous_connection_failover_delete_source('sqlaero','127.0.0.1',1,'')"),
    ("asynchronous_connection_failover_reset", (),
     "asynchronous_connection_failover_reset()"),
    ("group_replication_disable_member_action", (ACTION, EVENT),
     "group_replication_disable_member_action('mysql_disable_super_read_only_if_primary','AFTER_PRIMARY_ELECTION')"),
    ("group_replication_enable_member_action", (ACTION, EVENT),
     "group_replication_enable_member_action('mysql_disable_super_read_only_if_primary','AFTER_PRIMARY_ELECTION')"),
    ("group_replication_get_communication_protocol", (),
     "group_replication_get_communication_protocol()"),
    ("group_replication_get_write_concurrency", (),
     "group_replication_get_write_concurrency()"),
    ("group_replication_reset_member_actions", (),
     "group_replication_reset_member_actions()"),
    ("group_replication_set_as_primary", (MEMBER, 1),
     "group_replication_set_as_primary('f2a34740-cc6b-41d7-89d5-e28e360e8b84',1)"),
    ("group_replication_set_communication_protocol", ("8.0.27",),
     "group_replication_set_communication_protocol('8.0.27')"),
    ("group_replication_set_write_concurrency", (10,),
     "group_replication_set_write_concurrency(10)"),
    ("group_replication_switch_to_multi_primary_mode", (),
     "group_replication_switch_to_multi_primary_mode()"),
    ("group_replication_switch_to_single_primary_mode", (MEMBER,),
     "group_replication_switch_to_single_primary_mode('f2a34740-cc6b-41d7-89d5-e28e360e8b84')"),
    ("MASTER_POS_WAIT", ("binlog.000001", 4, 1, CHANNEL),
     "MASTER_POS_WAIT('binlog.000001',4,1,'sqlaero')"),
    ("SOURCE_POS_WAIT", ("binlog.000001", 4, 1, CHANNEL),
     "SOURCE_POS_WAIT('binlog.000001',4,1,'sqlaero')"),
    ("WAIT_FOR_EXECUTED_GTID_SET", ("", 1),
     "WAIT_FOR_EXECUTED_GTID_SET('',1)"),
)


def test_replication_catalog_and_options() -> None:
    escape = getattr(import_module("sqlaero._sqlaero"), "_escape_projection")
    assert len({name for name, _, _ in CASES}) == 18
    for name, arguments, expected in CASES:
        cls: type[object] = getattr(sqlfunc, name)
        assert name in sqlfunc.__all__ and cls.__module__ == "sqlaero.sqlfunc"
        assert cls.__base__ is sqlfunc.ABS.__base__ and cls.__doc__
        signature(cls).bind(*arguments)
        constructor: Callable[..., EscapeInput] = getattr(sqlfunc, name)
        assert escape(constructor(*arguments)) == expected
    with pytest.raises(TypeError, match="omitted"):
        cast(Any, sqlfunc.SOURCE_POS_WAIT)("binlog.000001", 4, channel=CHANNEL)
    assert signature(sqlfunc.MASTER_POS_WAIT) == signature(sqlfunc.SOURCE_POS_WAIT)


@requires_mysql
def test_replication_grammar_and_standalone_capabilities(connection: Connection) -> None:
    with connection.cursor() as cursor:
        for name, arguments, expected in CASES:
            constructor: Callable[..., EscapeInput] = getattr(sqlfunc, name)
            expr = constructor(*arguments)
            sql = str(connection.escape(expr))
            assert sql == expected
        for constructor in (sqlfunc.MASTER_POS_WAIT, sqlfunc.SOURCE_POS_WAIT):
            cursor.execute("SELECT %s", constructor("binlog.000001", 4, 1))
            assert cursor.fetchone() == (None,)
        cursor.execute("SELECT @@GLOBAL.gtid_mode")
        mode = cursor.fetchone()
        assert mode is not None
        wait = sqlfunc.WAIT_FOR_EXECUTED_GTID_SET("", 1)
        if mode[0] == "OFF":
            with pytest.raises(SQLAeroError, match="GTID_MODE = OFF") as caught:
                cursor.execute("SELECT %s", wait)
            assert caught.value.is_server_error
        else:
            cursor.execute("SELECT %s", wait)
            assert cursor.fetchone() == (0,)
        for constructor in (
            sqlfunc.group_replication_get_communication_protocol,
            sqlfunc.group_replication_get_write_concurrency,
        ):
            with pytest.raises(SQLAeroError) as caught:
                cursor.execute("SELECT %s", constructor())
            assert caught.value.is_server_error
