use anyhow::{ensure, Context, Result};
use openlife_proto::{frame, transport::Sender, Chunk, ContentCipher};
use std::{collections::VecDeque, time::Duration};
use tokio::time;

use super::After;

#[derive(Default)]
pub(super) struct Writes {
    queue: VecDeque<Pending>,
    cipher: Option<ContentCipher>,
}

pub(super) struct Pending {
    service: u32,
    chunk: Chunk,
    after: After,
}

impl Writes {
    pub(super) fn enable_encryption(&mut self, cipher: ContentCipher) {
        self.cipher = Some(cipher);
    }

    pub(super) fn send(&mut self, service: u32, body: &[u8], after: After) -> Result<()> {
        // Bound replies to repeated feature requests when the phone stops reading.
        ensure!(
            self.queue.len() < 64,
            "HU write backlog full for {service:#x}"
        );
        let encrypted;
        let wire_body = match &self.cipher {
            Some(cipher) if !body.is_empty() => {
                encrypted = cipher.encrypt(body);
                encrypted.as_slice()
            }
            _ => body,
        };
        let channel = service >> 16;
        ensure!(
            wire_body.len() <= frame::max_body(channel) as usize,
            "oversized HU message {service:#x}"
        );
        self.queue.push_back(Pending {
            service,
            chunk: Chunk {
                channel,
                body: frame::encode(channel, service, 0, wire_body),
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
    pub(super) async fn confirm(self, tx: &mut impl Sender, timeout: Duration) -> Result<After> {
        time::timeout(timeout, tx.send_confirmed(self.chunk))
            .await
            .with_context(|| format!("HU write timed out for {:#x}", self.service))?
            .with_context(|| format!("confirm HU write {:#x}", self.service))?;
        Ok(self.after)
    }
}
