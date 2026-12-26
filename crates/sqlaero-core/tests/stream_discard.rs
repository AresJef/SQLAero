//! Discarding one streaming set preserves validation, facts and the next set.

use mysql_common::constants::{CapabilityFlags, ColumnType, StatusFlags};
use mysql_common::proto::MySerialize;
use sqlaero_core::memory::{MemoryError, Pool};
use sqlaero_core::protocol::framing::{self, Sequence, WireError};
use sqlaero_core::result::text::{ResultError, StreamEvent};
use sqlaero_core::session::query::{ConfirmedPrefix, Query, QueryError};
use sqlaero_core::transport::channel::{Channel, ChannelError, ControlStep};
use sqlaero_core::transport::deadline::{Direction, IoBudget, TimeoutKind};
use sqlaero_core::transport::socket::Transport;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::num::NonZeroUsize;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_PACKET: usize = 16 * 1024;

fn request(binary: bool) -> Vec<u8> {
    if binary {
        vec![0x17, 1, 0, 0, 0, 0, 1, 0, 0, 0]
    } else {
        b"\x03SELECT value".to_vec()
    }
}

fn header(legacy: bool) -> Vec<Vec<u8>> {
    let mut column = Vec::new();
    mysql_common::packets::Column::new(ColumnType::MYSQL_TYPE_VAR_STRING)
        .with_name(b"value")
        .serialize(&mut column);
    let mut packets = vec![vec![1], column];
    if legacy {
        packets.push(vec![0xfe, 0, 0, 2, 0]);
    }
    packets
}

fn row(binary: bool, size: usize) -> Vec<u8> {
    let mut bytes = if binary { vec![0, 0] } else { Vec::new() };
    if size < 251 {
        bytes.push(size as u8);
    } else {
        bytes.extend_from_slice(&[0xfc, size as u8, (size >> 8) as u8]);
    }
    bytes.resize(bytes.len() + size, b'x');
    bytes
}

fn end(legacy: bool, more: bool) -> Vec<u8> {
    let status = (StatusFlags::SERVER_STATUS_AUTOCOMMIT
        | if more {
            StatusFlags::SERVER_MORE_RESULTS_EXISTS
        } else {
            StatusFlags::empty()
        })
    .bits()
    .to_le_bytes();
    if legacy {
        vec![0xfe, 3, 0, status[0], status[1]]
    } else {
        vec![0xfe, 0, 0, status[0], status[1], 3, 0]
    }
}

fn peer(binary: bool, packets: Vec<Vec<u8>>) -> (Channel, JoinHandle<()>) {
    serve(binary, move |socket, sequence| {
        for packet in packets {
            framing::write_message(socket, &packet, sequence, MAX_PACKET).unwrap();
        }
    })
}

fn serve(
    binary: bool,
    send_response: impl FnOnce(&mut TcpStream, &mut Sequence) + Send + 'static,
) -> (Channel, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut sequence = Sequence::default();
        assert_eq!(
            framing::read_message(&mut socket, &mut sequence, MAX_PACKET).unwrap(),
            request(binary)
        );
        send_response(&mut socket, &mut sequence);
    });
    (
        Channel::new(Transport::tcp(address).unwrap(), false),
        server,
    )
}

fn budget() -> IoBudget {
    IoBudget::new(
        TimeoutKind::Operation,
        Some(Duration::from_secs(3)),
        None,
        None,
    )
}

fn query(binary: bool, legacy: bool, limit: usize) -> Query {
    let mut flags = CapabilityFlags::CLIENT_PROTOCOL_41;
    flags.insert(if binary {
        CapabilityFlags::CLIENT_PS_MULTI_RESULTS
    } else {
        CapabilityFlags::CLIENT_MULTI_RESULTS
    });
    if !legacy {
        flags.insert(CapabilityFlags::CLIENT_DEPRECATE_EOF);
    }
    Query::new(request(binary), flags, MAX_PACKET, MAX_PACKET, limit)
        .unwrap()
        .with_streaming()
        .unwrap()
}

fn next(
    query: &mut Query,
    channel: &mut Channel,
    budget: &mut IoBudget,
    rows: usize,
    controls: &mut usize,
) -> Result<StreamEvent, QueryError> {
    while !channel.connected()? {
        channel.wait(Direction::Write, budget)?;
    }
    loop {
        match query.advance_stream(channel, budget, NonZeroUsize::new(rows).unwrap())? {
            ControlStep::Ready(event) => return Ok(event),
            ControlStep::Control => {
                *controls += 1;
                assert!(!query.at_stream_boundary());
                assert!(query.discard_current_rows().is_err());
                assert!(
                    !query.is_finished(),
                    "local rejection cannot terminate the command"
                );
            }
        }
    }
}

fn confirmed_rows(query: &mut Query) -> u128 {
    let mut prefix = ConfirmedPrefix::default();
    prefix
        .record_confirmation(0..0, query.take_confirmation().unwrap())
        .unwrap();
    prefix.row_count
}

#[test]
fn discard_only_at_a_real_current_row_boundary_and_preserve_delivered_owners() {
    for binary in [false, true] {
        for legacy in [false, true] {
            let mut packets = header(legacy);
            packets.extend([row(binary, 7), row(binary, 8), end(legacy, true)]);
            packets.extend(header(legacy));
            packets.extend([row(binary, 9), end(legacy, false)]);
            let (mut channel, server) = peer(binary, packets);
            let mut query = query(binary, legacy, 32 * 1024);
            assert!(
                query.discard_current_rows().is_err(),
                "not before the Header"
            );
            assert!(!query.is_finished());
            let mut budget = budget();
            let mut controls = 0;
            let StreamEvent::Header(first_header) =
                next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap()
            else {
                panic!("first header");
            };
            let StreamEvent::Rows(first) =
                next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap()
            else {
                panic!("first stored row");
            };
            let bytes = first.row(0).unwrap().bytes.to_vec();
            let first_used = first_header.columns.scope().used();
            query.discard_current_rows().unwrap();
            assert_eq!(
                first_header.columns.scope().used(),
                first_used,
                "switching cannot release a host-owned batch"
            );
            let StreamEvent::End {
                tail,
                total_rows,
                completion,
                ..
            } = next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap()
            else {
                panic!("discard must not manufacture a RowBatch");
            };
            assert!(tail.is_none());
            assert_eq!(total_rows, Some(2));
            assert_eq!(completion.warnings(), 3);
            assert!(
                !query.is_finished(),
                "current set end is not whole-command end"
            );
            assert!(query.take_confirmation().is_none());
            assert!(
                query.discard_current_rows().is_err(),
                "ended set cannot change the following set"
            );
            let StreamEvent::Header(second_header) =
                next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap()
            else {
                panic!("next header");
            };
            assert_eq!(second_header.columns.len(), 1);
            let StreamEvent::Rows(second) =
                next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap()
            else {
                panic!("next set must still store its rows");
            };
            assert_eq!(second.row_count, 1);
            assert_eq!(
                second.row(0).unwrap().raw(0).unwrap().unwrap().unwrap(),
                &[b'x'; 9]
            );
            let StreamEvent::End {
                tail, total_rows, ..
            } = next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap()
            else {
                panic!("final end");
            };
            assert!(tail.is_none());
            assert_eq!(total_rows, Some(1));
            assert!(query.is_finished());
            assert_eq!(confirmed_rows(&mut query), 1);
            assert_eq!(
                first.row(0).unwrap().bytes,
                bytes,
                "delivered storage outlives discard and next sets"
            );
            server.join().unwrap();
        }
    }
}

#[test]
fn discard_large_unread_set_with_small_capacity_keeps_control_yields_and_real_count() {
    for binary in [false, true] {
        let mut packets = header(false);
        packets.extend((0..600).map(|_| row(binary, 1024)));
        packets.push(end(false, false));
        let (mut channel, server) = peer(binary, packets);
        let mut query = query(binary, false, 16 * 1024);
        let mut budget = budget();
        let mut controls = 0;
        let StreamEvent::Header(header) =
            next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap()
        else {
            panic!("header");
        };
        query.discard_current_rows().unwrap();
        let StreamEvent::End {
            tail,
            total_rows,
            completion,
            ..
        } = next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap()
        else {
            panic!("no discarded Rows event");
        };
        assert!(tail.is_none());
        assert_eq!(total_rows, Some(600));
        assert!(
            controls >= 2,
            "roughly 256KiB host checkpoints remain in the parser loop"
        );
        assert!(header.columns.scope().used() < 16 * 1024);
        assert_eq!(completion.warnings(), 3);
        assert_eq!(confirmed_rows(&mut query), 600);
        assert!(query.is_finished());
        server.join().unwrap();
    }
}

#[test]
fn discarded_rows_still_reject_truncation_and_trailing_fields() {
    for binary in [false, true] {
        for trailing in [false, true] {
            let mut packets = header(false);
            let mut invalid = row(binary, 7);
            if trailing {
                invalid.push(0);
            } else {
                invalid.pop();
            }
            packets.push(invalid);
            let (mut channel, server) = peer(binary, packets);
            let mut query = query(binary, false, 16 * 1024);
            let mut budget = budget();
            let mut controls = 0;
            assert!(matches!(
                next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap(),
                StreamEvent::Header(_)
            ));
            query.discard_current_rows().unwrap();
            let error = next(&mut query, &mut channel, &mut budget, 1, &mut controls)
                .err()
                .unwrap();
            assert!(matches!(error, QueryError::Result(ResultError::Wire(_))));
            assert!(query.is_finished());
            assert!(query.take_confirmation().is_none());
            server.join().unwrap();
        }
    }
}

#[test]
fn discard_never_pauses_at_a_guarded_or_already_held_header() {
    const LIMIT: usize = 32 * 1024;
    for paused in [false, true] {
        for release in [false, true] {
            let mut packets = header(false);
            packets.extend([row(false, 10), row(false, 8192), end(false, false)]);
            let (mut channel, server) = peer(false, packets);
            let mut query = query(false, false, LIMIT);
            let mut budget = budget();
            let mut controls = 0;
            let StreamEvent::Header(header) =
                next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap()
            else {
                panic!("expected header");
            };
            assert!(matches!(
                next(&mut query, &mut channel, &mut budget, 1, &mut controls),
                Ok(StreamEvent::Rows(_))
            ));
            let scope = header.columns.scope();
            let pressure = scope.charge(LIMIT - scope.used() - 4096).unwrap();
            if paused {
                assert!(matches!(
                    next(&mut query, &mut channel, &mut budget, 1, &mut controls),
                    Err(QueryError::Paused(MemoryError::Result { limit: LIMIT, .. }))
                ));
                assert!(query.resource_paused());
            }
            query.discard_current_rows().unwrap();
            if release {
                drop(pressure);
            }
            let result = next(&mut query, &mut channel, &mut budget, 1, &mut controls);
            if release {
                assert!(matches!(
                    result,
                    Ok(StreamEvent::End {
                        total_rows: Some(2),
                        tail: None,
                        ..
                    })
                ));
                assert_eq!(confirmed_rows(&mut query), 2);
            } else {
                assert!(matches!(
                    result,
                    Err(QueryError::Channel(ChannelError::Wire(WireError::Memory(
                        MemoryError::Result { limit: LIMIT, .. }
                    ))))
                ));
                assert!(query.take_confirmation().is_none());
            }
            assert!(query.is_finished() && !query.resource_paused());
            server.join().unwrap();
        }
    }
}

#[test]
fn guarded_frame_larger_than_the_entire_pool_is_terminal() {
    const TOTAL: usize = 8192;
    let mut packets = header(false);
    packets.extend([row(false, 10), row(false, 12 * 1024)]);
    let (mut channel, server) = peer(false, packets);
    let mut query = Query::with_pool(
        request(false),
        CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
        MAX_PACKET,
        MAX_PACKET,
        32 * 1024,
        Pool::new(TOTAL),
        false,
    )
    .unwrap()
    .with_streaming()
    .unwrap();
    let mut budget = budget();
    let mut controls = 0;
    assert!(matches!(
        next(&mut query, &mut channel, &mut budget, 1, &mut controls),
        Ok(StreamEvent::Header(_))
    ));
    assert!(matches!(
        next(&mut query, &mut channel, &mut budget, 1, &mut controls),
        Ok(StreamEvent::Rows(_))
    ));
    assert!(matches!(
        next(&mut query, &mut channel, &mut budget, 1, &mut controls),
        Err(QueryError::Channel(ChannelError::Wire(WireError::Memory(
            MemoryError::Total { limit: TOTAL, .. }
        ))))
    ));
    assert!(query.is_finished() && !query.resource_paused());
    assert!(query.take_confirmation().is_none());
    server.join().unwrap();
}

#[test]
fn discard_preserves_native_packet_capacity_failure() {
    for binary in [false, true] {
        let mut packets = header(false);
        packets.push(row(binary, 12 * 1024));
        let (mut channel, server) = peer(binary, packets);
        let mut query = query(binary, false, 4096);
        let mut budget = budget();
        let mut controls = 0;
        assert!(matches!(
            next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap(),
            StreamEvent::Header(_)
        ));
        query.discard_current_rows().unwrap();
        let error = next(&mut query, &mut channel, &mut budget, 1, &mut controls)
            .err()
            .unwrap();
        let QueryError::Channel(ChannelError::Wire(WireError::Memory(MemoryError::Result {
            required,
            limit,
        }))) = error
        else {
            panic!("expected real receive-capacity failure, got {error:?}");
        };
        assert_eq!(limit, 4096);
        assert!(required > limit);
        assert!(query.is_finished());
        assert!(query.take_confirmation().is_none());
        server.join().unwrap();
    }
}

#[test]
fn discard_rejects_buffered_query_without_changing_its_delivery_mode() {
    let mut query = Query::new(
        request(false),
        CapabilityFlags::CLIENT_PROTOCOL_41,
        MAX_PACKET,
        MAX_PACKET,
        16 * 1024,
    )
    .unwrap();
    assert!(query.discard_current_rows().is_err());
    assert!(!query.is_finished());
    let mut query = query.with_streaming().unwrap();
    assert!(query.discard_current_rows().is_err());
    assert!(!query.is_finished());
}

#[test]
fn discarded_empty_set_has_a_known_zero_count_and_no_synthetic_tail() {
    for binary in [false, true] {
        for legacy in [false, true] {
            let mut packets = header(legacy);
            packets.push(end(legacy, false));
            let (mut channel, server) = peer(binary, packets);
            let mut query = query(binary, legacy, 16 * 1024);
            let mut budget = budget();
            let mut controls = 0;
            assert!(matches!(
                next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap(),
                StreamEvent::Header(_)
            ));
            query.discard_current_rows().unwrap();
            let StreamEvent::End {
                tail, total_rows, ..
            } = next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap()
            else {
                panic!("empty end");
            };
            assert!(tail.is_none());
            assert_eq!(total_rows, Some(0));
            assert_eq!(confirmed_rows(&mut query), 0);
            assert!(query.is_finished());
            assert!(query.discard_current_rows().is_err());
            assert!(query.is_finished());
            server.join().unwrap();
        }
    }
}

#[test]
fn server_error_in_a_discarded_tail_keeps_its_original_terminal_facts() {
    for binary in [false, true] {
        let mut packets = header(false);
        packets.extend([
            row(binary, 7),
            b"\xff\x7a\x04#42S02discarded tail failure".to_vec(),
        ]);
        let (mut channel, server) = peer(binary, packets);
        let mut query = query(binary, false, 16 * 1024);
        let mut budget = budget();
        let mut controls = 0;
        assert!(matches!(
            next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap(),
            StreamEvent::Header(_)
        ));
        query.discard_current_rows().unwrap();
        let error = next(&mut query, &mut channel, &mut budget, 1, &mut controls)
            .err()
            .unwrap();
        let QueryError::Result(ResultError::Server(error)) = error else {
            panic!("original server error");
        };
        assert_eq!(error.error_code(), 1146);
        assert_eq!(error.message_ref(), b"discarded tail failure");
        assert!(query.received_server_err());
        assert!(query.is_finished());
        assert!(query.take_confirmation().is_none());
        server.join().unwrap();
    }
}

#[test]
fn discarded_legacy_out_rows_still_wait_for_the_real_command_tail() {
    let mut packets = header(true);
    let metadata = StatusFlags::SERVER_STATUS_AUTOCOMMIT
        | StatusFlags::SERVER_PS_OUT_PARAMS
        | StatusFlags::SERVER_MORE_RESULTS_EXISTS;
    let bits = metadata.bits().to_le_bytes();
    *packets.last_mut().unwrap() = vec![0xfe, 0, 0, bits[0], bits[1]];
    packets.extend([row(true, 7), end(true, false), vec![0, 5, 0, 2, 0, 0, 0]]);
    let (mut channel, server) = peer(true, packets);
    let mut query = query(true, true, 16 * 1024);
    let mut budget = budget();
    let mut controls = 0;
    let StreamEvent::Header(header) =
        next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap()
    else {
        panic!("legacy OUT header");
    };
    assert_eq!(header.metadata_status, Some(metadata));
    query.discard_current_rows().unwrap();
    let StreamEvent::End {
        tail,
        total_rows,
        completion,
        metadata_status,
    } = next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap()
    else {
        panic!("OUT end");
    };
    assert!(tail.is_none());
    assert_eq!(total_rows, Some(1));
    assert_eq!(metadata_status, Some(metadata));
    assert_eq!(
        completion.status_flags(),
        StatusFlags::SERVER_STATUS_AUTOCOMMIT
    );
    assert!(
        !query.is_finished(),
        "OUT terminator is not the whole-command tail"
    );
    assert!(query.take_confirmation().is_none());
    let StreamEvent::End {
        tail,
        total_rows,
        completion,
        ..
    } = next(&mut query, &mut channel, &mut budget, 1, &mut controls).unwrap()
    else {
        panic!("actual command tail");
    };
    assert!(tail.is_none());
    assert_eq!(total_rows, None);
    assert_eq!(completion.affected_rows(), 5);
    assert_eq!(confirmed_rows(&mut query), 5);
    assert!(query.is_finished());
    server.join().unwrap();
}

#[test]
fn stream_skip_from_wait_publishes_a_buffered_suffix_boundary() {
    skip_buffered_rows_and_discard(1, &[4, 5]);
}

#[test]
fn stream_skip_from_wait_publishes_the_exact_buffered_end_boundary() {
    skip_buffered_rows_and_discard(3, &[]);
}

fn skip_buffered_rows_and_discard(count: usize, suffix_lengths: &[usize]) {
    let (prefix_sent, wait_for_prefix) = mpsc::channel();
    let (send_tail, wait_for_discard) = mpsc::channel();
    let (mut channel, server) = serve(false, move |socket, sequence| {
        let mut prefix = Vec::new();
        let mut packets = header(false);
        packets.extend([row(false, 3), row(false, 4), row(false, 5)]);
        for packet in packets {
            framing::write_message(&mut prefix, &packet, sequence, MAX_PACKET).unwrap();
        }
        socket.write_all(&prefix).unwrap();
        prefix_sent.send(()).unwrap();
        if wait_for_discard
            .recv_timeout(Duration::from_secs(3))
            .is_ok()
        {
            framing::write_message(socket, &row(false, 6), sequence, MAX_PACKET).unwrap();
            framing::write_message(socket, &end(false, false), sequence, MAX_PACKET).unwrap();
        }
    });

    let mut query = query(false, false, MAX_PACKET);
    let mut budget = budget();
    let mut controls = 0;
    assert!(matches!(
        next(&mut query, &mut channel, &mut budget, 10, &mut controls).unwrap(),
        StreamEvent::Header(_)
    ));
    assert!(query.at_stream_boundary());
    wait_for_prefix
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    assert!(matches!(
        query
            .advance_stream(&mut channel, &mut budget, NonZeroUsize::new(10).unwrap())
            .unwrap(),
        ControlStep::Control
    ));
    assert!(!query.at_stream_boundary());
    assert!(matches!(
        query
            .advance_stream_skip(&mut channel, &mut budget, &mut 0)
            .unwrap(),
        ControlStep::Ready(None)
    ));
    assert!(
        !query.at_stream_boundary(),
        "a zero skip preserves the control boundary"
    );

    let mut remaining = count;
    match query
        .advance_stream_skip(&mut channel, &mut budget, &mut remaining)
        .unwrap()
    {
        ControlStep::Ready(Some(StreamEvent::Rows(rows))) => {
            assert!(!suffix_lengths.is_empty());
            assert_eq!(rows.row_count, suffix_lengths.len());
            for (index, &len) in suffix_lengths.iter().enumerate() {
                let bytes = rows.row(index).unwrap().raw(0).unwrap().unwrap().unwrap();
                assert_eq!(bytes, &b"xxxxxx"[..len]);
            }
        }
        ControlStep::Ready(None) => assert!(suffix_lengths.is_empty()),
        _ => panic!("the skip must complete within the collector's pending batch"),
    }
    assert_eq!(remaining, 0);
    assert!(query.at_stream_boundary());
    query.discard_current_rows().unwrap();
    send_tail.send(()).unwrap();

    let StreamEvent::End {
        tail,
        total_rows,
        completion,
        ..
    } = next(&mut query, &mut channel, &mut budget, 10, &mut controls).unwrap()
    else {
        panic!("discard must deliver the real End without another row batch");
    };
    assert!(tail.is_none());
    assert_eq!(total_rows, Some(4));
    assert_eq!(completion.warnings(), 3);
    assert_eq!(
        completion.status_flags(),
        StatusFlags::SERVER_STATUS_AUTOCOMMIT
    );
    assert!(query.at_stream_boundary());
    assert!(query.is_finished());
    assert_eq!(confirmed_rows(&mut query), 4);
    server.join().unwrap();
}

#[test]
fn stream_skip_keeps_control_yields_and_the_actual_eof_or_ok() {
    for legacy in [false, true] {
        let mut packets = header(legacy);
        packets.extend((0..600).map(|_| row(false, 1024)));
        packets.push(end(legacy, false));
        let (mut channel, server) = peer(false, packets);
        let mut query = query(false, legacy, 4096);
        let mut budget = budget();
        assert!(matches!(
            next(&mut query, &mut channel, &mut budget, 1, &mut 0).unwrap(),
            StreamEvent::Header(_)
        ));
        let mut remaining = 1;
        loop {
            match query
                .advance_stream_skip(&mut channel, &mut budget, &mut remaining)
                .unwrap()
            {
                ControlStep::Ready(None) => break,
                ControlStep::Control => assert!(!query.at_stream_boundary()),
                _ => panic!("expected to skip one freshly read row"),
            }
        }
        assert_eq!(remaining, 0);
        assert!(query.at_stream_boundary());
        remaining = 609;
        let mut controls = 0;
        loop {
            match query
                .advance_stream_skip(&mut channel, &mut budget, &mut remaining)
                .unwrap()
            {
                ControlStep::Ready(Some(StreamEvent::End {
                    tail,
                    total_rows,
                    completion,
                    ..
                })) => {
                    assert!(tail.is_none());
                    assert_eq!(total_rows, Some(600));
                    assert_eq!(completion.warnings(), 3);
                    break;
                }
                ControlStep::Control => {
                    assert!(!query.at_stream_boundary());
                    controls += 1;
                }
                _ => panic!("expected the true set terminator with ten rows left"),
            }
        }
        assert!(controls >= 2);
        assert_eq!(remaining, 10);
        assert!(query.at_stream_boundary());
        assert!(query.is_finished());
        assert_eq!(confirmed_rows(&mut query), 600);
        server.join().unwrap();
    }
}

#[test]
fn stream_skip_distinguishes_an_oversize_message_from_a_server_error() {
    for oversized in [false, true] {
        let mut packets = header(false);
        packets.push(row(false, 7));
        packets.push(if oversized {
            row(false, 12 * 1024)
        } else {
            b"\xff\x7a\x04#42S02stream skip failed".to_vec()
        });
        let (mut channel, server) = peer(false, packets);
        let mut query = query(false, false, 4096);
        let mut budget = budget();
        assert!(matches!(
            next(&mut query, &mut channel, &mut budget, 1, &mut 0).unwrap(),
            StreamEvent::Header(_)
        ));
        let mut remaining = 5;
        let error = loop {
            match query.advance_stream_skip(&mut channel, &mut budget, &mut remaining) {
                Err(error) => break error,
                Ok(ControlStep::Control) => (),
                _ => panic!("expected a terminal receive failure"),
            }
        };
        assert_eq!(remaining, 4);
        match error {
            QueryError::Channel(ChannelError::Wire(WireError::Memory(MemoryError::Result {
                required,
                limit,
            }))) if oversized => {
                assert_eq!(limit, 4096);
                assert!(required > limit);
            }
            QueryError::Result(ResultError::Server(error)) if !oversized => {
                assert_eq!(error.error_code(), 1146);
                assert_eq!(error.message_ref(), b"stream skip failed");
            }
            other => panic!("unexpected failure: {other:?}"),
        }
        assert_eq!(query.received_server_err(), !oversized);
        assert!(!query.at_stream_boundary());
        assert!(query.is_finished());
        assert!(query.take_confirmation().is_none());
        server.join().unwrap();
    }
}

#[test]
fn managed_stream_skip_consumes_only_the_requested_lookahead_rows() {
    use sqlaero_core::session::query::Managed;

    let mut packets = header(false);
    packets.extend([row(true, 7), row(true, 8), row(true, 9), end(false, false)]);
    let (mut channel, server) = peer(true, packets);
    let mut query = query(true, false, 4096).with_managed_outputs(1).unwrap();
    let mut budget = budget();
    while !channel.connected().unwrap() {
        channel.wait(Direction::Write, &mut budget).unwrap();
    }
    loop {
        match query
            .advance_managed_stream(&mut channel, &mut budget, NonZeroUsize::MIN)
            .unwrap()
        {
            ControlStep::Ready(Managed::Public(StreamEvent::Header(_))) => break,
            ControlStep::Control => (),
            _ => panic!("expected a published business header"),
        }
    }
    let mut remaining = 1;
    assert!(matches!(
        query
            .advance_stream_skip(&mut channel, &mut budget, &mut remaining)
            .unwrap(),
        ControlStep::Ready(None)
    ));
    assert_eq!(remaining, 0);
    assert!(query.at_stream_boundary());
    let ControlStep::Ready(Managed::Public(StreamEvent::Rows(rows))) = query
        .advance_managed_stream(&mut channel, &mut budget, NonZeroUsize::MIN)
        .unwrap()
    else {
        panic!("second lookahead row remains available");
    };
    assert_eq!(
        rows.row(0).unwrap().raw(0).unwrap().unwrap().unwrap(),
        &[b'x'; 8]
    );
    remaining = 2;
    loop {
        match query
            .advance_stream_skip(&mut channel, &mut budget, &mut remaining)
            .unwrap()
        {
            ControlStep::Ready(Some(StreamEvent::End {
                total_rows: Some(3),
                tail: None,
                ..
            })) => break,
            ControlStep::Control => (),
            _ => panic!("expected the real business terminator"),
        }
    }
    assert_eq!(remaining, 1);
    assert!(query.at_stream_boundary());
    assert!(query.is_finished());
    server.join().unwrap();
}
