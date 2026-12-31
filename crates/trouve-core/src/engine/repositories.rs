//! Multi-repository sessions (ADR 0059): sessions in the workspace directory
//! own a plain session root and attach one git worktree per repository on
//! demand.

use super::*;
use crate::store::SessionMount;
use trouve_protocol::{AttachRepositoryRequest, SessionRepository};

/// Protocol view of one stored mount.
pub(super) fn session_repository(mount: &SessionMount) -> SessionRepository {
    SessionRepository {
        name: mount.mount_path.clone(),
        repository_path: mount.repository_path.clone(),
        worktree_path: mount.worktree_path.clone(),
        branch: mount.branch.clone(),
        base_ref: mount.base_ref.clone(),
    }
}

impl Engine {
    /// The gate a session's turn-start refresh holds while it moves
    /// worktrees.
    pub(super) fn repository_refresh_gate(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self.repository_refresh_gates.lock().unwrap();
        gates.retain(|_, gate| Arc::strong_count(gate) > 1);
        gates
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Serialize git operations that touch one repository's shared state
    /// (fetch, `worktree add`, branch creation) across every session, so
    /// concurrent chats attaching the same repository do not race.
    pub(super) fn repository_git_lock(&self, repository: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let key = repository
            .canonicalize()
            .unwrap_or_else(|_| repository.to_path_buf());
        let mut locks = self.repository_git_locks.lock().unwrap();
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        locks
            .entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Whether a session keeps its repositories below the session root
    /// instead of being one repository worktree itself.
    pub(super) fn session_is_multi_repository(
        &self,
        session: &Session,
    ) -> Result<bool, EngineError> {
        Ok(self.store.workspace_kind(&session.workspace_id)? == Some(WorkspaceKind::Directory))
    }

    /// The mount a repository-scoped operation applies to. `None` selects the
    /// session's only repository; a session with several requires a name.
    pub(crate) fn session_mount(
        &self,
        session: &Session,
        repository: Option<&str>,
    ) -> Result<SessionMount, EngineError> {
        let mut mounts = self.store.session_mounts(&session.id)?;
        match repository.filter(|name| !name.is_empty()) {
            Some(name) => mounts
                .into_iter()
                .find(|mount| mount.mount_path == name)
                .ok_or_else(|| {
                    EngineError::NotFound(format!(
                        "repository {name} is not attached to session {}",
                        session.id
                    ))
                }),
            None if mounts.len() == 1 => Ok(mounts.remove(0)),
            None if mounts.is_empty() => Err(EngineError::BadRequest(format!(
                "session {} has no repository attached",
                session.id
            ))),
            None => Err(EngineError::BadRequest(format!(
                "session {} has several repositories attached ({}); name one",
                session.id,
                mounts
                    .iter()
                    .map(|mount| mount.mount_path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    /// The commit every attached repository is at in the session's selected
    /// checkpoint. One the checkpoint does not mention, because it was
    /// attached after the point an undo returned to, is at its attach
    /// baseline, where a restore leaves it. Attach, detach, and
    /// `spawn_session` all start from this map, so none of them drops an
    /// attached repository from history.
    pub(super) fn attached_mount_commits(&self, session_id: &str) -> Result<Vec<(String, String)>> {
        let recorded = self
            .store
            .current_checkpoint_commits(session_id)?
            .into_iter()
            .collect::<HashMap<_, _>>();
        let mut commits = Vec::new();
        for mount in self.store.session_mounts(session_id)? {
            let commit = match recorded.get(&mount.mount_path) {
                Some(commit) => Some(commit.clone()),
                None => self
                    .store
                    .mount_baseline_commit(session_id, &mount.mount_path)?,
            };
            if let Some(commit) = commit {
                commits.push((mount.mount_path, commit));
            }
        }
        Ok(commits)
    }

    /// Repository worktrees a session owns.
    pub fn session_repositories(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionRepository>, EngineError> {
        self.get_session(session_id)?;
        Ok(self
            .store
            .session_mounts(session_id)?
            .iter()
            .map(session_repository)
            .collect())
    }

    /// Create a session in the workspace directory: a plain session root
    /// with no repository attached yet.
    pub(super) async fn create_directory_session(
        &self,
        workspace: Workspace,
        req: CreateSessionRequest,
        idempotency: Option<(String, String)>,
    ) -> Result<Session, EngineError> {
        if req.checkout_ref.is_some() {
            return Err(EngineError::BadRequest(
                "checkout_ref applies to one repository; attach the repository instead".into(),
            ));
        }
        // A base ref belongs to one repository. With exactly one repository
        // pre-attached it is that repository's base (for example a chat
        // opened on a pull request's branch); otherwise it has no meaning.
        if req.base_ref.is_some() && req.repositories.len() != 1 {
            return Err(EngineError::BadRequest(
                "base_ref applies to one repository; pre-attach exactly one in `repositories`"
                    .into(),
            ));
        }
        for name in &req.repositories {
            if crate::workspace::repository_path(Path::new(&workspace.path), name).is_none() {
                return Err(EngineError::NotFound(format!(
                    "repository {name} in workspace directory {}",
                    workspace.path
                )));
            }
        }
        let title = req.title.clone().unwrap_or_else(|| "New Session".into());
        let session_id = new_id("se");
        let checkpoint_id = new_id("cp");
        let branch = session_branch_name(&title, &session_id, false);
        let root = git::worktree_dir(&self.data_dir, &session_id);
        self.executor
            .create_session_root(&root)
            .await
            .map_err(|error| EngineError::Internal(anyhow!(error)))?;

        let session = Session {
            id: session_id.clone(),
            workspace_id: workspace.id.clone(),
            title,
            branch: branch.clone(),
            worktree_path: root.to_string_lossy().to_string(),
            base_ref: String::new(),
            repositories: Vec::new(),
            archived: false,
            active: false,
            created_at: chrono::Utc::now(),
        };
        // Checkpoint 0 of a multi-repository session captures no mount: it is
        // the state every later attachment is restored past.
        let checkpoint = CheckpointRow {
            id: checkpoint_id.clone(),
            session_id: session_id.clone(),
            thread_id: None,
            turn: 0,
            seq: 0,
            commit_hash: String::new(),
            commits: Vec::new(),
        };
        let inserted = self.store.insert_session_with_lifecycle(
            &session,
            &checkpoint,
            idempotency
                .as_ref()
                .map(|(key, fingerprint)| (key.as_str(), fingerprint.as_str())),
            None,
            vec![
                (
                    Scope::Server,
                    Event::SessionCreated {
                        session_id: session_id.clone(),
                        workspace_id: workspace.id.clone(),
                    },
                ),
                (
                    Scope::Session(session_id.clone()),
                    Event::WorktreeCreated {
                        path: session.worktree_path.clone(),
                        branch,
                    },
                ),
            ],
        );
        if let Err(error) = inserted {
            if let Err(cleanup) = self.executor.remove_session_root(&root).await {
                tracing::error!(
                    session_id,
                    %cleanup,
                    "failed to remove session root after session creation error"
                );
            }
            return Err(error.into());
        }

        self.attach_requested_repositories(&session_id, &req)
            .await?;
        self.get_session(&session_id)
    }

    /// Attach the repositories a create request asked for. Also run when
    /// the request is replayed under its idempotency key, so a creation
    /// that failed part-way is completed instead of being reported as done.
    /// A repository the chat has detached since is left detached.
    pub(super) async fn attach_requested_repositories(
        &self,
        session_id: &str,
        req: &CreateSessionRequest,
    ) -> Result<(), EngineError> {
        let detached = self
            .store
            .detached_session_mounts(session_id)?
            .into_iter()
            .map(|mount| mount.mount_path)
            .collect::<HashSet<_>>();
        for name in req
            .repositories
            .iter()
            .filter(|name| !detached.contains(*name))
        {
            self.attach_session_repository(
                session_id,
                AttachRepositoryRequest {
                    name: name.clone(),
                    base_ref: req.base_ref.clone(),
                    fetch_latest: req.fetch_latest,
                },
            )
            .await
            .map_err(|error| {
                EngineError::BadRequest(format!(
                    "session {session_id} was created, but attaching {name} failed: {error}"
                ))
            })?;
        }
        Ok(())
    }

    /// Create a session next to `source` in the workspace directory that
    /// holds the given repositories, each on the new session's branch at the
    /// commit recorded for it. This is how a checkpoint is forked and how
    /// `spawn_session` hands the parent's work to a child. A repository
    /// `source` has detached is still resolved; the new session is removed
    /// again when one cannot be attached.
    pub(super) async fn create_directory_session_at(
        &self,
        source: &Session,
        title: String,
        commits: Vec<(String, String)>,
    ) -> Result<Session, EngineError> {
        let mut mounts = self.store.session_mounts(&source.id)?;
        mounts.extend(self.store.detached_session_mounts(&source.id)?);
        if let Some((unknown, _)) = commits
            .iter()
            .find(|(name, _)| !mounts.iter().any(|mount| mount.mount_path == *name))
        {
            return Err(EngineError::Internal(anyhow!(
                "session {} has no record of repository {unknown}",
                source.id
            )));
        }
        let session = self
            .create_session(CreateSessionRequest {
                repositories: Vec::new(),
                workspace_id: source.workspace_id.clone(),
                idempotency_key: None,
                title: Some(title),
                base_ref: None,
                checkout_ref: None,
                fetch_latest: false,
            })
            .await?;
        for (name, commit) in commits {
            let base_ref = mounts
                .iter()
                .find(|mount| mount.mount_path == name)
                .map(|mount| mount.base_ref.clone());
            if let Err(error) = self
                .attach_session_repository_at(&session.id, &name, base_ref, Some(commit), false)
                .await
            {
                if let Err(cleanup_error) = self.delete_session(&session.id).await {
                    tracing::warn!(
                        session_id = %session.id,
                        "failed to clean up a session after attaching {name} failed: {cleanup_error}"
                    );
                }
                return Err(error);
            }
        }
        self.get_session(&session.id)
    }

    /// Attach a repository of the workspace directory to a session: create
    /// its worktree below the session root on the session branch and record
    /// the attach baseline as a checkpoint. Attaching an already attached
    /// repository returns it unchanged.
    pub async fn attach_session_repository(
        &self,
        session_id: &str,
        req: AttachRepositoryRequest,
    ) -> Result<SessionRepository, EngineError> {
        // A request made outside a turn must not interleave with a restore
        // or deletion, which hold the exclusive lifecycle lease. Turns hold
        // the shared lease already and call the inner path directly.
        let lifecycle = self.session_lock(session_id);
        let _lifecycle = lifecycle.read().await;
        self.attach_session_repository_at(
            session_id,
            &req.name,
            req.base_ref,
            None,
            req.fetch_latest,
        )
        .await
    }

    pub(super) async fn attach_session_repository_at(
        &self,
        session_id: &str,
        name: &str,
        base_ref: Option<String>,
        checkout_ref: Option<String>,
        fetch_latest: bool,
    ) -> Result<SessionRepository, EngineError> {
        self.attach_session_repository_tracked(
            session_id,
            name,
            base_ref,
            checkout_ref,
            fetch_latest,
        )
        .await
        .map(|(repository, _)| repository)
    }

    /// [`Self::attach_session_repository_at`], also saying whether this call
    /// attached the repository or found it attached already.
    async fn attach_session_repository_tracked(
        &self,
        session_id: &str,
        name: &str,
        base_ref: Option<String>,
        checkout_ref: Option<String>,
        fetch_latest: bool,
    ) -> Result<(SessionRepository, bool), EngineError> {
        let session = self.get_session(session_id)?;
        if !self.session_is_multi_repository(&session)? {
            return Err(EngineError::BadRequest(format!(
                "session {session_id} belongs to a single repository; repositories can only be \
                 attached to chats in the workspace directory"
            )));
        }
        let workspace = self
            .store
            .workspace(&session.workspace_id)?
            .ok_or_else(|| EngineError::NotFound(format!("workspace {}", session.workspace_id)))?;
        let repository = crate::workspace::repository_path(Path::new(&workspace.path), name)
            .ok_or_else(|| {
                EngineError::NotFound(format!(
                    "repository {name} in workspace directory {}",
                    workspace.path
                ))
            })?;

        // The worktree lane keeps the attachment from interleaving with tool
        // mutations and checkpoints; the repository lock keeps two sessions
        // from creating branches and worktrees in one repository at once.
        let _mutation = self.tool_mutation_permit(session_id).await;
        if self.deleting_sessions.lock().unwrap().contains(session_id) {
            return Err(EngineError::Conflict(format!(
                "session {session_id} is being deleted"
            )));
        }
        // A branch rename holds the same permit, so the branch is only
        // current once it is read under it.
        let session = self.get_session(session_id)?;
        if let Some(existing) = self
            .store
            .session_mounts(session_id)?
            .iter()
            .find(|mount| mount.mount_path == name)
        {
            // An earlier attempt may have been dropped after it committed
            // and before it told the running tools.
            self.refresh_tool_repository_mounts(session_id)?;
            return Ok((session_repository(existing), false));
        }
        let repository_lock = self.repository_git_lock(&repository);
        let _repository = repository_lock.lock().await;

        let worktree = PathBuf::from(&session.worktree_path).join(name);
        let checkpoint_id = new_id("cp");
        // A repository this session detached earlier comes back on its
        // surviving branch with the work snapshotted at detach. A fork
        // (`checkout_ref`) always starts a fresh branch.
        let detached = self
            .store
            .detached_session_mounts(session_id)?
            .into_iter()
            .find(|mount| mount.mount_path == name);
        // A detach that recorded the repository as detached but was
        // interrupted before its worktree was removed is finished first.
        if detached.is_some() && worktree.exists() {
            self.executor
                .remove_session_repository_worktree(&crate::tools::SessionRepositoryDetach {
                    managed_worktree_root: self.data_dir.join("worktrees"),
                    worktree: worktree.clone(),
                    repository: repository.clone(),
                    session_id: session_id.to_string(),
                })
                .await
                .map_err(|error| {
                    EngineError::Conflict(format!(
                        "the earlier detach of {name} left its worktree behind and it could not \
                         be removed: {error}"
                    ))
                })?;
        }
        let reuse_branch = match (&detached, &checkout_ref) {
            (Some(previous), None) => Some(crate::tools::SessionBranchReuse {
                rename_from: Some(previous.branch.clone()),
                restore_commit: self.store.detached_mount_snapshot(session_id, name)?,
            }),
            _ => None,
        };
        let base_ref = base_ref.or_else(|| detached.map(|previous| previous.base_ref));
        let mut creation = self
            .executor
            .create_session_worktree(&crate::tools::SessionWorktreeCreate {
                repository: repository.clone(),
                worktree: worktree.clone(),
                session_id: session_id.to_string(),
                checkpoint_id: checkpoint_id.clone(),
                branch: session.branch.clone(),
                base_ref,
                checkout_ref,
                fetch_latest,
                reuse_branch,
            })
            .await
            .map_err(|error| EngineError::BadRequest(format!("attaching {name}: {error}")))?;

        let mount = SessionMount {
            session_id: session_id.to_string(),
            mount_path: name.to_string(),
            repository_path: repository.to_string_lossy().to_string(),
            branch: session.branch.clone(),
            base_ref: creation.base_ref.clone(),
            worktree_path: worktree.to_string_lossy().to_string(),
        };
        let attached = session_repository(&mount);
        let persisted = (|| -> Result<()> {
            let mut commits = self.attached_mount_commits(session_id)?;
            commits.retain(|(mount_path, _)| mount_path != name);
            commits.push((name.to_string(), creation.checkpoint_commit.clone()));
            let checkpoint = CheckpointRow {
                id: checkpoint_id.clone(),
                session_id: session_id.to_string(),
                thread_id: None,
                turn: 0,
                seq: self.store.next_checkpoint_seq(session_id)?,
                commit_hash: String::new(),
                commits,
            };
            self.store.attach_session_repository_with_events(
                &mount,
                &checkpoint,
                vec![
                    (
                        Scope::Session(session_id.to_string()),
                        Event::SessionRepositoryAttached {
                            repository: attached.clone(),
                        },
                    ),
                    (
                        Scope::Session(session_id.to_string()),
                        Event::CheckpointCreated {
                            checkpoint_id: checkpoint_id.clone(),
                            thread_id: String::new(),
                            turn: 0,
                            commit: creation.checkpoint_commit.clone(),
                        },
                    ),
                    (
                        Scope::Server,
                        Event::SessionUpdated {
                            session_id: session_id.to_string(),
                            workspace_id: session.workspace_id.clone(),
                        },
                    ),
                ],
            )?;
            Ok(())
        })();
        match persisted {
            Ok(()) => {
                // Intentionally synchronous and immediately after commit, so
                // a caller dropped at the next await leaves nothing half
                // done: the worktree is durable and the running tools know
                // the repository.
                creation.mark_durable();
                self.refresh_tool_repository_mounts(session_id)?;
            }
            Err(error) => {
                self.rollback_failed_session_creation(&worktree, session_id, creation)
                    .await;
                return Err(error.into());
            }
        }
        if let Err(error) = self.executor.finalize_session_worktree(creation).await {
            tracing::warn!(session_id, %error, "failed to remove repository attach marker");
        }
        if self.index_hooks {
            crate::tools::warm_index_in_background(worktree);
        }
        Ok((attached, true))
    }

    /// Attach the repositories a tool call refers to by path that this chat
    /// has not attached yet, so reading or changing `<repository>/...` and
    /// `cd <repository>` work without a separate step. Returns the ones this
    /// call attached. A repository the user detached from the chat is left
    /// alone, and a persona that may not attach repositories gets nothing.
    pub(super) async fn attach_repositories_for_call(
        &self,
        session: &Session,
        mode: &AgentPersona,
        ctx: &ToolCtx,
        call: &trouve_providers::ToolCallRequest,
    ) -> CallAttachments {
        // A call names a handful of paths at most; this bounds a malformed
        // one.
        const MAX_PER_CALL: usize = 4;
        let mut outcome = CallAttachments::default();
        let Some(mounted) = ctx.mounted_repositories() else {
            return outcome;
        };
        if !personas::tool_allowed(mode, "attach_repository") {
            return outcome;
        }
        let mut names = referenced_repository_names(&ctx.worktree, &call.name, &call.arguments);
        names.retain(|name| !mounted.contains(name));
        if names.is_empty() {
            return outcome;
        }
        let directory = match self.store.workspace(&session.workspace_id) {
            Ok(Some(workspace)) => PathBuf::from(workspace.path),
            _ => return outcome,
        };
        let detached = self
            .store
            .detached_session_mounts(&session.id)
            .unwrap_or_default()
            .into_iter()
            .map(|mount| mount.mount_path)
            .collect::<HashSet<_>>();
        for name in names
            .into_iter()
            .filter(|name| crate::workspace::repository_path(&directory, name).is_some())
            .take(MAX_PER_CALL)
        {
            // The user took this repository out of the chat. Bringing it
            // back because a path mentions it would undo that every time;
            // the model is told instead, and can attach it deliberately.
            if detached.contains(&name) {
                outcome.left_detached.push(name);
                continue;
            }
            match self
                .attach_session_repository_tracked(&session.id, &name, None, None, true)
                .await
            {
                Ok((repository, true)) => outcome.attached.push(repository),
                Ok((_, false)) => {}
                // The call itself then fails on the missing directory;
                // `attach_repository` reports why it cannot be attached.
                Err(error) => tracing::warn!(
                    session_id = %session.id,
                    repository = name,
                    %error,
                    "could not attach a repository a tool call refers to"
                ),
            }
        }
        outcome
    }

    /// Detach a repository from a multi-repository session. Its work is
    /// snapshotted first and its branch stays in the repository, so attaching
    /// it again restores both. Files git ignores are in no snapshot: the
    /// detach is refused while any exist unless `discard_ignored` is set.
    pub async fn detach_session_repository(
        &self,
        session_id: &str,
        name: &str,
        discard_ignored: bool,
    ) -> Result<(), EngineError> {
        let lifecycle = self.session_lock(session_id);
        let _lifecycle = lifecycle.read().await;
        // Detaching is the user's action, never an agent's: it must not pull
        // a worktree out from under a running turn's tools and processes.
        if self
            .active_threads
            .lock()
            .unwrap()
            .values()
            .any(|active| active == session_id)
        {
            return Err(EngineError::Conflict(format!(
                "session {session_id} has an active turn"
            )));
        }
        let _mutation = self.tool_mutation_permit(session_id).await;
        let session = self.get_session(session_id)?;
        if !self.session_is_multi_repository(&session)? {
            return Err(EngineError::BadRequest(format!(
                "session {session_id} belongs to a single repository; it cannot be detached"
            )));
        }
        if self.deleting_sessions.lock().unwrap().contains(session_id) {
            return Err(EngineError::Conflict(format!(
                "session {session_id} is being deleted"
            )));
        }
        let mount = self.session_mount(&session, Some(name))?;
        let worktree = PathBuf::from(&mount.worktree_path);
        // Background jobs are started from the session root and cannot be
        // tied to one repository, so none may be running when a worktree
        // goes away.
        let mut jobs = self
            .executor
            .running_background_jobs(Path::new(&session.worktree_path));
        jobs.extend(self.executor.running_background_jobs(&worktree));
        if !jobs.is_empty() {
            return Err(EngineError::Conflict(format!(
                "background jobs are still running in this chat ({}); stop them before \
                 detaching {name}",
                jobs.join(", ")
            )));
        }
        if !discard_ignored {
            let ignored = {
                let worktree = worktree.clone();
                tokio::task::spawn_blocking(move || git::ignored_paths(&worktree))
                    .await
                    .map_err(|error| EngineError::Internal(anyhow!(error)))?
                    .map_err(EngineError::Internal)?
            };
            if !ignored.is_empty() {
                const LISTED: usize = 12;
                let more = ignored.len().saturating_sub(LISTED);
                return Err(EngineError::DiscardRequired(format!(
                    "Detaching {name} would delete files git ignores, which no snapshot keeps: \
                     {}{}.",
                    ignored
                        .iter()
                        .take(LISTED)
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(", "),
                    if more == 0 {
                        String::new()
                    } else {
                        format!(" and {more} more")
                    }
                )));
            }
        }

        // Snapshot the repository so uncommitted work survives the detach.
        let checkpoint_id = new_id("cp");
        let snapshot = self
            .executor
            .checkpoint_worktree(
                &worktree,
                session_id,
                &checkpoint_id,
                "trouve: repository detached",
            )
            .await
            .map_err(|error| EngineError::Internal(anyhow!(error)))?;
        let mut commits = self.attached_mount_commits(session_id)?;
        commits.retain(|(mount_path, _)| mount_path != name);
        commits.push((name.to_string(), snapshot.clone()));
        let checkpoint = CheckpointRow {
            id: checkpoint_id.clone(),
            session_id: session_id.to_string(),
            thread_id: None,
            turn: 0,
            seq: self.store.next_checkpoint_seq(session_id)?,
            commit_hash: String::new(),
            commits,
        };
        let recorded = self.store.detach_session_repository_with_events(
            session_id,
            name,
            &checkpoint,
            vec![
                (
                    Scope::Session(session_id.to_string()),
                    Event::SessionRepositoryDetached {
                        name: name.to_string(),
                    },
                ),
                (
                    Scope::Session(session_id.to_string()),
                    Event::CheckpointCreated {
                        checkpoint_id: checkpoint_id.clone(),
                        thread_id: String::new(),
                        turn: 0,
                        commit: snapshot.clone(),
                    },
                ),
                (
                    Scope::Server,
                    Event::SessionUpdated {
                        session_id: session_id.to_string(),
                        workspace_id: session.workspace_id.clone(),
                    },
                ),
            ],
        );
        if let Err(error) = recorded {
            if let Err(rollback) = self
                .executor
                .rollback_checkpoint_worktree_ref(&worktree, session_id, &checkpoint_id, &snapshot)
                .await
            {
                tracing::warn!(session_id, %rollback, "failed to drop detach snapshot anchor");
            }
            return Err(error.into());
        }
        self.refresh_tool_repository_mounts(session_id)?;
        // The repository is detached as far as the session is concerned. A
        // worktree that cannot be removed now is reported; the session root
        // cleanup at deletion removes whatever is left.
        self.executor
            .remove_session_repository_worktree(&crate::tools::SessionRepositoryDetach {
                managed_worktree_root: self.data_dir.join("worktrees"),
                worktree,
                repository: PathBuf::from(&mount.repository_path),
                session_id: session_id.to_string(),
            })
            .await
            .map_err(|error| {
                EngineError::Internal(anyhow!(
                    "repository {name} was detached, but its worktree could not be removed: {error}"
                ))
            })
    }

    /// At the start of a turn, bring the repositories this chat has attached
    /// but never changed up to their base branch, so a long-lived chat does
    /// not keep reading the code as it was when it first looked. The chat's
    /// history is moved with them: a repository it has not touched has one
    /// state at every point of that history, its base branch's.
    ///
    /// Nothing here can fail the turn. A repository that cannot be reached,
    /// fast-forwarded, or recorded simply stays where it is. The caller
    /// holds the session's lifecycle lease, so no restore or deletion runs
    /// alongside.
    pub(super) async fn refresh_untouched_repositories(
        &self,
        session: &Session,
        thread_id: &str,
        cancel: &tokio_util::sync::CancellationToken,
    ) {
        /// How long a turn waits to have its repositories brought up to
        /// date. Past it the turn starts on the worktrees as they are.
        const STARTUP_BUDGET: Duration = Duration::from_secs(3);
        self.refresh_untouched_repositories_within(session, thread_id, cancel, STARTUP_BUDGET)
            .await;
    }

    /// [`Self::refresh_untouched_repositories`] with the time it may take.
    pub(super) async fn refresh_untouched_repositories_within(
        &self,
        session: &Session,
        thread_id: &str,
        cancel: &tokio_util::sync::CancellationToken,
        budget: Duration,
    ) {
        /// A repository's remote is asked at most this often.
        const FETCH_INTERVAL: Duration = Duration::from_secs(5 * 60);
        let deadline = tokio::time::Instant::now() + budget;
        if !self.session_is_multi_repository(session).unwrap_or(false) {
            return;
        }
        self.refreshed_repositories
            .lock()
            .unwrap()
            .remove(&session.id);
        // Files must not change under anything that is reading them: another
        // turn of this chat, or a background job it left running.
        let other_turn = || {
            self.active_threads
                .lock()
                .unwrap()
                .iter()
                .any(|(thread, active)| *active == session.id && thread != thread_id)
        };
        let in_use = || {
            other_turn()
                || !self
                    .executor
                    .running_background_jobs(Path::new(&session.worktree_path))
                    .is_empty()
        };
        let moving = self.repository_refresh_gate(&session.id);
        if other_turn() {
            // That turn may be moving worktrees right now, having looked
            // before this one began. This turn's tools must not read them
            // half way, so it waits for that to end; it moves nothing.
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                _ = moving.lock() => {}
            }
            return;
        }
        if in_use() {
            return;
        }
        let Ok(mounts) = self.store.session_mounts(&session.id) else {
            return;
        };
        let requests = mounts
            .into_iter()
            .filter_map(|mount| {
                let snapshots = self
                    .store
                    .mount_snapshot_commits(&session.id, &mount.mount_path)
                    .ok()?;
                let request = crate::tools::SessionRepositoryRefresh {
                    managed_worktree_root: self.data_dir.join("worktrees"),
                    worktree: PathBuf::from(&mount.worktree_path),
                    session_id: session.id.clone(),
                    checkpoint_id: new_id("cp"),
                    base_ref: mount.base_ref.clone(),
                    snapshots,
                };
                Some((mount, request))
            })
            .collect::<Vec<_>>();
        if requests.is_empty() {
            return;
        }

        // First the network, which can be slow and changes nothing in any
        // worktree: it runs without the session's mutation lane and ends
        // as soon as the turn is cancelled.
        let fetches = requests.iter().map(|(mount, request)| async move {
            let fetch_due = || {
                self.repository_refresh_fetches
                    .lock()
                    .unwrap()
                    .get(&mount.repository_path)
                    .is_none_or(|last| last.elapsed() >= FETCH_INTERVAL)
            };
            if !fetch_due() {
                return;
            }
            let repository_lock = self.repository_git_lock(Path::new(&mount.repository_path));
            let _repository = repository_lock.lock().await;
            // Another chat may have asked while this one waited for the
            // repository. The fetch is counted only once it starts, so one
            // abandoned in the wait is tried again by the next turn.
            if !fetch_due() {
                return;
            }
            self.repository_refresh_fetches
                .lock()
                .unwrap()
                .insert(mount.repository_path.clone(), Instant::now());
            if let Err(error) = self.executor.fetch_session_repository_base(request).await {
                tracing::debug!(
                    session_id = %session.id,
                    repository = mount.mount_path,
                    error,
                    "could not fetch the base of an attached repository"
                );
            }
        });
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = futures::future::join_all(fetches) => {}
            // A slow remote does not hold the turn up. A fetch that has
            // started ends on its own, and the next turn finds what it
            // brought without asking again.
            _ = tokio::time::sleep_until(deadline) => return,
        }

        // Then the worktrees, which is local and quick, under the lane that
        // keeps tools out of them. Waiting for that lane, or for a
        // repository another chat is working in, counts against the same
        // budget.
        let _mutation = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            permit = self.tool_mutation_permit(&session.id) => permit,
            _ = tokio::time::sleep_until(deadline) => return,
        };
        // From here to the end no other turn gets past its own start: one
        // that began before this point is seen below, one that begins after
        // it waits above.
        let _moving = moving.lock().await;
        if in_use() {
            return;
        }
        let refreshes = requests.into_iter().map(|(mount, mut request)| async move {
            let repository_lock = self.repository_git_lock(Path::new(&mount.repository_path));
            let _repository = tokio::time::timeout_at(deadline, repository_lock.lock())
                .await
                .ok()?;
            // Another turn may have recorded work here while the fetch ran,
            // and undone it again. What counts is the history as it is now,
            // with nothing else able to add to it.
            request.snapshots = self
                .store
                .mount_snapshot_commits(&session.id, &mount.mount_path)
                .ok()?;
            let snapshot = match self
                .executor
                .refresh_session_repository_worktree(&request)
                .await
            {
                Ok(snapshot) => snapshot?,
                Err(error) => {
                    tracing::debug!(
                        session_id = %session.id,
                        repository = mount.mount_path,
                        error,
                        "could not refresh an attached repository"
                    );
                    return None;
                }
            };
            // The earliest checkpoint that records this repository outlives
            // every other that does, so it carries the anchor from here on.
            let earliest = self
                .store
                .earliest_mount_checkpoint_id(&session.id, &mount.mount_path)
                .ok()
                .flatten();
            if let Err(error) = self.store.move_mount_history(
                &session.id,
                &mount.mount_path,
                &request.checkpoint_id,
                &snapshot,
            ) {
                // The worktree moved but history did not: the next
                // checkpoint records the repository as changed.
                tracing::warn!(
                    session_id = %session.id,
                    repository = mount.mount_path,
                    %error,
                    "could not move a refreshed repository's history"
                );
                return None;
            }
            if let Some(earliest) = earliest
                && let Err(error) = self
                    .executor
                    .move_checkpoint_worktree_ref(
                        &request.worktree,
                        &session.id,
                        &earliest,
                        &snapshot,
                    )
                    .await
            {
                tracing::warn!(
                    session_id = %session.id,
                    repository = mount.mount_path,
                    error,
                    "could not re-anchor a refreshed repository's history"
                );
            }
            Some(mount.mount_path)
        });
        let refreshed = futures::future::join_all(refreshes)
            .await
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        if !refreshed.is_empty() {
            self.refreshed_repositories
                .lock()
                .unwrap()
                .insert(session.id.clone(), refreshed);
        }
    }

    /// Rename the session branch in every repository worktree the session
    /// owns. Each rename is idempotent, so a partially applied rename is
    /// completed by replaying it.
    pub(super) async fn rename_session_branch_everywhere(
        &self,
        session: &Session,
        old_branch: &str,
        new_branch: &str,
    ) -> Result<(), String> {
        let worktrees = if self
            .session_is_multi_repository(session)
            .map_err(|error| error.to_string())?
        {
            self.store
                .session_mounts(&session.id)
                .map_err(|error| format!("{error:#}"))?
                .into_iter()
                .map(|mount| PathBuf::from(mount.worktree_path))
                .collect()
        } else {
            vec![PathBuf::from(&session.worktree_path)]
        };
        for worktree in worktrees {
            self.executor
                .rename_session_branch(&crate::tools::SessionBranchRename {
                    managed_root: git::worktree_dir(&self.data_dir, ""),
                    worktree,
                    old_branch: old_branch.to_string(),
                    new_branch: new_branch.to_string(),
                })
                .await?;
        }
        Ok(())
    }

    /// The attached-repository list a tool context shares with the engine.
    /// `None` for a single-repository session, whose root is the repository.
    pub(super) fn tool_repository_mounts(
        &self,
        session: &Session,
    ) -> Result<Option<Arc<std::sync::RwLock<Vec<String>>>>> {
        if self.store.workspace_kind(&session.workspace_id)? != Some(WorkspaceKind::Directory) {
            return Ok(None);
        }
        // The store is read under the lock a refresh also takes, so an older
        // snapshot can never be published over a newer one.
        let mut shared = self.session_mount_names.lock().unwrap();
        let names = self.session_mount_names_from_store(&session.id)?;
        // Entries live only while a tool context still holds them.
        shared.retain(|id, names| *id == session.id || Arc::strong_count(names) > 1);
        let entry = shared.entry(session.id.clone()).or_default().clone();
        *entry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = names;
        Ok(Some(entry))
    }

    fn session_mount_names_from_store(&self, session_id: &str) -> Result<Vec<String>> {
        Ok(self
            .store
            .session_mounts(session_id)?
            .into_iter()
            .map(|mount| mount.mount_path)
            .collect())
    }

    /// Publish a changed mount set to the session's live tool contexts.
    fn refresh_tool_repository_mounts(&self, session_id: &str) -> Result<()> {
        let shared = self.session_mount_names.lock().unwrap();
        if let Some(entry) = shared.get(session_id) {
            *entry
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                self.session_mount_names_from_store(session_id)?;
        }
        Ok(())
    }

    /// Engine-served repository tools offered to a multi-repository chat.
    pub(super) fn repository_tool_specs(
        &self,
        session: &Session,
        mode: &AgentPersona,
    ) -> Result<Vec<ToolSpec>> {
        if self.store.workspace_kind(&session.workspace_id)? != Some(WorkspaceKind::Directory) {
            return Ok(Vec::new());
        }
        Ok([
            list_repositories_spec(),
            super::workspace_search::search_workspace_spec(),
            attach_repository_spec(),
        ]
        .into_iter()
        .filter(|spec| personas::tool_allowed(mode, &spec.name))
        .collect())
    }

    /// Serve `list_repositories`, `search_workspace` and `attach_repository`.
    /// Errors become tool results, never turn failures.
    pub(super) async fn handle_repository_tool(
        &self,
        session: &Session,
        name: &str,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let text = |key: &str| {
            args.get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };
        if name == "list_repositories" {
            let attached = self.session_mount_names_from_store(&session.id)?;
            let listed = self
                .workspace_repositories(&session.workspace_id, text("query"))
                .await
                .map_err(|error| anyhow!(error.to_string()))?;
            let repositories = listed
                .repositories
                .into_iter()
                .map(|repository| {
                    serde_json::json!({
                        "name": repository.name,
                        "attached": attached.contains(&repository.name),
                        "remote": repository
                            .remote
                            .map(|remote| format!("{}/{}", remote.owner, remote.name)),
                        "default_branch": repository.default_branch,
                        "current_branch": repository.current_branch,
                        "description": repository.description,
                    })
                })
                .collect::<Vec<_>>();
            let nothing_local = repositories.is_empty();
            let mut listing = serde_json::json!({ "repositories": repositories });
            let include_remote = args
                .get("include_remote")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            // A query that matches no repository here may still name
            // something in one that is not cloned. GitHub is asked without
            // being told to: first by name and description, below, then by
            // what is in the code.
            let fall_back =
                nothing_local && text("query").is_some() && self.github_discovery_available();
            // Repositories the account can reach but that are not cloned
            // yet, so the model can find one to clone.
            if include_remote || fall_back {
                match self
                    .remote_repositories(&session.workspace_id, text("query"))
                    .await
                {
                    Ok(remote) => {
                        listing["not_cloned"] = remote
                            .into_iter()
                            .filter(|repository| repository.local_name.is_none())
                            .take(30)
                            .map(|repository| {
                                serde_json::json!({
                                    "name": repository.name_with_owner,
                                    "clone_url": repository.clone_url,
                                    "ssh_url": repository.ssh_url,
                                    "private": repository.private,
                                    "description": repository.description,
                                })
                            })
                            .collect();
                    }
                    Err(error) => listing["remote_error"] = error.to_string().into(),
                }
            }
            let named_remotely = listing["not_cloned"]
                .as_array()
                .is_some_and(|matches| !matches.is_empty());
            if fall_back
                && !named_remotely
                && let Some(query) = text("query")
            {
                listing["github_code_search"] =
                    self.search_github_code(&session.workspace_id, query).await;
            }
            return Ok(listing);
        }
        if name == "search_workspace" {
            let Some(query) = text("query") else {
                bail!("missing required argument: query");
            };
            let count = |key: &str| {
                args.get(key)
                    .and_then(serde_json::Value::as_u64)
                    .map(|value| value as usize)
            };
            let results = self
                .search_workspace(
                    &session.workspace_id,
                    WorkspaceSearchRequest {
                        query: query.to_string(),
                        repositories: args
                            .get("repositories")
                            .and_then(serde_json::Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(serde_json::Value::as_str)
                            .map(str::to_owned)
                            .collect(),
                        hits_per_repository: count("top_k"),
                        repository_limit: count("max_repositories"),
                        max_snippet_lines: None,
                    },
                )
                .await
                .map_err(|error| anyhow!(error.to_string()))?;
            let attached = self.session_mount_names_from_store(&session.id)?;
            let mut value = serde_json::to_value(&results)?;
            // Repositories that are not cloned are outside this search. With
            // keywords they are searched on GitHub; without, the result says
            // what it did not cover instead of reading as complete.
            match text("keywords") {
                Some(keywords) => {
                    value["github"] = self
                        .search_github_code(&session.workspace_id, keywords)
                        .await;
                }
                None if self.github_discovery_available() => {
                    value["not_searched"] = "Repositories on GitHub that are not cloned into the \
                                             workspace directory. Pass `keywords` to search them."
                        .into();
                }
                None => {}
            }
            if let Some(repositories) = value
                .get_mut("repositories")
                .and_then(serde_json::Value::as_array_mut)
            {
                for repository in repositories {
                    let name = repository
                        .get("repository")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    repository["attached"] = attached.contains(&name).into();
                }
            }
            return Ok(value);
        }
        let Some(repository) = text("name") else {
            bail!("missing required argument: name");
        };
        let attached = self
            .attach_session_repository_at(
                &session.id,
                repository,
                text("base_ref").map(str::to_owned),
                None,
                args.get("fetch_latest")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true),
            )
            .await
            .map_err(|error| anyhow!(error.to_string()))?;
        // The repository's own instructions only matter once it is attached;
        // return them with the result so the model has them this turn.
        let worktree = PathBuf::from(&attached.worktree_path);
        let instructions = repository_instructions(&attached.name, &worktree);
        Ok(serde_json::json!({
            "repository": attached.name,
            "path": attached.name,
            "branch": attached.branch,
            "base_ref": attached.base_ref,
            "instructions": instructions,
        }))
    }

    /// System-prompt section for a multi-repository chat: how the session
    /// root is laid out, which repositories are attached, and each attached
    /// repository's own instructions and skills. `None` for a
    /// single-repository session. Vendor harnesses discover instruction
    /// files from their working directory, which is the session root here,
    /// so `include_workspace_instructions` adds the workspace directory's.
    pub(super) fn repository_prompt_section(
        &self,
        session: &Session,
        include_workspace_instructions: bool,
    ) -> Result<Option<String>> {
        if self.store.workspace_kind(&session.workspace_id)? != Some(WorkspaceKind::Directory) {
            return Ok(None);
        }
        let workspace = self
            .store
            .workspace(&session.workspace_id)?
            .context("workspace vanished")?;
        let mounts = self.store.session_mounts(&session.id)?;
        let attached = if mounts.is_empty() {
            "none yet".to_string()
        } else {
            mounts
                .iter()
                .map(|mount| format!("`{}`", mount.mount_path))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut section = format!(
            "## Repositories\n\n\
             This chat works across the git repositories in the workspace directory `{}`. \
             Your working directory is a session root holding one git worktree per attached \
             repository, each in a directory named after the repository and on branch `{}`. \
             The user's own checkouts are never modified.\n\n\
             Attached repositories: {attached}\n\n\
             - Call `list_repositories` (optionally with a `query`) to see the repositories \
             available in the workspace directory and `search_workspace` to find which of \
             them contains something. Not every repository the user has is cloned here: \
             before concluding that nothing of theirs covers a question, give \
             `search_workspace` a couple of `keywords` so their other GitHub repositories \
             are searched too. A repository is attached to this chat automatically \
             the first time a tool call reads or changes a path under `<repository>/` or a \
             command runs `cd <repository>`; `attach_repository` does it explicitly, for \
             example to start from another branch. A repository that is not in the workspace \
             directory yet can be found with `list_repositories` (`include_remote`) and added \
             with `clone_repository`.\n\
             - Paths are relative to the session root, so they start with the repository name \
             (`<repository>/src/main.rs`). Run git, build, and test commands from inside the \
             repository directory (`cd <repository> && ...`).\n\
             - Files can only be created or changed inside an attached repository.\n\
             - Each repository has its own diff, commits, and pull request; name the \
             repository when a tool asks for one.",
            workspace.path, session.branch
        );
        if let Some(refreshed) = self
            .refreshed_repositories
            .lock()
            .unwrap()
            .get(&session.id)
            .filter(|refreshed| !refreshed.is_empty())
        {
            section.push_str(&format!(
                "\n\nUpdated to the latest of their base branch since your last turn, because \
                 this chat has not changed them: {}. Files you read there earlier may have \
                 changed.",
                refreshed
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if include_workspace_instructions {
            for candidate in [
                Path::new(&workspace.path).join("AGENTS.md"),
                Path::new(&workspace.path).join(".agents").join("AGENTS.md"),
            ] {
                if let Some(text) = read_instruction_file(Path::new(&workspace.path), &candidate) {
                    section.push_str(&format!("\n\n## Workspace instructions\n\n{text}"));
                }
            }
        }
        let root = PathBuf::from(&session.worktree_path);
        for mount in &mounts {
            let worktree = PathBuf::from(&mount.worktree_path);
            if let Some(instructions) = repository_instructions(&mount.mount_path, &worktree) {
                section.push_str("\n\n");
                section.push_str(&instructions);
            }
            // Advertise skills by their session-root-relative path, which is
            // what the file tools accept.
            let mut skills = crate::skills::discover(None, Some(&worktree));
            for skill in &mut skills {
                if let Ok(relative) = skill.path.strip_prefix(&root) {
                    skill.path = relative.to_path_buf();
                }
            }
            if let Some(skill_section) = crate::skills::prompt_section(&skills) {
                section.push_str(&format!(
                    "\n\n### Skills from `{}`\n\n{skill_section}",
                    mount.mount_path
                ));
            }
        }
        Ok(Some(section))
    }
}

/// Read an instruction file that lies inside `root`. A repository chooses
/// its own files, so a symlink that leads out of the repository is not
/// followed: its target would otherwise be sent to the model.
fn read_instruction_file(root: &Path, path: &Path) -> Option<String> {
    let resolved = path.canonicalize().ok()?;
    if !resolved.starts_with(root.canonicalize().ok()?) {
        tracing::warn!(
            path = %path.display(),
            "ignoring an instruction file that resolves outside its repository"
        );
        return None;
    }
    let text = std::fs::read_to_string(resolved).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// An attached repository's own instruction files, read from the session's
/// worktree of it.
fn repository_instructions(name: &str, worktree: &Path) -> Option<String> {
    let sections = [
        worktree.join("AGENTS.md"),
        worktree.join(".agents").join("AGENTS.md"),
    ]
    .iter()
    .filter_map(|candidate| {
        let text = read_instruction_file(worktree, candidate)?;
        let relative = candidate.strip_prefix(worktree).unwrap_or(candidate);
        Some(format!(
            "## Repository instructions (`{name}/{}`)\n\n{text}",
            relative.display()
        ))
    })
    .collect::<Vec<_>>();
    (!sections.is_empty()).then(|| sections.join("\n\n"))
}

/// Name of the one attached repository `session` is narrowed to, as
/// [`Engine::session_scoped_to_repository`] leaves it. `None` for a session
/// that is itself one repository.
pub(super) fn scoped_repository_name(session: &Session) -> Option<String> {
    match session.repositories.as_slice() {
        [repository] if !repository.name.is_empty() => Some(repository.name.clone()),
        _ => None,
    }
}

/// What happened to the repositories a tool call referred to but the chat
/// did not have attached.
#[derive(Default)]
pub(super) struct CallAttachments {
    pub(super) attached: Vec<SessionRepository>,
    /// In the workspace directory, but detached from this chat by the user.
    pub(super) left_detached: Vec<String>,
}

impl CallAttachments {
    /// The repositories attached for this call that have instructions,
    /// which the model has not seen yet.
    fn with_instructions(&self) -> impl Iterator<Item = &SessionRepository> {
        self.attached.iter().filter(|repository| {
            repository_instructions(&repository.name, Path::new(&repository.worktree_path))
                .is_some()
        })
    }

    pub(super) fn bring_instructions(&self) -> bool {
        self.with_instructions().next().is_some()
    }
}

impl Engine {
    /// Record the repositories `attachments` brought instructions for, and
    /// return every repository whose instructions the model has still to
    /// read. Only the calls of one model response are tracked: a call that
    /// arrives on its own is judged by what it attached itself.
    pub(super) fn note_unread_repository_instructions(
        &self,
        thread_id: &str,
        attachments: &CallAttachments,
    ) -> HashSet<String> {
        let mut unread = self.unread_repository_instructions.lock().unwrap();
        let Some(repositories) = unread.get_mut(thread_id) else {
            return HashSet::new();
        };
        repositories.extend(
            attachments
                .with_instructions()
                .map(|repository| repository.name.clone()),
        );
        repositories.clone()
    }
}

impl Engine {
    /// Record that the model has still to read `repository`'s instructions,
    /// where the calls of a response are being tracked.
    pub(super) fn mark_repository_instructions_unread(&self, thread_id: &str, repository: &str) {
        if let Some(unread) = self
            .unread_repository_instructions
            .lock()
            .unwrap()
            .get_mut(thread_id)
        {
            unread.insert(repository.to_string());
        }
    }
}

/// Whether `call` names a path in one of `repositories`.
pub(super) fn call_refers_to(
    session_root: &Path,
    call: &trouve_providers::ToolCallRequest,
    repositories: &HashSet<String>,
) -> bool {
    !repositories.is_empty()
        && referenced_repository_names(session_root, &call.name, &call.arguments)
            .iter()
            .any(|name| repositories.contains(name))
}

/// What a call that changes things is answered with when a repository it
/// would change was attached in the same response and has instructions.
pub(super) const INSTRUCTIONS_FIRST: &str = "This call was not run. It would change a repository \
     that has just been attached to this chat and that has instructions for changing it. They \
     come with the results of this response. Send the call again once it fits them.";

/// What the model is told when a call referred to a repository the user
/// detached: why its files are not there, and how to get them back.
pub(super) fn detached_repository_note(name: &str) -> String {
    format!(
        "\n\n[Repository `{name}` is in the workspace directory, but the user detached it from \
         this chat, so it was not attached again for this call. If the task needs it, call \
         `attach_repository`; its branch and work come back with it.]"
    )
}

/// What the model is told when a tool call attached a repository on its own:
/// the same facts and instructions `attach_repository` returns.
pub(super) fn attached_repository_note(repository: &SessionRepository) -> String {
    let mut note = format!(
        "\n\n[Repository `{}` was attached to this chat for this call: its worktree is at \
         `{}/` on branch `{}`, based on `{}`.]",
        repository.name, repository.name, repository.branch, repository.base_ref
    );
    if let Some(instructions) =
        repository_instructions(&repository.name, Path::new(&repository.worktree_path))
    {
        note.push_str("\n\n");
        note.push_str(&instructions);
    }
    note
}

/// Names a tool call's arguments refer to as the first directory of a path
/// below the session root: candidates for repositories to attach. Path
/// arguments of the file, search and diff tools, the files named in an edit
/// script, and in a shell command the target of `cd`/`pushd`/`-C` and any
/// word that is a path (`<name>/...`). Tools of other MCP servers are not
/// interpreted.
fn referenced_repository_names(
    session_root: &Path,
    tool: &str,
    args: &serde_json::Value,
) -> Vec<String> {
    if tool.starts_with(crate::mcp::TOOL_PREFIX) {
        return Vec::new();
    }
    let root = session_root.to_string_lossy();
    let root = root.trim_end_matches('/');
    let first_directory = |path: &str| -> Option<String> {
        let path = path.trim().trim_matches(|c| c == '"' || c == '\'');
        let below_root = match path.strip_prefix(root) {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => rest,
            _ if path.starts_with('/') => return None,
            _ => path,
        };
        let first = below_root
            .split('/')
            .find(|component| !matches!(*component, "" | "."))?;
        crate::workspace::is_valid_repository_name(first).then(|| first.to_string())
    };
    let mut names = Vec::new();
    let mut add = |name: Option<String>| {
        if let Some(name) = name
            && !names.contains(&name)
        {
            names.push(name);
        }
    };
    for key in [
        "path",
        "file_path",
        "repo",
        "repository",
        "cwd",
        "workdir",
        "working_directory",
    ] {
        if let Some(path) = args.get(key).and_then(serde_json::Value::as_str) {
            add(first_directory(path));
        }
    }
    // Edit scripts name their files in section headers.
    if let Some(script) = args.get("input").and_then(serde_json::Value::as_str) {
        for line in script.lines().map(str::trim) {
            let named = [
                "*** Add File: ",
                "*** Update File: ",
                "*** Delete File: ",
                "*** Move to: ",
            ]
            .iter()
            .find_map(|marker| line.strip_prefix(marker))
            .or_else(|| {
                line.strip_prefix('[')
                    .and_then(|rest| rest.strip_suffix(']'))
                    .map(|inner| inner.rsplit_once('#').map_or(inner, |(path, _)| path))
            });
            if let Some(path) = named {
                add(first_directory(path));
            }
        }
    }
    // Only a command is read as one: an edit script's body is file content,
    // and a path it happens to mention is not a place the call goes.
    let commands = if tool == "shell" {
        shell_command_values(tool, args)
    } else {
        Vec::new()
    };
    for command in commands {
        let words = command
            // A redirection may be glued to its target: `>beta/out.txt`.
            .split(|c: char| {
                c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '<' | '>')
            })
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>();
        for (index, word) in words.iter().enumerate() {
            let enters = index > 0 && matches!(words[index - 1], "cd" | "pushd" | "-C");
            // `--manifest-path=alpha/Cargo.toml` names a path after the `=`.
            let value = word.rsplit_once('=').map_or(*word, |(_, value)| value);
            if enters || (!value.starts_with('-') && value.contains('/')) {
                add(first_directory(value));
            }
        }
    }
    names
}

/// Spec for the engine-served `list_repositories` tool.
pub fn list_repositories_spec() -> ToolSpec {
    ToolSpec {
        name: "list_repositories".into(),
        description: "List the git repositories in the workspace directory this chat works \
                      across, with each one's remote, branches, README summary, and whether it \
                      is already attached to this chat. Pass `query` to match on name, remote \
                      owner/name, or README text. When a query matches nothing here, the \
                      user's GitHub repositories that are not cloned are checked too: by name \
                      and description (`not_cloned`) and by what is in their code \
                      (`github_code_search`). GitHub does not index every repository's code, \
                      so when that finds nothing it names the repositories that are not \
                      cloned; one may still be the right one by its name."
            .into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Optional case-insensitive terms; every term must match the repository name, remote, or README summary."
                },
                "include_remote": {
                    "type": "boolean",
                    "default": false,
                    "description": "Also list repositories the signed-in GitHub account can reach that are not cloned yet (`not_cloned`), for clone_repository."
                }
            }
        }),
    }
}

/// Spec for the engine-served `attach_repository` tool.
pub fn attach_repository_spec() -> ToolSpec {
    ToolSpec {
        name: "attach_repository".into(),
        description: "Attach a repository from the workspace directory to this chat. Creates \
                      this chat's own git worktree of it at `<name>/` under the session root, on \
                      the chat's branch, without touching the user's checkout. Returns the \
                      repository's own instructions. A repository is also attached \
                      automatically when a tool call uses a path under `<name>/` or a command \
                      runs `cd <name>`, so call this to choose `base_ref` or before a command \
                      that does not name the repository's directory. A call that would change \
                      a repository attached this way, when it has instructions, is answered \
                      with them instead of being run; send it again. Attaching one that is \
                      already attached is a no-op."
            .into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Repository directory name as reported by list_repositories."
                },
                "base_ref": {
                    "type": "string",
                    "description": "Branch or ref to start from (default: the branch checked out in the user's checkout)."
                },
                "fetch_latest": {
                    "type": "boolean",
                    "default": true,
                    "description": "Fetch the base branch's upstream first and start from its latest remote commit."
                }
            },
            "required": ["name"]
        }),
    }
}

// --- pull requests across repositories ---------------------------------

impl Engine {
    /// A copy of `session` narrowed to one attached repository, so the
    /// repository-scoped helpers (`session_checkout_path`, the GitHub
    /// clients, pull-request evidence) operate on that repository's
    /// worktree. A single-repository session is returned unchanged.
    pub(super) fn session_scoped_to_repository(
        &self,
        session: &Session,
        repository: &str,
    ) -> Result<Session, EngineError> {
        if !self.session_is_multi_repository(session)? {
            return Ok(session.clone());
        }
        let mount = self.session_mount(session, Some(repository))?;
        let mut scoped = session.clone();
        scoped.repositories = vec![session_repository(&mount)];
        Ok(scoped)
    }

    /// A copy of `session` narrowed to the attached repository whose `origin`
    /// is `host/owner/repo`. `None` when no attached repository matches. A
    /// single-repository session is returned unchanged, as before ADR 0059.
    pub(super) fn session_scoped_to_github(
        &self,
        session: &Session,
        host: &str,
        owner: &str,
        repo: &str,
    ) -> Option<Session> {
        if !self.session_is_multi_repository(session).ok()? {
            return Some(session.clone());
        }
        let mounts = self.store.session_mounts(&session.id).ok()?;
        let mount = mounts.iter().find(|mount| {
            self.github_repository_for_checkout(Path::new(&mount.worktree_path))
                .is_ok_and(|(mount_host, mount_owner, mount_repo)| {
                    mount_host.eq_ignore_ascii_case(host)
                        && mount_owner.eq_ignore_ascii_case(owner)
                        && mount_repo.eq_ignore_ascii_case(repo)
                })
        })?;
        let mut scoped = session.clone();
        scoped.repositories = vec![session_repository(mount)];
        Some(scoped)
    }

    /// [`Self::session_scoped_to_github`] for a pull request.
    pub(super) fn session_scoped_to_pr(
        &self,
        session: &Session,
        pr: &trouve_protocol::PrInfo,
    ) -> Option<Session> {
        let (owner, repo) = pr.repository.split_once('/')?;
        self.session_scoped_to_github(session, &pr.host, owner, repo)
    }

    /// The repository-scoped sessions a pull-request listing covers: the
    /// session itself, the one named repository, or every attached
    /// repository of a multi-repository session.
    pub(super) fn pr_target_sessions(
        &self,
        session_id: &str,
        repository: Option<&str>,
    ) -> Result<Vec<Session>, EngineError> {
        let session = self.get_session(session_id)?;
        if !self.session_is_multi_repository(&session)? {
            return Ok(vec![session]);
        }
        match repository.filter(|name| !name.is_empty()) {
            Some(name) => Ok(vec![self.session_scoped_to_repository(&session, name)?]),
            None => self
                .store
                .session_mounts(session_id)?
                .iter()
                .map(|mount| self.session_scoped_to_repository(&session, &mount.mount_path))
                .collect(),
        }
    }

    /// The single repository a pull-request mutation applies to. A
    /// multi-repository session with several attached must name one.
    pub(super) fn pr_target_session(
        &self,
        session_id: &str,
        repository: Option<&str>,
    ) -> Result<Session, EngineError> {
        let mut targets = self.pr_target_sessions(session_id, repository)?;
        match targets.len() {
            1 => Ok(targets.remove(0)),
            0 => Err(EngineError::BadRequest(format!(
                "session {session_id} has no repository attached"
            ))),
            _ => Err(EngineError::BadRequest(format!(
                "session {session_id} has several repositories attached ({}); name one",
                targets
                    .iter()
                    .filter_map(|target| target.repositories.first())
                    .map(|repository| repository.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    /// Workspace ids under which a pull request counts as this session's:
    /// its own workspace, plus any single-repository workspace registered
    /// for a checkout the session has attached.
    pub(super) fn session_pr_workspace_ids(
        session: &Session,
        workspaces_by_path: &HashMap<String, String>,
    ) -> HashSet<String> {
        let mut ids = HashSet::from([session.workspace_id.clone()]);
        ids.extend(
            session
                .repositories
                .iter()
                .filter_map(|repository| workspaces_by_path.get(&repository.repository_path))
                .cloned(),
        );
        ids
    }

    /// The attached repository a pull-request-creating tool call targets,
    /// with the session narrowed to it. `None` means the call is not
    /// tracked as this session's pull request; it still runs.
    ///
    /// A single-repository session keeps its original behaviour, including
    /// the error when its checkout has no usable GitHub remote. A
    /// multi-repository session matches the call against every attached
    /// repository and, when the call itself does not name one, uses the
    /// repository directory the command runs in.
    pub(super) fn pull_request_creation_target(
        &self,
        session: &Session,
        tool: &str,
        args: &serde_json::Value,
    ) -> Result<Option<PullRequestCreationTarget>> {
        if !self.session_is_multi_repository(session)? {
            let repository = self
                .github_repository_for_session(session)
                .context("discovering repository for pull request creator")?;
            let request = classify_pull_request_creation(tool, args, &repository.1, &repository.2);
            return Ok(
                (!matches!(request, PullRequestCreationRequest::Rejected)).then(|| {
                    PullRequestCreationTarget {
                        repository,
                        request,
                        session: session.clone(),
                    }
                }),
            );
        }
        let mut candidates = Vec::new();
        for mount in self.store.session_mounts(&session.id)? {
            let Ok(repository) =
                self.github_repository_for_checkout(Path::new(&mount.worktree_path))
            else {
                continue;
            };
            let request = classify_pull_request_creation(tool, args, &repository.1, &repository.2);
            if !matches!(request, PullRequestCreationRequest::Rejected) {
                candidates.push((mount, repository, request));
            }
        }
        let chosen = match candidates.len() {
            0 => None,
            1 => candidates.pop(),
            _ => {
                let named = pull_request_command_repository(
                    Path::new(&session.worktree_path),
                    tool,
                    args,
                    candidates
                        .iter()
                        .map(|(mount, repository, _)| (mount.mount_path.as_str(), repository)),
                );
                match named {
                    Some(name) => candidates
                        .into_iter()
                        .find(|(mount, _, _)| mount.mount_path == name),
                    None => {
                        tracing::warn!(
                            session_id = %session.id,
                            tool,
                            "pull request creation does not name one attached repository; \
                             it will not be associated with the session"
                        );
                        None
                    }
                }
            }
        };
        Ok(chosen.map(|(mount, repository, request)| {
            let mut scoped = session.clone();
            scoped.repositories = vec![session_repository(&mount)];
            PullRequestCreationTarget {
                repository,
                request,
                session: scoped,
            }
        }))
    }

    /// Capture immutable pull-request ownership evidence from the attached
    /// repository `repository` names.
    pub(super) async fn capture_session_pr_head_for(
        &self,
        session: &Session,
        repository: Option<&(String, String, String)>,
    ) -> Option<(String, String)> {
        let scoped = match repository {
            Some((host, owner, repo)) => {
                self.session_scoped_to_github(session, host, owner, repo)?
            }
            None => session.clone(),
        };
        Self::capture_session_pr_head(&scoped).await
    }
}

/// Outcome of matching a pull-request-creating call to a repository.
pub(super) struct PullRequestCreationTarget {
    pub(super) repository: (String, String, String),
    pub(super) request: PullRequestCreationRequest,
    /// The session narrowed to the targeted repository.
    pub(super) session: Session,
}

/// Which attached repository a command runs against, from the command
/// itself. In order of authority: an explicit `--repo owner/name`, the last
/// `cd`/`pushd` into a repository directory (the directory the command ends
/// up in), a `-C <directory>`, then a working-directory argument. `None`
/// when the call names no attached repository.
///
/// A directory belongs to the repository whose worktree it is in: the first
/// directory on its path below the session root. A deeper directory that
/// happens to share another repository's name does not count.
fn pull_request_command_repository<'a>(
    session_root: &Path,
    tool: &str,
    args: &serde_json::Value,
    candidates: impl Iterator<Item = (&'a str, &'a (String, String, String))>,
) -> Option<String> {
    let candidates = candidates.collect::<Vec<_>>();
    fn unquote(text: &str) -> &str {
        text.trim_matches(|c| c == '"' || c == '\'')
    }
    let session_root = session_root.to_string_lossy();
    let session_root = session_root.trim_end_matches('/');
    let directory_repository = |path: &str| {
        let path = unquote(path);
        let below_root = match path.strip_prefix(session_root) {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => rest,
            _ if path.starts_with('/') => return None,
            _ => path,
        };
        let first = below_root
            .split('/')
            .find(|component| !matches!(*component, "" | "." | ".."))?;
        candidates
            .iter()
            .find(|(name, _)| *name == first)
            .map(|(name, _)| (*name).to_string())
    };
    let mut changed_directory = None;
    let mut git_directory = None;
    for command in shell_command_values(tool, args) {
        let tokens = command
            .split(|c: char| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')'))
            .filter(|token| !token.is_empty())
            .collect::<Vec<_>>();
        for (index, token) in tokens.iter().enumerate() {
            let next = tokens.get(index + 1).copied().unwrap_or_default();
            let explicit = match *token {
                "--repo" | "-R" => Some(next),
                _ => token.strip_prefix("--repo="),
            };
            if let Some(explicit) = explicit.map(unquote)
                && let Some((name, _)) = candidates.iter().find(|(_, (_, owner, repo))| {
                    explicit.eq_ignore_ascii_case(&format!("{owner}/{repo}"))
                })
            {
                return Some((*name).to_string());
            }
            match *token {
                "cd" | "pushd" => {
                    if let Some(name) = directory_repository(next) {
                        changed_directory = Some(name);
                    }
                }
                "-C" => {
                    if let Some(name) = directory_repository(next) {
                        git_directory = Some(name);
                    }
                }
                _ => {}
            }
        }
    }
    changed_directory.or(git_directory).or_else(|| {
        [
            "cwd",
            "workdir",
            "working_directory",
            "working_dir",
            "directory",
        ]
        .iter()
        .filter_map(|key| args.get(*key).and_then(serde_json::Value::as_str))
        .find_map(directory_repository)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_calls_name_the_repositories_they_touch() {
        let root = Path::new("/root/se_1");
        let names =
            |tool: &str, args: serde_json::Value| referenced_repository_names(root, tool, &args);
        let shell = |command: &str| names("shell", serde_json::json!({ "command": command }));

        assert_eq!(
            names(
                "read_file",
                serde_json::json!({ "path": "alpha/src/lib.rs" })
            ),
            ["alpha"]
        );
        assert_eq!(
            names(
                "write_file",
                serde_json::json!({ "path": "./site.io/index.html" })
            ),
            ["site.io"]
        );
        assert_eq!(
            names(
                "grep",
                serde_json::json!({ "pattern": "x", "path": "/root/se_1/alpha/src" })
            ),
            ["alpha"]
        );
        assert_eq!(
            names(
                "search",
                serde_json::json!({ "query": "x", "repo": "alpha/" })
            ),
            ["alpha"]
        );
        // Edit scripts name their files in section headers.
        assert_eq!(
            names(
                "hashline_edit",
                serde_json::json!({ "input": "[alpha/a.rs#1a2b]\nPUT 1.=1:\n+x\n[beta/b.rs#3c4d]\nREM" })
            ),
            ["alpha", "beta"]
        );
        assert_eq!(
            names(
                "apply_patch",
                serde_json::json!({ "input": "*** Begin Patch\n*** Update File: alpha/a.rs\n*** End Patch" })
            ),
            ["alpha"]
        );
        // In a command: where it goes, and the paths it names.
        assert_eq!(shell("cd alpha && cargo test"), ["alpha"]);
        assert_eq!(shell("git -C site.io log --oneline"), ["site.io"]);
        assert_eq!(
            shell("cat alpha/README.md && cargo build --manifest-path=beta/Cargo.toml"),
            ["alpha", "beta"]
        );
        // A bare word is not a path, an option is not one, and neither is
        // anything outside the session root.
        // A redirection glued to its target still names it.
        assert_eq!(shell("echo x >beta/out.txt"), ["beta"]);
        assert_eq!(
            shell("sort <alpha/in.txt 2>beta/err.txt"),
            ["alpha", "beta"]
        );
        assert!(shell("git commit -m alpha").is_empty());
        assert!(shell("ls -la && echo done").is_empty());
        assert!(names("read_file", serde_json::json!({ "path": "/etc/alpha/x" })).is_empty());
        assert!(names("read_file", serde_json::json!({ "path": "../alpha/x" })).is_empty());
        // What an edit writes is content, whatever paths it mentions.
        assert_eq!(
            names(
                "apply_patch",
                serde_json::json!({
                    "input": "*** Begin Patch\n*** Update File: alpha/README.md\n+See beta/src for details\n*** End Patch"
                })
            ),
            ["alpha"]
        );
        // Another MCP server's arguments are not interpreted.
        assert!(
            names(
                "mcp__files__read",
                serde_json::json!({ "path": "alpha/src/lib.rs" })
            )
            .is_empty()
        );
    }

    #[test]
    fn pull_request_commands_name_their_repository() {
        let alpha = (
            "github.com".to_string(),
            "acme".to_string(),
            "alpha".to_string(),
        );
        let site = (
            "github.com".to_string(),
            "acme".to_string(),
            "site.io".to_string(),
        );
        let candidates = || [("alpha", &alpha), ("site.io", &site)].into_iter();
        let shell = |command: &str| serde_json::json!({ "command": command });
        let target = |args: serde_json::Value| {
            pull_request_command_repository(Path::new("/root/se_1"), "shell", &args, candidates())
        };

        assert_eq!(
            target(shell("cd alpha && gh pr create --fill")).as_deref(),
            Some("alpha")
        );
        assert_eq!(
            target(shell("cd ./site.io/deploy; gh pr create")).as_deref(),
            Some("site.io")
        );
        assert_eq!(
            target(shell("git -C site.io push && gh pr create -R acme/site.io")).as_deref(),
            Some("site.io")
        );
        assert_eq!(
            target(shell("gh pr create --repo=ACME/alpha --fill")).as_deref(),
            Some("alpha")
        );
        assert_eq!(
            target(serde_json::json!({ "command": "gh pr create", "cwd": "/root/se_1/alpha" }))
                .as_deref(),
            Some("alpha")
        );
        // The directory the command ends up in decides, an explicit
        // repository overrides it, and an unnamed repository is not guessed.
        assert_eq!(
            target(shell("cd alpha && make && cd ../site.io && gh pr create")).as_deref(),
            Some("site.io")
        );
        assert_eq!(
            target(shell("cd alpha && gh pr create -R acme/site.io")).as_deref(),
            Some("site.io")
        );
        assert_eq!(target(shell("gh pr create --fill")), None);
        assert_eq!(target(shell("cd alphabet && gh pr create")), None);
        // A directory is in the repository whose worktree holds it, even
        // when a deeper directory is named like another repository.
        assert_eq!(
            target(shell("cd site.io/alpha && gh pr create --fill")).as_deref(),
            Some("site.io")
        );
        assert_eq!(
            target(serde_json::json!({
                "command": "gh pr create",
                "cwd": "/root/se_1/site.io/alpha"
            }))
            .as_deref(),
            Some("site.io")
        );
        assert_eq!(
            target(serde_json::json!({ "command": "gh pr create", "cwd": "/srv/alpha/build" })),
            None
        );
    }
}
