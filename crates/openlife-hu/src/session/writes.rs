use crate::{TraceDirection, TraceEntry};
use anyhow::{ensure, Context, Result};
use openlife_proto::{frame, transport::Sender, Chunk, ContentCipher};
use std::collections::VecDeque;
use tokio::{sync::mpsc, time::Instant};

use super::After;

#[derive(Default)]
pub(super) struct Writes {
    queue: VecDeque<Pending>,
    cipher: Option<ContentCipher>,
    trace: Option<(mpsc::UnboundedSender<TraceEntry>, Instant)>,
}

pub(super) struct Pending {
    service: u32,
    chunk: Chunk,
    after: After,
}

impl Writes {
    pub(super) fn with_trace(
        trace: Option<mpsc::UnboundedSender<TraceEntry>>,
        started_at: Instant,
    ) -> Self {
        Self {
            queue: VecDeque::new(),
            cipher: None,
            trace: trace.map(|tx| (tx, started_at)),
        }
    }

    pub(super) fn enable_encryption(&mut self, cipher: ContentCipher) {
        self.cipher = Some(cipher);
    }

    pub(super) fn send(&mut self, service: u32, body: &[u8], after: After) -> Result<()> {
        self.send_on_channel(service >> 16, service, 0, body, after)
    }

    pub(super) fn send_on_channel(
        &mut self,
        channel: u32,
        service: u32,
        timestamp_ms: u32,
        body: &[u8],
        after: After,
    ) -> Result<()> {
        // Bound replies to repeated feature requests when the phone stops reading.
        ensure!(
            self.queue.len() < 64,
            "HU write backlog full for {service:#x}"
        );
        if let Some((tx, started_at)) = &self.trace {
            let _ = tx.send(TraceEntry {
                direction: TraceDirection::Tx,
                at_us: started_at.elapsed().as_micros() as u64,
                channel,
                service_type: service,
                timestamp_ms: (frame::head_len(channel) == 12).then_some(timestamp_ms),
                body: body.to_vec(),
            });
        }
        let encrypted;
        let wire_body = match &self.cipher {
            Some(cipher) if !body.is_empty() => {
                encrypted = cipher.encrypt(body);
                encrypted.as_slice()
            }
            _ => body,
        };
        ensure!(
            wire_body.len() <= frame::max_body(channel) as usize,
            "oversized HU message {service:#x}"
        );
        self.queue.push_back(Pending {
            service,
            chunk: Chunk {
                channel,
                body: frame::encode(channel, service, timestamp_ms, wire_body),
            },
            after,
        });
        Ok(())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub(super) fn next(&mut self) -> Option<Pending> {
        self.queue.pop_front()
    }
}

impl Pending {
    pub(super) fn service(&self) -> u32 {
        self.service
    }

    pub(super) async fn confirm(self, tx: &mut impl Sender) -> Result<After> {
        tx.send_confirmed(self.chunk)
            .await
            .with_context(|| format!("confirm HU write {:#x}", self.service))?;
        Ok(self.after)
    }
}
