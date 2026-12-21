use super::*;
use crate::session::initialize::Confirmed;
use crate::session::state::{Baseline, CheckoutChange};
use crate::transport::compression::Algorithm;
use crate::transport::deadline::{Direction, TimeoutKind};
use crate::transport::socket::Transport;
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
fn pending<F: Future>(mut future: std::pin::Pin<&mut F>) {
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
            b"\x16SELECT 1".to_vec(),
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
        file.write_all(&vec![7; 65536 + 123]).unwrap();
        drop(file);
        let source = Source::open_async(path.clone(), &mut budget(), &gate, &CancelGate::default())
            .await
            .unwrap();
        std::fs::remove_file(path).unwrap();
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
