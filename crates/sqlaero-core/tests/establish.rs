//! Actual native authentication/TLS cases against the isolated MySQL servers.

use sqlaero_core::protocol::auth::AuthPath;
use sqlaero_core::session::connect::{
    Authenticated, ConnectError, ConnectParams, ConnectTls, Establish,
};
use sqlaero_core::transport::channel::ControlStep;
use sqlaero_core::transport::tls::{self, Mode, Version};
pub mod common;
use common::{RestoreSql, fixture_sql, root, tls_dir};
use sqlaero_core::transport::channel::ChannelError;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use zeroize::Zeroizing;

// Preserve verified loopback TLS for command tests without Unix sockets.
fn configuration(
    root: &Path,
    label: &str,
    local: bool,
    mode: Option<Mode>,
    name: &str,
) -> ConnectParams {
    let mode = if local && cfg!(windows) {
        mode.or(Some(Mode::VerifyIdentity))
    } else {
        mode
    };
    common::configuration(root, label, local, mode, name)
}

fn require_mutable_tls(root: &Path) {
    let authorized = std::env::var_os("SQLAERO_TEST_MUTABLE_TLS_ROOT")
        .filter(|path| !path.is_empty())
        .expect("set SQLAERO_TEST_MUTABLE_TLS_ROOT before changing TLS");
    assert_eq!(
        std::fs::canonicalize(authorized).expect("invalid SQLAERO_TEST_MUTABLE_TLS_ROOT"),
        root.canonicalize().unwrap(),
        "SQLAERO_TEST_MUTABLE_TLS_ROOT must match SQLAERO_TEST_MYSQL_ROOT"
    );
}

fn restore_requirements(label: &str) -> RestoreSql {
    let mut restore = String::new();
    for host in ["localhost", "127.0.0.1"] {
        let original = fixture_sql(
            label,
            &format!("SELECT ssl_type FROM mysql.user WHERE user='sqlaero' AND host='{host}'"),
        )
        .unwrap();
        let requirement = match original.lines().next() {
            Some("") => "NONE",
            Some("ANY") => "SSL",
            Some("X509") => "X509",
            _ => panic!("cannot safely restore missing or custom SSL requirements for {host}"),
        };
        restore.push_str(&format!(
            "ALTER USER 'sqlaero'@'{host}' REQUIRE {requirement};"
        ));
    }
    RestoreSql::new(label, restore)
}

fn establish(parameters: ConnectParams) -> Result<Authenticated, ConnectError> {
    let mut job = Establish::new(parameters)?;
    loop {
        match job.advance()? {
            ControlStep::Ready(connection) => return Ok(connection),
            ControlStep::Control => (),
        }
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers and their private fixture files"]
fn real_cold_and_warm_authentication_uses_the_same_native_path() {
    let root = root();
    for label in ["84", "97"] {
        for (local, mode, name) in [
            (true, None, "localhost"),
            (false, None, "127.0.0.1"),
            (false, Some(Mode::VerifyIdentity), "127.0.0.1"),
            (true, Some(Mode::VerifyIdentity), "localhost"),
            (false, Some(Mode::VerifyCa), "deliberately-wrong.example"),
            (false, Some(Mode::Required), "deliberately-wrong.example"),
        ] {
            if local && !cfg!(unix) {
                // Unix-only channel cases have no Windows counterpart. The
                // TCP authentication and all applicable TLS modes still run.
                continue;
            }
            fixture_sql(label, "FLUSH PRIVILEGES;").unwrap();
            let cold = establish(configuration(&root, label, local, mode, name)).unwrap();
            assert_eq!(cold.metadata.auth_path, AuthPath::Full);
            assert_eq!(cold.channel.tls_version().is_some(), mode.is_some());
            let warm = establish(configuration(&root, label, local, mode, name)).unwrap();
            assert_eq!(warm.metadata.auth_path, AuthPath::Fast);
            println!(
                "MySQL {label}: local={local}, mode={mode:?}, cold=Full, warm=Fast, TLS={:?}",
                warm.channel.tls_version()
            );
        }
    }
}

fn assert_trust_failure(params: ConnectParams, wrong_name: bool) {
    let Err(ConnectError::TlsHandshake {
        source: ChannelError::Tls(error),
        ..
    }) = establish(params)
    else {
        panic!("expected a certificate rejection during TLS negotiation");
    };
    // SecTrust returns a platform diagnostic rather than a rustls certificate code.
    if cfg!(target_vendor = "apple") {
        assert!(
            matches!(error,rustls::Error::General(ref message) if !message.is_empty()),
            "{error:?}"
        );
    } else if wrong_name {
        assert!(
            matches!(
                error,
                rustls::Error::InvalidCertificate(
                    rustls::CertificateError::NotValidForNameContext { .. }
                        | rustls::CertificateError::NotValidForName
                )
            ),
            "{error:?}"
        );
    } else {
        assert!(
            matches!(
                error,
                rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer)
            ),
            "{error:?}"
        );
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers and their private fixture files; run this binary with one test thread"]
fn invalid_identity_and_unsafe_full_authentication_fail_without_downgrade() {
    let root = root();
    for label in ["84", "97"] {
        assert_trust_failure(
            configuration(
                &root,
                label,
                false,
                Some(Mode::VerifyIdentity),
                "deliberately-wrong.example",
            ),
            true,
        );
        let mut bad_roots =
            configuration(&root, label, false, Some(Mode::VerifyIdentity), "127.0.0.1");
        bad_roots.tls = Some(ConnectTls {
            minimum: tls::Version::Tls12,
            maximum: None,
            config: tls::client_config(
                Mode::VerifyIdentity,
                Version::Tls12,
                None,
                tls::CaMode::Replace,
                Some(
                    tls::certificates(&std::fs::read(tls_dir().join("client.pem")).unwrap())
                        .unwrap(),
                ),
                None,
            )
            .unwrap()
            .unwrap(),
            name: "127.0.0.1".to_owned().try_into().unwrap(),
        });
        assert_trust_failure(bad_roots, false);
        fixture_sql(label, "FLUSH PRIVILEGES;").unwrap();
        let mut no_key = configuration(&root, label, false, None, "127.0.0.1");
        no_key.server_public_key = None;
        assert!(matches!(
            establish(no_key),
            Err(ConnectError::Auth(
                sqlaero_core::protocol::auth::AuthError::TrustedKeyRequired
            ))
        ));
        let mut wrong_password =
            configuration(&root, label, false, Some(Mode::VerifyIdentity), "127.0.0.1");
        wrong_password.password = Zeroizing::new(b"intentionally-incorrect".to_vec());
        match establish(wrong_password) {
            Err(ConnectError::Auth(sqlaero_core::protocol::auth::AuthError::Server(error))) => {
                assert_eq!(error.error_code(), 1045)
            }
            _ => panic!("expected real MySQL access-denied ERR"),
        }
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers and their private fixture files; run this binary with one test thread"]
fn encrypted_client_key_is_used_when_mysql_requires_x509() {
    let root = root();
    require_mutable_tls(&root);
    let provider = tls::provider();
    let password = std::fs::read(tls_dir().join("key-password")).unwrap();
    let identity = tls::signing_identity(
        tls::certificates(&std::fs::read(tls_dir().join("client.pem")).unwrap()).unwrap(),
        tls::private_key(
            &std::fs::read(tls_dir().join("client-key-encrypted.pem")).unwrap(),
            Some(&password),
        )
        .unwrap(),
        &provider,
    )
    .unwrap();
    for label in ["84", "97"] {
        let missing = configuration(&root, label, false, Some(Mode::VerifyIdentity), "127.0.0.1");
        let mut parameters =
            configuration(&root, label, false, Some(Mode::VerifyIdentity), "127.0.0.1");
        parameters.tls = Some(ConnectTls {
            minimum: tls::Version::Tls12,
            maximum: None,
            config: tls::client_config(
                Mode::VerifyIdentity,
                Version::Tls12,
                None,
                tls::CaMode::Replace,
                Some(tls::certificates(&std::fs::read(tls_dir().join("ca.pem")).unwrap()).unwrap()),
                Some(Arc::clone(&identity)),
            )
            .unwrap()
            .unwrap(),
            name: "127.0.0.1".to_owned().try_into().unwrap(),
        });
        let restore = restore_requirements(label);
        fixture_sql(
            label,
            "ALTER USER 'sqlaero'@'127.0.0.1' REQUIRE X509; \
             ALTER USER 'sqlaero'@'localhost' REQUIRE X509;",
        )
        .unwrap();
        let missing_identity = establish(missing);
        let authenticated = establish(parameters);
        restore.restore();
        authenticated.unwrap();
        match missing_identity {
            Err(ConnectError::Auth(sqlaero_core::protocol::auth::AuthError::Server(error))) => {
                assert_eq!(error.error_code(), 1045)
            }
            _ => panic!("missing client identity must fail authentication"),
        }
    }
}

#[test]
#[ignore = "requires isolated MySQL administration; run this binary with one test thread"]
fn tls12_negotiates_and_tls13_minimum_never_downgrades() {
    let root = root();
    require_mutable_tls(&root);
    for label in ["84", "97"] {
        let compatible =
            configuration(&root, label, false, Some(Mode::VerifyIdentity), "127.0.0.1");
        let mut only13 =
            configuration(&root, label, false, Some(Mode::VerifyIdentity), "127.0.0.1");
        only13.tls = Some(ConnectTls {
            minimum: tls::Version::Tls13,
            maximum: None,
            config: tls::client_config(
                Mode::VerifyIdentity,
                Version::Tls13,
                None,
                tls::CaMode::Replace,
                Some(tls::certificates(&std::fs::read(tls_dir().join("ca.pem")).unwrap()).unwrap()),
                None,
            )
            .unwrap()
            .unwrap(),
            name: "127.0.0.1".to_owned().try_into().unwrap(),
        });
        let original = fixture_sql(label, "SELECT @@GLOBAL.tls_version").unwrap();
        let original = original.trim();
        assert!(
            original
                .split(',')
                .all(|v| matches!(v, "TLSv1.2" | "TLSv1.3"))
        );
        let restore = RestoreSql::new(
            label,
            format!("SET GLOBAL tls_version='{original}'; ALTER INSTANCE RELOAD TLS;"),
        );
        fixture_sql(
            label,
            "SET GLOBAL tls_version='TLSv1.2'; ALTER INSTANCE RELOAD TLS;",
        )
        .unwrap();
        let compatible = establish(compatible);
        let rejected = establish(only13);
        restore.restore();
        assert_eq!(
            compatible.unwrap().channel.tls_version(),
            Some(rustls::ProtocolVersion::TLSv1_2)
        );
        assert!(matches!(
            rejected,
            Err(ConnectError::TlsHandshake {
                minimum: Version::Tls13,
                source: ChannelError::Tls(rustls::Error::AlertReceived(
                    rustls::AlertDescription::ProtocolVersion
                )),
                ..
            })
        ));
    }
}

fn query(
    connection: &mut Authenticated,
    sql: &str,
) -> Result<sqlaero_core::result::text::Response, sqlaero_core::session::query::QueryError> {
    query_with_memory(
        connection,
        sql,
        sqlaero_core::memory::Pool::new(usize::MAX),
        16 * 1024 * 1024,
        false,
    )
}

fn query_with_memory(
    connection: &mut Authenticated,
    sql: &str,
    pool: Arc<sqlaero_core::memory::Pool>,
    limit: usize,
    discard: bool,
) -> Result<sqlaero_core::result::text::Response, sqlaero_core::session::query::QueryError> {
    use sqlaero_core::session::query::Query;
    let mut request = Vec::with_capacity(sql.len() + 1);
    request.push(3);
    request.extend_from_slice(sql.as_bytes());
    let mut query = Query::with_pool(
        request,
        connection.capabilities,
        connection.max_send,
        connection.max_receive,
        limit,
        pool,
        discard,
    )?;
    let mut budget = sqlaero_core::transport::deadline::IoBudget::new(
        sqlaero_core::transport::deadline::TimeoutKind::Operation,
        Some(Duration::from_secs(5)),
        None,
        None,
    );
    loop {
        match query.advance(&mut connection.channel, &mut budget)? {
            ControlStep::Ready(response) => return Ok(response),
            ControlStep::Control => (),
        }
    }
}

#[test]
#[ignore = "requires the project's two isolated MySQL fixtures"]
fn native_call_preserves_all_sets_and_the_terminal_ok_on_the_same_channel() {
    use sqlaero_core::result::text::Response;
    use sqlaero_core::session::query::Query;
    use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};

    let root = root();
    for label in ["84", "97"] {
        let name = common::unique_name("sqlaero_parallel_sets");
        let cleanup = RestoreSql::procedure(label, &name);
        fixture_sql(
            label,
            &format!("DELIMITER $$\nCREATE PROCEDURE sqlaero_test.{name}() \
                      BEGIN SELECT 42 AS `first_number`; SELECT 'second' AS `label`; END$$\nDELIMITER ;\n"),
        ).unwrap();
        let mut connection =
            establish(configuration(&root, label, true, None, "localhost")).unwrap();
        let mut job = Query::new(
            format!("\x03CALL sqlaero_test.{name}()").into_bytes(),
            connection.capabilities,
            connection.max_send,
            connection.max_receive,
            1024 * 1024,
        )
        .unwrap();
        let mut budget = IoBudget::new(
            TimeoutKind::Operation,
            Some(Duration::from_secs(5)),
            None,
            None,
        );
        let mut sets = Vec::new();
        loop {
            match job.advance(&mut connection.channel, &mut budget).unwrap() {
                ControlStep::Ready(response) => {
                    sets.push(response);
                    if job.is_finished() {
                        break;
                    }
                }
                ControlStep::Control => (),
            }
        }
        assert_eq!(
            sets.len(),
            3,
            "two SELECT sets and the independent CALL terminal OK"
        );
        let Response::Rows(first) = &sets[0] else {
            panic!("first SELECT metadata and rows")
        };
        assert_eq!(first.row_count, 1);
        assert_eq!(
            first.row(0).unwrap().raw(0).unwrap().unwrap(),
            Some(b"42".as_slice())
        );
        let Response::Rows(second) = &sets[1] else {
            panic!("second SELECT metadata and rows")
        };
        assert_eq!(
            second.row(0).unwrap().raw(0).unwrap().unwrap(),
            Some(b"second".as_slice())
        );
        assert!(matches!(sets[2], Response::Command(_)));
        let Response::Rows(next) = query(&mut connection, "SELECT 99").unwrap() else {
            panic!("next command")
        };
        assert_eq!(
            next.row(0).unwrap().raw(0).unwrap().unwrap(),
            Some(b"99".as_slice())
        );
        assert_eq!(
            first.row(0).unwrap().raw(0).unwrap().unwrap(),
            Some(b"42".as_slice()),
            "new requests do not mutate old native owners"
        );
        cleanup.restore();
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers; run this binary with one test thread"]
fn pooled_results_release_rows_without_invalidating_metadata_and_discard_boundedly() {
    use sqlaero_core::memory::Pool;
    use sqlaero_core::result::text::{Label, Response};
    let root = root();
    for label in ["84", "97"] {
        let pool = Pool::new(24_000);
        let mut connection =
            establish(configuration(&root, label, true, None, "localhost")).unwrap();
        let Response::Rows(first) = query_with_memory(
            &mut connection,
            "SELECT REPEAT('x',8192) AS payload",
            Arc::clone(&pool),
            1_000_000,
            false,
        )
        .unwrap() else {
            panic!("expected first buffered rows")
        };
        let owned = pool.used();
        let metadata = Arc::clone(&first.columns);
        let failure = query_with_memory(
            &mut connection,
            // The second complete frame alone must exceed the remaining pool,
            // even when its payload can transfer directly to result ownership.
            "SELECT REPEAT('y',16384) AS payload",
            Arc::clone(&pool),
            1_000_000,
            false,
        );
        assert!(failure.is_err());
        assert!(
            failure
                .err()
                .unwrap()
                .to_string()
                .contains("total result memory")
        );
        assert_eq!(pool.used(), owned);
        drop(connection); // The incomplete failed response retires this wire.
        assert_eq!(
            first
                .row(0)
                .unwrap()
                .raw(0)
                .unwrap()
                .unwrap()
                .unwrap()
                .len(),
            8192
        );
        drop(first);
        assert!(pool.used() < owned);
        assert_eq!(metadata.label(0, Label::Name), Some(b"payload".as_slice()));
        drop(metadata);
        assert_eq!(pool.used(), 0);

        let mut connection =
            establish(configuration(&root, label, true, None, "localhost")).unwrap();
        let counted = query_with_memory(&mut connection,
            "WITH RECURSIVE n AS (SELECT 1 AS i UNION ALL SELECT i+1 FROM n WHERE i<300) SELECT REPEAT('x',4096) FROM n",
            Arc::clone(&pool), 24_000, true).unwrap();
        let Response::Counted { rows, .. } = counted else {
            panic!("expected intermediate count")
        };
        assert_eq!(rows, 300);
        drop(counted);
        assert_eq!(pool.used(), 0);
        assert!(query(&mut connection, "SELECT 7").is_ok());
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers; run this binary with one test thread"]
fn json_results_expose_actual_metadata_and_transmitted_encoding() {
    use sqlaero_core::result::text::Response;
    let root = root();
    for label in ["84", "97"] {
        let mut connection =
            establish(configuration(&root, label, true, None, "localhost")).unwrap();
        for (charset, collation, expected) in [
            (
                "utf8mb4",
                255,
                b"{\"x\": \"\xc3\xa9\xd0\xaf\xe4\xb8\xad\"}".as_slice(),
            ),
            ("latin1", 8, b"{\"x\": \"\xe9??\"}"),
            ("cp1251", 51, b"{\"x\": \"?\xdf?\"}"),
            ("gb18030", 248, b"{\"x\": \"\xa8\xa6\xa7\xc1\xd6\xd0\"}"),
        ] {
            query(&mut connection, &format!("SET NAMES {charset}")).unwrap();
            let Response::Rows(rows) = query(
                &mut connection,
                "SELECT JSON_OBJECT('x',CONVERT(X'C3A9D0AFE4B8AD' USING utf8mb4)) AS payload",
            )
            .unwrap() else {
                panic!("expected JSON rows")
            };
            let data = rows.row(0).unwrap().raw(0).unwrap().unwrap().unwrap();
            assert_eq!(rows.columns[0].type_code, 245, "{label}/{charset}");
            assert_eq!(rows.columns[0].collation_id, collation, "{label}/{charset}");
            assert_eq!(data, expected, "{label}/{charset}");
        }
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers; run this binary with one test thread"]
fn native_queries_keep_empty_null_unicode_large_rows_and_recover_after_server_err() {
    use sqlaero_core::result::text::{Response, ResultError};
    use sqlaero_core::session::query::QueryError;
    let root = root();
    for label in ["84", "97"] {
        for mode in [None, Some(Mode::VerifyIdentity)] {
            let mut connection = establish(configuration(
                &root,
                label,
                mode.is_none(),
                mode,
                "127.0.0.1",
            ))
            .unwrap();
            let response = query(
                &mut connection,
                "SELECT 1 AS number, '' AS empty_text, NULL AS missing, '中' AS unicode_text",
            )
            .unwrap();
            let Response::Rows(rows) = response else {
                panic!("expected rows")
            };
            assert_eq!(rows.row_count, 1);
            assert_eq!(rows.columns.len(), 4);
            let row = rows.row(0).unwrap();
            assert_eq!(row[0].get(row.bytes).unwrap(), Some(b"1".as_slice()));
            assert_eq!(row[1].get(row.bytes).unwrap(), Some(b"".as_slice()));
            assert_eq!(row[2].get(row.bytes).unwrap(), None);
            assert_eq!(row[3].get(row.bytes).unwrap(), Some("中".as_bytes()));
            let Response::Rows(large) =
                query(&mut connection, "SELECT REPEAT('x',1048576)").unwrap()
            else {
                panic!("expected rows")
            };
            assert_eq!(
                large
                    .row(0)
                    .unwrap()
                    .raw(0)
                    .unwrap()
                    .unwrap()
                    .unwrap()
                    .len(),
                1048576
            );
            match query(&mut connection, "SELECT FROM") {
                Err(QueryError::Result(ResultError::Server(error))) => {
                    assert_eq!(error.error_code(), 1064)
                }
                _ => panic!("expected a complete syntax ERR"),
            }
            let Response::Rows(after) = query(&mut connection, "SELECT 2").unwrap() else {
                panic!("expected rows")
            };
            assert_eq!(
                after.row(0).unwrap().raw(0).unwrap().unwrap(),
                Some(b"2".as_slice())
            );
        }
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers; run this binary with one test thread"]
fn initialization_confirms_utc_encoding_timeouts_and_server_limit() {
    use sqlaero_core::charset;
    use sqlaero_core::session::initialize::{Initialize, Options, ServerTimeout};
    use std::num::NonZeroU128;
    let root = root();
    for label in ["84", "97"] {
        for charset in ["utf8mb4", "latin1", "big5", "sjis", "swe7", "binary"] {
            let parameters = configuration(&root, label, true, None, "localhost");
            let options = Options {
                encoding: charset::resolve(Some(charset), None).unwrap(),
                autocommit: false,
                sql_mode: Some("NO_BACKSLASH_ESCAPES".to_owned()),
                server_timeouts: [11, 12, 13, 14]
                    .map(|seconds| Some(ServerTimeout::new(NonZeroU128::new(seconds).unwrap()))),
                result_memory_limit: 16 * 1024 * 1024,
            };
            let mut initialize = Initialize::new(Establish::new(parameters).unwrap(), options);
            let ready = loop {
                match initialize.advance().unwrap() {
                    ControlStep::Ready(ready) => break ready,
                    ControlStep::Control => (),
                }
            };
            assert_eq!(ready.confirmed.time_zone, "+00:00");
            assert_eq!(ready.confirmed.encoding.charset.name, charset);
            assert_eq!(ready.confirmed.server_timeouts, [11, 12, 13, 14]);
            assert_eq!(ready.confirmed.database.as_deref(), Some("sqlaero_test"));
            assert_eq!(ready.confirmed.server_packet_limit, 64 * 1024 * 1024);
            assert!(ready.confirmed.status.contains(
                mysql_common::constants::StatusFlags::SERVER_STATUS_NO_BACKSLASH_ESCAPES
            ));
            println!(
                "MySQL {label}: confirmed UTC, {charset}, timeouts, database and server limit"
            );
        }
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers; run this binary with one test thread"]
fn command_ownership_and_close_preserve_confirmed_local_facts() {
    use sqlaero_core::charset;
    use sqlaero_core::session::initialize::{Initialize, Options};
    use sqlaero_core::session::query::Query;
    use sqlaero_core::session::shared::{AccessError, Close, Connection};
    use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};
    let root = root();
    for label in ["84", "97"] {
        for tls in [false, true] {
            let parameters = configuration(
                &root,
                label,
                !tls,
                tls.then_some(Mode::VerifyIdentity),
                "127.0.0.1",
            );
            let mut initialize = Initialize::new(
                Establish::new(parameters).unwrap(),
                Options {
                    encoding: charset::resolve(None, None).unwrap(),
                    autocommit: true,
                    sql_mode: None,
                    server_timeouts: [None, None, None, None],
                    result_memory_limit: 16 * 1024 * 1024,
                },
            );
            let ready = loop {
                if let ControlStep::Ready(ready) = initialize.advance().unwrap() {
                    break ready;
                }
            };
            let connection = Connection::new(ready);
            let mut lease = connection.try_command().unwrap();
            assert!(matches!(connection.try_command(), Err(AccessError::Busy)));
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        assert!(matches!(connection.try_command(), Err(AccessError::Busy)));
                        assert_eq!(
                            connection.facts.lock().unwrap().time_zone.as_deref(),
                            Some("+00:00")
                        );
                    })
                    .join()
                    .unwrap();
            });
            let session = lease.session().unwrap();
            let mut query = Query::new(
                b"\x03SELECT 42".to_vec(),
                session.capabilities,
                session.max_send,
                session.max_receive,
                1024 * 1024,
            )
            .unwrap();
            let mut budget = IoBudget::new(
                TimeoutKind::Operation,
                Some(Duration::from_secs(2)),
                None,
                Some(Duration::from_secs(1)),
            );
            loop {
                if let ControlStep::Ready(_) =
                    query.advance(&mut session.channel, &mut budget).unwrap()
                {
                    break;
                }
            }
            drop(lease);
            let mut close = Close::new(connection.try_command().unwrap()).unwrap();
            assert!(connection.is_closed());
            loop {
                if let ControlStep::Ready(()) = close.advance(&mut budget).unwrap() {
                    break;
                }
            }
            drop(close);
            assert!(matches!(connection.try_command(), Err(AccessError::Closed)));
            assert_eq!(
                connection
                    .facts
                    .lock()
                    .unwrap()
                    .database
                    .as_ref()
                    .and_then(|value| value.as_deref()),
                Some(b"sqlaero_test".as_slice())
            );
            println!(
                "MySQL {label}: TLS={tls}, immediate busy, native query and explicit close passed"
            );
        }
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers; run this binary with one test thread"]
fn native_numeric_literals_keep_mysql_approximate_and_exact_categories() {
    use mysql_common::constants::ColumnType;
    use sqlaero_core::bind::scalar;
    use sqlaero_core::result::text::Response;
    let root = root();
    for label in ["84", "97"] {
        let mut connection =
            establish(configuration(&root, label, true, None, "localhost")).unwrap();
        for value in [0.1, -0.0, f64::from_bits(1), f64::MAX] {
            let mut sql = b"SELECT ".to_vec();
            scalar::float(&mut sql, value, 1024).unwrap();
            let Response::Rows(rows) =
                query(&mut connection, std::str::from_utf8(&sql).unwrap()).unwrap()
            else {
                panic!("expected scalar row")
            };
            assert_eq!(
                rows.columns[0].type_code,
                ColumnType::MYSQL_TYPE_DOUBLE as u8
            );
            let bytes = rows.row(0).unwrap().raw(0).unwrap().unwrap().unwrap();
            let actual: f64 = std::str::from_utf8(bytes).unwrap().parse().unwrap();
            // MySQL may normalize the sign of zero, which the input writer
            // still preserves. Every nonzero binary64 value remains exact.
            assert_eq!(actual, value);
            println!(
                "MySQL {label}: approximate literal {:?}, received {:?}",
                std::str::from_utf8(&sql[7..]).unwrap(),
                std::str::from_utf8(bytes).unwrap()
            );
        }
        let mut sql = b"SELECT ".to_vec();
        scalar::decimal(
            &mut sql,
            false,
            sqlaero_transcode::decimal::Digits::Values(&[1, 2, 3, 4, 5, 6, 0, 0]),
            -4,
            1024,
        )
        .unwrap();
        let Response::Rows(rows) =
            query(&mut connection, std::str::from_utf8(&sql).unwrap()).unwrap()
        else {
            panic!("expected exact decimal")
        };
        assert_eq!(
            rows.columns[0].type_code,
            ColumnType::MYSQL_TYPE_NEWDECIMAL as u8
        );
        assert_eq!(
            rows.row(0).unwrap().raw(0).unwrap().unwrap(),
            Some(b"1234.5600".as_slice())
        );
        assert_eq!(rows.columns[0].decimals, 4);
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers; run this binary with one test thread"]
fn all_client_charsets_quote_complete_values_in_both_real_sql_modes() {
    use sqlaero_core::bind::writer;
    use sqlaero_core::charset::{
        self,
        codec::{Codec, CodecError},
    };
    use sqlaero_core::result::text::Response;
    use sqlaero_core::session::initialize::{Initialize, Options};
    use sqlaero_core::session::query::Query;
    let root = root();

    for label in ["84", "97"] {
        for name in CLIENT_CHARSETS {
            for no_backslash in [false, true] {
                let encoding = charset::resolve(Some(name), None).unwrap();
                let codec = Codec::new(encoding.charset);
                let mut initialize = Initialize::new(
                    Establish::new(configuration(&root, label, true, None, "localhost")).unwrap(),
                    Options {
                        encoding,
                        autocommit: true,
                        sql_mode: Some(
                            if no_backslash {
                                "NO_BACKSLASH_ESCAPES"
                            } else {
                                ""
                            }
                            .to_owned(),
                        ),
                        server_timeouts: [None, None, None, None],
                        result_memory_limit: 1024 * 1024,
                    },
                );
                let mut ready = loop {
                    if let ControlStep::Ready(ready) = initialize.advance().unwrap() {
                        break ready;
                    }
                };
                let mut source = String::from("A'\"\0\n\r\x1a%_");
                for point in [
                    '\\', 'Ö', 'é', 'ß', 'α', 'ש', 'ქ', '中', 'ソ', 'ｱ', '한', '😀', '\u{E7C7}',
                    '\u{FFFD}',
                ] {
                    match codec.encode(&point.to_string(), &mut Vec::new(), 1024) {
                        Ok(()) => source.push(point),
                        Err(CodecError::Encode { .. }) => (),
                        Err(error) => panic!("unexpected route failure {name}: {error}"),
                    }
                }
                let mut request = if name == "binary" {
                    b"\x03SELECT HEX(".to_vec()
                } else {
                    b"\x03SELECT HEX(CONVERT(".to_vec()
                };
                codec
                    .literal(&source, &mut request, no_backslash, 1024 * 1024)
                    .unwrap();
                // This independent server conversion returns a fixed ASCII
                // observation even for a non-ASCII-compatible client charset.
                writer::append(
                    &mut request,
                    if name == "binary" {
                        b"),"
                    } else {
                        b" USING utf8mb4)),"
                    },
                    1024 * 1024,
                )
                .unwrap();
                writer::binary(&mut request, b"12", 1024 * 1024).unwrap();
                writer::append(&mut request, b"+0,HEX(", 1024 * 1024).unwrap();
                writer::binary(&mut request, b"\0\xff'\\", 1024 * 1024).unwrap();
                writer::append(&mut request, b")", 1024 * 1024).unwrap();
                let connection = &mut ready.transport;
                let mut query = Query::new(
                    request,
                    connection.capabilities,
                    connection.max_send,
                    connection.max_receive,
                    1024 * 1024,
                )
                .unwrap();
                let response = loop {
                    if let ControlStep::Ready(response) = query
                        .advance(&mut connection.channel, &mut connection.budget)
                        .unwrap()
                    {
                        break response;
                    }
                };
                let Response::Rows(rows) = response else {
                    panic!("expected literal observation")
                };
                let row = rows.row(0).unwrap();
                // The binary pseudo charset has byte-valued semantics, not
                // Unicode transcoding. Assert its actual bytes directly.
                let expected_bytes = if name == "binary" {
                    source
                        .chars()
                        .map(|point| u32::from(point) as u8)
                        .collect::<Vec<_>>()
                } else {
                    source.as_bytes().to_vec()
                };
                let expected = expected_bytes
                    .iter()
                    .map(|byte| format!("{byte:02X}"))
                    .collect::<String>();
                assert_eq!(
                    row[0].get(row.bytes).unwrap(),
                    Some(expected.as_bytes()),
                    "{label}/{name}/NBE={no_backslash}"
                );
                assert_eq!(row[1].get(row.bytes).unwrap(), Some(b"12".as_slice()));
                assert_eq!(row[2].get(row.bytes).unwrap(), Some(b"00FF275C".as_slice()));
            }
        }
        println!("MySQL {label}: all 36 client charsets, two SQL modes and binary CAST passed");
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers; run this binary with one test thread"]
fn native_template_and_value_writers_keep_sql_data_separate_on_the_server() {
    use sqlaero_core::{
        bind::{scalar, template::Template},
        charset::{self, codec::Codec},
        result::text::Response,
        session::{
            initialize::{Initialize, Options},
            query::Query,
        },
    };
    let root = root();
    for label in ["84", "97"] {
        for name in ["utf8mb4", "sjis", "gbk", "swe7"] {
            for no_backslash in [false, true] {
                let encoding = charset::resolve(Some(name), None).unwrap();
                let codec = Codec::new(encoding.charset);
                let mut job = Initialize::new(
                    Establish::new(configuration(&root, label, true, None, "localhost")).unwrap(),
                    Options {
                        encoding,
                        autocommit: true,
                        sql_mode: Some(
                            if no_backslash {
                                "NO_BACKSLASH_ESCAPES"
                            } else {
                                ""
                            }
                            .to_owned(),
                        ),
                        server_timeouts: [None, None, None, None],
                        result_memory_limit: 1024 * 1024,
                    },
                );
                let mut ready = loop {
                    if let ControlStep::Ready(ready) = job.advance().unwrap() {
                        break ready;
                    }
                };
                let source = "SELECT %s,'%s',10 %% %s";
                let mut encoded = Vec::new();
                codec.encode(source, &mut encoded, 1024).unwrap();
                let template = Template::compile(encoded, codec, no_backslash, false).unwrap();
                assert_eq!(template.slots(), 2);
                let data = match name {
                    "sjis" => "ソ' OR 1=1 -- %s",
                    "swe7" => "Ö' OR 1=1 -- %s",
                    _ => "' OR 1=1 -- %s\\",
                };
                let mut request = vec![3];
                let mut position = 0;
                assert!(
                    template
                        .append_until_slot(&mut position, &mut request, 1024)
                        .unwrap()
                        .is_some()
                );
                codec
                    .literal(data, &mut request, no_backslash, 1024)
                    .unwrap();
                assert!(
                    template
                        .append_until_slot(&mut position, &mut request, 1024)
                        .unwrap()
                        .is_some()
                );
                scalar::integer(&mut request, 3u8, 1024).unwrap();
                assert!(
                    template
                        .append_until_slot(&mut position, &mut request, 1024)
                        .unwrap()
                        .is_none()
                );
                let connection = &mut ready.transport;
                let mut query = Query::new(
                    request,
                    connection.capabilities,
                    connection.max_send,
                    connection.max_receive,
                    1024 * 1024,
                )
                .unwrap();
                let response = loop {
                    if let ControlStep::Ready(response) = query
                        .advance(&mut connection.channel, &mut connection.budget)
                        .unwrap()
                    {
                        break response;
                    }
                };
                let Response::Rows(rows) = response else {
                    panic!("expected rows")
                };
                let row = rows.row(0).unwrap();
                assert_eq!(
                    codec
                        .decode(row[0].get(row.bytes).unwrap().unwrap())
                        .unwrap(),
                    data
                );
                assert_eq!(row[1].get(row.bytes).unwrap(), Some(b"%s".as_slice()));
                assert_eq!(row[2].get(row.bytes).unwrap(), Some(b"1".as_slice()));
            }
        }
        println!(
            "MySQL {label}: protected positions, modulo percent and injection-shaped values remained data"
        );
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers; run this binary with one test thread"]
fn dash_comment_space_classification_matches_mysql_for_supported_encodings() {
    use sqlaero_core::{
        charset::{self, codec::Codec},
        result::text::{Response, ResultError},
        session::query::{Query, QueryError},
        transport::deadline::{IoBudget, TimeoutKind},
    };
    let root = root();
    let mut mismatches = Vec::new();
    let mut all = Vec::new();
    for label in ["84", "97"] {
        let mut connection =
            establish(configuration(&root, label, true, None, "localhost")).unwrap();
        let mut observations = Vec::new();
        for name in CLIENT_CHARSETS {
            query(&mut connection, &format!("SET NAMES {name}")).unwrap();
            let codec = Codec::new(charset::resolve(Some(name), None).unwrap().charset);
            for byte in 0u8..=255 {
                // LF and CR line behavior is checked separately from the byte class:
                // LF terminates the comment immediately; CR does not.
                if matches!(byte, b'\n' | b'\r') {
                    continue;
                }
                let mut request = b"\x03SELECT 7--".to_vec();
                request.push(byte);
                request.extend_from_slice(b" %s");
                let mut job = Query::new(
                    request,
                    connection.capabilities,
                    connection.max_send,
                    connection.max_receive,
                    1024 * 1024,
                )
                .unwrap();
                let mut budget = IoBudget::new(
                    TimeoutKind::Operation,
                    Some(Duration::from_secs(2)),
                    None,
                    None,
                );
                let response = loop {
                    match job.advance(&mut connection.channel, &mut budget) {
                        Ok(ControlStep::Ready(value)) => break Ok(value),
                        Ok(_) => (),
                        Err(error) => break Err(error),
                    }
                };
                let comment = match response {
                    Ok(Response::Rows(rows)) => {
                        assert_eq!(
                            rows.row(0).unwrap().raw(0).unwrap().unwrap(),
                            Some(b"7".as_slice())
                        );
                        true
                    }
                    Err(QueryError::Result(ResultError::Server(_))) => false,
                    _ => panic!("unexpected comment-classification response"),
                };
                observations.push((name, byte, comment));
                if codec.comment_space(byte) != comment {
                    mismatches.push(format!("{label}/{name}/0x{byte:02X}"));
                }
            }
        }
        assert_eq!(observations.len(), 9144);
        for ending in ['\n', '\r'] {
            let sql = format!("SELECT 7--{ending}%s");
            let active = match query(&mut connection, &sql) {
                Ok(Response::Rows(_)) => 0,
                Err(QueryError::Result(ResultError::Server(_))) => 1,
                _ => panic!("unexpected line-ending response"),
            };
            let codec = Codec::new(charset::resolve(Some("ujis"), None).unwrap().charset);
            let template = sqlaero_core::bind::template::Template::compile(
                sql.into_bytes(),
                codec,
                false,
                false,
            )
            .unwrap();
            assert_eq!(
                template.slots(),
                active,
                "MySQL {label} line ending U+{:04X}",
                u32::from(ending)
            );
        }
        all.push(observations);
    }
    assert_eq!(
        all[0], all[1],
        "server byte classes must agree before generating static masks"
    );
    assert!(
        mismatches.is_empty(),
        "comment byte-class differences: {}",
        mismatches.join(", ")
    );
}

const CLIENT_CHARSETS: [&str; 36] = [
    "utf8mb4", "ascii", "binary", "armscii8", "cp1250", "cp1251", "cp1256", "cp1257", "cp850",
    "cp852", "cp866", "dec8", "geostd8", "greek", "hebrew", "hp8", "keybcs2", "koi8r", "koi8u",
    "latin1", "latin2", "latin5", "latin7", "macce", "macroman", "swe7", "tis620", "big5", "cp932",
    "eucjpms", "euckr", "gb18030", "gb2312", "gbk", "sjis", "ujis",
];

#[test]
#[ignore = "requires both isolated MySQL servers; run this binary with one test thread"]
fn tracked_session_roles_change_independently_after_actual_confirmations() {
    use sqlaero_core::{
        charset,
        session::{
            initialize::{Initialize, Options},
            query::Query,
            shared::Connection,
        },
        transport::deadline::{IoBudget, TimeoutKind},
    };
    let root = root();
    for label in ["84", "97"] {
        let mut initialize = Initialize::new(
            Establish::new(configuration(&root, label, true, None, "localhost")).unwrap(),
            Options {
                encoding: charset::resolve(None, None).unwrap(),
                autocommit: true,
                sql_mode: None,
                server_timeouts: [None, None, None, None],
                result_memory_limit: 16 * 1024 * 1024,
            },
        );
        let ready = loop {
            match initialize.advance().unwrap() {
                ControlStep::Ready(ready) => break ready,
                ControlStep::Control => (),
            }
        };
        let connection = Connection::new(ready);
        let mut lease = connection.try_command().unwrap();
        for (sql, expected) in [
            ("SET SESSION character_set_results=latin1", 0),
            (
                "SET SESSION time_zone='+08:00',sql_mode='ANSI_QUOTES,NO_BACKSLASH_ESCAPES'",
                1,
            ),
            (
                "SET SESSION net_read_timeout=17,net_write_timeout=18,wait_timeout=19,innodb_lock_wait_timeout=20",
                2,
            ),
            ("SET NAMES cp1251", 3),
            ("SET SESSION character_set_results=NULL", 4),
            ("SET SESSION time_zone='+00:00',autocommit=0", 5),
            ("START TRANSACTION", 6),
            ("COMMIT AND NO CHAIN NO RELEASE", 7),
        ] {
            let session = lease.session().unwrap();
            let mut request = vec![3];
            request.extend_from_slice(sql.as_bytes());
            let mut job = Query::new(
                request,
                session.capabilities,
                session.max_send,
                session.max_receive,
                1024 * 1024,
            )
            .unwrap();
            let mut budget = IoBudget::new(
                TimeoutKind::Operation,
                Some(Duration::from_secs(2)),
                None,
                None,
            );
            let response = loop {
                match job.advance(&mut session.channel, &mut budget).unwrap() {
                    ControlStep::Ready(response) => break response,
                    ControlStep::Control => (),
                }
            };
            let mut facts = connection.facts.lock().unwrap();
            for entry in response.completion().session_state_info().unwrap() {
                println!(
                    "MySQL {label}: {sql}; tracking {:?}: {:?}",
                    entry.data_type(),
                    entry.data_ref()
                );
            }
            facts.apply(response.completion()).unwrap();
            let status = facts.status.unwrap();
            use mysql_common::constants::StatusFlags as S;
            match expected {
                0 => {
                    assert_eq!(facts.client_charset.as_deref(), Some("utf8mb4"));
                    assert_eq!(
                        facts.results_charset.as_ref().unwrap().as_deref(),
                        Some("latin1")
                    );
                    assert_eq!(facts.metadata_codec().unwrap().name(), "latin1");
                }
                1 => {
                    assert!(!facts.utc_confirmed());
                    assert!(facts.sql_mode.as_ref().unwrap().contains("ANSI_QUOTES"));
                    assert!(status.contains(S::SERVER_STATUS_NO_BACKSLASH_ESCAPES));
                }
                2 => assert_eq!(
                    facts.server_timeouts,
                    [Some(17), Some(18), Some(19), Some(20)]
                ),
                3 => {
                    assert_eq!(facts.client_charset.as_deref(), Some("cp1251"));
                    assert_eq!(facts.client_codec().unwrap().name(), "cp1251");
                    assert_eq!(facts.connection_charset.as_deref(), Some("cp1251"));
                    assert_eq!(facts.metadata_codec().unwrap().name(), "cp1251");
                }
                4 => {
                    assert_eq!(facts.results_charset, Some(None));
                    assert_eq!(facts.metadata_codec().unwrap().name(), "utf8mb3");
                    assert_eq!(facts.client_codec().unwrap().name(), "cp1251");
                }
                5 => {
                    assert!(facts.utc_confirmed());
                    assert!(!status.contains(S::SERVER_STATUS_AUTOCOMMIT));
                }
                6 => assert!(status.contains(S::SERVER_STATUS_IN_TRANS)),
                7 => assert!(!status.contains(S::SERVER_STATUS_IN_TRANS)),
                _ => unreachable!(),
            }
        }
        println!(
            "MySQL {label}: independent tracked roles, modes, UTC, server timeouts, transaction status passed"
        );
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers; run this binary with one test thread"]
fn actual_error_text_bytes_under_results_encodings_are_preserved() {
    use sqlaero_core::{result::text::ResultError, session::query::QueryError};
    let root = root();
    for label in ["84", "97"] {
        let mut connection =
            establish(configuration(&root, label, true, None, "localhost")).unwrap();
        let utf8 = "Unknown column 'é' in 'field list'".as_bytes();
        // The wire ERR message ends at the first NUL of a wide encoding.
        for (encoding, expected) in [
            ("utf8mb4", utf8),
            ("latin1", b"Unknown column '\xe9' in 'field list'"),
            ("utf16", b""),
            ("utf16le", b"U"),
            ("ucs2", b""),
            ("utf32", b""),
            ("binary", utf8),
            ("NULL", utf8),
        ] {
            query(
                &mut connection,
                &format!("SET character_set_results={encoding}"),
            )
            .unwrap();
            match query(&mut connection, "SELECT `é`") {
                Err(QueryError::Result(ResultError::Server(error))) => {
                    assert_eq!(error.message_ref(), expected, "{label}/{encoding}");
                    assert_eq!(error.error_code(), 1054);
                }
                _ => panic!("expected the actual missing-column ERR"),
            }
        }
    }
}

#[test]
#[ignore = "requires both isolated MySQL servers"]
fn pooled_reset_replays_settings_database_and_tracking_on_the_same_wire() {
    use sqlaero_core::session::initialize::{Options, PoolCommand, SessionSetup};
    use sqlaero_core::session::shared::Connection;
    use sqlaero_core::session::state::ReturnPlan;
    use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};
    let root = root();
    for label in ["84", "97"] {
        let options = || Options {
            encoding: sqlaero_core::charset::resolve(Some("utf8mb4"), None).unwrap(),
            autocommit: true,
            sql_mode: Some("ANSI_QUOTES".into()),
            server_timeouts: [None, None, None, None],
            result_memory_limit: 1 << 20,
        };
        let mut setup = SessionSetup::new(
            Establish::new(configuration(&root, label, true, None, "localhost")).unwrap(),
            options(),
        );
        let mut id = None;
        for pass in 0..2 {
            let mut ready = loop {
                if let ControlStep::Ready(ready) = setup.advance().unwrap() {
                    break ready;
                }
            };
            assert_eq!(
                *id.get_or_insert(ready.transport.metadata.connection_id),
                ready.transport.metadata.connection_id
            );
            assert_eq!(ready.confirmed.database.as_deref(), Some("sqlaero_test"));
            assert_eq!(ready.confirmed.sql_mode, "ANSI_QUOTES");
            if pass == 1 {
                let sqlaero_core::result::text::Response::Rows(rows) =
                    query(&mut ready.transport, "SELECT @pool_dirty").unwrap()
                else {
                    panic!()
                };
                assert_eq!(rows.row(0).unwrap().raw(0).unwrap().unwrap(), None);
            }
            let (connection, mut budget) = Connection::with_retained_budget(ready, 1 << 20);
            let mut physical = connection
                .try_close_command()
                .unwrap()
                .take_physical()
                .unwrap()
                .unwrap()
                .value;
            for mut command in [
                PoolCommand::delivery(physical.wire(), 1 << 20).unwrap(),
                PoolCommand::ping(physical.wire(), 1 << 20).unwrap(),
            ] {
                while matches!(
                    command.advance(&mut physical, &mut budget).unwrap(),
                    ControlStep::Control
                ) {}
            }
            assert_eq!(
                physical.facts.return_plan(false, false, true, true),
                ReturnPlan::ReuseClean
            );
            if pass == 1 {
                break;
            }

            for request in [
                &b"\x03SET @pool_dirty=1"[..],
                b"\x03USE information_schema",
                b"\x03SET SESSION session_track_state_change=OFF",
                b"\x1b\x00\x00",
            ] {
                let mut job = sqlaero_core::session::query::Query::new(
                    request.to_vec(),
                    physical.wire().capabilities,
                    physical.wire().max_send,
                    physical.wire().max_receive,
                    1 << 20,
                )
                .unwrap();
                loop {
                    if let ControlStep::Ready(_) =
                        physical.advance_query(&mut job, &mut budget).unwrap()
                    {
                        break;
                    }
                }
            }
            assert_eq!(
                physical.facts.return_plan(false, false, true, true),
                ReturnPlan::Reset
            );
            setup = SessionSetup::reset(
                physical,
                options(),
                Some(b"sqlaero_test"),
                IoBudget::new(
                    TimeoutKind::Connect,
                    Some(Duration::from_secs(5)),
                    None,
                    None,
                ),
            )
            .unwrap();
        }
    }
}

mod checkout {
    use super::*;
    use sqlaero_core::protocol::prepared::{Close, Parameters, Prepare};
    use sqlaero_core::result::text::Response;
    use sqlaero_core::session::{
        initialize::{InitializeError, Options, PoolCommand, SessionSetup},
        query::Query,
        shared::{Connection, PhysicalSession},
        state::ReturnPlan,
    };
    use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};

    const LIMIT: usize = 1 << 20;
    fn options() -> Options {
        Options {
            encoding: sqlaero_core::charset::resolve(None, None).unwrap(),
            autocommit: true,
            sql_mode: None,
            server_timeouts: [None, None, None, None],
            result_memory_limit: LIMIT,
        }
    }
    fn budget() -> IoBudget {
        IoBudget::new(
            TimeoutKind::Connect,
            Some(Duration::from_secs(5)),
            None,
            None,
        )
    }
    fn ready(mut setup: SessionSetup) -> Connection {
        loop {
            if let ControlStep::Ready(ready) = setup.advance().unwrap() {
                let connection = Connection::new(ready);
                assert_eq!(plan(&connection), ReturnPlan::ReuseClean);
                return connection;
            }
        }
    }
    fn connect(label: &str, db: bool, multi: bool) -> Connection {
        let mut params = configuration(&root(), label, true, None, "localhost");
        if !db {
            params.database = None;
        }
        params.multi_statements = multi;
        ready(SessionSetup::new(
            Establish::new(params).unwrap(),
            options(),
        ))
    }
    fn plan(connection: &Connection) -> ReturnPlan {
        connection
            .facts
            .lock()
            .unwrap()
            .return_plan(false, false, true, true)
    }
    fn take(connection: &Connection) -> PhysicalSession {
        connection
            .try_close_command()
            .unwrap()
            .take_physical()
            .unwrap()
            .unwrap()
    }
    fn reset(connection: &Connection) -> Connection {
        let session = take(connection);
        let mut next = ready(
            SessionSetup::reset(session.value, options(), Some(b"sqlaero_test"), budget()).unwrap(),
        );
        next.set_timing(session.timing);
        assert_eq!(
            next.metadata.connection_id,
            connection.metadata.connection_id
        );
        next
    }
    fn run(connection: &Connection, request: Vec<u8>) -> Vec<Response> {
        let mut lease = connection.try_command().unwrap();
        let wire = lease.info().unwrap();
        let mut job = Query::new(
            request,
            wire.capabilities,
            wire.max_send,
            wire.max_receive,
            LIMIT,
        )
        .unwrap();
        let mut time = budget();
        let mut results = Vec::new();
        while !job.is_finished() {
            if let ControlStep::Ready(response) = lease.advance_query(&mut job, &mut time).unwrap()
            {
                results.push(response);
            }
        }
        results
    }
    fn sql(connection: &Connection, sql: &str) -> Vec<Response> {
        run(connection, [&[3], sql.as_bytes()].concat())
    }
    fn field(response: &Response, index: usize) -> Option<&[u8]> {
        let Response::Rows(rows) = response else {
            panic!("expected row result")
        };
        rows.row(0).unwrap().raw(index).unwrap().unwrap()
    }
    fn assert_restored(connection: &Connection) {
        let result = sql(
            connection,
            "SELECT @test,@@time_zone,@@session_track_schema,@@session_track_state_change,FIND_IN_SET('session_track_state_change',@@session_track_system_variables)>0,DATABASE()",
        );
        let expected = [
            None,
            Some(&b"+00:00"[..]),
            Some(b"1"),
            Some(b"1"),
            Some(b"1"),
            Some(b"sqlaero_test"),
        ];
        for (index, value) in expected.into_iter().enumerate() {
            assert_eq!(field(&result[0], index), value);
        }
    }
    #[test]
    #[ignore = "requires both isolated MySQL servers"]
    fn standalone_handoff_cannot_restore_pool_eligibility_through_reset() {
        let mut failures = Vec::new();
        for label in ["84", "97"] {
            for db in [true, false] {
                let login = db.then_some(b"sqlaero_test".as_slice());
                let pooled = connect(label, db, false);
                let setup = SessionSetup::reset(take(&pooled).value, options(), login, budget());
                let next = ready(setup.unwrap());
                assert_eq!(next.metadata.connection_id, pooled.metadata.connection_id);

                let connection = connect(label, db, false);
                connection.facts.lock().unwrap().mark_standalone();
                assert_eq!(plan(&connection), ReturnPlan::Discard);
                let owner = Connection::from_physical(take(&connection), LIMIT);
                assert_eq!(plan(&connection), ReturnPlan::Discard);
                assert_eq!(plan(&owner), ReturnPlan::Discard);
                let result = SessionSetup::reset(take(&owner).value, options(), login, budget());
                if !matches!(
                    result,
                    Err(InitializeError::Confirmation(
                        "standalone session cannot be reset for pool reuse"
                    ))
                ) {
                    failures.push((label, db));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "expected standalone rejection for {failures:?}"
        );
    }

    #[test]
    #[ignore = "requires both isolated MySQL servers"]
    fn dirty_requests_are_isolated_even_if_mysql_omits_tracking() {
        for label in ["84", "97"] {
            let name = common::unique_name("checkout_vars");
            let cleanup = RestoreSql::procedure(label, &name);
            fixture_sql(
                label,
                &format!(
                    "DELIMITER $$\nCREATE PROCEDURE sqlaero_test.{name}() \
                      BEGIN SELECT 1; SELECT 42 INTO @test; SELECT 2; END$$\nDELIMITER ;\n"
                ),
            )
            .unwrap();
            for statement in [
                "SELECT 42 INTO @test",
                "SELECT @test:=42",
                &format!("CALL sqlaero_test.{name}()"),
                &format!("/*!99999 SELECT 1 */ CALL sqlaero_test.{name}()"),
                "/*!99999 SELECT 1 */ SET SESSION session_track_state_change=OFF, session_track_system_variables=''",
                "SELECT 1; SELECT 42 INTO @test",
                "/*!80000 SET @test=42 */",
                "SET SESSION session_track_state_change=OFF, session_track_system_variables=''",
                "SET SESSION session_track_system_variables='',session_track_state_change=OFF",
                "SET SESSION session_track_state_change=OFF,@test=42,session_track_state_change=ON",
                "SET SESSION session_track_state_change=OFF,time_zone='+01:00',session_track_state_change=ON",
                "USE information_schema",
            ] {
                let connection = connect(label, true, true);
                let result = sql(&connection, statement);
                if statement.contains("CALL") {
                    assert_eq!(result.len(), 3);
                }
                assert_eq!(plan(&connection), ReturnPlan::Reset, "{statement}");
                if statement.contains("variables=''") {
                    sql(&connection, "SET @test=42");
                }
                if statement != "USE information_schema" && !statement.contains("time_zone=") {
                    assert_eq!(
                        field(&sql(&connection, "SELECT @test")[0], 0),
                        Some(&b"42"[..])
                    );
                }
                assert_restored(&reset(&connection));
                if statement.starts_with("/*!99999") {
                    let no_schema = connect(label, false, false);
                    sql(&no_schema, statement);
                    assert_eq!(plan(&no_schema), ReturnPlan::Discard, "{statement}");
                }
            }
            let disable =
                "SET SESSION session_track_state_change=OFF, session_track_system_variables=''";
            let call = format!("CALL sqlaero_test.{name}()");
            for statement in [
                format!("/*!99999 SELECT /*+ MAX_EXECUTION_TIME(1000) */ 1 */ {disable}"),
                format!("/*!99999 SELECT /*+ MAX_EXECUTION_TIME(1000) */ 1 */ {call}"),
                format!("/*!99999 SELECT /* note */ 1 */ {disable}"),
                format!("/*!99999 SELECT /* note */ 1 */ {call}"),
                format!("/*!99999 SELECT 'unclosed */ {disable}"),
                format!("/*!50000 SELECT '*/' AS x */; {call}"),
                format!("/*!50000 SELECT '*/' AS x */; {disable}"),
                "/*!50000 SELECT '*/' INTO @test */".into(),
                "/*! SELECT 42 AS `*/` INTO @test */".into(),
                "/*!50000 SELECT 42 -- */ 'comment\n INTO @test */".into(),
                "/*!50000 SELECT 42 # */ 'comment\n INTO @test */".into(),
            ] {
                for db in [true, false] {
                    let connection = connect(label, db, true);
                    sql(&connection, &statement);
                    let expected = if db {
                        ReturnPlan::Reset
                    } else {
                        ReturnPlan::Discard
                    };
                    assert_eq!(plan(&connection), expected, "{statement}");
                    let probe = sql(
                        &connection,
                        "SELECT @test, @@session_track_state_change, @@session_track_system_variables",
                    );
                    if statement.ends_with(disable) {
                        assert_eq!(field(&probe[0], 1), Some(&b"0"[..]));
                        assert_eq!(field(&probe[0], 2), Some(&b""[..]));
                    } else {
                        let value = if statement.contains("'*/' INTO") {
                            b"*/"
                        } else {
                            b"42"
                        };
                        assert_eq!(field(&probe[0], 0), Some(value.as_slice()));
                    }
                    if db {
                        assert_restored(&reset(&connection));
                    }
                }
            }
            cleanup.restore();
        }
    }
    #[test]
    #[ignore = "requires both isolated MySQL servers"]
    fn clean_commands_and_transaction_status_do_not_require_reset() {
        for label in ["84", "97"] {
            let name = common::unique_name("checkout_crud");
            let cleanup =
                RestoreSql::new(label, format!("DROP TABLE IF EXISTS sqlaero_test.{name}"));
            fixture_sql(label, &format!("CREATE TABLE sqlaero_test.{name} (n INT);")).unwrap();
            let connection = connect(label, true, true);
            for statement in [
                "SELECT 'a@b',@@version",
                "/* note */ SELECT 1",
                "/*+ MAX_EXECUTION_TIME(1000) */ SELECT 1",
                "/*!99999 SELECT 1 */ SELECT 1",
                "/*!50000 SELECT 'ok' */",
                "SELECT /*+ MAX_EXECUTION_TIME(1000) */ 1",
                "SELECT 1 /* @ignored */; SELECT 2",
                &format!("INSERT INTO {name} VALUES (1)"),
                &format!("UPDATE {name} SET n=2"),
                &format!("DELETE FROM {name}"),
            ] {
                sql(&connection, statement);
                assert_eq!(plan(&connection), ReturnPlan::ReuseClean, "{statement}");
            }
            sql(&connection, "START TRANSACTION");
            assert_eq!(plan(&connection), ReturnPlan::Rollback);
            sql(&connection, "ROLLBACK");
            assert_eq!(plan(&connection), ReturnPlan::ReuseClean);
            cleanup.restore();
        }
    }
    #[test]
    #[ignore = "requires both isolated MySQL servers"]
    fn uncertain_null_schema_and_invalid_delivery_are_never_published() {
        for label in ["84", "97"] {
            for disable in [false, true] {
                let connection = connect(label, false, false);
                if disable {
                    sql(&connection, "SET SESSION session_track_schema=OFF");
                }
                sql(&connection, "USE information_schema");
                assert_eq!(plan(&connection), ReturnPlan::Discard);
                assert!(
                    SessionSetup::reset(take(&connection).value, options(), None, budget())
                        .is_err()
                );
                assert_eq!(
                    field(
                        &sql(&connect(label, false, false), "SELECT DATABASE()")[0],
                        0
                    ),
                    None
                );
            }
            for statement in [
                "SET SESSION time_zone='+03:00'",
                "SET SESSION session_track_state_change=OFF",
            ] {
                let connection = connect(label, true, false);
                sql(&connection, statement);
                let mut physical = take(&connection).value;
                let mut delivery = PoolCommand::delivery(physical.wire(), LIMIT).unwrap();
                let mut time = budget();
                loop {
                    match delivery.advance(&mut physical, &mut time) {
                        Ok(ControlStep::Control) => (),
                        Ok(ControlStep::Ready(())) => panic!("accepted {statement}"),
                        Err(_) => break,
                    }
                }
                assert_ne!(
                    physical.facts.return_plan(false, false, true, true),
                    ReturnPlan::ReuseClean
                );
            }
        }
    }
    fn prepare(connection: &Connection, sql: &str) -> u32 {
        let mut lease = connection.try_command().unwrap();
        let wire = lease.info().unwrap();
        let mut job = Prepare::new(
            std::sync::Arc::new([&[0x16], sql.as_bytes()].concat()),
            wire.capabilities,
            wire.max_send,
            wire.max_receive,
            LIMIT,
            Arc::clone(&connection.result_pool),
        )
        .unwrap();
        let mut time = budget();
        loop {
            if let ControlStep::Ready(statement) = lease
                .prepare_io()
                .unwrap()
                .advance(&mut job, &mut time)
                .unwrap()
            {
                return statement.id;
            }
        }
    }
    fn execute(connection: &Connection, id: u32) -> Vec<Response> {
        run(
            connection,
            Parameters::new(id, 0, LIMIT).unwrap().finish().unwrap(),
        )
    }
    fn server_count(connection: &Connection) -> u64 {
        let response = sql(connection, "SHOW GLOBAL STATUS LIKE 'Prepared_stmt_count'");
        std::str::from_utf8(field(&response[0], 1).unwrap())
            .unwrap()
            .parse()
            .unwrap()
    }
    #[test]
    #[ignore = "requires exclusive isolated MySQL servers"]
    fn prepared_execution_and_late_cursor_release_follow_the_physical_owner() {
        for label in ["84", "97"] {
            let connection = connect(label, true, false);
            assert_eq!(server_count(&connection), 0);
            let id = prepare(&connection, "SELECT 42 INTO @test");
            assert_eq!(plan(&connection), ReturnPlan::ReuseClean);
            execute(&connection, id);
            assert_eq!(plan(&connection), ReturnPlan::Reset);
            let next = reset(&connection);
            assert!(connection.defer_statement(id));
            assert_eq!(server_count(&next), 0);
            assert_restored(&next);
            for order in 0..3 {
                let owner = connect(label, true, false);
                let id = prepare(&owner, "SELECT 1");
                let buffered = execute(&owner, id);
                let original = field(&buffered[0], 0).unwrap().to_vec();
                assert_eq!(server_count(&owner), 1);
                assert_eq!(plan(&owner), ReturnPlan::ReuseClean);
                let physical = match order {
                    0 => {
                        assert!(owner.defer_statement(id));
                        take(&owner)
                    }
                    1 => {
                        let barrier = std::sync::Barrier::new(2);
                        std::thread::scope(|scope| {
                            scope.spawn(|| {
                                barrier.wait();
                                assert!(owner.defer_statement(id));
                            });
                            barrier.wait();
                            take(&owner)
                        })
                    }
                    _ => {
                        let physical = take(&owner);
                        assert!(owner.defer_statement(id));
                        physical
                    }
                };
                assert_eq!(physical.value.statement_releases, [id]);
                let next = Connection::from_physical(physical, LIMIT);
                {
                    let mut lease = next.try_command().unwrap();
                    assert_eq!(next.take_deferred_statement(&lease).unwrap(), Some(id));
                    let mut close = Close::new_control(id, LIMIT).unwrap();
                    let mut time = budget();
                    while matches!(
                        lease
                            .statement_close_io()
                            .unwrap()
                            .advance(&mut close, &mut time)
                            .unwrap(),
                        ControlStep::Control
                    ) {}
                    assert_eq!(next.take_deferred_statement(&lease).unwrap(), None);
                }
                assert_eq!(server_count(&next), 0);
                assert_eq!(field(&buffered[0], 0), Some(original.as_slice()));
            }
        }
    }

    #[test]
    #[ignore = "requires both isolated MySQL servers"]
    fn pending_dial_does_not_evict_live_idle_connection() {
        use sqlaero_core::pool::{Acquire, Pool, PoolConfig, Return, Timing};
        use std::time::Instant;
        for label in ["84", "97"] {
            let now = Instant::now();
            let mut pool = Pool::new(
                PoolConfig {
                    max_size: 2,
                    max_idle_time: Some(Duration::from_secs(1)),
                    ..PoolConfig::default()
                },
                1,
            )
            .unwrap();
            let (mut turn, _) = pool.enter(1);
            let mut expired = Vec::new();
            let Acquire::Connect(first) = turn.acquire(now, &mut expired).unwrap() else {
                panic!()
            };
            let mut session = take(&connect(label, true, false));
            session.timing = Timing::new(now, None, 0);
            let id = session.value.metadata.connection_id;
            let (mut slot, item) = turn.connected(first, Some(session)).ok().flatten().unwrap();
            assert!(turn.deliver(&mut slot));
            let Acquire::Connect(second) = turn.acquire(now, &mut expired).unwrap() else {
                panic!()
            };
            turn.release(slot, Return::Idle(item, false), now, &mut expired)
                .unwrap();
            let Acquire::Candidate(mut slot, mut item, true) = turn
                .acquire(now + Duration::from_secs(1), &mut expired)
                .unwrap()
            else {
                panic!()
            };
            let mut ping = PoolCommand::ping(item.value.wire(), LIMIT).unwrap();
            let mut time = budget();
            while matches!(
                ping.advance(&mut item.value, &mut time).unwrap(),
                ControlStep::Control
            ) {}
            assert!(turn.connected(second, None).is_ok());
            assert!(turn.deliver(&mut slot));
            assert_eq!(item.value.metadata.connection_id, id);
            assert!(expired.is_empty());
            assert_eq!(pool.stats().expirations, 0);
        }
    }

    #[test]
    #[ignore = "requires both isolated MySQL servers"]
    fn reset_restores_both_multi_statement_modes_before_reuse() {
        use sqlaero_core::result::text::ResultError;
        use sqlaero_core::session::query::QueryError;
        for label in ["84", "97"] {
            for enabled in [false, true] {
                let owner = connect(label, true, enabled);
                run(&owner, vec![0x1b, u8::from(enabled), 0]);
                assert_eq!(plan(&owner), ReturnPlan::Reset);
                let next = reset(&owner);
                if enabled {
                    let results = sql(&next, "SELECT 1; SELECT 2");
                    assert_eq!(results.len(), 2);
                    assert_eq!(field(&results[1], 0), Some(&b"2"[..]));
                } else {
                    let mut lease = next.try_command().unwrap();
                    let mut job = Query::new(
                        b"\x03SELECT 1; SELECT 2".to_vec(),
                        lease.info().unwrap().capabilities,
                        LIMIT,
                        LIMIT,
                        LIMIT,
                    )
                    .unwrap();
                    let mut time = budget();
                    loop {
                        match lease.advance_query(&mut job, &mut time) {
                            Ok(ControlStep::Control) => (),
                            Err(QueryError::Result(ResultError::Server(error))) => {
                                assert_eq!(error.error_code(), 1064);
                                break;
                            }
                            _ => panic!("multi-statement command should be rejected"),
                        }
                    }
                }
            }
        }
    }
    #[test]
    #[ignore = "requires both isolated MySQL servers"]
    fn init_schema_is_a_delivery_baseline_not_a_login_default() {
        for label in ["84", "97"] {
            let owner = connect(label, false, false);
            sql(&owner, "USE sqlaero_test");
            let mut session = take(&owner);
            let mut delivery = PoolCommand::delivery(session.value.wire(), LIMIT).unwrap();
            let mut time = budget();
            while matches!(
                delivery.advance(&mut session.value, &mut time).unwrap(),
                ControlStep::Control
            ) {}
            let initialized = Connection::from_physical(session, LIMIT);
            assert_eq!(plan(&initialized), ReturnPlan::ReuseClean);
            assert_eq!(
                field(&sql(&initialized, "SELECT DATABASE()")[0], 0),
                Some(&b"sqlaero_test"[..])
            );
            sql(&initialized, "SET @test=42");
            assert_eq!(plan(&initialized), ReturnPlan::Discard);
            assert!(
                SessionSetup::reset(take(&initialized).value, options(), None, budget()).is_err()
            );

            // Bypassing observation cannot produce a reusable session.
            let raw = connect(label, true, false);
            let mut lease = raw.try_command().unwrap();
            let wire = lease.session().unwrap();
            let mut job = Query::new(
                b"\x03SELECT 42 INTO @test".to_vec(),
                wire.capabilities,
                LIMIT,
                LIMIT,
                LIMIT,
            )
            .unwrap();
            let mut time = budget();
            while matches!(
                job.advance(&mut wire.channel, &mut time).unwrap(),
                ControlStep::Control
            ) {}
            drop(lease);
            assert!(
                raw.try_close_command()
                    .unwrap()
                    .take_physical()
                    .unwrap()
                    .is_none()
            );
            assert!(raw.is_closed());
        }
    }
}
