//! Actual streaming over the shared text, binary and compressed exchange.

use sqlaero_core::bind::Context;
use sqlaero_core::charset::{self, codec::Codec};
use sqlaero_core::memory::Pool;
use sqlaero_core::protocol::prepared::{Close, Parameters, Prepare, Statement};
use sqlaero_core::protocol::{CapabilityFlags, StatusFlags, binary};
use sqlaero_core::result::text::{Response, RowBatch, StreamEvent};
use sqlaero_core::result::value::FieldValue;
use sqlaero_core::session::connect::Authenticated;
use sqlaero_core::session::query::{Query, QueryError};
use sqlaero_core::transport::channel::ControlStep;
use sqlaero_core::transport::compression;
use sqlaero_transcode::value::{Consumer, ScalarRef};
use std::num::NonZeroUsize;

pub mod common;
use common::{LIMIT, budget};
fn connect_mode(label: &str, compression: compression::Options, secure: bool) -> Authenticated {
    common::connect(label, compression, secure, false)
}
fn context() -> Context {
    Context {
        codec: Codec::new(charset::resolve(None, None).unwrap().charset),
        no_backslash_escapes: false,
        vector_supported: false,
        ansi_quotes: false,
        utc_confirmed: true,
        limit: LIMIT,
    }
}

fn query(connection: &mut Authenticated, request: Vec<u8>) -> Result<Response, QueryError> {
    let mut query = Query::new(request, connection.capabilities, LIMIT, LIMIT, LIMIT)?;
    let mut budget = budget();
    loop {
        match query.advance(&mut connection.channel, &mut budget)? {
            ControlStep::Ready(result) => {
                assert!(query.is_finished());
                return Ok(result);
            }
            ControlStep::Control => (),
        }
    }
}

fn sql(connection: &mut Authenticated, sql: &str) -> Result<Response, QueryError> {
    let mut request = vec![3];
    request.extend_from_slice(sql.as_bytes());
    query(connection, request)
}

fn prepare(connection: &mut Authenticated, sql: &str) -> Result<Statement, QueryError> {
    let mut request = vec![0x16];
    request.extend_from_slice(sql.as_bytes());
    let mut job = Prepare::new(
        std::sync::Arc::new(request),
        connection.capabilities,
        LIMIT,
        LIMIT,
        LIMIT,
        Pool::new(LIMIT),
    )?;
    let mut budget = budget();
    loop {
        match job.advance(&mut connection.channel, &mut budget)? {
            ControlStep::Ready(statement) => return Ok(statement),
            ControlStep::Control => (),
        }
    }
}

fn close(connection: &mut Authenticated, statement: Statement) {
    let mut job = Close::new_control(statement.id, LIMIT).unwrap();
    let mut budget = budget();
    loop {
        match job.advance(&mut connection.channel, &mut budget).unwrap() {
            ControlStep::Ready(()) => return,
            ControlStep::Control => (),
        }
    }
}

type Trace = (Vec<Option<StatusFlags>>, Vec<(Option<usize>, StatusFlags)>);

fn check_rows(batch: &RowBatch, expected: &[&[i64]], seen: &mut usize) {
    for index in 0..batch.row_count {
        let cells = batch.row(index).unwrap();
        assert_eq!(cells.len(), expected[*seen].len());
        for ((column, cell), expected) in
            batch.columns.iter().zip(cells.fields).zip(expected[*seen])
        {
            let raw = cell.get(cells.bytes).unwrap().unwrap();
            let actual = if batch.encoding == sqlaero_core::result::value::RowEncoding::Binary {
                let FieldValue::Signed(value) = binary::value(column, raw).unwrap() else {
                    panic!("expected native signed integer");
                };
                value
            } else {
                std::str::from_utf8(raw).unwrap().parse::<i64>().unwrap()
            };
            assert_eq!(actual, *expected);
        }
        *seen += 1;
    }
}

fn stream(
    connection: &mut Authenticated,
    request: Vec<u8>,
    columns: &[usize],
    expected: &[&[i64]],
) -> Trace {
    let mut query = Query::new(request, connection.capabilities, LIMIT, LIMIT, LIMIT)
        .unwrap()
        .with_streaming()
        .unwrap();
    let mut budget = budget();
    let mut headers = Vec::new();
    let mut ends = Vec::new();
    let mut seen = 0;
    loop {
        match query
            .advance_stream(
                &mut connection.channel,
                &mut budget,
                NonZeroUsize::new(1).unwrap(),
            )
            .unwrap()
        {
            ControlStep::Control => (),
            ControlStep::Ready(StreamEvent::Header(header)) => {
                assert_eq!(header.columns.len(), columns[headers.len()]);
                assert_eq!(
                    header.metadata_status.is_none(),
                    connection
                        .capabilities
                        .contains(CapabilityFlags::CLIENT_DEPRECATE_EOF)
                );
                headers.push(header.metadata_status);
            }
            ControlStep::Ready(StreamEvent::Rows(batch)) => {
                assert_eq!(batch.row_count, 1);
                check_rows(&batch, expected, &mut seen);
            }
            ControlStep::Ready(StreamEvent::End {
                tail,
                completion,
                total_rows,
                metadata_status,
            }) => {
                assert_eq!(
                    metadata_status,
                    if total_rows.is_some() {
                        *headers.last().unwrap()
                    } else {
                        None
                    }
                );
                if let Some(batch) = tail {
                    check_rows(&batch, expected, &mut seen);
                }
                ends.push((total_rows, completion.status_flags()));
                if query.is_finished() {
                    break;
                }
            }
        }
    }
    assert_eq!(headers.len(), columns.len());
    assert_eq!(seen, expected.len());
    (headers, ends)
}

fn short_tail(connection: &mut Authenticated, request: Vec<u8>, expected: &[&[i64]]) {
    let mut job = Query::new(request, connection.capabilities, LIMIT, LIMIT, LIMIT)
        .unwrap()
        .with_streaming()
        .unwrap();
    let mut budget = budget();
    let mut header = false;
    loop {
        match job
            .advance_stream(
                &mut connection.channel,
                &mut budget,
                NonZeroUsize::new(3).unwrap(),
            )
            .unwrap()
        {
            ControlStep::Control => (),
            ControlStep::Ready(StreamEvent::Header(_)) => {
                assert!(!header);
                header = true;
                assert!(job.take_confirmation().is_none());
            }
            ControlStep::Ready(StreamEvent::Rows(_)) => {
                panic!("two short rows belong to the actual End tail")
            }
            ControlStep::Ready(StreamEvent::End {
                tail, total_rows, ..
            }) => {
                assert!(header);
                let rows = tail.expect("short final batch");
                assert_eq!(rows.row_count, 2);
                assert_eq!(total_rows, Some(2));
                let mut seen = 0;
                check_rows(&rows, expected, &mut seen);
                assert_eq!(seen, 2);
                assert!(job.is_finished());
                assert!(job.take_confirmation().is_some());
                break;
            }
        }
    }
}

#[test]
#[ignore = "requires two owned MySQL fixtures; run with one test thread"]
fn real_stream_text_binary_and_multiple_sets_share_the_original_channel() {
    for label in ["84", "97"] {
        for (algorithm, secure) in [("uncompressed", false), ("zstd", true)] {
            let options =
                compression::Options::new(compression::Algorithms::from_csv(algorithm).unwrap(), 3)
                    .unwrap();
            let mut connection = connect_mode(label, options, secure);
            let (_, ends) = stream(
                &mut connection,
                b"\x03SELECT 1 AS n UNION ALL SELECT 2".to_vec(),
                &[1],
                &[&[1], &[2]],
            );
            assert_eq!(ends.len(), 1);
            assert_eq!(ends[0].0, Some(2));
            short_tail(
                &mut connection,
                b"\x03SELECT 1 AS n UNION ALL SELECT 2".to_vec(),
                &[&[1], &[2]],
            );
            let statement = prepare(&mut connection, "SELECT ? AS n UNION ALL SELECT ?").unwrap();
            let mut params = Parameters::new(statement.id, 2, LIMIT).unwrap();
            params.write(ScalarRef::Signed(3), &context()).unwrap();
            params.write(ScalarRef::Signed(4), &context()).unwrap();
            let (_, ends) = stream(
                &mut connection,
                params.finish().unwrap(),
                &[1],
                &[&[3], &[4]],
            );
            assert_eq!(ends.len(), 1);
            assert_eq!(ends[0].0, Some(2));
            let mut params = Parameters::new(statement.id, 2, LIMIT).unwrap();
            params.write(ScalarRef::Signed(3), &context()).unwrap();
            params.write(ScalarRef::Signed(4), &context()).unwrap();
            short_tail(&mut connection, params.finish().unwrap(), &[&[3], &[4]]);
            close(&mut connection, statement);
            let name = common::unique_name("c_stream_sets");
            let cleanup = common::RestoreSql::procedure(label, &name);
            sql(
                &mut connection,
                &format!(
                    "CREATE PROCEDURE {name}(IN n INT) BEGIN SELECT n AS n; SELECT n+1 AS n; END"
                ),
            )
            .unwrap();
            let (_, ends) = stream(
                &mut connection,
                format!("\x03CALL {name}(7)").into_bytes(),
                &[1, 1],
                &[&[7], &[8]],
            );
            assert_eq!(ends.len(), 3);
            assert_eq!(ends[0].0, Some(1));
            assert_eq!(ends[1].0, Some(1));
            assert_eq!(ends[2].0, None);
            assert!(ends[0].1.contains(StatusFlags::SERVER_MORE_RESULTS_EXISTS));
            assert!(ends[1].1.contains(StatusFlags::SERVER_MORE_RESULTS_EXISTS));
            assert!(!ends[2].1.contains(StatusFlags::SERVER_MORE_RESULTS_EXISTS));
            cleanup.restore();
            sql(&mut connection, "DO 1").unwrap();
        }
    }
}

#[test]
#[ignore = "requires two owned MySQL fixtures; run with one test thread"]
fn real_stream_prepared_call_reports_only_actual_out_parameter_markers() {
    for label in ["84", "97"] {
        let mut connection = connect_mode(label, compression::Options::default(), false);
        let name = common::unique_name("c_stream_out");
        let cleanup = common::RestoreSql::procedure(label, &name);
        sql(&mut connection, &format!("CREATE PROCEDURE {name}(IN n INT,OUT v BIGINT,INOUT counter INT) BEGIN SELECT n AS n; SELECT n+1 AS n; SET v=-9223372036854775808; SET counter=counter+1; END")).unwrap();
        let statement = prepare(&mut connection, &format!("CALL {name}(?,?,?)")).unwrap();
        let mut params = Parameters::new(statement.id, 3, LIMIT).unwrap();
        for value in [ScalarRef::Signed(5), ScalarRef::Null, ScalarRef::Signed(10)] {
            params.write(value, &context()).unwrap();
        }
        let (headers, ends) = stream(
            &mut connection,
            params.finish().unwrap(),
            &[1, 1, 2],
            &[&[5], &[6], &[i64::MIN, 11]],
        );
        assert!(
            connection
                .capabilities
                .contains(CapabilityFlags::CLIENT_DEPRECATE_EOF)
        );
        assert_eq!(headers.len(), 3);
        assert!(headers.iter().all(Option::is_none));
        assert_eq!(ends.len(), 4);
        assert!(ends[2].1.contains(StatusFlags::SERVER_PS_OUT_PARAMS));
        assert_eq!(ends[3].0, None);
        close(&mut connection, statement);
        cleanup.restore();
        sql(&mut connection, "DO 1").unwrap();
    }
}

#[test]
#[ignore = "requires two owned MySQL fixtures; run with one test thread"]
fn real_set_option_changes_multi_sql_without_affecting_calls_or_transaction_status() {
    for label in ["84", "97"] {
        for (algorithm, secure) in [("uncompressed", false), ("zstd", true)] {
            let options =
                compression::Options::new(compression::Algorithms::from_csv(algorithm).unwrap(), 3)
                    .unwrap();
            let mut connection = connect_mode(label, options, secure);
            assert!(
                !connection
                    .capabilities
                    .contains(CapabilityFlags::CLIENT_MULTI_STATEMENTS)
            );
            assert!(
                connection
                    .capabilities
                    .contains(CapabilityFlags::CLIENT_PS_MULTI_RESULTS)
            );
            let Err(QueryError::Result(sqlaero_core::result::text::ResultError::Server(error))) =
                sql(&mut connection, "SELECT 1; SELECT 2")
            else {
                panic!("initial multi SQL must be disabled");
            };
            assert_eq!(error.error_code(), 1064);
            sql(
                &mut connection,
                "CREATE TEMPORARY TABLE c_option_tx(n INT) ENGINE=InnoDB",
            )
            .unwrap();
            sql(&mut connection, "INSERT INTO c_option_tx VALUES(1)").unwrap();
            sql(&mut connection, "START TRANSACTION").unwrap();
            let before = sql(&mut connection, "SELECT n FROM c_option_tx").unwrap();
            assert!(
                before
                    .completion()
                    .status_flags()
                    .contains(StatusFlags::SERVER_STATUS_IN_TRANS)
            );
            let on = query(&mut connection, vec![0x1b, 0, 0]).unwrap();
            assert!(matches!(on, Response::Command(_)));
            assert!(
                on.completion()
                    .status_flags()
                    .contains(StatusFlags::SERVER_STATUS_IN_TRANS)
            );
            let (_, ends) = stream(
                &mut connection,
                b"\x03SELECT 1; SELECT 2".to_vec(),
                &[1, 1],
                &[&[1], &[2]],
            );
            assert_eq!(ends.len(), 2);
            assert!(
                ends.iter()
                    .all(|(_, status)| status.contains(StatusFlags::SERVER_STATUS_IN_TRANS))
            );
            let off = query(&mut connection, vec![0x1b, 1, 0]).unwrap();
            assert!(
                off.completion()
                    .status_flags()
                    .contains(StatusFlags::SERVER_STATUS_IN_TRANS)
            );
            let Err(QueryError::Result(sqlaero_core::result::text::ResultError::Server(error))) =
                sql(&mut connection, "SELECT 1; SELECT 2")
            else {
                panic!("multi SQL must be disabled again");
            };
            assert_eq!(error.error_code(), 1064);
            let after = sql(&mut connection, "SELECT n FROM c_option_tx").unwrap();
            assert!(
                after
                    .completion()
                    .status_flags()
                    .contains(StatusFlags::SERVER_STATUS_IN_TRANS)
            );
            let rolled_back = sql(&mut connection, "ROLLBACK").unwrap();
            assert!(
                !rolled_back
                    .completion()
                    .status_flags()
                    .contains(StatusFlags::SERVER_STATUS_IN_TRANS)
            );
            let name = common::unique_name("c_option_calls");
            let cleanup = common::RestoreSql::procedure(label, &name);
            sql(
                &mut connection,
                &format!("CREATE PROCEDURE {name}() BEGIN SELECT 41 AS n; SELECT 42 AS n; END"),
            )
            .unwrap();
            let (_, text_ends) = stream(
                &mut connection,
                format!("\x03CALL {name}()").into_bytes(),
                &[1, 1],
                &[&[41], &[42]],
            );
            assert_eq!(text_ends.len(), 3);
            let statement = prepare(&mut connection, &format!("CALL {name}()")).unwrap();
            let request = Parameters::new(statement.id, 0, LIMIT)
                .unwrap()
                .finish()
                .unwrap();
            let (_, binary_ends) = stream(&mut connection, request, &[1, 1], &[&[41], &[42]]);
            assert_eq!(binary_ends.len(), 3);
            close(&mut connection, statement);
            cleanup.restore();
            eprintln!(
                "MySQL {} {algorithm} tls={secure}: actual set-option ON/OFF ack preserved transaction status; next multi SQL toggled and text/prepared CALL stayed enabled",
                connection.metadata.version
            );
        }
    }
}
