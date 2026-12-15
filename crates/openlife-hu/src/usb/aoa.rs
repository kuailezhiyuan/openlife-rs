use anyhow::{ensure, Result};

/// AOA string descriptors sent to a phone or gadget before `AOA START`.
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
    fn default() -> Self {
        Self {
            manufacturer: "OpenLife".into(),
            model: "CarLife".into(),
            description: "CarLife HU".into(),
            version: "2.0".into(),
            uri: "https://carlife.baidu.com".into(),
            serial: "OpenLife-HU".into(),
        }
    }
}

impl AoaIdentity {
    /// Standard Baidu CarLife AOA identity (`manufacturer="Baidu"`, `model="CarLife"`, `version="1.0"`).
    pub fn baidu() -> Self {
        Self {
            manufacturer: "Baidu".into(),
            model: "CarLife".into(),
            description: "CarLife".into(),
            version: "1.0".into(),
            uri: "https://carlife.baidu.com".into(),
            serial: "OpenLife-HU".into(),
        }
    }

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

/// Google AOA accessory PIDs (`18d1:2d00` and `18d1:2d01`).
pub fn is_accessory(vid: u16, pid: u16) -> bool {
    matches!((vid, pid), (0x18d1, 0x2d00 | 0x2d01))
}

/// Whether a USB device should be considered for connection or AOA switching.
///
/// Hubs (`device_class == 0x09`) are always excluded from AOA probing.
pub fn is_candidate(vid: u16, pid: u16, device_class: u8, allow_switch: bool) -> bool {
    is_accessory(vid, pid) || (allow_switch && device_class != 0x09)
}
