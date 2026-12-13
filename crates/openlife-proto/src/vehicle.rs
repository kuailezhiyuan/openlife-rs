//! Vehicle message bodies, with values in their original wire units.
//!
//! Source: 674809/carlife at f9522db31a5244b89a2f3f555b2e0ad882b48674,
//! `Carlife{CarSpeed,CarGps,Gyroscope,Acceleration,Oil}Proto.proto`
//! and `CTranRecvPackageProcess.h` (Copyright 2018 The Baidu Authors,
//! Apache License 2.0).

use crate::proto::{put_double, put_int, put_uint, Reader};
use crate::service::{
    HU_CAR_ACCELERATION, HU_CAR_GPS, HU_CAR_GYROSCOPE, HU_CAR_OIL, HU_CAR_VELOCITY,
};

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
    /// Field 3 is spelled `lowFuleWarning` in the schema.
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
        let fields = Reader::parse(body)?;
        Some(match service {
            HU_CAR_VELOCITY => Self::Speed(Speed {
                speed: fields.int(1)?,
                timestamp_ms: fields.uint(2),
            }),
            HU_CAR_GPS => Self::Gps(Gps::decode(&fields)?),
            HU_CAR_GYROSCOPE => Self::Gyroscope(Gyroscope {
                gyro_type: fields.int(1)?,
                x: fields.double(2)?,
                y: fields.double(3)?,
                z: fields.double(4)?,
                timestamp_ms: fields.uint(5),
            }),
            HU_CAR_ACCELERATION => Self::Acceleration(Acceleration {
                x: fields.double(1)?,
                y: fields.double(2)?,
                z: fields.double(3)?,
                timestamp_ms: fields.uint(4),
            }),
            HU_CAR_OIL => Self::Oil(Oil {
                level: fields.int(1)?,
                range: fields.int(2)?,
                low_fuel_warning: fields.uint(3).map(|v| v != 0),
            }),
            _ => return None,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Self::Speed(s) => {
                put_int(&mut out, 1, s.speed);
                if let Some(ts) = s.timestamp_ms {
                    put_uint(&mut out, 2, ts);
                }
            }
            Self::Gps(gps) => gps.encode(&mut out),
            Self::Gyroscope(g) => {
                put_int(&mut out, 1, g.gyro_type);
                put_double(&mut out, 2, g.x);
                put_double(&mut out, 3, g.y);
                put_double(&mut out, 4, g.z);
                if let Some(ts) = g.timestamp_ms {
                    put_uint(&mut out, 5, ts);
                }
            }
            Self::Acceleration(a) => {
                put_double(&mut out, 1, a.x);
                put_double(&mut out, 2, a.y);
                put_double(&mut out, 3, a.z);
                if let Some(ts) = a.timestamp_ms {
                    put_uint(&mut out, 4, ts);
                }
            }
            Self::Oil(oil) => {
                put_int(&mut out, 1, oil.level);
                put_int(&mut out, 2, oil.range);
                if let Some(warning) = oil.low_fuel_warning {
                    put_uint(&mut out, 3, warning.into());
                }
            }
        }
        out
    }
}

impl Gps {
    fn decode(fields: &Reader<'_>) -> Option<Self> {
        let uint32 = |n| u32::try_from(fields.uint(n)?).ok();
        Some(Self {
            antenna_state: uint32(1)?,
            signal_quality: uint32(2)?,
            latitude: fields.int(3)?,
            longitude: fields.int(4)?,
            height: fields.int(5)?,
            speed: uint32(6)?,
            heading: uint32(7)?,
            year: uint32(8)?,
            month: uint32(9)?,
            day: uint32(10)?,
            hour: uint32(11)?,
            minute: uint32(12)?,
            second: uint32(13)?,
            fix: uint32(14)?,
            hdop: uint32(15)?,
            pdop: uint32(16)?,
            vdop: uint32(17)?,
            sats_used: uint32(18)?,
            sats_visible: uint32(19)?,
            hor_pos_error: uint32(20)?,
            vert_pos_error: uint32(21)?,
            north_speed: fields.int(22)?,
            east_speed: fields.int(23)?,
            vert_speed: fields.int(24)?,
            timestamp_ms: fields.uint(25),
        })
    }

    fn encode(&self, out: &mut Vec<u8>) {
        put_uint(out, 1, self.antenna_state.into());
        put_uint(out, 2, self.signal_quality.into());
        put_int(out, 3, self.latitude);
        put_int(out, 4, self.longitude);
        put_int(out, 5, self.height);
        put_uint(out, 6, self.speed.into());
        put_uint(out, 7, self.heading.into());
        put_uint(out, 8, self.year.into());
        put_uint(out, 9, self.month.into());
        put_uint(out, 10, self.day.into());
        put_uint(out, 11, self.hour.into());
        put_uint(out, 12, self.minute.into());
        put_uint(out, 13, self.second.into());
        put_uint(out, 14, self.fix.into());
        put_uint(out, 15, self.hdop.into());
        put_uint(out, 16, self.pdop.into());
        put_uint(out, 17, self.vdop.into());
        put_uint(out, 18, self.sats_used.into());
        put_uint(out, 19, self.sats_visible.into());
        put_uint(out, 20, self.hor_pos_error.into());
        put_uint(out, 21, self.vert_pos_error.into());
        put_int(out, 22, self.north_speed);
        put_int(out, 23, self.east_speed);
        put_int(out, 24, self.vert_speed);
        if let Some(ts) = self.timestamp_ms {
            put_uint(out, 25, ts);
        }
    }
}
