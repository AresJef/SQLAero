//! Loopback-only dual transport and deadline contracts.
use sqlaero_core::transport::deadline::{Direction, IoBudget, TimeoutKind};
use sqlaero_core::transport::socket::{Transport, TransportError};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}
fn budget() -> IoBudget {
    IoBudget::new(
        TimeoutKind::Operation,
        Some(Duration::from_secs(3)),
        None,
        None,
    )
}

#[test]
fn async_deadlines_preserve_all_origins_and_unlimited_waits() {
    let mut unlimited = IoBudget::new(TimeoutKind::Operation, None, None, None);
    assert_eq!(unlimited.async_wait_duration(Direction::Read), Ok(None));
    assert_eq!(
        unlimited.wait_duration(Direction::Read),
        Ok(Duration::from_millis(100))
    );
    for kind in [
        TimeoutKind::Connect,
        TimeoutKind::PoolAcquire,
        TimeoutKind::Operation,
    ] {
        let mut expired = IoBudget::new(kind, Some(Duration::ZERO), None, None);
        assert_eq!(expired.async_wait_duration(Direction::Read), Err(kind));
    }
    for (direction, kind) in [
        (Direction::Read, TimeoutKind::Read),
        (Direction::Write, TimeoutKind::Write),
    ] {
        let mut expired = IoBudget::new(
            TimeoutKind::Operation,
            None,
            Some(Duration::ZERO),
            Some(Duration::ZERO),
        );
        assert_eq!(expired.async_wait_duration(direction), Err(kind));
        assert!(budget().async_wait_duration(direction).unwrap().unwrap() > Duration::from_secs(1));
    }
}
#[test]
fn async_tcp_mode_checks_timeout_and_detached_failure_isolation() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let rt = runtime();
    let (mut bad, mut good, mut peer) = rt.block_on(async {
        let sync = Transport::tcp(addr).unwrap();
        let _sync_peer = listener.accept().unwrap();
        assert!(
            sync.wait_async(Direction::Read, &mut budget())
                .await
                .is_err()
        );
        let mut bad = Transport::tcp_async(addr, None).await.unwrap();
        let _bad_peer = listener.accept().unwrap();
        let mut good = Transport::tcp_async(addr, Some(10)).await.unwrap();
        let (peer, _) = listener.accept().unwrap();
        assert!(good.wait(Direction::Write, &mut budget()).is_err());
        let mut timeout = IoBudget::new(
            TimeoutKind::Operation,
            None,
            Some(Duration::from_millis(5)),
            None,
        );
        assert!(matches!(
            good.wait_async(Direction::Read, &mut timeout).await,
            Err(TransportError::Timeout(TimeoutKind::Read))
        ));
        good.detach_to_std().unwrap();
        bad.detach_to_std().unwrap();
        (bad, good, peer)
    });
    assert!(bad.reattach_tokio().is_err());
    peer.write_all(b"ok").unwrap();
    rt.block_on(async {
        assert!(bad.reattach_tokio().is_err());
        good.reattach_tokio().unwrap();
        good.wait_async(Direction::Read, &mut budget())
            .await
            .unwrap();
        let mut buf = [0; 2];
        good.io(&mut budget()).read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ok");
        good.wait_async(Direction::Write, &mut budget())
            .await
            .unwrap();
        good.io(&mut budget()).write_all(b"hi").unwrap();
        peer.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hi");
    });
}
#[cfg(unix)]
#[path = "common/cleanup.rs"]
mod cleanup;
#[cfg(unix)]
#[test]
fn async_unix_survives_detach_and_reattach() {
    use std::os::unix::net::UnixListener;
    let path = std::env::temp_dir().join(format!("sql-async-{}.sock", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    let cleanup = cleanup::Cleanup::new(|| std::fs::remove_file(&path));
    runtime().block_on(async {
        let mut client = Transport::unix_async(&path).await.unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        cleanup.remove();
        client.detach_to_std().unwrap();
        peer.write_all(b"u").unwrap();
        client.reattach_tokio().unwrap();
        client
            .wait_async(Direction::Read, &mut budget())
            .await
            .unwrap();
        let mut data = [0];
        client.io(&mut budget()).read_exact(&mut data).unwrap();
        assert_eq!(data, [b'u']);
    });
}

fn row(peer: &mut std::net::TcpStream, values: &[Option<&str>]) {
    use mysql_common::{constants::ColumnType, packets::Column, proto::MySerialize};
    use sqlaero_core::protocol::framing::{Sequence, write_message};
    let mut seq = Sequence::new(1);
    let mut send = |payload: &[u8]| write_message(peer, payload, &mut seq, 65536).unwrap();
    send(&[u8::try_from(values.len()).unwrap()]);
    let mut column = Vec::new();
    Column::new(ColumnType::MYSQL_TYPE_VAR_STRING)
        .with_column_length(255)
        .serialize(&mut column);
    let mut data = Vec::new();
    for value in values {
        send(&column);
        if let Some(text) = value {
            data.push(u8::try_from(text.len()).unwrap());
            data.extend_from_slice(text.as_bytes());
        } else {
            data.push(0xfb)
        }
    }
    send(&data);
    send(&[0xfe, 0, 0, 2, 0, 0, 0, 0]);
}

#[test]
fn async_login_session_confirmation_and_pool_ping() {
    use mysql_common::constants::CapabilityFlags as Flags;
    use sqlaero_core::protocol::framing::{Sequence, read_message, write_message};
    use sqlaero_core::session::{
        connect::{ConnectParams, Endpoint, Establish},
        initialize::{Options, PoolCommand, SessionSetup},
        shared::Connection,
    };
    use sqlaero_core::transport::asynchronous::{AsyncBlockingGate, CancelGate};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let encoding = sqlaero_core::charset::resolve(None, None).unwrap();
    let collation = encoding.collation.name;
    let server = std::thread::spawn(move || {
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let flags = (Flags::CLIENT_PROTOCOL_41
            | Flags::CLIENT_SECURE_CONNECTION
            | Flags::CLIENT_PLUGIN_AUTH
            | Flags::CLIENT_SESSION_TRACK
            | Flags::CLIENT_DEPRECATE_EOF)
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
        let ok = [0, 0, 0, 2, 0, 0, 0, 0];
        write_message(&mut peer, &ok, &mut seq, 65536).unwrap();
        for (step, prefix) in [
            b"\x03SELECT @@SESSION.max_allowed_packet".as_slice(),
            b"\x03SET ",
            b"\x03SELECT @@SESSION.autocommit",
            b"\x0e",
        ]
        .into_iter()
        .enumerate()
        {
            let mut seq = Sequence::default();
            let request = read_message(&mut peer, &mut seq, 65536).unwrap();
            assert!(request.as_slice().starts_with(prefix));
            match step {
                0 => row(&mut peer, &[Some("65536"), None]),
                2 => row(
                    &mut peer,
                    &[
                        "1", "+00:00", "", "utf8mb4", "utf8mb4", "utf8mb4", collation, "30", "60",
                        "600", "50", "65536", "*", "1", "1",
                    ]
                    .map(Some),
                ),
                _ => write_message(&mut peer, &ok, &mut seq, 65536).unwrap(),
            }
        }
    });
    runtime().block_on(async {
        let params = ConnectParams {
            endpoint: Endpoint::Tcp {
                host: "127.0.0.1".into(),
                port,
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
        };
        let gate = AsyncBlockingGate::new(16);
        let cancel = CancelGate::default();
        let job = Establish::new_async(params, budget(), &gate, &cancel)
            .await
            .unwrap();
        let options = Options {
            encoding,
            autocommit: true,
            sql_mode: None,
            server_timeouts: [None, None, None, None],
            result_memory_limit: 1 << 20,
        };
        let ready = SessionSetup::new(job, options)
            .advance_async(&gate, &cancel)
            .await
            .unwrap();
        assert_eq!(ready.transport.metadata.connection_id, 9);
        assert_eq!(ready.confirmed.server_timeouts, [30, 60, 600, 50]);
        let connection = Connection::new(ready);
        let mut physical = connection
            .try_close_command()
            .unwrap()
            .take_physical()
            .unwrap()
            .unwrap()
            .value;
        let mut ping = PoolCommand::ping(physical.wire(), 65536).unwrap();
        ping.advance_async(&mut physical, &mut budget(), &gate, &cancel)
            .await
            .unwrap();
    });
    server.join().unwrap();
}
