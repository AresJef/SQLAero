use super::*;
use crate::session::initialize::Confirmed;
use crate::session::state::{Baseline, CheckoutChange};
use crate::transport::compression::Algorithm;
use crate::transport::deadline::{Direction, TimeoutKind};
use crate::transport::socket::Transport;
use crate::transport::tls::cleanup;
use mysql_common::constants::StatusFlags;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicUsize;
use std::task::{Context, Waker};
use std::time::Duration;

fn run(f: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}
fn budget() -> IoBudget {
    IoBudget::new(
        TimeoutKind::Operation,
        Some(Duration::from_secs(5)),
        None,
        None,
    )
}
fn query(sql: &[u8]) -> Query {
    Query::new(
        sql.to_vec(),
        CapabilityFlags::CLIENT_PROTOCOL_41,
        1 << 20,
        1 << 20,
        1 << 22,
    )
    .unwrap()
}
async fn pair() -> (Arc<Connection>, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let transport = Transport::tcp_async(listener.local_addr().unwrap(), None)
        .await
        .unwrap();
    transport
        .wait_async(Direction::Write, &mut budget())
        .await
        .unwrap();
    let (peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let connection = super::super::tests::connection_with_channel(Channel::new(transport, false));
    *connection.facts.lock().unwrap() = Facts::from_handshake(
        Confirmed {
            status: StatusFlags::empty(),
            database: None,
            time_zone: "+00:00".into(),
            sql_mode: String::new(),
            encoding: crate::charset::resolve(None, None).unwrap(),
            server_timeouts: [1; 4],
            server_packet_limit: 1024,
        },
        &connection.metadata,
        Some(Baseline::freeze(StatusFlags::empty(), None, false).unwrap()),
    );
    (connection, peer)
}
fn ticket(count: &Arc<AtomicUsize>, expected: bool) -> Option<OperationSettlement> {
    let count = count.clone();
    Some(Box::new(move |restored| {
        assert_eq!(expected, restored);
        assert_eq!(count.fetch_add(1, Ordering::SeqCst), 0);
    }))
}
fn pending<F: Future + Send>(mut future: std::pin::Pin<&mut F>) {
    assert!(
        future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
}
const OK: &[u8] = &[7, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0];

#[test]
fn async_h2_sent_cancel_releases_before_future_drop_and_rejects_conflict() {
    run(async {
        let (connection, mut peer) = pair().await;
        let count = Arc::new(AtomicUsize::new(0));
        let mut lease = connection.try_owned(ticket(&count, false)).unwrap();
        let slot = lease.slot();
        let gate = AsyncBlockingGate::new(16);
        let mut request = query(b"\x03SET @x=1");
        let mut budget = budget();
        let mut future = Box::pin(async move {
            lease
                .query_async(&mut request, &mut budget, &gate, &[])
                .await
        });
        fn transferable<T: Send + 'static>(_: &T) {}
        transferable(&future);
        pending(future.as_mut());
        pending(future.as_mut());
        pending(future.as_mut());
        let mut bytes = [0; 13];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes[4..], b"\x03SET @x=1");
        assert!(matches!(connection.try_owned(None), Err(AccessError::Busy)));
        assert_eq!(
            connection.facts.lock().unwrap().checkout_change(),
            CheckoutChange::Changed
        );
        slot.cancel();
        assert!(connection.is_closed());
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        drop(future);
        slot.cancel();
        assert_eq!(count.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn async_h3_prewrite_observation_stream_and_deferred_close_restore() {
    run(async {
        let (connection, mut peer) = pair().await;
        let gate = AsyncBlockingGate::new(16);
        assert!(connection.defer_statement(17));
        assert!(connection.defer_statement(42));
        for cut in 0..3 {
            let count = Arc::new(AtomicUsize::new(0));
            let mut lease = connection.try_owned(ticket(&count, true)).unwrap();
            let slot = lease.slot();
            let mut future = Box::pin(async move {
                match cut {
                    0 => {
                        lease.release_async(&mut budget()).await.unwrap();
                    }
                    1 => {
                        lease
                            .query_async(
                                &mut query(b"\x03SET @x=1"),
                                &mut budget(),
                                &AsyncBlockingGate::new(16),
                                &[],
                            )
                            .await
                            .unwrap();
                    }
                    _ => {
                        lease
                            .stream_async(
                                &mut query(b"\x03SELECT 1").with_streaming().unwrap(),
                                &mut budget(),
                                &AsyncBlockingGate::new(16),
                                std::num::NonZeroUsize::MIN,
                            )
                            .await
                            .unwrap();
                    }
                }
            });
            pending(future.as_mut());
            slot.step(|op| {
                assert!(!op.sent && op.wire.owner.is_none());
                match cut {
                    0 => assert_eq!(op.commit.deferred, Some((1, 42))),
                    1 => assert_eq!(op.commit.dirty, Some(true)),
                    _ => assert!(op.commit.stream.is_some()),
                }
                Ok(())
            })
            .unwrap();
            slot.cancel();
            assert_eq!(count.load(Ordering::SeqCst), 1);
            assert_eq!(
                connection.facts.lock().unwrap().checkout_change(),
                CheckoutChange::Clean
            );
            assert_eq!(
                connection.statement_releases.lock().unwrap().pending,
                [17, 42]
            );
            assert!(
                connection
                    .try_command()
                    .unwrap()
                    .info()
                    .unwrap()
                    .owner
                    .is_none()
            );
            drop(future);
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
        let mut lease = connection.try_owned(None).unwrap();
        assert_eq!(lease.release_async(&mut budget()).await.unwrap(), Some(42));
        assert_eq!(lease.release_async(&mut budget()).await.unwrap(), Some(17));
        assert_eq!(
            connection
                .statement_releases
                .lock()
                .unwrap()
                .pending
                .capacity(),
            0
        );
        peer.write_all(OK).unwrap();
        lease
            .query_async(&mut query(b"\x03SELECT 1"), &mut budget(), &gate, &[])
            .await
            .unwrap();
        assert!(lease.finish().unwrap().is_none());
        let mut bytes = [0; 31];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(
            &bytes[..18],
            &[5, 0, 0, 0, 25, 42, 0, 0, 0, 5, 0, 0, 0, 25, 17, 0, 0, 0]
        );
        assert_eq!(&bytes[22..], b"\x03SELECT 1");
    });
}

#[test]
fn async_h3_compressed_acceptance_without_socket_progress_retires() {
    run(async {
        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            let (connection, mut peer) = pair().await;
            let mut lease = connection.try_owned(None).unwrap();
            let slot = lease.slot();
            slot.step(|op| {
                let channel = &mut op.wire.channel;
                channel.enable_compression(algorithm, 3)?;
                channel.detach_to_std()?;
                channel.reattach_tokio()?;
                Ok(())
            })
            .unwrap();
            let mut future = Box::pin(async move {
                lease
                    .query_async(
                        &mut query(b"\x03SET @x=1"),
                        &mut budget(),
                        &AsyncBlockingGate::new(16),
                        &[],
                    )
                    .await
            });
            pending(future.as_mut());
            pending(future.as_mut());
            slot.step(|op| {
                assert!(op.sent && op.wire.owner.is_some());
                Ok(())
            })
            .unwrap();
            assert_eq!(
                connection.facts.lock().unwrap().checkout_change(),
                CheckoutChange::Changed
            );
            peer.set_nonblocking(true).unwrap();
            assert_eq!(
                peer.read(&mut [0]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            slot.cancel();
            assert!(connection.is_closed());
            assert!(matches!(
                connection.try_owned(None),
                Err(AccessError::Closed)
            ));
        }
    });
}

#[test]
fn async_h3_paused_stream_resume_is_already_sent() {
    use crate::protocol::framing::{Sequence, write_message};
    use mysql_common::{constants::ColumnType, packets::Column, proto::MySerialize};
    run(async {
        let (connection, mut peer) = pair().await;
        let mut column = Vec::new();
        Column::new(ColumnType::MYSQL_TYPE_VAR_STRING)
            .with_column_length(128)
            .serialize(&mut column);
        let mut seq = Sequence::new(1);
        for data in [&[1][..], &column] {
            write_message(&mut peer, data, &mut seq, 1024).unwrap()
        }
        let mut job = Query::new(
            b"\x03SELECT 1".to_vec(),
            CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
            1024,
            1024,
            65536,
        )
        .unwrap()
        .with_streaming()
        .unwrap();
        let mut lease = connection.try_owned(None).unwrap();
        let event = lease
            .stream_async(
                &mut job,
                &mut budget(),
                &AsyncBlockingGate::new(16),
                std::num::NonZeroUsize::MIN,
            )
            .await
            .unwrap();
        assert!(matches!(event, crate::result::text::StreamEvent::Header(_)));
        let owner = lease.finish().unwrap().unwrap();
        assert!(matches!(connection.try_owned(None), Err(AccessError::Busy)));
        let count = Arc::new(AtomicUsize::new(0));
        connection.detach_to_std().unwrap();
        connection.reattach_tokio().unwrap();
        let resumed = owner.resume_owned(ticket(&count, false)).unwrap();
        resumed.slot().cancel();
        assert!(connection.is_closed());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(matches!(owner.resume_owned(None), Err(AccessError::Closed)));
        drop(resumed);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn async_compressed_roundtrip_and_quit() {
    run(async {
        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            let (connection, mut peer) = pair().await;
            let mut lease = connection.try_owned(None).unwrap();
            lease
                .slot
                .step(|op| {
                    op.wire.channel.enable_compression(algorithm, 3)?;
                    Ok(())
                })
                .unwrap();
            peer.write_all(&[11, 0, 0, 1, 0, 0, 0]).unwrap();
            peer.write_all(OK).unwrap();
            lease
                .query_async(
                    &mut query(b"\x03SELECT 1"),
                    &mut budget(),
                    &AsyncBlockingGate::new(16),
                    &[],
                )
                .await
                .unwrap();
            lease.close_async(&mut budget()).await.unwrap();
            let mut bytes = [0; 32];
            peer.read_exact(&mut bytes).unwrap();
            assert_eq!(&bytes[..11], &[13, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0]);
            assert_eq!(&bytes[11..20], b"\x03SELECT 1");
            assert_eq!(&bytes[20..], &[5, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1]);
            assert!(connection.is_closed());
        }
    });
}

#[test]
fn async_short_step_handoff_settles_outside_lock() {
    run(async {
        let (connection, _peer) = pair().await;
        let count = Arc::new(AtomicUsize::new(0));
        let lease = connection.try_owned(ticket(&count, true)).unwrap();
        let slot = lease.slot();
        let other = slot.clone();
        assert!(
            slot.step(|_| {
                std::thread::spawn(move || other.cancel()).join().unwrap();
                assert_eq!(count.load(Ordering::SeqCst), 0);
                Ok(())
            })
            .is_err()
        );
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(connection.try_owned(None).is_ok());
        drop(lease);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn async_local_file_chunks_and_prepared_exchange() {
    use crate::protocol::framing::{Sequence, read_message, write_message};
    use crate::protocol::local_infile::Source;
    run(async {
        let (connection, mut peer) = pair().await;
        let gate = AsyncBlockingGate::new(16);
        let mut lease = connection.try_owned(None).unwrap();
        let server = std::thread::spawn(move || {
            let mut seq = Sequence::default();
            assert_eq!(
                read_message(&mut peer, &mut seq, 1024).unwrap().as_slice(),
                b"\x16SELECT 1"
            );
            write_message(
                &mut peer,
                &[0, 17, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                &mut seq,
                1024,
            )
            .unwrap();
            let mut seq = Sequence::default();
            assert_eq!(
                read_message(&mut peer, &mut seq, 1024).unwrap().as_slice(),
                b"\x03LOAD"
            );
            write_message(&mut peer, b"\xfbignored", &mut seq, 1024).unwrap();
            for size in [65536, 123, 0] {
                let bytes = read_message(&mut peer, &mut seq, 1 << 20).unwrap();
                assert_eq!(bytes.as_slice(), vec![7; size]);
            }
            write_message(&mut peer, &OK[4..], &mut seq, 1024).unwrap();
        });
        let mut prepare = Prepare::new(
            std::sync::Arc::new(b"\x16SELECT 1".to_vec()),
            CapabilityFlags::CLIENT_PROTOCOL_41,
            1024,
            1024,
            65536,
            crate::memory::Pool::new(65536),
        )
        .unwrap();
        assert_eq!(
            lease
                .prepare_async(&mut prepare, &mut budget())
                .await
                .unwrap()
                .id,
            17
        );
        let path = std::env::temp_dir().join(format!("sqlaero-async-{}", std::process::id()));
        let mut file = std::fs::File::create_new(&path).unwrap();
        let cleanup = cleanup::Cleanup::new(|| std::fs::remove_file(&path));
        file.write_all(&vec![7; 65536 + 123]).unwrap();
        drop(file);
        let source = Source::open_async(path.clone(), &mut budget(), &gate, &CancelGate::default())
            .await
            .unwrap();
        cleanup.remove();
        let mut job = Query::new(
            b"\x03LOAD".to_vec(),
            CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_LOCAL_FILES,
            1 << 20,
            1024,
            1 << 20,
        )
        .unwrap()
        .with_local_infile(source)
        .unwrap();
        lease
            .query_async(&mut job, &mut budget(), &gate, &[])
            .await
            .unwrap();
        assert!(job.local_progress().unwrap().eof_flushed);
        lease.finish().unwrap();
        server.join().unwrap();
    });
}

fn server_config() -> Arc<rustls::ServerConfig> {
    use crate::transport::tls;
    use aws_lc_rs::{
        encoding::{AsDer, Pkcs8V1Der},
        rsa::KeySize,
        signature::{KeyPair, RsaKeyPair},
    };
    // REQUIRED verifies the handshake signature without chain validation. Use
    // an ephemeral signing key with the existing public diagnostic certificate.
    let key = RsaKeyPair::generate(KeySize::Rsa2048).unwrap();
    let private: Pkcs8V1Der<'_> = key.as_der().unwrap();
    let chain = tls::certificates(include_bytes!(
        "../../../tests/fixtures/tls-diagnostics/rich.pem"
    ))
    .unwrap();
    let mut der = chain[0].as_ref().to_vec();
    let (_, parsed) = x509_parser::parse_x509_certificate(&der).unwrap();
    let original = parsed.public_key().subject_public_key.data.as_ref();
    let offset = der
        .windows(original.len())
        .position(|bytes| bytes == original)
        .unwrap();
    let end = offset + original.len();
    der[offset..end].copy_from_slice(key.public_key().as_ref());
    Arc::new(
        rustls::ServerConfig::builder_with_provider(tls::provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![der.into()],
                rustls_pki_types::PrivatePkcs8KeyDer::from(private.as_ref().to_vec()).into(),
            )
            .unwrap(),
    )
}

#[test]
fn async_tls_handshake_offload_and_h3_before_flush() {
    use crate::transport::tls::{self, CaMode, Mode, Version};
    let config = server_config();
    let blocking = Arc::new(AtomicUsize::new(0));
    let started = blocking.clone();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .on_thread_start(move || {
            started.fetch_add(1, Ordering::SeqCst);
        })
        .build()
        .unwrap()
        .block_on(async {
            let (connection, mut peer) = pair().await;
            let server = std::thread::spawn(move || {
                let mut tls = rustls::ServerConnection::new(config).unwrap();
                while tls.is_handshaking() {
                    tls.complete_io(&mut peer).unwrap();
                }
                peer
            });
            let mut wire = connection.wire.lock().unwrap().take().unwrap();
            let channel = &mut wire.channel;
            let mut deadline = budget();
            let gate = AsyncBlockingGate::new(16);
            let cancel = CancelGate::default();
            channel
                .start_tls(
                    tls::client_config(
                        Mode::Required,
                        Version::Tls13,
                        None,
                        CaMode::Replace,
                        None,
                        None,
                    )
                    .unwrap()
                    .unwrap(),
                    "localhost".try_into().unwrap(),
                )
                .unwrap();
            while matches!(
                channel
                    .until_control(&mut deadline, Channel::handshake_step)
                    .unwrap(),
                ControlStep::Control
            ) {
                channel
                    .resume_async(&mut deadline, &gate, &cancel)
                    .await
                    .unwrap();
            }
            assert!(blocking.load(Ordering::SeqCst) > 0);
            let mut peer = server.join().unwrap();
            channel.detach_to_std().unwrap();
            channel.reattach_tokio().unwrap();
            assert!(channel.tls_session().is_some());
            *connection.wire.lock().unwrap() = Some(wire);
            let mut lease = connection.try_owned(None).unwrap();
            let slot = lease.slot();
            let mut future = Box::pin(async move {
                lease
                    .query_async(&mut query(b"\x03SET @x=1"), &mut deadline, &gate, &[])
                    .await
            });
            pending(future.as_mut());
            pending(future.as_mut());
            slot.step(|op| {
                assert!(op.sent && op.wire.channel.tls_session().unwrap().wants_write());
                Ok(())
            })
            .unwrap();
            peer.set_nonblocking(true).unwrap();
            assert_eq!(
                peer.read(&mut [0]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            slot.cancel();
            assert!(connection.is_closed());
            assert_eq!(
                connection.facts.lock().unwrap().checkout_change(),
                CheckoutChange::Changed
            );
        });
}

#[test]
fn async_prefetched_response_survives_detach_and_managed_delivery() {
    run(async {
        let (connection, mut peer) = pair().await;
        let gate = AsyncBlockingGate::new(16);
        peer.write_all(&[OK, OK].concat()).unwrap();
        let mut lease = connection.try_owned(None).unwrap();
        lease
            .query_async(&mut query(b"\x03SELECT 1"), &mut budget(), &gate, &[])
            .await
            .unwrap();
        lease.finish().unwrap();
        connection.detach_to_std().unwrap();
        assert!(connection.try_owned(None).is_err());
        connection.reattach_tokio().unwrap();
        let mut lease = connection.try_owned(None).unwrap();
        let mut job = query(&[0x17, 1, 0, 0, 0, 0, 1, 0, 0, 0])
            .with_managed_outputs(1)
            .unwrap();
        let event = lease
            .managed_async(&mut job, &mut budget(), &gate)
            .await
            .unwrap();
        assert!(matches!(
            event,
            crate::session::query::Managed::Public(Response::Command(_))
        ));
        lease.finish().unwrap();
    });
}

#[test]
fn async_cancel_before_next_write_retains_the_confirmed_prefix() {
    run(async {
        let (connection, mut peer) = pair().await;
        let count = Arc::new(AtomicUsize::new(0));
        let initial = connection.try_owned(ticket(&count, true));
        assert!(initial.is_ok());
        let Ok(mut lease) = initial else {
            return;
        };
        let sent = Arc::new(AtomicBool::new(false));
        assert!(lease.observe_target(sent.clone()).is_ok());
        assert_eq!(lease.with_cache(|cache| cache.handles()).ok(), Some(0));
        assert!(!sent.load(Ordering::Acquire));
        assert!(peer.write_all(OK).is_ok());
        assert!(
            lease
                .query_async(
                    &mut query(b"\x03SET @x=1"),
                    &mut budget(),
                    &AsyncBlockingGate::new(16),
                    &[],
                )
                .await
                .is_ok()
        );
        assert!(sent.load(Ordering::Acquire));
        assert!(lease.stage_next_command().is_ok());
        let unsent = Arc::new(AtomicBool::new(false));
        assert!(lease.observe_target(unsent.clone()).is_ok());
        assert!(matches!(connection.try_owned(None), Err(AccessError::Busy)));
        lease.slot().cancel();
        assert!(!unsent.load(Ordering::Acquire));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(connection.try_owned(None).is_ok());
        assert!(
            connection
                .facts
                .lock()
                .is_ok_and(|facts| facts.checkout_change() == CheckoutChange::Changed)
        );
    });
}

#[test]
fn async_private_cleanup_prevents_reuse_between_requests() {
    run(async {
        let (connection, _peer) = pair().await;
        let initial = connection.try_owned(None);
        assert!(initial.is_ok());
        let Ok(mut lease) = initial else {
            return;
        };
        let pending = Arc::new(AtomicBool::new(false));
        assert!(lease.guard_cleanup(pending.clone()).is_ok());
        pending.store(true, Ordering::Release);
        lease.slot().cancel();
        assert!(connection.is_closed());
    });
}

#[test]
fn async_late_cancellation_cannot_claim_completed_lease() {
    run(async {
        let (connection, mut peer) = pair().await;
        let count = Arc::new(AtomicUsize::new(0));
        let mut lease = connection.try_owned(ticket(&count, true)).unwrap();
        let slot = lease.slot();
        peer.write_all(OK).unwrap();
        lease
            .query_async(
                &mut query(b"\x03SET @x=1"),
                &mut budget(),
                &AsyncBlockingGate::new(16),
                &[],
            )
            .await
            .unwrap();
        lease.finish().unwrap();
        let next = connection.try_owned(None).unwrap();
        slot.cancel();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(matches!(connection.try_owned(None), Err(AccessError::Busy)));
        assert_eq!(
            connection.facts.lock().unwrap().checkout_change(),
            CheckoutChange::Changed
        );
        next.slot().cancel();
        assert!(!connection.is_closed());
        assert_eq!(
            connection.facts.lock().unwrap().checkout_change(),
            CheckoutChange::Changed
        );
    });
}
#[test]
fn async_managed_output_and_skip() {
    use crate::protocol::framing::{Sequence, write_message};
    use crate::result::text::{RowBatch, StreamEvent};
    use crate::session::query::Managed;
    use mysql_common::constants::ColumnType;
    use mysql_common::proto::MySerialize;
    use std::num::NonZeroUsize;
    fn request() -> Vec<u8> {
        vec![0x17, 1, 0, 0, 0, 0, 1, 0, 0, 0]
    }
    fn row(value: i64) -> Vec<u8> {
        let mut bytes = vec![0, 0];
        bytes.extend_from_slice(&value.to_le_bytes());
        bytes
    }
    fn end(status: StatusFlags, legacy: bool) -> Vec<u8> {
        let flags = status.bits().to_le_bytes();
        if legacy {
            vec![0xfe, 0, 0, flags[0], flags[1]]
        } else {
            vec![0xfe, 0, 0, flags[0], flags[1], 0, 0]
        }
    }
    fn set(values: &[i64], output: bool, legacy: bool) -> Vec<Vec<u8>> {
        let status =
            StatusFlags::SERVER_STATUS_AUTOCOMMIT | StatusFlags::SERVER_MORE_RESULTS_EXISTS;
        let output_status = status | StatusFlags::SERVER_PS_OUT_PARAMS;
        let mut column = Vec::new();
        mysql_common::packets::Column::new(ColumnType::MYSQL_TYPE_LONGLONG)
            .with_name(b"same_name")
            .serialize(&mut column);
        let mut packets = vec![vec![1], column];
        if legacy {
            packets.push(end(if output { output_status } else { status }, true));
        }
        packets.extend(values.iter().map(|value| row(*value)));
        packets.push(end(
            if output {
                if legacy {
                    StatusFlags::SERVER_STATUS_AUTOCOMMIT
                } else {
                    output_status
                }
            } else {
                status
            },
            legacy,
        ));
        packets
    }
    fn final_ok() -> Vec<u8> {
        vec![0, 0, 0, 2, 0, 0, 0]
    }
    fn value(rows: &RowBatch) -> i64 {
        assert_eq!(rows.row_count, 1);
        i64::from_le_bytes(
            rows.row(0)
                .unwrap()
                .raw(0)
                .unwrap()
                .unwrap()
                .unwrap()
                .try_into()
                .unwrap(),
        )
    }
    run(async {
        for legacy in [true, false] {
            for streaming in [true, false] {
                let (connection, mut peer) = pair().await;
                let mut packets = set(&[7], false, legacy);
                packets.extend(set(&[9], true, legacy));
                packets.push(final_ok());
                let mut seq = Sequence::new(1);
                for packet in packets {
                    write_message(&mut peer, &packet, &mut seq, 4096).unwrap();
                }
                let mut caps =
                    CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_PS_MULTI_RESULTS;
                if !legacy {
                    caps.insert(CapabilityFlags::CLIENT_DEPRECATE_EOF);
                }
                let mut job = Query::new(request(), caps, 4096, 4096, 1000000).unwrap();
                if streaming {
                    job = job.with_streaming().unwrap();
                }
                job = job.with_managed_outputs(1).unwrap();
                let gate = AsyncBlockingGate::new(16);
                let mut deadline = budget();
                let mut lease = connection.try_owned(None).unwrap();
                let mut counts = (0, 0, 0);
                loop {
                    if streaming {
                        match lease
                            .managed_stream_async(&mut job, &mut deadline, &gate, NonZeroUsize::MIN)
                            .await
                            .unwrap()
                        {
                            Managed::Public(StreamEvent::Header(_)) => {
                                counts.0 += 1;
                                let mut remaining = 1;
                                assert!(
                                    lease
                                        .skip_async(&mut job, &mut deadline, &gate, &mut remaining)
                                        .await
                                        .unwrap()
                                        .is_none()
                                );
                                assert_eq!(remaining, 0);
                            }
                            Managed::Public(StreamEvent::End { .. }) => counts.1 += 1,
                            Managed::InternalOutput { .. } => {
                                counts.2 += 1;
                                assert_eq!(value(&job.take_call_output().unwrap()), 9);
                            }
                            _ => panic!("unexpected row"),
                        }
                    } else {
                        match lease
                            .managed_async(&mut job, &mut deadline, &gate)
                            .await
                            .unwrap()
                        {
                            Managed::Public(Response::Rows(batch)) => {
                                counts.0 += 1;
                                counts.1 += 1;
                                assert_eq!(value(&batch), 7);
                            }
                            Managed::Public(Response::Command(_)) => counts.1 += 1,
                            Managed::InternalOutput { .. } => {
                                counts.2 += 1;
                                assert_eq!(value(&job.take_call_output().unwrap()), 9);
                            }
                            _ => panic!("unexpected response"),
                        }
                    }
                    let owner = lease.finish().unwrap();
                    if job.is_finished() {
                        assert!(owner.is_none());
                        break;
                    }
                    lease = owner.unwrap().resume_owned(None).unwrap();
                }
                assert_eq!(counts, (1, 2, 1));
                assert!(connection.try_owned(None).is_ok());
            }
        }
    });
}

#[test]
fn async_wouldblock_then_cancel() {
    run(async {
        for close in [false, true] {
            let (connection, mut peer) = pair().await;
            assert!(connection.defer_statement(99));
            connection.detach_to_std().unwrap();
            connection.reattach_tokio().unwrap();
            let mut lease = connection.try_owned(None).unwrap();
            let slot = lease.slot();
            let mut task = Box::pin(async move {
                if close {
                    lease.release_async(&mut budget()).await.unwrap();
                } else {
                    lease
                        .query_async(
                            &mut query(b"\x03SET @x=2"),
                            &mut budget(),
                            &AsyncBlockingGate::new(16),
                            &[],
                        )
                        .await
                        .unwrap();
                }
            });
            pending(task.as_mut());
            pending(task.as_mut());
            slot.cancel();
            assert!(!connection.is_closed());
            assert_eq!(
                connection.facts.lock().unwrap().checkout_change(),
                CheckoutChange::Clean
            );
            assert_eq!(connection.statement_releases.lock().unwrap().pending, [99]);
            assert!(connection.try_owned(None).is_ok());
            peer.set_nonblocking(true).unwrap();
            assert_eq!(
                peer.read(&mut [0]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    });
}

#[test]
fn async_prepare_cancel_while_facts_contended() {
    run(async {
        let (connection, mut peer) = pair().await;
        let count = Arc::new(AtomicUsize::new(0));
        let mut lease = connection.try_owned(ticket(&count, true)).unwrap();
        let slot = lease.slot();
        let mut task = Box::pin(async move {
            let mut job = Prepare::new(
                std::sync::Arc::new(b"\x16SELECT 1".to_vec()),
                CapabilityFlags::CLIENT_PROTOCOL_41,
                1024,
                1024,
                65536,
                crate::memory::Pool::new(65536),
            )
            .unwrap();
            lease.prepare_async(&mut job, &mut budget()).await
        });
        {
            let _facts = connection.facts.lock().unwrap();
            pending(task.as_mut());
            slot.cancel();
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
        assert!(task.await.is_err());
        assert!(connection.try_owned(None).is_ok());
        peer.set_nonblocking(true).unwrap();
        assert_eq!(
            peer.read(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    });
}

#[test]
fn async_dirty_commit_and_close_queue_contention_never_pin_slot() {
    run(async {
        for close in [false, true] {
            let (connection, mut peer) = pair().await;
            assert!(connection.defer_statement(7));
            let count = Arc::new(AtomicUsize::new(0));
            let mut lease = connection.try_owned(ticket(&count, true)).unwrap();
            let slot = lease.slot();
            let mut task = Box::pin(async move {
                if close {
                    lease.release_async(&mut budget()).await.map(|_| ())
                } else {
                    lease
                        .query_async(
                            &mut query(b"\x03SET @x=1"),
                            &mut budget(),
                            &AsyncBlockingGate::new(16),
                            &[],
                        )
                        .await
                        .map(|_| ())
                }
            });
            pending(task.as_mut());
            {
                let facts = connection.facts.lock().unwrap();
                let statements = connection.statement_releases.lock().unwrap();
                pending(task.as_mut());
                slot.cancel();
                assert_eq!(count.load(Ordering::SeqCst), 1);
                assert_eq!(facts.checkout_change(), CheckoutChange::Clean);
                assert_eq!(statements.pending, [7]);
            }
            assert!(task.await.is_err());
            peer.set_nonblocking(true).unwrap();
            assert_eq!(
                peer.read(&mut [0]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    });
}

#[test]
fn async_sent_set_cancellation_while_facts_locked() {
    run(async {
        let (connection, mut peer) = pair().await;
        let count = Arc::new(AtomicUsize::new(0));
        let mut lease = connection.try_owned(ticket(&count, false)).unwrap();
        let slot = lease.slot();
        let mut task = Box::pin(async move {
            lease
                .query_async(
                    &mut query(b"\x03SET @x=1"),
                    &mut budget(),
                    &AsyncBlockingGate::new(16),
                    &[],
                )
                .await
        });
        pending(task.as_mut());
        pending(task.as_mut());
        let mut request = [0; 13];
        peer.read_exact(&mut request).unwrap();
        assert_eq!(&request[4..], b"\x03SET @x=1");
        let facts = connection.facts.lock().unwrap();
        let _statements = connection.statement_releases.lock().unwrap();
        assert_eq!(facts.checkout_change(), CheckoutChange::Changed);
        pending(task.as_mut());
        slot.cancel();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        drop(task);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn async_pool_exchange_cancel_before_future_drop() {
    use crate::protocol::framing::{Sequence, read_message};
    use crate::session::initialize::{CONFIRM_FACTS_SQL, PoolCommand};
    run(async {
        for delivery in [false, true] {
            let (connection, mut peer) = pair().await;
            let mut physical = connection
                .try_close_command()
                .unwrap()
                .take_physical()
                .unwrap()
                .unwrap()
                .value;
            let count = Arc::new(AtomicUsize::new(0));
            let cancel = CancelGate::with_settlement(ticket(&count, false).unwrap());
            let gate = AsyncBlockingGate::new(16);
            let mut command = if delivery {
                PoolCommand::delivery(physical.wire(), 65536)
            } else {
                PoolCommand::ping(physical.wire(), 65536)
            }
            .unwrap();
            let mut deadline = budget();
            let mut task =
                Box::pin(command.advance_async(&mut physical, &mut deadline, &gate, &cancel));
            pending(task.as_mut());
            pending(task.as_mut());
            let packet = read_message(&mut peer, &mut Sequence::default(), 1024).unwrap();
            assert_eq!(
                packet.as_slice(),
                if delivery { CONFIRM_FACTS_SQL } else { &[14] }
            );
            cancel.cancel();
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            assert_eq!(count.load(Ordering::SeqCst), 1);
            drop(task);
            assert!(!physical.wire.channel.transport.attached());
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
    });
}

#[test]
fn async_first_write_reset_never_restores_not_sent() {
    run(async {
        for command in 0..3 {
            let (connection, peer) = pair().await;
            assert!(connection.defer_statement(9));
            socket2::SockRef::from(&peer)
                .set_linger(Some(Duration::ZERO))
                .unwrap();
            drop(peer);
            let wire = connection.wire.lock().unwrap().take().unwrap();
            wire.channel
                .transport
                .wait_async(Direction::Read, &mut budget())
                .await
                .unwrap();
            *connection.wire.lock().unwrap() = Some(wire);
            let count = Arc::new(AtomicUsize::new(0));
            let mut lease = connection.try_owned(ticket(&count, false)).unwrap();
            let err = match command {
                0 => {
                    let mut job = query(b"\x03SET @x=1");
                    let error = lease
                        .query_async(&mut job, &mut budget(), &AsyncBlockingGate::new(16), &[])
                        .await
                        .err()
                        .unwrap();
                    assert_eq!(job.progress(), RequestProgress::NotSent);
                    assert!(job.response_key.is_none());
                    error
                }
                1 => {
                    let mut job = Prepare::new(
                        std::sync::Arc::new(b"\x16SELECT 1".to_vec()),
                        CapabilityFlags::CLIENT_PROTOCOL_41,
                        1024,
                        1024,
                        65536,
                        crate::memory::Pool::new(65536),
                    )
                    .unwrap();
                    let error = lease
                        .prepare_async(&mut job, &mut budget())
                        .await
                        .err()
                        .unwrap();
                    assert_eq!(job.progress(), RequestProgress::NotSent);
                    error
                }
                _ => lease.release_async(&mut budget()).await.unwrap_err(),
            };
            let QueryError::Channel(ChannelError::Wire(WireError::Io(error))) = err else {
                panic!("unexpected write failure {err:?}");
            };
            use std::io::ErrorKind;
            assert!(matches!(
                error.kind(),
                ErrorKind::BrokenPipe
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::NotConnected
            ));
            assert_eq!(
                connection.facts.lock().unwrap().checkout_change(),
                CheckoutChange::Clean
            );
            assert_eq!(connection.statement_releases.lock().unwrap().pending, [9]);
            assert!(matches!(
                connection.try_owned(None),
                Err(AccessError::Closed)
            ));
            assert_eq!(count.load(Ordering::SeqCst), 1);
            drop(lease);
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
    });
}

#[test]
fn async_local_terminal_truncation_timeout_and_cancellation() {
    use crate::protocol::local_infile::{LocalError, Source, SourceKind};
    use crate::transport::socket::TransportError;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Failure {
        Truncated,
        Expired,
        CancelRead,
        CancelRequest,
        CancelPartial,
    }
    use Failure::*;
    runtime.block_on(async {
        #[derive(Clone, Copy, PartialEq)]
        enum Exit {
            Repoll,
            CancelThenDrop,
            DropOnly,
        }
        use Exit::*;
        for (case, exit) in [
            (Truncated, Repoll),
            (Expired, Repoll),
            (CancelRead, Repoll),
            (CancelRequest, Repoll),
            (CancelPartial, Repoll),
            (CancelRead, CancelThenDrop),
            (CancelRequest, CancelThenDrop),
            (CancelPartial, CancelThenDrop),
            (CancelRead, DropOnly),
            (CancelRequest, DropOnly),
            (CancelPartial, DropOnly),
        ] {
            let (connection, mut peer) = pair().await;
            let path = std::env::temp_dir().join(format!(
                "sqlaero-local-failure-{}-{case:?}",
                std::process::id()
            ));
            let mut file = std::fs::File::create_new(&path).unwrap();
            let cleanup = cleanup::Cleanup::new(|| std::fs::remove_file(&path));
            file.write_all(&[7; 123]).unwrap();
            let gate = AsyncBlockingGate::new(16);
            let source =
                Source::open_async(path.clone(), &mut budget(), &gate, &CancelGate::default())
                    .await
                    .unwrap();
            if case == Truncated {
                file.set_len(0).unwrap()
            }
            drop(file);
            cleanup.remove();
            let mut job = Query::new(
                b"\x03LOAD".to_vec(),
                CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_LOCAL_FILES,
                64,
                1024,
                1 << 20,
            )
            .unwrap()
            .with_local_infile(source)
            .unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let worker =
                tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(5)));
            if matches!(case, Truncated | CancelPartial) {
                tx.send(()).unwrap()
            }
            peer.write_all(&[1, 0, 0, 1, 0xfb]).unwrap();
            let wire = connection.wire.lock().unwrap().take().unwrap();
            wire.channel
                .transport
                .wait_async(Direction::Read, &mut budget())
                .await
                .unwrap();
            *connection.wire.lock().unwrap() = Some(wire);
            let count = Arc::new(AtomicUsize::new(0));
            let mut lease = connection.try_owned(ticket(&count, false)).unwrap();
            let slot = lease.slot();
            let mut deadline = if case == Expired {
                IoBudget::new(
                    TimeoutKind::Operation,
                    Some(Duration::from_millis(150)),
                    None,
                    None,
                )
            } else {
                budget()
            };
            let flushed = AtomicBool::new(false);
            let mut task = Box::pin(lease.advance_async(
                &mut job,
                &mut deadline,
                &gate,
                |job, channel, budget| {
                    let step = job.advance_with_data(channel, budget, &[]);
                    if job.local_progress().is_some_and(|p| p.flushed_bytes == 64) {
                        flushed.store(true, Ordering::Release);
                    }
                    step
                },
            ));
            if case == CancelPartial {
                std::future::poll_fn(|cx| {
                    assert!(task.as_mut().poll(cx).is_pending());
                    if flushed.load(Ordering::Acquire) {
                        std::task::Poll::Ready(())
                    } else {
                        std::task::Poll::Pending
                    }
                })
                .await;
            }
            if matches!(case, CancelRead | CancelRequest) {
                pending(task.as_mut());
                pending(task.as_mut());
                pending(task.as_mut());
                assert!(!gate.file_in_flight());
                if case == CancelRead {
                    pending(task.as_mut());
                    assert!(gate.file_in_flight());
                }
            }
            if matches!(case, CancelRead | CancelRequest | CancelPartial) && exit != DropOnly {
                slot.cancel();
                assert_eq!(count.load(Ordering::SeqCst), 1);
            }
            if exit != Repoll {
                drop(task);
                assert!(connection.is_closed());
                assert_eq!(count.load(Ordering::SeqCst), 1);
            } else {
                let error = task.await.err().unwrap();
                match (case, error) {
                    (Truncated, QueryError::Local(LocalError::Source(error))) => {
                        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof)
                    }
                    (
                        Expired,
                        QueryError::Local(LocalError::Channel(ChannelError::Transport(
                            TransportError::Timeout(kind),
                        ))),
                    ) => assert_eq!(kind, TimeoutKind::Operation),
                    (
                        CancelRead,
                        QueryError::Local(LocalError::Channel(ChannelError::Transport(
                            TransportError::Io(error),
                        ))),
                    )
                    | (
                        CancelRequest | CancelPartial,
                        QueryError::Channel(ChannelError::Transport(TransportError::Io(error))),
                    ) => assert_eq!(error.kind(), std::io::ErrorKind::Interrupted),
                    (case, error) => panic!("unexpected {case:?} failure {error:?}"),
                }
            }
            assert!(job.is_finished());
            let progress = job.local_progress().unwrap();
            assert_eq!(
                (progress.source, progress.source_length),
                (SourceKind::File, 123)
            );
            assert_eq!(
                (
                    progress.read_bytes,
                    progress.flushed_bytes,
                    progress.eof_flushed
                ),
                if case == CancelPartial {
                    (64, 64, false)
                } else {
                    (0, 0, false)
                }
            );
            assert!(
                lease
                    .query_async(&mut job, &mut deadline, &gate, &[])
                    .await
                    .is_err()
            );
            assert!(connection.is_closed());
            let mut request = [0; 9];
            peer.read_exact(&mut request).unwrap();
            assert_eq!(&request[4..], b"\x03LOAD");
            if case == CancelPartial {
                let mut packet = [0; 68];
                peer.read_exact(&mut packet).unwrap();
                assert_eq!(&packet[..4], &[64, 0, 0, 2]);
                assert_eq!(&packet[4..], &[7; 64]);
            }
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            if !matches!(case, Truncated | CancelPartial) {
                tx.send(()).unwrap()
            }
            worker.await.unwrap().unwrap();
            drop(lease);
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
    });
}

fn reset_options() -> crate::session::initialize::Options {
    use crate::session::initialize::Options;
    Options {
        encoding: crate::charset::resolve(None, None).unwrap(),
        autocommit: true,
        sql_mode: None,
        server_timeouts: [None, None, None, None],
        result_memory_limit: 65536,
    }
}

#[test]
fn async_reset_parks_descriptor_until_reclaimed() {
    use crate::session::initialize::SessionSetup;
    run(async {
        for first_poll in [false, true] {
            let (physical, mut peer) = physical_pair().await;
            let setup = SessionSetup::reset(physical, reset_options(), None, budget()).unwrap();
            let gate = AsyncBlockingGate::new(16);
            let count = Arc::new(AtomicUsize::new(0));
            let cancel = CancelGate::with_settlement(ticket(&count, false).unwrap());
            let mut task = Box::pin(setup.advance_async(&gate, &cancel));
            if first_poll {
                pending(task.as_mut());
                let mut request = [0; 5];
                peer.read_exact(&mut request).unwrap();
                assert_eq!(request, [1, 0, 0, 0, 0x1f]);
            }
            cancel.cancel();
            cancel.cancel();
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            assert_eq!(count.load(Ordering::SeqCst), 1);
            drop(task);
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
    });
}

#[test]
fn async_local_partial_read_retains_only_confirmed_prefix() {
    use crate::protocol::framing::{Sequence, read_message, write_message};
    use crate::protocol::local_infile::{LocalError, Source, SourceKind};
    run(async {
        let (connection, mut peer) = pair().await;
        let path =
            std::env::temp_dir().join(format!("sqlaero-partial-file-{}", std::process::id()));
        let mut file = std::fs::File::create_new(&path).unwrap();
        let cleanup = cleanup::Cleanup::new(|| std::fs::remove_file(&path));
        file.write_all(&[7; 123]).unwrap();
        let source = Source::open(&path).unwrap();
        file.set_len(50).unwrap();
        drop(file);
        cleanup.remove();
        let server = std::thread::spawn(move || {
            let mut seq = Sequence::default();
            assert_eq!(
                read_message(&mut peer, &mut seq, 1024).unwrap().as_slice(),
                b"\x03LOAD"
            );
            write_message(&mut peer, b"\xfbignored", &mut seq, 1024).unwrap();
            assert_eq!(
                read_message(&mut peer, &mut seq, 1024).unwrap().as_slice(),
                [7; 50]
            );
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        });
        let mut job = Query::new(
            b"\x03LOAD".to_vec(),
            CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_LOCAL_FILES,
            1024,
            1024,
            65536,
        )
        .unwrap()
        .with_local_infile(source)
        .unwrap();
        let mut lease = connection.try_owned(None).unwrap();
        let error = lease
            .query_async(&mut job, &mut budget(), &AsyncBlockingGate::new(16), &[])
            .await
            .err()
            .unwrap();
        assert!(
            matches!(error,QueryError::Local(LocalError::Source(e)) if e.kind()==std::io::ErrorKind::UnexpectedEof)
        );
        assert!(job.is_finished() && connection.is_closed());
        let progress = job.local_progress().unwrap();
        assert_eq!(
            (progress.source, progress.source_length),
            (SourceKind::File, 123)
        );
        assert_eq!(
            (
                progress.read_bytes,
                progress.flushed_bytes,
                progress.eof_flushed
            ),
            (50, 50, false)
        );
        server.join().unwrap();
    });
}

#[test]
fn async_ping_unpolled_cancel_or_discard() {
    use crate::session::initialize::PoolCommand;
    run(async {
        for cancel_first in [true, false] {
            let (connection, mut peer) = pair().await;
            let mut physical = connection
                .try_close_command()
                .unwrap()
                .take_physical()
                .unwrap()
                .unwrap()
                .value;
            let mut ping = PoolCommand::ping(physical.wire(), 65536).unwrap();
            let count = Arc::new(AtomicUsize::new(0));
            let cancel = CancelGate::with_settlement(ticket(&count, false).unwrap());
            let gate = AsyncBlockingGate::new(16);
            let mut deadline = budget();
            let task = ping.advance_async(&mut physical, &mut deadline, &gate, &cancel);
            if cancel_first {
                cancel.cancel();
                assert_eq!(count.load(Ordering::SeqCst), 1);
                assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            }
            drop(task);
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            cancel.cancel();
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
    });
}

#[test]
fn async_reclaimed_socket_defers_ticket_until_completion_decision() {
    use crate::transport::socket::TransportError;
    run(async {
        for cancelled in [true, false] {
            let (connection, mut peer) = pair().await;
            let mut wire = connection.wire.lock().unwrap().take().unwrap();
            let count = Arc::new(AtomicUsize::new(0));
            let cancel = CancelGate::with_settlement(ticket(&count, !cancelled).unwrap());
            let mut guard = cancel.guard();
            let parked = cancel.park(&mut wire.channel.transport).unwrap();
            wire.channel.transport = parked.reclaim(&cancel).unwrap();
            if cancelled {
                std::thread::scope(|scope| {
                    scope.spawn(|| cancel.cancel());
                });
                assert_eq!(count.load(Ordering::SeqCst), 0);
                assert!(
                    matches!(guard.finish(), Err(TransportError::Io(error)) if error.kind() == std::io::ErrorKind::Interrupted)
                );
                wire.channel.retire_async();
                assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            } else {
                guard.finish().unwrap();
                cancel.cancel();
                assert!(!cancel.cancelled());
            }
            drop(guard);
            cancel.cancel();
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
    });
}

#[test]
fn async_establish_cancel_before_dns_during_dns_and_after_dial() {
    use crate::session::connect::Establish;
    run(async {
        let gate = AsyncBlockingGate::new(16);
        #[derive(Clone, Copy)]
        enum Stage {
            Unpolled,
            Resolving,
            Dialed,
            Greeting,
        }
        use Stage::*;
        for stage in [Unpolled, Resolving, Dialed, Greeting] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let params = login_params(&listener);
            let count = Arc::new(AtomicUsize::new(0));
            let cancel = CancelGate::with_settlement(ticket(&count, false).unwrap());
            let mut dial = Box::pin(Establish::new_async(params, budget(), &gate, &cancel));
            if matches!(stage, Unpolled | Resolving) {
                if matches!(stage, Resolving) {
                    pending(dial.as_mut());
                }
                cancel.cancel();
                assert_eq!(count.load(Ordering::SeqCst), 1);
                drop(dial);
            } else {
                let job = dial.await.unwrap();
                let (mut peer, _) = listener.accept().unwrap();
                peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut auth = Box::pin(job.advance_async(&gate, &cancel));
                if matches!(stage, Greeting) {
                    pending(auth.as_mut());
                }
                cancel.cancel();
                assert_eq!(peer.read(&mut [0]).unwrap(), 0);
                assert_eq!(count.load(Ordering::SeqCst), 1);
                drop(auth);
            }
            cancel.cancel();
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
    });
}

#[test]
fn async_cancel_during_and_between_dial_polls_retires_before_ticket() {
    run(async {
        for during_poll in [true, false] {
            let (connection, mut peer) = pair().await;
            let wire = connection.wire.lock().unwrap().take().unwrap();
            let count = Arc::new(AtomicUsize::new(0));
            let calls = count.clone();
            let cancel = Arc::new(CancelGate::with_settlement(move |success| {
                assert!(!success);
                assert_eq!(peer.read(&mut [0]).unwrap(), 0);
                assert_eq!(calls.fetch_add(1, Ordering::SeqCst), 0);
            }));
            let guard = cancel.guard();
            let mut deadline = budget();
            let trigger = cancel.clone();
            let mut dial = Box::pin(cancel.dial(&mut deadline, async move {
                if during_poll {
                    trigger.cancel();
                }
                std::future::pending::<()>().await;
                Ok(wire.channel.transport)
            }));
            if during_poll {
                assert!(dial.as_mut().await.is_err());
            } else {
                pending(dial.as_mut());
                cancel.cancel();
            }
            assert_eq!(count.load(Ordering::SeqCst), 1);
            drop(dial);
            drop(guard);
            cancel.cancel();
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
    });
}

fn login_params(listener: &TcpListener) -> crate::session::connect::ConnectParams {
    use crate::session::connect::{ConnectParams, Endpoint};
    ConnectParams {
        endpoint: Endpoint::Tcp {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            keepalive: None,
        },
        user: "test".into(),
        password: Default::default(),
        database: None,
        compression: Default::default(),
        multi_statements: false,
        local_infile: false,
        tls: None,
        server_public_key: None,
        connect_timeout: None,
        read_timeout: None,
        write_timeout: None,
        max_send: 65536,
        max_receive: 65536,
    }
}

#[test]
fn async_tls_unpolled_drop_settles_failure() {
    use crate::transport::tls::{CaMode, Mode, TlsPolicy, Version};
    let policy = TlsPolicy::new(
        Some(Mode::Required),
        Version::Tls13,
        None,
        CaMode::Replace,
        None,
        None,
        None,
    )
    .unwrap();
    let gate = AsyncBlockingGate::new(16);
    let count = Arc::new(AtomicUsize::new(0));
    let cancel = CancelGate::with_settlement(ticket(&count, false).unwrap());
    let mut deadline = budget();
    let future = gate.resolve_tls(Arc::new(policy), false, &mut deadline, &cancel);
    drop(future);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    drop(cancel);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

async fn physical_pair() -> (Physical, TcpStream) {
    let (connection, peer) = pair().await;
    let physical = connection
        .try_close_command()
        .unwrap()
        .take_physical()
        .unwrap()
        .unwrap()
        .value;
    (physical, peer)
}

fn assert_interrupted(error: crate::session::initialize::InitializeError) {
    use crate::session::{connect::ConnectError, initialize::InitializeError};
    use crate::transport::socket::TransportError;
    assert!(
        matches!(&error, InitializeError::Connect(ConnectError::Channel(ChannelError::Transport(TransportError::Io(io)))) if io.kind() == std::io::ErrorKind::Interrupted),
        "{error:?}"
    );
}

fn read_ping(peer: &mut TcpStream) {
    let mut request = [0; 5];
    peer.read_exact(&mut request).unwrap();
    assert_eq!(request, [1, 0, 0, 0, 14]);
}

#[test]
fn async_default_cancel_between_commands_or_during_registration() {
    use crate::session::initialize::PoolCommand;
    run(async {
        let gate = AsyncBlockingGate::new(16);
        for race in [false, true] {
            let cancel = CancelGate::default();
            let (mut physical, mut peer) = physical_pair().await;
            peer.write_all(OK).unwrap();
            PoolCommand::ping(physical.wire(), 65536)
                .unwrap()
                .advance_async(&mut physical, &mut budget(), &gate, &cancel)
                .await
                .unwrap();
            read_ping(&mut peer);
            let mut ping = PoolCommand::ping(physical.wire(), 65536).unwrap();
            let mut deadline = budget();
            let barrier = std::sync::Barrier::new(2);
            let task = std::thread::scope(|scope| {
                if race {
                    scope.spawn(|| {
                        barrier.wait();
                        cancel.cancel();
                    });
                    barrier.wait();
                } else {
                    cancel.cancel();
                }
                ping.advance_async(&mut physical, &mut deadline, &gate, &cancel)
            });
            assert!(cancel.cancelled());
            let mut task = std::pin::pin!(task);
            let std::task::Poll::Ready(result) =
                task.as_mut().poll(&mut Context::from_waker(Waker::noop()))
            else {
                panic!("a cancelled command must finish on its first poll");
            };
            assert_interrupted(result.unwrap_err());
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            assert!(cancel.cancelled());
        }
    });
}

#[test]
fn async_default_reuse_after_failed_ping() {
    use crate::protocol::framing::WireError;
    use crate::result::text::ResultError;
    use crate::session::initialize::{InitializeError, PoolCommand};
    run(async {
        let gate = AsyncBlockingGate::new(16);
        let cancel = CancelGate::default();
        for malformed in [true, false] {
            let (mut physical, mut peer) = physical_pair().await;
            peer.write_all(if malformed { &[1, 0, 0, 1, 255] } else { OK })
                .unwrap();
            let result = PoolCommand::ping(physical.wire(), 65536)
                .unwrap()
                .advance_async(&mut physical, &mut budget(), &gate, &cancel)
                .await;
            read_ping(&mut peer);
            if malformed {
                let Err(InitializeError::Query(QueryError::Result(ResultError::Wire(
                    WireError::Decode(error),
                )))) = result
                else {
                    panic!("expected a truncated ERR packet, got {result:?}");
                };
                assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
                assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            } else {
                result.unwrap();
                assert!(physical.wire.channel.transport.attached());
            }
            assert!(!cancel.cancelled());
        }
    });
}

#[derive(Clone, Copy, Debug)]
enum TicketDriver {
    Ping,
    Reset,
    Login,
}

fn send_row(peer: &mut TcpStream, values: &[Option<&str>]) {
    use crate::protocol::framing::{Sequence, write_message};
    use mysql_common::{constants::ColumnType, packets::Column, proto::MySerialize};
    let mut seq = Sequence::new(1);
    let mut send = |payload: &[u8]| write_message(peer, payload, &mut seq, 65536).unwrap();
    send(&[u8::try_from(values.len()).unwrap()]);
    let mut column = Vec::new();
    Column::new(ColumnType::MYSQL_TYPE_VAR_STRING)
        .with_column_length(255)
        .serialize(&mut column);
    let mut row = Vec::new();
    for value in values {
        send(&column);
        if let Some(value) = value {
            row.push(u8::try_from(value.len()).unwrap());
            row.extend_from_slice(value.as_bytes());
        } else {
            row.push(0xfb);
        }
    }
    send(&row);
    send(&[0xfe, 0, 0, 2, 0, 0, 0]);
}

impl TicketDriver {
    fn receive_final_request(self, mut peer: TcpStream) -> TcpStream {
        use crate::protocol::framing::{Sequence, read_message, write_message};
        match self {
            Self::Ping => read_ping(&mut peer),
            Self::Reset => {
                for prefix in [
                    b"\x1f".as_slice(),
                    b"\x1b",
                    b"\x03SELECT @@SESSION.max_allowed_packet",
                    b"\x03SET ",
                    b"\x03SELECT @@SESSION.autocommit",
                ] {
                    let mut seq = Sequence::default();
                    let request = read_message(&mut peer, &mut seq, 65536).unwrap();
                    assert!(request.as_slice().starts_with(prefix));
                    match prefix {
                        b"\x03SELECT @@SESSION.max_allowed_packet" => {
                            send_row(&mut peer, &[Some("65536"), None])
                        }
                        b"\x03SELECT @@SESSION.autocommit" => break,
                        _ => peer.write_all(OK).unwrap(),
                    }
                }
            }
            Self::Login => {
                let flags = (CapabilityFlags::CLIENT_PROTOCOL_41
                    | CapabilityFlags::CLIENT_SECURE_CONNECTION
                    | CapabilityFlags::CLIENT_PLUGIN_AUTH
                    | CapabilityFlags::CLIENT_SESSION_TRACK
                    | CapabilityFlags::CLIENT_DEPRECATE_EOF)
                    .bits()
                    .to_le_bytes();
                let mut greeting = b"\x0a8.4.0\0\x09\0\0\0abcdefgh\0".to_vec();
                greeting.extend_from_slice(&[flags[0], flags[1], 45, 2, 0, flags[2], flags[3], 21]);
                greeting.extend_from_slice(&[0; 10]);
                greeting.extend_from_slice(b"ijklmnopqrst\0caching_sha2_password\0");
                let mut seq = Sequence::default();
                write_message(&mut peer, &greeting, &mut seq, 65536).unwrap();
                let login = read_message(&mut peer, &mut seq, 65536).unwrap();
                assert_eq!(&login.as_slice()[32..37], b"test\0");
            }
        }
        peer
    }

    fn reply(self, peer: &mut TcpStream) {
        match self {
            Self::Ping => peer.write_all(OK).unwrap(),
            Self::Login => peer
                .write_all(&[8, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0, 0])
                .unwrap(),
            Self::Reset => {
                let collation = crate::charset::resolve(None, None).unwrap().collation.name;
                send_row(
                    peer,
                    &[
                        "1", "+00:00", "", "utf8mb4", "utf8mb4", "utf8mb4", collation, "30", "60",
                        "600", "50", "65536", "*", "1", "1",
                    ]
                    .map(Some),
                );
            }
        }
    }
}

async fn race_delivery<
    T,
    E: Into<crate::session::initialize::InitializeError> + std::fmt::Debug,
>(
    driver: TicketDriver,
    round: usize,
    peer: TcpStream,
    cancel: &Arc<CancelGate>,
    ticket: std::sync::mpsc::Receiver<bool>,
    task: impl Future<Output = Result<T, E>> + Send,
) -> Option<T> {
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut server = tokio::task::spawn_blocking(move || driver.receive_final_request(peer));
    let mut task = Box::pin(task);
    let mut peer = std::future::poll_fn(|cx| {
        if let std::task::Poll::Ready(result) = task.as_mut().poll(cx) {
            panic!("{driver:?} finished before final reply: {:?}", result.err());
        }
        std::pin::Pin::new(&mut server).poll(cx)
    })
    .await
    .unwrap();
    assert_eq!(ticket.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
    driver.reply(&mut peer);
    tokio::task::yield_now().await;
    // Keep both deterministic orderings alongside the concurrent polls.
    let contender = match round {
        0 => {
            cancel.cancel();
            None
        }
        1 => None,
        _ => {
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let start = barrier.clone();
            let trigger = cancel.clone();
            let thread = std::thread::spawn(move || {
                start.wait();
                trigger.cancel();
            });
            barrier.wait();
            Some(thread)
        }
    };
    let result = task.await.map_err(Into::into);
    if let Some(thread) = contender {
        thread.join().unwrap();
    }
    cancel.cancel();
    let success = result.is_ok();
    if round < 2 {
        assert_eq!(
            success,
            round == 1,
            "{driver:?}: {:?}",
            result.as_ref().err()
        );
    }
    assert_eq!(cancel.cancelled(), !success);
    assert_eq!(ticket.try_recv().unwrap(), success);
    assert_eq!(
        ticket.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    );

    match result {
        Ok(value) => Some(value),
        Err(error) => {
            assert_interrupted(error);
            // Closing with an unread final reply may reset the TCP stream.
            match peer.read(&mut [0]) {
                Ok(0) => (),
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => (),
                other => panic!("unexpected peer state {other:?}"),
            }
            None
        }
    }
}

#[test]
fn async_ticketed_delivery_races_cancellation() {
    use crate::session::{
        connect::Establish,
        initialize::{PoolCommand, SessionSetup},
    };
    use TicketDriver::*;
    run(async {
        let gate = AsyncBlockingGate::new(16);
        for driver in [Ping, Reset, Login] {
            for round in 0..10 {
                let (tx, ticket) = std::sync::mpsc::channel();
                let cancel = Arc::new(CancelGate::with_settlement(move |success| {
                    tx.send(success).unwrap()
                }));
                match driver {
                    Ping => {
                        let (mut physical, peer) = physical_pair().await;
                        let mut ping = PoolCommand::ping(physical.wire(), 65536).unwrap();
                        let mut deadline = budget();
                        let task = ping.advance_async(&mut physical, &mut deadline, &gate, &cancel);
                        let result =
                            race_delivery(driver, round, peer, &cancel, ticket, task).await;
                        assert_eq!(physical.wire.channel.transport.attached(), result.is_some());
                    }
                    Reset => {
                        let (mut physical, peer) = physical_pair().await;
                        physical.wire.capabilities = CapabilityFlags::CLIENT_PROTOCOL_41
                            | CapabilityFlags::CLIENT_DEPRECATE_EOF;
                        let setup =
                            SessionSetup::reset(physical, reset_options(), None, budget()).unwrap();
                        let task = setup.advance_async(&gate, &cancel);
                        if let Some(ready) =
                            race_delivery(driver, round, peer, &cancel, ticket, task).await
                        {
                            assert_eq!(ready.confirmed.server_timeouts, [30, 60, 600, 50]);
                            assert!(ready.transport.channel.transport.attached());
                        }
                    }
                    Login => {
                        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                        let job =
                            Establish::new_async(login_params(&listener), budget(), &gate, &cancel)
                                .await
                                .unwrap();
                        let (peer, _) = listener.accept().unwrap();
                        let task = job.advance_async(&gate, &cancel);
                        if let Some(auth) =
                            race_delivery(driver, round, peer, &cancel, ticket, task).await
                        {
                            assert_eq!(auth.metadata.connection_id, 9);
                            assert!(auth.channel.transport.attached());
                        }
                    }
                }
            }
        }
    });
}

#[test]
fn driver_unwind_blocks_close_and_reuse_even_when_cancel_seals_first() {
    run(async {
        for sent in [false, true] {
            let (connection, _peer) = pair().await;
            let count = Arc::new(AtomicUsize::new(0));
            let lease = connection.try_owned(ticket(&count, false)).unwrap();
            let slot = lease.slot();
            slot.step(|operation| {
                operation.sent = sent;
                Ok(())
            })
            .unwrap();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                slot.drive(|| {
                    let _lease = lease;
                    std::thread::scope(|scope| {
                        scope.spawn(|| {
                            slot.cancel();
                            let expected = if sent {
                                AccessError::Closed
                            } else {
                                AccessError::Busy
                            };
                            assert_eq!(connection.try_close_command().err(), Some(expected));
                            assert_eq!(connection.try_owned(None).err(), Some(expected));
                        });
                    });
                    panic!("driver failure");
                });
            }));
            assert!(result.is_err());
            assert!(slot.failed() && connection.is_closed());
            assert_eq!(count.load(Ordering::SeqCst), 1);
            assert!(matches!(
                connection.try_owned(None),
                Err(AccessError::Closed)
            ));
        }
    });
}

#[test]
fn driver_drop_fault_after_finish_prevents_restoration() {
    struct Crash;
    impl Drop for Crash {
        fn drop(&mut self) {
            panic!("destructor failure");
        }
    }
    run(async {
        let (connection, _peer) = pair().await;
        let count = Arc::new(AtomicUsize::new(0));
        let lease = connection.try_owned(ticket(&count, false)).unwrap();
        let slot = lease.slot();
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            slot.drive(|| {
                let _crash = Crash;
                lease.finish().unwrap();
            });
        }));
        assert!(failed.is_err());
        assert!(slot.failed() && connection.is_closed());
        assert_eq!(count.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn unsent_driver_cancellation_restores_after_poll() {
    run(async {
        let (connection, _peer) = pair().await;
        let count = Arc::new(AtomicUsize::new(0));
        let lease = connection.try_owned(ticket(&count, true)).unwrap();
        let slot = lease.slot();
        slot.drive(|| {
            slot.cancel();
            assert_eq!(count.load(Ordering::SeqCst), 0);
        });
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(!slot.failed());
        connection.try_owned(None).unwrap().finish().unwrap();
        drop(lease);
    });
}

#[test]
fn command_observation_distinguishes_borrowed_wire_and_retained_response() {
    run(async {
        let (connection, _peer) = pair().await;
        assert_eq!(connection.observe_command(), Ok(()));
        let lease = connection.try_owned(None).unwrap();
        assert!(connection.wire.try_lock().unwrap().is_none());
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|threads| {
            let observer = threads.spawn(|| {
                start.wait();
                connection.observe_command()
            });
            start.wait();
            assert_eq!(observer.join().unwrap(), Err(AccessError::Busy));
        });
        lease.finish().unwrap();
        let mut command = connection.try_command().unwrap();
        assert_eq!(connection.observe_command(), Err(AccessError::Busy));
        let owner = connection.retain_command(&mut command).unwrap();
        drop(command);
        assert_eq!(connection.observe_command(), Err(AccessError::Busy));
        owner.resume().unwrap().finish_owned(&owner).unwrap();
        assert_eq!(connection.observe_command(), Ok(()));
    });
}

#[test]
fn observer_unlock_completes_missed_retirement_without_taking_pool_ticket() {
    run(async {
        for pooled in [false, true] {
            let (connection, mut peer) = pair().await;
            let observation = connection.observe_wire().unwrap();
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|threads| {
                let retiring = threads.spawn(|| {
                    start.wait();
                    if pooled {
                        let ticket = Arc::new(|_| panic!("idle marker must claim directly"));
                        let Claim::Claimed(session) = connection.destroy_on_finish(ticket) else {
                            panic!("observer must not reserve a permit");
                        };
                        assert!(session.is_some());
                    } else {
                        connection.retire();
                    }
                });
                start.wait();
                if pooled {
                    let deadline = std::time::Instant::now() + Duration::from_secs(10);
                    while !connection.is_closed() && std::time::Instant::now() < deadline {
                        std::thread::yield_now();
                    }
                    let closed_before_unlock = connection.is_closed();
                    drop(observation);
                    retiring.join().unwrap();
                    assert!(
                        closed_before_unlock,
                        "pool marker did not seal before wire unlock"
                    );
                } else {
                    retiring.join().unwrap();
                    assert!(observation.wire.is_some());
                    drop(observation);
                }
            });
            assert!(connection.wire.try_lock().unwrap().is_none());
            assert_eq!(connection.observe_command(), Err(AccessError::Closed));
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
    });
}

#[test]
fn observer_reports_wire_poison_before_permanent_closure() {
    run(async {
        let (connection, _peer) = pair().await;
        std::thread::scope(|threads| {
            let failed = threads.spawn(|| {
                let _wire = connection.wire.lock().unwrap();
                panic!("poison the protected wire");
            });
            assert!(failed.join().is_err());
        });
        assert_eq!(connection.observe_command(), Err(AccessError::Poisoned));
        assert_eq!(connection.observe_command(), Err(AccessError::Closed));
        assert!(connection.wire.try_lock().unwrap().is_none());
    });
}
