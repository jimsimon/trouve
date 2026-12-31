//! Clone a repository into the workspace directory (ADR 0059).
//!
//! This is the one sanctioned write outside a session root. It only ever
//! creates a new immediate child of the workspace directory, never touches
//! an existing checkout, and accepts network sources only.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolResult};

/// Clone `source` into `<workspace_dir>/<name>` and return the directory
/// name. `name` defaults to the one the source implies. `github_tokens` are
/// `(host, token)` pairs of signed-in accounts; an HTTPS source on one of
/// those hosts is cloned with that account, everything else with the
/// machine's own git credentials.
pub(super) fn clone_into_workspace(
    workspace_dir: &Path,
    source: &str,
    name: Option<&str>,
    github_tokens: &[(String, String)],
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String, String> {
    let source =
        crate::workspace::clone_source(source, crate::workspace::prefers_ssh(workspace_dir))?;
    let name = name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&source.default_name)
        .to_string();
    if !crate::workspace::is_valid_repository_name(&name) {
        return Err(format!("invalid repository directory name: {name:?}"));
    }
    let workspace_dir = workspace_dir
        .canonicalize()
        .map_err(|error| format!("resolving workspace directory: {error}"))?;
    if !workspace_dir.is_dir() {
        return Err(format!(
            "workspace directory {} is not a directory",
            workspace_dir.display()
        ));
    }
    let destination: PathBuf = workspace_dir.join(&name);
    if destination.symlink_metadata().is_ok() {
        return Err(format!(
            "{name} already exists in the workspace directory; attach it instead of cloning"
        ));
    }
    let authorization = source.https_host.as_deref().and_then(|host| {
        github_tokens
            .iter()
            .find(|(token_host, _)| token_host.eq_ignore_ascii_case(host))
            .map(|(token_host, token)| (token_host.as_str(), token.as_str()))
    });
    // Clone into a hidden sibling and move it into place: a name with a
    // leading dot is never listed as a repository, so a clone that fails,
    // is cancelled, or is killed half-way leaves nothing attachable behind
    // and the name free for the next attempt.
    //
    // The staging directory is created here, and creating fails if the path
    // exists: whatever is removed on failure is this call's own, never
    // something a previous process left under the same name.
    let staging = workspace_dir.join(format!(
        ".trouve-clone-{name}-{}-{}",
        std::process::id(),
        CLONE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir(&staging)
        .map_err(|error| format!("reserving a staging directory for the clone: {error}"))?;
    let cloned = crate::git::clone_repository(&source.url, &staging, authorization, cancel)
        .map_err(|error| format!("{error:#}"))
        .and_then(|()| {
            std::fs::rename(&staging, &destination)
                .map_err(|error| format!("moving the clone into place as {name}: {error}"))
        });
    if cloned.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    cloned.map(|()| name)
}

static CLONE_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub struct CloneRepository;

#[async_trait::async_trait]
impl Tool for CloneRepository {
    fn name(&self) -> &'static str {
        "clone_repository"
    }

    fn description(&self) -> &'static str {
        "Clone a git repository into the workspace directory so chats can work on it. \
         Creates a new directory there and never changes an existing checkout. Accepts an \
         https://, ssh://, or git@host:path URL, or a GitHub owner/name. After cloning, \
         call attach_repository with the returned name to work on it in this chat."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "Clone URL (https://, ssh://, git@host:path) or GitHub owner/name."
                },
                "name": {
                    "type": "string",
                    "description": "Directory name in the workspace directory. Default: derived from the URL."
                }
            },
            "required": ["url"]
        })
    }

    fn mutates(&self) -> bool {
        true
    }

    async fn run(&self, ctx: &ToolCtx, args: &Value) -> ToolResult {
        // Only a chat in the workspace directory has somewhere to clone to.
        let (Some(_), Some(workspace_dir)) = (&ctx.repository_mounts, ctx.workspace_root.clone())
        else {
            return ToolResult::error(
                "clone_repository is only available to chats in the workspace directory",
            );
        };
        let Some(url) = args.get("url").and_then(Value::as_str).map(str::to_owned) else {
            return ToolResult::error("missing required argument: url");
        };
        let name = args.get("name").and_then(Value::as_str).map(str::to_owned);
        let cancel = ctx.cancel.clone();
        let cloned = tokio::task::spawn_blocking(move || {
            // Outside the engine there is no signed-in account to use; the
            // engine serves this tool itself and supplies one.
            clone_into_workspace(&workspace_dir, &url, name.as_deref(), &[], &cancel)
        })
        .await
        .unwrap_or_else(|error| Err(format!("clone worker failed: {error}")));
        match cloned {
            Ok(name) => ToolResult::ok(json!({
                "name": name,
                "next": format!("call attach_repository with name {name:?} to work on it")
            })),
            Err(error) => ToolResult::error(error),
        }
    }
}
