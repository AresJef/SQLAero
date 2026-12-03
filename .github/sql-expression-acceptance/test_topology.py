"""Exercise SQLAero against test-owned source/replica services and components."""

from collections.abc import Callable
import hashlib
import json
from pathlib import Path
from secrets import token_urlsafe
import sys
import time
from typing import Any
from uuid import uuid4

import sqlaero
from sqlaero import sqlfunc
from sqlaero.errors import SQLAeroError


def start_connection(instance: dict[str, Any]) -> sqlaero.Connection:
    return sqlaero.connect(unix_socket=instance["socket"], user="root", database="mysql", autocommit=True)


def evaluate(cursor: sqlaero.Cursor, expr: Any) -> Any:
    cursor.execute("SELECT %s", expr)
    row = cursor.fetchone()
    assert row is not None
    print(type(expr).__name__, repr(row), flush=True)
    return row[0]


def scalar(cursor: sqlaero.Cursor, query: str) -> Any:
    cursor.execute(query)
    row = cursor.fetchone()
    assert row is not None
    return row[0]


def components(cursor: sqlaero.Cursor, instance: dict[str, Any]) -> None:
    files = Path(instance["files"])
    allowed = files / "sqlaero-evidence.bin"
    denied = files.parent / "sqlaero-outside.bin"
    content = b"SQLAero test-owned file\x00"
    try:
        allowed.write_bytes(content)
        denied.write_bytes(content)
        assert evaluate(cursor, sqlfunc.LOAD_FILE(str(allowed))) == content
        assert evaluate(cursor, sqlfunc.LOAD_FILE(str(denied))) is None
    finally:
        allowed.unlink(missing_ok=True)
        denied.unlink(missing_ok=True)

    uri = "file://component_validate_password"
    cursor.execute("SELECT component_urn FROM mysql.component WHERE component_urn=%s", uri)
    had_validation = cursor.fetchone() is not None
    if not had_validation:
        assert evaluate(cursor, sqlfunc.VALIDATE_PASSWORD_STRENGTH("Synthetic2!Validate9")) == 0
        cursor.execute("INSTALL COMPONENT 'file://component_validate_password'")
    try:
        assert evaluate(cursor, sqlfunc.VALIDATE_PASSWORD_STRENGTH("Synthetic2!Validate9")) > 0
        assert evaluate(cursor, sqlfunc.VALIDATE_PASSWORD_STRENGTH(None)) is None
    finally:
        if not had_validation:
            cursor.execute("UNINSTALL COMPONENT 'file://component_validate_password'")

    needs_hash = instance["version"] == "9.7"
    if needs_hash:
        for constructor in (sqlfunc.MD5, sqlfunc.SHA, sqlfunc.SHA1):
            try:
                evaluate(cursor, constructor("abc"))
            except SQLAeroError as exc:
                assert exc.is_server_error
                print(type(constructor("abc")).__name__, "component absent", str(exc).splitlines()[0])
            else:
                raise AssertionError("Expected the controlled component to be absent")
        cursor.execute("INSTALL COMPONENT 'file://component_classic_hashing'")
    try:
        assert evaluate(cursor, sqlfunc.MD5("abc")) == hashlib.md5(b"abc").hexdigest()
        expected = hashlib.sha1(b"abc").hexdigest()
        assert evaluate(cursor, sqlfunc.SHA("abc")) == expected
        assert evaluate(cursor, sqlfunc.SHA1("abc")) == expected
    finally:
        if needs_hash:
            cursor.execute("UNINSTALL COMPONENT 'file://component_classic_hashing'")


def replica(
    source: sqlaero.Cursor, replica: sqlaero.Cursor, source_port: int, group_uuid: str,
) -> None:
    channel = "sqlaero_test"
    source.execute("CREATE USER IF NOT EXISTS 'sqlaero_test_repl'@'127.0.0.1' IDENTIFIED BY 'Synthetic-Local-Replication-9!'")
    source.execute("GRANT REPLICATION SLAVE ON *.* TO 'sqlaero_test_repl'@'127.0.0.1'")
    source.execute("CREATE DATABASE IF NOT EXISTS sqlaero_replication_test")
    source.execute("CREATE TABLE IF NOT EXISTS sqlaero_replication_test.marker (id INT PRIMARY KEY)")
    marker_id = scalar(source, "SELECT COUNT(*) FROM sqlaero_replication_test.marker") + 1
    source.execute("INSERT INTO sqlaero_replication_test.marker VALUES (%s)", marker_id)
    source.execute("SHOW BINARY LOG STATUS")
    position = source.fetchone()
    assert position is not None
    target_gtids = scalar(source, "SELECT @@GLOBAL.gtid_executed")
    replica.execute(
        "CHANGE REPLICATION SOURCE TO SOURCE_HOST='127.0.0.1', SOURCE_PORT=%s, "
        "SOURCE_USER='sqlaero_test_repl', SOURCE_PASSWORD='Synthetic-Local-Replication-9!', "
        "GET_SOURCE_PUBLIC_KEY=1, SOURCE_AUTO_POSITION=1 FOR CHANNEL 'sqlaero_test'",
        source_port,
    )
    try:
        assert evaluate(replica, sqlfunc.asynchronous_connection_failover_add_source(
            channel, "127.0.0.1", source_port, "", 60,
        ))
        assert evaluate(replica, sqlfunc.asynchronous_connection_failover_delete_source(
            channel, "127.0.0.1", source_port, "",
        ))
        assert evaluate(replica, sqlfunc.asynchronous_connection_failover_add_managed(
            channel, "GroupReplication", group_uuid, "127.0.0.1", source_port, "", 80, 60,
        ))
        assert evaluate(replica, sqlfunc.asynchronous_connection_failover_delete_managed(channel, group_uuid))
        assert evaluate(replica, sqlfunc.asynchronous_connection_failover_reset())
        replica.execute("START REPLICA FOR CHANNEL 'sqlaero_test'")
        try:
            assert evaluate(replica, sqlfunc.WAIT_FOR_EXECUTED_GTID_SET(target_gtids, 8)) == 0
            for constructor in (sqlfunc.MASTER_POS_WAIT, sqlfunc.SOURCE_POS_WAIT):
                value = evaluate(replica, constructor(position[0], position[1], 8, channel))
                assert isinstance(value, int) and value >= 0
            assert scalar(replica, "SELECT MAX(id) FROM sqlaero_replication_test.marker") == marker_id
        finally:
            replica.execute("STOP REPLICA FOR CHANNEL 'sqlaero_test'")
    finally:
        replica.execute("RESET REPLICA ALL FOR CHANNEL 'sqlaero_test'")


def group(cursor: sqlaero.Cursor, group_uuid: str, xcom_port: int) -> None:
    action = "mysql_disable_super_read_only_if_primary"
    event = "AFTER_PRIMARY_ELECTION"
    assert evaluate(cursor, sqlfunc.group_replication_disable_member_action(action, event))
    assert evaluate(cursor, sqlfunc.group_replication_enable_member_action(action, event))
    assert evaluate(cursor, sqlfunc.group_replication_reset_member_actions())
    member = scalar(cursor, "SELECT @@server_uuid")
    cursor.execute("SET GLOBAL group_replication_group_name=%s", group_uuid)
    cursor.execute("SET GLOBAL group_replication_local_address=%s", f"127.0.0.1:{xcom_port}")
    cursor.execute("SET GLOBAL group_replication_group_seeds=%s", f"127.0.0.1:{xcom_port}")
    cursor.execute("SET GLOBAL group_replication_ip_allowlist='127.0.0.1'")
    cursor.execute("SET GLOBAL group_replication_bootstrap_group=ON")
    try:
        cursor.execute("START GROUP_REPLICATION")
    finally:
        cursor.execute("SET GLOBAL group_replication_bootstrap_group=OFF")
    try:
        deadline = time.monotonic() + 12
        while scalar(cursor, "SELECT MEMBER_STATE FROM performance_schema.replication_group_members") != "ONLINE":
            assert time.monotonic() < deadline
            time.sleep(0.1)
        protocol = evaluate(cursor, sqlfunc.group_replication_get_communication_protocol())
        assert isinstance(protocol, str) and protocol
        assert evaluate(cursor, sqlfunc.group_replication_set_communication_protocol(protocol))
        concurrency = evaluate(cursor, sqlfunc.group_replication_get_write_concurrency())
        assert isinstance(concurrency, int)
        changed = concurrency + 1 if concurrency < 200 else concurrency - 1

        def require_concurrency(expected: int) -> None:
            deadline = time.monotonic() + 5
            while scalar(cursor, "SELECT group_replication_get_write_concurrency()") != expected:
                assert time.monotonic() < deadline
                time.sleep(0.1)
            print("confirmed write concurrency", expected, flush=True)

        try:
            assert evaluate(cursor, sqlfunc.group_replication_set_write_concurrency(changed))
            require_concurrency(changed)
        finally:
            assert evaluate(cursor, sqlfunc.group_replication_set_write_concurrency(concurrency))
            require_concurrency(concurrency)
        assert evaluate(cursor, sqlfunc.group_replication_set_as_primary(member, 1))
        assert evaluate(cursor, sqlfunc.group_replication_switch_to_multi_primary_mode())
        assert scalar(cursor, "SELECT @@GLOBAL.group_replication_single_primary_mode") == 0
        assert evaluate(cursor, sqlfunc.group_replication_switch_to_single_primary_mode(member))
        assert scalar(cursor, "SELECT @@GLOBAL.group_replication_single_primary_mode") == 1
    finally:
        cursor.execute("STOP GROUP_REPLICATION")


def election(source: sqlaero.Cursor, peer: sqlaero.Cursor, first: int, second: int) -> None:
    group_uuid = str(uuid4())
    username = "sqlaero_group_recovery"
    password = token_urlsafe(18) + "9Z!"
    seeds = f"127.0.0.1:{first},127.0.0.1:{second}"
    for cursor, port in ((source, first), (peer, second)):
        cursor.execute("SET GLOBAL group_replication_group_name=%s", group_uuid)
        cursor.execute("SET GLOBAL group_replication_communication_stack='XCOM'")
        cursor.execute("SET GLOBAL group_replication_local_address=%s", f"127.0.0.1:{port}")
        cursor.execute("SET GLOBAL group_replication_group_seeds=%s", seeds)
        cursor.execute("SET GLOBAL group_replication_ip_allowlist='127.0.0.1'")
        cursor.execute("SET GLOBAL group_replication_recovery_get_public_key=ON")
        cursor.execute("SET SESSION sql_log_bin=0")
        try:
            cursor.execute("DROP USER IF EXISTS 'sqlaero_group_recovery'@'127.0.0.1'")
            try:
                cursor.execute("CREATE USER 'sqlaero_group_recovery'@'127.0.0.1' IDENTIFIED BY %s", password)
            except SQLAeroError as error:
                raise RuntimeError(f"Could not configure the isolated recovery user, code {error.code}") from None
            cursor.execute("GRANT REPLICATION SLAVE, CONNECTION_ADMIN ON *.* "
                           "TO 'sqlaero_group_recovery'@'127.0.0.1'")
        finally:
            cursor.execute("SET SESSION sql_log_bin=1")

    def start(cursor: sqlaero.Cursor) -> None:
        try:
            cursor.execute("START GROUP_REPLICATION USER=%s, PASSWORD=%s", (username, password))
        except SQLAeroError as error:
            raise RuntimeError(f"Could not start the isolated replication member, code {error.code}") from None

    def wait_for_roles(primary: str, secondary: str, seconds: int) -> None:
        needed = {(primary, "ONLINE", "PRIMARY"), (secondary, "ONLINE", "SECONDARY")}
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            roles: list[set[tuple[object, ...]]] = []
            for cursor in (source, peer):
                cursor.execute(
                    "SELECT MEMBER_ID,MEMBER_STATE,MEMBER_ROLE FROM performance_schema.replication_group_members"
                )
                roles.append(set(cursor.fetchall()))
            if all(view == needed for view in roles):
                print("Member roles in both views", sorted(needed), flush=True)
                return
            time.sleep(0.2)
        raise AssertionError(f"Both members did not confirm the requested roles: {roles}")

    first_id = scalar(source, "SELECT @@server_uuid")
    second_id = scalar(peer, "SELECT @@server_uuid")
    source.execute("SET GLOBAL group_replication_bootstrap_group=ON")
    try:
        start(source)
    finally:
        source.execute("SET GLOBAL group_replication_bootstrap_group=OFF")
    try:
        source.execute("CREATE DATABASE sqlaero_election")
        source.execute("CREATE TABLE sqlaero_election.marker (id INT PRIMARY KEY)")
        source.execute("INSERT INTO sqlaero_election.marker VALUES (7)")
        start(peer)
        try:
            wait_for_roles(first_id, second_id, 30)
            assert scalar(peer, "SELECT MAX(id) FROM sqlaero_election.marker") == 7
            assert evaluate(source, sqlfunc.group_replication_set_as_primary(second_id, 5))
            wait_for_roles(second_id, first_id, 15)
            assert scalar(source, "SELECT @@GLOBAL.super_read_only") == 1
            assert scalar(peer, "SELECT @@GLOBAL.super_read_only") == 0
            peer.execute("INSERT INTO sqlaero_election.marker VALUES (11)")
            target = scalar(peer, "SELECT @@GLOBAL.gtid_executed")
            assert evaluate(source, sqlfunc.WAIT_FOR_EXECUTED_GTID_SET(target, 8)) == 0
            assert scalar(source, "SELECT MAX(id) FROM sqlaero_election.marker") == 11
        finally:
            peer.execute("STOP GROUP_REPLICATION")
    finally:
        source.execute("STOP GROUP_REPLICATION")


def main() -> None:
    all_instances = json.loads(Path(sys.argv[1]).read_text())["instances"]
    operations: dict[str, Callable[..., None]] = {"components": components, "replica": replica, "group": group}
    action = sys.argv[2]
    for version, port in (("8.4", 15684), ("9.7", 15697)):
        group_uuid = "74dbb619-9ec5-4adb-9132-1bc198ff" + ("0084" if version == "8.4" else "0097")
        instances = {record["role"]: record for record in all_instances if record["version"] == version}
        print(f"MySQL {version} {action}", flush=True)
        if action == "election":
            with start_connection(instances["group-a"]) as first, first.cursor() as source, \
                 start_connection(instances["group-b"]) as second, second.cursor() as peer:
                election(source, peer, port + 300, port + 400)
            continue
        with start_connection(instances["source"]) as master, master.cursor() as source:
            source.execute("SET GLOBAL super_read_only=OFF")
            source.execute("SET GLOBAL read_only=OFF")
            if action == "components":
                operations[action](source, instances["source"])
            elif action == "replica":
                with start_connection(instances["replica"]) as slave, slave.cursor() as replica_cursor:
                    operations[action](source, replica_cursor, instances["source"]["port"], group_uuid)
            else:
                operations[action](source, group_uuid, port)


if __name__ == "__main__":
    main()
