//! Run on a trusted network. Redirect stdout to a file or an H.264 player.
use anyhow::{bail, Context, Result};
use openlife_hu::{Config, Event};
use std::{
    io::{self, Write},
    net::{IpAddr, Ipv4Addr},
    thread,
    time::Duration,
};
use tokio::{net::UdpSocket, sync::mpsc, time::timeout};

async fn discover(socket: UdpSocket) -> io::Result<IpAddr> {
    let mut packet = [0; 12];
    loop {
        let (n, source) = socket.recv_from(&mut packet).await?;
        if &packet[..n] == b"CarlifeHost" {
            return Ok(source.ip());
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "--usb") {
        #[cfg(not(feature = "usb"))]
        bail!("build receiver with --features usb");
        #[cfg(feature = "usb")]
        {
            let serial = match &args[1..] {
                [] => None,
                [serial] if !serial.is_empty() => Some(serial.as_str()),
                _ => bail!("usage: receiver --usb [SERIAL]"),
            };
            let connection = openlife_hu::usb::connect(serial).await?;
            eprintln!("USB accessory connected");
            return receive(
                connection,
                Config {
                    version: (2, 0),
                    resume_usb: true,
                    ..Config::default()
                },
            )
            .await;
        }
    }
    let host = match args.as_slice() {
        [flag, ip] if flag == "--host" => ip.parse()?,
        [flag] if flag == "--discover" => {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 7999)).await?;
            timeout(Duration::from_secs(10), discover(socket))
                .await
                .context("no CarlifeHost beacon on UDP 7999")??
        }
        _ => bail!("usage: receiver (--host IP | --discover | --usb [SERIAL]) > video.h264"),
    };
    eprintln!("Connecting to {host}");
    let connection = openlife_tcp::connect(
        openlife_tcp::default_addresses(host),
        Duration::from_secs(5),
    )
    .await?;
    receive(connection, Config::default()).await
}

async fn receive(
    connection: impl openlife_proto::transport::Transport,
    config: Config,
) -> Result<()> {
    let (commands, rx) = tokio::sync::mpsc::channel(1);
    let (frames, mut output) = mpsc::channel::<Vec<u8>>(8);
    let writer = thread::spawn(move || -> io::Result<()> {
        let mut stdout = io::stdout().lock();
        while let Some(frame) = output.blocking_recv() {
            stdout.write_all(&frame)?;
            stdout.flush()?;
        }
        Ok(())
    });
    let mut output_error = None;
    let mut commands = Some(commands);
    let session = openlife_hu::run(connection, config, rx, |event| match event {
        Event::Ready { video, .. } => eprintln!(
            "{}x{} @ {} fps",
            video.width, video.height, video.frame_rate
        ),
        Event::Video { data, .. } if commands.is_some() => {
            if let Err(error) = frames.try_send(data) {
                output_error = Some(error);
                commands.take();
            }
        }
        Event::Audio(_) | Event::Control(_) | Event::Video { .. } => (),
    });
    let result = until_output_closes(&frames, session).await;
    drop(frames);
    if let Some(mpsc::error::TrySendError::Full(_)) = output_error {
        bail!("video output stalled");
    }
    writer
        .join()
        .expect("video writer panicked")
        .context("write H.264 to stdout")?;
    result
}

#[tokio::test]
async fn discovery_requires_exact_beacon() {
    let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = receiver.local_addr().unwrap();
    let phone = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    phone.send_to(b"CarlifeHost!", addr).await.unwrap();
    let discovery = discover(receiver);
    tokio::pin!(discovery);
    assert!(timeout(Duration::from_millis(30), &mut discovery)
        .await
        .is_err());
    phone.send_to(b"CarlifeHost", addr).await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(1), discovery)
            .await
            .unwrap()
            .unwrap(),
        addr.ip()
    );
}

async fn until_output_closes(
    frames: &mpsc::Sender<Vec<u8>>,
    session: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    tokio::select! {
        result = session => result,
        () = frames.closed() => Ok(()), // The join below propagates the writer error.
    }
}

#[tokio::test]
async fn broken_pipe_stops_session_without_another_frame() {
    let (frames, mut output) = mpsc::channel(1);
    frames.try_send(vec![1]).unwrap();
    let writer = tokio::spawn(async move {
        assert_eq!(output.recv().await.unwrap(), [1]);
        drop(output);
    });
    timeout(
        Duration::from_secs(1),
        until_output_closes(&frames, std::future::pending()),
    )
    .await
    .expect("session still waiting for a frame")
    .unwrap();
    writer.await.unwrap();
}
