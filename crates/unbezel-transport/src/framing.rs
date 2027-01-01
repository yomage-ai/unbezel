use std::time::{Duration, Instant};

use bytes::Bytes;
use quinn::{RecvStream, SendStream};
use unbezel_proto::{
    ControlHandshakeV4, ControlMessage, DatagramFrame, MAX_V4_HANDSHAKE_BYTES, decode_frame,
    decode_v4_handshake, encode_frame, encode_frame_into, encode_v4_handshake,
};

use crate::error::TransportError;

/// Stream header byte identifying the legacy v3 high-priority reliable control lane.
pub const STREAM_TAG_CONTROL: u8 = 0x01;

/// Stream header byte identifying a low-priority bulk transfer stream.
pub const STREAM_TAG_BULK: u8 = 0x02;

/// Stream header byte identifying the unified Control Protocol v4 (`unbezel/2`) control lane.
pub const STREAM_TAG_CONTROL_V4: u8 = 0x04;

/// Maximum single control message payload length (1 MiB).
pub const MAX_CONTROL_FRAME_BYTES: usize = 1024 * 1024;

/// Maximum stack buffer size for unreliable datagram encoding.
const DATAGRAM_STACK_BUF: usize = 64;

/// Maximum stack-encoded payload size for single-write coalesced control frames.
const CONTROL_COALESCE_STACK_PAYLOAD: usize = 512;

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
///
/// Coalesces the 4-byte length prefix and payload into a single `write_all` call (using a
/// stack buffer when `payload.len() <= 512` to avoid heap allocation on hot control traffic).
pub async fn write_control_frame(
    send: &mut SendStream,
    msg: &ControlMessage,
) -> Result<(), TransportError> {
    let mut stack = [0u8; 4 + CONTROL_COALESCE_STACK_PAYLOAD];
    if let Ok(encoded) = encode_frame_into(msg, &mut stack[4..]) {
        let len = encoded.len();
        let len_u32 = u32::try_from(len)
            .map_err(|_| TransportError::Handshake("control frame exceeds u32 length".to_owned()))?;
        stack[..4].copy_from_slice(&len_u32.to_be_bytes());
        send.write_all(&stack[..4 + len]).await?;
        return Ok(());
    }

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
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&payload);
    send.write_all(&frame).await?;
    Ok(())
}

/// Writes a validated, length-prefixed Control Protocol v4 handshake envelope onto the control
/// stream, optionally prefixed by [`STREAM_TAG_CONTROL_V4`] (used on the client's opening write).
pub async fn write_v4_handshake_frame(
    send: &mut SendStream,
    include_stream_tag: bool,
    handshake: &ControlHandshakeV4,
) -> Result<(), TransportError> {
    let payload = encode_v4_handshake(handshake)?;
    let len = u32::try_from(payload.len())
        .map_err(|_| TransportError::Handshake("v4 handshake exceeds u32 length".to_owned()))?;
    let prefix_len = usize::from(include_stream_tag);
    let mut frame = Vec::with_capacity(prefix_len + 4 + payload.len());
    if include_stream_tag {
        frame.push(STREAM_TAG_CONTROL_V4);
    }
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&payload);
    send.write_all(&frame).await?;
    Ok(())
}

/// Reads and strictly validates a length-prefixed Control Protocol v4 handshake envelope.
///
/// Enforces [`MAX_V4_HANDSHAKE_BYTES`] before allocating the payload buffer so oversized or
/// malicious frames cannot trigger unbounded memory growth.
pub async fn read_v4_handshake_frame(
    recv: &mut RecvStream,
    expect_stream_tag: bool,
) -> Result<Option<ControlHandshakeV4>, TransportError> {
    if expect_stream_tag {
        let mut tag = [0u8; 1];
        match recv.read_exact(&mut tag).await {
            Ok(()) => {}
            Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
            Err(e) => return Err(TransportError::ReadExact(e)),
        }
        if tag[0] != STREAM_TAG_CONTROL_V4 {
            return Err(TransportError::Handshake(format!(
                "expected v4 control stream tag {STREAM_TAG_CONTROL_V4:#x}, got {:#x}",
                tag[0]
            )));
        }
    }

    let mut len_buf = [0u8; 4];
    match recv.read_exact(&mut len_buf).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(TransportError::ReadExact(e)),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_V4_HANDSHAKE_BYTES {
        return Err(TransportError::Handshake(format!(
            "incoming v4 handshake size {len} exceeds limit {MAX_V4_HANDSHAKE_BYTES}"
        )));
    }
    let mut payload = vec![0u8; len];
    recv.read_exact(&mut payload).await?;
    let handshake = decode_v4_handshake(&payload)?;
    Ok(Some(handshake))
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

    let chunk_len = chunk_size.clamp(4 * 1024, 1024 * 1024);
    let chunk = Bytes::from(vec![0xA5u8; chunk_len]);
    let mut remaining = total_bytes;
    while remaining > 0 {
        let to_write = (remaining as usize).min(chunk.len());
        send.write_chunk(chunk.slice(..to_write)).await?;
        remaining -= to_write as u64;
    }
    send.finish()
        .map_err(|e| TransportError::Handshake(e.to_string()))?;
    // Wait for peer acknowledgement of FIN (or STOP_SENDING) so `elapsed` reflects true
    // end-to-end wire transfer completion rather than local send-window queueing.
    let _ = send.stopped().await;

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

    let mut received: u64 = 0;
    while let Some(chunk) = recv
        .read_chunk(512 * 1024, true)
        .await
        .map_err(|e| match e {
            quinn::ReadError::ConnectionLost(ce) => TransportError::Connection(ce),
            other => TransportError::Handshake(format!("bulk read failed: {other}")),
        })?
    {
        received += chunk.bytes.len() as u64;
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
