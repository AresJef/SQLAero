"""Configuration and local helpers follow their final public type contracts."""

from datetime import datetime
from os import PathLike
from typing import Literal, assert_type

from sqlaero import Compression, Connection, SSL, TLSCertificate, TLSInfo, connect


def configured(path: PathLike[bytes], connection: Connection) -> None:
    assert_type(Compression(), Compression)
    assert_type(SSL(mode="DISABLED"), SSL)
    tls = SSL(min_tls_version="TLSv1.2", max_tls_version="TLSv1.3", ca_dir=path,
              ca_mode="append", cert_data="certificate PEM", key_data=b"key PEM")
    assert_type(tls.min_tls_version, Literal["TLSv1.2", "TLSv1.3"])
    assert_type(tls.max_tls_version, Literal["TLSv1.2", "TLSv1.3"] | None)
    config = Compression(algorithms=["zstd", "uncompressed"], zstd_compression_level=10)
    assert_type(config.algorithms, tuple[Literal["zstd", "zlib", "uncompressed"], ...])
    assert_type(config.zstd_compression_level, int | None)
    assert_type(connection.compression, Compression | None)
    assert_type(connection.tls_info, TLSInfo | None)
    assert_type(connection.local_infile, bool)
    assert_type(connection.multi_statements, bool)
    assert_type(connection.set_multi_statements(False), None)
    assert_type(connection.create_savepoint("step"), None)
    assert_type(connection.rollback_to_savepoint(name="step"), None)
    assert_type(connection.release_savepoint("step"), None)
    assert_type(connection.show_warnings(), tuple[tuple[str, int, str], ...])
    assert_type(connection.escape([1, 2]), str | tuple[str, ...] | list[str | tuple[str, ...]])
    assert_type(connection.connect_timeout, int | float | None)
    assert_type(connection.statement_cache_size, int)
    assert_type(connection.tcp_keepalive, int | None)
    connection.operation_timeout = 0.000_001
    connection.read_timeout = None
    connection.write_timeout = 0.25
    assert_type(connect(user="check only", server_public_key=path, compression=config,
                        init_sql=("SET @v=1", "SELECT @v"), local_infile=True,
                        multi_statements=False, connect_timeout=0.5, tcp_keepalive=120), Connection)
    assert_type(connect(user="check only", server_public_key=b"SPKI PEM", compression="zstd"), Connection)


def diagnostics(info: TLSInfo, certificate: TLSCertificate) -> None:
    assert_type(info.mode, Literal["REQUIRED", "VERIFY_CA", "VERIFY_IDENTITY"])
    assert_type(info.version, Literal["TLSv1.2", "TLSv1.3"])
    assert_type(info.peer_certificates, tuple[TLSCertificate, ...])
    assert_type(info.session_reused, bool)
    assert_type(certificate.serial_number, int)
    assert_type(certificate.not_after, datetime)
    assert_type(certificate.dns_names, tuple[str, ...])
    assert_type(certificate.to_der(), bytes)
    assert_type(certificate.to_pem(), str)


def reusable(path: PathLike[bytes]) -> None:
    import copy
    from sqlaero import ConnectOptions

    options = ConnectOptions(user="u", password="p", server_public_key=path,
                             compression="zlib", ssl=SSL(), init_sql=["SELECT 1"])
    assert_type(ConnectOptions.from_url("mysql://u@host"), ConnectOptions)
    assert_type(options.replace(password=None, unix_socket=path), ConnectOptions)
    assert_type(options.__replace__(ssl=None), ConnectOptions)
    assert_type(copy.replace(options, port=3307), ConnectOptions)
    assert_type(connect(options), Connection)
    assert_type(connect(user="u"), Connection)
    assert_type(options.user, str)
    assert_type(options.has_password, bool)
    assert_type(options.host, str | None)
    assert_type(options.port, int | None)
    assert_type(options.database, str | None)
    assert_type(options.unix_socket, str | None)
    assert_type(options.ssl, SSL | None)
    assert_type(options.has_server_public_key, bool)
    assert_type(options.compression, Compression | None)
    assert_type(options.charset, str)
    assert_type(options.collation, str)
    assert_type(options.sql_mode, str | None)
    assert_type(options.init_sql, tuple[str, ...])
    assert_type(options.multi_statements, bool)
    assert_type(options.local_infile, bool)
    assert_type(options.autocommit, bool)
    assert_type(options.decode_json, bool)
    assert_type(options.decode_geometry, bool)
    assert_type(options.decode_vector, bool)
    assert_type(options.decode_set, bool)
    assert_type(options.decode_bit, bool)
    assert_type(options.use_decimal, bool)
    assert_type(options.use_timedelta, bool)
    assert_type(options.decode_text_strict, bool)
    assert_type(options.decode_date_strict, bool)
    assert_type(options.connect_timeout, int | float | None)
    assert_type(options.read_timeout, int | float | None)
    assert_type(options.write_timeout, int | float | None)
    assert_type(options.replace(tcp_keepalive=None).tcp_keepalive, int | None)
    assert_type(options.operation_timeout, int | float | None)
    assert_type(options.net_read_timeout, int | None)
    assert_type(options.net_write_timeout, int | None)
    assert_type(options.wait_timeout, int | None)
    assert_type(options.innodb_lock_wait_timeout, int | None)
    assert_type(options.max_allowed_packet, int)
    assert_type(options.max_received_packet, int)
    assert_type(options.result_memory_limit, int)
    assert_type(options.replace(statement_cache_size=0).statement_cache_size, int)
    assert_type(options.total_result_memory_limit, int)
