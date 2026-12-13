use anyhow::{ensure, Context, Result};
use openlife_proto::{frame, transport::Sender, Chunk, InputEvent};
use std::time::Duration;
use tokio::time;

pub(super) struct Writer<W> {
    pub(super) tx: W,
    pub(super) timeout: Duration,
}
impl<W: Sender> Writer<W> {
    pub(super) async fn input(&mut self, event: InputEvent) -> Result<()> {
        self.send(event.service_type(), &event.encode()).await
    }

    pub(super) async fn send(&mut self, service: u32, body: &[u8]) -> Result<()> {
        let channel = service >> 16;
        ensure!(
            body.len() <= frame::max_body(channel) as usize,
            "oversized HU message {service:#x}"
        );
        let chunk = Chunk {
            channel,
            body: frame::encode(channel, service, 0, body),
        };
        time::timeout(self.timeout, self.tx.send_confirmed(chunk))
            .await
            .with_context(|| format!("HU write timed out for {service:#x}"))??;
        Ok(())
    }
}
