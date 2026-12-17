use std::time::{Duration, Instant};

use bytes::Bytes;
use quinn::{RecvStream, SendStream};
use unbezel_proto::{ControlMessage, DatagramFrame, decode_frame, encode_frame, encode_frame_into};

use crate::error::TransportError;

/// Stream header byte identifying the high-priority reliable control lane.
pub const STREAM_TAG_CONTROL: u8 = 0x01;

/// Stream header byte identifying a low-priority bulk transfer stream.
pub const STREAM_TAG_BULK: u8 = 0x02;

/// Maximum single control message payload length (1 MiB).
pub const MAX_CONTROL_FRAME_BYTES: usize = 1024 * 1024;

/// Maximum stack buffer size for unreliable datagram encoding.
const DATAGRAM_STACK_BUF: usize = 64;

/// Summary statistics for a completed bulk transfer stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BulkStats {
    pub payload_id: u64,
    pub bytes_transferred: u64,
    pub elapsed: Duration,
}

impl BulkStats {
    pub fn mib_per_sec(&self) -> f64 {
        let secs = self.elapsed.as_secs_f64().max(1e-9);
        (self.bytes_transferred as f64) / (1024.0 * 1024.0) / secs
    }
}

/// Encodes a [`DatagramFrame`] using a fixed stack buffer (no intermediate `Vec`) into `Bytes`.
pub fn encode_datagram_bytes(frame: &DatagramFrame) -> Result<Bytes, TransportError> {
    let mut stack = [0u8; DATAGRAM_STACK_BUF];
    let slice = encode_frame_into(frame, &mut stack)?;
    Ok(Bytes::copy_from_slice(slice))
}

pub fn decode_datagram_bytes(bytes: &[u8]) -> Result<DatagramFrame, TransportError> {
    Ok(decode_frame(bytes)?)
}

/// Writes a length-prefixed [`ControlMessage`] onto the high-priority control stream.
pub async fn write_control_frame(
    send: &mut SendStream,
    msg: &ControlMessage,
) -> Result<(), TransportError> {
    let payload = encode_frame(msg)?;
    let len = u32::try_from(payload.len())
        .map_err(|_| TransportError::Handshake("control frame exceeds u32 length".to_owned()))?;
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(TransportError::Handshake(format!(
            "control frame size {} exceeds limit {}",
            payload.len(),
            MAX_CONTROL_FRAME_BYTES
        )));
    }
    send.write_all(&len.to_be_bytes()).await?;
    send.write_all(&payload).await?;
    Ok(())
}

/// Reads the next length-prefixed [`ControlMessage`]. Returns `Ok(None)` on clean EOF.
pub async fn read_control_frame(
    recv: &mut RecvStream,
) -> Result<Option<ControlMessage>, TransportError> {
    let mut len_buf = [0u8; 4];
    match recv.read_exact(&mut len_buf).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(TransportError::ReadExact(e)),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_CONTROL_FRAME_BYTES {
        return Err(TransportError::Handshake(format!(
            "incoming control frame size {len} exceeds limit {MAX_CONTROL_FRAME_BYTES}"
        )));
    }
    let mut payload = vec![0u8; len];
    recv.read_exact(&mut payload).await?;
    let msg: ControlMessage = decode_frame(&payload)?;
    Ok(Some(msg))
}

/// Writes a tagged bulk stream header + deterministic synthetic/file payload in chunks.
pub async fn write_bulk_stream(
    send: &mut SendStream,
    payload_id: u64,
    total_bytes: u64,
    chunk_size: usize,
) -> Result<BulkStats, TransportError> {
    let started = Instant::now();
    let mut header = [0u8; 17];
    header[0] = STREAM_TAG_BULK;
    header[1..9].copy_from_slice(&payload_id.to_be_bytes());
    header[9..17].copy_from_slice(&total_bytes.to_be_bytes());
    send.write_all(&header).await?;

    let chunk_len = chunk_size.clamp(4 * 1024, 256 * 1024);
    let chunk = vec![0xA5u8; chunk_len];
    let mut remaining = total_bytes;
    while remaining > 0 {
        let to_write = (remaining as usize).min(chunk.len());
        send.write_all(&chunk[..to_write]).await?;
        remaining -= to_write as u64;
    }
    send.finish()
        .map_err(|e| TransportError::Handshake(e.to_string()))?;

    Ok(BulkStats {
        payload_id,
        bytes_transferred: total_bytes,
        elapsed: started.elapsed(),
    })
}

/// Reads and verifies a tagged bulk transfer stream to completion.
pub async fn read_bulk_stream(recv: &mut RecvStream) -> Result<BulkStats, TransportError> {
    let started = Instant::now();
    let mut header = [0u8; 17];
    recv.read_exact(&mut header).await?;
    if header[0] != STREAM_TAG_BULK {
        return Err(TransportError::Handshake(format!(
            "expected bulk stream tag {STREAM_TAG_BULK:#x}, got {:#x}",
            header[0]
        )));
    }
    let mut id_bytes = [0u8; 8];
    id_bytes.copy_from_slice(&header[1..9]);
    let payload_id = u64::from_be_bytes(id_bytes);

    let mut total_bytes_arr = [0u8; 8];
    total_bytes_arr.copy_from_slice(&header[9..17]);
    let expected_bytes = u64::from_be_bytes(total_bytes_arr);

    let mut scratch = vec![0u8; 64 * 1024];
    let mut received: u64 = 0;
    while let Some(n) = recv
        .read(&mut scratch)
        .await
        .map_err(|e| TransportError::Handshake(format!("bulk read failed: {e}")))?
    {
        received += n as u64;
    }
    if received != expected_bytes {
        return Err(TransportError::Handshake(format!(
            "bulk stream truncated: expected {expected_bytes} bytes, received {received}"
        )));
    }

    Ok(BulkStats {
        payload_id,
        bytes_transferred: received,
        elapsed: started.elapsed(),
    })
}
