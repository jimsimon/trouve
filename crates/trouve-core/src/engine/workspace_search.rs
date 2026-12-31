//! Workspace-wide search, cloning, and per-repository settings for the
//! workspace directory (ADR 0059).
//!
//! Every repository that is not excluded is indexed eagerly and searched on
//! every workspace query; there is no per-query budget. Indexes live in a
//! dedicated cache that never evicts, so the search never displaces the
//! indexes sessions are using for their own worktrees.

use super::*;
use trouve_protocol::{
    CloneRepositoryRequest, RemoteRepository, UpdateWorkspaceRepositoryRequest,
    WorkspaceRepository, WorkspaceSearchHit, WorkspaceSearchRepository, WorkspaceSearchResults,
};

/// Hits returned per repository unless the caller asks for more.
const DEFAULT_HITS_PER_REPOSITORY: usize = 3;
/// Repositories returned unless the caller asks for more. Every repository
/// is still searched; this only bounds the response.
const DEFAULT_REPOSITORY_LIMIT: usize = 8;
const DEFAULT_SNIPPET_LINES: usize = 6;
/// Repositories read from one GitHub account before a query is applied.
const REMOTE_REPOSITORY_LIMIT: u32 = 1000;

/// How long a GitHub listing or code search result is reused.
const GITHUB_DISCOVERY_TTL: Duration = Duration::from_secs(120);
/// GitHub allows ten code searches a minute per account. Staying under it
/// leaves room for the user's own use of the same account.
const GITHUB_CODE_SEARCHES_PER_MINUTE: usize = 8;
/// Files returned by one code search.
const GITHUB_CODE_SEARCH_HITS: u8 = 20;

/// A GitHub host and a hash of the credential used on it.
type GithubCredential = (String, u64);
/// The login and organizations a code search is scoped to.
type CodeSearchOwners = (String, Vec<String>);

/// What the engine remembers of its GitHub lookups, per host.
#[derive(Default)]
pub(super) struct GithubDiscovery {
    // Everything GitHub returned is keyed by host and credential: what one
    // account may see is not another's, also on the same host.
    listings: HashMap<GithubCredential, (Instant, Vec<RemoteRepository>)>,
    owners: HashMap<GithubCredential, (Instant, CodeSearchOwners)>,
    searches: HashMap<(String, u64, String), (Instant, Vec<crate::github::RemoteCodeHit>)>,
    recent_searches: HashMap<String, std::collections::VecDeque<Instant>>,
}

impl GithubDiscovery {
    /// Count one code search against `host`'s budget, or say how long until
    /// there is room for one.
    fn admit_search(&mut self, host: &str, now: Instant) -> Result<(), Duration> {
        let window = Duration::from_secs(60);
        let recent = self.recent_searches.entry(host.to_string()).or_default();
        while recent
            .front()
            .is_some_and(|sent| now.duration_since(*sent) >= window)
        {
            recent.pop_front();
        }
        if recent.len() >= GITHUB_CODE_SEARCHES_PER_MINUTE {
            let oldest = *recent.front().expect("a full window has an oldest entry");
            return Err(window.saturating_sub(now.duration_since(oldest)));
        }
        recent.push_back(now);
        Ok(())
    }
}

/// Group GitHub code hits by repository for a tool result, saying which
/// repositories are already cloned in the workspace directory. A cloned
/// repository the user excluded from workspace search is left out: the
/// setting keeps its code out of search results, whichever copy was searched.
fn group_code_hits(
    hits: &[crate::github::RemoteCodeHit],
    local: &[WorkspaceRepository],
) -> Vec<serde_json::Value> {
    // The same remote can be cloned under several names.
    let is_clone = |candidate: &WorkspaceRepository, hit: &crate::github::RemoteCodeHit| {
        candidate.remote.as_ref().is_some_and(|remote| {
            remote.host.eq_ignore_ascii_case(&hit.host)
                && format!("{}/{}", remote.owner, remote.name).eq_ignore_ascii_case(&hit.repository)
        })
    };
    let mut repositories: Vec<serde_json::Value> = Vec::new();
    for hit in hits {
        let mut clones = local.iter().filter(|candidate| is_clone(candidate, hit));
        let clone = clones.clone().next();
        if clones.any(|candidate| candidate.search_excluded) {
            continue;
        }
        let matched = serde_json::json!({ "path": hit.path, "lines": hit.fragments });
        if let Some(entry) = repositories.iter_mut().find(|entry| {
            entry["repository"] == hit.repository.as_str() && entry["host"] == hit.host.as_str()
        }) {
            if let Some(matches) = entry["matches"].as_array_mut() {
                matches.push(matched);
            }
            continue;
        }
        repositories.push(serde_json::json!({
            "repository": hit.repository,
            "host": hit.host,
            "private": hit.private,
            "cloned_as": clone.map(|candidate| candidate.name.clone()),
            // A full URL: `owner/name` alone means github.com.
            "clone_url": format!("https://{}/{}.git", hit.host, hit.repository),
            "matches": [matched],
        }));
    }
    repositories
}

fn index_status(
    status: trouve_search::mcp::LoadedIndexStatus,
) -> trouve_protocol::RepositoryIndexStatus {
    trouve_protocol::RepositoryIndexStatus {
        indexed_files: status.indexed_files as u64,
        chunks: status.total_chunks as u64,
        memory_bytes: status.heap_bytes as u64,
        refresh_ms: status.refresh.as_millis() as u64,
    }
}

/// A repository's index status, or `None` while the index is not loaded or
/// is being built: a listing never waits for a build.
pub(super) fn repository_index_status(
    cache: &trouve_search::mcp::IndexCache,
    repository: &str,
) -> Option<trouve_protocol::RepositoryIndexStatus> {
    cache.loaded_status_if_idle(repository).map(index_status)
}

/// A stand-in for a GitHub credential in cache keys: results fetched with
/// one account must never be served to another on the same host. The token
/// itself is not kept.
fn credential_key(token: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    token.hash(&mut hasher);
    hasher.finish()
}

/// What one workspace search asks for.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceSearchRequest {
    pub query: String,
    /// Restrict the search to these repositories. Empty searches all.
    pub repositories: Vec<String>,
    pub hits_per_repository: Option<usize>,
    pub repository_limit: Option<usize>,
    pub max_snippet_lines: Option<usize>,
}

impl Engine {
    /// Search the user's checkouts of every repository in the workspace
    /// directory and return bounded snippets grouped by repository, most
    /// relevant repository first. Excluded repositories are never read.
    pub async fn search_workspace(
        &self,
        workspace_id: &str,
        request: WorkspaceSearchRequest,
    ) -> Result<WorkspaceSearchResults, EngineError> {
        let workspace = self.directory_workspace(workspace_id)?;
        let query = request.query.trim().to_string();
        if query.is_empty() {
            return Err(EngineError::BadRequest("search query is empty".into()));
        }
        let directory = PathBuf::from(&workspace.path);
        let names = {
            let directory = directory.clone();
            tokio::task::spawn_blocking(move || crate::workspace::repository_names(&directory))
                .await
                .map_err(|error| EngineError::Internal(anyhow!(error)))?
                .map_err(|error| EngineError::Internal(anyhow!(error)))?
        };
        if let Some(unknown) = request
            .repositories
            .iter()
            .find(|name| !names.contains(name))
        {
            return Err(EngineError::NotFound(format!(
                "repository {unknown} in workspace directory {}",
                workspace.path
            )));
        }
        let excluded_names = self.store.search_excluded_repositories(&workspace.id)?;
        let requested =
            |name: &String| request.repositories.is_empty() || request.repositories.contains(name);
        let (searched, excluded): (Vec<String>, Vec<String>) = names
            .into_iter()
            .filter(requested)
            .partition(|name| !excluded_names.contains(name));

        let hits = request
            .hits_per_repository
            .unwrap_or(DEFAULT_HITS_PER_REPOSITORY)
            .clamp(1, 20);
        let snippet_lines = request.max_snippet_lines.unwrap_or(DEFAULT_SNIPPET_LINES);
        // Repositories are searched concurrently, a bounded number at a
        // time: the cache locks per repository, so a warm query costs about
        // as much as its slowest one, and a cold one builds a few indexes at
        // once instead of all of them.
        let runs = searched.iter().map(|name| {
            let permits = self.workspace_search_permits.clone();
            let cache = self.workspace_index_cache.clone();
            let repository = directory.join(name);
            let name = name.clone();
            let failed_name = name.clone();
            let query = query.clone();
            async move {
                let permit = permits.acquire_owned().await;
                tokio::task::spawn_blocking(move || {
                    // Held by the job, not by the request: a caller that
                    // goes away does not free a slot its search still uses.
                    let _permit = permit;
                    let output = trouve_search::mcp::call_tool(
                        &cache,
                        "search",
                        &serde_json::json!({
                            "query": query,
                            "repo": repository.to_string_lossy(),
                            "top_k": hits,
                            "max_snippet_lines": snippet_lines,
                            "include_relevance": true,
                        }),
                    );
                    workspace_search_repository(
                        &name,
                        git::current_branch_name(&repository),
                        output,
                    )
                })
                .await
                .unwrap_or_else(|error| WorkspaceSearchRepository {
                    repository: failed_name,
                    relevance: None,
                    branch: None,
                    hits: Vec::new(),
                    error: Some(format!("search worker failed: {error}")),
                })
            }
        });
        let (mut failed, mut repositories): (Vec<_>, Vec<_>) = futures::future::join_all(runs)
            .await
            .into_iter()
            .filter(|repository| !repository.hits.is_empty() || repository.error.is_some())
            .partition(|repository| repository.error.is_some());
        repositories.sort_by(|a, b| {
            b.relevance
                .partial_cmp(&a.relevance)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.repository.cmp(&b.repository))
        });
        repositories.truncate(
            request
                .repository_limit
                .unwrap_or(DEFAULT_REPOSITORY_LIMIT)
                .max(1),
        );
        // The limit bounds hits, not failures: a repository that could not
        // be searched is always reported, or the result would read as a
        // complete search.
        failed.sort_by(|a, b| a.repository.cmp(&b.repository));
        repositories.append(&mut failed);
        Ok(WorkspaceSearchResults {
            query,
            repositories,
            searched,
            excluded,
        })
    }

    /// Build and load the index of every repository that is not excluded, in
    /// the background, so the first workspace search does not pay for it.
    /// Repositories are built one at a time. A request that arrives while a
    /// pass runs is dropped: the pass covers the same directory, or moves on
    /// to the directory that was opened meanwhile.
    pub(super) fn warm_workspace_indexes(&self, workspace: &Workspace) {
        if !self.index_hooks {
            return;
        }
        let excluded = match self.store.search_excluded_repositories(&workspace.id) {
            Ok(excluded) => excluded,
            Err(error) => {
                tracing::debug!(%error, "skipping workspace index warm");
                return;
            }
        };
        if self
            .workspace_index_warming
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let warming = self.workspace_index_warming.clone();
        let cache = self.workspace_index_cache.clone();
        let store = self.store.clone();
        let mut current = (
            workspace.id.clone(),
            PathBuf::from(&workspace.path),
            excluded,
        );
        let spawned = std::thread::Builder::new()
            .name("trouve-workspace-index".into())
            .spawn(move || {
                loop {
                    let (workspace_id, directory, excluded) = &current;
                    Self::warm_directory_indexes(&store, &cache, workspace_id, directory, excluded);
                    // The request of a directory opened during the pass was
                    // dropped, so the pass takes that directory over.
                    match store.open_directory_workspace() {
                        Ok(Some(open)) if open.id != *workspace_id => {
                            let excluded = store
                                .search_excluded_repositories(&open.id)
                                .unwrap_or_default();
                            current = (open.id, PathBuf::from(open.path), excluded);
                        }
                        _ => break,
                    }
                }
                warming.store(false, std::sync::atomic::Ordering::Release);
            });
        if spawned.is_err() {
            self.workspace_index_warming
                .store(false, std::sync::atomic::Ordering::Release);
        }
    }

    /// One warm pass over `directory`. It stops when the directory is no longer
    /// the open one, and keeps no index built for a closed directory or an
    /// excluded repository.
    fn warm_directory_indexes(
        store: &Store,
        cache: &trouve_search::mcp::IndexCache,
        workspace_id: &str,
        directory: &Path,
        excluded: &std::collections::HashSet<String>,
    ) {
        let started = Instant::now();
        let names = crate::workspace::repository_names(directory).unwrap_or_default();
        let mut built = 0;
        // The setting can change while the pass runs, so it is read again for
        // each repository, before and after its build: an index built for a
        // repository excluded meanwhile is dropped.
        let excluded_now = |name: &String| {
            store
                .search_excluded_repositories(workspace_id)
                .map_or_else(
                    |_| excluded.contains(name),
                    |current| current.contains(name),
                )
        };
        let still_open = || {
            store.open_directory_workspace().map_or(true, |open| {
                open.is_some_and(|open| open.id == workspace_id)
            })
        };
        for name in &names {
            if !still_open() {
                break;
            }
            if excluded_now(name) {
                continue;
            }
            let repository = directory.join(name);
            match trouve_search::mcp::call_tool(
                cache,
                "search",
                &serde_json::json!({
                    "query": "index",
                    "repo": repository.to_string_lossy(),
                    "top_k": 1,
                    "max_snippet_lines": 0,
                }),
            ) {
                Ok(_) if excluded_now(name) => {
                    cache.remove(&repository.to_string_lossy());
                }
                // The directory was closed while this ran; closing cleared the
                // cache, so what was just built goes too.
                Ok(_) if !still_open() => {
                    cache.remove(&repository.to_string_lossy());
                    break;
                }
                Ok(_) => built += 1,
                // Not fatal: an empty repository or a missing embedding model
                // surfaces on the first real search.
                Err(error) => tracing::debug!(
                    "workspace index warm skipped for {}: {error}",
                    repository.display()
                ),
            }
        }
        tracing::info!(
            "warmed {built} workspace repository indexes in {:.1?}",
            started.elapsed()
        );
    }

    /// Clone a repository into the workspace directory. The caller is the
    /// user acting through a client; agents use the approval-gated
    /// `clone_repository` tool instead.
    pub async fn clone_workspace_repository(
        &self,
        workspace_id: &str,
        request: CloneRepositoryRequest,
    ) -> Result<WorkspaceRepository, EngineError> {
        let workspace = self.directory_workspace(workspace_id)?;
        let cancel = tokio_util::sync::CancellationToken::new();
        let _cancel_guard = cancel.clone().drop_guard();
        let name = self
            .executor
            .clone_workspace_repository(&crate::tools::WorkspaceRepositoryClone {
                workspace_dir: PathBuf::from(&workspace.path),
                url: request.url,
                name: request.name,
                github_tokens: self.github_account_tokens(),
                cancel,
            })
            .await
            .map_err(EngineError::BadRequest)?;
        // Announce the new repository and index it.
        self.workspace_repositories(&workspace.id, None).await?;
        self.described_workspace_repository(&workspace, &name)
    }

    /// What the workspace search cache holds for one repository checkout,
    /// without waiting: nothing is reported while its index is being built.
    /// The repository listing waits instead, off the async workers.
    pub(super) fn workspace_index_status(
        &self,
        repository: &str,
    ) -> Option<trouve_protocol::RepositoryIndexStatus> {
        self.workspace_index_cache
            .loaded_status_if_idle(repository)
            .map(index_status)
    }

    /// `(host, token)` of every signed-in GitHub account.
    pub(super) fn github_account_tokens(&self) -> Vec<(String, String)> {
        self.github_hosts()
            .into_iter()
            .filter_map(|(host, _)| self.github_token(&host).map(|token| (host, token)))
            .collect()
    }

    /// Change one repository's workspace settings.
    pub fn update_workspace_repository(
        &self,
        workspace_id: &str,
        name: &str,
        request: &UpdateWorkspaceRepositoryRequest,
    ) -> Result<WorkspaceRepository, EngineError> {
        let workspace = self.directory_workspace(workspace_id)?;
        self.described_workspace_repository(&workspace, name)?;
        if let Some(excluded) = request.search_excluded {
            self.store
                .set_repository_search_excluded(&workspace.id, name, excluded)?;
            self.store.append_event(
                Scope::Server,
                Event::WorkspaceRepositoriesChanged {
                    workspace_id: workspace.id.clone(),
                },
            )?;
            if excluded {
                // An excluded repository is never searched, so its index is
                // not kept in memory either.
                self.workspace_index_cache
                    .remove(&Path::new(&workspace.path).join(name).to_string_lossy());
            } else {
                self.warm_workspace_indexes(&workspace);
            }
        }
        self.described_workspace_repository(&workspace, name)
    }

    fn described_workspace_repository(
        &self,
        workspace: &Workspace,
        name: &str,
    ) -> Result<WorkspaceRepository, EngineError> {
        let mut repository =
            crate::workspace::describe_repository(Path::new(&workspace.path), name).ok_or_else(
                || {
                    EngineError::NotFound(format!(
                        "repository {name} in workspace directory {}",
                        workspace.path
                    ))
                },
            )?;
        repository.search_excluded = self
            .store
            .search_excluded_repositories(&workspace.id)?
            .contains(name);
        repository.index = self.workspace_index_status(&repository.path);
        Ok(repository)
    }

    /// Repositories the signed-in GitHub accounts can reach, most recently
    /// pushed first, each marked with its local clone when one exists in the
    /// workspace directory. `query` narrows by owner/name and description.
    pub async fn remote_repositories(
        &self,
        workspace_id: &str,
        query: Option<&str>,
    ) -> Result<Vec<RemoteRepository>, EngineError> {
        let local = self.workspace_repositories(workspace_id, None).await?;
        let accounts = self.github_account_tokens();
        if accounts.is_empty() {
            return Err(EngineError::BadRequest(
                "no GitHub account is signed in; sign in under Settings → Integrations".into(),
            ));
        }
        let terms = query
            .unwrap_or_default()
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let mut repositories = Vec::new();
        let mut failures = Vec::new();
        for (host, token) in accounts {
            // A full listing is several requests, and discovery asks for
            // it often; a recent one is reused.
            let listing_key = (host.clone(), credential_key(&token));
            let cached = self
                .github_discovery
                .lock()
                .unwrap()
                .listings
                .get(&listing_key)
                .filter(|(listed, _)| listed.elapsed() < GITHUB_DISCOVERY_TTL)
                .map(|(_, repositories)| repositories.clone());
            let listed = match cached {
                Some(listed) => Ok(listed),
                None => async {
                    crate::github::GitHubAccount::new(&token, &host)?
                        .repositories(REMOTE_REPOSITORY_LIMIT)
                        .await
                }
                .await
                .inspect(|listed| {
                    self.github_discovery
                        .lock()
                        .unwrap()
                        .listings
                        .insert(listing_key.clone(), (Instant::now(), listed.clone()));
                }),
            };
            match listed {
                Ok(listed) => repositories.extend(listed),
                Err(error) => failures.push(format!("{host}: {error:#}")),
            }
        }
        if repositories.is_empty()
            && let Some(failure) = failures.first()
        {
            return Err(EngineError::Internal(anyhow!(
                "listing GitHub repositories failed: {failure}"
            )));
        }
        let prefer_ssh = {
            let directory = PathBuf::from(&self.directory_workspace(workspace_id)?.path);
            tokio::task::spawn_blocking(move || crate::workspace::prefers_ssh(&directory))
                .await
                .unwrap_or(false)
        };
        for repository in &mut repositories {
            repository.preferred_url = if prefer_ssh {
                repository.ssh_url.clone()
            } else {
                repository.clone_url.clone()
            };
            repository.local_name = local
                .repositories
                .iter()
                .find(|candidate| {
                    candidate.remote.as_ref().is_some_and(|remote| {
                        remote.host.eq_ignore_ascii_case(&repository.host)
                            && format!("{}/{}", remote.owner, remote.name)
                                .eq_ignore_ascii_case(&repository.name_with_owner)
                    })
                })
                .map(|candidate| candidate.name.clone());
        }
        repositories.retain(|repository| {
            let haystack = format!(
                "{} {}",
                repository.name_with_owner,
                repository.description.as_deref().unwrap_or_default()
            )
            .to_lowercase();
            terms.iter().all(|term| haystack.contains(term))
        });
        Ok(repositories)
    }
}

impl Engine {
    /// Whether a GitHub account is signed in to look beyond the workspace
    /// directory with.
    pub(super) fn github_discovery_available(&self) -> bool {
        !self.github_account_tokens().is_empty()
    }

    /// Search the code of repositories on GitHub by keyword: everything the
    /// signed-in accounts own and every organization they belong to. This
    /// is how a repository that is not cloned can be found by what is in
    /// it. Results are grouped by repository and say whether the
    /// repository is already in the workspace directory.
    ///
    /// GitHub's search is exact-word, on default branches only, and rate
    /// limited; the result says so rather than reading as complete.
    pub(super) async fn search_github_code(
        &self,
        workspace_id: &str,
        keywords: &str,
    ) -> serde_json::Value {
        let accounts = self.github_account_tokens();
        if accounts.is_empty() {
            return serde_json::json!({
                "error": "no GitHub account is signed in; sign in under Settings → Integrations",
            });
        }
        // Which repositories are cloned here, and which of those are
        // excluded from search. Without that, nothing GitHub returns can be
        // checked against the exclusions, so nothing is asked.
        let local = match self.workspace_repositories(workspace_id, None).await {
            Ok(listed) => listed.repositories,
            Err(error) => {
                return serde_json::json!({
                    "error": format!("could not read the workspace directory: {error}"),
                });
            }
        };
        let mut hits = Vec::new();
        let mut errors = Vec::new();
        for (host, token) in accounts {
            match self.search_github_host(&host, &token, keywords).await {
                Ok(found) => hits.extend(found),
                Err(error) => errors.push(format!("{host}: {error}")),
            }
        }
        let mut repositories = group_code_hits(&hits, &local);
        // Repositories that still have to be cloned come first.
        repositories.sort_by_key(|entry| !entry["cloned_as"].is_null());
        let nothing_found = repositories.is_empty();
        let mut result = serde_json::json!({
            "keywords": keywords,
            "repositories": repositories,
            "note": "Exact-word matches from GitHub, on each repository's default branch. \
                     A repository with `cloned_as` is already in the workspace directory under \
                     that name; clone any other with clone_repository (its `clone_url`) to \
                     read or change it. GitHub's code search does not index every repository, so \
                     finding nothing here does not rule one out.",
        });
        if !errors.is_empty() {
            result["errors"] = errors.into();
        }
        // GitHub's index is partial. When it has nothing, the repositories
        // that are not cloned are named, so one can still be picked by what
        // it is called.
        if nothing_found {
            let (names, more) = self.not_cloned_repositories(workspace_id).await;
            if !names.is_empty() {
                result["not_cloned"] = names.into();
                if more > 0 {
                    result["not_cloned_more"] = more.into();
                }
            }
        }
        result
    }

    /// The most recently pushed repositories on GitHub that are not in the
    /// workspace directory, each with the URL to clone it from (a bare
    /// `owner/name` would mean github.com), and how many more there are.
    async fn not_cloned_repositories(&self, workspace_id: &str) -> (Vec<serde_json::Value>, usize) {
        const LISTED: usize = 40;
        let repositories = self
            .remote_repositories(workspace_id, None)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|repository| repository.local_name.is_none())
            .map(|repository| {
                serde_json::json!({
                    "name": repository.name_with_owner,
                    "clone_url": repository.preferred_url,
                })
            })
            .collect::<Vec<_>>();
        let more = repositories.len().saturating_sub(LISTED);
        (repositories.into_iter().take(LISTED).collect(), more)
    }

    async fn search_github_host(
        &self,
        host: &str,
        token: &str,
        keywords: &str,
    ) -> Result<Vec<crate::github::RemoteCodeHit>, String> {
        let account =
            crate::github::GitHubAccount::new(token, host).map_err(|error| format!("{error:#}"))?;
        let credential = credential_key(token);
        let cached_owners = self
            .github_discovery
            .lock()
            .unwrap()
            .owners
            .get(&(host.to_string(), credential))
            .filter(|(read, _)| read.elapsed() < GITHUB_DISCOVERY_TTL)
            .map(|(_, owners)| owners.clone());
        let (login, organizations) = match cached_owners {
            Some(owners) => owners,
            None => {
                let owners = account
                    .code_search_owners()
                    .await
                    .map_err(|error| format!("{error:#}"))?;
                self.github_discovery.lock().unwrap().owners.insert(
                    (host.to_string(), credential),
                    (Instant::now(), owners.clone()),
                );
                owners
            }
        };
        let Some(query) = crate::github::code_search_query(keywords, &login, &organizations) else {
            return Err("no searchable keyword was given".into());
        };
        let key = (host.to_string(), credential, query.clone());
        {
            let mut discovery = self.github_discovery.lock().unwrap();
            if let Some((_, hits)) = discovery
                .searches
                .get(&key)
                .filter(|(searched, _)| searched.elapsed() < GITHUB_DISCOVERY_TTL)
            {
                return Ok(hits.clone());
            }
            if let Err(wait) = discovery.admit_search(host, Instant::now()) {
                return Err(format!(
                    "GitHub allows ten code searches a minute; try again in {}s",
                    wait.as_secs().max(1)
                ));
            }
        }
        let hits = account
            .search_code(&query, GITHUB_CODE_SEARCH_HITS)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let mut discovery = self.github_discovery.lock().unwrap();
        discovery
            .searches
            .retain(|_, (searched, _)| searched.elapsed() < GITHUB_DISCOVERY_TTL);
        discovery
            .searches
            .insert(key, (Instant::now(), hits.clone()));
        Ok(hits)
    }
}

/// Turn one repository's raw search output into its protocol form, with
/// paths prefixed by the repository name.
fn workspace_search_repository(
    name: &str,
    branch: Option<String>,
    output: Result<String, String>,
) -> WorkspaceSearchRepository {
    let mut repository = WorkspaceSearchRepository {
        repository: name.to_string(),
        relevance: None,
        branch,
        hits: Vec::new(),
        error: None,
    };
    let text = match output {
        Ok(text) => text,
        Err(error) => {
            repository.error = Some(error);
            return repository;
        }
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else {
        return repository;
    };
    repository.relevance = parsed.get("relevance").and_then(serde_json::Value::as_f64);
    for result in parsed
        .get("results")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(path) = result.get("file_path").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let line = |key: &str| {
            result
                .get(key)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default() as u32
        };
        repository.hits.push(WorkspaceSearchHit {
            file_path: format!("{name}/{path}"),
            start_line: line("start_line"),
            end_line: line("end_line"),
            score: result
                .get("score")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or_default(),
            content: result
                .get("content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
        });
    }
    repository
}

/// Spec for the engine-served `search_workspace` tool.
pub fn search_workspace_spec() -> ToolSpec {
    ToolSpec {
        name: "search_workspace".into(),
        description: "Semantic code search across every repository in the workspace directory, \
                      attached or not. Use it to find which repository contains something \
                      before attaching it. Returns short snippets grouped by repository, most \
                      relevant repository first; paths start with the repository name. It reads \
                      the user's current checkout of each repository, which can differ from \
                      what you get after attaching: attach the repository and search again \
                      before relying on a result. Repositories on GitHub that are not cloned \
                      are not covered unless you pass `keywords`: when what you are looking \
                      for could be in one of the user's other repositories, pass them."
            .into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Natural language or code query."
                },
                "keywords": {
                    "type": "string",
                    "description": "One or two exact words that would appear in the code or a file path, such as a product, package, or file name. Also searches the user's GitHub repositories that are not cloned for files containing all of them; results come back under `github`."
                },
                "repositories": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Only search these repositories. Default: every repository."
                },
                "top_k": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 20,
                    "default": 3,
                    "description": "Results per repository."
                },
                "max_repositories": {
                    "type": "integer",
                    "minimum": 1,
                    "default": 8,
                    "description": "How many of the most relevant repositories to return. Every repository is searched regardless."
                }
            },
            "required": ["query"]
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_code_hits_respect_search_exclusion_and_name_their_clone() {
        let hit = |repository: &str, path: &str| crate::github::RemoteCodeHit {
            host: "github.example.com".into(),
            repository: repository.into(),
            private: true,
            path: path.into(),
            url: String::new(),
            fragments: vec!["matched line".into()],
        };
        let local = |name: &str, remote: &str, search_excluded: bool| WorkspaceRepository {
            name: name.into(),
            path: format!("/git/{name}"),
            origin_url: None,
            remote: Some(trouve_protocol::RepositoryRemote {
                host: "github.example.com".into(),
                owner: "acme".into(),
                name: remote.into(),
            }),
            default_branch: None,
            current_branch: None,
            description: None,
            search_excluded,
            index: None,
        };
        let grouped = group_code_hits(
            &[
                hit("acme/modpacks", "packs/a.toml"),
                hit("acme/secret", "keys.txt"),
                hit("acme/modpacks", "packs/b.toml"),
                hit("Acme/Site", "index.html"),
            ],
            &[
                local("site", "site", false),
                local("secret", "secret", true),
            ],
        );
        // The excluded repository's code is not returned from GitHub either.
        assert_eq!(
            grouped
                .iter()
                .map(|entry| entry["repository"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["acme/modpacks", "Acme/Site"]
        );
        assert_eq!(grouped[0]["matches"].as_array().unwrap().len(), 2);
        assert!(grouped[0]["cloned_as"].is_null());
        // A host other than github.com needs the whole URL to be cloned.
        assert_eq!(
            grouped[0]["clone_url"],
            "https://github.example.com/acme/modpacks.git"
        );
        assert_eq!(grouped[1]["cloned_as"], "site");
        // One remote cloned under two names: excluding either copy keeps
        // its code out, whichever is listed first.
        let hits = [hit("acme/site", "index.html")];
        for (first, second) in [(false, true), (true, false)] {
            let clones = [local("a", "site", first), local("z", "site", second)];
            assert!(group_code_hits(&hits, &clones).is_empty());
        }
        let clones = [local("a", "site", false), local("z", "site", false)];
        assert_eq!(group_code_hits(&hits, &clones)[0]["cloned_as"], "a");
        // Two accounts on one host never share cached results.
        assert_ne!(credential_key("token-a"), credential_key("token-b"));
    }

    #[test]
    fn github_code_searches_stay_under_the_accounts_limit() {
        let mut discovery = GithubDiscovery::default();
        let start = Instant::now();
        for sent in 0..GITHUB_CODE_SEARCHES_PER_MINUTE {
            assert!(
                discovery
                    .admit_search("github.com", start + Duration::from_secs(sent as u64))
                    .is_ok()
            );
        }
        // The window is full: the next one is refused and told how long
        // until the oldest search leaves it.
        let wait = discovery
            .admit_search("github.com", start + Duration::from_secs(20))
            .unwrap_err();
        assert_eq!(wait, Duration::from_secs(40));
        // Another host has its own account and its own limit.
        assert!(
            discovery
                .admit_search("github.example.com", start + Duration::from_secs(20))
                .is_ok()
        );
        assert!(
            discovery
                .admit_search("github.com", start + Duration::from_secs(61))
                .is_ok()
        );
    }

    #[tokio::test]
    async fn without_a_github_account_discovery_stays_local() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("git");
        std::fs::create_dir_all(directory.join("alpha").join(".git")).unwrap();
        let mut engine = Engine::new(
            Store::open_in_memory().unwrap(),
            temp.path().join("data"),
            &Config {
                local_enabled: Some(false),
                ..Default::default()
            },
        )
        .with_config_dir(None);
        // No sign-in of this machine's may leak into the test.
        engine.secrets = Arc::new(trouve_providers::secrets::FileStore::new(
            temp.path().join("secrets.json"),
        ));
        let engine = Arc::new(engine);
        let workspace = engine
            .register_workspace_directory(directory.to_str().unwrap(), None)
            .unwrap();
        let session = engine
            .create_session(CreateSessionRequest {
                repositories: Vec::new(),
                workspace_id: workspace.id.clone(),
                idempotency_key: None,
                title: None,
                base_ref: None,
                checkout_ref: None,
                fetch_latest: false,
            })
            .await
            .unwrap();

        assert!(!engine.github_discovery_available());
        // A query that matches nothing here has nowhere else to look, and
        // the listing says nothing about GitHub.
        let listed = engine
            .handle_repository_tool(
                &session,
                "list_repositories",
                &serde_json::json!({ "query": "cobblemon" }),
            )
            .await
            .unwrap();
        assert_eq!(listed, serde_json::json!({ "repositories": [] }));
        // Asked outright, the search says why it cannot run.
        let searched = engine.search_github_code(&workspace.id, "cobblemon").await;
        assert!(
            searched["error"]
                .as_str()
                .is_some_and(|error| error.contains("no GitHub account is signed in")),
            "{searched}"
        );
    }

    #[test]
    fn search_output_is_prefixed_with_its_repository() {
        let parsed = workspace_search_repository(
            "site.io",
            Some("main".into()),
            Ok(serde_json::json!({
                "query": "font",
                "relevance": 0.62,
                "results": [
                    { "file_path": "src/theme.css", "start_line": 3, "end_line": 9,
                      "score": 0.03, "content": "font-family: serif;" }
                ]
            })
            .to_string()),
        );
        assert_eq!(parsed.relevance, Some(0.62));
        assert_eq!(parsed.branch.as_deref(), Some("main"));
        assert_eq!(parsed.hits[0].file_path, "site.io/src/theme.css");
        assert_eq!((parsed.hits[0].start_line, parsed.hits[0].end_line), (3, 9));

        let failed = workspace_search_repository("site.io", None, Err("no model".into()));
        assert_eq!(failed.error.as_deref(), Some("no model"));
        assert!(failed.hits.is_empty());
        // Plain-text output (no results) is not a failure.
        let empty = workspace_search_repository("site.io", None, Ok("No results found.".into()));
        assert!(empty.hits.is_empty() && empty.error.is_none());
    }
}
