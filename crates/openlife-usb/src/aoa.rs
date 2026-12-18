//! Shared Android Open Accessory (AOA) constants and host control negotiation.

use anyhow::{ensure, Result};
use std::ops::RangeInclusive;

/// Google Android Open Accessory vendor ID.
pub const AOA_VID: u16 = 0x18d1;
/// Google AOA product IDs (`0x2d00`..=`0x2d05`).
pub const AOA_PIDS: RangeInclusive<u16> = 0x2d00..=0x2d05;
/// Vendor-specific AOA interface triple (`ff/ff/00`).
pub const ACCESSORY_INTERFACE_CLASS: [u8; 3] = [0xff, 0xff, 0x00];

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
