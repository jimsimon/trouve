//! The workspace directory: repository discovery and naming (ADR 0059).
//!
//! Repositories are the real directories that are immediate children of the
//! workspace directory and contain a `.git` entry. Symlinked children are
//! ignored so the readable area never exceeds the registered directory. The
//! catalog is derived from the directory on every listing; nothing here is
//! persisted.

use std::path::{Path, PathBuf};

use trouve_protocol::{RepositoryRemote, WorkspaceRepository};

use crate::git;

/// Longest README excerpt kept as a repository description.
const DESCRIPTION_MAX_CHARS: usize = 160;
/// Bytes of a README inspected for its first heading or line.
const README_PREFIX_BYTES: usize = 4096;

/// Whether `name` can identify a repository inside the workspace directory:
/// one ordinary path component that git and the filesystem both accept, and
/// that cannot be mistaken for a hidden or relative entry.
pub fn is_valid_repository_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Absolute path of the repository named `name`, when it is a real directory
/// holding a `.git` entry directly under `workspace_dir`.
pub fn repository_path(workspace_dir: &Path, name: &str) -> Option<PathBuf> {
    if !is_valid_repository_name(name) {
        return None;
    }
    let path = workspace_dir.join(name);
    is_repository_dir(&path).then_some(path)
}

/// A real (non-symlink) directory with a `.git` file or directory in it.
fn is_repository_dir(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
        && path.join(".git").symlink_metadata().is_ok()
}

/// Names of every repository under the workspace directory, sorted. Cheap:
/// one directory listing and one `stat` per child, no git processes.
pub fn repository_names(workspace_dir: &Path) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(workspace_dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if is_valid_repository_name(&name) && is_repository_dir(&entry.path()) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Describe one repository for the catalog. Every git read is best effort: a
/// repository without an `origin` or with a detached HEAD is still listed.
pub fn describe_repository(workspace_dir: &Path, name: &str) -> Option<WorkspaceRepository> {
    let path = repository_path(workspace_dir, name)?;
    let origin_url = git::remote_url(&path, "origin");
    let remote = origin_url
        .as_deref()
        .and_then(crate::github::parse_remote)
        .map(|(host, owner, name)| RepositoryRemote { host, owner, name });
    Some(WorkspaceRepository {
        name: name.to_string(),
        default_branch: git::default_branch(&path),
        current_branch: git::current_branch_name(&path),
        description: readme_description(&path),
        path: path.to_string_lossy().into_owned(),
        // A remote URL can embed a token; it must not reach API clients.
        origin_url: origin_url
            .as_deref()
            .map(crate::github::remote_url_without_credentials),
        remote,
        search_excluded: false,
        index: None,
    })
}

/// Every repository under the workspace directory, sorted by name.
pub fn discover(workspace_dir: &Path) -> std::io::Result<Vec<WorkspaceRepository>> {
    Ok(repository_names(workspace_dir)?
        .iter()
        .filter_map(|name| describe_repository(workspace_dir, name))
        .collect())
}

/// A validated clone source: the URL to hand to git and the directory name
/// it implies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneSource {
    pub url: String,
    pub default_name: String,
    /// Host of an `https://` source, which a signed-in account's token can
    /// authenticate. `None` for SSH sources, which use the machine's keys.
    pub https_host: Option<String>,
}

/// Whether the repositories already in the workspace directory are mostly
/// cloned over SSH. A new clone follows suit, so later fetches and pushes
/// from it authenticate the same way the user's other repositories do.
pub fn prefers_ssh(workspace_dir: &Path) -> bool {
    let (mut ssh, mut https) = (0, 0);
    for name in repository_names(workspace_dir).unwrap_or_default() {
        match git::remote_url(&workspace_dir.join(name), "origin") {
            Some(url) if url.starts_with("https://") || url.starts_with("http://") => https += 1,
            Some(url) if url.starts_with("ssh://") || url.contains('@') => ssh += 1,
            _ => {}
        }
    }
    ssh > https
}

/// Accept only network clone sources: `https://`, `ssh://`, the scp-like
/// `user@host:path`, or a GitHub `owner/name` shorthand. Local paths,
/// `file://`, and helper transports (`ext::`, `fd::`) are refused, so a
/// clone can neither copy an arbitrary host directory into the workspace
/// nor run a transport command. A shorthand expands to SSH when
/// `prefer_ssh`, otherwise to HTTPS.
pub fn clone_source(input: &str, prefer_ssh: bool) -> Result<CloneSource, String> {
    let input = input.trim();
    let allowed_path = |path: &str| {
        !path.is_empty()
            && path
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '~'))
            && !path.split('/').any(|part| part == ".." || part.is_empty())
    };
    let allowed_host = |host: &str| {
        !host.is_empty()
            && !host.starts_with('-')
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '@' | '_'))
    };
    let url = if let Some(rest) = input
        .strip_prefix("https://")
        .or_else(|| input.strip_prefix("ssh://"))
    {
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        if !allowed_host(host) || !allowed_path(path.trim_end_matches('/')) {
            return Err(format!("unsupported clone URL: {input}"));
        }
        input.trim_end_matches('/').to_string()
    } else if let Some((user_host, path)) = input.split_once(':')
        && user_host.contains('@')
        && !user_host.contains('/')
    {
        if !allowed_host(user_host) || !allowed_path(path) {
            return Err(format!("unsupported clone URL: {input}"));
        }
        input.to_string()
    } else if let Some((owner, name)) = input.split_once('/')
        && is_valid_repository_name(owner)
        && is_valid_repository_name(name.trim_end_matches(".git"))
    {
        let name = name.trim_end_matches(".git");
        if prefer_ssh {
            format!("git@github.com:{owner}/{name}.git")
        } else {
            format!("https://github.com/{owner}/{name}.git")
        }
    } else {
        return Err(format!(
            "unsupported clone source {input:?}; pass an https://, ssh://, or git@host:path URL, \
             or a GitHub owner/name"
        ));
    };
    let default_name = url
        .rsplit(['/', ':'])
        .next()
        .unwrap_or_default()
        .trim_end_matches(".git")
        .to_string();
    if !is_valid_repository_name(&default_name) {
        return Err(format!("cannot derive a directory name from {input}"));
    }
    let https_host = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .map(|host| host.rsplit('@').next().unwrap_or(host).to_ascii_lowercase());
    Ok(CloneSource {
        url,
        default_name,
        https_host,
    })
}

/// First heading or non-empty line of the repository's README, bounded.
fn readme_description(repository: &Path) -> Option<String> {
    use std::io::Read as _;

    for candidate in ["README.md", "README", "README.txt", "readme.md"] {
        let path = repository.join(candidate);
        if !path
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_file())
        {
            continue;
        }
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut prefix = Vec::with_capacity(README_PREFIX_BYTES);
        if file
            .take(README_PREFIX_BYTES as u64)
            .read_to_end(&mut prefix)
            .is_err()
        {
            continue;
        }
        let text = String::from_utf8_lossy(&prefix);
        let line = text
            .lines()
            .map(|line| line.trim().trim_start_matches('#').trim())
            // Skip badges, HTML banners, and rules that carry no description.
            .find(|line| {
                !line.is_empty()
                    && !line.starts_with('<')
                    && !line.starts_with("[!")
                    && !line.starts_with("![")
                    && !line.chars().all(|c| matches!(c, '-' | '=' | '*' | '_'))
            })?;
        let description: String = line.chars().take(DESCRIPTION_MAX_CHARS).collect();
        return Some(description);
    }
    None
}

/// Case-insensitive catalog match on the fields a prompt is likely to name:
/// directory name, remote owner/name, and README description. An empty query
/// matches everything.
pub fn matches_query(repository: &WorkspaceRepository, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    let mut haystack = repository.name.to_lowercase();
    if let Some(remote) = &repository.remote {
        haystack.push(' ');
        haystack.push_str(&format!("{}/{}", remote.owner, remote.name).to_lowercase());
    }
    if let Some(description) = &repository.description {
        haystack.push(' ');
        haystack.push_str(&description.to_lowercase());
    }
    query.split_whitespace().all(|term| haystack.contains(term))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        let run = |args: &[&str]| {
            let mut command = std::process::Command::new("git");
            command.arg("-C").arg(path).args(args);
            let output = trouve_process::output(&mut command).unwrap();
            assert!(output.status.success(), "git {args:?} failed");
        };
        run(&["init", "--quiet", "--initial-branch=main"]);
    }

    #[test]
    fn discovers_only_real_immediate_child_repositories() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("git");
        std::fs::create_dir_all(&workspace).unwrap();
        init_repo(&workspace.join("alpha"));
        init_repo(&workspace.join("beta"));
        // Not a repository, a nested repository, a hidden one, and a file.
        std::fs::create_dir_all(workspace.join("notes")).unwrap();
        init_repo(&workspace.join("group").join("nested"));
        init_repo(&workspace.join(".hidden"));
        std::fs::write(workspace.join("stray.txt"), "x").unwrap();
        // A symlink to a repository elsewhere is ignored.
        let outside = tmp.path().join("outside");
        init_repo(&outside);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, workspace.join("linked")).unwrap();

        assert_eq!(
            repository_names(&workspace).unwrap(),
            vec!["alpha".to_string(), "beta".to_string()]
        );
        assert!(repository_path(&workspace, "alpha").is_some());
        assert!(repository_path(&workspace, "linked").is_none());
        assert!(repository_path(&workspace, "group/nested").is_none());
        assert!(repository_path(&workspace, "../outside").is_none());
        assert!(repository_path(&workspace, "notes").is_none());
    }

    #[test]
    fn describes_remote_branch_and_readme() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("git");
        let repo = workspace.join("site");
        init_repo(&repo);
        let mut command = std::process::Command::new("git");
        command.arg("-C").arg(&repo).args([
            "remote",
            "add",
            "origin",
            "git@github.com:Example/Site.git",
        ]);
        assert!(
            trouve_process::output(&mut command)
                .unwrap()
                .status
                .success()
        );
        std::fs::write(
            repo.join("README.md"),
            "<p align=\"center\">banner</p>\n\n# Family site\n\nDeployed weekly.\n",
        )
        .unwrap();

        let described = describe_repository(&workspace, "site").unwrap();
        assert_eq!(described.name, "site");
        assert_eq!(described.current_branch.as_deref(), Some("main"));
        assert_eq!(described.description.as_deref(), Some("Family site"));
        let remote = described.remote.clone().unwrap();
        assert_eq!(
            (
                remote.host.as_str(),
                remote.owner.as_str(),
                remote.name.as_str()
            ),
            ("github.com", "Example", "Site")
        );

        assert!(matches_query(&described, ""));
        assert!(matches_query(&described, "SITE"));
        assert!(matches_query(&described, "example/site"));
        assert!(matches_query(&described, "family"));
        assert!(!matches_query(&described, "family billing"));
    }

    #[test]
    fn clone_sources_are_network_urls_or_github_shorthand() {
        let source = |input: &str| {
            clone_source(input, false).map(|source| (source.url, source.default_name))
        };
        // A shorthand follows the protocol the user's other repositories use,
        // and only an HTTPS source can carry a signed-in account's token.
        let shorthand = clone_source("acme/site.io", true).unwrap();
        assert_eq!(shorthand.url, "git@github.com:acme/site.io.git");
        assert_eq!(shorthand.https_host, None);
        assert_eq!(
            clone_source("https://GitHub.com/acme/site.io", false)
                .unwrap()
                .https_host
                .as_deref(),
            Some("github.com")
        );
        assert_eq!(
            source("acme/site.io").unwrap(),
            (
                "https://github.com/acme/site.io.git".to_string(),
                "site.io".to_string()
            )
        );
        assert_eq!(
            source("git@github.com:acme/widgets.git").unwrap(),
            (
                "git@github.com:acme/widgets.git".to_string(),
                "widgets".to_string()
            )
        );
        assert_eq!(
            source("https://github.com/acme/widgets/").unwrap(),
            (
                "https://github.com/acme/widgets".to_string(),
                "widgets".to_string()
            )
        );
        assert_eq!(
            source("ssh://git@example.com:2222/team/app.git").unwrap().1,
            "app"
        );
        for refused in [
            "",
            "/home/me/.ssh",
            "../other",
            "file:///etc",
            "ext::sh -c id",
            "--upload-pack=id",
            "-oProxyCommand=id@host:x",
            "https://github.com/acme/../secret",
            "https://github.com/acme/widgets;id",
            "git@github.com:acme/widgets --upload-pack=id",
        ] {
            assert!(clone_source(refused, false).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn repository_names_reject_traversal_and_hidden_entries() {
        for name in ["", ".", "..", ".git", "a/b", "a\\b", "-rf", "with space"] {
            assert!(!is_valid_repository_name(name), "{name:?}");
        }
        for name in ["trouve", "simonfamily.io", "open-tcg_store", "A1"] {
            assert!(is_valid_repository_name(name), "{name:?}");
        }
    }
}
