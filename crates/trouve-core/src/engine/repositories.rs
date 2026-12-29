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
    /// Serialize git operations that touch one repository's shared state
    /// (fetch, `worktree add`, branch creation) across every session, so
    /// concurrent chats attaching the same repository do not race.
    fn repository_git_lock(&self, repository: &Path) -> Arc<tokio::sync::Mutex<()>> {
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

        for name in &req.repositories {
            self.attach_session_repository(
                &session_id,
                AttachRepositoryRequest {
                    name: name.clone(),
                    base_ref: None,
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
        self.get_session(&session_id)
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
        if let Some(existing) = self
            .store
            .session_mounts(session_id)?
            .iter()
            .find(|mount| mount.mount_path == name)
        {
            return Ok(session_repository(existing));
        }
        let repository_lock = self.repository_git_lock(&repository);
        let _repository = repository_lock.lock().await;

        let worktree = PathBuf::from(&session.worktree_path).join(name);
        let checkpoint_id = new_id("cp");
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
            let mut commits = self.store.current_checkpoint_commits(session_id)?;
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
                // Intentionally synchronous and immediately after commit.
                creation.mark_durable();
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
        self.refresh_tool_repository_mounts(session_id)?;
        if self.index_hooks {
            crate::tools::warm_index_in_background(worktree);
        }
        Ok(attached)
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
        let names = self.session_mount_names_from_store(&session.id)?;
        let mut shared = self.session_mount_names.lock().unwrap();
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
        let shared = self
            .session_mount_names
            .lock()
            .unwrap()
            .get(session_id)
            .cloned();
        if let Some(shared) = shared {
            *shared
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
        Ok([list_repositories_spec(), attach_repository_spec()]
            .into_iter()
            .filter(|spec| personas::tool_allowed(mode, &spec.name))
            .collect())
    }

    /// Serve `list_repositories` and `attach_repository`. Errors become tool
    /// results, never turn failures.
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
            return Ok(serde_json::json!({ "repositories": repositories }));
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
             available in the workspace directory, and `attach_repository` to bring one into \
             this chat before reading or changing its files.\n\
             - Paths are relative to the session root, so they start with the repository name \
             (`<repository>/src/main.rs`). Run git, build, and test commands from inside the \
             repository directory (`cd <repository> && ...`).\n\
             - Files can only be created or changed inside an attached repository.\n\
             - Each repository has its own diff, commits, and pull request; name the \
             repository when a tool asks for one.",
            workspace.path, session.branch
        );
        if include_workspace_instructions {
            for candidate in [
                Path::new(&workspace.path).join("AGENTS.md"),
                Path::new(&workspace.path).join(".agents").join("AGENTS.md"),
            ] {
                if let Some(text) = read_instruction_file(&candidate) {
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

fn read_instruction_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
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
        let text = read_instruction_file(candidate)?;
        let relative = candidate.strip_prefix(worktree).unwrap_or(candidate);
        Some(format!(
            "## Repository instructions (`{name}/{}`)\n\n{text}",
            relative.display()
        ))
    })
    .collect::<Vec<_>>();
    (!sections.is_empty()).then(|| sections.join("\n\n"))
}

/// Spec for the engine-served `list_repositories` tool.
pub fn list_repositories_spec() -> ToolSpec {
    ToolSpec {
        name: "list_repositories".into(),
        description: "List the git repositories in the workspace directory this chat works \
                      across, with each one's remote, branches, README summary, and whether it \
                      is already attached to this chat. Pass `query` to match on name, remote \
                      owner/name, or README text."
            .into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Optional case-insensitive terms; every term must match the repository name, remote, or README summary."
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
                      repository's own instructions. Attach a repository before reading or \
                      changing its files; attaching one that is already attached is a no-op."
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
