use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::{BufMut, Bytes, BytesMut};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncRead;
pub use tokio_util::codec::LengthDelimitedCodec;
use tokio_util::io::poll_read_buf;

use crate::protocol::{self, ClientConnect, ClientHello, ServerConnectResponse};

/// Maximum frame length for the control plane codec.
///
/// Control messages (`ClientHello`, `ClientConnect`, `ServerConnectResponse`,
/// `ServerAuthResponse`) are small by construction — typically <1 KiB.
/// 64 KiB is generous for opaque `options` payloads while keeping the
/// memory amplification factor bounded against malicious senders.
pub const MAX_CONTROL_FRAME_LENGTH: usize = 64 * 1024;

/// Maximum frame length for any future data-plane codec [8 MB].
///
/// Currently unused by the protocol (bulk data is sent raw over streams),
/// but kept as a public ceiling for downstream consumers building on this
/// codec.
pub const MAX_FRAME_LENGTH: usize = 8 * 1024 * 1024;

/// Messages sent from client to server.
///
/// These messages are sent over the control stream during authentication
/// or over data streams for connection establishment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMessage {
    /// Initial authentication message containing credentials.
    Hello(ClientHello),
    /// Connection request to establish a tunnel to a destination address.
    Connect(ClientConnect),
}

/// Messages sent from server to client.
///
/// These messages are responses to client requests, sent over
/// the same stream as the corresponding request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMessage {
    /// Response to a connection request, indicating success or failure.
    ConnectResponse(ServerConnectResponse),
}

/// Creates a length-delimited codec for control-plane messages.
///
/// The codec uses a 4-byte big-endian length prefix, followed by the message
/// payload. Frame size is capped at `MAX_CONTROL_FRAME_LENGTH` to prevent a
/// malicious sender from forcing the receiver to allocate megabytes of memory
/// before the control message is rejected.
///
/// All current uses of this codec are control flow (auth handshake,
/// connect request/response). Bulk data is forwarded raw, not through this
/// codec.
pub fn length_codec() -> LengthDelimitedCodec {
    LengthDelimitedCodec::builder()
        .length_field_offset(0)
        .length_field_length(4)
        .length_adjustment(0)
        .num_skip(4)
        .max_frame_length(MAX_CONTROL_FRAME_LENGTH)
        .new_codec()
}

/// Length prefix size in bytes (u32 = 4 bytes)
pub const LENGTH_PREFIX_SIZE: usize = 4;

/// Encodes a message with the length prefix that [`length_codec`] uses.
pub fn encode_message<T: Serialize>(message: &T) -> io::Result<Bytes> {
    let payload = protocol::encode(message)?;
    let mut frame = BytesMut::with_capacity(LENGTH_PREFIX_SIZE + payload.len());
    frame.put_u32(payload.len() as u32);
    frame.put_slice(&payload);
    Ok(frame.freeze())
}

/// Reads one message.
///
/// In contrast to a [`Framed`](tokio_util::codec::Framed) stream it takes
/// nothing that follows the message, so that the stream can be used directly
/// afterwards.
#[derive(Debug, Default)]
pub struct MessageReader {
    frame: BytesMut,
}

impl MessageReader {
    pub fn poll_read<S, T>(&mut self, cx: &mut Context<'_>, stream: &mut S) -> Poll<io::Result<T>>
    where
        S: AsyncRead + Unpin,
        T: DeserializeOwned,
    {
        loop {
            let size = match self.frame.first_chunk() {
                Some(prefix) => {
                    let length = u32::from_be_bytes(*prefix) as usize;
                    if length > MAX_CONTROL_FRAME_LENGTH {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "message is too long",
                        )));
                    }
                    LENGTH_PREFIX_SIZE + length
                }
                None => LENGTH_PREFIX_SIZE,
            };
            let missing = size - self.frame.len();
            if missing == 0 {
                return Poll::Ready(protocol::decode(&self.frame[LENGTH_PREFIX_SIZE..]));
            }
            let mut buf = (&mut self.frame).limit(missing);
            if ready!(poll_read_buf(Pin::new(&mut *stream), cx, &mut buf))? == 0 {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stream closed before a complete message arrived",
                )));
            }
        }
    }
}

/// Reads one message, and nothing that follows it.
///
/// Not cancel safe, because a part of the message may be lost.
pub async fn read_message<S, T>(stream: &mut S) -> io::Result<T>
where
    S: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut reader = MessageReader::default();
    poll_fn(|cx| reader.poll_read(cx, stream)).await
}

#[cfg(test)]
mod tests {
    use bytes::{Bytes, BytesMut};
    use tokio_util::codec::{Decoder, Encoder};

    use super::*;
    use crate::protocol::{
        ClientHello, ConnectErrorKind, PROTOCOL_VERSION, ServerConnectResponse, decode, encode,
    };

    #[tokio::test]
    async fn read_message_takes_no_more_than_the_message() {
        let message = ServerConnectResponse::Err {
            kind: ConnectErrorKind::TimedOut,
            message: "too slow".into(),
        };
        let mut data = encode_message(&message).unwrap().to_vec();
        // The same format as the codec
        let mut buf = BytesMut::from(&data[..]);
        let payload = length_codec().decode(&mut buf).unwrap().unwrap();
        assert_eq!(decode::<ServerConnectResponse>(&payload).unwrap(), message);

        data.extend_from_slice(b"more");
        let mut stream = &data[..];
        let read: ServerConnectResponse = read_message(&mut stream).await.unwrap();
        assert_eq!(read, message);
        assert_eq!(stream, b"more");
    }

    #[tokio::test]
    async fn read_message_rejects_what_is_incomplete_or_too_long() {
        let data = encode_message(&ServerConnectResponse::Ok).unwrap();
        for len in 0..data.len() {
            let error = read_message::<_, ServerConnectResponse>(&mut &data[..len])
                .await
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        }

        let length = (MAX_CONTROL_FRAME_LENGTH as u32 + 1).to_be_bytes();
        let error = read_message::<_, ServerConnectResponse>(&mut &length[..])
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    // ── Group G: length_codec() encoder / decoder ────────────────────────────

    #[test]
    fn test_length_codec_encode_decode_roundtrip() {
        let mut codec = length_codec();
        let mut buf = BytesMut::new();
        Encoder::<Bytes>::encode(&mut codec, Bytes::from_static(b"hello world"), &mut buf).unwrap();
        let decoded = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(decoded.as_ref(), b"hello world");
    }

    #[test]
    fn test_length_codec_encode_decode_empty_frame() {
        let mut codec = length_codec();
        let mut buf = BytesMut::new();
        Encoder::<Bytes>::encode(&mut codec, Bytes::new(), &mut buf).unwrap();
        let decoded = codec.decode(&mut buf).unwrap().unwrap();
        assert!(decoded.is_empty());
    }

    #[test]
    fn test_length_codec_partial_data_returns_none() {
        let mut codec = length_codec();
        let mut buf = BytesMut::from(&[0u8, 0][..]);
        let result = codec.decode(&mut buf).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_length_codec_multi_frame_sequence() {
        let mut codec = length_codec();
        let mut buf = BytesMut::new();
        Encoder::<Bytes>::encode(&mut codec, Bytes::from_static(b"first"), &mut buf).unwrap();
        Encoder::<Bytes>::encode(&mut codec, Bytes::from_static(b"second"), &mut buf).unwrap();
        let first = codec.decode(&mut buf).unwrap().unwrap();
        let second = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(first.as_ref(), b"first");
        assert_eq!(second.as_ref(), b"second");
    }

    #[test]
    fn test_length_codec_frame_at_exact_max_size() {
        let mut codec = length_codec();
        let mut buf = BytesMut::new();
        let payload = Bytes::from(vec![0u8; MAX_CONTROL_FRAME_LENGTH]);
        Encoder::<Bytes>::encode(&mut codec, payload.clone(), &mut buf).unwrap();
        let decoded = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(decoded.len(), MAX_CONTROL_FRAME_LENGTH);
    }

    #[test]
    fn test_length_codec_frame_exceeds_max_size_rejected() {
        let mut codec = length_codec();
        // Craft a 4-byte big-endian length prefix exceeding MAX_CONTROL_FRAME_LENGTH
        let oversized_len = (MAX_CONTROL_FRAME_LENGTH + 1) as u32;
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&oversized_len.to_be_bytes());
        buf.extend_from_slice(&[0u8; 16]); // some dummy bytes after the prefix
        let result = codec.decode(&mut buf);
        assert!(result.is_err(), "expected error for oversized frame");
    }

    #[test]
    fn test_length_codec_length_prefix_is_4_bytes() {
        let mut codec = length_codec();
        let mut buf = BytesMut::new();
        let payload = Bytes::from(vec![99u8; 16]);
        Encoder::<Bytes>::encode(&mut codec, payload, &mut buf).unwrap();
        assert_eq!(buf.len(), LENGTH_PREFIX_SIZE + 16);
    }

    // ── Group H: ClientMessage / ServerMessage roundtrips ────────────────────

    #[test]
    fn test_client_message_hello_roundtrip() {
        let msg = ClientMessage::Hello(ClientHello {
            version: PROTOCOL_VERSION,
            secret: [1u8; 32],
            options: Bytes::new(),
        });
        let bytes = encode(&msg).unwrap();
        let decoded: ClientMessage = decode(&bytes).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn test_server_message_connect_response_roundtrip() {
        // Ok variant
        let ok = ServerMessage::ConnectResponse(ServerConnectResponse::Ok);
        let bytes = encode(&ok).unwrap();
        let decoded: ServerMessage = decode(&bytes).unwrap();
        assert_eq!(decoded, ok);

        // Err variant
        let err_msg = ServerMessage::ConnectResponse(ServerConnectResponse::Err {
            kind: ConnectErrorKind::TimedOut,
            message: "timed out".to_string(),
        });
        let bytes = encode(&err_msg).unwrap();
        let decoded: ServerMessage = decode(&bytes).unwrap();
        assert_eq!(decoded, err_msg);
    }
}
