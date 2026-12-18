//! CarlifeNaviNextTurnInfoProto (674809/carlife f9522db3) and the icon
//! variant (MeshHun/carlife_pc_tool 966b0e67, Carlife_on_box d9397d90).
use crate::wire;
use prost::{
    encoding::{decode_key, WireType},
    Message,
};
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
        let mut out = wire::NextTurn {
            action: Some(self.action),
            next_turn: Some(self.next_turn),
            road_name: Some(self.road_name.clone()),
            total_distance: Some(self.total_distance),
            remaining_distance: Some(self.remaining_distance),
        }
        .encode_to_vec();
        match &self.detail {
            TurnDetail::TimeSeconds(seconds) => {
                wire::TurnTime { seconds: *seconds }.encode_raw(&mut out)
            }
            TurnDetail::Icon(data) => wire::TurnIcon { data: data.clone() }.encode_raw(&mut out),
        }
        out
    }

    pub fn decode_time(body: &[u8]) -> Option<Self> {
        Self::read(body, WireType::Varint, |v: wire::TurnTime| {
            TurnDetail::TimeSeconds(v.seconds)
        })
    }

    pub fn decode_icon(body: &[u8]) -> Option<Self> {
        Self::read(body, WireType::LengthDelimited, |v: wire::TurnIcon| {
            TurnDetail::Icon(v.data)
        })
    }

    /// Decode a turn update, including short `action = 3` hide messages (`[0x08, 0x03]`).
    pub fn decode_update(mut body: &[u8]) -> Option<NextTurnUpdate> {
        let mut msg = wire::NextTurn::default();
        let mut time: Option<wire::TurnTime> = None;
        let mut icon: Option<wire::TurnIcon> = None;
        while !body.is_empty() {
            let (tag, kind) = decode_key(&mut body).ok()?;
            match (tag, kind) {
                (6, WireType::Varint) => {
                    time.get_or_insert_with(Default::default)
                        .merge_field(tag, kind, &mut body, Default::default())
                        .ok()?;
                }
                (6, WireType::LengthDelimited) => {
                    icon.get_or_insert_with(Default::default)
                        .merge_field(tag, kind, &mut body, Default::default())
                        .ok()?;
                }
                _ => {
                    msg.merge_field(tag, kind, &mut body, Default::default())
                        .ok()?;
                }
            }
        }
        let action = msg.action?;
        if !(1..=3).contains(&action) {
            return None;
        }
        if action != 3 && msg.next_turn.is_none() {
            return None;
        }
        Some(NextTurnUpdate {
            action,
            next_turn: msg.next_turn,
            road_name: msg.road_name,
            total_distance: msg.total_distance,
            remaining_distance: msg.remaining_distance,
            time_seconds: time.map(|t| t.seconds),
            icon: icon.map(|i| i.data),
        })
    }

    // Tag 6 has two wire types. Merge only the requested variant, letting
    // NextTurn skip the other as an unknown field.
    fn read<D: Message + Default>(
        mut body: &[u8],
        expected: WireType,
        select: impl FnOnce(D) -> TurnDetail,
    ) -> Option<Self> {
        let mut msg = wire::NextTurn::default();
        let mut detail = None;
        while !body.is_empty() {
            let (tag, kind) = decode_key(&mut body).ok()?;
            if tag == 6 && kind == expected {
                detail
                    .get_or_insert_with(D::default)
                    .merge_field(tag, kind, &mut body, Default::default())
                    .ok()?;
            } else {
                msg.merge_field(tag, kind, &mut body, Default::default())
                    .ok()?;
            }
        }
        Some(Self {
            action: msg.action?,
            next_turn: msg.next_turn?,
            road_name: msg.road_name?,
            total_distance: msg.total_distance?,
            remaining_distance: msg.remaining_distance?,
            detail: select(detail?),
        })
    }
}
