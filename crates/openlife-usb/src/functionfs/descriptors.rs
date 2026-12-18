//! What has to be on the wire before CarLife is: the descriptors the kernel
//! reads out of the FunctionFS control endpoint, and the three requests a head
//! unit sends to ask a device to become an accessory.
//!
//! Bytes and parsing only, with no I/O in them, so the tests here run anywhere;
//! `usb` is the part that needs the board.

/// The descriptor header, version 2: the descriptors that follow are counted per
/// speed rather than one blob per speed. `uapi/linux/usb/functionfs.h`.
const DESCRIPTORS_MAGIC_V2: u32 = 3;
/// The strings blob's own magic, which is not the same one.
const STRINGS_MAGIC: u32 = 2;

/// Which speeds have descriptors below.
const HAS_FS_DESC: u32 = 1;
const HAS_HS_DESC: u32 = 2;
/// Ask for every control request, whatever it is addressed to. Without it the
/// kernel answers device-addressed requests itself and the three below never
/// reach this program, which is the whole reason the endpoint is useful.
const ALL_CTRL_RECIP: u32 = 64;

use crate::aoa::{ACCESSORY_INTERFACE_CLASS, AOA_PIDS, AOA_VID};

/// The interface's own form: class `ff`/`ff`/`00`, which is what both a head
/// unit and the reference implementation look for.
const INTERFACE_CLASS: [u8; 3] = ACCESSORY_INTERFACE_CLASS;

/// Placeholder endpoint addresses. FunctionFS hands both to the controller's own
/// allocator (`usb_ep_autoconfig`), which rewrites them and keeps the direction,
/// so what is written here is only the pair and their order. The order is not
/// free: a head unit takes the interface's endpoints by position, and the one it
/// reads is the first. A real phone's accessory interface has the same order.
const ENDPOINT_IN: u8 = 0x81;
const ENDPOINT_OUT: u8 = 0x02;

/// What one bulk transfer carries at each speed.
const BULK_MAX_FS: u16 = 64;
const BULK_MAX_HS: u16 = 512;

const DESCRIPTOR_ENDPOINT: u8 = 5;
const DESCRIPTOR_INTERFACE: u8 = 4;
const TRANSFER_BULK: u8 = 2;

/// The descriptor blob for the accessory interface: one interface, two bulk
/// endpoints, described once for each of the two speeds a full-speed controller
/// may pick from.
pub fn descriptors() -> Vec<u8> {
    let mut blob = Vec::with_capacity(66);

    blob.extend_from_slice(&DESCRIPTORS_MAGIC_V2.to_le_bytes());
    let length_at = blob.len();
    blob.extend_from_slice(&0u32.to_le_bytes()); // filled in below, once it is known
    blob.extend_from_slice(&(HAS_FS_DESC | HAS_HS_DESC | ALL_CTRL_RECIP).to_le_bytes());
    // Three descriptors per speed: the interface and its two endpoints.
    blob.extend_from_slice(&3u32.to_le_bytes());
    blob.extend_from_slice(&3u32.to_le_bytes());

    for max_packet in [BULK_MAX_FS, BULK_MAX_HS] {
        blob.extend_from_slice(&interface());
        blob.extend_from_slice(&bulk(ENDPOINT_IN, max_packet));
        blob.extend_from_slice(&bulk(ENDPOINT_OUT, max_packet));
    }

    let length = blob.len() as u32;
    blob[length_at..length_at + 4].copy_from_slice(&length.to_le_bytes());
    blob
}

/// The interface descriptor. Endpoint addresses and numbers are FunctionFS's to
/// assign; the two written here are placeholders.
fn interface() -> [u8; 9] {
    [
        9,
        DESCRIPTOR_INTERFACE,
        0, // interface number
        0, // alternate setting
        2, // endpoints
        INTERFACE_CLASS[0],
        INTERFACE_CLASS[1],
        INTERFACE_CLASS[2],
        0, // no interface string: this device is not named over USB descriptors
    ]
}

/// One bulk endpoint descriptor.
fn bulk(address: u8, max_packet: u16) -> [u8; 7] {
    [
        7,
        DESCRIPTOR_ENDPOINT,
        address,
        TRANSFER_BULK,
        (max_packet & 0xff) as u8,
        (max_packet >> 8) as u8,
        0, // interval: nothing for bulk
    ]
}

/// The strings blob, with no strings in it.
///
/// It is not optional. FunctionFS writes descriptors and then strings, and the
/// instance stays unregistered until the second write has landed, and the
/// controller refuses to bind a gadget whose function is unregistered.
pub fn strings() -> [u8; 16] {
    let mut blob = [0u8; 16];
    blob[0..4].copy_from_slice(&STRINGS_MAGIC.to_le_bytes());
    blob[4..8].copy_from_slice(&16u32.to_le_bytes());
    // Two counts and their offset tables, both zero: nothing to point at.
    blob
}

/// The version answered to the first of the three requests. Version 2 is what a
/// head unit of this age was written against, and the two implementations this
/// was checked against accept either.
pub const AOA_VERSION: u16 = 2;

/// One control request, as FunctionFS hands it over: the eight bytes of the
/// setup packet, in the order the kernel has them.
#[derive(Debug, PartialEq, Eq)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

const DIRECTION_IN: u8 = 0x80;
const TYPE_MASK: u8 = 0x60;
const TYPE_VENDOR: u8 = 0x40;

const REQUEST_GET_PROTOCOL: u8 = 51;
const REQUEST_SEND_STRING: u8 = 52;
const REQUEST_START: u8 = 53;

impl Setup {
    /// Unpacks a setup packet. `None` only when there are not eight bytes of it.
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

    /// Which way the data stage goes, for a line in the log.
    pub fn direction(&self) -> &'static str {
        if self.request_type & DIRECTION_IN != 0 {
            "in"
        } else {
            "out"
        }
    }

    /// The request, when it is one of the three that ask a device to become an
    /// accessory. Anything else is the kernel's or nobody's, and this device
    /// answers only these.
    pub fn accessory(&self) -> Option<Accessory> {
        if self.request_type & TYPE_MASK != TYPE_VENDOR {
            return None;
        }
        match self.request {
            REQUEST_GET_PROTOCOL => Some(Accessory::GetProtocol),
            REQUEST_SEND_STRING => Some(Accessory::Identify {
                index: self.index as usize,
            }),
            REQUEST_START => Some(Accessory::Start),
            _ => None,
        }
    }
}

/// What a head unit asks for, in the order it asks: which version of the
/// protocol the device speaks, what it should call itself, and that it should
/// come back as an accessory.
#[derive(Debug, PartialEq, Eq)]
pub enum Accessory {
    GetProtocol,
    Identify { index: usize },
    Start,
}

/// The answer to `GetProtocol`, in the byte order the protocol wants it: two
/// little-endian bytes, low first.
pub fn version_reply() -> [u8; 2] {
    AOA_VERSION.to_le_bytes()
}

/// The numbers the device carries: the accessory's own, which a head unit checks
/// before it will talk CarLife at all.
///
/// One pair, not two. A phone comes up as itself and is switched by a `start
/// accessory` request; this device is the accessory from the moment it is on the
/// bus, so a head unit that decides by numbers finds what it is looking for on
/// the first enumeration rather than on the second.
const ACCESSORY_VID: u16 = AOA_VID;
const ACCESSORY_PID: u16 = *AOA_PIDS.start();

/// What a host reads before it reads anything else: the numbers and the three
/// strings of a USB device descriptor. The interface it also reads comes from
/// `descriptors`, and is the same in both forms.
pub struct Identity {
    pub vid: u16,
    pub pid: u16,
    pub manufacturer: String,
    pub product: String,
    pub serial: String,
}

impl Identity {
    /// What the device presents from the moment it is on the bus: the accessory
    /// a head unit talks CarLife to, with no handshake in front of it.
    ///
    /// The product and the serial are what the machine is called: a head unit
    /// that keeps a device apart from the next one it sees has these strings to
    /// do it with, and a name that is the same on every board is no use for that.
    pub fn accessory(name: &str, manufacturer: &str) -> Self {
        Self {
            vid: ACCESSORY_VID,
            pid: ACCESSORY_PID,
            manufacturer: manufacturer.to_string(),
            product: name.to_string(),
            serial: name.to_string(),
        }
    }

    /// For a line in the log.
    pub fn describe(&self) -> String {
        format!(
            "{:04x}:{:04x} as {} / {}",
            self.vid, self.pid, self.manufacturer, self.product
        )
    }
}

#[cfg(test)]
#[path = "../../tests/unit/descriptors.rs"]
mod tests;
