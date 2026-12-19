//! Shared Android Open Accessory (AOA) constants and host control negotiation.

use anyhow::{ensure, Result};
use std::ops::RangeInclusive;

/// Google Android Open Accessory vendor ID.
pub const AOA_VID: u16 = 0x18d1;
/// Google AOA product IDs (`0x2d00`..=`0x2d05`).
pub const AOA_PIDS: RangeInclusive<u16> = 0x2d00..=0x2d05;
/// AOA protocol version reported to hosts querying `AOA_GET_PROTOCOL`.
pub const AOA_VERSION: u16 = 2;
/// Vendor-specific AOA interface triple (`ff/ff/00`).
pub const ACCESSORY_INTERFACE_CLASS: [u8; 3] = [0xff, 0xff, 0x00];

const DIRECTION_IN: u8 = 0x80;
const TYPE_MASK: u8 = 0x60;
const TYPE_VENDOR: u8 = 0x40;
pub(crate) const REQUEST_GET_PROTOCOL: u8 = 51;
pub(crate) const REQUEST_SEND_STRING: u8 = 52;
pub(crate) const REQUEST_START: u8 = 53;

/// 8-byte AOA exit frame (`channel = 0xFFFF_FFFF`, `len = 0`) that tells mobile
/// `AoaReadTransport` / CarWith implementations to tear down the accessory reader cleanly.
pub const EXIT_FRAME: [u8; 8] = [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0];

/// Whether `(vid, pid)` matches an already-enumerated Google AOA accessory.
pub fn is_accessory(vid: u16, pid: u16) -> bool {
    vid == AOA_VID && AOA_PIDS.contains(&pid)
}

/// Whether a USB device should be considered for connection or AOA switching.
///
/// Hubs (`device_class == 0x09`) are always excluded from AOA probing.
pub fn is_candidate(vid: u16, pid: u16, device_class: u8, allow_switch: bool) -> bool {
    is_accessory(vid, pid) || (allow_switch && device_class != 0x09)
}

/// AOA string descriptors sent by a host before `AOA START`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AoaIdentity {
    pub manufacturer: String,
    pub model: String,
    pub description: String,
    pub version: String,
    pub uri: String,
    pub serial: String,
}

impl Default for AoaIdentity {
    /// Standard Baidu / Xiaomi CarLife AOA identity
    /// (`manufacturer="Baidu"`, `model="CarLife"`, `version="1.0.0"`).
    fn default() -> Self {
        Self {
            manufacturer: "Baidu".into(),
            model: "CarLife".into(),
            description: "Baidu CarLife".into(),
            version: "1.0.0".into(),
            uri: "http://carlife.baidu.com/".into(),
            serial: "0720SerialNo.".into(),
        }
    }
}

impl AoaIdentity {
    pub fn as_strings(&self) -> [&str; 6] {
        [
            &self.manufacturer,
            &self.model,
            &self.description,
            &self.version,
            &self.uri,
            &self.serial,
        ]
    }
}

/// Abstract AOA control-transfer surface so negotiation can be unit-tested offline.
pub trait AoaControl {
    fn get_protocol(&self) -> Result<u16>;
    fn send_string(&self, index: u16, value: &str) -> Result<()>;
    fn start_accessory(&self) -> Result<()>;
}

/// Query AOA capability, send the six accessory identity strings, and trigger `AOA START`.
pub fn request_accessory_with<C: AoaControl>(control: &C, identity: &AoaIdentity) -> Result<u16> {
    let version = control.get_protocol()?;
    ensure!(version > 0, "device reported unsupported AOA version 0");
    for (index, value) in identity.as_strings().iter().enumerate() {
        control.send_string(index as u16, value)?;
    }
    control.start_accessory()?;
    Ok(version)
}

/// Device-side USB descriptor strings and VID/PID presented by FunctionFS gadgets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub vid: u16,
    pub pid: u16,
    pub manufacturer: String,
    pub product: String,
    pub serial: String,
}

impl Identity {
    /// Device identity presented on the bus in AOA accessory mode from first attach.
    pub fn accessory(name: &str, manufacturer: &str) -> Self {
        Self {
            vid: AOA_VID,
            pid: *AOA_PIDS.start(),
            manufacturer: manufacturer.to_string(),
            product: name.to_string(),
            serial: name.to_string(),
        }
    }

    /// Summary formatted for logs.
    pub fn describe(&self) -> String {
        format!(
            "{:04x}:{:04x} as {} / {}",
            self.vid, self.pid, self.manufacturer, self.product
        )
    }
}

/// Decoded USB endpoint-0 control setup packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

/// The three AOA vendor requests a head unit sends over endpoint 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessoryRequest {
    GetProtocol,
    Identify { index: usize },
    Start,
}

impl Setup {
    /// Decodes an 8-byte USB control setup packet.
    pub fn decode(raw: &[u8]) -> Option<Self> {
        let body = raw.get(..8)?;
        Some(Self {
            request_type: body[0],
            request: body[1],
            value: u16::from_le_bytes([body[2], body[3]]),
            index: u16::from_le_bytes([body[4], body[5]]),
            length: u16::from_le_bytes([body[6], body[7]]),
        })
    }

    /// Data-stage direction for logs (`"in"` or `"out"`).
    pub fn direction(&self) -> &'static str {
        if self.request_type & DIRECTION_IN != 0 {
            "in"
        } else {
            "out"
        }
    }

    /// Returns the matching AOA vendor request, if any.
    pub fn accessory(&self) -> Option<AccessoryRequest> {
        if self.request_type & TYPE_MASK != TYPE_VENDOR {
            return None;
        }
        match self.request {
            REQUEST_GET_PROTOCOL => Some(AccessoryRequest::GetProtocol),
            REQUEST_SEND_STRING => Some(AccessoryRequest::Identify {
                index: self.index as usize,
            }),
            REQUEST_START => Some(AccessoryRequest::Start),
            _ => None,
        }
    }
}

/// Little-endian reply payload for `AOA_GET_PROTOCOL`.
pub fn version_reply() -> [u8; 2] {
    AOA_VERSION.to_le_bytes()
}

#[cfg(test)]
#[path = "../tests/unit/aoa.rs"]
mod tests;
