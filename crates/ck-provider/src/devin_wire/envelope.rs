//! Frame envelopes and the device fingerprint.

use super::*;

/// `WrapConnectEnvelope`.
pub(crate) fn wrap_envelope(proto: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + proto.len());
    out.push(0);
    out.extend_from_slice(&(proto.len() as u32).to_be_bytes());
    out.extend_from_slice(proto);
    out
}

/// A failed `ReadConnectFrame`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FrameError {
    /// `io.EOF`: the body ended exactly where a frame header or payload should start.
    Eof,
    /// Anything else, with Go's message where it is deterministic.
    Failed(String),
}

/// `ReadConnectFrame` over the upstream body.
pub(crate) struct FrameReader {
    body: BoxStream<'static, Result<Bytes, ExecError>>,
    buf: BytesMut,
    done: bool,
}

impl FrameReader {
    pub(crate) fn new(body: BoxStream<'static, Result<Bytes, ExecError>>) -> Self {
        Self {
            body,
            buf: BytesMut::new(),
            done: false,
        }
    }

    /// Buffers until `n` bytes are available; false when the body ended first.
    async fn fill(&mut self, n: usize) -> Result<bool, FrameError> {
        while self.buf.len() < n {
            if self.done {
                return Ok(false);
            }
            match self.body.next().await {
                Some(Ok(chunk)) => self.buf.extend_from_slice(&chunk),
                Some(Err(e)) => {
                    self.done = true;
                    return Err(FrameError::Failed(String::from_utf8_lossy(&e.body).into_owned()));
                }
                None => self.done = true,
            }
        }
        Ok(true)
    }

    /// One frame: its flag and (decompressed) payload.
    pub(crate) async fn next(&mut self) -> Result<(u8, Vec<u8>), FrameError> {
        if !self.fill(5).await? {
            // io.ReadFull: nothing read is EOF, a partial header is unexpected EOF.
            return Err(if self.buf.is_empty() {
                FrameError::Eof
            } else {
                FrameError::Failed("unexpected EOF".into())
            });
        }
        let header = self.buf.split_to(5);
        let flag = header[0];
        if !matches!(flag, 0x00 | FLAG_COMPRESSED | FLAG_END_STREAM | 0x03) {
            return Err(FrameError::Failed(format!("invalid connect frame flag: 0x{flag:02x}")));
        }
        let length = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
        if length > MAX_FRAME {
            return Err(FrameError::Failed(format!(
                "connect frame length {length} exceeds maximum limit ({MAX_FRAME})"
            )));
        }
        let length = length as usize;
        if !self.fill(length).await? {
            return Err(if self.buf.is_empty() && length > 0 {
                FrameError::Eof
            } else {
                FrameError::Failed("unexpected EOF".into())
            });
        }
        let payload = self.buf.split_to(length).to_vec();
        if flag & FLAG_COMPRESSED == 0 {
            return Ok((flag, payload));
        }
        Ok((flag, gunzip(&payload)?))
    }
}

/// The gzip branch of `ReadConnectFrame` (multistream, 64 MiB cap).
// ponytail: decoder error texts are flate2's, not Go's compress/gzip wording.
fn gunzip(payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    use std::io::Read;
    let mut decoder = flate2::read::MultiGzDecoder::new(payload);
    let mut out = Vec::new();
    let mut limited = (&mut decoder).take(MAX_DECOMPRESSED as u64 + 1);
    if let Err(e) = limited.read_to_end(&mut out) {
        return Err(FrameError::Failed(
            if out.is_empty() && e.kind() == std::io::ErrorKind::InvalidInput {
                format!("decompress gzip connect frame: {e}")
            } else {
                format!("read decompressed connect frame: {e}")
            },
        ));
    }
    if out.len() > MAX_DECOMPRESSED {
        return Err(FrameError::Failed(format!(
            "decompressed frame size exceeds maximum limit ({MAX_DECOMPRESSED})"
        )));
    }
    Ok(out)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `GenerateDevinDeviceFingerprint` (also `devin.GenerateDeviceFingerprint`): 732 hex
/// characters, random without a seed, else SHA-256 blocks of `<seed>-<counter>`.
pub(crate) fn device_fingerprint(seed: &str) -> String {
    let mut seed = seed.to_owned();
    if seed.is_empty() {
        let mut b = [0u8; FINGERPRINT_HEX_LEN / 2];
        if getrandom::fill(&mut b).is_ok() {
            return hex(&b);
        }
        seed = uuid::Uuid::new_v4().to_string();
    }
    let mut out = String::with_capacity(FINGERPRINT_HEX_LEN + 64);
    let mut counter = 0;
    while out.len() < FINGERPRINT_HEX_LEN {
        out.push_str(&hex(&Sha256::digest(format!("{seed}-{counter}").as_bytes())));
        counter += 1;
    }
    out.truncate(FINGERPRINT_HEX_LEN);
    out
}

/// `GenerateDevinSentryTrace`: `<32 hex trace>-<16 hex span>-1`.
pub(crate) fn sentry_trace() -> String {
    let mut b = [0u8; 24];
    if getrandom::fill(&mut b).is_err() {
        let a = uuid::Uuid::new_v4().simple().to_string();
        let c = uuid::Uuid::new_v4().simple().to_string();
        return format!("{a}-{}-1", &c[..16]);
    }
    format!("{}-{}-1", hex(&b[..16]), hex(&b[16..]))
}
