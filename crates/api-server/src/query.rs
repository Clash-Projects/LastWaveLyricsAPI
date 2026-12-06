#[derive(Debug, Clone)]
pub struct TrackQuery {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub isrc: Option<String>,
    pub spotify_id: Option<String>,
    pub yt_id: Option<String>,
}

impl TrackQuery {
    pub fn external_pairs(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if let Some(v) = self.isrc.as_deref().filter(|s| !s.is_empty()) {
            out.push(("isrc".to_owned(), v.to_owned()));
        }
        if let Some(v) = self.spotify_id.as_deref().filter(|s| !s.is_empty()) {
            out.push(("spotify".to_owned(), v.to_owned()));
        }
        if let Some(v) = self.yt_id.as_deref().filter(|s| !s.is_empty()) {
            out.push(("youtube".to_owned(), v.to_owned()));
        }
        out
    }
}
