//! CarLife over TCP. The MD listens and the HU connects once per channel.
//! Each socket carries a sequence of inner messages in channel order.

use openlife_proto::{
    frame::{self, Chunk, VIDEO},
    transport::{Receiver, Sender, Transport, WriteStart},
};
use std::{
    future::poll_fn,
    io,
    net::{IpAddr, SocketAddr},
    task::Poll,
    time::Duration,
};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

// A stalled consumer must not prevent a reader from discovering peer
// shutdown indefinitely while another channel waits on its writer.
const RECEIVE_STALL: Duration = Duration::from_secs(2);

/// MD destination ports in channel order (MeshHun/carlife_pc_tool, 966b0e67,
/// protocol/constants.py). The first six also appear in CarLife-Vehicle-Lib
/// CConnectManager.h (674809/carlife, f9522db3).
pub const PORTS: [u16; 7] = [7240, 8240, 9240, 9241, 9242, 9340, 9440];

pub fn addresses(ip: IpAddr, ports: [u16; 7]) -> [SocketAddr; 7] {
    ports.map(|port| SocketAddr::new(ip, port))
}

pub fn default_addresses(ip: IpAddr) -> [SocketAddr; 7] {
    addresses(ip, PORTS)
}

fn channel_error(op: &str, channel: u32, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("TCP {op} channel {channel}: {error}"))
}

/// One MD connection attempt. Rebind for the next session so queued sockets
/// from different attempts can never be combined.
pub struct Listeners(Vec<(usize, TcpListener)>);

impl Listeners {
    pub async fn bind(addrs: [SocketAddr; 7]) -> io::Result<Self> {
        let mut listeners = Vec::with_capacity(7);
        for (index, addr) in addrs.into_iter().enumerate() {
            let listener = TcpListener::bind(addr)
                .await
                .map_err(|e| channel_error("bind", index as u32 + 1, e))?;
            listeners.push((index, listener));
        }
        Ok(Self(listeners))
    }

    pub fn local_addresses(&self) -> io::Result<[SocketAddr; 7]> {
        let mut addrs = Vec::with_capacity(7);
        for (_, listener) in &self.0 {
            addrs.push(listener.local_addr()?);
        }
        Ok(addrs.try_into().expect("one address per channel"))
    }

    async fn next_socket(&mut self) -> io::Result<(usize, TcpStream, IpAddr)> {
        poll_fn(|cx| {
            for (slot, (index, listener)) in self.0.iter().enumerate() {
                if let Poll::Ready(result) = listener.poll_accept(cx) {
                    let (stream, addr) =
                        result.map_err(|e| channel_error("accept", *index as u32 + 1, e))?;
                    let (index, _) = self.0.swap_remove(slot);
                    return Poll::Ready(Ok((index, stream, addr.ip())));
                }
            }
            Poll::Pending
        })
        .await
    }

    /// Wait indefinitely for any first socket, then allow one deadline for
    /// the rest. All sockets and listeners are owned by this future.
    pub async fn accept(mut self, assembly_timeout: Duration) -> io::Result<Connection> {
        let (index, stream, peer) = self.next_socket().await?;
        let mut sockets = std::array::from_fn(|_| None);
        sockets[index] = Some(stream);
        timeout(assembly_timeout, async {
            while !self.0.is_empty() {
                let (index, stream, ip) = self.next_socket().await?;
                if ip != peer {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("TCP channel {} from {ip}, expected {peer}", index + 1),
                    ));
                }
                sockets[index] = Some(stream);
            }
            Ok(())
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP channel assembly timed out"))??;
        Connection::new(sockets.map(|s| s.expect("all channels accepted")))
    }
}

/// Connect all HU sockets concurrently. Failure, cancellation or timeout
/// drops the entire attempt, including any sockets already established.
pub async fn connect(addrs: [SocketAddr; 7], connect_timeout: Duration) -> io::Result<Connection> {
    let dial = |index: usize| async move {
        TcpStream::connect(addrs[index])
            .await
            .map_err(|e| channel_error("connect", index as u32 + 1, e))
    };
    let (cmd, video, media, tts, vr, touch, vehicle) = timeout(connect_timeout, async {
        tokio::try_join!(
            dial(0),
            dial(1),
            dial(2),
            dial(3),
            dial(4),
            dial(5),
            dial(6)
        )
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP connect timed out"))??;
    Connection::new([cmd, video, media, tts, vr, touch, vehicle])
}

async fn dial_with_retry(
    addr: SocketAddr,
    channel: u32,
    retry_interval: Duration,
) -> io::Result<TcpStream> {
    loop {
        match TcpStream::connect(addr).await {
            Ok(stream) => return Ok(stream),
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                tokio::time::sleep(retry_interval).await;
            }
            Err(e) => return Err(channel_error("connect", channel, e)),
        }
    }
}

/// Connect `CMD` first (retrying `ConnectionRefused` while the peer starts
/// listening), run `on_cmd` (for example to exchange protocol version), then dial
/// `VIDEO` and the remaining five channels with retry on `ConnectionRefused`
/// until `connect_timeout` expires.
pub async fn connect_cmd_then<F, Fut>(
    addrs: [SocketAddr; 7],
    connect_timeout: Duration,
    retry_interval: Duration,
    on_cmd: F,
) -> io::Result<Connection>
where
    F: FnOnce(TcpStream) -> Fut,
    Fut: std::future::Future<Output = io::Result<TcpStream>>,
{
    timeout(connect_timeout, async {
        let cmd = dial_with_retry(addrs[0], 1, retry_interval).await?;
        cmd.set_nodelay(true)?;
        let cmd = on_cmd(cmd).await?;
        let video = dial_with_retry(addrs[1], 2, retry_interval).await?;
        let (media, tts, vr, touch, vehicle) = tokio::try_join!(
            dial_with_retry(addrs[2], 3, retry_interval),
            dial_with_retry(addrs[3], 4, retry_interval),
            dial_with_retry(addrs[4], 5, retry_interval),
            dial_with_retry(addrs[5], 6, retry_interval),
            dial_with_retry(addrs[6], 7, retry_interval),
        )?;
        Connection::new([cmd, video, media, tts, vr, touch, vehicle])
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "staged TCP connect timed out"))?
}

/// Connect `CMD` first, then `VIDEO`, then the remaining five channels, retrying
/// `ConnectionRefused` for ports that the peer opens lazily.
pub async fn connect_staged(
    addrs: [SocketAddr; 7],
    connect_timeout: Duration,
    retry_interval: Duration,
) -> io::Result<Connection> {
    connect_cmd_then(addrs, connect_timeout, retry_interval, |cmd| async move {
        Ok(cmd)
    })
    .await
}

/// A complete session. IO starts on split. Keep both halves alive while in use.
pub struct Connection([TcpStream; 7]);

impl Connection {
    fn new(sockets: [TcpStream; 7]) -> io::Result<Self> {
        for stream in &sockets {
            stream.set_nodelay(true)?;
        }
        Ok(Self(sockets))
    }
}

pub struct TcpReceiver {
    incoming: [mpsc::Receiver<Chunk>; 7],
    supervisor: Option<JoinHandle<io::Result<()>>>,
}

pub struct TcpSender {
    outgoing: Vec<mpsc::Sender<WriteRequest>>,
}

struct WriteRequest {
    body: Vec<u8>,
    complete: Option<oneshot::Sender<io::Result<()>>>,
}

async fn write_frames(
    mut writer: impl AsyncWrite + Unpin,
    channel: u32,
    mut pending: mpsc::Receiver<WriteRequest>,
) -> io::Result<()> {
    while let Some(request) = pending.recv().await {
        let result = writer
            .write_all(&request.body)
            .await
            .map_err(|e| channel_error("write", channel, e));
        if let Some(complete) = request.complete {
            // Keep the original error for the connection supervisor too.
            let receipt = result
                .as_ref()
                .map(|_| ())
                .map_err(|e| io::Error::new(e.kind(), e.to_string()));
            if let Err(undelivered) = complete.send(receipt) {
                tracing::debug!(channel, ?undelivered, "TCP write waiter cancelled");
            }
        }
        result?;
    }
    Ok(())
}

impl Transport for Connection {
    type Rx = TcpReceiver;
    type Tx = TcpSender;

    fn split(self) -> (TcpReceiver, TcpSender) {
        let mut workers = JoinSet::new();
        let mut incoming = Vec::with_capacity(7);
        let mut outgoing = Vec::with_capacity(7);
        for (index, socket) in self.0.into_iter().enumerate() {
            let channel = index as u32 + 1;
            let (mut reader, writer) = socket.into_split();
            let (rx_depth, tx_depth) = if channel == VIDEO {
                (2, 2)
            } else {
                (16, 16)
            };
            let (received, rx) = mpsc::channel(rx_depth);
            let (tx, pending) = mpsc::channel(tx_depth);
            workers.spawn(async move {
                while let Some(chunk) = frame::read_inner(&mut reader, channel)
                    .await
                    .map_err(|e| channel_error("read", channel, e))?
                {
                    received
                        .send_timeout(chunk, RECEIVE_STALL)
                        .await
                        .map_err(|e| {
                            let kind = match e {
                                mpsc::error::SendTimeoutError::Timeout(_) => {
                                    io::ErrorKind::TimedOut
                                }
                                mpsc::error::SendTimeoutError::Closed(_) => {
                                    io::ErrorKind::BrokenPipe
                                }
                            };
                            channel_error("deliver", channel, io::Error::new(kind, e.to_string()))
                        })?;
                }
                Ok(())
            });
            workers.spawn(write_frames(writer, channel, pending));
            incoming.push(rx);
            outgoing.push(tx);
        }
        // Supervise independently of recv: an EOF must also wake senders
        // waiting on a full queue. Dropping the set aborts all siblings.
        let supervisor =
            tokio::spawn(async move { workers.join_next().await.expect("active TCP workers")? });
        (
            TcpReceiver {
                incoming: incoming.try_into().expect("seven readers"),
                supervisor: Some(supervisor),
            },
            TcpSender { outgoing },
        )
    }
}

impl Drop for TcpReceiver {
    fn drop(&mut self) {
        if let Some(supervisor) = &self.supervisor {
            supervisor.abort();
        }
    }
}

impl Receiver for TcpReceiver {
    async fn recv(&mut self) -> io::Result<Option<Chunk>> {
        // Rounds of select randomize the first queue polled. A full video
        // queue cannot consume any space reserved for control traffic.
        let [cmd, video, media, tts, vr, touch, vehicle] = &mut self.incoming;
        tokio::select! {
            Some(c) = cmd.recv() => Ok(Some(c)),
            Some(c) = video.recv() => Ok(Some(c)),
            Some(c) = media.recv() => Ok(Some(c)),
            Some(c) = tts.recv() => Ok(Some(c)),
            Some(c) = vr.recv() => Ok(Some(c)),
            Some(c) = touch.recv() => Ok(Some(c)),
            Some(c) = vehicle.recv() => Ok(Some(c)),
            else => {
                if let Some(task) = &mut self.supervisor {
                    let result = task.await;
                    self.supervisor = None;
                    result??;
                }
                Ok(None)
            }
        }
    }
}

impl Sender for TcpSender {
    /// Success means queued for the socket writer. Saturated video returns
    /// WouldBlock without queuing any bytes. Other channels apply backpressure.
    async fn send(&mut self, chunk: Chunk) -> io::Result<()> {
        self.enqueue(chunk, None).await
    }

    async fn send_confirmed(&mut self, chunk: Chunk) -> io::Result<()> {
        self.start_confirmed(chunk).await?.wait().await
    }

    async fn start_confirmed(&mut self, chunk: Chunk) -> io::Result<WriteStart> {
        let channel = chunk.channel;
        let (complete, done) = oneshot::channel();
        self.enqueue(chunk, Some(complete)).await?;
        Ok(WriteStart::Pending(Box::pin(async move {
            done.await.map_err(|_| closed(channel))?
        })))
    }
}

fn closed(channel: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        format!("TCP channel {channel} closed"),
    )
}

impl TcpSender {
    async fn enqueue(
        &self,
        chunk: Chunk,
        complete: Option<oneshot::Sender<io::Result<()>>>,
    ) -> io::Result<()> {
        frame::validate_inner(chunk.channel, &chunk.body)?;
        let queue = &self.outgoing[chunk.channel as usize - 1];
        let request = WriteRequest {
            body: chunk.body,
            complete,
        };
        if chunk.channel == VIDEO {
            queue.try_send(request).map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => io::ErrorKind::WouldBlock.into(),
                mpsc::error::TrySendError::Closed(_) => closed(chunk.channel),
            })
        } else {
            queue.send(request).await.map_err(|_| closed(chunk.channel))
        }
    }
}

#[cfg(test)]
#[path = "../tests/writer/mod.rs"]
mod tests;
