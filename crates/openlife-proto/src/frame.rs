//! CarLife inner messages. USB adds an eight-byte big-endian envelope
//! containing the channel and inner message length. TCP dedicates a stream
//! to each channel and omits that envelope.
//!
//! The CarLife message header is either eight or twelve bytes, also big endian.
//! Which one it is depends on the channel, and so does the cap on how large a
//! body may be:
//!
//! ```text
//! cmd, touch            [2B bodyLen][2B reserved][4B serviceType]      cmd 40K, touch 10K
//! video, media, tts, vr, vehicle [4B bodyLen][4B timestamp][4B serviceType]
//! ```
//!
//! Control messages carry protobuf. Media channels can carry raw audio or video.
//!
//! Every number below is the one the reference implementations use:
//! CarLifeVehicleLib's `CTranRecvPackageProcess.h` (`CMD_HEAD_LEN` and friends,
//! `E_CHANNEL_TYPE`, `EPackageHeadType`) and CarLifePort's `link/bridge.c`, which
//! is the same set read off a working car.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt};

mod outer;
pub use outer::{outer_head, parse_outer_head, read_chunk, write_chunk};

/// Which of the multiplexed channels a chunk belongs to. They are all
/// carried on one bulk pipe; this is the only thing that tells them apart.
pub const CMD: u32 = 1;
pub const VIDEO: u32 = 2;
pub const MEDIA: u32 = 3;
pub const TTS: u32 = 4;
pub const VR: u32 = 5;
pub const TOUCH: u32 = 6;
/// Dedicated vehicle data stream. Older units send these services on CMD.
pub const VEHICLE: u32 = 7;

/// The outer header, the same for every channel.
pub const OUTER_HEAD: usize = 8;

/// The largest CarLife message that may follow it. The reference uses 640 KB,
/// which is the video body's 600 KB plus its header and room to spare.
pub const MAX_MESSAGE: u32 = 640 * 1024;

/// The whole message, header and body, on its way somewhere.
#[derive(Debug, Clone)]
pub struct Chunk {
    pub channel: u32,
    pub body: Vec<u8>,
}

/// One decoded message: the header split off, the body left as protobuf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// The full 32-bit value, channel prefix included. Which channel it names
    /// is already known from the chunk it came in on, so it is kept whole.
    pub service_type: u32,
    /// Present on media and vehicle channels. CMD and TOUCH reserve two bytes instead.
    pub timestamp_ms: Option<u32>,
    pub body: Vec<u8>,
}

/// Wire header format for channel 7 (`VEHICLE` / `DATA`, TCP port 9440).
///
/// Only Xiaomi CarWith (HyperCar `f35a6531`) has been observed using 8-byte
/// `Data8` headers here; Baidu CarLife (`CarLifeVehicleLib`), PC HU
/// `car_data_sender` (`966b0e67`), HeadSwap, and WheelPlay all use 12-byte
/// `Vehicle12` headers. Other OEM CarLife-compat implementations remain
/// unverified, so `Vehicle12` stays the default and `Data8` is opt-in per
/// dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Channel7Mode {
    /// Standard CarLife vehicle channel: 12-byte header with timestamp.
    #[default]
    Vehicle12,
    /// Xiaomi CarWith DATA channel on port 9440: 8-byte command-style header,
    /// allowing command (`0x0001_xxxx`) and vehicle (`0x0007_xxxx`) service
    /// numbers.
    Data8,
}

/// How long the CarLife header is on this channel.
pub fn head_len(channel: u32) -> usize {
    head_len_for(channel, Channel7Mode::Vehicle12)
}

/// How long the CarLife header is on this channel under `mode`.
pub fn head_len_for(channel: u32, mode: Channel7Mode) -> usize {
    match channel {
        CMD | TOUCH => 8,
        VEHICLE if mode == Channel7Mode::Data8 => 8,
        _ => 12,
    }
}

/// How large a body may be on this channel, from the reference's caps.
pub fn max_body(channel: u32) -> u32 {
    match channel {
        CMD => 40 * 1024,
        VIDEO => 600 * 1024,
        MEDIA => 100 * 1024,
        TTS | VR => 50 * 1024,
        TOUCH => 10 * 1024,
        VEHICLE => u16::MAX as u32,
        _ => 0,
    }
}

/// Whether the car sent this, as opposed to us.
///
/// The low half-word's top bit is the direction. Two of the message numbers
/// break the rule — gear and the car-data subscription acknowledgement — and are
/// sent by the car without it, a leftover in the library rather than a second
/// convention. They are listed by name so the exception stays visible.
pub fn from_car(service_type: u32) -> bool {
    const SENT_BY_CAR_DESPITE_THE_BIT: [u32; 2] = [crate::service::HU_GEAR_INFO, 0x0001_0032];
    SENT_BY_CAR_DESPITE_THE_BIT.contains(&service_type) || service_type & 0x8000 != 0
}

/// Builds a message: its channel's header, then the body.
pub fn encode(channel: u32, service_type: u32, timestamp_ms: u32, body: &[u8]) -> Vec<u8> {
    encode_for(
        channel,
        Channel7Mode::Vehicle12,
        service_type,
        timestamp_ms,
        body,
    )
}

/// Builds a message using the given channel-7 header mode.
pub fn encode_for(
    channel: u32,
    mode: Channel7Mode,
    service_type: u32,
    timestamp_ms: u32,
    body: &[u8],
) -> Vec<u8> {
    let size = head_len_for(channel, mode);
    assert!(
        size != 8 || body.len() <= u16::MAX as usize,
        "8-byte CarLife frame body exceeds u16::MAX ({})",
        body.len()
    );
    let mut out = Vec::with_capacity(size + body.len());
    match size {
        8 => {
            out.extend_from_slice(&(body.len() as u16).to_be_bytes());
            // The reserved half-word is filled with zero on the way out, which
            // is what the reference does; nothing reads it.
            out.extend_from_slice(&[0, 0]);
        }
        _ => {
            out.extend_from_slice(&(body.len() as u32).to_be_bytes());
            out.extend_from_slice(&timestamp_ms.to_be_bytes());
        }
    }
    out.extend_from_slice(&service_type.to_be_bytes());
    out.extend_from_slice(body);
    out
}

/// Read one inner message from a dedicated channel without a USB envelope.
pub async fn read_inner<R: AsyncRead + Unpin>(
    reader: &mut R,
    channel: u32,
) -> io::Result<Option<Chunk>> {
    read_inner_for(reader, channel, Channel7Mode::Vehicle12).await
}

/// Read one inner message from a dedicated channel using the given channel-7 mode.
pub async fn read_inner_for<R: AsyncRead + Unpin>(
    reader: &mut R,
    channel: u32,
    mode: Channel7Mode,
) -> io::Result<Option<Chunk>> {
    let size = head_len_for(channel, mode);
    let mut header = [0; 12];
    match fill(reader, &mut header[..size]).await? {
        0 => return Ok(None),
        n if n < size => return Err(io::ErrorKind::UnexpectedEof.into()),
        _ => {}
    }
    // WheelPlay d4398b95 sends its empty video heartbeat with a CMD header.
    if channel == CMD && header[..8] == [0, 0, 0, 0, 0, 2, 0, 2] {
        return Ok(Some(Chunk {
            channel,
            body: header[..size].to_vec(),
        }));
    }
    let total = inner_size_for(channel, mode, &header[..size])?;
    let mut body = vec![0; total];
    body[..size].copy_from_slice(&header[..size]);
    reader.read_exact(&mut body[size..]).await?;
    Ok(Some(Chunk { channel, body }))
}

/// Validate an exact message boundary before sending on a dedicated stream.
pub fn validate_inner(channel: u32, bytes: &[u8]) -> io::Result<()> {
    validate_inner_for(channel, Channel7Mode::Vehicle12, bytes)
}

/// Validate an exact message boundary under the given channel-7 mode.
pub fn validate_inner_for(channel: u32, mode: Channel7Mode, bytes: &[u8]) -> io::Result<()> {
    if channel == CMD && bytes == [0, 0, 0, 0, 0, 2, 0, 2] {
        return Ok(());
    }
    if inner_size_for(channel, mode, bytes)? != bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "inner length mismatch",
        ));
    }
    Ok(())
}

fn inner_size_for(channel: u32, mode: Channel7Mode, bytes: &[u8]) -> io::Result<usize> {
    let size = head_len_for(channel, mode);
    if !(CMD..=VEHICLE).contains(&channel) || bytes.len() < size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid CarLife channel or header",
        ));
    }
    let service = u32::from_be_bytes(bytes[size - 4..size].try_into().unwrap());
    let allowed = match (channel, mode) {
        (VEHICLE, Channel7Mode::Data8) => matches!(service >> 16, CMD | VEHICLE),
        (VEHICLE, Channel7Mode::Vehicle12) => {
            // PC HU car_data_sender (966b0e67) uses command service numbers on port 9440.
            service >> 16 == VEHICLE || crate::service::is_vehicle_data(service)
        }
        _ => service >> 16 == channel,
    };
    if !allowed {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("service {service:#x} on channel {channel}"),
        ));
    }
    let length = body_length(size, bytes);
    if length > max_body(channel) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("channel {channel} body too large: {length}"),
        ));
    }
    Ok(size + length as usize)
}

fn body_length(size: usize, bytes: &[u8]) -> u32 {
    if size == 8 {
        u16::from_be_bytes([bytes[0], bytes[1]]) as u32
    } else {
        u32::from_be_bytes(bytes[..4].try_into().unwrap())
    }
}

/// A view of one inner frame without copying media payloads.
#[derive(Debug, Clone, Copy)]
pub struct MessageRef<'a> {
    pub service_type: u32,
    pub timestamp_ms: Option<u32>,
    pub body: &'a [u8],
}

/// Splits a message back into its header and body.
///
/// `None` means the header describes a body that is not all there, or a body
/// larger than the channel allows — either way the chunk is not usable.
pub fn decode_ref(channel: u32, message: &[u8]) -> Option<MessageRef<'_>> {
    decode_ref_for(channel, Channel7Mode::Vehicle12, message)
}

/// Zero-copy [`decode_ref`] under the given channel-7 mode.
pub fn decode_ref_for(channel: u32, mode: Channel7Mode, message: &[u8]) -> Option<MessageRef<'_>> {
    let head_len = head_len_for(channel, mode);
    if message.len() < head_len {
        return None;
    }
    let body_len = body_length(head_len, message) as usize;
    let timestamp_ms =
        (head_len == 12).then(|| u32::from_be_bytes(message[4..8].try_into().unwrap()));
    if body_len > max_body(channel) as usize || head_len + body_len > message.len() {
        return None;
    }
    let service_type = u32::from_be_bytes([
        message[head_len - 4],
        message[head_len - 3],
        message[head_len - 2],
        message[head_len - 1],
    ]);
    Some(MessageRef {
        service_type,
        timestamp_ms,
        body: &message[head_len..head_len + body_len],
    })
}

/// Owned variant of [`decode`] that reuses `message`'s allocation.
pub fn decode_owned(channel: u32, message: Vec<u8>) -> Option<Message> {
    decode_owned_for(channel, Channel7Mode::Vehicle12, message)
}

/// Owned variant of [`decode_for`] that reuses `message`'s allocation.
pub fn decode_owned_for(channel: u32, mode: Channel7Mode, mut message: Vec<u8>) -> Option<Message> {
    let head_len = head_len_for(channel, mode);
    if message.len() < head_len {
        return None;
    }
    let body_len = body_length(head_len, &message) as usize;
    let timestamp_ms =
        (head_len == 12).then(|| u32::from_be_bytes(message[4..8].try_into().unwrap()));
    if body_len > max_body(channel) as usize || head_len + body_len > message.len() {
        return None;
    }
    let service_type = u32::from_be_bytes([
        message[head_len - 4],
        message[head_len - 3],
        message[head_len - 2],
        message[head_len - 1],
    ]);
    message.drain(..head_len);
    message.truncate(body_len);
    Some(Message {
        service_type,
        timestamp_ms,
        body: message,
    })
}

/// Splits a message back into its header and body under the given channel-7 mode.
pub fn decode_for(channel: u32, mode: Channel7Mode, message: &[u8]) -> Option<Message> {
    let m = decode_ref_for(channel, mode, message)?;
    Some(Message {
        service_type: m.service_type,
        timestamp_ms: m.timestamp_ms,
        body: m.body.to_vec(),
    })
}

/// Owned form of [decode_ref].
pub fn decode(channel: u32, message: &[u8]) -> Option<Message> {
    decode_for(channel, Channel7Mode::Vehicle12, message)
}

/// Fills `buf`, returning how much arrived before the far end stopped.
async fn fill<R: AsyncRead + Unpin>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

#[cfg(test)]
#[path = "../tests/frame/mod.rs"]
mod tests;
