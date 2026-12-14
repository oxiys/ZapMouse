use quinn::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zapmouse_protocol::{
    ClipboardMessage, ControlMessage, MAX_CLIPBOARD_FRAME_BYTES, MAX_CONTROL_FRAME_BYTES,
    ProtocolError, StreamKind, TransferMessage, decode_payload, encode_framed,
};

pub const MAX_TRANSFER_FRAME_BYTES: usize = 512 * 1024;

#[derive(Debug, Error)]
pub enum FramingError {
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("QUIC write error: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("QUIC read exact error: {0}")]
    ReadExact(#[from] quinn::ReadExactError),
}

pub async fn write_stream_kind(send: &mut SendStream, kind: StreamKind) -> Result<(), FramingError> {
    send.write_all(&[kind as u8]).await?;
    Ok(())
}

pub async fn read_stream_kind(recv: &mut RecvStream) -> Result<StreamKind, FramingError> {
    let mut b = [0u8; 1];
    recv.read_exact(&mut b).await?;
    Ok(StreamKind::try_from(b[0])?)
}

pub async fn write_framed_message<T: Serialize>(
    send: &mut SendStream,
    msg: &T,
    max_bytes: usize,
) -> Result<(), FramingError> {
    let bytes = encode_framed(msg, max_bytes)?;
    send.write_all(&bytes).await?;
    Ok(())
}

pub async fn read_framed_message<T: for<'de> Deserialize<'de>>(
    recv: &mut RecvStream,
    max_bytes: usize,
) -> Result<T, FramingError> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > max_bytes {
        return Err(FramingError::Protocol(ProtocolError::FrameTooLarge {
            size: len,
            max: max_bytes,
        }));
    }
    let mut payload = vec![0u8; len];
    recv.read_exact(&mut payload).await?;
    Ok(decode_payload(&payload, max_bytes)?)
}

pub async fn write_control_message(
    send: &mut SendStream,
    msg: &ControlMessage,
) -> Result<(), FramingError> {
    write_framed_message(send, msg, MAX_CONTROL_FRAME_BYTES).await
}

pub async fn read_control_message(recv: &mut RecvStream) -> Result<ControlMessage, FramingError> {
    read_framed_message(recv, MAX_CONTROL_FRAME_BYTES).await
}

pub async fn write_clipboard_message(
    send: &mut SendStream,
    msg: &ClipboardMessage,
) -> Result<(), FramingError> {
    write_framed_message(send, msg, MAX_CLIPBOARD_FRAME_BYTES).await
}

pub async fn read_clipboard_message(
    recv: &mut RecvStream,
) -> Result<ClipboardMessage, FramingError> {
    read_framed_message(recv, MAX_CLIPBOARD_FRAME_BYTES).await
}

pub async fn write_transfer_message(
    send: &mut SendStream,
    msg: &TransferMessage,
) -> Result<(), FramingError> {
    write_framed_message(send, msg, MAX_TRANSFER_FRAME_BYTES).await
}

pub async fn read_transfer_message(recv: &mut RecvStream) -> Result<TransferMessage, FramingError> {
    read_framed_message(recv, MAX_TRANSFER_FRAME_BYTES).await
}
