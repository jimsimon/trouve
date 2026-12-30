//! Shell tools: run a command inside the session worktree, either blocking
//! (the classic one-shot) or as a background job the model can poll with
//! `shell_output` and stop with `shell_kill` — dev servers, long builds.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use trouve_agents::process_env::{
    DetachedProcess, ProcessTreeChild, ReleasedSentinel, TerminatedEscapee, spawn_process_tree,
};

use super::{Tool, ToolCtx, ToolResult};

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_CAPTURE_BYTES: usize = 32 * 1024;
/// Background jobs keep more output than the one-shot capture: they live
/// longer and are read incrementally.
const MAX_JOB_BYTES: usize = 1024 * 1024;
/// Hard lifetime cap for a background job; runaway processes die with it.
const MAX_JOB_SECS: u64 = 3600;
const MAX_JOBS: usize = 16;
const CLEANUP_RETRY_DELAY: Duration = Duration::from_millis(50);
/// A cleanup that cannot be acknowledged is retried this many times (each
/// attempt is itself bounded by the process-tree reap timeout) before the
/// call transfers ownership and releases the mutation lane.
const CLEANUP_ACKNOWLEDGEMENT_ATTEMPTS: u32 = 3;
const MAX_PENDING_FOREGROUND_TREES: usize = 16;
const PENDING_REAP_PER_CALL: usize = 4;
/// How long a foreground call waits without stdout/stderr activity after its
/// leader exits. Each new chunk resets the grace period.
const POST_EXIT_PIPE_IDLE_GRACE: Duration = Duration::from_millis(200);
/// Absolute post-exit drain budget. A descendant that continually writes to an
/// inherited pipe cannot retain a foreground tool call indefinitely.
const POST_EXIT_PIPE_DRAIN_LIMIT: Duration = Duration::from_secs(1);
/// Time a released daemon gets to exit after SIGTERM at worktree eviction
/// before it is killed.
const DETACHED_EXIT_GRACE: Duration = Duration::from_secs(2);
const DETACHED_EXIT_POLL: Duration = Duration::from_millis(50);
/// Remembered released daemons (or retained sentinels) above which the record
/// is pruned of daemons that have exited and sentinels nobody holds. Live
/// entries are never dropped: forgetting one would leave a daemon nobody
/// stops at eviction.
const DETACHED_PRUNE_THRESHOLD: usize = 512;
/// Evictions remembered so that a daemon handed over late (its tree finished
/// while the eviction ran) is stopped rather than kept. An eviction stays on
/// record for as long as a call or job started from the worktree is in
/// flight, whatever the record's size; beyond that the record is bounded
/// and the oldest evictions are forgotten first.
const MAX_EVICTED_WORKTREES: usize = 4096;

#[derive(Default)]
struct CleanupController {
    #[cfg(test)]
    injected_failures: AtomicU64,
}

impl CleanupController {
    async fn terminate_and_reap(
        &self,
        child: &Arc<tokio::sync::Mutex<ProcessTreeChild>>,
    ) -> std::io::Result<std::process::ExitStatus> {
        // `try_update` replaces `fetch_update` from Rust 1.95; the workspace MSRV is 1.92.
        #[cfg(test)]
        #[allow(deprecated)]
        if self
            .injected_failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return Err(std::io::Error::other(
                "injected shell process-tree cleanup failure",
            ));
        }
        child.lock().await.terminate_and_reap().await
    }
}

#[derive(Default)]
struct CapturedOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

impl CapturedOutput {
    fn into_string(self) -> (String, bool) {
        (
            String::from_utf8_lossy(&self.bytes).into_owned(),
            self.truncated,
        )
    }
}

/// What a process tree left behind once the part it owned was gone.
#[derive(Clone, Debug, Default)]
struct TreeRemnants {
    /// Daemons that moved to their own session and were released; they keep
    /// running until the session worktree is evicted.
    detached: Vec<DetachedProcess>,
    /// Descendants that left the process group but not the session and were
    /// killed with the tree.
    terminated_escapees: Vec<TerminatedEscapee>,
    /// Daemons released after their worktree was already evicted; they are
    /// being stopped instead of kept.
    stopped_after_eviction: Vec<DetachedProcess>,
}

impl TreeRemnants {
    fn take_from(child: &mut ProcessTreeChild) -> Self {
        Self {
            detached: child.take_detached(),
            terminated_escapees: child.take_terminated_escapees(),
            stopped_after_eviction: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.detached.is_empty()
            && self.terminated_escapees.is_empty()
            && self.stopped_after_eviction.is_empty()
    }

    fn absorb(&mut self, other: Self) {
        merge_detached(&mut self.detached, other.detached);
        merge_detached(
            &mut self.stopped_after_eviction,
            other.stopped_after_eviction,
        );
        for escapee in other.terminated_escapees {
            if !self
                .terminated_escapees
                .iter()
                .any(|known| known.pid == escapee.pid)
            {
                self.terminated_escapees.push(escapee);
            }
        }
    }

    /// Add the structured fields and a human-readable `note` to a tool
    /// result. Nothing is added when there is nothing to report, so the
    /// result of a command that leaves no process behind is unchanged.
    fn annotate(&self, result: &mut Value, cleanup_warning: Option<&str>) {
        let Some(result) = result.as_object_mut() else {
            return;
        };
        let mut note = Vec::new();
        if !self.detached.is_empty() {
            let detached = self.detached.iter().map(|p| (p.pid, p.name.as_str()));
            result.insert("detached".into(), process_list(detached.clone()));
            note.push(format!(
                "Released {} ({}); {} until the session worktree is removed.",
                process_count(self.detached.len(), "detached"),
                describe_processes(detached),
                if self.detached.len() == 1 {
                    "it keeps running"
                } else {
                    "they keep running"
                },
            ));
        }
        if !self.stopped_after_eviction.is_empty() {
            let stopped = self
                .stopped_after_eviction
                .iter()
                .map(|p| (p.pid, p.name.as_str()));
            result.insert(
                "stopped_after_eviction".into(),
                process_list(stopped.clone()),
            );
            note.push(format!(
                "Stopping {} ({}) released after the session worktree was removed.",
                process_count(self.stopped_after_eviction.len(), "detached"),
                describe_processes(stopped),
            ));
        }
        if !self.terminated_escapees.is_empty() {
            let escapees = self
                .terminated_escapees
                .iter()
                .map(|p| (p.pid, p.name.as_str()));
            result.insert("killed_escaped".into(), process_list(escapees.clone()));
            note.push(format!(
                "Killed {} ({}) that left the process group but not the session.",
                process_count(self.terminated_escapees.len(), "escaped"),
                describe_processes(escapees),
            ));
        }
        if let Some(warning) = cleanup_warning {
            result.insert("cleanup_warning".into(), json!(warning));
            note.push(format!("Warning: {warning}."));
        }
        if !note.is_empty() {
            result.insert("note".into(), json!(note.join(" ")));
        }
    }
}

/// Append the processes of `from` that `into` does not already know by
/// `(pid, start_time)`.
fn merge_detached(into: &mut Vec<DetachedProcess>, from: Vec<DetachedProcess>) {
    for process in from {
        let known = into
            .iter()
            .any(|known| known.pid == process.pid && known.start_time == process.start_time);
        if !known {
            into.push(process);
        }
    }
}

fn process_list<'a>(processes: impl Iterator<Item = (i32, &'a str)>) -> Value {
    Value::Array(
        processes
            .map(|(pid, name)| json!({"pid": pid, "name": name}))
            .collect(),
    )
}

fn describe_processes<'a>(processes: impl Iterator<Item = (i32, &'a str)>) -> String {
    processes
        .map(|(pid, name)| format!("{name} pid {pid}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn process_count(count: usize, adjective: &str) -> String {
    let plural = if count == 1 { "" } else { "es" };
    format!("{count} {adjective} process{plural}")
}

/// A daemon released from a shell call. The session worktree that started it
/// owns it now: evicting the worktree terminates it.
struct DetachedEntry {
    process: DetachedProcess,
    worktree: PathBuf,
}

impl DetachedEntry {
    fn new(worktree: &Path, process: &DetachedProcess) -> Self {
        Self {
            process: process.clone(),
            worktree: worktree.to_path_buf(),
        }
    }
}

/// The sentinel of a tree whose daemons were released. Workers they fork
/// later inherit it too, so eviction finds them through it although no
/// record names them.
struct RetainedTree {
    sentinel: ReleasedSentinel,
    worktree: PathBuf,
    /// The daemons released with the sentinel, by name and pid, for logs
    /// and failure reports. The command line that started them is not
    /// recorded anywhere but the caller's own result: it may carry secrets.
    label: String,
}

impl RetainedTree {
    fn new(worktree: &Path, processes: &[DetachedProcess], sentinel: ReleasedSentinel) -> Self {
        Self {
            sentinel,
            worktree: worktree.to_path_buf(),
            label: describe_processes(
                processes
                    .iter()
                    .map(|process| (process.pid, process.name.as_str())),
            ),
        }
    }
}

/// Released daemons, keyed by the worktree whose eviction terminates them.
///
/// A daemon changes hands in [`Self::adopt`], which records it only after
/// checking, under the registry lock, that its worktree is not evicted;
/// [`Self::terminate_worktree`] drains a worktree's daemons and puts the
/// eviction on record under the same lock. A daemon is therefore either in
/// the drained set or adopted after the eviction is on record, in which case
/// it is stopped on the spot. Every call and job holds an [`InFlightCall`]
/// from before its spawn until after its last hand-over, and an eviction
/// stays on record while one is held for its worktree, so a hand-over
/// however late always finds the eviction.
#[derive(Default)]
struct DetachedRegistry {
    state: Mutex<DetachedState>,
}

struct DetachedState {
    entries: Vec<DetachedEntry>,
    /// Sentinels of the trees behind `entries`, by worktree.
    sentinels: Vec<RetainedTree>,
    /// Worktrees already evicted, oldest first. Managed worktree paths carry
    /// their session id and are never reused, so remembering one cannot stop
    /// a later session's daemons.
    evicted: VecDeque<PathBuf>,
    /// Calls and jobs in flight, by worktree: the ones that may still hand
    /// a daemon over.
    in_flight: HashMap<PathBuf, usize>,
    /// Record size above which [`Self::prune`] runs.
    prune_threshold: usize,
    /// Evictions kept beyond the in-flight ones.
    evicted_limit: usize,
}

impl Default for DetachedState {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            sentinels: Vec::new(),
            evicted: VecDeque::new(),
            in_flight: HashMap::new(),
            prune_threshold: DETACHED_PRUNE_THRESHOLD,
            evicted_limit: MAX_EVICTED_WORKTREES,
        }
    }
}

/// A call or job that may still hand daemons over for its worktree. Held
/// from before the spawn until nothing can call [`DetachedRegistry::adopt`]
/// for it any more.
struct InFlightCall {
    registry: Arc<DetachedRegistry>,
    worktree: PathBuf,
}

impl InFlightCall {
    fn begin(registry: &Arc<DetachedRegistry>, worktree: &Path) -> Self {
        let mut state = registry.state.lock().unwrap();
        *state.in_flight.entry(worktree.to_path_buf()).or_insert(0) += 1;
        Self {
            registry: registry.clone(),
            worktree: worktree.to_path_buf(),
        }
    }
}

impl Drop for InFlightCall {
    fn drop(&mut self) {
        let mut state = self.registry.state.lock().unwrap();
        if let Some(count) = state.in_flight.get_mut(&self.worktree) {
            *count -= 1;
            if *count == 0 {
                state.in_flight.remove(&self.worktree);
                state.trim_evictions();
            }
        }
    }
}

impl DetachedRegistry {
    /// Take what `child` released or killed, hand the released daemons to
    /// the registry under `worktree`, and return the remnants for the
    /// caller's own report. Call with the tree's lock held so the hand-over
    /// is atomic with respect to eviction. Daemons released for a worktree
    /// that is already evicted are stopped in the background instead of
    /// kept, and reported as such.
    fn adopt(&self, worktree: &Path, child: &mut ProcessTreeChild) -> TreeRemnants {
        let mut remnants = TreeRemnants::take_from(child);
        if remnants.detached.is_empty() {
            return remnants;
        }
        let sentinel = child.release_sentinel();
        let mut state = self.state.lock().unwrap();
        if !state.evicted.iter().any(|evicted| evicted == worktree) {
            state.register(worktree, &remnants.detached, sentinel);
            return remnants;
        }
        drop(state);
        remnants.stopped_after_eviction = std::mem::take(&mut remnants.detached);
        let late: Vec<DetachedEntry> = remnants
            .stopped_after_eviction
            .iter()
            .map(|process| DetachedEntry::new(worktree, process))
            .collect();
        let late_trees: Vec<RetainedTree> = sentinel
            .map(|sentinel| RetainedTree::new(worktree, &remnants.stopped_after_eviction, sentinel))
            .into_iter()
            .collect();
        for entry in &late {
            tracing::warn!(
                pid = entry.process.pid,
                name = %entry.process.name,
                worktree = %worktree.display(),
                "shell call released a process after its worktree was evicted; stopping it"
            );
        }
        tokio::spawn(async move {
            for failure in terminate_entries(late, late_trees).await {
                tracing::warn!(
                    %failure,
                    "could not stop a process released after its worktree was evicted"
                );
            }
        });
        remnants
    }

    /// Terminate every daemon released by `worktree`, and whatever those
    /// daemons forked since, and put the eviction on record. Returns the
    /// failures.
    async fn terminate_worktree(&self, worktree: &Path) -> Vec<String> {
        let (entries, trees) = {
            let mut state = self.state.lock().unwrap();
            state.remember_eviction(worktree);
            let (mine, others): (Vec<DetachedEntry>, Vec<DetachedEntry>) = state
                .entries
                .drain(..)
                .partition(|entry| entry.worktree == worktree);
            state.entries = others;
            let (my_trees, other_trees): (Vec<RetainedTree>, Vec<RetainedTree>) = state
                .sentinels
                .drain(..)
                .partition(|tree| tree.worktree == worktree);
            state.sentinels = other_trees;
            (mine, my_trees)
        };
        terminate_entries(entries, trees).await
    }
}

impl DetachedState {
    fn register(
        &mut self,
        worktree: &Path,
        processes: &[DetachedProcess],
        sentinel: Option<ReleasedSentinel>,
    ) {
        for process in processes {
            let known = self.entries.iter().any(|entry| {
                entry.process.pid == process.pid && entry.process.start_time == process.start_time
            });
            if known {
                continue;
            }
            tracing::info!(
                pid = process.pid,
                name = %process.name,
                worktree = %worktree.display(),
                "released a detached process from a shell call"
            );
            self.entries.push(DetachedEntry::new(worktree, process));
        }
        if let Some(sentinel) = sentinel {
            self.sentinels
                .push(RetainedTree::new(worktree, processes, sentinel));
        }
        if self.entries.len() > self.prune_threshold || self.sentinels.len() > self.prune_threshold
        {
            self.prune();
        }
    }

    /// Forget daemons that have exited and sentinels nobody holds any more.
    /// Nothing live is ever forgotten, whatever the record's size.
    fn prune(&mut self) {
        self.entries.retain(|entry| entry.process.is_alive());
        self.sentinels
            .retain(|tree| tree.sentinel.is_held().unwrap_or(true));
    }

    fn remember_eviction(&mut self, worktree: &Path) {
        if self.evicted.iter().any(|evicted| evicted == worktree) {
            return;
        }
        self.evicted.push_back(worktree.to_path_buf());
        self.trim_evictions();
    }

    /// Forget the oldest evictions beyond the limit, except those with a
    /// call or job still in flight: a hand-over for one of those must find
    /// the eviction however many others have been recorded since.
    fn trim_evictions(&mut self) {
        while self.evicted.len() > self.evicted_limit {
            let Some(oldest) = self
                .evicted
                .iter()
                .position(|worktree| !self.in_flight.contains_key(worktree))
            else {
                return;
            };
            self.evicted.remove(oldest);
        }
    }
}

/// Ask each daemon to exit, give it a short grace period, then kill the
/// survivors. Whatever else holds a retained sentinel, such as a worker a
/// daemon forked after the hand-over, is treated the same way. Returns the
/// failures.
async fn terminate_entries(
    mut entries: Vec<DetachedEntry>,
    trees: Vec<RetainedTree>,
) -> Vec<String> {
    let mut failures = Vec::new();
    for tree in &trees {
        match tree.sentinel.holders() {
            Ok(holders) => {
                for holder in holders {
                    let known = entries.iter().any(|entry| {
                        entry.process.pid == holder.pid
                            && entry.process.start_time == holder.start_time
                    });
                    if known {
                        continue;
                    }
                    tracing::info!(
                        pid = holder.pid,
                        name = %holder.name,
                        released = %tree.label,
                        worktree = %tree.worktree.display(),
                        "a process released by a shell call forked another after the hand-over; stopping it with the worktree"
                    );
                    entries.push(DetachedEntry::new(&tree.worktree, &holder));
                }
            }
            Err(error) => failures.push(retained_tree_failure(tree, &error)),
        }
    }
    let mut pending = Vec::new();
    for entry in entries {
        match entry.process.request_exit() {
            Ok(true) => pending.push(entry),
            Ok(false) => {}
            Err(error) => failures.push(detached_failure(&entry, &error)),
        }
    }
    let deadline = tokio::time::Instant::now() + DETACHED_EXIT_GRACE;
    while !pending.is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(DETACHED_EXIT_POLL).await;
        pending.retain(|entry| entry.process.is_alive());
    }
    for entry in pending {
        tracing::warn!(
            pid = entry.process.pid,
            name = %entry.process.name,
            worktree = %entry.worktree.display(),
            "released process ignored SIGTERM at worktree eviction; killing it"
        );
        if let Err(error) = entry.process.kill() {
            failures.push(detached_failure(&entry, &error));
        }
    }
    for tree in &trees {
        failures.extend(sweep_retained_tree(tree).await);
    }
    failures
}

/// A daemon may fork again while it is being stopped: kill whatever still
/// holds the tree's sentinel until nothing does or the grace period is over.
async fn sweep_retained_tree(tree: &RetainedTree) -> Vec<String> {
    let mut failures = Vec::new();
    let deadline = tokio::time::Instant::now() + DETACHED_EXIT_GRACE;
    loop {
        let holders = match tree.sentinel.holders() {
            Ok(holders) => holders,
            Err(error) => {
                failures.push(retained_tree_failure(tree, &error));
                return failures;
            }
        };
        if holders.is_empty() {
            return failures;
        }
        for holder in holders {
            if let Err(error) = holder.kill() {
                let entry = DetachedEntry::new(&tree.worktree, &holder);
                failures.push(detached_failure(&entry, &error));
            }
        }
        if tokio::time::Instant::now() >= deadline {
            failures.push(format!(
                "released process tree ({}) still has holders after eviction",
                tree.label
            ));
            return failures;
        }
        tokio::time::sleep(DETACHED_EXIT_POLL).await;
    }
}

fn retained_tree_failure(tree: &RetainedTree, error: &std::io::Error) -> String {
    format!(
        "released process tree ({}): cannot list its holders: {error}",
        tree.label
    )
}

fn detached_failure(entry: &DetachedEntry, error: &std::io::Error) -> String {
    format!(
        "released process {} (pid {}): {error}",
        entry.process.name, entry.process.pid
    )
}

impl Drop for DetachedRegistry {
    fn drop(&mut self) {
        // The sessions that owned these daemons are going away with the
        // registry; ask them, and whatever they forked since, to exit
        // without waiting.
        if let Ok(state) = self.state.get_mut() {
            for entry in state.entries.drain(..) {
                let _ = entry.process.request_exit();
            }
            for tree in state.sentinels.drain(..) {
                for holder in tree.sentinel.holders().unwrap_or_default() {
                    let _ = holder.request_exit();
                }
            }
        }
    }
}

/// One background job's process tree and captured output, shared with the
/// waiter and lifetime-cap tasks.
#[derive(Clone)]
struct JobHandle {
    child: Arc<tokio::sync::Mutex<ProcessTreeChild>>,
    output: Arc<Mutex<JobOutput>>,
    /// The job's stdin pipe, until `write_stdin` closes it or the job ends.
    /// Background jobs get a pipe so interactive processes (REPLs, prompts,
    /// `cat`) can be driven; foreground calls keep stdin closed.
    stdin: Arc<tokio::sync::Mutex<Option<tokio::process::ChildStdin>>>,
    /// Worktree the job was started from; other sessions cannot touch it.
    worktree: PathBuf,
    /// Returned with `shell_kill` results; never logged, as it may carry
    /// secrets.
    command: String,
    /// Keeps the worktree's eviction on record for as long as any holder
    /// of the job can still hand a daemon over.
    _in_flight: Arc<InFlightCall>,
}

impl JobHandle {
    /// Hand what the tree released or killed to the session registry and
    /// the job output.
    async fn collect_remnants(&self, registry: &DetachedRegistry) {
        let remnants = registry.adopt(&self.worktree, &mut *self.child.lock().await);
        self.record_remnants(remnants);
    }

    fn record_remnants(&self, remnants: TreeRemnants) {
        if !remnants.is_empty() {
            self.output.lock().unwrap().remnants.absorb(remnants);
        }
    }
}

/// A foreground call whose bounded cleanup could not prove its tree empty.
/// Ownership moves here before the tool returns so worktree eviction can
/// retry cleanup instead of relying on a best-effort `Drop` signal.
#[derive(Clone)]
struct PendingTree {
    child: Arc<tokio::sync::Mutex<ProcessTreeChild>>,
    worktree: PathBuf,
    _in_flight: Arc<InFlightCall>,
    _capacity: Arc<ForegroundReservation>,
}

impl PendingTree {
    async fn collect_remnants(&self, registry: &DetachedRegistry) {
        let remnants = registry.adopt(&self.worktree, &mut *self.child.lock().await);
        if !remnants.is_empty() {
            tracing::info!(
                worktree = %self.worktree.display(),
                "retained foreground process tree produced cleanup remnants"
            );
        }
    }
}

#[derive(Default)]
struct ForegroundHandoffRegistry {
    state: Mutex<ForegroundHandoffState>,
    changed: tokio::sync::Notify,
}

#[derive(Default)]
struct ForegroundHandoffState {
    active: HashMap<PathBuf, usize>,
    evicting: HashMap<PathBuf, usize>,
    reservations: usize,
}

struct ForegroundReservation {
    registry: Arc<ForegroundHandoffRegistry>,
}

struct ForegroundHandoff {
    registry: Arc<ForegroundHandoffRegistry>,
    worktree: PathBuf,
    reservation: Option<Arc<ForegroundReservation>>,
}

struct ForegroundEviction {
    registry: Arc<ForegroundHandoffRegistry>,
    worktree: PathBuf,
}

impl ForegroundHandoffRegistry {
    fn begin(self: &Arc<Self>, worktree: &Path) -> Result<ForegroundHandoff, String> {
        let mut state = self.state.lock().unwrap();
        if state.evicting.contains_key(worktree) {
            return Err("session worktree is being evicted".to_owned());
        }
        if state.reservations >= MAX_PENDING_FOREGROUND_TREES {
            return Err(format!(
                "{MAX_PENDING_FOREGROUND_TREES} foreground process trees are awaiting cleanup; retry after they exit or evict their session"
            ));
        }
        state.reservations += 1;
        *state.active.entry(worktree.to_path_buf()).or_insert(0) += 1;
        Ok(ForegroundHandoff {
            registry: self.clone(),
            worktree: worktree.to_path_buf(),
            reservation: Some(Arc::new(ForegroundReservation {
                registry: self.clone(),
            })),
        })
    }

    async fn begin_eviction(self: &Arc<Self>, worktree: &Path) -> ForegroundEviction {
        // Construct the owner before the first await so cancellation always
        // removes this eviction's marker. Counts keep overlapping evictions
        // from clearing one another's exclusion.
        let eviction = {
            let mut state = self.state.lock().unwrap();
            *state.evicting.entry(worktree.to_path_buf()).or_insert(0) += 1;
            ForegroundEviction {
                registry: self.clone(),
                worktree: worktree.to_path_buf(),
            }
        };
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let idle = !self.state.lock().unwrap().active.contains_key(worktree);
            if idle {
                return eviction;
            }
            notified.await;
        }
    }
}

impl ForegroundHandoff {
    fn take_reservation(&mut self) -> Arc<ForegroundReservation> {
        self.reservation
            .take()
            .expect("foreground capacity reservation transferred more than once")
    }
}

impl Drop for ForegroundHandoff {
    fn drop(&mut self) {
        let mut state = self.registry.state.lock().unwrap();
        if let Some(active) = state.active.get_mut(&self.worktree) {
            *active -= 1;
            if *active == 0 {
                state.active.remove(&self.worktree);
            }
        }
        drop(state);
        self.registry.changed.notify_waiters();
    }
}

impl Drop for ForegroundReservation {
    fn drop(&mut self) {
        let mut state = self.registry.state.lock().unwrap();
        debug_assert!(state.reservations > 0);
        state.reservations = state.reservations.saturating_sub(1);
    }
}

impl Drop for ForegroundEviction {
    fn drop(&mut self) {
        let mut state = self.registry.state.lock().unwrap();
        if let Some(evicting) = state.evicting.get_mut(&self.worktree) {
            *evicting -= 1;
            if *evicting == 0 {
                state.evicting.remove(&self.worktree);
            }
        }
        drop(state);
        self.registry.changed.notify_waiters();
    }
}

/// One background job: its shared handle and the model's read cursor.
struct Job {
    handle: JobHandle,
    /// How far the model has read (byte offset into `output.bytes`).
    cursor: usize,
}

#[derive(Default)]
struct JobOutput {
    bytes: Vec<u8>,
    truncated: bool,
    exit_code: Option<i32>,
    killed: bool,
    remnants: TreeRemnants,
    /// Set when the process tree could not be cleaned up within the
    /// acknowledgement bound and the job was closed regardless.
    cleanup_warning: Option<String>,
    /// The job was closed without its process tree being proven empty;
    /// worktree eviction tries again. Cleared once a cleanup succeeds.
    cleanup_pending: bool,
}

/// Shared by the three shell tools; owns every background job, every
/// daemon released from a shell call, and every foreground tree whose
/// bounded cleanup has not yet been acknowledged.
#[derive(Default)]
pub struct JobRegistry {
    jobs: Mutex<HashMap<String, Job>>,
    pending: Mutex<Vec<PendingTree>>,
    cleanup: Arc<CleanupController>,
    detached: Arc<DetachedRegistry>,
    foreground_handoffs: Arc<ForegroundHandoffRegistry>,
}

static JOB_SEQ: AtomicU64 = AtomicU64::new(1);

async fn terminate_background_job(
    cleanup: &CleanupController,
    detached: &DetachedRegistry,
    job: &JobHandle,
) -> std::io::Result<()> {
    let result = cleanup.terminate_and_reap(&job.child).await;
    // Even a failed attempt has classified the holders it found.
    job.collect_remnants(detached).await;
    let status = result?;
    let mut output = job.output.lock().unwrap();
    output.killed = true;
    output.exit_code.get_or_insert(status.code().unwrap_or(-1));
    output.cleanup_pending = false;
    Ok(())
}

/// [`terminate_background_job`] for callers that cannot wait for as long as
/// an unowned process lives: retry an unacknowledged cleanup up to the
/// bound, then close the job with a warning. The warning is logged and
/// recorded on the job, and returned for callers with someone to report to.
/// The job stays eligible for another attempt at worktree eviction: closing
/// it does not prove its tree empty.
async fn terminate_background_job_bounded(
    cleanup: &CleanupController,
    detached: &DetachedRegistry,
    job: &JobHandle,
) -> Result<(), String> {
    let mut attempts = 0;
    let error = loop {
        match terminate_background_job(cleanup, detached, job).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                attempts += 1;
                if attempts >= CLEANUP_ACKNOWLEDGEMENT_ATTEMPTS {
                    break error;
                }
                tokio::time::sleep(CLEANUP_RETRY_DELAY).await;
            }
        }
    };
    let warning = unacknowledged_cleanup_warning(&error);
    tracing::warn!(
        worktree = %job.worktree.display(),
        %warning,
        "closing a background shell job whose process-tree cleanup was not acknowledged"
    );
    let mut output = job.output.lock().unwrap();
    output.killed = true;
    output.exit_code.get_or_insert(-1);
    output.cleanup_warning = Some(warning.clone());
    output.cleanup_pending = true;
    Err(warning)
}

async fn terminate_pending_tree(
    cleanup: &CleanupController,
    detached: &DetachedRegistry,
    tree: &PendingTree,
) -> std::io::Result<()> {
    let result = cleanup.terminate_and_reap(&tree.child).await;
    tree.collect_remnants(detached).await;
    result.map(|_| ())
}

async fn terminate_pending_tree_bounded(
    cleanup: &CleanupController,
    detached: &DetachedRegistry,
    tree: &PendingTree,
) -> Result<(), String> {
    let mut attempts = 0;
    loop {
        match terminate_pending_tree(cleanup, detached, tree).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                attempts += 1;
                if attempts >= CLEANUP_ACKNOWLEDGEMENT_ATTEMPTS {
                    return Err(unacknowledged_cleanup_warning(&error));
                }
                tokio::time::sleep(CLEANUP_RETRY_DELAY).await;
            }
        }
    }
}

fn unacknowledged_cleanup_warning(error: &impl std::fmt::Display) -> String {
    format!(
        "process-tree cleanup was not acknowledged after \
         {CLEANUP_ACKNOWLEDGEMENT_ATTEMPTS} attempts: {error}"
    )
}

/// Outcome of terminating a foreground call's process tree.
enum ForegroundCleanup {
    /// The tree is empty. `retried_after` carries the first failure when it
    /// took more than one attempt.
    Acknowledged {
        status: std::process::ExitStatus,
        retried_after: Option<String>,
    },
    /// The attempt bound was exhausted; the tree may still hold processes.
    Unacknowledged { error: String },
}

impl JobRegistry {
    fn begin_foreground(&self, worktree: &Path) -> Result<ForegroundHandoff, String> {
        self.reap_settled_pending();
        self.foreground_handoffs.begin(worktree)
    }

    /// Remove a bounded number of retained trees that have since exited.
    /// This runs on ordinary shell admission so active sessions reclaim
    /// settled process handles without waiting for worktree eviction.
    fn reap_settled_pending(&self) {
        let candidates: Vec<PendingTree> = {
            let mut pending = self.pending.lock().unwrap();
            let take = PENDING_REAP_PER_CALL.min(pending.len());
            let candidates = pending.iter().take(take).cloned().collect();
            // Rotate inspected entries so a long-lived tree cannot starve
            // later settled trees from this bounded admission-time sweep.
            pending.rotate_left(take);
            candidates
        };
        for tree in candidates {
            let Ok(mut child) = tree.child.try_lock() else {
                continue;
            };
            match child.try_wait_tree() {
                Ok(Some(_)) => {
                    let remnants = self.detached.adopt(&tree.worktree, &mut child);
                    if !remnants.is_empty() {
                        tracing::info!(
                            worktree = %tree.worktree.display(),
                            "opportunistically reaped foreground tree produced cleanup remnants"
                        );
                    }
                    drop(child);
                    self.pending
                        .lock()
                        .unwrap()
                        .retain(|known| !Arc::ptr_eq(&known.child, &tree.child));
                }
                Ok(None) => {}
                Err(error) => tracing::debug!(
                    worktree = %tree.worktree.display(),
                    %error,
                    "could not opportunistically inspect retained foreground tree"
                ),
            }
        }
    }

    /// Transfer a foreground tree to the registry before returning an
    /// unacknowledged cleanup result. The tree remains attached to its
    /// session worktree and is retried when that worktree is evicted.
    fn retain_foreground_tree(
        &self,
        worktree: &Path,
        child: Arc<tokio::sync::Mutex<ProcessTreeChild>>,
        handoff: &mut ForegroundHandoff,
    ) {
        let tree = PendingTree {
            child,
            worktree: worktree.to_path_buf(),
            _in_flight: Arc::new(InFlightCall::begin(&self.detached, worktree)),
            _capacity: handoff.take_reservation(),
        };
        tracing::warn!(
            worktree = %worktree.display(),
            "retaining an unacknowledged foreground process tree for worktree cleanup"
        );
        self.pending.lock().unwrap().push(tree);
    }

    /// Drop finished jobs until a slot is free; running jobs are never
    /// evicted. A job closed without its tree being proven empty goes only
    /// when no other finished job can, so eviction keeps its chance to
    /// retry it. Errors when every slot holds a running job.
    fn make_room(&self, jobs: &mut HashMap<String, Job>) -> Result<(), String> {
        if jobs.len() < MAX_JOBS {
            return Ok(());
        }
        let mut acknowledged = None;
        let mut pending = None;
        for (id, job) in jobs.iter() {
            let output = job.handle.output.lock().unwrap();
            if output.exit_code.is_none() {
                continue;
            }
            if output.cleanup_pending {
                pending.get_or_insert_with(|| id.clone());
            } else {
                acknowledged.get_or_insert_with(|| id.clone());
            }
        }
        match acknowledged.or(pending) {
            Some(id) => {
                jobs.remove(&id);
                Ok(())
            }
            None => Err(format!(
                "{MAX_JOBS} background jobs are already running; kill one with shell_kill first"
            )),
        }
    }

    /// Stop every running job, every unacknowledged foreground tree, and
    /// every daemon released from a shell call belonging to a worktree being
    /// removed. Closing a call or job without proving its tree empty spares
    /// the caller a wait; it does not release ownership.
    /// Ids of the background jobs started from `worktree` that have not
    /// exited.
    pub fn running_jobs(&self, worktree: &Path) -> Vec<String> {
        let jobs = self.jobs.lock().unwrap();
        let mut running = jobs
            .iter()
            .filter(|(_, job)| job.handle.worktree == worktree)
            .filter(|(_, job)| job.handle.output.lock().unwrap().exit_code.is_none())
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        running.sort();
        running
    }

    pub async fn kill_worktree(&self, worktree: &Path) -> Result<(), String> {
        let _foreground_eviction = self.foreground_handoffs.begin_eviction(worktree).await;
        self.reap_settled_pending();
        let jobs: Vec<(String, JobHandle)> = {
            let jobs = self.jobs.lock().unwrap();
            jobs.iter()
                .filter(|(_, job)| job.handle.worktree == worktree)
                .filter(|(_, job)| {
                    let output = job.handle.output.lock().unwrap();
                    output.exit_code.is_none() || output.cleanup_pending
                })
                .map(|(id, job)| (id.clone(), job.handle.clone()))
                .collect()
        };
        let pending: Vec<PendingTree> = self
            .pending
            .lock()
            .unwrap()
            .iter()
            .filter(|tree| tree.worktree == worktree)
            .cloned()
            .collect();
        let mut failures = Vec::new();
        for (id, job) in jobs {
            // Bounded: the job is closed either way, so an unstoppable tree
            // neither holds the eviction nor keeps a job slot forever.
            if let Err(warning) =
                terminate_background_job_bounded(&self.cleanup, &self.detached, &job).await
            {
                failures.push(format!("{id}: {warning}"));
            }
        }
        for tree in pending {
            match terminate_pending_tree_bounded(&self.cleanup, &self.detached, &tree).await {
                Ok(()) => {
                    self.pending
                        .lock()
                        .unwrap()
                        .retain(|known| !Arc::ptr_eq(&known.child, &tree.child));
                }
                Err(warning) => failures.push(format!("foreground tree: {warning}")),
            }
        }
        // Owned trees first: stopping one can release further daemons for
        // this worktree.
        failures.extend(self.detached.terminate_worktree(worktree).await);
        if failures.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "background shell cleanup was not acknowledged: {}",
                failures.join("; ")
            ))
        }
    }
}

/// Pump one stream into the shared buffer, respecting the size cap.
fn pump(
    stream: Option<impl tokio::io::AsyncRead + Unpin + Send + 'static>,
    output: Arc<Mutex<JobOutput>>,
) {
    let Some(mut stream) = stream else { return };
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    let mut out = output.lock().unwrap();
                    let room = MAX_JOB_BYTES.saturating_sub(out.bytes.len());
                    if room < n {
                        out.truncated = true;
                    }
                    let take = n.min(room);
                    out.bytes.extend_from_slice(&buf[..take]);
                }
            }
        }
    });
}

/// Foreground capture of one stream. Bytes accumulate in a shared buffer so
/// the call can return what it has when the pipe stays open after the tree
/// is done — a released daemon may have inherited it.
struct Capture {
    buffer: Arc<Mutex<CapturedOutput>>,
    reader: tokio::task::JoinHandle<()>,
    activity: tokio::sync::watch::Receiver<u64>,
}

impl Capture {
    fn start(stream: Option<impl tokio::io::AsyncRead + Unpin + Send + 'static>) -> Self {
        let buffer = Arc::new(Mutex::new(CapturedOutput::default()));
        let (activity_tx, activity) = tokio::sync::watch::channel(0);
        let reader = tokio::spawn(read_capped(stream, buffer.clone(), activity_tx));
        Self {
            buffer,
            reader,
            activity,
        }
    }

    fn abort(&self) {
        self.reader.abort();
    }

    /// Wait for end-of-file. When something outside the tree may hold the
    /// pipe, stop after either the stream has been idle for the idle limit or
    /// the absolute limit expires. New chunks reset only the idle grace.
    async fn finish(mut self, idle_limit: Duration, absolute_limit: Duration) -> CapturedOutput {
        let absolute_deadline = tokio::time::Instant::now() + absolute_limit;
        loop {
            tokio::select! {
                _ = &mut self.reader => break,
                changed = self.activity.changed() => {
                    if changed.is_err() {
                        let _ = (&mut self.reader).await;
                        break;
                    }
                }
                _ = tokio::time::sleep(idle_limit) => {
                    self.reader.abort();
                    break;
                }
                _ = tokio::time::sleep_until(absolute_deadline) => {
                    self.reader.abort();
                    break;
                }
            }
        }
        std::mem::take(&mut *self.buffer.lock().unwrap())
    }
}

async fn read_capped(
    stream: Option<impl tokio::io::AsyncRead + Unpin>,
    sink: Arc<Mutex<CapturedOutput>>,
    activity: tokio::sync::watch::Sender<u64>,
) {
    use tokio::io::AsyncReadExt as _;

    let Some(mut stream) = stream else { return };
    let mut sequence = 0_u64;
    let mut buffer = [0u8; 8 * 1024];
    loop {
        let read = match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        {
            let mut captured = sink.lock().unwrap();
            let room = MAX_CAPTURE_BYTES.saturating_sub(captured.bytes.len());
            let retained = read.min(room);
            captured.bytes.extend_from_slice(&buffer[..retained]);
            captured.truncated |= retained < read;
        }
        sequence = sequence.wrapping_add(1);
        activity.send_replace(sequence);
    }
}

async fn foreground_result(
    status: std::process::ExitStatus,
    stdout: Capture,
    stderr: Capture,
    remnants: &TreeRemnants,
    cleanup_warning: Option<&str>,
) -> ToolResult {
    let (stdout, stderr) = tokio::join!(
        stdout.finish(POST_EXIT_PIPE_IDLE_GRACE, POST_EXIT_PIPE_DRAIN_LIMIT),
        stderr.finish(POST_EXIT_PIPE_IDLE_GRACE, POST_EXIT_PIPE_DRAIN_LIMIT)
    );
    let (stdout, stdout_truncated) = stdout.into_string();
    let (stderr, stderr_truncated) = stderr.into_string();
    let mut result = json!({
        "exit_code": status.code(),
        "stdout": stdout,
        "stderr": stderr,
        "truncated": stdout_truncated || stderr_truncated,
    });
    remnants.annotate(&mut result, cleanup_warning);
    ToolResult::ok(result)
}

/// What the model is told about processes a command leaves behind. Daemons
/// that detach into their own session are released only where the process
/// tree can tell them apart from the rest of the tree.
const SHELL_DESCRIPTION: &str = if trouve_agents::process_env::DETACHED_RELEASE_SUPPORTED {
    "Run a shell command in the workspace root. Captures stdout/stderr (truncated at 32KB \
     each); times out after 120s by default. Set run_in_background for long-running \
     processes (dev servers, builds) or interactive ones: it returns a job id immediately — \
     poll it with shell_output, feed it with write_stdin, and stop it with shell_kill. \
     Processes the command leaves behind are stopped with it, except daemons that detach \
     into their own session (build caches, package-manager daemons): those keep running, \
     are reported in the result, and are stopped when the session worktree is removed."
} else {
    "Run a shell command in the workspace root. Captures stdout/stderr (truncated at 32KB \
     each); times out after 120s by default. Set run_in_background for long-running \
     processes (dev servers, builds) or interactive ones: it returns a job id immediately — \
     poll it with shell_output, feed it with write_stdin, and stop it with shell_kill. \
     Processes the command leaves behind are \
     stopped with it; a daemon that detaches into its own session (build caches, \
     package-manager daemons) cannot be released on this platform and keeps the call \
     from completing until it exits or the timeout elapses."
};

pub struct Shell {
    pub jobs: Arc<JobRegistry>,
}

#[async_trait::async_trait]
impl Tool for Shell {
    fn name(&self) -> &'static str {
        "shell"
    }
    fn description(&self) -> &'static str {
        SHELL_DESCRIPTION
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Command passed to `sh -c`"},
                "timeout_secs": {"type": "integer", "minimum": 1, "maximum": 3600},
                "run_in_background": {"type": "boolean", "description": "Return immediately with a job id instead of waiting (default: false)"}
            },
            "required": ["command"]
        })
    }
    fn mutates(&self) -> bool {
        true
    }

    async fn run(&self, ctx: &ToolCtx, args: &Value) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::error("command cancelled");
        }
        let Some(command) = args.get("command").and_then(Value::as_str) else {
            return ToolResult::error("missing required argument: command");
        };
        if args
            .get("run_in_background")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return self.spawn_background(ctx, command).await;
        }
        let mut foreground_handoff = match self.jobs.begin_foreground(&ctx.worktree) {
            Ok(handoff) => handoff,
            Err(error) => return ToolResult::error(error),
        };
        let timeout = Duration::from_secs(
            args.get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_TIMEOUT_SECS),
        );
        let mut command_process = trouve_agents::process_env::tokio_command("sh");
        command_process
            .arg("-c")
            .arg(command)
            .current_dir(&ctx.worktree)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        // Held until this call has handed over whatever its tree leaves
        // behind, so an eviction in the meantime stays on record.
        let _in_flight = InFlightCall::begin(&self.jobs.detached, &ctx.worktree);
        let mut child = match spawn_process_tree(&mut command_process) {
            Ok(child) => child,
            Err(e) => return ToolResult::error(format!("failed to spawn: {e}")),
        };
        // A daemon that moves to its own session (build cache, package
        // manager) belongs to the session worktree, not to this call.
        child.release_detached_descendants();
        // Drain both pipes while the process runs; waiting first can
        // deadlock once a pipe fills its kernel buffer.
        let stdout = Capture::start(child.take_stdout());
        let stderr = Capture::start(child.take_stderr());
        let child = Arc::new(tokio::sync::Mutex::new(child));
        let wait = {
            let child = child.clone();
            async move { child.lock().await.wait_and_cleanup().await }
        };
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                let cleanup = self.cleanup_foreground_until_acknowledged(&child).await;
                stdout.abort();
                stderr.abort();
                self.interrupted_result(
                    ctx,
                    &child,
                    &mut foreground_handoff,
                    "command cancelled".to_string(),
                    cleanup,
                )
                .await
            }
            outcome = tokio::time::timeout(timeout, wait) => match outcome {
            Err(_) => {
                let cleanup = self.cleanup_foreground_until_acknowledged(&child).await;
                stdout.abort();
                stderr.abort();
                let message = format!("command timed out after {}s", timeout.as_secs());
                self.interrupted_result(
                    ctx,
                    &child,
                    &mut foreground_handoff,
                    message,
                    cleanup,
                )
                .await
            }
            Ok(Err(error)) => {
                let completed_status = child.lock().await.leader_status();
                let cleanup = self.cleanup_foreground_until_acknowledged(&child).await;
                if let Some(status) = completed_status {
                    let remnants = self.collect_foreground_remnants(ctx, &child).await;
                    let (retry_error, cleanup_warning) = match &cleanup {
                        ForegroundCleanup::Acknowledged { retried_after, .. } => {
                            (retried_after.clone(), None)
                        }
                        ForegroundCleanup::Unacknowledged { error } => {
                            (Some(error.clone()), Some(unacknowledged_cleanup_warning(error)))
                        }
                    };
                    if matches!(&cleanup, ForegroundCleanup::Unacknowledged { .. }) {
                        self.jobs.retain_foreground_tree(
                            &ctx.worktree,
                            child.clone(),
                            &mut foreground_handoff,
                        );
                    }
                    tracing::warn!(
                        %error,
                        retry_error = retry_error.as_deref(),
                        "shell process completed before a transient cleanup acknowledgement failure"
                    );
                    return foreground_result(
                        status,
                        stdout,
                        stderr,
                        &remnants,
                        cleanup_warning.as_deref(),
                    )
                    .await;
                }
                stdout.abort();
                stderr.abort();
                let message = match &cleanup {
                    ForegroundCleanup::Acknowledged {
                        status,
                        retried_after: None,
                    } => format!("shell failed: {error}; cleanup exit status: {status}"),
                    _ => format!("shell failed: {error}"),
                };
                self.interrupted_result(
                    ctx,
                    &child,
                    &mut foreground_handoff,
                    message,
                    cleanup,
                )
                .await
            }
            Ok(Ok(status)) => {
                let remnants = self.collect_foreground_remnants(ctx, &child).await;
                foreground_result(status, stdout, stderr, &remnants, None).await
            }
            },
        }
    }
}

impl Shell {
    pub(super) fn new(jobs: Arc<JobRegistry>) -> Self {
        Self { jobs }
    }

    /// Retry process-tree cleanup without returning control to the engine.
    /// The engine owns the session mutation lane while this future is live;
    /// keeping the future pending therefore quarantines the lane while
    /// cleanup cannot be acknowledged. The retries are bounded: a tree that
    /// still cannot be proven empty is transferred to the registry before
    /// the lane is released.
    async fn cleanup_foreground_until_acknowledged(
        &self,
        child: &Arc<tokio::sync::Mutex<ProcessTreeChild>>,
    ) -> ForegroundCleanup {
        let mut first_failure = None;
        let mut attempts = 0;
        loop {
            match self.jobs.cleanup.terminate_and_reap(child).await {
                Ok(status) => {
                    return ForegroundCleanup::Acknowledged {
                        status,
                        retried_after: first_failure,
                    };
                }
                Err(error) => {
                    attempts += 1;
                    let error = error.to_string();
                    if attempts >= CLEANUP_ACKNOWLEDGEMENT_ATTEMPTS {
                        tracing::warn!(
                            %error,
                            attempts,
                            "abandoning foreground shell process-tree cleanup"
                        );
                        return ForegroundCleanup::Unacknowledged { error };
                    }
                    first_failure.get_or_insert(error);
                    tokio::time::sleep(CLEANUP_RETRY_DELAY).await;
                }
            }
        }
    }

    /// Hand what the tree released or killed to the session registry and
    /// return it for the result.
    async fn collect_foreground_remnants(
        &self,
        ctx: &ToolCtx,
        child: &Arc<tokio::sync::Mutex<ProcessTreeChild>>,
    ) -> TreeRemnants {
        self.jobs
            .detached
            .adopt(&ctx.worktree, &mut *child.lock().await)
    }

    /// The error result of a call stopped before its command completed:
    /// what the cleanup reported, plus anything the tree left behind.
    async fn interrupted_result(
        &self,
        ctx: &ToolCtx,
        child: &Arc<tokio::sync::Mutex<ProcessTreeChild>>,
        handoff: &mut ForegroundHandoff,
        message: String,
        cleanup: ForegroundCleanup,
    ) -> ToolResult {
        let remnants = self.collect_foreground_remnants(ctx, child).await;
        if matches!(&cleanup, ForegroundCleanup::Unacknowledged { .. }) {
            self.jobs
                .retain_foreground_tree(&ctx.worktree, child.clone(), handoff);
        }
        let message = match cleanup {
            ForegroundCleanup::Acknowledged {
                retried_after: None,
                ..
            } => message,
            ForegroundCleanup::Acknowledged {
                retried_after: Some(error),
                ..
            } => format!("{message}; process-tree cleanup required a retry after: {error}"),
            ForegroundCleanup::Unacknowledged { error } => {
                format!("{message}; {}", unacknowledged_cleanup_warning(&error))
            }
        };
        let mut result = ToolResult::error(message);
        remnants.annotate(&mut result.result, None);
        result
    }

    async fn spawn_background(&self, ctx: &ToolCtx, command: &str) -> ToolResult {
        self.spawn_background_with_lifetime(ctx, command, Duration::from_secs(MAX_JOB_SECS))
            .await
    }

    async fn spawn_background_with_lifetime(
        &self,
        ctx: &ToolCtx,
        command: &str,
        lifetime: Duration,
    ) -> ToolResult {
        if ctx.cancel.is_cancelled() {
            return ToolResult::error("command cancelled");
        }
        let mut command_process = trouve_agents::process_env::tokio_command("sh");
        command_process
            .arg("-c")
            .arg(command)
            .current_dir(&ctx.worktree)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let in_flight = Arc::new(InFlightCall::begin(&self.jobs.detached, &ctx.worktree));
        let mut child = match spawn_process_tree(&mut command_process) {
            Ok(c) => c,
            Err(e) => return ToolResult::error(format!("failed to spawn: {e}")),
        };
        child.release_detached_descendants();
        let pid = child.id();
        let output = Arc::new(Mutex::new(JobOutput::default()));
        pump(child.take_stdout(), output.clone());
        pump(child.take_stderr(), output.clone());
        let stdin = Arc::new(tokio::sync::Mutex::new(child.take_stdin()));
        let job = JobHandle {
            child: Arc::new(tokio::sync::Mutex::new(child)),
            output,
            stdin,
            worktree: ctx.worktree.clone(),
            command: command.to_string(),
            _in_flight: in_flight,
        };
        // Waiter: the job is complete only when the leader and every
        // descendant it still owns has exited. Process-tree ownership remains
        // independent of the session mutation lane, which covers the launch
        // call rather than the lifetime of a service intentionally left
        // running in the background.
        {
            let job = job.clone();
            let cleanup = self.jobs.cleanup.clone();
            let detached = self.jobs.detached.clone();
            tokio::spawn(async move {
                loop {
                    let (status, remnants) = {
                        let mut child = job.child.lock().await;
                        let status = child.try_wait_tree();
                        let remnants = detached.adopt(&job.worktree, &mut child);
                        (status, remnants)
                    };
                    job.record_remnants(remnants);
                    match status {
                        Ok(Some(status)) => {
                            job.output
                                .lock()
                                .unwrap()
                                .exit_code
                                .get_or_insert(status.code().unwrap_or(-1));
                            break;
                        }
                        Ok(None) => {
                            // Closed without acknowledgement by the lifetime
                            // cap or a kill: nothing left to wait for.
                            if job.output.lock().unwrap().exit_code.is_some() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        Err(_) => {
                            // A liveness-query failure must not leave an
                            // untracked descendant running behind a job that
                            // looks finished. Nobody to report to: the warning
                            // is logged and recorded on the job.
                            let _ =
                                terminate_background_job_bounded(&cleanup, &detached, &job).await;
                            break;
                        }
                    }
                }
            });
        }
        // Lifetime cap: terminate and reap the complete owned tree, including
        // descendants whose original shell leader has already exited.
        {
            let job = job.clone();
            let cleanup = self.jobs.cleanup.clone();
            let detached = self.jobs.detached.clone();
            tokio::spawn(async move {
                tokio::time::sleep(lifetime).await;
                if job.output.lock().unwrap().exit_code.is_none() {
                    // Nobody to report to; the warning is logged and recorded
                    // on the job.
                    let _ = terminate_background_job_bounded(&cleanup, &detached, &job).await;
                }
            });
        }

        let id = format!("bg-{}", JOB_SEQ.fetch_add(1, Ordering::SeqCst));
        {
            let mut jobs = self.jobs.jobs.lock().unwrap();
            if let Err(e) = self.jobs.make_room(&mut jobs) {
                // Over the cap: don't leak the process we just started.
                let job = job.clone();
                let cleanup = self.jobs.cleanup.clone();
                let detached = self.jobs.detached.clone();
                tokio::spawn(async move {
                    // Nobody to report to; the warning is logged and recorded
                    // on the job.
                    let _ = terminate_background_job_bounded(&cleanup, &detached, &job).await;
                });
                return ToolResult::error(e);
            }
            jobs.insert(
                id.clone(),
                Job {
                    handle: job,
                    cursor: 0,
                },
            );
        }
        ToolResult::ok(json!({
            "job_id": id,
            "pid": pid,
            "note": "running in background; read output with shell_output, write to stdin with write_stdin, stop with shell_kill",
        }))
    }
}

/// One `shell_output` read, snapshotted under the registry lock.
struct OutputPage {
    new_output: String,
    exit_code: Option<i32>,
    truncated: bool,
    killed: bool,
    more_available: bool,
    remnants: TreeRemnants,
    cleanup_warning: Option<String>,
}

pub struct ShellOutput {
    pub jobs: Arc<JobRegistry>,
}

#[async_trait::async_trait]
impl Tool for ShellOutput {
    fn name(&self) -> &'static str {
        "shell_output"
    }
    fn description(&self) -> &'static str {
        "Read new output from a background shell job (started with run_in_background). Returns \
         only output produced since the previous read, plus the job's status. Optionally waits \
         up to wait_ms for the job to produce output or finish."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "job_id": {"type": "string", "description": "Id returned by shell with run_in_background"},
                "wait_ms": {"type": "integer", "description": "Block up to this many milliseconds for new output or completion (default: 0)", "minimum": 0, "maximum": 60000}
            },
            "required": ["job_id"]
        })
    }
    fn mutates(&self) -> bool {
        false
    }

    async fn run(&self, ctx: &ToolCtx, args: &Value) -> ToolResult {
        let Some(id) = args.get("job_id").and_then(Value::as_str) else {
            return ToolResult::error("missing required argument: job_id");
        };
        let wait = Duration::from_millis(args.get("wait_ms").and_then(Value::as_u64).unwrap_or(0));
        let deadline = tokio::time::Instant::now() + wait;

        loop {
            // Snapshot under the registry lock; sleep outside it.
            let page = {
                let mut jobs = self.jobs.jobs.lock().unwrap();
                let Some(job) = jobs.get_mut(id) else {
                    return ToolResult::error(format!("unknown job: {id}"));
                };
                if job.handle.worktree != ctx.worktree {
                    return ToolResult::error(format!("unknown job: {id}"));
                }
                let out = job.handle.output.lock().unwrap();
                if out.bytes.len() > job.cursor || out.exit_code.is_some() {
                    let slice = &out.bytes[job.cursor..];
                    let capped_len = slice.len().min(MAX_CAPTURE_BYTES);
                    let capped = &slice[..capped_len];
                    // Decode only up to the last complete UTF-8 character so
                    // a multi-byte char split across two reads isn't mangled
                    // into replacement chars at the seam; keep the trailing
                    // partial bytes for the next read. Once the process has
                    // exited and this is the final page, flush the remainder.
                    let take = if out.exit_code.is_some() && capped_len == slice.len() {
                        capped.len()
                    } else {
                        match std::str::from_utf8(capped) {
                            Ok(s) => s.len(),
                            Err(e) => e.valid_up_to(),
                        }
                    };
                    let new_output = String::from_utf8_lossy(&capped[..take]).into_owned();
                    job.cursor += take;
                    Some(OutputPage {
                        new_output,
                        exit_code: out.exit_code,
                        truncated: out.truncated,
                        killed: out.killed,
                        more_available: job.cursor < out.bytes.len(),
                        remnants: out.remnants.clone(),
                        cleanup_warning: out.cleanup_warning.clone(),
                    })
                } else {
                    None
                }
            };
            match page {
                Some(page) => {
                    let mut result = json!({
                        "job_id": id,
                        "running": page.exit_code.is_none(),
                        "exit_code": page.exit_code,
                        "new_output": page.new_output,
                        "truncated": page.truncated,
                        "killed": page.killed,
                        "more_available": page.more_available,
                    });
                    page.remnants
                        .annotate(&mut result, page.cleanup_warning.as_deref());
                    return ToolResult::ok(result);
                }
                None if tokio::time::Instant::now() >= deadline => {
                    return ToolResult::ok(json!({
                        "job_id": id,
                        "running": true,
                        "new_output": "",
                    }));
                }
                None => {
                    tokio::select! {
                        biased;
                        _ = ctx.cancel.cancelled() => {
                            return ToolResult::error("shell output wait cancelled");
                        }
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    }
                }
            }
        }
    }
}

pub struct WriteStdin {
    pub jobs: Arc<JobRegistry>,
}

#[async_trait::async_trait]
impl Tool for WriteStdin {
    fn name(&self) -> &'static str {
        "write_stdin"
    }
    fn description(&self) -> &'static str {
        "Write to the stdin of a background shell job started with run_in_background, for \
         driving interactive processes (REPLs, prompts, programs reading stdin). Text is sent \
         exactly as given; include a trailing newline to submit a line. Set close=true to send \
         EOF after writing (or with empty input to send EOF alone). Read the response with \
         shell_output."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "job_id": {"type": "string", "description": "Id returned by shell with run_in_background"},
                "input": {"type": "string", "description": "Text to write to the job's stdin (default: empty)"},
                "close": {"type": "boolean", "description": "Close stdin (send EOF) after writing (default: false)"}
            },
            "required": ["job_id"]
        })
    }
    fn mutates(&self) -> bool {
        // The bytes are model-chosen input to a process that may itself be a
        // shell or REPL, so a write can submit any command the job's launch
        // approval never covered. Gate it like a mutation: read-only personas
        // cannot drive jobs, Ask prompts, and "always approve" unlocks the
        // one job (the allow-list key is per job id).
        true
    }

    async fn run(&self, ctx: &ToolCtx, args: &Value) -> ToolResult {
        use tokio::io::AsyncWriteExt as _;
        let Some(id) = args.get("job_id").and_then(Value::as_str) else {
            return ToolResult::error("missing required argument: job_id");
        };
        let input = args.get("input").and_then(Value::as_str).unwrap_or("");
        let close = args.get("close").and_then(Value::as_bool).unwrap_or(false);
        let job = {
            let jobs = self.jobs.jobs.lock().unwrap();
            let Some(job) = jobs.get(id) else {
                return ToolResult::error(format!("unknown job: {id}"));
            };
            if job.handle.worktree != ctx.worktree {
                return ToolResult::error(format!("unknown job: {id}"));
            }
            job.handle.clone()
        };
        if job.output.lock().unwrap().exit_code.is_some() {
            return ToolResult::error(format!("job {id} has already finished"));
        }
        let mut stdin = job.stdin.lock().await;
        let Some(pipe) = stdin.as_mut() else {
            return ToolResult::error(format!("stdin of job {id} is already closed"));
        };
        let write = async {
            if !input.is_empty() {
                pipe.write_all(input.as_bytes()).await?;
            }
            pipe.flush().await
        };
        let written = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return ToolResult::error("stdin write cancelled"),
            result = write => result,
        };
        if let Err(error) = written {
            // A reader that exited or closed its end: drop our side so later
            // calls report the closed pipe instead of retrying it.
            *stdin = None;
            return ToolResult::error(format!("cannot write to stdin of job {id}: {error}"));
        }
        if close {
            // Dropping the handle closes the pipe, which is how EOF is sent.
            *stdin = None;
        }
        ToolResult::ok(json!({
            "job_id": id,
            "bytes_written": input.len(),
            "stdin_open": !close,
        }))
    }
}

pub struct ShellKill {
    pub jobs: Arc<JobRegistry>,
}

#[async_trait::async_trait]
impl Tool for ShellKill {
    fn name(&self) -> &'static str {
        "shell_kill"
    }
    fn description(&self) -> &'static str {
        "Stop a background shell job started with run_in_background."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "job_id": {"type": "string", "description": "Id returned by shell with run_in_background"}
            },
            "required": ["job_id"]
        })
    }
    fn mutates(&self) -> bool {
        // Only reaches processes the (already gated) shell tool started.
        false
    }

    async fn run(&self, ctx: &ToolCtx, args: &Value) -> ToolResult {
        let Some(id) = args.get("job_id").and_then(Value::as_str) else {
            return ToolResult::error("missing required argument: job_id");
        };
        let job = {
            let jobs = self.jobs.jobs.lock().unwrap();
            let Some(job) = jobs.get(id) else {
                return ToolResult::error(format!("unknown job: {id}"));
            };
            if job.handle.worktree != ctx.worktree {
                return ToolResult::error(format!("unknown job: {id}"));
            }
            job.handle.clone()
        };
        if job.output.lock().unwrap().exit_code.is_some() {
            return ToolResult::ok(json!({
                "job_id": id,
                "command": job.command,
                "already_finished": true,
            }));
        }
        // A cleanup that cannot be acknowledged is retried up to the bound;
        // after that the job is closed regardless, so `shell_output` stops
        // reporting it as running, and the failure is reported here along
        // with whatever the tree left behind.
        if let Err(warning) =
            terminate_background_job_bounded(&self.jobs.cleanup, &self.jobs.detached, &job).await
        {
            let mut result = ToolResult::error(format!("cannot kill {id}: {warning}"));
            let remnants = job.output.lock().unwrap().remnants.clone();
            remnants.annotate(&mut result.result, None);
            return result;
        }
        let mut result = json!({
            "job_id": id,
            "command": job.command,
            "killed": true,
        });
        let remnants = job.output.lock().unwrap().remnants.clone();
        remnants.annotate(&mut result, None);
        ToolResult::ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools() -> (Shell, ShellOutput, ShellKill) {
        let jobs = Arc::new(JobRegistry::default());
        (
            Shell::new(jobs.clone()),
            ShellOutput { jobs: jobs.clone() },
            ShellKill { jobs },
        )
    }

    #[tokio::test]
    async fn runs_in_worktree_and_reports_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("hello.txt"), "hi").unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();

        let res = shell.run(&ctx, &json!({"command": "ls"})).await;
        assert_eq!(res.status, trouve_protocol::ToolStatus::Ok);
        assert!(res.result["stdout"].as_str().unwrap().contains("hello.txt"));
        assert_eq!(res.result["exit_code"], 0);

        let res = shell.run(&ctx, &json!({"command": "exit 3"})).await;
        assert_eq!(res.result["exit_code"], 3);
    }

    #[tokio::test]
    async fn foreground_capture_drains_but_does_not_retain_unbounded_output() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();

        let res = shell
            .run(&ctx, &json!({"command": "yes x | head -c 131072"}))
            .await;
        assert_eq!(res.status, trouve_protocol::ToolStatus::Ok);
        assert_eq!(
            res.result["stdout"].as_str().unwrap().len(),
            MAX_CAPTURE_BYTES
        );
        assert_eq!(res.result["truncated"], true);
    }

    #[tokio::test]
    async fn foreground_capture_resets_its_idle_grace_on_each_chunk() {
        use tokio::io::AsyncWriteExt as _;

        let (mut writer, reader) = tokio::io::duplex(1024);
        let capture = Capture::start(Some(reader));
        writer.write_all(b"first").await.unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            writer.write_all(b"-second").await.unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
            writer.write_all(b"-third").await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });

        let output = capture
            .finish(Duration::from_millis(60), Duration::from_secs(1))
            .await;

        assert_eq!(output.into_string().0, "first-second-third");
    }

    #[tokio::test]
    async fn foreground_capture_has_an_absolute_post_exit_deadline() {
        use tokio::io::AsyncWriteExt as _;

        let (mut writer, reader) = tokio::io::duplex(1024);
        let capture = Capture::start(Some(reader));
        tokio::spawn(async move {
            loop {
                if writer.write_all(b"x").await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        let output = tokio::time::timeout(
            Duration::from_millis(500),
            capture.finish(Duration::from_millis(40), Duration::from_millis(150)),
        )
        .await
        .expect("continuous output must not extend the absolute drain deadline");
        assert!(!output.bytes.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn foreground_shell_bounds_continuously_writing_detached_pipe_holder() {
        let tmp = tempfile::tempdir().unwrap();
        let ready = tmp.path().join("writer-ready");
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        let command = format!(
            "setsid /bin/sh -c 'trap \"\" PIPE; : > \"$1\"; while :; do printf x || true; sleep 0.05; done' daemon '{}' & while [ ! -e '{}' ]; do sleep 0.01; done",
            ready.display(),
            ready.display()
        );

        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            shell.run(&ctx, &json!({ "command": command })),
        )
        .await;
        let elapsed = started.elapsed();
        shell.jobs.kill_worktree(tmp.path()).await.unwrap();

        let result = result.expect("detached output must not retain the foreground call");
        assert_eq!(result.status, trouve_protocol::ToolStatus::Ok);
        let stdout = result.result["stdout"].as_str().unwrap();
        assert!(!stdout.is_empty());
        assert!(stdout.len() <= MAX_CAPTURE_BYTES);
        assert!(
            elapsed >= Duration::from_millis(800),
            "fixture did not keep the inherited pipe active: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        let res = shell
            .run(&ctx, &json!({"command": "sleep 5", "timeout_secs": 1}))
            .await;
        assert_eq!(res.status, trouve_protocol::ToolStatus::Error);
    }

    #[tokio::test]
    async fn timeout_reports_cleanup_failure_only_after_a_retry_is_acknowledged() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        shell
            .jobs
            .cleanup
            .injected_failures
            .store(1, Ordering::SeqCst);

        let res = shell
            .run(&ctx, &json!({"command": "sleep 5", "timeout_secs": 0}))
            .await;

        assert_eq!(res.status, trouve_protocol::ToolStatus::Error);
        assert!(
            res.result["error"]
                .as_str()
                .is_some_and(|error| error.contains("injected shell process-tree cleanup failure")),
            "the discarded cleanup failure was not propagated: {:?}",
            res.result
        );
    }

    #[tokio::test]
    async fn cancellation_reports_cleanup_failure_only_after_a_retry_is_acknowledged() {
        let tmp = tempfile::tempdir().unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let ctx = ToolCtx {
            cancel: cancel.clone(),
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        shell
            .jobs
            .cleanup
            .injected_failures
            .store(1, Ordering::SeqCst);
        let running =
            tokio::spawn(async move { shell.run(&ctx, &json!({"command": "sleep 60"})).await });

        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.cancel();
        let res = tokio::time::timeout(Duration::from_secs(2), running)
            .await
            .expect("cleanup retry should eventually be acknowledged")
            .unwrap();

        assert_eq!(res.status, trouve_protocol::ToolStatus::Error);
        assert!(
            res.result["error"]
                .as_str()
                .is_some_and(|error| error.contains("injected shell process-tree cleanup failure")),
            "the discarded cleanup failure was not propagated: {:?}",
            res.result
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancellation_terminates_foreground_process_group_and_reaps_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let ctx = ToolCtx {
            cancel: cancel.clone(),
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        let worktree = tmp.path().to_path_buf();
        let running = tokio::spawn(async move {
            shell
                .run(
                    &ctx,
                    &json!({
                        "command": "sleep 60 & child=$!; echo $child > child.pid; wait $child"
                    }),
                )
                .await
        });

        let child_pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(worktree.join("child.pid")) {
                    break pid.trim().parse::<u32>().unwrap();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("foreground command should start its child");

        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(2), running)
            .await
            .expect("cancelled shell should acknowledge cleanup promptly")
            .unwrap();
        assert_eq!(result.status, trouve_protocol::ToolStatus::Error);
        assert!(
            result.result["error"]
                .as_str()
                .is_some_and(|error| error.contains("cancelled"))
        );
        let descendant = std::fs::read_to_string(format!("/proc/{child_pid}/stat"));
        assert!(
            descendant.is_err()
                || descendant
                    .as_deref()
                    .ok()
                    .and_then(|stat| stat.rsplit_once(") "))
                    .is_some_and(|(_, fields)| fields.starts_with('Z')),
            "shell cancellation returned while its descendant was still running"
        );
    }

    #[tokio::test]
    async fn background_job_streams_output_and_finishes() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, output, _) = tools();

        let res = shell
            .run(
                &ctx,
                &json!({"command": "echo one; sleep 0.2; echo two", "run_in_background": true}),
            )
            .await;
        assert_eq!(res.status, trouve_protocol::ToolStatus::Ok);
        let id = res.result["job_id"].as_str().unwrap().to_string();

        // Wait for completion; incremental reads never repeat output.
        let mut seen = String::new();
        for _ in 0..100 {
            let res = output
                .run(&ctx, &json!({"job_id": id, "wait_ms": 500}))
                .await;
            seen.push_str(res.result["new_output"].as_str().unwrap());
            if res.result["running"] == false {
                assert_eq!(res.result["exit_code"], 0);
                break;
            }
        }
        assert_eq!(seen, "one\ntwo\n");

        // A follow-up read reports the finished job with no new output.
        let res = output.run(&ctx, &json!({"job_id": id})).await;
        assert_eq!(res.result["running"], false);
        assert_eq!(res.result["new_output"], "");
    }

    #[tokio::test]
    async fn write_stdin_drives_an_interactive_background_job() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let jobs = Arc::new(JobRegistry::default());
        let shell = Shell::new(jobs.clone());
        let output = ShellOutput { jobs: jobs.clone() };
        let stdin = WriteStdin { jobs: jobs.clone() };

        // `cat` echoes each line it reads and exits only on EOF.
        let res = shell
            .run(&ctx, &json!({"command": "cat", "run_in_background": true}))
            .await;
        assert_eq!(res.status, trouve_protocol::ToolStatus::Ok);
        let id = res.result["job_id"].as_str().unwrap().to_string();

        let res = stdin
            .run(&ctx, &json!({"job_id": id, "input": "hello\n"}))
            .await;
        assert_eq!(
            res.status,
            trouve_protocol::ToolStatus::Ok,
            "{}",
            res.result
        );
        assert_eq!(res.result["bytes_written"], 6);
        assert_eq!(res.result["stdin_open"], true);
        let res = output
            .run(&ctx, &json!({"job_id": id, "wait_ms": 2000}))
            .await;
        assert_eq!(res.result["new_output"], "hello\n");
        assert_eq!(res.result["running"], true, "cat must wait for EOF");

        // EOF ends the job; a later write reports the closed pipe.
        let res = stdin
            .run(
                &ctx,
                &json!({"job_id": id, "input": "bye\n", "close": true}),
            )
            .await;
        assert_eq!(
            res.status,
            trouve_protocol::ToolStatus::Ok,
            "{}",
            res.result
        );
        assert_eq!(res.result["stdin_open"], false);
        let mut seen = String::new();
        for _ in 0..40 {
            let res = output
                .run(&ctx, &json!({"job_id": id, "wait_ms": 500}))
                .await;
            seen.push_str(res.result["new_output"].as_str().unwrap());
            if res.result["running"] == false {
                assert_eq!(res.result["exit_code"], 0);
                break;
            }
        }
        assert_eq!(seen, "bye\n");
        let res = stdin.run(&ctx, &json!({"job_id": id, "input": "x"})).await;
        assert_eq!(res.status, trouve_protocol::ToolStatus::Error);

        // Jobs are scoped to their worktree.
        let other = tempfile::tempdir().unwrap();
        let foreign = ToolCtx {
            worktree: other.path().to_path_buf(),
            ..Default::default()
        };
        let res = shell
            .run(&ctx, &json!({"command": "cat", "run_in_background": true}))
            .await;
        let id = res.result["job_id"].as_str().unwrap().to_string();
        let res = stdin
            .run(&foreign, &json!({"job_id": id, "input": "x"}))
            .await;
        assert_eq!(res.status, trouve_protocol::ToolStatus::Error);
    }

    #[tokio::test]
    async fn background_output_is_paged_into_bounded_tool_results() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, output, _) = tools();
        let res = shell
            .run(
                &ctx,
                &json!({
                    "command": "yes x | head -c 100000",
                    "run_in_background": true
                }),
            )
            .await;
        let id = res.result["job_id"].as_str().unwrap().to_string();

        let mut received = 0usize;
        for _ in 0..20 {
            let page = output
                .run(&ctx, &json!({"job_id": id, "wait_ms": 500}))
                .await;
            let content = page.result["new_output"].as_str().unwrap();
            assert!(content.len() <= MAX_CAPTURE_BYTES);
            received += content.len();
            if page.result["running"] == false && page.result["more_available"] == false {
                break;
            }
        }
        assert_eq!(received, 100_000);
    }

    #[tokio::test]
    async fn background_job_can_be_killed() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, output, kill) = tools();

        let res = shell
            .run(
                &ctx,
                &json!({"command": "sleep 60", "run_in_background": true}),
            )
            .await;
        let id = res.result["job_id"].as_str().unwrap().to_string();

        let res = kill.run(&ctx, &json!({"job_id": id})).await;
        assert_eq!(res.status, trouve_protocol::ToolStatus::Ok);
        assert_eq!(res.result["killed"], true);

        // The waiter records the kill as an exit.
        for _ in 0..100 {
            let res = output
                .run(&ctx, &json!({"job_id": id, "wait_ms": 500}))
                .await;
            if res.result["running"] == false {
                assert_eq!(res.result["killed"], true);
                return;
            }
        }
        panic!("job never reported finished after kill");
    }

    #[tokio::test]
    async fn worktree_eviction_attempts_every_job_and_aggregates_cleanup_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, output, _) = tools();
        let first = shell
            .run(
                &ctx,
                &json!({"command": "sleep 60", "run_in_background": true}),
            )
            .await;
        let second = shell
            .run(
                &ctx,
                &json!({"command": "sleep 60", "run_in_background": true}),
            )
            .await;
        let first_id = first.result["job_id"].as_str().unwrap();
        let second_id = second.result["job_id"].as_str().unwrap();
        shell.jobs.cleanup.injected_failures.store(
            2 * u64::from(CLEANUP_ACKNOWLEDGEMENT_ATTEMPTS),
            Ordering::SeqCst,
        );

        let error = shell.jobs.kill_worktree(tmp.path()).await.unwrap_err();

        assert!(
            error.contains(first_id),
            "first job was not attempted: {error}"
        );
        assert!(
            error.contains(second_id),
            "second job was not attempted: {error}"
        );
        assert!(
            error.contains("not acknowledged after 3 attempts"),
            "{error}"
        );
        // Both jobs were closed with the failure on record: a second eviction
        // has nothing left to stop.
        assert_eq!(
            shell.jobs.cleanup.injected_failures.load(Ordering::SeqCst),
            0
        );
        for id in [first_id, second_id] {
            let output = output.run(&ctx, &json!({"job_id": id})).await;
            assert_eq!(output.result["running"], false, "{:?}", output.result);
            assert_eq!(output.result["killed"], true, "{:?}", output.result);
        }
        shell.jobs.kill_worktree(tmp.path()).await.unwrap();
    }

    #[tokio::test]
    async fn background_job_releases_callers_mutation_lane_after_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let started = tmp.path().join("started");
        let lane = Arc::new(tokio::sync::RwLock::new(()));
        let launch_guard = lane.clone().write_owned().await;
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, kill) = tools();
        let launched = shell
            .run(
                &ctx,
                &json!({
                    "command": "touch started; sleep 60",
                    "run_in_background": true
                }),
            )
            .await;
        let id = launched.result["job_id"].as_str().unwrap().to_string();
        drop(launch_guard);

        tokio::time::timeout(Duration::from_secs(2), async {
            while !started.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background shell did not reach its blocking command");

        let next_call = tokio::time::timeout(Duration::from_millis(100), lane.write_owned())
            .await
            .expect("a live background job retained the completed launch call's mutation lane");
        drop(next_call);
        let killed = kill.run(&ctx, &json!({"job_id": id})).await;
        assert_eq!(killed.status, trouve_protocol::ToolStatus::Ok);
    }

    #[cfg(target_os = "linux")]
    async fn wait_for_pid_file(path: &std::path::Path) -> u32 {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(path)
                    && let Ok(pid) = pid.trim().parse::<u32>()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("background shell should publish its descendant pid")
    }

    #[cfg(target_os = "linux")]
    async fn wait_for_process_exit(pid: u32) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while std::path::Path::new(&format!("/proc/{pid}")).exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("owned process did not exit");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn shell_kill_owns_daemonized_descendant_after_leader_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, output, kill) = tools();
        let launched = shell
            .run(
                &ctx,
                &json!({
                    "command": "nohup sleep 60 </dev/null >/dev/null 2>&1 & echo $! > child.pid",
                    "run_in_background": true
                }),
            )
            .await;
        let id = launched.result["job_id"].as_str().unwrap().to_string();
        let leader_pid = launched.result["pid"].as_u64().unwrap() as u32;
        let child_pid = wait_for_pid_file(&tmp.path().join("child.pid")).await;
        wait_for_process_exit(leader_pid).await;

        let state = output.run(&ctx, &json!({"job_id": id})).await;
        assert_eq!(state.result["running"], true);

        let killed = kill.run(&ctx, &json!({"job_id": id})).await;
        assert_eq!(killed.status, trouve_protocol::ToolStatus::Ok);
        wait_for_process_exit(child_pid).await;
    }

    /// Poll `shell_output` until the job reports that it is no longer running.
    async fn wait_for_job_exit(output: &ShellOutput, ctx: &ToolCtx, id: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state = output.run(ctx, &json!({"job_id": id})).await;
                if state.result["running"] == false {
                    break state.result;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("background job did not finish")
    }

    #[cfg(target_os = "linux")]
    fn reported_pids(result: &Value, field: &str) -> Vec<u32> {
        result[field]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|process| process["pid"].as_u64())
                    .map(|pid| pid as u32)
                    .collect()
            })
            .unwrap_or_default()
    }

    #[cfg(target_os = "linux")]
    fn process_exists(pid: u32) -> bool {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    #[cfg(target_os = "linux")]
    fn require_setsid() {
        assert!(
            trouve_agents::process_env::find_executable("setsid").is_some(),
            "setsid is required"
        );
    }

    /// Start a daemon in its own session and return only once it is there:
    /// until it has called `setsid()` it is still a member of the call's
    /// process group and is stopped with the call.
    #[cfg(target_os = "linux")]
    const SETSID_DAEMON: &str = "setsid sh -c 'echo $$ > child.pid; exec sleep 60' \
        </dev/null >/dev/null 2>&1 & while [ ! -s child.pid ]; do sleep 0.01; done";

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn background_job_releases_setsid_descendant_until_worktree_eviction() {
        require_setsid();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, output, kill) = tools();
        let launched = shell
            .run(
                &ctx,
                &json!({"command": SETSID_DAEMON, "run_in_background": true}),
            )
            .await;
        let id = launched.result["job_id"].as_str().unwrap().to_string();
        let child_pid = wait_for_pid_file(&tmp.path().join("child.pid")).await;

        // The daemon left the session: the job completes without it.
        let state = wait_for_job_exit(&output, &ctx, &id).await;
        assert_eq!(state["exit_code"], 0, "{state:?}");
        assert_eq!(state["killed"], false);
        assert_eq!(reported_pids(&state, "detached"), vec![child_pid]);
        assert!(
            state["note"]
                .as_str()
                .is_some_and(|note| note.starts_with("Released 1 detached process (")),
            "{state:?}"
        );
        assert!(process_exists(child_pid));

        let killed = kill.run(&ctx, &json!({"job_id": id})).await;
        assert_eq!(killed.status, trouve_protocol::ToolStatus::Ok);
        assert_eq!(killed.result["already_finished"], true);
        assert!(process_exists(child_pid));

        // Evicting the worktree stops what its session released.
        shell.jobs.kill_worktree(tmp.path()).await.unwrap();
        wait_for_process_exit(child_pid).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn foreground_call_releases_setsid_descendant_and_reports_it() {
        require_setsid();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        let started = std::time::Instant::now();
        let res = shell
            .run(&ctx, &json!({"command": SETSID_DAEMON, "timeout_secs": 5}))
            .await;
        assert_eq!(
            res.status,
            trouve_protocol::ToolStatus::Ok,
            "{:?}",
            res.result
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the call waited for the released daemon"
        );
        assert_eq!(res.result["exit_code"], 0);
        let child_pid = wait_for_pid_file(&tmp.path().join("child.pid")).await;
        assert_eq!(reported_pids(&res.result, "detached"), vec![child_pid]);
        assert!(
            res.result["note"]
                .as_str()
                .is_some_and(|note| note.starts_with("Released 1 detached process (")),
            "{:?}",
            res.result
        );
        assert!(process_exists(child_pid));

        shell.jobs.kill_worktree(tmp.path()).await.unwrap();
        wait_for_process_exit(child_pid).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn foreground_call_does_not_wait_for_pipes_held_by_a_released_daemon() {
        require_setsid();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        // No stdout/stderr redirection: the daemon inherits the call's pipes.
        let command = "echo started; setsid sh -c 'echo $$ > child.pid; exec sleep 60' \
            </dev/null & while [ ! -s child.pid ]; do sleep 0.01; done";
        let started = std::time::Instant::now();
        let res = shell
            .run(&ctx, &json!({"command": command, "timeout_secs": 5}))
            .await;
        assert_eq!(
            res.status,
            trouve_protocol::ToolStatus::Ok,
            "{:?}",
            res.result
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the call waited for a pipe the released daemon holds"
        );
        assert_eq!(res.result["exit_code"], 0);
        assert_eq!(res.result["stdout"], "started\n");
        let child_pid = wait_for_pid_file(&tmp.path().join("child.pid")).await;
        assert_eq!(reported_pids(&res.result, "detached"), vec![child_pid]);

        shell.jobs.kill_worktree(tmp.path()).await.unwrap();
        wait_for_process_exit(child_pid).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn same_session_escapee_is_killed_with_the_call_and_reported() {
        assert!(
            trouve_agents::process_env::find_executable("bash").is_some(),
            "bash is required"
        );
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        // Job control moves the background job into its own process group
        // without starting a new session.
        let command = "bash -c 'set -m; sleep 60 </dev/null >/dev/null 2>&1 & echo $! > child.pid'";
        let res = shell
            .run(&ctx, &json!({"command": command, "timeout_secs": 5}))
            .await;
        assert_eq!(
            res.status,
            trouve_protocol::ToolStatus::Ok,
            "{:?}",
            res.result
        );
        let child_pid = wait_for_pid_file(&tmp.path().join("child.pid")).await;
        assert_eq!(
            reported_pids(&res.result, "killed_escaped"),
            vec![child_pid]
        );
        assert!(reported_pids(&res.result, "detached").is_empty());
        assert!(
            res.result["note"]
                .as_str()
                .is_some_and(|note| note.starts_with("Killed 1 escaped process (")),
            "{:?}",
            res.result
        );
        wait_for_process_exit(child_pid).await;
    }

    #[tokio::test]
    async fn foreground_cleanup_gives_up_after_the_acknowledgement_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        shell.jobs.cleanup.injected_failures.store(
            u64::from(CLEANUP_ACKNOWLEDGEMENT_ATTEMPTS),
            Ordering::SeqCst,
        );

        let res = tokio::time::timeout(
            Duration::from_secs(2),
            shell.run(&ctx, &json!({"command": "sleep 5", "timeout_secs": 0})),
        )
        .await
        .expect("an unacknowledged cleanup must not hold the call indefinitely");

        assert_eq!(res.status, trouve_protocol::ToolStatus::Error);
        let error = res.result["error"].as_str().unwrap();
        assert!(
            error.contains("was not acknowledged after 3 attempts"),
            "{error}"
        );
        assert!(
            error.contains("injected shell process-tree cleanup failure"),
            "{error}"
        );
        assert_eq!(
            shell.jobs.pending.lock().unwrap().len(),
            1,
            "the failed foreground cleanup was not retained"
        );

        shell.jobs.kill_worktree(tmp.path()).await.unwrap();
        assert!(
            shell.jobs.pending.lock().unwrap().is_empty(),
            "worktree cleanup did not release the retained tree"
        );
    }

    #[tokio::test]
    async fn worktree_eviction_waits_for_foreground_tree_handoff() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = Arc::new(JobRegistry::default());
        let mut handoff = registry.begin_foreground(tmp.path()).unwrap();
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg("sleep 60");
        let child = Arc::new(tokio::sync::Mutex::new(
            spawn_process_tree(&mut command).unwrap(),
        ));
        registry
            .cleanup
            .injected_failures
            .store(1, Ordering::SeqCst);

        let eviction = {
            let registry = registry.clone();
            let worktree = tmp.path().to_path_buf();
            tokio::spawn(async move { registry.kill_worktree(&worktree).await })
        };
        tokio::task::yield_now().await;
        assert!(!eviction.is_finished());

        registry.retain_foreground_tree(tmp.path(), child, &mut handoff);
        drop(handoff);
        eviction.await.unwrap().unwrap();
        assert!(
            registry.pending.lock().unwrap().is_empty(),
            "eviction missed the foreground tree transferred while it waited"
        );
    }

    #[tokio::test]
    async fn cancelled_eviction_releases_its_foreground_exclusion() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = Arc::new(JobRegistry::default());
        let handoff = registry.begin_foreground(tmp.path()).unwrap();
        let eviction = {
            let registry = registry.clone();
            let worktree = tmp.path().to_path_buf();
            tokio::spawn(async move { registry.kill_worktree(&worktree).await })
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            while !registry
                .foreground_handoffs
                .state
                .lock()
                .unwrap()
                .evicting
                .contains_key(tmp.path())
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("eviction never published its exclusion");

        eviction.abort();
        assert!(eviction.await.unwrap_err().is_cancelled());
        drop(handoff);
        assert!(registry.begin_foreground(tmp.path()).is_ok());
    }

    #[tokio::test]
    async fn overlapping_evictions_keep_foreground_excluded_until_both_finish() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = JobRegistry::default();
        let first = registry
            .foreground_handoffs
            .begin_eviction(tmp.path())
            .await;
        let second = registry
            .foreground_handoffs
            .begin_eviction(tmp.path())
            .await;

        drop(first);
        assert!(registry.begin_foreground(tmp.path()).is_err());
        drop(second);
        assert!(registry.begin_foreground(tmp.path()).is_ok());
    }

    #[tokio::test]
    async fn shell_admission_reaps_a_settled_foreground_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = JobRegistry::default();
        let mut handoff = registry.begin_foreground(tmp.path()).unwrap();
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg("true");
        let child = Arc::new(tokio::sync::Mutex::new(
            spawn_process_tree(&mut command).unwrap(),
        ));
        registry.retain_foreground_tree(tmp.path(), child, &mut handoff);
        drop(handoff);

        tokio::time::timeout(Duration::from_secs(2), async {
            while !registry.pending.lock().unwrap().is_empty() {
                registry.reap_settled_pending();
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("settled foreground tree was not opportunistically reaped");
    }

    #[tokio::test]
    async fn foreground_admission_reserves_capacity_before_retention() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = JobRegistry::default();
        let handoffs: Vec<ForegroundHandoff> = (0..MAX_PENDING_FOREGROUND_TREES)
            .map(|_| registry.begin_foreground(tmp.path()).unwrap())
            .collect();

        let error = registry
            .begin_foreground(tmp.path())
            .err()
            .expect("capacity must reject another foreground tree");
        assert!(
            error.contains("foreground process trees are awaiting cleanup"),
            "{error}"
        );

        drop(handoffs);
        assert!(registry.begin_foreground(tmp.path()).is_ok());
    }

    #[tokio::test]
    async fn lifetime_cap_closes_the_job_after_the_acknowledgement_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, output, _) = tools();
        shell.jobs.cleanup.injected_failures.store(
            u64::from(CLEANUP_ACKNOWLEDGEMENT_ATTEMPTS),
            Ordering::SeqCst,
        );
        let launched = shell
            .spawn_background_with_lifetime(&ctx, "sleep 60", Duration::from_millis(100))
            .await;
        let id = launched.result["job_id"].as_str().unwrap().to_string();

        let state = wait_for_job_exit(&output, &ctx, &id).await;
        assert_eq!(state["killed"], true, "{state:?}");
        assert_eq!(state["exit_code"], -1);
        assert!(
            state["cleanup_warning"]
                .as_str()
                .is_some_and(|warning| warning.contains("not acknowledged after 3 attempts")),
            "{state:?}"
        );
        assert!(
            state["note"]
                .as_str()
                .is_some_and(|note| note.starts_with("Warning: process-tree cleanup")),
            "{state:?}"
        );
    }

    #[tokio::test]
    async fn shell_kill_retries_an_unacknowledged_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, output, kill) = tools();
        let res = shell
            .run(
                &ctx,
                &json!({"command": "sleep 60", "run_in_background": true}),
            )
            .await;
        let id = res.result["job_id"].as_str().unwrap().to_string();
        shell
            .jobs
            .cleanup
            .injected_failures
            .store(1, Ordering::SeqCst);

        let res = kill.run(&ctx, &json!({"job_id": id})).await;
        assert_eq!(
            res.status,
            trouve_protocol::ToolStatus::Ok,
            "{:?}",
            res.result
        );
        assert_eq!(res.result["killed"], true);

        let state = output.run(&ctx, &json!({"job_id": id})).await;
        assert_eq!(state.result["running"], false, "{:?}", state.result);
        assert!(
            state.result["cleanup_warning"].is_null(),
            "{:?}",
            state.result
        );
    }

    #[tokio::test]
    async fn shell_kill_closes_the_job_after_the_acknowledgement_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, output, kill) = tools();
        let res = shell
            .run(
                &ctx,
                &json!({"command": "sleep 60", "run_in_background": true}),
            )
            .await;
        let id = res.result["job_id"].as_str().unwrap().to_string();
        shell.jobs.cleanup.injected_failures.store(
            u64::from(CLEANUP_ACKNOWLEDGEMENT_ATTEMPTS),
            Ordering::SeqCst,
        );

        let res = tokio::time::timeout(
            Duration::from_secs(2),
            kill.run(&ctx, &json!({"job_id": id})),
        )
        .await
        .expect("an unacknowledged cleanup must not hold shell_kill indefinitely");
        assert_eq!(res.status, trouve_protocol::ToolStatus::Error);
        let error = res.result["error"].as_str().unwrap();
        assert!(error.starts_with("cannot kill "), "{error}");
        assert!(
            error.contains("not acknowledged after 3 attempts"),
            "{error}"
        );

        // The job is closed: nobody keeps polling a job that cannot be killed.
        let state = output.run(&ctx, &json!({"job_id": id})).await;
        assert_eq!(state.result["running"], false, "{:?}", state.result);
        assert_eq!(state.result["killed"], true);
        assert_eq!(state.result["exit_code"], -1);
        assert!(
            state.result["cleanup_warning"]
                .as_str()
                .is_some_and(|warning| warning.contains("not acknowledged after 3 attempts")),
            "{:?}",
            state.result
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn worktree_eviction_tolerates_a_released_daemon_that_already_exited() {
        require_setsid();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        let res = shell
            .run(&ctx, &json!({"command": SETSID_DAEMON, "timeout_secs": 5}))
            .await;
        assert_eq!(
            res.status,
            trouve_protocol::ToolStatus::Ok,
            "{:?}",
            res.result
        );
        let child_pid = wait_for_pid_file(&tmp.path().join("child.pid")).await;
        assert_eq!(reported_pids(&res.result, "detached"), vec![child_pid]);

        assert_eq!(unsafe { libc::kill(child_pid as i32, libc::SIGKILL) }, 0);
        wait_for_process_exit(child_pid).await;

        shell.jobs.kill_worktree(tmp.path()).await.unwrap();
    }

    /// A daemon handed over after its worktree was evicted (its tree was
    /// still finishing while `kill_worktree` ran) is stopped rather than
    /// left to outlive the session, and the result says so instead of
    /// claiming it keeps running.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn daemon_released_after_worktree_eviction_is_stopped() {
        require_setsid();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        // Nothing to stop yet; this only puts the eviction on record.
        shell.jobs.kill_worktree(tmp.path()).await.unwrap();

        let res = shell
            .run(&ctx, &json!({"command": SETSID_DAEMON, "timeout_secs": 5}))
            .await;
        assert_eq!(
            res.status,
            trouve_protocol::ToolStatus::Ok,
            "{:?}",
            res.result
        );
        let child_pid = wait_for_pid_file(&tmp.path().join("child.pid")).await;
        assert_eq!(
            reported_pids(&res.result, "stopped_after_eviction"),
            vec![child_pid]
        );
        assert!(res.result.get("detached").is_none(), "{:?}", res.result);
        let note = res.result["note"].as_str().unwrap_or_default();
        assert!(
            note.starts_with("Stopping 1 detached process")
                && note.contains("after the session worktree was removed"),
            "{note}"
        );
        wait_for_process_exit(child_pid).await;
    }

    /// An eviction stays on record while a call started from the worktree
    /// is in flight, however many other worktrees are evicted meanwhile.
    #[tokio::test]
    async fn eviction_stays_on_record_while_a_call_is_in_flight() {
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let jobs = JobRegistry::default();
        // One remembered eviction: the next one would push ours out unless
        // its in-flight ownership protects it.
        jobs.detached.state.lock().unwrap().evicted_limit = 1;
        let in_flight = InFlightCall::begin(&jobs.detached, tmp.path());

        jobs.kill_worktree(tmp.path()).await.unwrap();
        jobs.kill_worktree(other.path()).await.unwrap();
        {
            let state = jobs.detached.state.lock().unwrap();
            let evicted: Vec<&Path> = state.evicted.iter().map(PathBuf::as_path).collect();
            assert_eq!(
                evicted,
                vec![tmp.path()],
                "in-flight eviction was forgotten"
            );
        }

        // With nothing in flight the record is trimmed to the limit again.
        drop(in_flight);
        jobs.kill_worktree(other.path()).await.unwrap();
        let state = jobs.detached.state.lock().unwrap();
        assert_eq!(state.evicted.len(), 1);
        assert_eq!(state.evicted[0], other.path());
    }

    /// A job closed after its cleanup went unacknowledged is not skipped at
    /// worktree eviction: its tree was never proven empty, and eviction is
    /// the last chance to stop it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn worktree_eviction_retries_a_job_closed_without_acknowledgement() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, output, kill) = tools();
        let res = shell
            .run(
                &ctx,
                &json!({"command": "exec sleep 60", "run_in_background": true}),
            )
            .await;
        let id = res.result["job_id"].as_str().unwrap().to_string();
        let leader_pid = res.result["pid"].as_u64().unwrap() as u32;
        shell.jobs.cleanup.injected_failures.store(
            u64::from(CLEANUP_ACKNOWLEDGEMENT_ATTEMPTS),
            Ordering::SeqCst,
        );
        let res = kill.run(&ctx, &json!({"job_id": id})).await;
        assert_eq!(res.status, trouve_protocol::ToolStatus::Error);
        let state = output.run(&ctx, &json!({"job_id": id})).await;
        assert_eq!(state.result["running"], false, "{:?}", state.result);
        assert!(
            process_exists(leader_pid),
            "the injected failures killed the tree"
        );

        shell.jobs.kill_worktree(tmp.path()).await.unwrap();
        wait_for_process_exit(leader_pid).await;
        let job = shell.jobs.jobs.lock().unwrap()[&id].handle.clone();
        assert!(!job.output.lock().unwrap().cleanup_pending);

        // Nothing left to retry: another eviction leaves the job alone.
        shell
            .jobs
            .cleanup
            .injected_failures
            .store(1, Ordering::SeqCst);
        shell.jobs.kill_worktree(tmp.path()).await.unwrap();
        assert_eq!(
            shell.jobs.cleanup.injected_failures.load(Ordering::SeqCst),
            1,
            "an acknowledged job was terminated again"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropping_the_registry_asks_released_daemons_to_exit() {
        require_setsid();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let child_pid = {
            let (shell, _, _) = tools();
            let res = shell
                .run(&ctx, &json!({"command": SETSID_DAEMON, "timeout_secs": 5}))
                .await;
            assert_eq!(
                res.status,
                trouve_protocol::ToolStatus::Ok,
                "{:?}",
                res.result
            );
            let child_pid = wait_for_pid_file(&tmp.path().join("child.pid")).await;
            assert!(process_exists(child_pid));
            child_pid
        };
        wait_for_process_exit(child_pid).await;
    }

    /// A released daemon keeps forking after the hand-over. Its workers are
    /// on no record, but they hold the tree's sentinel, which the registry
    /// retains for exactly this: eviction stops them too.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn worktree_eviction_stops_workers_forked_by_a_released_daemon() {
        require_setsid();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        let command = "setsid sh -c 'echo $$ > child.pid; sleep 0.3; sleep 60 & echo $! > worker.pid; wait' \
            </dev/null >/dev/null 2>&1 & while [ ! -s child.pid ]; do sleep 0.01; done";
        let res = shell
            .run(&ctx, &json!({"command": command, "timeout_secs": 5}))
            .await;
        assert_eq!(
            res.status,
            trouve_protocol::ToolStatus::Ok,
            "{:?}",
            res.result
        );
        let daemon_pid = wait_for_pid_file(&tmp.path().join("child.pid")).await;
        assert!(
            reported_pids(&res.result, "detached").contains(&daemon_pid),
            "{:?}",
            res.result
        );
        let worker_pid = wait_for_pid_file(&tmp.path().join("worker.pid")).await;
        assert!(process_exists(worker_pid));

        shell.jobs.kill_worktree(tmp.path()).await.unwrap();
        wait_for_process_exit(worker_pid).await;
        wait_for_process_exit(daemon_pid).await;
    }

    #[cfg(target_os = "linux")]
    thread_local! {
        /// Where [`RecordingSubscriber`] writes the current thread's records.
        static CAPTURED_LOG: std::cell::RefCell<Option<Arc<Mutex<Vec<String>>>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Records every field of every tracing event and span emitted on a
    /// capturing thread, one line per record. Installed as the process-wide
    /// default: a thread-local default would leave a callsite first reached
    /// by another test's thread cached as disabled.
    #[cfg(target_os = "linux")]
    struct RecordingSubscriber;

    #[cfg(target_os = "linux")]
    impl RecordingSubscriber {
        /// Capture this thread's records until the returned lines are dropped.
        fn capture() -> Arc<Mutex<Vec<String>>> {
            static INSTALLED: std::sync::Once = std::sync::Once::new();
            INSTALLED.call_once(|| {
                let _ = tracing::subscriber::set_global_default(RecordingSubscriber);
            });
            let lines: Arc<Mutex<Vec<String>>> = Arc::default();
            CAPTURED_LOG.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&lines)));
            lines
        }

        fn record(&self, fields: &dyn Fn(&mut dyn tracing::field::Visit)) {
            struct Line(String);
            impl tracing::field::Visit for Line {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    use std::fmt::Write as _;
                    write!(self.0, " {}={value:?}", field.name()).unwrap();
                }
            }
            CAPTURED_LOG.with(|slot| {
                let Some(lines) = slot.borrow().as_ref().map(Arc::clone) else {
                    return;
                };
                let mut line = Line(String::new());
                fields(&mut line);
                lines.lock().unwrap().push(line.0);
            });
        }
    }

    #[cfg(target_os = "linux")]
    impl tracing::Subscriber for RecordingSubscriber {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            self.record(&|line| span.record(line));
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
            self.record(&|line| values.record(line));
        }

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            self.record(&|line| event.record(line));
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// The command line that started a daemon may carry secrets, and the
    /// daemon's lifecycle is logged long after the call that saw the command
    /// returned: at release, when a worker it forked is found, and at
    /// eviction. None of those records carries the command.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn detached_lifecycle_logs_never_carry_the_command() {
        require_setsid();
        let lines = RecordingSubscriber::capture();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        let secret = "hunter2-do-not-log";
        // The daemon and its worker ignore SIGTERM so that eviction reaches
        // the SIGKILL path too.
        let command = format!(
            "TOKEN={secret}; setsid sh -c 'trap \"\" TERM; echo $$ > child.pid; sleep 0.3; \
             sleep 60 & echo $! > worker.pid; wait' </dev/null >/dev/null 2>&1 & \
             while [ ! -s child.pid ]; do sleep 0.01; done"
        );
        let res = shell
            .run(&ctx, &json!({"command": command, "timeout_secs": 5}))
            .await;
        assert_eq!(
            res.status,
            trouve_protocol::ToolStatus::Ok,
            "{:?}",
            res.result
        );
        let daemon_pid = wait_for_pid_file(&tmp.path().join("child.pid")).await;
        let worker_pid = wait_for_pid_file(&tmp.path().join("worker.pid")).await;

        shell.jobs.kill_worktree(tmp.path()).await.unwrap();
        wait_for_process_exit(worker_pid).await;
        wait_for_process_exit(daemon_pid).await;

        CAPTURED_LOG.with(|slot| slot.borrow_mut().take());
        let lines = lines.lock().unwrap();
        for expected in [
            "released a detached process from a shell call",
            "forked another after the hand-over",
            "ignored SIGTERM at worktree eviction",
        ] {
            assert!(
                lines.iter().any(|line| line.contains(expected)),
                "no record of {expected:?} in:\n{}",
                lines.join("\n")
            );
        }
        let leaks: Vec<&String> = lines.iter().filter(|line| line.contains(secret)).collect();
        assert!(leaks.is_empty(), "the command reached the logs: {leaks:?}");
    }

    /// A daemon chooses the name it shows in `/proc/<pid>/comm` and could
    /// put inherited secrets there. Results and lifecycle records name it
    /// by its executable instead. A script run through its shebang gets the
    /// script's file name as its `comm`, which plants the name without a
    /// helper that calls `prctl`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn results_and_logs_never_carry_the_name_a_daemon_chose() {
        use std::os::unix::fs::PermissionsExt as _;

        require_setsid();
        let lines = RecordingSubscriber::capture();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        let secret = "hunter2-secret";
        let script = tmp.path().join(secret);
        // The daemon ignores SIGTERM so that eviction logs the escalation,
        // which names the process too.
        std::fs::write(
            &script,
            "#!/bin/sh\ntrap \"\" TERM\necho $$ > child.pid\nsleep 60\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let res = shell
            .run(
                &ctx,
                &json!({
                    "command": format!(
                        "setsid ./{secret} </dev/null >/dev/null 2>&1 & \
                         while [ ! -s child.pid ]; do sleep 0.01; done"
                    ),
                    "timeout_secs": 5,
                }),
            )
            .await;
        assert_eq!(
            res.status,
            trouve_protocol::ToolStatus::Ok,
            "{:?}",
            res.result
        );
        let daemon_pid = wait_for_pid_file(&tmp.path().join("child.pid")).await;
        let comm = std::fs::read_to_string(format!("/proc/{daemon_pid}/comm")).unwrap();
        assert_eq!(comm.trim(), secret, "fixture did not plant its name");
        let interpreter = std::fs::read_link(format!("/proc/{daemon_pid}/exe")).unwrap();
        let interpreter = interpreter.file_name().unwrap().to_str().unwrap();

        assert!(
            reported_pids(&res.result, "detached").contains(&daemon_pid),
            "{:?}",
            res.result
        );
        let names: Vec<&str> = res.result["detached"]
            .as_array()
            .unwrap()
            .iter()
            .map(|process| process["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&interpreter), "{names:?}");
        let rendered = res.result.to_string();
        assert!(
            !rendered.contains(secret),
            "the chosen name reached the result: {rendered}"
        );
        assert!(
            res.result["note"]
                .as_str()
                .unwrap()
                .contains(&format!("{interpreter} pid {daemon_pid}")),
            "{:?}",
            res.result["note"]
        );

        shell.jobs.kill_worktree(tmp.path()).await.unwrap();
        wait_for_process_exit(daemon_pid).await;

        CAPTURED_LOG.with(|slot| slot.borrow_mut().take());
        let lines = lines.lock().unwrap();
        for expected in [
            "released a detached process from a shell call",
            "ignored SIGTERM at worktree eviction",
        ] {
            assert!(
                lines.iter().any(|line| line.contains(expected)),
                "no record of {expected:?} in:\n{}",
                lines.join("\n")
            );
        }
        assert!(
            lines
                .iter()
                .any(|line| line.contains(&format!("name={interpreter}"))),
            "no record names the daemon by its executable in:\n{}",
            lines.join("\n")
        );
        let leaks: Vec<&String> = lines.iter().filter(|line| line.contains(secret)).collect();
        assert!(
            leaks.is_empty(),
            "the chosen name reached the logs: {leaks:?}"
        );
    }

    /// Above its threshold the record is pruned of what has exited, never
    /// trimmed: a daemon that is still alive stays until its worktree is
    /// evicted.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn pruning_the_record_never_drops_a_live_daemon() {
        require_setsid();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, _) = tools();
        shell.jobs.detached.state.lock().unwrap().prune_threshold = 1;
        let mut daemons = Vec::new();
        for directory in ["a", "b"] {
            // Braces keep the daemon's `&` from backgrounding the `cd` too.
            let command =
                format!("mkdir -p {directory} && cd {directory} && {{ {SETSID_DAEMON}; }}");
            let res = shell
                .run(&ctx, &json!({"command": command, "timeout_secs": 5}))
                .await;
            assert_eq!(
                res.status,
                trouve_protocol::ToolStatus::Ok,
                "{:?}",
                res.result
            );
            daemons.push(wait_for_pid_file(&tmp.path().join(directory).join("child.pid")).await);
        }
        {
            let state = shell.jobs.detached.state.lock().unwrap();
            let mut recorded: Vec<u32> = state
                .entries
                .iter()
                .map(|entry| entry.process.pid as u32)
                .collect();
            recorded.sort_unstable();
            let mut expected = daemons.clone();
            expected.sort_unstable();
            assert_eq!(
                recorded, expected,
                "a live daemon was dropped from the record"
            );
            assert_eq!(state.sentinels.len(), 2);
        }
        for pid in &daemons {
            assert!(process_exists(*pid));
        }

        shell.jobs.kill_worktree(tmp.path()).await.unwrap();
        for pid in daemons {
            wait_for_process_exit(pid).await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn lifetime_cap_owns_daemonized_descendant_after_leader_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, output, _) = tools();
        let launched = shell
            .spawn_background_with_lifetime(
                &ctx,
                "nohup sleep 60 </dev/null >/dev/null 2>&1 & echo $! > child.pid",
                Duration::from_secs(1),
            )
            .await;
        let id = launched.result["job_id"].as_str().unwrap().to_string();
        let leader_pid = launched.result["pid"].as_u64().unwrap() as u32;
        let child_pid = wait_for_pid_file(&tmp.path().join("child.pid")).await;
        wait_for_process_exit(leader_pid).await;

        wait_for_process_exit(child_pid).await;
        let state = output.run(&ctx, &json!({"job_id": id})).await;
        assert_eq!(state.result["running"], false);
        assert_eq!(state.result["killed"], true);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn killing_job_terminates_descendants() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            worktree: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, _, kill) = tools();
        let res = shell
            .run(
                &ctx,
                &json!({
                    "command": "sleep 60 & child=$!; echo $child > child.pid; wait $child",
                    "run_in_background": true
                }),
            )
            .await;
        let id = res.result["job_id"].as_str().unwrap().to_string();
        let child_pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(tmp.path().join("child.pid")) {
                    break pid.trim().parse::<u32>().unwrap();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();

        let res = kill.run(&ctx, &json!({"job_id": id})).await;
        assert_eq!(res.status, trouve_protocol::ToolStatus::Ok);
        tokio::time::timeout(Duration::from_secs(5), async {
            while std::path::Path::new(&format!("/proc/{child_pid}")).exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("descendant survived process-group kill");
    }

    #[tokio::test]
    async fn jobs_are_scoped_to_their_worktree() {
        let tmp1 = tempfile::tempdir().unwrap();
        let tmp2 = tempfile::tempdir().unwrap();
        let ctx1 = ToolCtx {
            worktree: tmp1.path().to_path_buf(),
            ..Default::default()
        };
        let ctx2 = ToolCtx {
            worktree: tmp2.path().to_path_buf(),
            ..Default::default()
        };
        let (shell, output, kill) = tools();

        let res = shell
            .run(
                &ctx1,
                &json!({"command": "sleep 60", "run_in_background": true}),
            )
            .await;
        let id = res.result["job_id"].as_str().unwrap().to_string();

        let res = output.run(&ctx2, &json!({"job_id": id})).await;
        assert_eq!(res.status, trouve_protocol::ToolStatus::Error);
        let res = kill.run(&ctx2, &json!({"job_id": id})).await;
        assert_eq!(res.status, trouve_protocol::ToolStatus::Error);

        // Clean up.
        let res = kill.run(&ctx1, &json!({"job_id": id})).await;
        assert_eq!(res.status, trouve_protocol::ToolStatus::Ok);
    }
}
