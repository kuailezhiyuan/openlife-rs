//! Vehicle message bodies, with values in their original wire units.
//!
//! Source: 674809/carlife at f9522db31a5244b89a2f3f555b2e0ad882b48674,
//! `Carlife{CarSpeed,CarGps,Gyroscope,Acceleration,Oil}Proto.proto`
//! and `CTranRecvPackageProcess.h` (Copyright 2018 The Baidu Authors,
//! Apache License 2.0).

use crate::service::{
    HU_CAR_ACCELERATION, HU_CAR_GPS, HU_CAR_GYROSCOPE, HU_CAR_OIL, HU_CAR_VELOCITY,
};
use crate::wire;
use prost::Message;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VehicleData {
    Speed(Speed),
    Gps(Gps),
    Gyroscope(Gyroscope),
    Acceleration(Acceleration),
    Oil(Oil),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Speed {
    pub speed: i32,
    pub timestamp_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gps {
    pub antenna_state: u32,
    pub signal_quality: u32,
    pub latitude: i32,
    pub longitude: i32,
    pub height: i32,
    pub speed: u32,
    pub heading: u32,
    pub year: u32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub fix: u32,
    pub hdop: u32,
    pub pdop: u32,
    pub vdop: u32,
    pub sats_used: u32,
    pub sats_visible: u32,
    pub hor_pos_error: u32,
    pub vert_pos_error: u32,
    pub north_speed: i32,
    pub east_speed: i32,
    pub vert_speed: i32,
    pub timestamp_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gyroscope {
    pub gyro_type: i32,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub timestamp_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Acceleration {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub timestamp_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Oil {
    pub level: i32,
    pub range: i32,
    /// Field 3 is spelled `lowFuleWarning` in the upstream schema.
    pub low_fuel_warning: Option<bool>,
}

impl VehicleData {
    pub fn service_type(&self) -> u32 {
        match self {
            Self::Speed(_) => HU_CAR_VELOCITY,
            Self::Gps(_) => HU_CAR_GPS,
            Self::Gyroscope(_) => HU_CAR_GYROSCOPE,
            Self::Acceleration(_) => HU_CAR_ACCELERATION,
            Self::Oil(_) => HU_CAR_OIL,
        }
    }

    /// Returns `None` for an unknown service, malformed body or missing required field.
    pub fn decode(service: u32, body: &[u8]) -> Option<Self> {
        Some(match service {
            HU_CAR_VELOCITY => Self::Speed(Speed::from_wire(wire::Speed::decode(body).ok()?)?),
            HU_CAR_GPS => Self::Gps(Gps::from_wire(wire::Gps::decode(body).ok()?)?),
            HU_CAR_GYROSCOPE => {
                let gyro = wire::Gyroscope::decode(body).ok()?;
                Self::Gyroscope(Gyroscope {
                    gyro_type: gyro.gyro_type?,
                    x: gyro.x?,
                    y: gyro.y?,
                    z: gyro.z?,
                    timestamp_ms: gyro.timestamp_ms,
                })
            }
            HU_CAR_ACCELERATION => {
                let accel = wire::Acceleration::decode(body).ok()?;
                Self::Acceleration(Acceleration {
                    x: accel.x?,
                    y: accel.y?,
                    z: accel.z?,
                    timestamp_ms: accel.timestamp_ms,
                })
            }
            HU_CAR_OIL => {
                let oil = wire::Oil::decode(body).ok()?;
                Self::Oil(Oil {
                    level: oil.level?,
                    range: oil.range?,
                    low_fuel_warning: oil.low_fuel_warning,
                })
            }
            _ => return None,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Speed(speed) => wire::Speed {
                speed: Some(speed.speed),
                timestamp_ms: speed.timestamp_ms,
            }
            .encode_to_vec(),
            Self::Gps(gps) => gps.encode(),
            Self::Gyroscope(gyro) => wire::Gyroscope {
                gyro_type: Some(gyro.gyro_type),
                x: Some(gyro.x),
                y: Some(gyro.y),
                z: Some(gyro.z),
                timestamp_ms: gyro.timestamp_ms,
            }
            .encode_to_vec(),
            Self::Acceleration(accel) => wire::Acceleration {
                x: Some(accel.x),
                y: Some(accel.y),
                z: Some(accel.z),
                timestamp_ms: accel.timestamp_ms,
            }
            .encode_to_vec(),
            Self::Oil(oil) => wire::Oil {
                level: Some(oil.level),
                range: Some(oil.range),
                low_fuel_warning: oil.low_fuel_warning,
            }
            .encode_to_vec(),
        }
    }
}

impl Speed {
    pub fn from_wire(speed: wire::Speed) -> Option<Self> {
        Some(Self {
            speed: speed.speed?,
            timestamp_ms: speed.timestamp_ms,
        })
    }
}

impl Gps {
    /// A typed event requires a complete fix, unlike the partial location report.
    pub fn from_wire(gps: wire::Gps) -> Option<Self> {
        Some(Self {
            antenna_state: gps.antenna_state?.try_into().ok()?,
            signal_quality: gps.signal_quality?.try_into().ok()?,
            latitude: gps.latitude?,
            longitude: gps.longitude?,
            height: gps.height?,
            speed: gps.speed?.try_into().ok()?,
            heading: gps.heading?.try_into().ok()?,
            year: gps.year?.try_into().ok()?,
            month: gps.month?.try_into().ok()?,
            day: gps.day?.try_into().ok()?,
            hour: gps.hour?.try_into().ok()?,
            minute: gps.minute?.try_into().ok()?,
            second: gps.second?.try_into().ok()?,
            fix: gps.fix?.try_into().ok()?,
            hdop: gps.hdop?.try_into().ok()?,
            pdop: gps.pdop?.try_into().ok()?,
            vdop: gps.vdop?.try_into().ok()?,
            sats_used: gps.sats_used?.try_into().ok()?,
            sats_visible: gps.sats_visible?.try_into().ok()?,
            hor_pos_error: gps.hor_pos_error?.try_into().ok()?,
            vert_pos_error: gps.vert_pos_error?.try_into().ok()?,
            north_speed: gps.north_speed?,
            east_speed: gps.east_speed?,
            vert_speed: gps.vert_speed?,
            timestamp_ms: gps.timestamp_ms,
        })
    }

    fn encode(&self) -> Vec<u8> {
        wire::Gps {
            antenna_state: Some(self.antenna_state.into()),
            signal_quality: Some(self.signal_quality.into()),
            latitude: Some(self.latitude),
            longitude: Some(self.longitude),
            height: Some(self.height),
            speed: Some(self.speed.into()),
            heading: Some(self.heading.into()),
            year: Some(self.year.into()),
            month: Some(self.month.into()),
            day: Some(self.day.into()),
            hour: Some(self.hour.into()),
            minute: Some(self.minute.into()),
            second: Some(self.second.into()),
            fix: Some(self.fix.into()),
            hdop: Some(self.hdop.into()),
            pdop: Some(self.pdop.into()),
            vdop: Some(self.vdop.into()),
            sats_used: Some(self.sats_used.into()),
            sats_visible: Some(self.sats_visible.into()),
            hor_pos_error: Some(self.hor_pos_error.into()),
            vert_pos_error: Some(self.vert_pos_error.into()),
            north_speed: Some(self.north_speed),
            east_speed: Some(self.east_speed),
            vert_speed: Some(self.vert_speed),
            timestamp_ms: self.timestamp_ms,
        }
        .encode_to_vec()
    }
}
