//! Bounded raw CarLife control transcript.
use openlife_proto::{frame::CMD, service as id, Message};
use serde_json::{json, Value};
use std::{fmt::Write, sync::Mutex, time::Instant};

const MAX_RECORDS: usize = 192;
const PAYLOAD_BUDGET: usize = 96 * 1024;

#[derive(Default)]
pub(crate) struct Handshake(Mutex<Trace>);

#[derive(Clone, Default)]
struct Trace {
    start: Option<Instant>,
    records: Vec<Record>,
    used: usize,
    omitted: u64,
}

#[derive(Clone)]
struct Record {
    at_us: u64,
    md_to_hu: bool,
    id: u32,
    timestamp_ms: u32,
    payload: Vec<u8>,
}

impl Handshake {
    pub(crate) fn reset(&self) {
        *self.0.lock().expect("HU sample mutex poisoned") = Trace::default();
    }

    pub(crate) fn observe(&self, md_to_hu: bool, message: &Message) {
        // Preserve unknown Ch1 extensions. Phone and Bluetooth command IDs
        // follow CarLifeVehicleLib's EPackageHeadType.
        let service = message.service_type;
        if service >> 16 != CMD
            || id::is_vehicle_data(service)
            || (0x10014..=0x10017).contains(&service) // call state
            || matches!(
                service,
                id::NEXT_TURN
                    | id::ASSISTANT_GUIDE // assistant guide
                    | id::MEDIA_INFO
                    | id::MEDIA_PROGRESS_BAR
                    | 0x10040 | 0x18041 | 0x18042 // HFP request, indication, connection
                    | 0x1804e | 0x1004f | 0x18050 | 0x10058 // HFP response and status
            )
        {
            return;
        }
        let mut trace = self.0.lock().expect("HU sample mutex poisoned");
        let now = Instant::now();
        let start = *trace.start.get_or_insert(now);
        let len = message.body.len();
        if trace.records.len() == MAX_RECORDS || trace.used + len > PAYLOAD_BUDGET {
            trace.omitted = trace.omitted.saturating_add(1);
            return;
        }
        trace.used += len;
        trace.records.push(Record {
            at_us: now.duration_since(start).as_micros() as u64,
            md_to_hu,
            id: service,
            timestamp_ms: message.timestamp_ms.unwrap_or_default(),
            payload: message.body.clone(),
        });
    }

    pub(crate) fn export(&self) -> Option<Value> {
        let trace = self.0.lock().expect("HU sample mutex poisoned").clone();
        if trace.records.is_empty() {
            return None;
        }
        let frames: Vec<_> = trace
            .records
            .into_iter()
            .map(|record| {
                json!({
                    "at_us": record.at_us,
                    "direction": if record.md_to_hu { "md_to_hu" } else { "hu_to_md" },
                    "channel": CMD,
                    "id": record.id,
                    "timestamp_ms": record.timestamp_ms,
                    "payload_hex": hex(&record.payload),
                })
            })
            .collect();
        Some(json!({
            "schema": 1, "kind": "carlife_handshake", "omitted": trace.omitted, "frames": frames
        }))
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(result, "{byte:02x}").expect("write to String");
    }
    result
}

#[cfg(test)]
mod tests;
