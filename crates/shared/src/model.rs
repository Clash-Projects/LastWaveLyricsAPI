use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncType {
    Line,
    Word,
}

impl SyncType {
    pub const fn level(self) -> u8 {
        match self {
            Self::Line => 1,
            Self::Word => 2,
        }
    }

    pub const fn from_level(level: i64) -> Self {
        if level >= 2 {
            Self::Word
        } else {
            Self::Line
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Line => "line",
            Self::Word => "word",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vocalist {
    V1,
    V2,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsWord {
    pub text: String,
    pub start: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsLine {
    pub start: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<u64>,
    pub text: String,
    #[serde(rename = "isBg")]
    pub is_bg: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vocalist: Option<Vocalist>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub romanized: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub words: Option<Vec<LyricsWord>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalLyricsResponse {
    pub id: i64,
    pub title: String,
    pub artist: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(rename = "durationMs")]
    pub duration_ms: u64,
    #[serde(rename = "syncType")]
    pub sync_type: SyncType,
    pub source: String,
    #[serde(rename = "durationDiffMs", skip_serializing_if = "Option::is_none")]
    pub duration_diff_ms: Option<i64>,
    pub lines: Vec<LyricsLine>,
}

impl CanonicalLyricsResponse {
    pub fn to_lrc_string(&self) -> String {
        let mut out = String::new();
        for (idx, line) in self.lines.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            let total_cs = line.start / 10;
            let cs = total_cs % 100;
            let total_secs = total_cs / 100;
            let secs = total_secs % 60;
            let mins = total_secs / 60;
            use std::fmt::Write as _;
            let _ = write!(out, "[{:02}:{:02}.{:02}]{}", mins, secs, cs, line.text);
        }
        out
    }

    pub fn to_plain_string(&self) -> String {
        self.lines
            .iter()
            .map(|l| l.text.as_str())
            .filter(|t| !t.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn to_lrclib_compat(&self) -> LrclibCompatResponse {
        let synced = self.to_lrc_string();
        let plain = self.to_plain_string();
        LrclibCompatResponse {
            id: self.id,
            name: self.title.clone(),
            track_name: self.title.clone(),
            artist_name: self.artist.clone(),
            album_name: self.album.clone().unwrap_or_default(),
            duration: (self.duration_ms as f64) / 1000.0,
            instrumental: self.lines.is_empty(),
            plain_lyrics: if plain.is_empty() { None } else { Some(plain) },
            synced_lyrics: if synced.is_empty() {
                None
            } else {
                Some(synced)
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchTrackItem {
    pub id: i64,
    pub title: String,
    pub artist: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(rename = "durationMs")]
    pub duration_ms: u64,
    #[serde(rename = "syncType")]
    pub sync_type: SyncType,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LrclibCompatResponse {
    pub id: i64,
    pub name: String,
    pub track_name: String,
    pub artist_name: String,
    pub album_name: String,
    pub duration: f64,
    pub instrumental: bool,
    pub plain_lyrics: Option<String>,
    pub synced_lyrics: Option<String>,
}
