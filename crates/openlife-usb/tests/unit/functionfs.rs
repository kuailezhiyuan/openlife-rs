use super::{
    bulk::{wait_closed, Outbox, OUTBOX_LIMIT},
    gadget::{force_peripheral_in, has_squatter_module},
    *,
};
use crate::arrivals::Arrivals;
use bytes::Bytes;
use openlife_proto::frame;
use tokio::io::AsyncWriteExt;

/// A reader holding a queue that can be filled the way the reading worker fills it.
fn fed(pieces: Vec<Vec<u8>>) -> Arrivals {
    let (tx, pieces_rx) = mpsc::channel(pieces.len().max(1));
    for piece in pieces {
        tx.try_send(Ok(piece)).expect("room for it");
    }
    drop(tx);
    Arrivals {
        pieces: pieces_rx,
        pending: Vec::new(),
        at: 0,
    }
}

fn test_bulk() -> (Bulk, Arc<Outbox>) {
    let (_, pieces_rx) = mpsc::channel(1);
    let (closed_tx, closed_rx) = watch::channel(false);
    let outbox = Arc::new(Outbox::new(closed_rx));
    let bulk = Bulk::pair(pieces_rx, outbox.clone(), closed_tx);
    (bulk, outbox)
}

fn message() -> Vec<u8> {
    frame::encode(frame::CMD, 0x0001_8001, 0, &[0x08, 0x03, 0x10, 0x00])
}

#[tokio::test]
async fn a_body_in_its_own_read_is_joined_to_its_header() {
    // A head unit writes the eight-byte outer header and then the message
    // as two transfers, so two reads. Where one read ends must not matter.
    let message = message();
    let mut reader = fed(vec![
        frame::outer_head(frame::CMD, message.len()).to_vec(),
        message.clone(),
    ]);

    let chunk = frame::read_chunk(&mut reader)
        .await
        .unwrap()
        .expect("a chunk");
    assert_eq!(chunk.channel, frame::CMD);
    assert_eq!(chunk.body, message);
}

#[tokio::test]
async fn a_header_is_taken_out_of_a_read_that_carries_more() {
    // The other half: whatever a read brought in and the caller did not
    // want stays for the read after it, rather than being dropped.
    let message = message();
    let mut both = frame::outer_head(frame::CMD, message.len()).to_vec();
    both.extend_from_slice(&message);
    let mut reader = fed(vec![both]);

    let chunk = frame::read_chunk(&mut reader)
        .await
        .unwrap()
        .expect("a chunk");
    assert_eq!(chunk.channel, frame::CMD);
    assert_eq!(chunk.body, message);
}

#[tokio::test]
async fn bulk_write_flush_and_drop_wake_outbox() {
    let (mut bulk, outbox) = test_bulk();

    let worker = tokio::spawn(async move {
        let mut received = Vec::new();
        loop {
            outbox.notify.notified().await;
            loop {
                let maybe_chunk = {
                    let mut state = outbox.state.lock().unwrap();
                    if let Some(chunk) = state.queued.pop_front() {
                        state.in_flight = true;
                        if let Some(waker) = state.space_waker.take() {
                            waker.wake();
                        }
                        Some(chunk)
                    } else if state.flush_requested {
                        state.in_flight = false;
                        state.flush_requested = false;
                        if let Some(waker) = state.flush_waker.take() {
                            waker.wake();
                        }
                        None
                    } else if state.closed {
                        return received;
                    } else {
                        break;
                    }
                };
                if let Some(chunk) = maybe_chunk {
                    received.push(chunk);
                }
            }
        }
    });

    bulk.write_all(b"hello").await.unwrap();
    bulk.write_all(b"world").await.unwrap();
    bulk.flush().await.unwrap();
    drop(bulk);

    let sent = worker.await.unwrap();
    assert_eq!(
        sent,
        vec![Bytes::from_static(b"hello"), Bytes::from_static(b"world")]
    );
}

#[tokio::test]
async fn outbox_preserves_raw_os_error_on_failure() {
    let (mut bulk, outbox) = test_bulk();

    outbox.fail(io::Error::from_raw_os_error(108));
    let err = bulk.write_all(b"frame").await.unwrap_err();
    assert_eq!(err.raw_os_error(), Some(108));
    let flush_err = bulk.flush().await.unwrap_err();
    assert_eq!(flush_err.raw_os_error(), Some(108));
}

#[test]
fn give_edge_enforces_switch_gap_debounce() {
    let edges = Mutex::new(None::<Instant>);
    assert!(give_edge(&edges), "first AOA_START triggers a replug edge");
    assert!(
        !give_edge(&edges),
        "repeated AOA_START inside SWITCH_GAP is suppressed"
    );

    // Backdate past SWITCH_GAP and verify the next edge is allowed again.
    *edges.lock().unwrap() = Instant::now().checked_sub(SWITCH_GAP + Duration::from_secs(1));
    assert!(
        give_edge(&edges),
        "AOA_START after SWITCH_GAP triggers a new edge"
    );
}

#[tokio::test]
async fn outbox_applies_backpressure_and_drop_signals_closed() {
    let (mut bulk, outbox) = test_bulk();
    let mut closed_rx = outbox.closed_rx.clone();

    for i in 0..OUTBOX_LIMIT {
        bulk.write_all(&[i as u8]).await.unwrap();
    }
    // Next write must wait (`Pending`) until tx_loop pops at least one chunk.
    let blocked = tokio::time::timeout(Duration::from_millis(20), bulk.write_all(b"extra")).await;
    assert!(blocked.is_err(), "outbox full should return Pending");

    let popped = {
        let mut state = outbox.state.lock().unwrap();
        let chunk = state.queued.pop_front().unwrap();
        if let Some(waker) = state.space_waker.take() {
            waker.wake();
        }
        chunk
    };
    assert_eq!(popped.as_ref(), &[0u8]);

    bulk.write_all(b"extra").await.unwrap();
    drop(bulk);
    wait_closed(&mut closed_rx).await;
    assert!(outbox.state.lock().unwrap().closed);
}

#[test]
fn board_helpers_detect_squatter_and_force_peripheral_mode() {
    assert!(!has_squatter_module("dwc2 12345 0 - Live 0x0\n"));
    assert!(has_squatter_module(
        "libcomposite 45056 1 usb_f_fs, Live 0x0\ng_mass_storage 16384 0 - Live 0x0\n"
    ));

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "openlife-usb-test-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _guard = TempDir(root.clone());

    let musb_parent = root.join("musb-hdrc.0.auto");
    let udc_target = musb_parent.join("udc/musb-hdrc.0.auto");
    let udc_dir = root.join("sys_class_udc");
    std::fs::create_dir_all(&udc_target).unwrap();
    std::fs::create_dir_all(&udc_dir).unwrap();
    std::fs::write(musb_parent.join("mode"), "(null)\n").unwrap();
    std::os::unix::fs::symlink(&udc_target, udc_dir.join("musb-hdrc.0.auto")).unwrap();

    force_peripheral_in(&udc_dir, std::ffi::OsStr::new("musb-hdrc.0.auto")).unwrap();
    assert_eq!(
        std::fs::read_to_string(musb_parent.join("mode")).unwrap(),
        "peripheral\n"
    );

    // Non-musb controllers without a `mode` attribute succeed as no-op.
    let plain_target = root.join("dwc3.0/udc/dwc3.0");
    std::fs::create_dir_all(&plain_target).unwrap();
    std::os::unix::fs::symlink(&plain_target, udc_dir.join("dwc3.0")).unwrap();
    force_peripheral_in(&udc_dir, std::ffi::OsStr::new("dwc3.0")).unwrap();
}
