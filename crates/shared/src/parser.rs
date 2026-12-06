use anyhow::{Context, Result};
use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::model::{LyricsLine, LyricsWord, SyncType, Vocalist};

static LRC_TS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[(\d{1,3}):(\d{1,2})(?:[.:](\d{1,3}))?\]").expect("valid LRC timestamp regex")
});

static ENHANCED_WORD_TS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<(\d{1,3}):(\d{1,2})(?:[.:](\d{1,3}))?>").expect("valid enhanced LRC word regex")
});

static LRC_OFFSET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\[offset:\s*([+-]?\d+)\s*\]$").expect("valid LRC offset regex")
});

static LRC_ID_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[([a-zA-Z]{1,10}):([^\]]*)\]$").expect("valid ID tag regex"));

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLyrics {
    pub sync_type: SyncType,
    pub instrumental: bool,
    pub lines: Vec<LyricsLine>,
}

pub fn is_instrumental_lrc(lrc: &str) -> bool {
    lrc.lines().any(|line| {
        let trimmed = line.trim();
        if let Some(caps) = LRC_ID_TAG_RE.captures(trimmed) {
            let key = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let val = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            return key.eq_ignore_ascii_case("au") && val.trim().eq_ignore_ascii_case("instrumental");
        }
        false
    })
}

fn parse_ms_components(min: &str, sec: &str, frac: Option<&str>) -> Option<u64> {
    let m: u64 = min.parse().ok()?;
    let s: u64 = sec.parse().ok()?;
    let ms: u64 = match frac {
        None => 0,
        Some(f) if f.len() == 1 => f.parse::<u64>().ok()? * 100,
        Some(f) if f.len() == 2 => f.parse::<u64>().ok()? * 10,
        Some(f) => f[..3.min(f.len())].parse::<u64>().ok()?,
    };
    Some(m * 60_000 + s * 1_000 + ms)
}

fn apply_offset(ms: u64, offset_ms: i64) -> u64 {
    if offset_ms >= 0 {
        ms.saturating_add(offset_ms as u64)
    } else {
        ms.saturating_sub(offset_ms.unsigned_abs())
    }
}

pub fn parse_lrc(raw: &str) -> Option<ParsedLyrics> {
    if raw.trim().is_empty() {
        return None;
    }
    if is_instrumental_lrc(raw) {
        return Some(ParsedLyrics {
            sync_type: SyncType::Line,
            instrumental: true,
            lines: Vec::new(),
        });
    }

    let mut offset_ms: i64 = 0;
    let mut lines: Vec<LyricsLine> = Vec::new();
    let mut any_word_sync = false;

    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(caps) = LRC_OFFSET_RE.captures(trimmed) {
            if let Ok(val) = caps[1].parse::<i64>() {
                offset_ms = val;
            }
            continue;
        }

        let timestamps: Vec<u64> = LRC_TS_RE
            .captures_iter(trimmed)
            .filter_map(|c| {
                parse_ms_components(
                    c.get(1)?.as_str(),
                    c.get(2)?.as_str(),
                    c.get(3).map(|m| m.as_str()),
                )
            })
            .collect();

        if timestamps.is_empty() {
            continue;
        }

        let body = LRC_TS_RE.replace_all(trimmed, "").trim().to_owned();
        if body.is_empty() {
            continue;
        }

        let words = parse_enhanced_lrc_words(&body, offset_ms);
        let (clean_text, words_opt) = match words {
            Some(w) if !w.is_empty() => {
                any_word_sync = true;
                let joined: String = w.iter().map(|item| item.text.as_str()).collect();
                (joined.trim().to_owned(), Some(w))
            }
            _ => (body, None),
        };

        if clean_text.is_empty() {
            continue;
        }

        for ts in timestamps {
            lines.push(LyricsLine {
                start: apply_offset(ts, offset_ms),
                end: None,
                text: clean_text.clone(),
                is_bg: false,
                vocalist: None,
                romanized: None,
                words: words_opt.clone(),
            });
        }
    }

    if lines.is_empty() {
        return None;
    }

    lines.sort_by_key(|l| l.start);
    populate_line_ends(&mut lines);

    Some(ParsedLyrics {
        sync_type: if any_word_sync {
            SyncType::Word
        } else {
            SyncType::Line
        },
        instrumental: false,
        lines,
    })
}

fn parse_enhanced_lrc_words(body: &str, offset_ms: i64) -> Option<Vec<LyricsWord>> {
    let matches: Vec<_> = ENHANCED_WORD_TS_RE.captures_iter(body).collect();
    if matches.is_empty() {
        return None;
    }

    let mut words: Vec<LyricsWord> = Vec::with_capacity(matches.len());
    let mut trailing_end_ms: Option<u64> = None;

    for (idx, cap) in matches.iter().enumerate() {
        let full = cap.get(0)?;
        let start = parse_ms_components(
            cap.get(1)?.as_str(),
            cap.get(2)?.as_str(),
            cap.get(3).map(|m| m.as_str()),
        )?;
        let ts_ms = apply_offset(start, offset_ms);
        let text_start = full.end();
        let text_end = matches
            .get(idx + 1)
            .and_then(|next| next.get(0))
            .map(|m| m.start())
            .unwrap_or(body.len());
        let slice = &body[text_start..text_end];
        if !slice.is_empty() {
            words.push(LyricsWord {
                text: slice.to_owned(),
                start: ts_ms,
                end: None,
            });
            trailing_end_ms = None;
        } else if idx + 1 == matches.len() && !words.is_empty() {
            trailing_end_ms = Some(ts_ms);
        }
    }

    for idx in 0..words.len().saturating_sub(1) {
        let next_start = words[idx + 1].start;
        words[idx].end = Some(next_start);
    }
    if let (Some(last), Some(end_ms)) = (words.last_mut(), trailing_end_ms) {
        if last.end.is_none() && end_ms >= last.start {
            last.end = Some(end_ms);
        }
    }

    if words.is_empty() {
        None
    } else {
        Some(words)
    }
}

fn populate_line_ends(lines: &mut [LyricsLine]) {
    for idx in 0..lines.len().saturating_sub(1) {
        if lines[idx].end.is_none() {
            let next_start = lines[idx + 1].start;
            if next_start >= lines[idx].start {
                lines[idx].end = Some(next_start);
            }
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct YamlLyricsfile {
    #[serde(default)]
    metadata: YamlMetadata,
    #[serde(default)]
    lines: Vec<YamlLine>,
}

#[derive(Debug, Default, Deserialize)]
struct YamlMetadata {
    #[serde(default)]
    instrumental: bool,
    #[serde(default)]
    offset_ms: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
struct YamlLine {
    text: Option<String>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    #[serde(default, alias = "isBg")]
    is_bg: bool,
    #[serde(default, alias = "part")]
    vocalist: Option<String>,
    #[serde(default)]
    romanized: Option<String>,
    #[serde(default)]
    words: Vec<YamlWord>,
}

#[derive(Debug, Default, Deserialize)]
struct YamlWord {
    text: Option<String>,
    #[serde(default, alias = "start")]
    start_ms: Option<i64>,
    #[serde(default, alias = "end")]
    end_ms: Option<i64>,
}

pub fn parse_lyricsfile(yaml: &str) -> Result<Option<ParsedLyrics>> {
    if yaml.trim().is_empty() {
        return Ok(None);
    }

    let doc: YamlLyricsfile =
        serde_yaml::from_str(yaml).context("failed to deserialize YAML lyricsfile")?;

    if doc.metadata.instrumental {
        return Ok(Some(ParsedLyrics {
            sync_type: SyncType::Line,
            instrumental: true,
            lines: Vec::new(),
        }));
    }

    let offset_ms = doc.metadata.offset_ms.unwrap_or(0);
    let mut lines = Vec::with_capacity(doc.lines.len());
    let mut has_word_sync = false;

    for raw in doc.lines {
        let Some(raw_start) = raw.start_ms else {
            continue;
        };
        let start = apply_offset(raw_start.max(0) as u64, offset_ms);
        let end = raw
            .end_ms
            .map(|e| apply_offset(e.max(0) as u64, offset_ms));

        let words_vec: Vec<LyricsWord> = raw
            .words
            .into_iter()
            .filter_map(|w| {
                let text = w.text?;
                if text.is_empty() {
                    return None;
                }
                let w_start = w
                    .start_ms
                    .map(|s| apply_offset(s.max(0) as u64, offset_ms))
                    .unwrap_or(start);
                let w_end = w
                    .end_ms
                    .map(|e| apply_offset(e.max(0) as u64, offset_ms));
                Some(LyricsWord {
                    text,
                    start: w_start,
                    end: w_end,
                })
            })
            .collect();

        let text = match raw.text.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()) {
            Some(t) => t,
            None => {
                let joined: String = words_vec.iter().map(|w| w.text.as_str()).collect();
                let trimmed = joined.trim().to_owned();
                if trimmed.is_empty() {
                    continue;
                }
                trimmed
            }
        };

        let words = if words_vec.is_empty() {
            None
        } else {
            has_word_sync = true;
            Some(words_vec)
        };

        let vocalist = match raw.vocalist.as_deref().map(str::trim) {
            Some("v1" | "V1") => Some(Vocalist::V1),
            Some("v2" | "V2") => Some(Vocalist::V2),
            _ => None,
        };

        lines.push(LyricsLine {
            start,
            end,
            text,
            is_bg: raw.is_bg,
            vocalist,
            romanized: raw.romanized.filter(|r| !r.trim().is_empty()),
            words,
        });
    }

    if lines.is_empty() {
        return Ok(None);
    }

    lines.sort_by_key(|l| l.start);
    populate_line_ends(&mut lines);

    Ok(Some(ParsedLyrics {
        sync_type: if has_word_sync {
            SyncType::Word
        } else {
            SyncType::Line
        },
        instrumental: false,
        lines,
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpanRole {
    Normal,
    Bg,
    Roman,
    Translation,
}

struct SpanFrame {
    start: Option<u64>,
    end: Option<u64>,
    role: SpanRole,
    text: String,
}

pub fn parse_ttml_with_duration(xml: &str) -> Result<Option<(ParsedLyrics, Option<u64>)>> {
    if xml.trim().is_empty() {
        return Ok(None);
    }

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut lines: Vec<LyricsLine> = Vec::new();
    let mut agent_map: HashMap<String, Vocalist> = HashMap::new();
    let mut has_word_sync = false;
    let mut body_dur_ms: Option<u64> = None;

    let mut in_p = false;
    let mut p_start: Option<u64> = None;
    let mut p_end: Option<u64> = None;
    let mut p_vocalist: Option<Vocalist> = None;
    let mut p_is_bg = false;
    let mut p_text = String::new();
    let mut p_roman = String::new();
    let mut p_words: Vec<LyricsWord> = Vec::new();
    let mut span_stack: Vec<SpanFrame> = Vec::new();

    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let name = e.name();
                let local = local_name(name.as_ref());
                match local {
                    b"agent" => {
                        let id = attr_val(e, b"xml:id").or_else(|| attr_val(e, b"id"));
                        if let Some(id_val) = id {
                            let next = if agent_map.is_empty() {
                                Vocalist::V1
                            } else {
                                Vocalist::V2
                            };
                            agent_map.entry(id_val).or_insert(next);
                        }
                    }
                    b"body" => {
                        if body_dur_ms.is_none() {
                            body_dur_ms = attr_val(e, b"dur").and_then(|v| parse_ttml_time(&v));
                        }
                    }
                    b"p" => {
                        in_p = true;
                        p_start = attr_val(e, b"begin").and_then(|v| parse_ttml_time(&v));
                        p_end = attr_val(e, b"end").and_then(|v| parse_ttml_time(&v));
                        p_is_bg = attr_val(e, b"ttm:role")
                            .or_else(|| attr_val(e, b"role"))
                            .is_some_and(|r| r == "x-bg");
                        p_vocalist = attr_val(e, b"ttm:agent")
                            .or_else(|| attr_val(e, b"agent"))
                            .and_then(|a| {
                                agent_map.get(&a).copied().or_else(|| {
                                    if a.ends_with("1") {
                                        Some(Vocalist::V1)
                                    } else if a.ends_with("2") {
                                        Some(Vocalist::V2)
                                    } else {
                                        None
                                    }
                                })
                            });
                        p_text.clear();
                        p_roman.clear();
                        p_words.clear();
                        span_stack.clear();
                    }
                    b"span" if in_p => {
                        let role_str = attr_val(e, b"ttm:role").or_else(|| attr_val(e, b"role"));
                        let role = match role_str.as_deref() {
                            Some("x-bg") => SpanRole::Bg,
                            Some("x-roman") => SpanRole::Roman,
                            Some("x-translation") => SpanRole::Translation,
                            _ => SpanRole::Normal,
                        };
                        span_stack.push(SpanFrame {
                            start: attr_val(e, b"begin").and_then(|v| parse_ttml_time(&v)),
                            end: attr_val(e, b"end").and_then(|v| parse_ttml_time(&v)),
                            role,
                            text: String::new(),
                        });
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                let name = e.name();
                if local_name(name.as_ref()) == b"agent" {
                    let id = attr_val(e, b"xml:id").or_else(|| attr_val(e, b"id"));
                    if let Some(id_val) = id {
                        let next = if agent_map.is_empty() {
                            Vocalist::V1
                        } else {
                            Vocalist::V2
                        };
                        agent_map.entry(id_val).or_insert(next);
                    }
                }
            }
            Ok(Event::Text(ref e)) => {
                if let Ok(txt) = e.unescape() {
                    if let Some(top) = span_stack.last_mut() {
                        top.text.push_str(&txt);
                    } else if in_p {
                        p_text.push_str(&txt);
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                let name = e.name();
                let local = local_name(name.as_ref());
                match local {
                    b"span" if in_p => {
                        if let Some(frame) = span_stack.pop() {
                            let ancestor_is_ignored = span_stack
                                .iter()
                                .any(|f| matches!(f.role, SpanRole::Roman | SpanRole::Translation));
                            let ancestor_is_bg =
                                span_stack.iter().any(|f| f.role == SpanRole::Bg);

                            match frame.role {
                                SpanRole::Roman => {
                                    if !frame.text.trim().is_empty() {
                                        if !p_roman.is_empty() {
                                            p_roman.push(' ');
                                        }
                                        p_roman.push_str(frame.text.trim());
                                    }
                                }
                                SpanRole::Translation => {}
                                SpanRole::Bg | SpanRole::Normal => {
                                    if frame.role == SpanRole::Bg || ancestor_is_bg {
                                        p_is_bg = true;
                                    }
                                    if !ancestor_is_ignored && !frame.text.is_empty() {
                                        p_text.push_str(&frame.text);
                                        if let Some(ws) = frame.start {
                                            p_words.push(LyricsWord {
                                                text: frame.text,
                                                start: ws,
                                                end: frame.end,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                    b"p" if in_p => {
                        in_p = false;
                        let cleaned = p_text.split_whitespace().collect::<Vec<_>>().join(" ");
                        if let Some(start) = p_start {
                            if !cleaned.is_empty() {
                                let words = if p_words.is_empty() {
                                    None
                                } else {
                                    has_word_sync = true;
                                    Some(std::mem::take(&mut p_words))
                                };
                                let romanized = if p_roman.trim().is_empty() {
                                    None
                                } else {
                                    Some(p_roman.trim().to_owned())
                                };
                                lines.push(LyricsLine {
                                    start,
                                    end: p_end,
                                    text: cleaned,
                                    is_bg: p_is_bg,
                                    vocalist: p_vocalist,
                                    romanized,
                                    words,
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(err).context("failed to parse TTML XML"),
            _ => {}
        }
        buf.clear();
    }

    if lines.is_empty() {
        return Ok(None);
    }

    lines.sort_by_key(|l| l.start);
    populate_line_ends(&mut lines);

    Ok(Some((
        ParsedLyrics {
            sync_type: if has_word_sync {
                SyncType::Word
            } else {
                SyncType::Line
            },
            instrumental: false,
            lines,
        },
        body_dur_ms,
    )))
}

pub fn parse_ttml(xml: &str) -> Result<Option<ParsedLyrics>> {
    Ok(parse_ttml_with_duration(xml)?.map(|(parsed, _)| parsed))
}

fn local_name(raw: &[u8]) -> &[u8] {
    match raw.iter().rposition(|&b| b == b':') {
        Some(idx) => &raw[idx + 1..],
        None => raw,
    }
}

fn attr_val(elem: &quick_xml::events::BytesStart<'_>, key: &[u8]) -> Option<String> {
    for attr in elem.attributes().flatten() {
        if attr.key.as_ref() == key || local_name(attr.key.as_ref()) == local_name(key) {
            if attr.key.as_ref() == key || !key.contains(&b':') {
                return attr.unescape_value().ok().map(|v| v.into_owned());
            }
        }
    }
    None
}

pub fn parse_ttml_time(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if let Some(ms_str) = s.strip_suffix("ms") {
        return ms_str.trim().parse::<f64>().ok().map(|v| v.max(0.0).round() as u64);
    }
    if let Some(sec_str) = s.strip_suffix('s') {
        return sec_str
            .trim()
            .parse::<f64>()
            .ok()
            .map(|v| (v.max(0.0) * 1000.0).round() as u64);
    }

    let parts: Vec<&str> = s.split(':').collect();
    match parts.len() {
        1 => parts[0]
            .parse::<f64>()
            .ok()
            .map(|v| (v.max(0.0) * 1000.0).round() as u64),
        2 => {
            let mins = parts[0].parse::<u64>().ok()?;
            let secs = parts[1].parse::<f64>().ok()?;
            Some(mins * 60_000 + (secs.max(0.0) * 1000.0).round() as u64)
        }
        3 => {
            let hours = parts[0].parse::<u64>().ok()?;
            let mins = parts[1].parse::<u64>().ok()?;
            let secs = parts[2].parse::<f64>().ok()?;
            Some(hours * 3_600_000 + mins * 60_000 + (secs.max(0.0) * 1000.0).round() as u64)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_and_multi_timestamp_lrc() {
        let lrc = "[00:12.34][01:02.50]Hello world\n[00:15.00]Second line\n";
        let parsed = parse_lrc(lrc).unwrap();
        assert_eq!(parsed.sync_type, SyncType::Line);
        assert!(!parsed.instrumental);
        assert_eq!(parsed.lines.len(), 3);
        assert_eq!(parsed.lines[0].start, 12_340);
        assert_eq!(parsed.lines[0].end, Some(15_000));
        assert_eq!(parsed.lines[2].start, 62_500);
    }

    #[test]
    fn parses_enhanced_lrc_word_sync() {
        let lrc = "[00:01.00]<00:01.00>Hello <00:01.50>world\n";
        let parsed = parse_lrc(lrc).unwrap();
        assert_eq!(parsed.sync_type, SyncType::Word);
        let words = parsed.lines[0].words.as_ref().unwrap();
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].text, "Hello ");
        assert_eq!(words[0].start, 1000);
        assert_eq!(words[0].end, Some(1500));
    }

    #[test]
    fn parses_yaml_lyricsfile_with_word_sync() {
        let yaml = r#"
version: "1.0"
metadata:
  instrumental: false
lines:
  - text: Hello world
    start_ms: 1000
    end_ms: 2500
    words:
      - text: "Hello "
        start_ms: 1000
        end_ms: 1500
      - text: world
        start_ms: 1500
        end_ms: 2500
"#;
        let parsed = parse_lyricsfile(yaml).unwrap().unwrap();
        assert_eq!(parsed.sync_type, SyncType::Word);
        assert_eq!(parsed.lines[0].words.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn parses_ttml_word_sync_and_bg() {
        let ttml = r#"
<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttm="http://www.w3.org/ns/ttml#metadata">
  <head><metadata><ttm:agent xml:id="v1"/><ttm:agent xml:id="v2"/></metadata></head>
  <body dur="02:32.337">
    <div>
      <p begin="00:01.000" end="00:03.000" ttm:agent="v1">
        <span begin="00:01.000" end="00:01.800">Hello </span>
        <span begin="00:01.800" end="00:03.000">world</span>
        <span ttm:role="x-roman">ha ro wa ru do</span>
      </p>
      <p begin="00:03.500" end="00:05.000" ttm:agent="v2" ttm:role="x-bg">Ooh</p>
    </div>
  </body>
</tt>"#;
        let (parsed, dur) = parse_ttml_with_duration(ttml).unwrap().unwrap();
        assert_eq!(dur, Some(152_337));
        assert_eq!(parsed.sync_type, SyncType::Word);
        assert_eq!(parsed.lines.len(), 2);
        assert_eq!(parsed.lines[0].text, "Hello world");
        assert_eq!(parsed.lines[0].romanized.as_deref(), Some("ha ro wa ru do"));
        assert_eq!(parsed.lines[0].vocalist, Some(Vocalist::V1));
        assert_eq!(parsed.lines[1].vocalist, Some(Vocalist::V2));
        assert!(parsed.lines[1].is_bg);
    }

    #[test]
    fn parses_unison_trailing_enhanced_lrc_end() {
        let lrc = "[00:20.237]<00:20.237>Bitch!<00:20.656>\n";
        let parsed = parse_lrc(lrc).unwrap();
        assert_eq!(parsed.sync_type, SyncType::Word);
        let words = parsed.lines[0].words.as_ref().unwrap();
        assert_eq!(words.len(), 1);
        assert_eq!(words[0].text, "Bitch!");
        assert_eq!(words[0].start, 20_237);
        assert_eq!(words[0].end, Some(20_656));
    }
}
