//! Length-prefixed frames, used on the streams of the mesh's protocols.
//!
//! Each frame is a big-endian `u16` payload length followed by the payload.

use std::io;

use libp2p::futures::{AsyncRead, AsyncReadExt};

/// Appends a frame with `payload` to `buf`.
///
/// Panics if `payload` doesn't fit the `u16` length prefix.
pub(crate) fn encode_frame(buf: &mut Vec<u8>, payload: &[u8]) {
    let len = u16::try_from(payload.len()).expect("frame payload is too long");
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(payload);
}

/// Reads the payload of the next frame, which must be between 1 and `max_len` bytes long.
///
/// Returns `None` if the stream ended between frames.
pub(crate) async fn read_frame<R>(reader: &mut R, max_len: usize) -> io::Result<Option<Vec<u8>>>
where
    R: AsyncRead + Unpin,
{
    // The first byte is read on its own to tell a clean end of the stream (0 bytes read, `None`)
    // from an end in the middle of a frame (`read_exact` fails with `UnexpectedEof`).
    let mut len = [0u8; 2];
    if reader.read(&mut len[..1]).await? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut len[1..]).await?;

    let len = usize::from(u16::from_be_bytes(len));
    if len == 0 || len > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame length {len}"),
        ));
    }

    let mut payload = vec![0; len];
    reader.read_exact(&mut payload).await?;
    Ok(Some(payload))
}
