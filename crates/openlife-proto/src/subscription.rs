//! Mobile data subscription lists (HU request, MD reply, HU start and stop).
//! CarlifeSubscribeMobileCarLifeInfo{,List}Proto.proto, 674809/carlife f9522db3.
//! Module IDs are distinct from the module control and vehicle data namespaces.
use crate::wire;
use prost::Message;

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
    encode_entries(entries.iter().copied())
}

pub(crate) fn encode_entries(entries: impl ExactSizeIterator<Item = Subscription>) -> Vec<u8> {
    wire::SubscriptionList {
        count: Some(entries.len() as i32),
        entries: entries
            .map(|item| wire::Subscription {
                module: Some(item.module),
                supported: item.supported,
                frequency: item.frequency,
            })
            .collect(),
    }
    .encode_to_vec()
}

/// Validate the whole list before changing subscription state. Unknown modules
/// remain in request order so the response can reject them.
pub fn decode(body: &[u8]) -> Option<Vec<Subscription>> {
    let list = wire::SubscriptionList::decode(body).ok()?;
    if usize::try_from(list.count?).ok()? != list.entries.len() {
        return None;
    }
    list.entries
        .into_iter()
        .map(|item| {
            Some(Subscription {
                module: item.module?,
                supported: item.supported,
                frequency: item.frequency,
            })
        })
        .collect()
}
