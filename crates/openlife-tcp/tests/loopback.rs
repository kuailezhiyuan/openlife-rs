use openlife_proto::{
    frame::{self, Chunk, CMD, VIDEO},
    transport::{Receiver, Sender, Transport},
};
use openlife_tcp::{addresses, connect, default_addresses, Listeners, TcpReceiver, TcpSender};
use std::{
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    time::timeout,
};

const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const LIMIT: Duration = Duration::from_secs(3);
const SHORT: Duration = Duration::from_millis(50);

async fn listen() -> (Listeners, [SocketAddr; 7]) {
    let md = Listeners::bind(addresses(LOCAL, [0; 7])).await.unwrap();
    let addrs = md.local_addresses().unwrap();
    (md, addrs)
}

async fn raw_peer() -> (TcpReceiver, TcpSender, Vec<TcpStream>) {
    let (md, addrs) = listen().await;
    let dial = async {
        let mut peer = Vec::new();
        for (index, addr) in addrs.into_iter().enumerate() {
            let socket = TcpSocket::new_v4().unwrap();
            if index + 1 == VIDEO as usize {
                socket.set_recv_buffer_size(4096).unwrap();
            }
            peer.push(socket.connect(addr).await.unwrap());
        }
        peer
    };
    let (connection, peer) = tokio::join!(md.accept(LIMIT), dial);
    let (rx, tx) = connection.unwrap().split();
    (rx, tx, peer)
}

fn message(channel: u32) -> Chunk {
    Chunk {
        channel,
        body: frame::encode(channel, channel << 16 | 1, 42, &[1, 2, 3]),
    }
}

async fn exchange(md: Listeners) {
    let addrs = md.local_addresses().unwrap();
    let (md, hu) = tokio::try_join!(md.accept(LIMIT), connect(addrs, LIMIT)).unwrap();
    let (mut mr, mut mt) = md.split();
    let (mut hr, mut ht) = hu.split();
    for channel in 1..=7 {
        let sent = message(channel);
        ht.send(sent.clone()).await.unwrap();
        let got = mr.recv().await.unwrap().unwrap();
        assert_eq!((got.channel, &got.body), (channel, &sent.body));
        mt.send(got).await.unwrap();
        let echo = hr.recv().await.unwrap().unwrap();
        assert_eq!((echo.channel, echo.body), (channel, sent.body));
    }
}

#[tokio::test]
async fn both_roles_use_all_seven_channels() {
    assert_eq!(
        default_addresses(LOCAL).map(|a| a.port()),
        [7240, 8240, 9240, 9241, 9242, 9340, 9440]
    );
    timeout(LIMIT, exchange(listen().await.0)).await.unwrap();
}

#[tokio::test]
async fn only_inner_headers_on_wire_and_fragmented_reads_stay_in_sync() {
    timeout(LIMIT, async {
        let (mut rx, mut tx, mut peer) = raw_peer().await;
        let cmd = [0, 3, 0, 0, 0, 1, 0, 1, 1, 2, 3];
        let video = [0, 0, 0, 3, 0, 0, 0, 42, 0, 2, 0, 1, 1, 2, 3];
        for (channel, expected) in [(CMD, &cmd[..]), (VIDEO, &video[..])] {
            tx.send(message(channel)).await.unwrap();
            let mut buf = vec![0; expected.len()];
            peer[channel as usize - 1]
                .read_exact(&mut buf)
                .await
                .unwrap();
            assert_eq!(buf, expected);
        }
        peer[1].write_all(&video[..5]).await.unwrap();
        peer[0].write_all(&cmd).await.unwrap();
        assert_eq!(rx.recv().await.unwrap().unwrap().body, cmd);
        peer[1]
            .write_all(&[&video[5..], &video].concat())
            .await
            .unwrap();
        for _ in 0..2 {
            assert_eq!(rx.recv().await.unwrap().unwrap().body, video);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stalled_video_reports_backpressure_and_control_still_round_trips() {
    timeout(LIMIT, async {
        let (mut rx, mut tx, mut peer) = raw_peer().await;
        let video = Chunk {
            channel: VIDEO,
            body: frame::encode(VIDEO, 0x20001, 1, &vec![0xa5; 600 * 1024]),
        };
        // Observe the first bytes without consuming them. Fill the queue
        // behind a writer waiting on the small video receive window.
        tx.send(video.clone()).await.unwrap();
        assert_eq!(peer[1].peek(&mut [0]).await.unwrap(), 1);
        loop {
            match tx.send(video.clone()).await {
                Ok(()) => tokio::time::sleep(Duration::from_millis(5)).await,
                Err(e) => {
                    assert_eq!(e.kind(), ErrorKind::WouldBlock);
                    break;
                }
            }
        }
        let cmd = message(CMD);
        tx.send(cmd.clone()).await.unwrap();
        let mut bytes = vec![0; cmd.body.len()];
        peer[0].read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, cmd.body);
        peer[0].write_all(&bytes).await.unwrap();
        assert_eq!(rx.recv().await.unwrap().unwrap().body, bytes);
        assert_eq!(
            tx.send(video).await.unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        peer[6].shutdown().await.unwrap();
        assert!(rx.recv().await.unwrap().is_none());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn eof_on_each_socket_stops_the_group_without_polling_recv() {
    timeout(LIMIT, async {
        for index in 0..7 {
            let (mut rx, mut tx, mut peer) = raw_peer().await;
            peer[index].shutdown().await.unwrap();
            for socket in &mut peer {
                assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
            }
            assert!(rx.recv().await.unwrap().is_none());
            assert_eq!(
                tx.send(message(CMD)).await.unwrap_err().kind(),
                ErrorKind::BrokenPipe
            );
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn invalid_outbound_is_rejected_and_truncated_input_ends_the_group() {
    timeout(LIMIT, async {
        let (mut rx, mut tx, mut peer) = raw_peer().await;
        let mut bad = message(CMD);
        bad.body.pop();
        assert_eq!(
            tx.send(bad).await.unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        tx.send(message(CMD)).await.unwrap();
        let mut bytes = [0; 11];
        peer[0].read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes.as_slice(), message(CMD).body);
        peer[4].write_all(&message(5).body[..13]).await.unwrap();
        peer[4].shutdown().await.unwrap();
        let error = rx.recv().await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
        assert!(error.to_string().contains("channel 5"));
        assert_eq!(peer[0].read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn timeout_and_cancellation_release_partial_sessions_for_retry() {
    timeout(LIMIT, async {
        let (md, addrs) = listen().await;
        let mut attempt = Box::pin(md.accept(SHORT));
        // No deadline runs while the first socket is still absent.
        assert!(timeout(SHORT * 2, &mut attempt).await.is_err());
        let mut first = TcpStream::connect(addrs[6]).await.unwrap();
        assert!(matches!(attempt.await, Err(e) if e.kind() == ErrorKind::TimedOut));
        assert_eq!(first.read(&mut [0]).await.unwrap(), 0);
        drop(first);

        let md = Listeners::bind(addrs).await.unwrap();
        let mut first = TcpStream::connect(addrs[3]).await.unwrap();
        assert!(timeout(SHORT, md.accept(LIMIT)).await.is_err());
        assert_eq!(first.read(&mut [0]).await.unwrap(), 0);
        drop(first);
        exchange(Listeners::bind(addrs).await.unwrap()).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn hu_dial_failure_closes_other_connections() {
    timeout(LIMIT, async {
        let listener = TcpListener::bind(SocketAddr::new(LOCAL, 0)).await.unwrap();
        let mut addrs = [listener.local_addr().unwrap(); 7];
        // A bound, non-listening port can refuse or time out, depending on OS.
        let reserved = TcpSocket::new_v4().unwrap();
        reserved.bind(SocketAddr::new(LOCAL, 0)).unwrap();
        addrs[6] = reserved.local_addr().unwrap();
        let error = connect(addrs, SHORT)
            .await
            .err()
            .expect("incomplete HU connection");
        assert!(
            matches!(
                error.kind(),
                ErrorKind::ConnectionRefused | ErrorKind::TimedOut
            ),
            "{error}"
        );
        let (mut pending, _) = listener.accept().await.unwrap();
        assert_eq!(pending.read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn dropping_a_receiver_disconnects_both_roles_and_allows_rebind() {
    timeout(LIMIT, async {
        let (md, addrs) = listen().await;
        let (md, hu) = tokio::try_join!(md.accept(LIMIT), connect(addrs, LIMIT)).unwrap();
        let (mr, mut mt) = md.split();
        let (mut hr, _ht) = hu.split();
        drop(mr);
        assert!(hr.recv().await.unwrap().is_none());
        assert_eq!(
            mt.send(message(CMD)).await.unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
        exchange(Listeners::bind(addrs).await.unwrap()).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn full_receive_queue_cannot_hold_the_other_lanes_open_forever() {
    timeout(Duration::from_secs(5), async {
        let (mut rx, _tx, mut peer) = raw_peer().await;
        let frame = message(VIDEO).body;
        peer[1].write_all(&frame.repeat(3)).await.unwrap();
        peer[1].shutdown().await.unwrap();
        // With no local consumer, the reader stalls on the third frame.
        // All sockets must still close, including the unrelated CMD lane.
        assert_eq!(peer[0].read(&mut [0]).await.unwrap(), 0);
        for _ in 0..2 {
            assert_eq!(rx.recv().await.unwrap().unwrap().body, frame);
        }
        assert_eq!(rx.recv().await.unwrap_err().kind(), ErrorKind::TimedOut);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn wheelplay_empty_heartbeat_on_cmd_keeps_the_session_open() {
    timeout(LIMIT, async {
        let (mut rx, _tx, mut peer) = raw_peer().await;
        let heartbeat = [0, 0, 0, 0, 0, 2, 0, 2];
        let version = [0, 4, 0, 0, 0, 1, 0x80, 1, 8, 3, 16, 0];
        peer[0].write_all(&heartbeat).await.unwrap();
        peer[0].write_all(&version).await.unwrap();
        assert_eq!(rx.recv().await.unwrap().unwrap().body, heartbeat);
        assert_eq!(rx.recv().await.unwrap().unwrap().body, version);
        for invalid in [
            frame::encode(CMD, 0x20002, 0, &[1]),
            frame::encode(CMD, 0x20001, 0, &[]),
        ] {
            assert_eq!(
                frame::read_inner(&mut invalid.as_slice(), CMD)
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidData
            );
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn staged_connect_waits_for_delayed_video_and_secondary_ports() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let cmd_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let cmd_addr = cmd_listener.local_addr().unwrap();

    // Reserve ports for VIDEO and secondary channels, then bind them after CMD exchanges a byte.
    let mut deferred_addrs = [cmd_addr; 7];
    for slot in &mut deferred_addrs[1..] {
        let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        *slot = probe.local_addr().unwrap();
        drop(probe);
    }

    let server = tokio::spawn(async move {
        let (mut cmd_sock, _) = cmd_listener.accept().await.unwrap();
        let mut ping = [0u8; 4];
        cmd_sock.read_exact(&mut ping).await.unwrap();
        assert_eq!(&ping, b"PING");
        cmd_sock.write_all(b"PONG").await.unwrap();

        let mut listeners = Vec::with_capacity(6);
        for addr in &deferred_addrs[1..] {
            listeners.push(TcpListener::bind(*addr).await.unwrap());
        }
        let mut accepted = Vec::with_capacity(6);
        for listener in listeners {
            let (sock, _) = listener.accept().await.unwrap();
            accepted.push(sock);
        }
        (cmd_sock, accepted)
    });

    let conn = openlife_tcp::connect_cmd_then(
        deferred_addrs,
        Duration::from_secs(2),
        Duration::from_millis(10),
        |mut cmd| async move {
            cmd.write_all(b"PING").await?;
            let mut pong = [0u8; 4];
            cmd.read_exact(&mut pong).await?;
            assert_eq!(&pong, b"PONG");
            Ok(cmd)
        },
    )
    .await
    .unwrap();

    let (_cmd, _rest) = server.await.unwrap();
    drop(conn);
}

#[tokio::test]
async fn staged_connect_retries_delayed_cmd_and_media_ports() {
    let mut deferred_addrs = [SocketAddr::new(LOCAL, 0); 7];
    for slot in &mut deferred_addrs {
        let probe = TcpListener::bind((LOCAL, 0)).await.unwrap();
        *slot = probe.local_addr().unwrap();
        drop(probe);
    }

    let server = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let cmd_listener = TcpListener::bind(deferred_addrs[0]).await.unwrap();
        let (cmd_sock, _) = cmd_listener.accept().await.unwrap();

        tokio::time::sleep(Duration::from_millis(30)).await;
        let mut listeners = Vec::with_capacity(6);
        for addr in &deferred_addrs[1..] {
            listeners.push(TcpListener::bind(*addr).await.unwrap());
        }
        let mut accepted = Vec::with_capacity(6);
        for listener in listeners {
            let (sock, _) = listener.accept().await.unwrap();
            accepted.push(sock);
        }
        (cmd_sock, accepted)
    });

    let conn = openlife_tcp::connect_staged(
        deferred_addrs,
        Duration::from_secs(2),
        Duration::from_millis(10),
    )
    .await
    .unwrap();

    let (_cmd, _rest) = server.await.unwrap();
    drop(conn);
}
