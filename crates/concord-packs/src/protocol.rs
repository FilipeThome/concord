use concord_graph::FileFacts;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{self, Read, Write};

/// Largest frame either side accepts. A source file is at most a few
/// megabytes and JSON escaping at worst multiplies it by six.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Version of the frame protocol, announced by the worker in [`Ready`].
pub const PROTOCOL_VERSION: u32 = 1;

/// First frame a worker writes, once its grammar is loaded. Waiting for it
/// is how the client tells a slow start from a slow file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ready {
    pub protocol: u32,
}

/// One file to extract. Only the text travels: facts depend on content, not
/// on the path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub text: String,
}

/// The worker's answer to one [`Request`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Response {
    Facts(FileFacts),
    /// The file could not be extracted. There are no partial facts.
    Error(String),
}

/// Why a frame could not be read or written.
#[derive(Debug)]
#[non_exhaustive]
pub enum FrameError {
    /// The stream failed or ended inside a frame.
    Io(io::Error),
    /// The frame is longer than [`MAX_FRAME_BYTES`].
    TooLarge(usize),
    /// The payload is not the expected JSON.
    Json(serde_json::Error),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::Io(e) => write!(f, "frame stream failed: {e}"),
            FrameError::TooLarge(len) => write!(
                f,
                "frame of {len} bytes exceeds the limit of {MAX_FRAME_BYTES} bytes"
            ),
            FrameError::Json(e) => write!(f, "malformed frame: {e}"),
        }
    }
}

impl std::error::Error for FrameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FrameError::Io(e) => Some(e),
            FrameError::Json(e) => Some(e),
            FrameError::TooLarge(_) => None,
        }
    }
}

impl From<io::Error> for FrameError {
    fn from(e: io::Error) -> Self {
        FrameError::Io(e)
    }
}

/// `value` as one frame: a little-endian `u32` length, then that many bytes
/// of JSON.
pub(crate) fn encode_frame<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, FrameError> {
    let mut frame = vec![0u8; 4];
    serde_json::to_writer(&mut frame, value).map_err(FrameError::Json)?;
    let len = frame.len() - 4;
    if len > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge(len));
    }
    // MAX_FRAME_BYTES fits in a u32, so the length does too.
    frame[..4].copy_from_slice(&(len as u32).to_le_bytes());
    Ok(frame)
}

/// The payload of the next frame, or `None` when the stream ends cleanly
/// between two frames.
pub(crate) fn read_frame_bytes<R: Read>(reader: &mut R) -> Result<Option<Vec<u8>>, FrameError> {
    let mut prefix = [0u8; 4];
    let mut filled = 0;
    while filled < prefix.len() {
        match reader.read(&mut prefix[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    let len = u32::from_le_bytes(prefix) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge(len));
    }
    // Grows as bytes arrive: a prefix that lies about the length reserves
    // nothing.
    let mut payload = Vec::new();
    reader.take(len as u64).read_to_end(&mut payload)?;
    if payload.len() != len {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    Ok(Some(payload))
}

/// Writes `value` as one frame and flushes.
pub fn write_frame<W: Write, T: Serialize + ?Sized>(
    writer: &mut W,
    value: &T,
) -> Result<(), FrameError> {
    let frame = encode_frame(value)?;
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

/// Reads one frame, or `None` when the stream ends cleanly between two
/// frames.
pub fn read_frame<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<Option<T>, FrameError> {
    match read_frame_bytes(reader)? {
        Some(payload) => serde_json::from_slice(&payload)
            .map(Some)
            .map_err(FrameError::Json),
        None => Ok(None),
    }
}

/// The worker side of the protocol: announces [`Ready`], then answers one
/// [`Response`] per [`Request`] until the reader ends.
///
/// Call it only after everything slow (loading the grammar) is done, and
/// give it the process's real stdin and stdout; nothing else may write to
/// that stdout. An answer too large for a frame is sent as an error.
pub fn serve<R, W, H>(mut reader: R, mut writer: W, mut handler: H) -> Result<(), FrameError>
where
    R: Read,
    W: Write,
    H: FnMut(Request) -> Response,
{
    write_frame(
        &mut writer,
        &Ready {
            protocol: PROTOCOL_VERSION,
        },
    )?;
    while let Some(request) = read_frame::<_, Request>(&mut reader)? {
        match write_frame(&mut writer, &handler(request)) {
            Err(FrameError::TooLarge(len)) => write_frame(
                &mut writer,
                &Response::Error(format!(
                    "the facts of this file take {len} bytes, over the frame limit"
                )),
            )?,
            other => other?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use concord_graph::{RawRef, Receiver, RefKind, Symbol};
    use std::io::Cursor;

    fn facts() -> FileFacts {
        FileFacts {
            symbols: vec![Symbol {
                key: "python:Order#total".into(),
                kind: concord_core::SymbolKind::Function,
                fqn: "Order#total".into(),
                name: "total".into(),
                container: Some("python:Order".into()),
                contract_hash: "c".into(),
                body_hash: "b".into(),
                arity: None,
                is_test: false,
                line: 3,
            }],
            refs: vec![RawRef {
                from: "python:Order#total".into(),
                name: "sum".into(),
                receiver: Receiver::Unknown,
                kind: RefKind::Call,
                arity: None,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn a_frame_round_trips_and_a_clean_end_reads_as_none() {
        let mut wire = Vec::new();
        let request = Request {
            text: "def f():\n    pass\n\u{0}\"é".into(),
        };
        write_frame(&mut wire, &request).unwrap();
        write_frame(&mut wire, &Response::Facts(facts())).unwrap();
        write_frame(&mut wire, &Response::Error("no".into())).unwrap();
        let mut reader = Cursor::new(wire);
        assert_eq!(read_frame(&mut reader).unwrap(), Some(request));
        assert_eq!(
            read_frame(&mut reader).unwrap(),
            Some(Response::Facts(facts()))
        );
        assert_eq!(
            read_frame(&mut reader).unwrap(),
            Some(Response::Error("no".into()))
        );
        assert_eq!(read_frame::<_, Request>(&mut reader).unwrap(), None);
    }

    #[test]
    fn an_oversize_frame_is_refused_on_both_sides() {
        // Reading: the length alone is enough, no payload is awaited.
        let prefix = ((MAX_FRAME_BYTES + 1) as u32).to_le_bytes();
        let err = read_frame::<_, Request>(&mut Cursor::new(prefix)).unwrap_err();
        assert!(matches!(err, FrameError::TooLarge(n) if n == MAX_FRAME_BYTES + 1));

        // Writing: nothing reaches the stream.
        let mut wire = Vec::new();
        let request = Request {
            text: "a".repeat(MAX_FRAME_BYTES),
        };
        let err = write_frame(&mut wire, &request).unwrap_err();
        assert!(matches!(err, FrameError::TooLarge(_)));
        assert!(wire.is_empty());
    }

    #[test]
    fn a_frame_cut_short_or_holding_other_json_is_an_error() {
        let mut wire = Vec::new();
        write_frame(&mut wire, &Request { text: "x".into() }).unwrap();
        for cut in [1, 3, 5, wire.len() - 1] {
            let err = read_frame::<_, Request>(&mut Cursor::new(&wire[..cut])).unwrap_err();
            assert!(matches!(err, FrameError::Io(_)), "{cut}");
        }
        let mut other = Vec::new();
        write_frame(&mut other, "not a request").unwrap();
        let err = read_frame::<_, Request>(&mut Cursor::new(other)).unwrap_err();
        assert!(matches!(err, FrameError::Json(_)));
    }

    #[test]
    fn serve_announces_itself_then_answers_each_request_in_order() {
        let mut input = Vec::new();
        for text in ["one", "two"] {
            write_frame(&mut input, &Request { text: text.into() }).unwrap();
        }
        let mut output = Vec::new();
        serve(Cursor::new(input), &mut output, |request| {
            Response::Error(request.text.to_uppercase())
        })
        .unwrap();
        let mut reader = Cursor::new(output);
        assert_eq!(
            read_frame(&mut reader).unwrap(),
            Some(Ready {
                protocol: PROTOCOL_VERSION
            })
        );
        for expected in ["ONE", "TWO"] {
            assert_eq!(
                read_frame(&mut reader).unwrap(),
                Some(Response::Error(expected.into()))
            );
        }
        assert_eq!(read_frame::<_, Response>(&mut reader).unwrap(), None);
    }

    #[test]
    fn serve_turns_an_answer_too_large_for_a_frame_into_an_error() {
        let mut input = Vec::new();
        write_frame(&mut input, &Request { text: "x".into() }).unwrap();
        let mut output = Vec::new();
        serve(Cursor::new(input), &mut output, |_| {
            Response::Error("e".repeat(MAX_FRAME_BYTES))
        })
        .unwrap();
        let mut reader = Cursor::new(output);
        read_frame::<_, Ready>(&mut reader).unwrap().unwrap();
        let Some(Response::Error(message)) = read_frame(&mut reader).unwrap() else {
            panic!("expected an error response");
        };
        assert!(message.contains("frame limit"), "{message}");
    }
}
