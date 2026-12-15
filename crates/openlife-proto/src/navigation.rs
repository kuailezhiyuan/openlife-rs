//! CarlifeNaviNextTurnInfoProto (674809/carlife f9522db3) and the icon
//! variant (MeshHun/carlife_pc_tool 966b0e67, Carlife_on_box d9397d90).
use crate::proto::{put_bytes, put_int, Reader};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnDetail {
    TimeSeconds(i32),
    Icon(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextTurn {
    /// 1 show, 2 update, 3 hide.
    pub action: i32,
    pub next_turn: i32,
    pub road_name: String,
    pub total_distance: i32,
    pub remaining_distance: i32,
    pub detail: TurnDetail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextTurnUpdate {
    /// 1 show, 2 update, 3 hide.
    pub action: i32,
    pub next_turn: Option<i32>,
    pub road_name: Option<String>,
    pub total_distance: Option<i32>,
    pub remaining_distance: Option<i32>,
    pub time_seconds: Option<i32>,
    pub icon: Option<Vec<u8>>,
}

impl NextTurn {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        put_int(&mut out, 1, self.action);
        put_int(&mut out, 2, self.next_turn);
        put_bytes(&mut out, 3, self.road_name.as_bytes());
        put_int(&mut out, 4, self.total_distance);
        put_int(&mut out, 5, self.remaining_distance);
        match &self.detail {
            TurnDetail::TimeSeconds(t) => put_int(&mut out, 6, *t),
            TurnDetail::Icon(bytes) => put_bytes(&mut out, 6, bytes),
        }
        out
    }

    /// Select the varint field, even if an icon is present too.
    pub fn decode_time(body: &[u8]) -> Option<Self> {
        let fields = Reader::parse(body)?;
        Self::read(&fields, TurnDetail::TimeSeconds(fields.last_int(6)?))
    }

    /// Select the bytes field, even if a time is present too.
    pub fn decode_icon(body: &[u8]) -> Option<Self> {
        let fields = Reader::parse(body)?;
        Self::read(
            &fields,
            TurnDetail::Icon(fields.entries(6).last()?.to_vec()),
        )
    }

    /// Decode a turn update, including short `action = 3` hide messages (`[0x08, 0x03]`).
    pub fn decode_update(body: &[u8]) -> Option<NextTurnUpdate> {
        let fields = Reader::parse(body)?;
        let action = fields.int(1)?;
        if !(1..=3).contains(&action) {
            return None;
        }
        let next_turn = fields.int(2);
        if action != 3 && next_turn.is_none() {
            return None;
        }
        let road_name = fields
            .bytes(3)
            .map(|b| std::str::from_utf8(b).map(str::to_owned))
            .transpose()
            .ok()?;
        Some(NextTurnUpdate {
            action,
            next_turn,
            road_name,
            total_distance: fields.int(4),
            remaining_distance: fields.int(5),
            time_seconds: fields.last_int(6),
            icon: fields.entries(6).last().map(|b| b.to_vec()),
        })
    }

    fn read(fields: &Reader<'_>, detail: TurnDetail) -> Option<Self> {
        Some(Self {
            action: fields.int(1)?,
            next_turn: fields.int(2)?,
            road_name: std::str::from_utf8(fields.bytes(3)?).ok()?.to_owned(),
            total_distance: fields.int(4)?,
            remaining_distance: fields.int(5)?,
            detail,
        })
    }
}
