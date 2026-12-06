use anyhow::{Context, Result};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use std::io::{Read, Write};

use crate::model::CanonicalLyricsResponse;

pub fn compress_gzip(raw: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::new(6));
    encoder
        .write_all(raw)
        .context("failed to write payload to gzip encoder")?;
    encoder.finish().context("failed to finalize gzip payload")
}

pub fn decompress_gzip(compressed: &[u8]) -> Result<Vec<u8>> {
    let mut decoder = GzDecoder::new(compressed);
    let mut out = Vec::with_capacity(compressed.len().saturating_mul(3));
    decoder
        .read_to_end(&mut out)
        .context("failed to decompress gzip payload")?;
    Ok(out)
}

pub fn encode_canonical_gzip(resp: &CanonicalLyricsResponse) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(resp).context("failed to serialize canonical lyrics")?;
    compress_gzip(&json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LyricsLine, SyncType};

    #[test]
    fn roundtrips_canonical_gzip() {
        let resp = CanonicalLyricsResponse {
            id: 42,
            title: "Song".to_owned(),
            artist: "Artist".to_owned(),
            album: Some("Album".to_owned()),
            duration_ms: 180_000,
            sync_type: SyncType::Line,
            source: "lrclib".to_owned(),
            duration_diff_ms: None,
            lines: vec![LyricsLine {
                start: 1000,
                end: Some(4000),
                text: "Hello world".to_owned(),
                is_bg: false,
                vocalist: None,
                romanized: None,
                words: None,
            }],
        };
        let gz = encode_canonical_gzip(&resp).unwrap();
        let raw = decompress_gzip(&gz).unwrap();
        let decoded: CanonicalLyricsResponse = serde_json::from_slice(&raw).unwrap();
        assert_eq!(decoded, resp);
    }
}
