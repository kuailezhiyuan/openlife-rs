use super::*;
use openlife_proto::transport::Receiver;
use std::sync::Mutex;

fn command(size: usize) -> Chunk {
    Chunk {
        channel: frame::CMD,
        body: frame::encode(frame::CMD, 0x18001, 0, &vec![7; size]),
    }
}

#[tokio::test]
async fn split_header_coalesced_frames_and_disconnect() {
    let chunk = command(5);
    let mut wire = Vec::new();
    for _ in 0..2 {
        frame::write_chunk(&mut wire, chunk.channel, &chunk.body)
            .await
            .unwrap();
    }
    let rest = wire.split_off(3);
    let mut parts = [
        Ok(wire),
        Err(io::Error::new(io::ErrorKind::TimedOut, "idle")),
        Ok(Vec::new()),
        Ok(rest),
    ]
    .into_iter();
    let read = move |buf: &mut [u8]| -> io::Result<usize> {
        assert_eq!(buf.len(), 65536);
        let part = parts
            .next()
            .ok_or_else(|| io::Error::other(rusb::Error::NoDevice))??;
        buf[..part.len()].copy_from_slice(&part);
        Ok(part.len())
    };
    let (mut rx, _tx) = aoa_transport(read, |_: &[u8]| unreachable!(), false).split();
    for _ in 0..2 {
        let received = rx.recv().await.unwrap().unwrap();
        assert_eq!(received.channel, chunk.channel);
        assert_eq!(received.body, chunk.body);
    }
    assert_eq!(
        rx.recv()
            .await
            .unwrap_err()
            .get_ref()
            .unwrap()
            .downcast_ref::<rusb::Error>(),
        Some(&rusb::Error::NoDevice)
    );
}

#[tokio::test]
async fn confirms_all_short_writes_and_stops_after_failure() {
    let chunk = command(40000);
    let mut expected = Vec::new();
    frame::write_chunk(&mut expected, chunk.channel, &chunk.body)
        .await
        .unwrap();
    let total = expected.len();
    let written = Arc::new(Mutex::new(Vec::new()));
    let sink = written.clone();
    let write = move |bytes: &[u8]| -> io::Result<usize> {
        assert!(bytes.len() <= 16384);
        let mut sink = sink.lock().unwrap();
        if sink.len() == total {
            return Ok(0);
        }
        let n = bytes.len().min(4000);
        sink.extend_from_slice(&bytes[..n]);
        Ok(n)
    };
    let (_rx, mut tx) = aoa_transport(
        |_: &mut [u8]| Err(io::Error::other(rusb::Error::NoDevice)),
        write,
        false,
    )
    .split();
    tx.send_confirmed(chunk).await.unwrap();
    assert_eq!(*written.lock().unwrap(), expected);
    assert_eq!(
        tx.send_confirmed(command(1)).await.unwrap_err().kind(),
        io::ErrorKind::WriteZero
    );
    assert_eq!(
        tx.send(command(1)).await.unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
}

#[tokio::test]
async fn sends_aoa_exit_frame_on_graceful_drop() {
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let done_tx = Arc::new(Mutex::new(Some(done_tx)));
    let written = Arc::new(Mutex::new(Vec::new()));
    let sink = written.clone();
    let write = move |bytes: &[u8]| -> io::Result<usize> {
        let mut sink = sink.lock().unwrap();
        sink.extend_from_slice(bytes);
        if sink.ends_with(&aoa::EXIT_FRAME) {
            if let Some(tx) = done_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
        Ok(bytes.len())
    };
    let (_rx, mut tx) = aoa_transport(
        |_: &mut [u8]| Err(io::Error::other(rusb::Error::NoDevice)),
        write,
        true,
    )
    .split();
    tx.send_confirmed(command(1)).await.unwrap();
    drop(tx);
    tokio::time::timeout(Duration::from_secs(1), done_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(written.lock().unwrap().ends_with(&aoa::EXIT_FRAME));
}

#[tokio::test]
async fn writes_outer_header_separately_from_small_body() {
    let chunk = command(4);
    let writes = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let sink = writes.clone();
    let write = move |bytes: &[u8]| -> io::Result<usize> {
        sink.lock().unwrap().push(bytes.to_vec());
        Ok(bytes.len())
    };
    let (_rx, mut tx) = aoa_transport(
        |_: &mut [u8]| Err(io::Error::other(rusb::Error::NoDevice)),
        write,
        false,
    )
    .split();
    tx.send_confirmed(chunk.clone()).await.unwrap();
    let writes = writes.lock().unwrap();
    assert_eq!(writes.len(), 2);
    assert_eq!(
        writes[0],
        frame::outer_head(chunk.channel, chunk.body.len())
    );
    assert_eq!(writes[1], chunk.body);
}
