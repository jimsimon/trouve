//! Wire types for the trouve harness protocol.
//!
//! This crate is the single source of truth for everything that crosses the
//! client/server boundary: request/response bodies, the event envelope, and
//! the OpenAPI schema derived from them. It contains **no logic** — see
//! `AGENTS.md` invariant 5.

pub mod events;
pub mod requests;

pub use events::*;
pub use requests::*;

/// Protocol version, independent of crate versions. Bump the minor for
/// additive changes and the major for breaking ones; the OpenAPI snapshot
/// test in `trouve-server` pins the serialized schema to this value.
// 0.2: added modes/diff/files inspection endpoints, GitHub PR endpoints,
// and the session.pr_opened event (all additive).
// 0.3: added provider configuration endpoints, session rename/archive
// (PATCH + session.updated), thread mode/model updates (PATCH +
// thread.updated), workspace branch listing, and context compaction
// events (all additive).
// 0.5: added the interactive question flow — question.requested /
// question.resolved events and POST /v1/questions (additive).
// 0.7: queued prompts — thread.queue_updated event, /v1/threads/{id}/queue
// endpoints, and the `queued` flag on TurnAccepted (all additive).
// 0.8: integrated terminal — POST /v1/sessions/{id}/terminal plus
// /v1/terminals/{id} input/resize/kill/output endpoints (all additive).
// 0.9: install lifecycle — byte progress on CliInstallStatus, cancel
// (DELETE …/install, DELETE …/download) and uninstall (DELETE /v1/clis/{id})
// endpoints, local enable toggle (PUT /v1/local/enabled + LocalStatus
// fields), and POST /v1/local/server/restart (all additive).
// 0.10: prompt attachments — SendMessageRequest.attachments (base64
// uploads), Attachment metadata on user.message events and QueuedPrompt,
// and GET /v1/attachments/{id} serving the stored bytes (all additive).
// 0.11: local model search — GET /v1/local/search?q= returns HuggingFace
// GGUF repos with per-file hardware-fit guidance (additive).
// 0.12: automations — scheduled prompts (CRUD under /v1/automations, run-now
// endpoint, automation.fired server event); each run creates a session and
// sends the prompt (all additive).
// 0.13: GitHub OAuth sign-in — GithubIntegration gains oauth_available and
// new token sources ("oauth", "gh-cli"); POST /v1/providers/github/login
// starts the device flow (all additive).
// 0.14: session activity — Session.active flag and the session.activity
// server event for live "processing a prompt" indicators (all additive).
// 0.15: automation templates — GET /v1/automations/templates returns
// pre-canned automations for common development tasks (additive).
// 0.16: GitHub Enterprise — GithubIntegration.hosts (per-host auth state),
// per-host auth state, POST/DELETE /v1/integrations/github/hosts for
// self-hosted instances, and provider-login ids "github:<host>" (additive).
// 0.17: turn cancellation — POST /v1/threads/{id}/cancel interrupts the
// running turn, and the turn.cancelled event reports it (additive).
// 0.18: per-automation permission_mode; omitted requests default to Ask,
// while Yolo enables explicit unattended execution for that automation.
// 0.19: connectivity — the server.connectivity_changed event and
// ServerInfo.online report internet reachability; while offline
// GET /v1/models lists only models that run without internet (additive).
// 0.20: global default permission mode — AgentPersona.default_permission_mode
// is now optional (absent = global default), GET /v1/providers reports
// default_permission_mode, and PUT /v1/config/default-permission-mode sets it.
// 0.21: global and per-mode default thinking levels — additive fields on
// AgentPersona, UpsertPersonaRequest, ProvidersResponse, and SetDefaultModelRequest.
// 0.22: PR dashboard — PrInfo gains review and comment metadata;
// workspace.pull_requests_updated persists each workspace snapshot, and
// POST /v1/workspaces/{id}/prs/refresh triggers a refresh without returning
// UI state directly.
// 0.23: CreateSessionRequest.fetch_latest chooses whether a session starts
// from the selected local ref or its freshly fetched upstream (additive;
// omitted requests default to fetching).
// 0.24: ProviderInfo.category and KnownProvider.category classify model
// sources as subscription, API, or local independently from authentication
// (additive).
// 0.25: thread-owned todo snapshots — Thread.todos provides initial state
// and thread.todos_updated replaces it on the event stream (additive).
// 0.26: PrInfo gains an optional `mergeable` flag — additive; drives the
// dashboard's merge-conflict pill and its needs-attention grouping.
// 1.0: GitHub becomes OAuth-only and the PR dashboard becomes an
// account-centric, multi-instance feed (breaking route/event replacement),
// and DELETE /v1/workspaces/{id} closes a workspace without deleting its
// sessions while workspace.closed records the state change.
// 1.1: GitHub App-backed code review configuration, repositories, durable
// jobs, code_review.updated events, PR head SHAs, and separate session
// checkout refs (all additive).
// 1.2: reusable built-in/custom reviewer profiles, per-repository reviewer
// selection, and profile snapshots on durable review jobs (all additive).
// 1.3: per-repository reviewer model overrides and inherit/append/replace
// prompt policies (additive).
// 1.4: PrInfo gains GitHub's optional `merge_state_status` so clients can
// distinguish PRs that are ready to merge from open-but-blocked PRs.
// 1.5: reviewer personas gain an optional default thinking level, and
// built-in reviewer model/thinking defaults can be customized (additive).
// 1.6: POST /v1/providers/{id}/login/callback forwards a failed browser
// callback URL to an interactive vendor CLI login (additive).
// 1.7: durable code-review task/output streams, progress and elapsed timing,
// cancellation/retry/full-review actions, incremental review metadata,
// published finding attribution, GitHub Check Run state, filtered history,
// review statistics, and first-party desktop review actions (all additive).
// 1.8: review tasks/persona/model statistics expose provider-capacity wait,
// model/tool elapsed time, token/cache usage, tool-call count, and
// not-applicable persona batches (all additive).
// 1.9: code-review job details expose durable final-editor rejection reasons
// for reviewer candidates that were not selected (additive).
// 1.10: data-driven provider configuration fields, safe endpoint/header/query
// templates, named write-only secrets, and native transport kinds (additive).
// 1.11: code-review job details can omit large retained task content, which
// is available on a new job-scoped task endpoint for lazy loading, and expose
// the snapshot's event cursor so clients can skip redundant history (additive).
// 1.12: failed code-review personas can be retried independently while
// retaining successful reviewer task outputs (additive).
// 1.13: session-naming settings persist the title-model load behavior;
// title-model status/install endpoints and POST /v1/session-title provide
// synchronous model-assisted naming with a deterministic fallback, while
// settings.git_worktrees_updated carries lifecycle snapshots (additive).
// 1.14: cancelling a missing title-model installation returns Not Found,
// matching the managed CLI installation lifecycle (additive).
// 1.15: session-naming settings responses include the corresponding server
// event cursor so clients can order snapshots against SSE replay (additive).
// 1.16: code-review repositories and jobs expose Core/Auto/Thorough persona
// routing, semantic-routing and include/exclude controls, durable per-batch
// routing decisions and their job-scoped event, and router tasks (additive).
// 1.17: code-review repository/job snapshots expose semantic-router model and
// thinking settings; enabled policies require an explicit review model so
// unattended review never relies on the engine's built-in model (additive).
// 1.19: code-review repositories and jobs expose coordinator thinking,
// repository reviewer overrides can select a thinking setting, and canonical
// settings accept fixed token budgets advertised by older models (additive).
// 1.20: session-naming settings expose a persisted session-title compute
// resource policy spanning adaptive, mixed GPU/CPU, GPU-only, and CPU-only
// placement (additive).
// 1.21: the code-review dashboard response includes the server event cursor
// for its snapshot so clients can resume SSE without replaying retained
// code-review update history (additive).
// 1.22: persisted automated code-review total, reviewer, and final-editor
// deadlines; GET/PUT /v1/config/code-review; and the
// settings.code_review_updated replacement-snapshot event (additive).
// 1.23: automated code-review timeout schemas advertise their existing
// positive-seconds constraint (additive).
// 2.0: persona routing becomes persona selection with Manual/Additive/
// Automatic policies; Automatic replaces Thorough's run-everything semantics
// with fully routed selection (breaking).
// 2.1: code-review execution settings expose a persisted, live-updatable
// maximum number of concurrently running review jobs (additive).
// 2.2: code-review concurrency requests remain positive and unbounded on the
// wire, while values above 32 are normalized to the response maximum of 32.
// 2.3: folded thread-view snapshots expose their event cursor so clients can
// open long chats without replaying retained history from cursor zero.
// 2.4: thread-view snapshots expose bounded folded-item pages and backward
// pagination metadata so clients never render the complete transcript eagerly.
// 2.5: oversized session diffs return a stable machine-readable error code.
// 2.6: code-review tasks expose their durable current/last lifecycle stage,
// model start and last-progress timestamps, and incremental task-progress
// events so in-flight and timed-out metrics remain observable (additive).
// 2.7: task-progress snapshots always carry the nullable model-start field so
// clients can clear a previous turn's live timing anchor (additive).
// 2.8: code-review findings expose their durable GitHub inline-publication
// outcome (additive).
// 3.0: Dynamic persona selection delegates solely to the semantic router;
// Automatic always enables it, while Additive retains only its baseline and
// configured inclusions before optional semantic additions (breaking).
// 3.1: transactionally derived session summaries, snapshot endpoint,
// session.summary_updated durable server events, and session.recovered
// restart reconciliation (additive).
// 3.2: transactionally derived session.notification edges preserve the native
// background completion/failure/approval/question notification category and
// optional compact detail without per-thread background streams (additive).
// 3.3: folded tool-call items expose server-measured execution duration so
// clients do not depend on incomplete provider result metadata (additive).
// 3.4: folded thread snapshots retain context-compaction boundaries and
// their running/completed/failed lifecycle as top-level transcript items
// (additive).
// 3.5: automations persist an optional thinking level and apply it to every
// fresh thread they create (additive).
// 3.6: turn usage exposes the most recent request's authoritative context
// size and a durable live replacement event so clients do not infer context
// utilization from aggregate or provider-specific billing counters
// (additive).
// 3.7: queued-prompt edits can retain/remove existing stored attachments
// and append new attachment uploads without re-uploading unchanged files
// (additive).
// 3.8: GET /v1/server-projection bootstraps account PR snapshots, durable
// session-to-PR associations, and session-naming settings at a server cursor
// so clients no longer replay the complete server event log on startup
// (additive).
// 3.9: failed provider-owned context compactions emit an explicit terminal
// lifecycle edge so clients can clear compaction state immediately (additive).
// 3.10: POST /v1/queue/{id}/dispatch atomically prioritizes one queued prompt,
// interrupts an active turn, and resumes with that selected prompt (additive).
// 3.11: turn.started and folded thread snapshots expose the effective
// thinking level selected for each turn (additive).
// 3.12: completed folded turns retain their checkpoint id, and checkpoint-
// targeted restore/fork endpoints make turn-boundary actions explicit
// (additive).
// 3.13: session-naming settings can opt new sessions into title-derived
// branch names; compact short-id branch names are otherwise the default
// (additive).
// 3.14: assistant.thinking_completed preserves provider-owned thinking-item
// boundaries even when no ordinary output event immediately follows
// (additive).
// 3.15: selected session pull requests expose lazy full-page collaboration
// detail and typed actions for conversation, reviews, metadata, state,
// merging, merge queues, auto-merge, and native PR stacks (additive).
// 3.16: PR collaboration actions gain bot review requests, pending-review
// management, review dismissal, and per-file viewed state (additive).
// 3.17: selected PR files expose lazy, bounded before/after diff content so
// large pull requests never require downloading one aggregate patch.
// 3.18: session diff metadata and selected-file patches can be loaded
// independently, so large worktrees no longer cross the protocol as one diff.
// 3.19: selected PR detail can be requested by tab section, and exposes the
// immutable base SHA so cached file lists can load content without another
// changed-files query (additive).
// 3.20: account PR refreshes accept an optional force flag so automatic
// clients can share a server-side freshness window without weakening the
// explicit user refresh action (additive).
// 3.21: steerable turns advertise their capability, POST
// /v1/threads/{id}/steer adds input to an active vendor turn, and the durable
// turn.steered event/folded item preserves that input in the turn rail
// (additive).
// 3.22: tool.completed optionally carries monotonic executor-only duration,
// allowing clients to distinguish actual tool work from event-log queueing,
// persistence, scheduling, and post-processing latency (additive).
// 3.23: historical tool calls can defer their complete arguments/results to
// a lazy detail endpoint while thread snapshots retain bounded presentation
// data (additive).
// 3.24: folded thread history includes durable TODO lifecycle entries so
// clients can render started, completed, cancelled, and skipped TODO rail
// nodes while retaining the latest TODO snapshot (additive).
// 3.25: folded turn state distinguishes a started turn waiting for scheduler
// capacity from one actively running its provider (additive).
// 3.26: parent turns expose durable, linked subagent transcript nodes with an
// optional originating tool-call id (additive).
// 3.27: threads expose an optional durable navigation title and creation can
// seed it without a follow-up mutation (additive).
// 3.28: compact durable per-thread status snapshots and replacement events
// keep every conversation tab's activity/attention outcome live (additive).
// 3.29: GET /v1/threads/{id}/subagents exposes every durable child transcript
// independently of paginated parent chat history (additive).
// 3.30: ThreadStatus exposes optional latest-turn start/completion timestamps
// so compact background-thread lists can show live and terminal durations.
// 3.31: MCP server projections expose persistent enablement and a narrow
// settings mutation can enable or disable an existing definition (additive).
// 3.32: folded history pages can opt into expanding backward to a complete
// turn boundary so prepending history never mutates the oldest already-rendered
// turn (additive).
// 3.33: queued turn acceptance can include the newly persisted prompt row so
// clients can mutate its durable id without waiting for event-stream delivery
// (additive).
// 3.34: GET /v1/models/refresh resolves live account and vendor-CLI model
// availability separately from the instant static GET /v1/models snapshot
// (additive).
// 3.35: GET /v1/threads/{id}/subagents accepts recursive=true so parent
// overviews can include active nested collaborator descendants (additive).
// 3.36: thread projections include their optional direct parent id so clients
// can render durable collaborator hierarchies without reconstructing them
// from paged transcript events (additive).
// 4.0: acknowledge that the 3.25/3.26 closed-enum additions were breaking for
// generated clients. Clients now require an exact protocol version instead of
// assuming that every newer same-major schema is forward-compatible.
// 5.0: terminal output streams announce their absolute replay start with a
// named, id-less `replay-start` SSE event before replay and live output;
// approval and question resolution require the owning thread to prevent
// vendor-local id collisions and delayed-response ambiguity.
// 5.1: GitHub endpoints report OAuth credentials that need renewed scopes as
// an explicit authentication-required error instead of an internal failure.
// 5.2: assistant.progress / assistant.progress_completed events and folded
// Progress thread items distinguish authored agent updates from reasoning.
// 5.3: account GitHub projections include recently closed, unmerged pull
// requests so session navigators can render their terminal PR state.
// 6.0: interactive and code-review personas become one Persona catalog;
// AgentPersona/PersonaInfo and /v1/personas replace the former split names.
// 6.1: code-review findings and candidate rejections expose confidence
// alongside severity, plus an explicit publication-policy suppression outcome
// for confirmed findings retained internally but not posted (additive).
// 7.0: code-review findings and rejected candidates require a separately
// generated one-line title instead of deriving presentation from body text
// (breaking).
// 7.1: PUT /v1/config/defaults atomically replaces the global model,
// thinking level, and permission mode used by new threads (additive).
// 7.2: code-review jobs expose the immutable incremental watermark separately
// from the effective diff base selected after ancestry checks (additive).
// 7.3: personas declare whether they are general or code-review personas.
// 7.4: repository review updates document retryable 409 conflicts (additive).
// 7.5: thread-view snapshots identify active-turn cumulative usage separately
// from the latest valid usage measurement (additive).
// 7.6: thread-view snapshot last_usage is the last completed turn, while
// active_usage exclusively carries cumulative usage for a running turn.
// 7.7: code-review findings expose structured evidence, revision origin,
// durable root-cause theme membership, and immutable resolution provenance;
// review details, PR projections, and statistics expose recurrence and churn
// controls (additive).
// 7.8: running turns expose an additive phase event/snapshot field, and
// session title updates accept an expected persisted title for atomic
// background upgrades (additive).
// 7.9: session creation accepts an additive idempotency key so clients can
// safely retry when a committed response is lost.
// 7.10: code-review findings identify verified RIGHT-side anchors outside the
// pull-request diff so clients can distinguish review-level comments.
// 7.11: a failed or cancelled final review editor can be retried independently,
// retaining successful reviewer task outputs (additive).
// 7.12: code-review jobs expose the server-authoritative final-editor retry
// capability derived from their latest durable task attempts (additive).
// 7.13: workspace branch listings expose the origin remote's default branch
// for session base selection (additive).
// 7.14: code-review details expose reviewer candidates left unresolved after
// final-editor repair so clients can represent incomplete reviews (additive).
// 7.15: code-review jobs expose the PR-wide open-finding count captured after
// publication so a clean incremental round cannot hide older findings.
// 7.16: findings gate in two tiers — `open_issue_count` counts only blocking
// findings while `advisory_open_issue_count` tracks recorded advisory debt
// that no longer posts to GitHub or blocks the check; the check run reports
// success only when the newest published round also covered the full branch;
// jobs and repositories carry the implementation-analyst model/thinking
// configuration and tasks gain the `analyst` role.
// 7.17 was reserved for an in-flight branch and never released; skipped.
// 7.18: review stats expose the finding-thread auto-resolve backlog
// (additive).
// 7.19: queued prompts, user-message events, and thread-view user items gained
// an explicit `background` flag for server-dispatched attach turns. The event
// field remains for replay compatibility but was superseded in 7.27.
// 7.20: finding evidence carries the coordinator's verification record —
// anchor quote with a server-derived match verdict, execution-path
// verification grade, and counterexample search — from which finding
// confidence is now derived (additive).
// 7.21: session and thread usage summaries include per-model token, turn,
// and estimated-cost aggregates (additive).
// 7.22: finding evidence carries the coordinator's causation claim
// (`change_causation`) with mechanically verified causal waypoints and a
// server-derived `change_scope` verdict; only scope-verified findings block
// the review (additive).
// 7.23: workspace list entries expose additive repository identity so clients
// can distinguish repository grouping from workspace grouping.
// 7.24: turns emit an additive provider-admission marker with explicit
// cooldown wait telemetry; the former capacity marker remains replay-only.
// 7.25: model catalogs advertise schema-driven scalar options, and threads,
// prompts, sessions, and automations accept and persist validated option maps
// for the selected model (additive).
// 7.26: PUT /v1/automations/{id}/enabled changes automation scheduling without
// replacing a concurrently edited definition (additive).
// 7.27: `turn.background_activity` distinguishes server-dispatched autonomous
// activity from user-authored `user.message` events (additive).
// 7.28: `session.pr_mentioned` associates pull request browser URLs appearing
// in durable user-visible chat without claiming session branch ownership.
// 7.29: assistant thinking lifecycle events and folded snapshots carry an
// optional provider-owned identity. Legacy no-id events retain inferred tool
// boundaries while identity-aware reasoning can span interleaved tools, and
// delayed deltas append to the correct lifecycle within an older turn.
// 7.30: chat mentions no longer create session PR associations; the legacy
// session.pr_mentioned event remains replay-only.
// 7.31: assistant.artifacts events and folded artifact items expose durable
// model/tool-produced files without embedding media bytes in the event log.
// 8.0: new code reviews always cover the complete pull-request branch at the
// exact head. Manual requests no longer select a scope, and new jobs omit
// incremental watermarks and raw coverage markers. Historical rows may still
// expose their legacy scope and review base for compatibility; derived pending
// and exhausted states describe their bounded full-branch migration (breaking).
// 8.1: findings below the blocking bar are recorded with the `advisory`
// status instead of `open`, and finding evidence exposes `anchor_line_claimed`
// (and `line_claimed` on causal waypoints) when the server re-anchored the
// coordinator's line to its quoted source (additive).
// 8.2: the legacy /v1/clis lifecycle also manages non-CLI agent runtimes;
// Cursor's managed artifact is its standalone Agent SDK Bridge.
// 8.3: CLI install status can expose a non-fatal durability warning after an
// atomically committed runtime activation (additive).
// 9.0: asynchronous provider-backed session/thread naming replaces the
// dedicated local title model, heuristic titles, pre-creation title-derived
// branches, and the session-title endpoint; model catalogs advertise image
// input support so naming-model selection can identify text-only models
// (breaking).
// 9.1: sessions and threads can request transcript-derived title suggestions
// for manual rename recovery (additive).
// 9.2: code-review findings expose their GitHub thread auto-resolve state
// (`thread_collapse`), the collapse backlog reports failing/abandoned entries
// with the latest error, and GitHub App status reports
// `contents_write_configured` (additive).
// 9.3: code-review repositories, reviewer overrides, and job snapshots carry
// validated per-role `model_options` maps (for example `fast`) alongside the
// legacy thinking-level shorthands (additive).
// 9.4: a turn that spawned subagents stays open in the
// `waiting_for_subagents` phase until they finish, then folds their results
// back into the same turn before `turn.completed` (additive).
// 9.5: open code-review findings carried across rounds expose the latest
// round's `carried_verdict` — the coordinator's reason the current head still
// exhibits the issue (additive).
// 9.6: model catalogs expose provider-neutral `auto/<model>` entries alongside
// concrete provider pins, provider preference writes and cold-start projection
// are versioned, sticky route selection is durable, and turns emit their
// selected route (additive).
// 9.7: threads expose the sticky `route` their automatic model last completed
// on so clients can attribute usage before replaying the transcript
// (additive).
// 9.8: downloaded model catalog — the server no longer bundles models.dev;
// ServerInfo.catalog_available and the server.model_catalog_changed event
// report whether the public catalog has been downloaded, and vendor-backed
// providers (Codex, Cursor) refresh their rosters from their CLIs (additive).
// 9.9: automatic model routes accept in-flight steering when the selected
// route's provider supports it; `model.route_selected.supports_steering`
// replaces the turn's initial capability on every route selection and
// failover (additive).
// 9.10: personas carry `default_model_options` (for example `fast`) that seed
// threads and reviewer runs started with them, and automatic model entries
// keep an option when every route accepts the same values even if vendors
// word its title or description differently (additive).
// 9.11: workspaces carry a `kind`; a `directory` workspace is the workspace
// directory whose immediate child repositories are listed by
// `GET /v1/workspaces/{id}/repositories`, with
// `workspace.repositories_changed` announcing changes (additive, ADR 0059).
// 9.12: sessions list their `repositories`; a session in the workspace
// directory attaches repositories on demand (`POST
// /v1/sessions/{id}/repositories`, `session.repository_attached`), and diff,
// file, and pull-request endpoints accept a `repository` selector (additive,
// ADR 0059).
// 9.13: repositories can be detached (`DELETE
// /v1/sessions/{id}/repositories/{name}`, `session.repository_detached`);
// pull-request endpoints accept a `repository` selector; the workspace
// directory gains search (`GET /v1/workspaces/{id}/search`), cloning (`POST
// /v1/workspaces/{id}/repositories`), remote listing, and a per-repository
// `search_excluded` setting (additive, ADR 0059).
// 9.14: detaching a repository accepts `discard_ignored` and is refused with
// error code `discard_required` while its worktree holds git-ignored files
// (additive, ADR 0059).
// 9.15: pull requests carry `local_repository`, the workspace-directory
// repository they belong to and an unambiguous `repository` selector
// (additive, ADR 0059).
pub const PROTOCOL_VERSION: &str = "9.15";
pub const EVENT_CURSOR_HEADER: &str = "x-trouve-event-cursor";
pub const ERROR_CODE_SESSION_DIFF_TOO_LARGE: &str = "session_diff_too_large";
/// The request would delete files kept nowhere else and must be repeated with
/// an explicit instruction to discard them.
pub const ERROR_CODE_DISCARD_REQUIRED: &str = "discard_required";
pub const ERROR_CODE_GITHUB_REAUTHENTICATION_REQUIRED: &str = "github_reauthentication_required";

pub type WorkspaceId = String;
pub type SessionId = String;
pub type ThreadId = String;
pub type CallId = String;
pub type CheckpointId = String;
