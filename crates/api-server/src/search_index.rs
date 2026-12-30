use anyhow::{Context, Result};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, BoostQuery, FuzzyTermQuery, Occur, Query, TermQuery};
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value, FAST, INDEXED, STORED,
};
use tantivy::tokenizer::{LowerCaser, RemoveLongFilter, SimpleTokenizer, TextAnalyzer};
use tantivy::{doc, Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument, Term};

use shared::model::{SearchTrackItem, SyncType};

const TOKENIZER_NAME: &str = "lw_text";

#[derive(Clone, Copy)]
pub struct SearchFields {
    pub id: Field,
    pub title: Field,
    pub artist: Field,
    pub album: Field,
    pub duration_ms: Field,
    pub sync_level: Field,
}

pub fn build_schema() -> (Schema, SearchFields) {
    let mut b = Schema::builder();
    let text_indexing = TextFieldIndexing::default()
        .set_tokenizer(TOKENIZER_NAME)
        .set_index_option(IndexRecordOption::WithFreqsAndPositions);
    let text_opts = TextOptions::default().set_indexing_options(text_indexing).set_stored();

    let id = b.add_i64_field("id", INDEXED | STORED | FAST);
    let title = b.add_text_field("title", text_opts.clone());
    let artist = b.add_text_field("artist", text_opts.clone());
    let album = b.add_text_field("album", text_opts);
    let duration_ms = b.add_u64_field("duration_ms", STORED);
    let sync_level = b.add_u64_field("sync_level", STORED);

    (
        b.build(),
        SearchFields {
            id,
            title,
            artist,
            album,
            duration_ms,
            sync_level,
        },
    )
}

pub fn register_tokenizer(index: &Index) {
    let analyzer = TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(40))
        .filter(LowerCaser)
        .build();
    index.tokenizers().register(TOKENIZER_NAME, analyzer);
}

#[derive(Clone)]
pub struct SearchIndex {
    index: Index,
    reader: IndexReader,
    writer: Arc<Mutex<IndexWriter>>,
    fields: SearchFields,
}

impl SearchIndex {
    pub fn open_or_create(dir: &Path, writer_heap_bytes: usize) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create Tantivy dir {dir:?}"))?;
        let (schema, fields) = build_schema();
        let index = if dir.join("meta.json").exists() {
            Index::open_in_dir(dir)
                .with_context(|| format!("failed to open Tantivy index {dir:?}"))?
        } else {
            Index::create_in_dir(dir, schema)
                .with_context(|| format!("failed to create Tantivy index {dir:?}"))?
        };
        register_tokenizer(&index);

        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::OnCommitWithDelay)
            .try_into()
            .context("failed to build Tantivy reader")?;
        let writer = index
            .writer(writer_heap_bytes.max(15_000_000))
            .context("failed to build Tantivy writer")?;

        Ok(Self {
            index,
            reader,
            writer: Arc::new(Mutex::new(writer)),
            fields,
        })
    }

    pub fn upsert(
        &self,
        id: i64,
        title: &str,
        artist: &str,
        album: Option<&str>,
        duration_ms: u64,
        sync_level: u8,
    ) -> Result<()> {
        let w = self.writer.lock().map_err(|_| anyhow::anyhow!("tantivy writer lock poisoned"))?;
        w.delete_term(Term::from_field_i64(self.fields.id, id));
        w.add_document(doc!(
            self.fields.id => id,
            self.fields.title => title,
            self.fields.artist => artist,
            self.fields.album => album.unwrap_or(""),
            self.fields.duration_ms => duration_ms,
            self.fields.sync_level => sync_level as u64,
        ))?;
        Ok(())
    }

    pub fn commit(&self) -> Result<()> {
        let mut w = self.writer.lock().map_err(|_| anyhow::anyhow!("tantivy writer lock poisoned"))?;
        w.commit()?;
        self.reader.reload()?;
        Ok(())
    }

    pub fn has_docs(&self) -> bool {
        self.reader.searcher().num_docs() > 0
    }

    fn tokenize(&self, text: &str) -> Vec<String> {
        let Ok(mut analyzer) = self.index.tokenizers().get(TOKENIZER_NAME).ok_or(()) else {
            return text
                .split_whitespace()
                .map(|s| s.to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
        };
        let mut out = Vec::new();
        let mut stream = analyzer.token_stream(text);
        while stream.advance() {
            let t = stream.token().text.clone();
            if !t.is_empty() {
                out.push(t);
            }
        }
        out
    }

    fn field_term_query(&self, tok: &str, field_opt: Option<Field>, fuzzy: bool) -> Box<dyn Query> {
        let mk_one = |f: Field, boost: f32| -> Box<dyn Query> {
            let term = Term::from_field_text(f, tok);
            let inner: Box<dyn Query> = if fuzzy && tok.chars().count() >= 4 {
                Box::new(FuzzyTermQuery::new(term, 1, true))
            } else {
                Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))
            };
            Box::new(BoostQuery::new(inner, boost))
        };

        if let Some(f) = field_opt {
            return mk_one(f, 1.0);
        }
        Box::new(BooleanQuery::new(vec![
            (Occur::Should, mk_one(self.fields.title, 2.5)),
            (Occur::Should, mk_one(self.fields.artist, 1.8)),
            (Occur::Should, mk_one(self.fields.album, 0.6)),
        ]))
    }

    fn run_query(
        &self,
        q: Option<&str>,
        title: Option<&str>,
        artist: Option<&str>,
        limit: usize,
        offset: usize,
        fuzzy: bool,
    ) -> Result<Vec<SearchTrackItem>> {
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        if let Some(qv) = q.map(str::trim).filter(|s| !s.is_empty()) {
            for tok in self.tokenize(qv) {
                clauses.push((Occur::Must, self.field_term_query(&tok, None, fuzzy)));
            }
        }
        if let Some(tv) = title.map(str::trim).filter(|s| !s.is_empty()) {
            for tok in self.tokenize(tv) {
                clauses.push((Occur::Must, self.field_term_query(&tok, Some(self.fields.title), fuzzy)));
            }
        }
        if let Some(av) = artist.map(str::trim).filter(|s| !s.is_empty()) {
            for tok in self.tokenize(av) {
                clauses.push((Occur::Must, self.field_term_query(&tok, Some(self.fields.artist), fuzzy)));
            }
        }
        if clauses.is_empty() {
            return Ok(Vec::new());
        }

        let query = BooleanQuery::new(clauses);
        let searcher = self.reader.searcher();
        let candidate_limit = (limit + offset).clamp(500, 1000);
        let top_docs = searcher.search(&query, &TopDocs::with_limit(candidate_limit))?;

        let words: Vec<String> = [q, title, artist]
            .into_iter()
            .flatten()
            .flat_map(|s| s.split(|c: char| !c.is_alphanumeric() && c != '\''))
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase)
            .collect();

        struct Group {
            best_item: SearchTrackItem,
            freq: usize,
            best_score: f32,
        }

        let mut groups: std::collections::HashMap<String, Group> = std::collections::HashMap::new();
        for (score, addr) in top_docs {
            let doc: TantivyDocument = searcher.doc(addr)?;
            let id = doc.get_first(self.fields.id).and_then(|v| v.as_i64()).unwrap_or(0);
            let title_s = doc.get_first(self.fields.title).and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let artist_s = doc.get_first(self.fields.artist).and_then(|v| v.as_str()).unwrap_or("").to_owned();
            let album_s = doc
                .get_first(self.fields.album)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let duration_ms = doc.get_first(self.fields.duration_ms).and_then(|v| v.as_u64()).unwrap_or(0);
            let sync_level = doc.get_first(self.fields.sync_level).and_then(|v| v.as_u64()).unwrap_or(1);
            let item = SearchTrackItem {
                id,
                title: title_s,
                artist: artist_s,
                album: album_s,
                duration_ms,
                sync_type: SyncType::from_level(sync_level as i64),
                source: crate::db::PUBLIC_SOURCE.to_owned(),
                isrc: None,
            };
            let gkey = crate::db::search_group_key(&item.artist, &item.title);
            match groups.get_mut(&gkey) {
                Some(g) => {
                    g.freq += 1;
                    if score > g.best_score {
                        g.best_score = score;
                    }
                    let replace = (
                        item.sync_type.clone(),
                        std::cmp::Reverse(crate::db::clean_title_penalty(&item.title)),
                        item.id,
                    ) > (
                        g.best_item.sync_type.clone(),
                        std::cmp::Reverse(crate::db::clean_title_penalty(&g.best_item.title)),
                        g.best_item.id,
                    );
                    if replace {
                        g.best_item = item;
                    }
                }
                None => {
                    groups.insert(
                        gkey,
                        Group {
                            best_item: item,
                            freq: 1,
                            best_score: score,
                        },
                    );
                }
            }
        }

        let mut ranked: Vec<Group> = groups.into_values().collect();
        ranked.sort_by_cached_key(|g| {
            let tier = crate::db::match_tier(&g.best_item.title, &g.best_item.artist, &words);
            let srank = crate::db::search_rank_fields(&g.best_item.title, &g.best_item.artist, &words);
            let score_ord = (g.best_score * 1000.0).round() as i64;
            (
                tier,
                std::cmp::Reverse(g.freq),
                srank,
                std::cmp::Reverse(score_ord),
                std::cmp::Reverse(g.best_item.sync_type.clone()),
                std::cmp::Reverse(g.best_item.id),
            )
        });
        let start = offset.min(ranked.len());
        let end = (start + limit).min(ranked.len());
        Ok(ranked[start..end]
            .iter()
            .map(|g| g.best_item.clone())
            .collect())
    }

    pub fn search(
        &self,
        q: Option<&str>,
        title: Option<&str>,
        artist: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<SearchTrackItem>> {
        let lim = limit.clamp(1, 100) as usize;
        let off = offset as usize;
        let exact = self.run_query(q, title, artist, lim, off, false)?;
        if !exact.is_empty() {
            return Ok(exact);
        }
        self.run_query(q, title, artist, lim, off, true)
    }

    pub fn build_from_sqlite_dbs(
        out_dir: &Path,
        db_paths: &[std::path::PathBuf],
        heap_bytes: usize,
    ) -> Result<u64> {
        if out_dir.exists() {
            std::fs::remove_dir_all(out_dir)?;
        }
        std::fs::create_dir_all(out_dir)?;
        let (schema, fields) = build_schema();
        let index = Index::create_in_dir(out_dir, schema)?;
        register_tokenizer(&index);
        let mut writer = index.writer(heap_bytes.max(64_000_000))?;
        let mut seen = std::collections::HashSet::<i64>::new();
        let mut total: u64 = 0;

        for db_path in db_paths {
            let conn = rusqlite::Connection::open_with_flags(
                db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .with_context(|| format!("failed to open {db_path:?}"))?;
            conn.execute_batch("PRAGMA query_only = ON; PRAGMA cache_size = -16000;")?;
            let mut stmt = conn.prepare(
                "SELECT id, title, artist, album, duration_ms, sync_level FROM tracks",
            )?;
            let mut rows = stmt.query([])?;
            let mut file_rows: u64 = 0;
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                if !seen.insert(id) {
                    continue;
                }
                let title: String = r.get(1)?;
                let artist: String = r.get(2)?;
                let album: Option<String> = r.get(3)?;
                let duration_ms: i64 = r.get(4)?;
                let sync_level: i64 = r.get(5)?;
                writer.add_document(doc!(
                    fields.id => id,
                    fields.title => title,
                    fields.artist => artist,
                    fields.album => album.as_deref().unwrap_or(""),
                    fields.duration_ms => duration_ms.max(0) as u64,
                    fields.sync_level => sync_level.max(1) as u64,
                ))?;
                file_rows += 1;
                total += 1;
                if total % 1_000_000 == 0 {
                    tracing::info!(indexed = total, "tantivy indexing progress");
                }
            }
            tracing::info!(db = ?db_path, rows = file_rows, total = total, "finished indexing db");
        }

        tracing::info!(total = total, "committing tantivy index...");
        writer.commit()?;
        writer.wait_merging_threads()?;
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn indexes_searches_and_handles_typos() {
        let dir = std::env::temp_dir().join(format!(
            "lw_tantivy_test_{}",
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let idx = SearchIndex::open_or_create(&dir, 15_000_000).unwrap();
        idx.upsert(1, "Blinding Lights", "The Weeknd", Some("After Hours"), 200_000, 2)
            .unwrap();
        idx.upsert(2, "Wildest Dreams", "Taylor Swift", Some("1989"), 220_000, 1)
            .unwrap();
        idx.commit().unwrap();

        let exact = idx.search(Some("blinding lights"), None, None, 10, 0).unwrap();
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].id, 1);
        assert_eq!(exact[0].sync_type, SyncType::Word);

        let fuzzy = idx.search(Some("blnding lghts"), None, None, 10, 0).unwrap();
        assert_eq!(fuzzy.len(), 1);
        assert_eq!(fuzzy[0].id, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
