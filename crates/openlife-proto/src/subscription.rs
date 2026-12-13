//! Mobile data subscription lists (HU request, MD reply, HU start and stop).
//! CarlifeSubscribeMobileCarLifeInfo{,List}Proto.proto, 674809/carlife f9522db3.
//! Module IDs are distinct from the module control and vehicle data namespaces.
use crate::proto::{put_bytes, put_int, Reader};

pub const TURN_BY_TURN: i32 = 0;
pub const ASSISTANT_GUIDE: i32 = 1;
pub const MEDIA: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subscription {
    pub module: i32,
    pub supported: Option<bool>,
    pub frequency: Option<i32>,
}

pub fn encode(entries: &[Subscription]) -> Vec<u8> {
    let mut body = Vec::new();
    put_int(&mut body, 1, entries.len() as i32);
    for item in entries {
        let mut entry = Vec::new();
        put_int(&mut entry, 1, item.module);
        if let Some(value) = item.supported {
            put_int(&mut entry, 2, i32::from(value));
        }
        if let Some(value) = item.frequency {
            put_int(&mut entry, 3, value);
        }
        put_bytes(&mut body, 2, &entry);
    }
    body
}

/// Parse the entire request before changing any subscription state. Unknown
/// modules are retained so the response can reject them in request order.
pub fn decode(body: &[u8]) -> Option<Vec<Subscription>> {
    let list = Reader::parse(body)?;
    let count = usize::try_from(list.int(1)?).ok()?;
    let mut entries = Vec::new();
    for nested in list.entries(2) {
        let item = Reader::parse(nested)?;
        entries.push(Subscription {
            module: item.int(1)?,
            supported: item.uint(2).map(|v| v != 0),
            frequency: item.int(3),
        });
    }
    (entries.len() == count).then_some(entries)
}
