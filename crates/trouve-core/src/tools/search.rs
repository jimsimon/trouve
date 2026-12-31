//! Native semantic code search, backed by the trouve-search library
//! (hybrid BM25 + embedding index with an incremental, content-addressed
//! chunk store shared across branches and worktrees).
//!
//! Fast codebase indexing is a core harness feature: these tools run
//! in-process — no MCP server, no external binary — and share one LRU
//! index cache across all threads and sessions.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};
use trouve_search::mcp::{IndexCache, call_tool};
use trouve_search::types::ContentType;

use super::{Tool, ToolCtx, ToolResult};

const INDEX_WARM_QUEUE_CAPACITY: usize = 8;

struct IndexWarmQueue {
    sender: std::sync::mpsc::SyncSender<PathBuf>,
    pending: Arc<Mutex<std::collections::HashSet<PathBuf>>>,
}

fn index_warm_queue() -> &'static IndexWarmQueue {
    static QUEUE: OnceLock<IndexWarmQueue> = OnceLock::new();
    QUEUE.get_or_init(|| {
        let (sender, receiver) =
            std::sync::mpsc::sync_channel::<PathBuf>(INDEX_WARM_QUEUE_CAPACITY);
        let pending = Arc::new(Mutex::new(std::collections::HashSet::new()));
        let worker_pending = Arc::clone(&pending);
        std::thread::Builder::new()
            .name("trouve-index-warm".into())
            .spawn(move || {
                while let Ok(worktree) = receiver.recv() {
                    let started = std::time::Instant::now();
                    match trouve_search::index::TrouveIndex::from_path(
                        &worktree,
                        &[ContentType::Code],
                        None,
                    ) {
                        Ok(index) => {
                            let stats = index.stats();
                            tracing::info!(
                                "warmed search index for {} ({} files, {} chunks) in {:.1?}",
                                worktree.display(),
                                stats.indexed_files,
                                stats.total_chunks,
                                started.elapsed(),
                            );
                            drop(index);
                        }
                        // Non-fatal by design: no embedding model yet, not a
                        // real repo, etc. The first search call surfaces any
                        // persistent problem.
                        Err(error) => tracing::debug!(
                            "search index warm skipped for {}: {error:#}",
                            worktree.display()
                        ),
                    }
                    worker_pending.lock().unwrap().remove(&worktree);
                    trouve_search::release_unused_memory();
                }
            })
            .expect("spawning the search index warm worker");
        IndexWarmQueue { sender, pending }
    })
}

/// Build the search index for a session worktree on one bounded background
/// worker — the in-process equivalent of the agent plugins' SessionStart
/// hook (which runs `trouve-search stats` in the background). The build
/// populates the on-disk chunk store and snapshot shared across worktrees,
/// so the session's first `search` call assembles from cache instantly.
/// Duplicate requests for one worktree are coalesced and bursts are bounded,
/// preventing concurrent session creation from multiplying index-build peaks.
pub fn warm_index_in_background(worktree: PathBuf) {
    let worktree = worktree.canonicalize().unwrap_or(worktree);
    let queue = index_warm_queue();
    if !queue.pending.lock().unwrap().insert(worktree.clone()) {
        tracing::debug!("coalescing search index warm for {}", worktree.display());
        return;
    }
    if let Err(error) = queue.sender.try_send(worktree.clone()) {
        queue.pending.lock().unwrap().remove(&worktree);
        tracing::debug!(
            "search index warm queue is full; deferring {} until first search: {error}",
            worktree.display()
        );
    }
}

/// Opportunistic index-store GC after a session is archived or deleted.
///
/// The chunk store is shared across every worktree and branch of a repo
/// (keyed by its git common dir), so there is no per-session data to delete.
/// Instead, snapshots auto-prune and a throttled mark-and-sweep reclaims
/// entries no kept snapshot references; session teardown is a natural moment
/// to trigger that sweep.
pub fn gc_index_store_in_background(repo: PathBuf) {
    std::thread::spawn(move || {
        let identity = trouve_search::manifest::detect_repo_identity(&repo);
        match trouve_search::store::ChunkStore::open(identity.as_str()) {
            Ok(store) => {
                if let Some(report) = store.maybe_gc() {
                    tracing::info!(
                        "search index GC for {}: removed {} entries ({} bytes)",
                        repo.display(),
                        report.entries_removed,
                        report.bytes_removed,
                    );
                }
            }
            Err(e) => tracing::debug!("search index GC skipped for {}: {e:#}", repo.display()),
        }
    });
}

/// System-prompt guidance for external vendor agents (Claude Code, Codex)
/// that reach trouve's search tools over the MCP bridge. Vendor agents
/// strongly prefer their built-in shell/grep/glob tools; this steers them to
/// the semantic index first (wording adapted from trouve-search's agent
/// plugin docs). Tool references stay vendor-neutral — Claude sees the tools
/// as `mcp__trouve__search`, Codex under its own MCP naming — so they are
/// described by server + tool name.
pub const VENDOR_SEARCH_GUIDANCE: &str = "\
## Code search (IMPORTANT)

This workspace has a pre-built semantic code index, exposed as the `search` \
tool on the `trouve` MCP server. It is your PRIMARY tool for exploring this \
codebase: finding code, files, or configuration by intent or by symbol name, \
locating implementations, or understanding how something works.

- Do NOT explore with shell scans (`find`, `grep`, `rg`, `ls -R`, `cat`) or \
  built-in grep/glob tools for discovery. Call `search` first; it returns \
  file paths with exact line numbers.
- Read the returned file at the given line directly. Never grep for content \
  a search result already located.
- Call `find_related` on the `trouve` server with a result's file_path and \
  line to find similar implementations, callers, or tests.
- Plain grep is appropriate only for exhaustive literal matches (e.g. every \
  occurrence of an exact string before a rename) after `search` has located \
  the primary definition.";

/// Full-bridge execution guidance. Vendor-native mutation tools are disabled
/// (Claude) or confined to a read-only sandbox (Codex); the MCP bridge is the
/// only supported path for side effects so the engine can serialize writes.
pub const VENDOR_TOOL_BRIDGE_GUIDANCE: &str = "\
## Tool execution

Use tools from the `trouve` MCP server for every file edit, shell command, \
git operation, or other side effect. Vendor-native mutation tools are not \
available in this turn. In particular, do not use Codex's built-in \
`apply_patch` or `exec_command` for mutations; use the corresponding `trouve` \
MCP tools. A read-only error from a vendor-native tool does not mean the \
trouve thread or Code mode is read-only. Independent read-only tool calls may \
run in parallel; trouve serializes mutation-capable calls within the session \
worktree.

The advertised edit-tool catalog is model-specific and authoritative. Use its \
preferred existing-file editor. When `hashline_edit` is advertised as required, \
use `read_file` with `format=hashline` first and never invent or reuse a snapshot \
tag after the file changes. Creation, deletion, and any controlled fallback are \
advertised separately when available.";

/// One cache for the whole executor: indexes are expensive to build and
/// cheap to re-validate, so every session shares them. The cache locks
/// per repo/content variant internally, so unrelated searches don't
/// serialize on each other.
pub fn shared_cache() -> Arc<IndexCache> {
    Arc::new(IndexCache::new(vec![ContentType::Code]))
}

/// Resolve the `repo` argument: session worktree by default, or a
/// workspace-relative subdirectory.
fn resolve_repo(ctx: &ToolCtx, args: &Value) -> Result<String, String> {
    match args.get("repo").and_then(Value::as_str) {
        None | Some("") | Some(".") => Ok(ctx.worktree.to_string_lossy().into_owned()),
        Some(url) if trouve_search::utils::is_git_url(url) => Err(
            "Remote git URLs are not supported; pass a workspace-relative directory.".to_string(),
        ),
        Some(rel) => ctx
            .resolve(rel)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| e.to_string()),
    }
}

/// One directory a search call runs against, and the prefix that turns its
/// repository-relative result paths into session-root-relative ones.
#[derive(Debug)]
struct SearchTarget {
    prefix: Option<String>,
    repo: String,
}

/// Decide what a call searches. A single-repository session searches its
/// worktree (or an explicit subdirectory) exactly as before. A
/// multi-repository session root is not a repository: with no `repo` the
/// call fans out over every attached repository, each through its own index
/// so the chunk store shared with the source checkout is reused (ADR 0059).
fn search_targets(
    name: &str,
    ctx: &ToolCtx,
    args: &mut Value,
) -> Result<Vec<SearchTarget>, String> {
    let Some(mounts) = ctx.mounted_repositories() else {
        return Ok(vec![SearchTarget {
            prefix: None,
            repo: resolve_repo(ctx, args)?,
        }]);
    };
    // `alpha`, `alpha/`, `./alpha` and `<session root>/alpha` are the same
    // directory.
    let root = ctx.worktree.to_string_lossy();
    let below_root = |path: &str| -> String {
        path.strip_prefix(root.as_ref())
            .filter(|below| below.is_empty() || below.starts_with('/'))
            .map_or(path, |below| below.trim_start_matches('/'))
            .trim_start_matches("./")
            .to_string()
    };
    let explicit = args
        .get("repo")
        .and_then(Value::as_str)
        .map(below_root)
        .map(|repo| repo.trim_end_matches('/').to_string())
        .filter(|repo| !repo.is_empty() && repo != ".");
    let mount_target = |mount: &str| SearchTarget {
        prefix: Some(mount.to_string()),
        repo: ctx.worktree.join(mount).to_string_lossy().into_owned(),
    };
    // A directory inside an attached repository. Its results are relative
    // to it, so its whole session-root-relative path is their prefix.
    let in_mount = |directory: &str| {
        mounts
            .iter()
            .any(|mount| directory.starts_with(&format!("{mount}/")))
    };
    let subdirectory_target = |directory: &str| -> Result<SearchTarget, String> {
        Ok(SearchTarget {
            prefix: Some(directory.to_string()),
            repo: ctx
                .resolve(directory)
                .map(|path| path.to_string_lossy().into_owned())
                .map_err(|error| error.to_string())?,
        })
    };
    // `find_related` starts from one file, so it runs in that file's
    // repository: the first component of a session-root-relative path.
    if name == "find_related" {
        let file_path = below_root(
            args.get("file_path")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        // The directory named with the call when the file is below it,
        // otherwise the repository the file is in.
        let repository = explicit
            .clone()
            .filter(|directory| file_path.starts_with(&format!("{directory}/")))
            .or_else(|| {
                file_path
                    .split_once('/')
                    .map(|(repository, _)| repository.to_string())
            });
        if let Some(repository) = repository.filter(|name| mounts.contains(name) || in_mount(name))
        {
            if let Some(relative) = file_path.strip_prefix(&format!("{repository}/")) {
                args["file_path"] = json!(relative);
            }
            return Ok(vec![if mounts.contains(&repository) {
                mount_target(&repository)
            } else {
                subdirectory_target(&repository)?
            }]);
        }
    }
    match explicit {
        Some(repo) if mounts.contains(&repo) => Ok(vec![mount_target(&repo)]),
        Some(repo) if in_mount(&repo) => Ok(vec![subdirectory_target(&repo)?]),
        Some(_) => Ok(vec![SearchTarget {
            prefix: None,
            repo: resolve_repo(ctx, args)?,
        }]),
        None if name == "find_related" => Err(format!(
            "file_path must start with an attached repository ({})",
            mounts.join(", ")
        )),
        None if mounts.is_empty() => Err(
            "no repository is attached to this chat; use list_repositories and \
             attach_repository first"
                .to_string(),
        ),
        None => Ok(mounts.iter().map(|mount| mount_target(mount)).collect()),
    }
}

/// Rewrite a result's repository-relative paths to session-root-relative
/// ones so the model can pass them straight to the file tools.
fn prefix_result_paths(output: &str, prefix: &str) -> Value {
    let Ok(mut parsed) = serde_json::from_str::<Value>(output) else {
        return json!({ "output": output });
    };
    if let Some(results) = parsed.get_mut("results").and_then(Value::as_array_mut) {
        for result in results {
            if let Some(path) = result.get("file_path").and_then(Value::as_str) {
                result["file_path"] = json!(format!("{prefix}/{path}"));
            }
        }
    }
    parsed
}

/// Run one trouve-search tool off the async threads (indexing is CPU-heavy
/// and the first call may download the embedding model).
async fn run_search_tool(
    cache: &Arc<IndexCache>,
    name: &'static str,
    ctx: &ToolCtx,
    args: &Value,
) -> ToolResult {
    let mut args = args.clone();
    let targets = match search_targets(name, ctx, &mut args) {
        Ok(targets) => targets,
        Err(e) => return ToolResult::error(e),
    };
    // Repositories are searched concurrently: the cache locks per repository.
    let runs = targets.iter().map(|target| {
        let mut args = args.clone();
        args["repo"] = json!(target.repo);
        let cache = cache.clone();
        async move {
            tokio::task::spawn_blocking(move || call_tool(&cache, name, &args))
                .await
                .unwrap_or_else(|e| Err(format!("{name} panicked: {e}")))
        }
    });
    let outputs = futures::future::join_all(runs).await;
    if let [target] = targets.as_slice()
        && target.prefix.is_none()
    {
        return match outputs.into_iter().next().expect("one target, one output") {
            Ok(text) => ToolResult::ok(Value::String(text)),
            Err(e) => ToolResult::error(e),
        };
    }
    let mut repositories = Vec::with_capacity(targets.len());
    let mut failures = 0;
    for (target, output) in targets.iter().zip(outputs) {
        let prefix = target.prefix.as_deref().unwrap_or_default();
        match output {
            Ok(text) => {
                let mut entry = prefix_result_paths(&text, prefix);
                entry["repository"] = json!(prefix);
                repositories.push(entry);
            }
            Err(error) => {
                failures += 1;
                repositories.push(json!({ "repository": prefix, "error": error }));
            }
        }
    }
    if failures == targets.len() {
        return ToolResult::error(
            repositories
                .iter()
                .filter_map(|entry| entry.get("error").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("; "),
        );
    }
    ToolResult::ok(Value::String(
        json!({ "repositories": repositories }).to_string(),
    ))
}

const REPO_PARAM: &str = "Workspace-relative directory or attached repository to \
     search. Default: the session worktree, or every attached repository when the chat \
     works across several.";
const SNIPPET_PARAM: &str = "Lines of source per result. Default (10): signature + first \
     body lines. 0: path and line range only.";
const CONTENT_PARAM: &str = "What to search: code, docs (documentation and prose), config \
     (YAML/TOML/etc.), or all. Omit to use the configured default.";

pub struct Search {
    pub(super) cache: Arc<IndexCache>,
}

#[async_trait::async_trait]
impl Tool for Search {
    fn name(&self) -> &'static str {
        "search"
    }
    fn description(&self) -> &'static str {
        "Semantic code search over the workspace (hybrid keyword + embedding index). \
         Query with function/class names or behavior descriptions, not error messages. \
         Returns file paths and line numbers — navigate directly there instead of grepping \
         for the same content. The first call indexes the repo (and may download the \
         embedding model once); repeat calls are fast."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Natural language or code query."},
                "repo": {"type": "string", "description": REPO_PARAM},
                "top_k": {"type": "integer", "description": "Number of results.", "minimum": 1, "maximum": 100, "default": 5},
                "max_snippet_lines": {"type": "integer", "description": SNIPPET_PARAM, "minimum": 0, "maximum": 1000, "default": 10},
                "content": {"type": "string", "enum": ["code", "docs", "config", "all"], "description": CONTENT_PARAM}
            },
            "required": ["query"]
        })
    }
    fn mutates(&self) -> bool {
        false
    }

    async fn run(&self, ctx: &ToolCtx, args: &Value) -> ToolResult {
        run_search_tool(&self.cache, "search", ctx, args).await
    }
}

pub struct FindRelated {
    pub(super) cache: Arc<IndexCache>,
}

#[async_trait::async_trait]
impl Tool for FindRelated {
    fn name(&self) -> &'static str {
        "find_related"
    }
    fn description(&self) -> &'static str {
        "Find code similar to a known location — implementations of an interface, callers \
         of a function, tests for a class. Use after `search` with a result's file_path \
         and line."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "file_path": {"type": "string", "description": "Path as reported by a search result."},
                "line": {"type": "integer", "description": "Line number (1-indexed)."},
                "repo": {"type": "string", "description": REPO_PARAM},
                "top_k": {"type": "integer", "description": "Number of results.", "minimum": 1, "maximum": 100, "default": 5},
                "max_snippet_lines": {"type": "integer", "description": SNIPPET_PARAM, "minimum": 0, "maximum": 1000, "default": 10},
                "content": {"type": "string", "enum": ["code", "docs", "config", "all"], "description": CONTENT_PARAM}
            },
            "required": ["file_path", "line"]
        })
    }
    fn mutates(&self) -> bool {
        false
    }

    async fn run(&self, ctx: &ToolCtx, args: &Value) -> ToolResult {
        run_search_tool(&self.cache, "find_related", ctx, args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subdirectory_of_an_attached_repository_keeps_root_relative_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("alpha").join("src")).unwrap();
        let ctx = ToolCtx {
            worktree: root.clone(),
            repository_mounts: Some(Arc::new(std::sync::RwLock::new(vec!["alpha".to_string()]))),
            ..Default::default()
        };
        let mut args = json!({ "query": "x", "repo": "alpha/src/" });
        let targets = search_targets("search", &ctx, &mut args).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].prefix.as_deref(), Some("alpha/src"));
        assert_eq!(
            targets[0].repo,
            root.join("alpha").join("src").to_string_lossy()
        );
        // find_related takes the same root-relative path a search returned.
        let mut args = json!({ "repo": "alpha/src", "file_path": "alpha/src/lib.rs", "line": 3 });
        let targets = search_targets("find_related", &ctx, &mut args).unwrap();
        assert_eq!(targets[0].prefix.as_deref(), Some("alpha/src"));
        assert_eq!(args["file_path"], "lib.rs");
        // The same directory and file, given below the session root.
        let absolute = root.join("alpha").join("src");
        let mut args = json!({ "query": "x", "repo": absolute.to_string_lossy() });
        let targets = search_targets("search", &ctx, &mut args).unwrap();
        assert_eq!(targets[0].prefix.as_deref(), Some("alpha/src"));
        let mut args = json!({
            "file_path": absolute.join("lib.rs").to_string_lossy(),
            "line": 3,
        });
        let targets = search_targets("find_related", &ctx, &mut args).unwrap();
        assert_eq!(targets[0].prefix.as_deref(), Some("alpha"));
        assert_eq!(args["file_path"], "src/lib.rs");
        // A file outside the directory named with it runs in its own
        // repository, not relative to that directory.
        let mut args = json!({ "repo": "alpha/src", "file_path": "alpha/docs/a.md", "line": 1 });
        let targets = search_targets("find_related", &ctx, &mut args).unwrap();
        assert_eq!(targets[0].prefix.as_deref(), Some("alpha"));
        assert_eq!(args["file_path"], "docs/a.md");
        // A path that leaves the session is still refused.
        let mut args = json!({ "query": "x", "repo": "alpha/../../outside" });
        assert!(search_targets("search", &ctx, &mut args).is_err());
    }

    #[test]
    fn multi_repository_searches_fan_out_and_prefix_paths() {
        let root = std::path::PathBuf::from("/session/root");
        let ctx = ToolCtx {
            worktree: root.clone(),
            repository_mounts: Some(Arc::new(std::sync::RwLock::new(vec![
                "alpha".to_string(),
                "beta".to_string(),
            ]))),
            ..Default::default()
        };
        let repos = |targets: &[SearchTarget]| {
            targets
                .iter()
                .map(|target| (target.prefix.clone(), target.repo.clone()))
                .collect::<Vec<_>>()
        };

        // No `repo`: every attached repository, each through its own index.
        let mut args = json!({ "query": "x" });
        let targets = search_targets("search", &ctx, &mut args).unwrap();
        assert_eq!(
            repos(&targets),
            [
                (Some("alpha".to_string()), "/session/root/alpha".to_string()),
                (Some("beta".to_string()), "/session/root/beta".to_string()),
            ]
        );
        // An attached repository named explicitly.
        let mut args = json!({ "query": "x", "repo": "beta" });
        let targets = search_targets("search", &ctx, &mut args).unwrap();
        assert_eq!(repos(&targets).len(), 1);
        assert_eq!(targets[0].prefix.as_deref(), Some("beta"));
        // Other spellings of the same directory get the same prefix, so
        // their results resolve from the session root too.
        for spelling in ["beta/", "./beta"] {
            let mut args = json!({ "query": "x", "repo": spelling });
            let targets = search_targets("search", &ctx, &mut args).unwrap();
            assert_eq!(
                repos(&targets),
                [(Some("beta".to_string()), "/session/root/beta".to_string())],
                "{spelling}"
            );
        }

        // find_related runs in the repository its file path names, with the
        // path made repository-relative for the index.
        let mut args = json!({ "file_path": "alpha/src/lib.rs", "line": 3 });
        let targets = search_targets("find_related", &ctx, &mut args).unwrap();
        assert_eq!(targets[0].prefix.as_deref(), Some("alpha"));
        assert_eq!(args["file_path"], "src/lib.rs");
        let mut args = json!({ "file_path": "src/lib.rs", "line": 3 });
        assert!(search_targets("find_related", &ctx, &mut args).is_err());

        // Nothing attached: say how to proceed instead of indexing the root.
        let empty = ToolCtx {
            worktree: root,
            repository_mounts: Some(Arc::new(std::sync::RwLock::new(Vec::new()))),
            ..Default::default()
        };
        let error = search_targets("search", &empty, &mut json!({ "query": "x" })).unwrap_err();
        assert!(error.contains("attach_repository"), "{error}");

        let prefixed = prefix_result_paths(
            r#"{"query":"x","results":[{"file_path":"src/lib.rs","start_line":1}]}"#,
            "alpha",
        );
        assert_eq!(prefixed["results"][0]["file_path"], "alpha/src/lib.rs");
        assert_eq!(
            prefix_result_paths("not json", "alpha")["output"],
            "not json"
        );
    }

    #[test]
    fn repo_resolution_defaults_and_rejects_escapes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub/dir")).unwrap();
        let wt = dir.path().display().to_string();
        let ctx = ToolCtx {
            worktree: dir.path().to_path_buf(),
            ..Default::default()
        };
        assert_eq!(resolve_repo(&ctx, &json!({})).unwrap(), wt);
        assert_eq!(resolve_repo(&ctx, &json!({"repo": "."})).unwrap(), wt);
        assert_eq!(
            resolve_repo(&ctx, &json!({"repo": "sub/dir"})).unwrap(),
            format!("{wt}/sub/dir")
        );
        assert!(
            resolve_repo(&ctx, &json!({"repo": "https://github.com/org/repo"}))
                .is_err_and(|e| e.contains("not supported"))
        );
        assert!(resolve_repo(&ctx, &json!({"repo": "/etc"})).is_err());
        assert!(resolve_repo(&ctx, &json!({"repo": "../up"})).is_err());
    }

    #[test]
    fn search_tools_advertise_per_call_content_selection() {
        let expected = json!(["code", "docs", "config", "all"]);
        let search = Search {
            cache: shared_cache(),
        };
        let related = FindRelated {
            cache: shared_cache(),
        };
        for parameters in [search.parameters(), related.parameters()] {
            assert_eq!(parameters["properties"]["content"]["enum"], expected);
            assert!(
                !parameters["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("content"))
            );
        }
    }
}
