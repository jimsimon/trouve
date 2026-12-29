//! The Trouve index: incremental, content-addressed, multithreaded.
//!
//! Assembly works from a manifest of `(path, content key)` pairs: identical
//! manifests load from mmap snapshots, compatible changes patch the previous
//! snapshot, and remaining cached files load from a store shared across
//! branches and worktrees. Missing files are parsed/chunked/tokenized in
//! parallel with rayon and embedded in batches, and the BM25 corpus statistics
//! are recomputed on every assembly (cheap relative to embedding).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, bail};
use rayon::prelude::*;

use crate::bm25::Bm25Index;
use crate::chunk::chunk_source;
use crate::dense::DenseIndex;
use crate::embed::EmbeddingModel;
use crate::languages::{FileStatus, detect_language, file_status_for_bytes, get_extensions};
use crate::manifest::{FileRecord, RepoIdentity, build_manifest, detect_repo_identity};
use crate::search;
use crate::snapshot;
use crate::stats::save_search_stats;
use crate::store::{ChunkStore, FileEntry, StoredChunk};
use crate::tokens::{TokenDocs, tokenize};
use crate::types::{CallType, Chunk, ContentType, IndexStats, SearchResult};

/// How the index build went: total files and how many needed fresh computation.
#[derive(Debug, Clone, Default)]
pub struct BuildStats {
    pub files_total: usize,
    /// Files whose entries were read from the content-addressed store.
    pub files_from_store: usize,
    /// Files spliced zero-copy out of a previous snapshot (exact-match load
    /// or patch copies) without touching the store.
    pub files_from_snapshot: usize,
    pub files_computed: usize,
    pub chunks_total: usize,
}

impl BuildStats {
    /// Files reused from any cache layer instead of being recomputed.
    pub fn files_reused(&self) -> usize {
        self.files_from_store + self.files_from_snapshot
    }

    /// Fraction of files served from a cache layer, in `[0, 1]`.
    pub fn cache_hit_rate(&self) -> f64 {
        if self.files_total == 0 {
            return 0.0;
        }
        self.files_reused() as f64 / self.files_total as f64
    }
}

pub struct TrouveIndex {
    cache_identity: IndexIdentity,
    model: Arc<EmbeddingModel>,
    pub chunks: Vec<Chunk>,
    dense: DenseIndex,
    bm25: Bm25Index,
    file_mapping: HashMap<String, Vec<usize>>,
    language_mapping: HashMap<String, Vec<usize>>,
    file_sizes: HashMap<String, usize>,
    content: Vec<ContentType>,
    pub build_stats: BuildStats,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct IndexIdentity {
    store_identity: String,
    manifest_hash: [u8; 32],
}

impl IndexIdentity {
    fn new(store_identity: &str, manifest_hash: [u8; 32]) -> Self {
        Self {
            store_identity: store_identity.to_string(),
            manifest_hash,
        }
    }
}

impl TrouveIndex {
    /// Create and index a TrouveIndex from a directory.
    pub fn from_path(
        path: &Path,
        content: &[ContentType],
        model_id: Option<&str>,
    ) -> Result<TrouveIndex> {
        if !path.exists() {
            bail!("Path does not exist: {}", path.display());
        }
        if !path.is_dir() {
            bail!("Path is not a directory: {}", path.display());
        }
        let root = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let identity = detect_repo_identity(&root);
        Self::build(
            &root,
            identity.as_str().to_string(),
            &identity,
            content,
            model_id,
        )
    }

    fn build(
        root: &Path,
        store_identity: String,
        repo_identity: &RepoIdentity,
        content: &[ContentType],
        model_id: Option<&str>,
    ) -> Result<TrouveIndex> {
        let content: Vec<ContentType> = if content.is_empty() {
            vec![ContentType::Code]
        } else {
            content.to_vec()
        };
        let model = crate::utils::timed("model load", || EmbeddingModel::load(model_id))?;
        let store = ChunkStore::open(&store_identity)?;
        let extensions = get_extensions(&content);
        let manifest = crate::utils::timed("manifest", || {
            build_manifest(root, repo_identity, &extensions, &store)
        })?;

        // All paths assemble in rel_path order; sort the manifest up front.
        let mut manifest = manifest;
        manifest.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

        // Fast path 1: identical manifest -> mmap the assembled snapshot and
        // skip per-file store reads and index reconstruction entirely.
        let manifest_hash = manifest_digest(&manifest, &content, &model.model_id);
        let cache_identity = IndexIdentity::new(&store_identity, manifest_hash);
        let snapshot_dir = store.root().join("snapshots");
        let content_strs: Vec<String> = content.iter().map(|c| c.as_str().to_string()).collect();
        if let Some(snap) = snapshot::load(&snapshot_dir, &manifest_hash, &model.model_id) {
            let stats = BuildStats {
                files_total: manifest.len(),
                files_from_store: 0,
                files_from_snapshot: manifest.len(),
                files_computed: 0,
                chunks_total: snap.chunks.len(),
            };
            return Ok(Self::from_loaded(
                snap,
                model,
                content,
                stats,
                cache_identity,
            ));
        }

        // Fast path 2: patch the newest compatible snapshot. Only changed
        // files pay for store reads or recomputation; everything else is
        // spliced out of the old mapping.
        if let Some(old) = snapshot::open_latest(&snapshot_dir, &model.model_id, &content_strs) {
            // Incompatible or failed patches fall through to full assembly.
            if let Ok(Some((snap, stats))) = Self::build_by_patching(
                &old,
                &manifest,
                &model,
                &store,
                &snapshot_dir,
                &manifest_hash,
                &content_strs,
            ) {
                return Ok(Self::from_loaded(
                    snap,
                    model,
                    content,
                    stats,
                    cache_identity,
                ));
            }
        }

        // Phase 1: look up every manifest record in the store (parallel).
        let keyed: Vec<(FileRecord, String, Option<FileEntry>)> =
            crate::utils::timed("store lookups", || {
                std::mem::take(&mut manifest)
                    .into_par_iter()
                    .map(|record| {
                        let language = detect_language(Path::new(&record.rel_path));
                        let key =
                            ChunkStore::entry_key(&record.content_key, language, &model.model_id);
                        let cached = store.get(&key);
                        (record, key, cached)
                    })
                    .collect()
            });

        let files_total = keyed.len();
        let mut hits: Vec<(FileRecord, FileEntry)> = Vec::new();
        let mut misses: Vec<(FileRecord, String)> = Vec::new();
        for (record, key, cached) in keyed {
            match cached {
                Some(entry) => hits.push((record, entry)),
                None => misses.push((record, key)),
            }
        }
        let files_from_store = hits.len();
        let files_computed = misses.len();

        // Phases 2+3: chunk, tokenize, embed, and persist missing files.
        let computed = compute_file_entries(misses, &model, &store);

        // Phase 4: assemble in manifest order (hits and computed interleaved
        // back into a single sorted-by-path sequence). Per-file work runs in
        // parallel and moves data out of the entries instead of cloning.
        let assemble_start = std::time::Instant::now();
        let mut per_file: Vec<(FileRecord, FileEntry)> = hits;
        per_file.extend(
            computed
                .into_iter()
                .map(|(record, _, entry)| (record, entry)),
        );
        per_file.sort_by(|a, b| a.0.rel_path.cmp(&b.0.rel_path));

        let dim = per_file
            .iter()
            .map(|(_, e)| e.dim as usize)
            .find(|d| *d > 0)
            .unwrap_or(0);

        struct FilePart {
            rel_path: String,
            content_key: String,
            chunks: Vec<Chunk>,
            vectors: Vec<f32>,
            tokens: TokenDocs,
        }
        let parts: Vec<FilePart> = per_file
            .into_par_iter()
            .map(|(record, entry)| {
                let language = detect_language(Path::new(&record.rel_path));
                let path_tokens = path_enrichment_tokens(&record.rel_path);
                let entry_dim = entry.dim as usize;
                let n = entry.chunks.len();
                let mut chunks = Vec::with_capacity(n);
                let mut vectors = Vec::with_capacity(n * dim);
                // One doc per chunk: stored content tokens + path tokens.
                let mut tokens = TokenDocs::default();
                let entry_tokens = entry.tokens;
                for (i, stored) in entry.chunks.into_iter().enumerate() {
                    if i < entry_tokens.n_docs() {
                        for tok in entry_tokens.doc_tokens(i) {
                            tokens.push_token_bytes(tok);
                        }
                    } else {
                        tokens.push_text(&stored.content);
                    }
                    for tok in &path_tokens {
                        tokens.push_token_bytes(tok.as_bytes());
                    }
                    tokens.finish_doc();
                    if entry_dim == dim && entry.embeddings.len() >= (i + 1) * dim {
                        vectors.extend_from_slice(&entry.embeddings[i * dim..(i + 1) * dim]);
                    } else {
                        vectors.extend(std::iter::repeat_n(0.0, dim));
                    }
                    chunks.push(Chunk {
                        content: stored.content,
                        file_path: record.rel_path.clone(),
                        start_line: stored.start_line,
                        end_line: stored.end_line,
                        language: language.map(|l| l.to_string()),
                    });
                }
                FilePart {
                    rel_path: record.rel_path,
                    content_key: record.content_key,
                    chunks,
                    vectors,
                    tokens,
                }
            })
            .collect();

        let total_chunks: usize = parts.iter().map(|p| p.chunks.len()).sum();
        let mut chunks: Vec<Chunk> = Vec::with_capacity(total_chunks);
        let mut vectors: Vec<f32> = Vec::with_capacity(total_chunks * dim);
        let mut docs = TokenDocs::default();
        let mut manifest_entries: Vec<snapshot::ManifestEntry> = Vec::with_capacity(parts.len());
        for part in parts {
            manifest_entries.push(snapshot::ManifestEntry {
                rel_path: part.rel_path,
                content_key: part.content_key,
                first_row: chunks.len() as u32,
                n_rows: part.chunks.len() as u32,
            });
            chunks.extend(part.chunks);
            vectors.extend_from_slice(&part.vectors);
            docs.append(&part.tokens);
        }

        if chunks.is_empty() {
            bail!("No supported files found under {}.", root.display());
        }

        let chunks_total = chunks.len();
        if std::env::var_os("TROUVE_TIMING").is_some() {
            eprintln!(
                "[timing] assemble chunks: {:.1} ms",
                assemble_start.elapsed().as_secs_f64() * 1e3
            );
        }
        let bm25 = crate::utils::timed("bm25 build", || Bm25Index::build_flat(&docs));
        drop(docs); // three flat buffers; freeing is trivial
        let dense = crate::utils::timed("dense build", || {
            DenseIndex::from_unnormalized_flat(vectors, dim, chunks_total)
        });

        // Persist the assembled index so the next identical-manifest build is
        // a single mmap. Best effort: a failed write only costs speed.
        crate::utils::timed("snapshot write", || {
            let _ = snapshot::save(
                &snapshot_dir,
                &manifest_hash,
                &model.model_id,
                &content_strs,
                manifest_entries,
                &chunks,
                &dense,
                &bm25,
            );
        });
        crate::utils::timed("store gc", || store.maybe_gc());

        let stats = BuildStats {
            files_total,
            files_from_store,
            files_from_snapshot: 0,
            files_computed,
            chunks_total,
        };
        Ok(Self::from_loaded(
            snapshot::LoadedSnapshot {
                chunks,
                dense,
                bm25,
            },
            model,
            content,
            stats,
            cache_identity,
        ))
    }

    /// Wrap loaded/assembled index pieces into a `TrouveIndex`.
    fn from_loaded(
        snap: snapshot::LoadedSnapshot,
        model: Arc<EmbeddingModel>,
        content: Vec<ContentType>,
        build_stats: BuildStats,
        cache_identity: IndexIdentity,
    ) -> TrouveIndex {
        let (file_mapping, language_mapping) = populate_mappings(&snap.chunks);
        let mut file_sizes: HashMap<String, usize> = HashMap::new();
        for chunk in &snap.chunks {
            *file_sizes.entry(chunk.file_path.clone()).or_insert(0) += chunk.content.len();
        }
        TrouveIndex {
            cache_identity,
            model,
            chunks: snap.chunks,
            dense: snap.dense,
            bm25: snap.bm25,
            file_mapping,
            language_mapping,
            file_sizes,
            content,
            build_stats,
        }
    }

    pub(crate) fn cache_identity(&self) -> &IndexIdentity {
        &self.cache_identity
    }

    /// Approximate uniquely-owned heap storage retained by this index.
    ///
    /// File-backed dense/BM25 snapshot buffers and the process-global
    /// embedding model are excluded. The estimate is intentionally
    /// conservative for hash-table control bytes and allocator rounding.
    pub fn estimated_heap_bytes(&self) -> usize {
        fn string_bytes(value: &String) -> usize {
            value.capacity()
        }

        fn mapping_bytes(mapping: &HashMap<String, Vec<usize>>) -> usize {
            mapping.capacity()
                * (std::mem::size_of::<String>() + std::mem::size_of::<Vec<usize>>() + 1)
                + mapping
                    .iter()
                    .map(|(key, values)| {
                        string_bytes(key) + values.capacity() * std::mem::size_of::<usize>()
                    })
                    .sum::<usize>()
        }

        let chunks = self.chunks.capacity() * std::mem::size_of::<Chunk>()
            + self
                .chunks
                .iter()
                .map(|chunk| {
                    chunk.content.capacity()
                        + chunk.file_path.capacity()
                        + chunk
                            .language
                            .as_ref()
                            .map_or(0, std::string::String::capacity)
                })
                .sum::<usize>();
        let file_sizes = self.file_sizes.capacity()
            * (std::mem::size_of::<String>() + std::mem::size_of::<usize>() + 1)
            + self.file_sizes.keys().map(string_bytes).sum::<usize>();

        std::mem::size_of::<Self>()
            + self.cache_identity.store_identity.capacity()
            + chunks
            + self.dense.estimated_heap_bytes()
            + self.bm25.estimated_heap_bytes()
            + mapping_bytes(&self.file_mapping)
            + mapping_bytes(&self.language_mapping)
            + file_sizes
            + self.content.capacity() * std::mem::size_of::<ContentType>()
    }

    /// Build by patching the newest compatible snapshot: unchanged files are
    /// spliced from the old mapping, changed files come from the store or are
    /// recomputed. Returns `Ok(None)` when the snapshot is unusable (e.g.
    /// embedding dimension mismatch with fresh entries).
    #[allow(clippy::too_many_arguments)]
    fn build_by_patching(
        old: &snapshot::RawSnapshot,
        manifest: &[FileRecord],
        model: &Arc<EmbeddingModel>,
        store: &ChunkStore,
        snapshot_dir: &Path,
        manifest_hash: &[u8; 32],
        content_strs: &[String],
    ) -> Result<Option<(snapshot::LoadedSnapshot, BuildStats)>> {
        let old_by_path: HashMap<&str, &snapshot::ManifestEntry> = old
            .manifest()
            .iter()
            .map(|e| (e.rel_path.as_str(), e))
            .collect();

        // Classify every file: unchanged (copy rows), or changed/new (needs
        // a store entry, possibly computed).
        enum Plan<'m> {
            Copy(&'m FileRecord, u32, u32),
            Need(&'m FileRecord, String),
        }
        let plans: Vec<Plan> = manifest
            .iter()
            .map(|record| {
                if let Some(entry) = old_by_path.get(record.rel_path.as_str())
                    && entry.content_key == record.content_key
                {
                    return Plan::Copy(record, entry.first_row, entry.n_rows);
                }
                let language = detect_language(Path::new(&record.rel_path));
                let key = ChunkStore::entry_key(&record.content_key, language, &model.model_id);
                Plan::Need(record, key)
            })
            .collect();

        // Fetch store entries for changed files (parallel), compute the rest.
        let fetched: Vec<(&FileRecord, String, Option<FileEntry>)> =
            crate::utils::timed("patch store lookups", || {
                plans
                    .par_iter()
                    .filter_map(|plan| match plan {
                        Plan::Copy(..) => None,
                        Plan::Need(record, key) => Some((*record, key.clone(), store.get(key))),
                    })
                    .collect()
            });
        // Everything not fetched from the store below is spliced from the
        // old snapshot (Plan::Copy).
        let files_from_snapshot = manifest.len() - fetched.len();
        let mut entries: HashMap<&str, FileEntry> = HashMap::new();
        let mut misses: Vec<(FileRecord, String)> = Vec::new();
        for (record, key, cached) in fetched {
            match cached {
                Some(entry) => {
                    entries.insert(record.rel_path.as_str(), entry);
                }
                None => misses.push(((*record).clone(), key)),
            }
        }
        let files_from_store = entries.len();
        let files_computed = misses.len();
        for (record, _, entry) in compute_file_entries(misses, model, store) {
            // Keys the borrowed map by the manifest's copy of the path.
            let rel: &str = &manifest
                .iter()
                .find(|r| r.rel_path == record.rel_path)
                .expect("computed record comes from the manifest")
                .rel_path;
            entries.insert(rel, entry);
        }

        // Fresh entries must match the snapshot's embedding dimension.
        let dim = old.dim();
        if entries
            .values()
            .any(|e| !e.chunks.is_empty() && e.dim as usize != dim)
        {
            return Ok(None);
        }

        let files: Vec<snapshot::PatchFile> = plans
            .iter()
            .map(|plan| match plan {
                Plan::Copy(record, first_row, n_rows) => snapshot::PatchFile {
                    rel_path: &record.rel_path,
                    source: snapshot::PatchSource::Copy {
                        first_row: *first_row,
                        n_rows: *n_rows,
                    },
                },
                Plan::Need(record, _) => snapshot::PatchFile {
                    rel_path: &record.rel_path,
                    source: snapshot::PatchSource::Fresh(&entries[record.rel_path.as_str()]),
                },
            })
            .collect();

        let snap = crate::utils::timed("patch splice", || snapshot::patch(old, &files))?;
        if snap.chunks.is_empty() {
            bail!("no chunks after patch");
        }

        // Persist the patched index for the next exact-match load.
        let mut manifest_entries: Vec<snapshot::ManifestEntry> = Vec::with_capacity(manifest.len());
        let mut row = 0u32;
        for (plan, record) in plans.iter().zip(manifest) {
            let n_rows = match plan {
                Plan::Copy(_, _, n) => *n,
                Plan::Need(..) => entries[record.rel_path.as_str()].chunks.len() as u32,
            };
            manifest_entries.push(snapshot::ManifestEntry {
                rel_path: record.rel_path.clone(),
                content_key: record.content_key.clone(),
                first_row: row,
                n_rows,
            });
            row += n_rows;
        }
        crate::utils::timed("snapshot write", || {
            let _ = snapshot::save(
                snapshot_dir,
                manifest_hash,
                &model.model_id,
                content_strs,
                manifest_entries,
                &snap.chunks,
                &snap.dense,
                &snap.bm25,
            );
        });
        crate::utils::timed("store gc", || store.maybe_gc());

        let stats = BuildStats {
            files_total: manifest.len(),
            files_from_store,
            files_from_snapshot,
            files_computed,
            chunks_total: snap.chunks.len(),
        };
        Ok(Some((snap, stats)))
    }

    /// Stats of the index.
    pub fn stats(&self) -> IndexStats {
        let mut languages: HashMap<String, usize> = HashMap::new();
        for chunk in &self.chunks {
            if let Some(lang) = &chunk.language {
                *languages.entry(lang.clone()).or_insert(0) += 1;
            }
        }
        IndexStats {
            indexed_files: self.file_mapping.len(),
            total_chunks: self.chunks.len(),
            languages,
        }
    }

    fn selector(
        &self,
        filter_languages: Option<&[String]>,
        filter_paths: Option<&[String]>,
    ) -> Option<Vec<usize>> {
        let mut selector: Vec<usize> = Vec::new();
        let mut any_filter = false;
        if let Some(languages) = filter_languages {
            any_filter = !languages.is_empty() || any_filter;
            for lang in languages {
                if let Some(ids) = self.language_mapping.get(lang) {
                    selector.extend(ids.iter().copied());
                }
            }
        }
        if let Some(paths) = filter_paths {
            any_filter = !paths.is_empty() || any_filter;
            for p in paths {
                if let Some(ids) = self.file_mapping.get(p) {
                    selector.extend(ids.iter().copied());
                }
            }
        }
        if !any_filter || selector.is_empty() {
            if any_filter {
                // Filters were requested but matched nothing: empty selector.
                return Some(Vec::new());
            }
            return None;
        }
        selector.sort_unstable();
        selector.dedup();
        Some(selector)
    }

    /// Search the index and return the top-k most relevant chunks.
    #[allow(clippy::too_many_arguments)]
    pub fn search(
        &self,
        query: &str,
        top_k: usize,
        alpha: Option<f64>,
        filter_languages: Option<&[String]>,
        filter_paths: Option<&[String]>,
        rerank: Option<bool>,
        max_snippet_lines: Option<usize>,
    ) -> Vec<SearchResult> {
        if self.chunks.is_empty() || query.trim().is_empty() {
            return Vec::new();
        }
        let resolved_rerank = rerank.unwrap_or_else(|| self.content.contains(&ContentType::Code));
        let selector = self.selector(filter_languages, filter_paths);
        let results = search::search(
            query,
            &self.model,
            &self.dense,
            &self.bm25,
            &self.chunks,
            top_k,
            alpha,
            selector.as_deref(),
            resolved_rerank,
        );
        save_search_stats(
            &results,
            CallType::Search,
            &self.file_sizes,
            max_snippet_lines,
        );
        results
    }

    /// Number of files that contributed at least one chunk.
    pub fn indexed_file_count(&self) -> usize {
        self.file_mapping.len()
    }

    /// Cosine similarity between the query and its nearest chunk. Unlike
    /// search scores this is comparable across indexes built with the same
    /// embedding model, so it can rank repositories against each other.
    pub fn best_semantic_similarity(&self, query: &str) -> Option<f64> {
        if self.chunks.is_empty() || query.trim().is_empty() {
            return None;
        }
        search::search_semantic(query, &self.model, &self.dense, 1, None)
            .first()
            .map(|(_, similarity)| *similarity)
    }

    /// Return chunks semantically similar to the given chunk.
    pub fn find_related(
        &self,
        source: &Chunk,
        top_k: usize,
        max_snippet_lines: Option<usize>,
    ) -> Vec<SearchResult> {
        let selector: Option<Vec<usize>> = source
            .language
            .as_ref()
            .and_then(|lang| self.language_mapping.get(lang).cloned());
        let results = search::find_related(
            source,
            &self.model,
            &self.dense,
            &self.chunks,
            top_k,
            selector.as_deref(),
        );
        save_search_stats(
            &results,
            CallType::FindRelated,
            &self.file_sizes,
            max_snippet_lines,
        );
        results
    }
}

/// Chunk, tokenize, embed, and persist a batch of files that missed the
/// store. Returns `(record, key, entry)` per readable file.
fn compute_file_entries(
    misses: Vec<(FileRecord, String)>,
    model: &Arc<EmbeddingModel>,
    store: &ChunkStore,
) -> Vec<(FileRecord, String, FileEntry)> {
    // Parse + chunk + tokenize in parallel. Chunk contents are moved (not
    // cloned) into the stored entries; embedding reads them by reference.
    let mut computed: Vec<(FileRecord, String, FileEntry)> =
        crate::utils::timed("chunk+tokenize", || {
            misses
                .into_par_iter()
                .filter_map(|(record, key)| {
                    let bytes = std::fs::read(&record.abs_path).ok()?;
                    let entry = match file_status_for_bytes(&bytes) {
                        FileStatus::Valid => {
                            let source = String::from_utf8_lossy(&bytes);
                            let language = detect_language(Path::new(&record.rel_path));
                            let chunks = chunk_source(&source, &record.rel_path, language);
                            let mut tokens = TokenDocs::default();
                            for c in &chunks {
                                tokens.push_text(&c.content);
                                tokens.finish_doc();
                            }
                            FileEntry {
                                chunks: chunks
                                    .into_iter()
                                    .map(|c| StoredChunk {
                                        content: c.content,
                                        start_line: c.start_line,
                                        end_line: c.end_line,
                                    })
                                    .collect(),
                                embeddings: Vec::new(),
                                dim: 0,
                                tokens,
                            }
                        }
                        // Too large or empty: store an empty entry so the
                        // file is never re-read on subsequent builds.
                        _ => FileEntry::default(),
                    };
                    Some((record, key, entry))
                })
                .collect()
        });

    // Embed all fresh chunks in one large parallel pass, straight into a
    // flat row-major buffer (no per-chunk vector allocations).
    let (embeddings, dim) = {
        let all_texts: Vec<&str> = computed
            .iter()
            .flat_map(|(_, _, entry)| entry.chunks.iter().map(|c| c.content.as_str()))
            .collect();
        let flat = crate::utils::timed("embed", || model.embed_refs_flat(&all_texts));
        (flat, if all_texts.is_empty() { 0 } else { model.dim() })
    };

    // Scatter embedding rows back to entries and persist, in parallel.
    let mut offsets: Vec<usize> = Vec::with_capacity(computed.len());
    let mut cursor = 0usize;
    for (_, _, entry) in &computed {
        offsets.push(cursor);
        cursor += entry.chunks.len();
    }
    crate::utils::timed("store writes", || {
        computed
            .par_iter_mut()
            .zip(offsets)
            .for_each(|((_, key, entry), start)| {
                let n = entry.chunks.len();
                entry.embeddings = embeddings[start * dim..(start + n) * dim].to_vec();
                entry.dim = dim as u32;
                if let Err(error) = store.put(key, entry) {
                    eprintln!("warning: failed to write search cache entry {key}: {error:#}");
                }
            });
    });

    computed
}

/// Digest of everything that determines the assembled index: the set of
/// `(path, content key)` pairs plus every parameter baked into store entries.
fn manifest_digest(manifest: &[FileRecord], content: &[ContentType], model_id: &str) -> [u8; 32] {
    let mut pairs: Vec<(&str, &str)> = manifest
        .iter()
        .map(|r| (r.rel_path.as_str(), r.content_key.as_str()))
        .collect();
    pairs.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    for (path, key) in pairs {
        hasher.update(path.as_bytes());
        hasher.update(b"\x00");
        hasher.update(key.as_bytes());
        hasher.update(b"\x00");
    }
    let mut sorted_content = content.to_vec();
    sorted_content.sort();
    for ct in sorted_content {
        hasher.update(ct.as_str().as_bytes());
        hasher.update(b"\x00");
    }
    hasher.update(model_id.as_bytes());
    hasher.update(b"\x00");
    hasher.update(&crate::chunk::DESIRED_CHUNK_LENGTH.to_le_bytes());
    hasher.update(&crate::store::STORE_VERSION.to_le_bytes());
    hasher.update(&snapshot::SNAPSHOT_VERSION.to_le_bytes());
    *hasher.finalize().as_bytes()
}

pub(crate) fn path_enrichment_tokens(rel_path: &str) -> Vec<String> {
    let path = Path::new(rel_path);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let dir_parts: Vec<&str> = path
        .parent()
        .map(|p| {
            p.components()
                .filter_map(|c| match c {
                    std::path::Component::Normal(s) => s.to_str(),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let keep = dir_parts.len().saturating_sub(3);
    let enrichment = format!("{stem} {stem} {}", dir_parts[keep..].join(" "));
    tokenize(&enrichment)
}

fn populate_mappings(
    chunks: &[Chunk],
) -> (HashMap<String, Vec<usize>>, HashMap<String, Vec<usize>>) {
    let mut file_mapping: HashMap<String, Vec<usize>> = HashMap::new();
    let mut language_mapping: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, chunk) in chunks.iter().enumerate() {
        if let Some(lang) = &chunk.language {
            language_mapping.entry(lang.clone()).or_default().push(i);
        }
        file_mapping
            .entry(chunk.file_path.clone())
            .or_default()
            .push(i);
    }
    (file_mapping, language_mapping)
}
