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
