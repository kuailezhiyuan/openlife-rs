pub mod auth;
pub mod crypto;
pub mod frame;
pub mod input;
pub mod media;
pub mod names;
pub mod navigation;
pub mod now_playing;
pub mod press;
pub mod proto;
pub mod service;
pub mod subscription;
pub mod transport;
pub mod vehicle;

pub use auth::Signer;
pub use crypto::{ContentCipher, RsaKeyExchange};
pub use frame::{Chunk, Message};
pub use input::{InputEvent, PackedTouch, Point, PointAction, Pointer};
pub use media::{Media, Navi, Voice};
pub use names::ServiceType;
pub use navigation::{NextTurn, NextTurnUpdate, TurnDetail};
pub use now_playing::{NowPlaying, Position, Track};
pub use press::{Command, TouchContact};
pub use proto::{
    BtPairInfo, CarGps, CarSpeed, DeviceInfo, FeatureConfigList, HuInfo, MediaProgressBar,
    ModuleControl, NaviAssistantInfo, OilInfo, StatisticInfo, TouchAction, VehicleInfo,
    VideoEncoderInfo, MAX_ARTWORK,
};
pub use subscription::Subscription;
pub use vehicle::VehicleData;

/// Protobuf messages generated from the CarLife schemas. Session code uses the
/// validated domain types for messages with extra presence or range constraints.
pub mod wire {
    pub use prost::Message;
    include!(concat!(env!("OUT_DIR"), "/carlife.rs"));
}
