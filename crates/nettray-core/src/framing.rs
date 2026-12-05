// SPDX-License-Identifier: MIT
use std::io;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::{Framed, LinesCodec, LinesCodecError};

/// Maximum size of one newline-delimited IPC message, excluding the delimiter.
pub const MAX_FRAME_SIZE: usize = 64 * 1024;

/// A newline-delimited, size-limited IPC transport.
///
/// Messages passed to [`write_frame`](Self::write_frame) must be single-line;
/// serialized JSON satisfies this because embedded newlines are escaped.
pub struct IpcFramed<T> {
    inner: Framed<T, LinesCodec>,
}

impl<T> IpcFramed<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    pub fn new(stream: T) -> Self {
        let codec = LinesCodec::new_with_max_length(MAX_FRAME_SIZE);
        Self {
            inner: Framed::new(stream, codec),
        }
    }

    pub async fn read_frame(&mut self) -> io::Result<Option<String>> {
        match self.inner.next().await {
            Some(Ok(frame)) => Ok(Some(frame)),
            Some(Err(error)) => Err(map_codec_error(error)),
            None => Ok(None),
        }
    }

    pub async fn write_frame(&mut self, frame: &str) -> io::Result<()> {
        if frame.len() > MAX_FRAME_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("IPC frame exceeds {MAX_FRAME_SIZE} bytes"),
            ));
        }
        if frame.contains('\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IPC frame contains an unescaped newline",
            ));
        }

        self.inner
            .send(frame.to_owned())
            .await
            .map_err(map_codec_error)
    }

    /// Recover the underlying stream after a fatal framing error.
    pub fn into_inner(self) -> T {
        self.inner.into_inner()
    }
}

fn map_codec_error(error: LinesCodecError) -> io::Error {
    match error {
        LinesCodecError::MaxLineLengthExceeded => io::Error::new(
            io::ErrorKind::InvalidData,
            format!("IPC frame exceeds {MAX_FRAME_SIZE} bytes"),
        ),
        LinesCodecError::Io(error) => error,
    }
}
