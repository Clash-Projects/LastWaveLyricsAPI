use regex::Regex;
use sha2::{Digest, Sha256};
use std::sync::LazyLock;
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

static JUNK_BRACKETS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)[\(\[](?:official\s*(?:music\s*)?(?:video|audio|lyric\s*video|visualizer)|lyric\s*video|lyrics?|audio|video|visualizer|explicit|clean|hd|hq|4k|remaster(?:ed)?(?:\s*\d{4})?|\d{4}\s*remaster(?:ed)?|deluxe(?:\s*edition)?|bonus\s*track|radio\s*edit|single\s*version|album\s*version|feat\.?[^\)\]]*|ft\.?[^\)\]]*|featuring[^\)\]]*)[\)\]]",
    )
    .expect("valid junk brackets regex")
});

static FEAT_TAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s+(?:feat\.?|ft\.?|featuring)\s+.*$").expect("valid feat tail regex")
});

static FEAT_INLINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:feat\.?|ft\.?|featuring)\b").expect("valid feat inline regex")
});

pub fn normalize_title(input: &str) -> String {
    let cleaned = JUNK_BRACKETS_RE.replace_all(input, " ");
    let cleaned = FEAT_TAIL_RE.replace_all(&cleaned, " ");
    normalize_text(&cleaned)
}

pub fn normalize_artist(input: &str) -> String {
    let cleaned = JUNK_BRACKETS_RE.replace_all(input, " ");
    let cleaned = FEAT_INLINE_RE.replace_all(&cleaned, " ");
    normalize_text(&cleaned)
}

pub fn normalize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;

    for ch in input.nfkd() {
        if is_combining_mark(ch) {
            continue;
        }
        for lower in ch.to_lowercase() {
            if lower.is_alphanumeric() {
                out.push(lower);
                prev_space = false;
            } else if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        }
    }

    if out.ends_with(' ') {
        out.pop();
    }
    out
}

pub fn dedupe_key(norm_artist: &str, norm_title: &str, duration_ms: u64) -> String {
    let bucket = ((duration_ms as f64) / 2000.0).round() as i64;
    let mut hasher = Sha256::new();
    hasher.update(norm_artist.as_bytes());
    hasher.update(b"|");
    hasher.update(norm_title.as_bytes());
    hasher.update(b"|");
    hasher.update(bucket.to_string().as_bytes());
    let digest = hasher.finalize();

    let mut hex = String::with_capacity(32);
    use std::fmt::Write as _;
    for b in &digest[..16] {
        let _ = write!(hex, "{:02x}", b);
    }
    hex
}

pub fn fuzzy_track_score(
    query_norm_artist: &str,
    query_norm_title: &str,
    cand_norm_artist: &str,
    cand_norm_title: &str,
) -> f64 {
    let title_sim = strsim::jaro_winkler(query_norm_title, cand_norm_title);
    if query_norm_artist.is_empty() || cand_norm_artist.is_empty() {
        return title_sim;
    }
    let artist_sim = strsim::jaro_winkler(query_norm_artist, cand_norm_artist);
    (title_sim * 0.6) + (artist_sim * 0.4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_title_and_strips_junk() {
        assert_eq!(
            normalize_title("Blinding Lights (Official Audio) [Remastered 2023]"),
            "blinding lights"
        );
        assert_eq!(
            normalize_title("Starboy (feat. Daft Punk) [Lyrics]"),
            "starboy"
        );
        assert_eq!(
            normalize_title("Stay feat. Justin Bieber"),
            "stay"
        );
        assert_eq!(normalize_title("Café del Mar — Mix"), "cafe del mar mix");
    }

    #[test]
    fn normalizes_artist() {
        assert_eq!(
            normalize_artist("The Weeknd feat. Daft Punk"),
            "the weeknd daft punk"
        );
    }

    #[test]
    fn dedupe_key_buckets_two_second_windows() {
        let k1 = dedupe_key("the weeknd", "blinding lights", 200_100);
        let k2 = dedupe_key("the weeknd", "blinding lights", 200_400);
        let k3 = dedupe_key("the weeknd", "blinding lights", 206_000);
        assert_eq!(k1.len(), 32);
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
    }
}
