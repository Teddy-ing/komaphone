//! Bounded `KZ1\0` zlib framing for accepted shared-canvas event JSON bodies.
use std::io::{Read, Write};

/// Self-describing prefix for zlib-compressed event blobs.
/// Canonical JSON always begins with `{`, so `KZ1\0` never collides with raw JSON rows.
pub const EVENT_ZLIB_MAGIC: &[u8; 4] = b"KZ1\0";
pub const EVENT_COMPRESS_MIN_BYTES: usize = 384;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodecError {
    #[error("Canvas event exceeds byte limit")]
    TooLarge,
    #[error("Canvas event compression failed")]
    CompressionFailed,
    #[error("Canvas event decompression failed")]
    DecompressionFailed,
}

impl From<CodecError> for super::Error {
    fn from(value: CodecError) -> Self {
        match value {
            CodecError::TooLarge => Self::Limit("canvas event bytes"),
            CodecError::CompressionFailed | CodecError::DecompressionFailed => Self::Invalid("canvas event compression"),
        }
    }
}

pub fn encode_event_body(json: &[u8]) -> std::result::Result<Vec<u8>, CodecError> {
    if json.len() <= EVENT_COMPRESS_MIN_BYTES {
        return Ok(json.to_vec());
    }
    let mut out = Vec::with_capacity(json.len().min(4096) + EVENT_ZLIB_MAGIC.len());
    out.extend_from_slice(EVENT_ZLIB_MAGIC);
    let mut enc = flate2::write::ZlibEncoder::new(out, flate2::Compression::new(5));
    enc.write_all(json).map_err(|_| CodecError::CompressionFailed)?;
    let compressed = enc.finish().map_err(|_| CodecError::CompressionFailed)?;
    if compressed.len() < json.len() { Ok(compressed) } else { Ok(json.to_vec()) }
}

pub fn decode_event_body(raw: &[u8], max_bytes: usize) -> std::result::Result<Vec<u8>, CodecError> {
    if raw.len() > max_bytes {
        return Err(CodecError::TooLarge);
    }
    if let Some(payload) = raw.strip_prefix(EVENT_ZLIB_MAGIC) {
        let mut dec = flate2::read::ZlibDecoder::new(payload).take((max_bytes as u64).saturating_add(1));
        let mut json = Vec::new();
        dec.read_to_end(&mut json).map_err(|_| CodecError::DecompressionFailed)?;
        if json.len() > max_bytes {
            return Err(CodecError::TooLarge);
        }
        Ok(json)
    } else {
        Ok(raw.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_and_compressible_event_roundtrip() {
        let short = br#"{"revision":1}"#;
        let encoded_short = encode_event_body(short).unwrap();
        assert_eq!(encoded_short, short);
        assert_eq!(decode_event_body(&encoded_short, 1024).unwrap(), short);

        let compressible = vec![b'a'; 1024];
        let encoded = encode_event_body(&compressible).unwrap();
        assert!(encoded.starts_with(EVENT_ZLIB_MAGIC));
        assert!(encoded.len() < compressible.len());
        assert_eq!(decode_event_body(&encoded, 2048).unwrap(), compressible);
        assert_eq!(decode_event_body(&encoded, 1023), Err(CodecError::TooLarge));
    }

    #[test]
    fn rejects_oversized_raw_and_corrupt_compressed_bodies() {
        assert_eq!(decode_event_body(b"12345", 4), Err(CodecError::TooLarge));
        let mut corrupt = Vec::from(*EVENT_ZLIB_MAGIC);
        corrupt.extend_from_slice(b"not-zlib");
        assert_eq!(decode_event_body(&corrupt, 1024), Err(CodecError::DecompressionFailed));
    }
}
