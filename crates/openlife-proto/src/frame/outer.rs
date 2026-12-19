//! USB channel envelope. TCP never reads or writes this header.
use super::{fill, head_len, max_body, Chunk, CMD, MAX_MESSAGE, OUTER_HEAD, VEHICLE};
use std::io;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

/// The eight bytes that precede a message, addressed to one channel.
pub fn outer_head(channel: u32, length: usize) -> [u8; OUTER_HEAD] {
    let mut head = [0u8; OUTER_HEAD];
    head[0..4].copy_from_slice(&channel.to_be_bytes());
    head[4..8].copy_from_slice(&(length as u32).to_be_bytes());
    head
}

/// Validates and unpacks the 8-byte USB envelope `(channel, payload_len)`.
pub fn parse_outer_head(head: &[u8; OUTER_HEAD]) -> io::Result<(u32, usize)> {
    let channel = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let length = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
    let head_len = head_len(channel);
    if !(CMD..=VEHICLE).contains(&channel)
        || length < head_len
        || length as u32 > MAX_MESSAGE
        || (length - head_len) as u32 > max_body(channel)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("channel {channel:#x} with a length of {length}"),
        ));
    }
    Ok((channel, length))
}

/// Reads one chunk, waiting for all of it.
///
/// `Ok(None)` means the far end went away between chunks, which is the only
/// clean way this ends; a short read inside a chunk is an error, because there
/// is no way to tell a truncated message from a desynchronised pipe.
pub async fn read_chunk<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<Chunk>> {
    let mut head = [0u8; OUTER_HEAD];
    match fill(reader, &mut head).await? {
        0 => return Ok(None),
        n if n < OUTER_HEAD => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
        _ => {}
    }

    let (channel, length) = parse_outer_head(&head)?;

    let mut body = vec![0u8; length];
    if fill(reader, &mut body).await? < length {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    Ok(Some(Chunk { channel, body }))
}

/// Writes one message, header first.
///
/// The two writes are on purpose: the header is what lets the other end start
/// looking at the body, and a video frame can be six hundred kilobytes. The
/// writer below this is what has to keep any single transfer under the endpoint's
/// limit.
pub async fn write_chunk<W: AsyncWrite + Unpin>(
    writer: &mut W,
    channel: u32,
    message: &[u8],
) -> io::Result<()> {
    writer
        .write_all(&outer_head(channel, message.len()))
        .await?;
    writer.write_all(message).await?;
    writer.flush().await
}
