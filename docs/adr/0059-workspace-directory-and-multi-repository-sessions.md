# ADR 0059: One workspace directory; sessions own a set of repository worktrees

Status: Accepted (2026-12)

Supersedes the workspace definition of
[ADR 0003](0003-worktree-per-session.md). Amends
[ADR 0037](0037-capability-scoped-external-read-roots.md) and the writable set
of the proposed [ADR 0052](0052-owned-os-sandbox-for-shell-commands.md).

Numbered 0059 because two unmerged branches already claim 0058.

## Context

ADR 0003 made a workspace a registered repository and gave every session one
worktree on one branch. Navigation, session creation, checkpoints, diff, the
pull-request tab, instruction discovery, and search all inherited that
one-repository assumption. Requests that span repositories ("change the hosted
review UI's font, publish a release, and deploy it to the site that hosts it")
therefore needed one chat per repository and a human to carry context between
them.

## Decision

### Workspace directory

- A server has **one workspace directory** (for example `~/git`). Repositories
  are the real directories that are its immediate children and contain a
  `.git` entry. Symlinked children are ignored. A repository is identified by
  its directory name.
- `workspaces` rows gain a `kind`: `directory` for the workspace directory and
  `repository` for a single repository root. `workspace_id` remains internal
  plumbing on sessions, automations, and events. At most one open `directory`
  workspace exists.
- The repository catalog is a derived projection of the directory, not stored
  state. Clients refetch it when a server-scope change event arrives.
- `repository` workspaces remain permanently: the code-review service's managed
  clones are single-repository by nature, and repositories registered before
  this ADR that live outside the workspace directory stay usable for their
  existing sessions but accept no new ones.
- Folding is presentation, not migration. A `repository` workspace whose
  folder is a child of the workspace directory keeps its rows and sessions
  unchanged; clients list its chats under the workspace directory and start
  every new chat there. Rewriting those sessions' workspace would also change
  where their instructions, personas, and MCP configuration are read from.

### Session root and mounts

- A session owns a **session root** directory and a set of **mounts**. Each
  mount is a linked git worktree of one repository, placed at
  `<session root>/<repository name>/` on the session's branch name. The same
  branch name is used in every attached repository.
- A single-repository session is one mount at path `""`: the session root is
  the worktree. Every pre-existing session is backfilled into that shape, so
  the engine has one code path.
- Repositories are attached on demand; a new chat in the workspace directory
  starts with no mounts. Attaching is a session-lifecycle operation available
  to every persona, as session creation is. It happens on its own the first
  time a permitted tool call names a path under `<repository>/` or a command
  runs `cd <repository>`; a call that is denied attaches nothing. When that
  call would change something and the repository has instructions, it is
  answered with them and not run, so the model reads them before it changes
  anything there. The explicit tool remains for choosing a base branch.
- A repository a chat has attached but never changed follows its base
  branch: at the start of a turn it is fast-forwarded, and the chat's
  history is moved with it, since such a repository has one state at every
  point of that history. Once the chat edits or commits there it stays put.
  Nothing moves while another turn or a background job of the chat is
  running, or where it would overwrite a file git ignores. A turn waits a
  few seconds for this at most, then starts on the worktrees as they are.
- The session root is the confinement root for tools, the shell working
  directory, and vendor agent working directory. File-mutation tools reject
  paths that are not inside a mount, so every change the agent makes through
  them is visible in a repository diff. Shell commands may still write at the
  session root; such files are not checkpointed.
- The per-session mutation lane (ADRs 0030 and 0034) covers all of a session's
  mounts. Git operations that touch a repository's shared state (fetch,
  `worktree add`, branch rename) additionally serialize on a lock keyed by that
  repository's common git directory, so concurrent chats on one repository do
  not race.

- Detaching a repository removes its worktree from the session root after
  snapshotting its work into a checkpoint. The session branch and that
  snapshot stay in the repository, so attaching the repository again restores
  both. Files git ignores are in no snapshot, so a detach is refused while
  the worktree holds any unless the caller says to discard them. It is also
  refused while the session has an active turn or running background jobs.
  Detaching is the user's action: agents have no tool for it, and a
  repository the user detached is not attached again automatically.
- Deleting a chat deletes its branch in every repository where the branch
  holds no commit of its own; a branch with commits found nowhere else is
  kept.
- A title-derived branch rename applies to every attached repository. Each
  rename is idempotent, so a partially applied rename completes on replay; a
  detached repository's branch is renamed when it is attached again.

### Pull requests

- Pull requests belong to one repository. Listing covers every attached
  repository, and only those; mutations name one when several are attached.
  A pull request carries the local name of its repository, which is what
  ties it to an attached repository and what a client selects it by.
- The Changes diff compares a repository with the commit the chat's branch
  left its base at, not with the base's moving tip.
- A pull-request-creating tool call is matched to an attached repository by
  the repository it names or, failing that, the repository directory the
  command runs in. A call that names none still runs; it is simply not
  recorded as the session's pull request.

### Checkpoints

- A checkpoint is a set of `(mount, commit)` pairs. Snapshots are taken per
  dirty mount under the existing exclusive permit and recorded in one database
  transaction; a crash before that transaction leaves only orphan refs, which
  ADR 0003's design already tolerates.
- Restoring to a checkpoint that predates a mount's attachment resets that
  mount to its attach baseline. Fork and `spawn_session` fork every mount at
  its checkpoint commit.
- A mount's attach baseline and detach snapshot are recorded on the mount,
  each with the checkpoint id that anchors it in git. Undo history is
  truncated when work continues after an undo, and both must outlive that.
- A mount is snapshotted when its worktree is dirty or its HEAD has moved off
  its previous snapshot, so a repository the agent committed in is recorded
  at the commit.

### Cloning

- Cloning is the one sanctioned write outside a session root. It goes through
  `ToolExecutor`, requires approval, and may only create a new immediate child
  of the workspace directory. It never modifies an existing checkout.
- An HTTPS clone from a host the user is signed in to authenticates with that
  account. The token is passed to the one git process as a host-scoped header
  in its environment and is never written to the clone. Later fetches and
  pushes use the machine's own git credentials, as they do for every other
  session, so an `owner/name` shorthand follows the protocol the directory's
  existing repositories use.

### Search and confidentiality

- Every repository in the workspace directory is indexed eagerly, and a
  workspace-scope search covers all of them; there is no per-query budget.
  Measured on the maintainer's workspace (8 repositories, 33k chunks), a
  revalidate-and-search pass over every repository took 79 ms in parallel.
- Repositories are ordered by the best raw semantic similarity between the
  query and each index, which is comparable across indexes built with the
  same model; rank scores are not. The response returns the most relevant
  repositories and names every repository searched.
- Workspace-scope search reads the user's checkouts, including uncommitted
  work, and returns bounded snippets. Registering the workspace directory is
  therefore a confidentiality grant for every repository under it. A
  per-repository "exclude from search" setting is the control; excluding a
  repository also drops its index from memory.
- A repository that is not cloned is outside local search. The agent's
  discovery tools fall back to GitHub's code search, scoped to the signed-in
  account and every organization it belongs to, and name the repositories
  that are not cloned when that finds nothing: GitHub's index is partial, so
  an empty result is never presented as complete.
- Unattached repositories are search-only. Reading a file attaches the
  repository, so the agent works from its own worktree rather than the
  user's checkout.

### Instructions

- Instruction, skill, persona, and MCP discovery layer as: global, then the
  workspace directory, then each attached repository. Unattached repositories
  contribute nothing.

## Consequences

- Chats are decoupled from repositories. Several chats can work across the
  same repositories concurrently, each in its own worktrees.
- Invariant 4 becomes "sessions own a set of worktrees under one session
  root". Mutation paths still never reach the user's checkouts.
- A session has several diffs and may have several pull requests; clients
  group both by repository.
- Attaching a repository changes the system prompt, costing one prompt-cache
  miss per attach.
- Memory and per-query search cost grow linearly with the number of
  repositories. The exclude setting is the only limit until measurements on a
  large workspace justify another.
- Protocol and storage formats change; the protocol version is bumped with the
  phases that alter the wire shape.

## Alternatives rejected

- **Multiple workspace directories.** A task spanning two directories would be
  impossible unless chats could span workspaces, at which point the boundary
  means nothing. The real boundary is the server, which has its own
  filesystem.
- **Nested or symlinked repository discovery.** A fixed one-level layout makes
  identity, clone destination, and the session-root layout unambiguous.
  Symlinks would make the readable area larger than the registered directory.
- **Editing the user's checkouts directly.** Rejected for the reasons in
  ADR 0003; it would also prevent concurrent chats on one repository.
- **A budgeted or lazily indexed workspace search.** Partial coverage has to be
  reported and reasoned about by the model, and measured costs do not require
  it.
