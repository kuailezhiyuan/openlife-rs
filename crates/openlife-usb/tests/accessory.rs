#![cfg(target_os = "linux")]

use openlife_proto::{
    frame::{self, Chunk, CMD, VIDEO},
    transport::{Receiver, Sender, Transport},
};
use openlife_usb::Accessory;
use std::{
    fs::File,
    io::{Read, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    time::Duration,
};

fn pair() -> (Accessory, UnixStream) {
    let (local, remote) = UnixStream::pair().unwrap();
    let fd = OwnedFd::from(local);
    (Accessory::from_file(File::from(fd)).unwrap(), remote)
}

// One exclusive accessory per process, including during cancellation.
#[tokio::test]
async fn duplex_partial_io_disconnect_and_reopen() {
    let (device, mut host) = pair();
    let (mut rx, mut tx) = device.split();
    let body = frame::encode(CMD, 0x18001, 0, &[8, 3]);
    let wire = [frame::outer_head(CMD, body.len()).as_slice(), &body].concat();
    host.write_all(&wire[..3]).unwrap();
    host.write_all(&[&wire[3..], &wire].concat()).unwrap();
    for _ in 0..2 {
        assert_eq!(rx.recv().await.unwrap().unwrap().body, body);
    }
    let video = frame::encode(VIDEO, 0x20001, 123, &vec![7; 512 * 1024]);
    let expected = [frame::outer_head(VIDEO, video.len()).as_slice(), &video].concat();
    let reader = std::thread::spawn(move || {
        let mut buf = vec![0; expected.len()];
        host.read_exact(&mut buf).unwrap();
        assert_eq!(buf, expected);
    });
    tx.send_confirmed(Chunk {
        channel: VIDEO,
        body: video,
    })
    .await
    .unwrap();
    reader.join().unwrap();
    assert!(rx.recv().await.unwrap().is_none());
    drop((rx, tx));

    // A non-reading host fills the socket. Cancellation must interrupt both
    // the blocked writer and the reader even when a peer keeps its FD open.
    let (device, _host) = pair();
    let (rx, mut tx) = device.split();
    let sending = async {
        loop {
            let body = frame::encode(VIDEO, 0x20001, 0, &vec![1; 512 * 1024]);
            tx.send(Chunk {
                channel: VIDEO,
                body,
            })
            .await
            .unwrap();
        }
    };
    assert!(tokio::time::timeout(Duration::from_millis(50), sending)
        .await
        .is_err());
    drop((rx, tx));

    let (device, mut host) = pair();
    let (mut rx, _tx) = device.split();
    host.write_all(&wire[..5]).unwrap();
    drop(host);
    assert_eq!(
        rx.recv().await.unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
}
