//! In-memory model: parent pipelines, their per-stack child pipelines, and the
//! failed jobs of each. All mutation goes through the `apply_*` methods so the
//! poller and the webhook receiver share one set of rules.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Job {
    pub id: u64,
    pub name: String,
    pub stage: String,
    pub allow_failure: bool,
    /// GitLab's `failure_reason` (script_failure, runner_system_failure, ...).
    pub reason: String,
}

/// Maximum number of longest-running jobs shown per pipeline.
pub const MAX_RUNNING: usize = 10;

/// A job that was running when its pipeline was last checked.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Running {
    pub id: u64,
    pub name: String,
    pub started: i64,
    /// The tags its runner had to have, as in `Waiting::tags`.
    #[serde(default)]
    pub tags: String,
}

/// A job that waits for a runner.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Queued {
    pub id: u64,
    pub name: String,
    /// Since when it has been waiting (0 if unknown).
    pub since: i64,
}

/// The jobs of a pipeline that need a runner with one set of tags: those that
/// wait for one, and how long those that are running waited.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Waiting {
    /// The tags a runner needs to have, sorted, with a space in between.
    pub tags: String,
    /// The jobs that wait for a runner; none if there are only running ones.
    pub jobs: u32,
    /// When the first of them was queued (0 if unknown).
    pub since: i64,
    /// For how many seconds each of the running jobs waited for its runner,
    /// shortest first. The jobs still waiting say little about how long a job
    /// waits, as the ones that got a runner quickly are no longer among them.
    #[serde(default)]
    pub started: Vec<u32>,
    /// The waiting jobs themselves, the one that has waited longest first.
    #[serde(default)]
    pub listed: Vec<Queued>,
}

/// Snapshot of a pipeline's running and pending jobs as of `Pipeline::active_at`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Active {
    /// The running jobs GitLab listed, longest-running first.
    pub running: Vec<Running>,
    /// All running jobs, listed or not.
    pub running_total: u32,
    /// GitLab listed only some of the running jobs, so one that is missing
    /// from `running` may still be running.
    #[serde(default)]
    pub partial: bool,
    /// Count of pending jobs and the earliest queued timestamp (0 if unknown).
    pub pending: u32,
    pub pending_since: i64,
    /// The pending and running jobs GitLab listed, by the tags they need, in
    /// the order of the tags. Those are not all of `pending` if the list is
    /// cut off.
    #[serde(default)]
    pub waiting: Vec<Waiting>,
}

impl Active {
    pub fn is_empty(&self) -> bool {
        self.running_total == 0 && self.pending == 0
    }
}

/// Most runs kept for one kind of job; older ones are dropped.
const MAX_RUNS: usize = 9;
/// A job that ended between two looks at its pipeline further apart than this
/// (the service was down, say) is not timed.
const MAX_GAP: i64 = 900;
/// Fewest earlier runs to say how long a job usually takes, and the margin a
/// slow job has to exceed that by: the end of a run is only known to within a
/// few minutes.
const MIN_RUNS: usize = 3;
const SLACK: i64 = 600;

/// How long earlier runs of one kind of job took (see `State::durations`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Runs {
    /// When the newest of them ended.
    pub last: i64,
    /// (job id, seconds), oldest first.
    pub took: Vec<(u64, u32)>,
}

/// What the earlier runs of a kind of job say about how long it takes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Usual {
    pub median: i64,
    pub runs: usize,
}

impl Usual {
    /// Whether the runs are enough to say how long the job usually takes. One
    /// or two are not: a time shown next to a job has to be one that the job
    /// can be held against, so it takes as many runs as calling the job slow.
    pub fn enough(&self) -> bool {
        self.runs >= MIN_RUNS
    }

    /// Whether a job that has been running for `secs` takes clearly longer
    /// than before: over twice the median. The longest earlier run is not
    /// looked at, as a single odd one (a job that hung and was retried, say)
    /// would hide every slow job after it.
    pub fn exceeded(&self, secs: i64) -> bool {
        self.enough() && secs > 2 * self.median + SLACK
    }
}

/// The key of `State::durations`: the stack and the package a job builds.
/// `paraview@6.0.1 /ta4wlyp Data and Vis SDK` in `data-vis-sdk` is
/// `data-vis-sdk paraview`, so that a new version or another hash of a package
/// is compared with the earlier ones. Other jobs go by their first word.
fn kind(stack: &str, job: &str) -> String {
    let word = job.split(' ').next().unwrap_or(job);
    format!("{stack} {}", word.split('@').next().unwrap_or(word))
}

/// Notes how long `jobs` took, which were running at `seen` and had ended by
/// `gone`: until halfway between the two. Failed jobs are left out, as a
/// failure says little about how long the job takes. Returns whether any was noted.
fn record<'a>(
    durations: &mut BTreeMap<String, Runs>,
    stack: &str,
    failed: &[Job],
    jobs: impl Iterator<Item = &'a Running>,
    seen: i64,
    gone: i64,
) -> bool {
    if seen == 0 || gone < seen || gone - seen > MAX_GAP {
        return false;
    }
    let mut any = false;
    for job in jobs.filter(|j| !failed.iter().any(|f| f.id == j.id)) {
        let runs = durations.entry(kind(stack, &job.name)).or_default();
        let secs = (seen + (gone - seen) / 2 - job.started).max(0);
        runs.took.retain(|(id, _)| *id != job.id);
        runs.took.push((job.id, secs.min(u32::MAX as i64) as u32));
        let extra = runs.took.len().saturating_sub(MAX_RUNS);
        runs.took.drain(..extra);
        runs.last = runs.last.max(gone);
        any = true;
    }
    any
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Child {
    pub id: u64,
    pub status: String,
    pub created: i64,
    pub updated: i64,
    pub failed: Vec<Job>,
    pub truncated: bool,
    /// Failed jobs need (re)fetching.
    pub jobs_dirty: bool,
    /// Local time the failed jobs were last requested.
    pub checked: i64,
    /// Job counts (retried attempts excluded): all, finished, failed.
    #[serde(default)]
    pub jobs_total: u32,
    #[serde(default)]
    pub jobs_done: u32,
    #[serde(default)]
    pub jobs_failed: u32,
    #[serde(default)]
    pub active: Active,
}

/// The parent job that writes the jobs of a stack is named after it with this
/// suffix; the trigger job that starts them has `-build`.
const GENERATE: &str = "-generate";

/// How far the generate job of a stack without a child pipeline is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Generate {
    /// It runs, since then.
    Running(i64),
    /// It waits for a runner, since then (0 if unknown).
    Waiting(i64),
    /// It is not among the running and waiting jobs of the parent: it waits
    /// for an earlier job, or was not listed.
    Unknown,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Stack {
    pub name: String,
    /// Status of the trigger job in the parent; used until a child exists.
    pub status: String,
    pub child: Option<Child>,
}

impl Stack {
    pub fn effective_status(&self) -> &str {
        self.child.as_ref().map_or(&self.status, |c| &c.status)
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Pipeline {
    pub id: u64,
    #[serde(rename = "ref")]
    pub ref_: String,
    pub sha: String,
    pub status: String,
    pub source: String,
    pub created: i64,
    pub updated: i64,
    pub stacks: Vec<Stack>,
    /// Failed jobs of the parent itself (generate jobs and the like).
    pub failed: Vec<Job>,
    pub truncated: bool,
    /// For PR pipelines GitLab builds a test merge commit; this is the PR head
    /// it was made from (the commit people see on GitHub).
    pub head: Option<String>,
    pub commit_dirty: bool,
    pub bridges_dirty: bool,
    pub jobs_dirty: bool,
    /// Job counts of the children need (re)fetching.
    #[serde(default)]
    pub counts_dirty: bool,
    /// Job counts were requested since the pipeline last changed.
    #[serde(default)]
    pub counted: bool,
    pub checked: i64,
    /// Running and waiting jobs of the parent itself (generate jobs).
    #[serde(default)]
    pub active: Active,
    /// Timestamp when `active` was last fetched for this pipeline and its children (0 if never).
    #[serde(default)]
    pub active_at: i64,
}

impl Pipeline {
    /// Count of non-final stacks whose child pipeline has not started yet.
    /// While non-zero, the reported total job count is only a lower bound.
    pub fn unstarted(&self) -> usize {
        self.stacks.iter().filter(|s| s.child.is_none() && !is_final(&s.status)).count()
    }

    /// The non-final stacks whose child pipeline has not started yet, with how
    /// far the job that generates it is, as of `active_at`.
    pub fn ungenerated(&self) -> Vec<(&str, Generate)> {
        let a = &self.active;
        let unstarted = self.stacks.iter().filter(|s| s.child.is_none() && !is_final(&s.status));
        unstarted
            .map(|s| {
                let job = format!("{}{GENERATE}", s.name);
                let queued = || a.waiting.iter().flat_map(|w| &w.listed).find(|j| j.name == job);
                let state = match (a.running.iter().find(|j| j.name == job), queued()) {
                    (Some(j), _) => Generate::Running(j.started),
                    (None, Some(j)) => Generate::Waiting(j.since),
                    (None, None) => Generate::Unknown,
                };
                (s.name.as_str(), state)
            })
            .collect()
    }

    /// (finished, all) jobs across the child pipelines, once counted.
    pub fn jobs_progress(&self) -> Option<(u32, u32)> {
        let children = || self.stacks.iter().filter_map(|s| s.child.as_ref());
        let total: u32 = children().map(|c| c.jobs_total).sum();
        (total > 0).then(|| (children().map(|c| c.jobs_done).sum(), total))
    }

    /// Names of scopes ("the parent pipeline" and/or stack names) with pending
    /// failed-jobs requests.
    pub fn loading(&self) -> Vec<&str> {
        let mut out = Vec::new();
        if self.jobs_dirty {
            out.push("the parent pipeline");
        }
        for s in &self.stacks {
            if s.child.as_ref().map_or(false, |c| c.jobs_dirty) {
                out.push(s.name.as_str());
            }
        }
        out
    }

    /// Non-empty `Active` snapshots for the parent (`""`) and each child stack.
    /// Returns empty once the pipeline has finished.
    pub fn active(&self) -> Vec<(&str, &Active)> {
        if self.active_at == 0 || is_final(&self.status) {
            return Vec::new();
        }
        let children = self.stacks.iter().filter_map(|s| Some((s.name.as_str(), &s.child.as_ref()?.active)));
        std::iter::once(("", &self.active)).chain(children).filter(|(_, a)| !a.is_empty()).collect()
    }

    /// Hard failures across the parent and all children.
    pub fn failed_count(&self) -> usize {
        let hard = |jobs: &[Job]| jobs.iter().filter(|j| !j.allow_failure).count();
        hard(&self.failed)
            + self
                .stacks
                .iter()
                .filter_map(|s| s.child.as_ref())
                .map(|c| hard(&c.failed))
                .sum::<usize>()
    }
}

/// What the list endpoints and webhooks tell us about one pipeline.
#[derive(Clone, Debug)]
pub struct Info {
    pub id: u64,
    pub ref_: String,
    pub sha: String,
    pub status: String,
    pub source: String,
    pub created: i64,
    pub updated: i64,
}

pub struct Bridge {
    pub id: u64,
    pub name: String,
    pub status: String,
    /// (id, status, created, updated)
    pub downstream: Option<(u64, String, i64, i64)>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, Copy)]
pub enum Task {
    Parent {
        id: u64,
        commit: bool,
        bridges: bool,
        jobs: bool,
        #[serde(default)]
        counts: bool,
    },
    Child { parent: u64, id: u64 },
    /// Fetch the end of a failed job's log.
    Log { job: u64 },
}

#[derive(Serialize, Deserialize, Default)]
pub struct State {
    pub pipelines: BTreeMap<u64, Pipeline>,
    /// Watermarks (GitLab `updated_at`) for the two incremental list polls.
    pub wm_parents: i64,
    pub wm_children: i64,
    /// Currently executing task. Persisted in snapshots so an interrupted task
    /// is requeued after a restart (its dirty flags were already cleared).
    pub inflight: Option<Task>,
    /// Timestamp of the last low-priority job-count backfill for finished pipelines.
    #[serde(skip)]
    pub trickled: i64,
    /// Cached GitHub `owner:branch` labels by PR number (empty string = not found).
    #[serde(default)]
    pub labels: BTreeMap<u64, String>,
    /// Failed job IDs already processed for log excerpts (`true` = excerpt written,
    /// `false` = unavailable).
    #[serde(default)]
    pub excerpts: BTreeMap<u64, bool>,
    /// Retry schedule `(next_retry_at, attempt_count)` for unarchived job logs.
    #[serde(default)]
    pub excerpt_retry: BTreeMap<u64, (i64, u8)>,
    /// How long finished jobs took, by stack and package (see `kind`), to tell
    /// whether a running job is slower than usual. It is filled in from what is
    /// read for running pipelines anyway: a job that was running at one look and
    /// is not at the next has ended in between.
    #[serde(default)]
    pub durations: BTreeMap<String, Runs>,
    /// The most jobs seen running at once on runners with one set of tags, by
    /// those tags and by day (days since 1970). Nothing says how many runners
    /// there are, so this stands in for it: the bays painted on the floor of
    /// `/floor`. It is a lower bound, as GitLab lists at most 100 running jobs
    /// of a stack.
    #[serde(default)]
    pub peaks: BTreeMap<String, BTreeMap<i64, u32>>,
    /// Whether log excerpt fetching is enabled.
    #[serde(skip)]
    pub want_excerpts: bool,
    #[serde(skip)]
    pub child_parent: HashMap<u64, u64>,
    /// Refs whose pages must be re-rendered.
    #[serde(skip)]
    pub dirty_refs: HashSet<String>,
    /// Bumped on every change; lets the snapshot writer skip idle periods.
    #[serde(skip)]
    pub version: u64,
}

/// Initial retry delay for unarchived logs; doubles on each retry (7 retries ≈ 21 hours).
const EXCERPT_RETRY_SECS: i64 = 600;
const EXCERPT_RETRIES: u8 = 7;

/// `pr8031_some/branch` -> (8031, "some/branch"): the naming scheme of the
/// GitHub -> GitLab mirror.
pub fn pr_ref(ref_: &str) -> Option<(u64, &str)> {
    let rest = ref_.strip_prefix("pr")?;
    let (num, branch) = rest.split_once('_')?;
    if num.is_empty() || num.len() > 12 || !num.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((num.parse().ok()?, branch))
}

/// Only these states can have failed jobs worth a request. `success` pipelines
/// only contain allowed failures, `canceled` ones keep whatever we saw before.
fn wants_jobs(status: &str) -> bool {
    matches!(status, "failed" | "running" | "canceling")
}

fn is_active(status: &str) -> bool {
    matches!(status, "running" | "canceling")
}

fn is_final(status: &str) -> bool {
    matches!(status, "success" | "failed" | "canceled" | "skipped")
}

fn sort_jobs(jobs: &mut [Job]) {
    jobs.sort_by(|a, b| {
        (a.allow_failure, &a.name, a.id).cmp(&(b.allow_failure, &b.name, b.id))
    });
}

/// Returns the jobs that were running when last looked and ended with the
/// pipeline. Those of a canceled pipeline were stopped, so they are not among them.
fn set_child_status(c: &mut Child, status: &str) -> Vec<Running> {
    if c.status != status {
        c.status = status.to_string();
    }
    c.jobs_dirty = wants_jobs(status);
    let mut ended = Vec::new();
    if is_final(status) {
        ended = std::mem::take(&mut c.active).running;
        if !matches!(status, "success" | "failed") {
            ended.clear();
        }
    }
    if status == "success" {
        c.failed.clear();
        c.truncated = false;
    }
    ended
}

/// Sets the status of the child pipeline of stack `i`, and notes how long the
/// jobs took that ended with it.
fn set_stack_status(durations: &mut BTreeMap<String, Runs>, p: &mut Pipeline, i: usize, status: &str) -> bool {
    let seen = p.active_at;
    let Some(Stack { name, child: Some(c), .. }) = p.stacks.get_mut(i) else {
        return false;
    };
    let ended = set_child_status(c, status);
    record(durations, name, &c.failed, ended.iter(), seen, c.updated.max(seen))
}

/// The parent of a child pipeline and the index of the child's stack in it.
fn child_stack<'a>(
    pipelines: &'a mut BTreeMap<u64, Pipeline>,
    child_parent: &HashMap<u64, u64>,
    id: u64,
) -> Option<(&'a mut Pipeline, usize)> {
    let p = pipelines.get_mut(child_parent.get(&id)?)?;
    let i = p.stacks.iter().position(|s| s.child.as_ref().map_or(false, |c| c.id == id))?;
    Some((p, i))
}

fn set_parent_status(p: &mut Pipeline, status: &str) {
    if p.status != status {
        p.status = status.to_string();
    }
    p.bridges_dirty = true;
    p.jobs_dirty = wants_jobs(status);
    // Running: progress. Just finished: the final size of the pipeline.
    p.counts_dirty = is_active(status) || is_final(status);
    if is_final(status) {
        p.active = Active::default();
    }
    if status == "success" {
        p.failed.clear();
        p.truncated = false;
    }
}

impl State {
    /// Call after deserializing a snapshot.
    pub fn reindex(&mut self) {
        // Retry previously failed excerpt lookups on restart in case the failure was transient.
        self.excerpts.retain(|_, have| *have);
        self.excerpt_retry.clear();
        if let Some(task) = self.inflight.take() {
            self.requeue(task);
        }
        // Counts of over 1,000 jobs used to be stored as 1,001, the most GitLab
        // counts to: ask for the size of a finished pipeline that has one again.
        let cut = crate::gitlab::COUNT_LIMIT + 1;
        for p in self.pipelines.values_mut() {
            let mut children = p.stacks.iter().filter_map(|s| s.child.as_ref());
            if children.any(|c| c.jobs_total == cut || c.jobs_done == cut) {
                p.counted = false;
            }
        }
        self.child_parent.clear();
        for p in self.pipelines.values() {
            for c in p.stacks.iter().filter_map(|s| s.child.as_ref()) {
                self.child_parent.insert(c.id, p.id);
            }
            self.dirty_refs.insert(p.ref_.clone());
        }
    }

    fn touch(&mut self, ref_: &str) {
        self.version += 1;
        if !self.dirty_refs.contains(ref_) {
            self.dirty_refs.insert(ref_.to_string());
        }
    }

    fn child_mut(&mut self, id: u64) -> Option<(&mut Child, String)> {
        let (p, i) = child_stack(&mut self.pipelines, &self.child_parent, id)?;
        let ref_ = p.ref_.clone();
        p.stacks[i].child.as_mut().map(|c| (c, ref_))
    }

    /// How long the earlier runs of a job like this one took, if any are known.
    pub fn usual(&self, stack: &str, job: &str) -> Option<Usual> {
        let runs = self.durations.get(&kind(stack, job))?;
        let mut took: Vec<i64> = runs.took.iter().map(|(_, secs)| *secs as i64).collect();
        took.sort_unstable();
        let (low, high) = (*took.get(took.len().checked_sub(1)? / 2)?, took[took.len() / 2]);
        Some(Usual { median: (low + high) / 2, runs: took.len() })
    }

    /// PR numbers whose GitHub label has not been looked up yet.
    pub fn missing_labels(&self) -> std::collections::BTreeSet<u64> {
        self.pipelines
            .values()
            .filter_map(|p| pr_ref(&p.ref_).map(|(n, _)| n))
            .filter(|n| !self.labels.contains_key(n))
            .collect()
    }

    pub fn set_label(&mut self, number: u64, label: String) {
        self.labels.insert(number, label);
        let refs: Vec<String> = self
            .pipelines
            .values()
            .filter(|p| pr_ref(&p.ref_).map(|(n, _)| n) == Some(number))
            .map(|p| p.ref_.clone())
            .collect();
        for ref_ in refs {
            self.touch(&ref_);
        }
    }

    /// `owner:branch` for a mirrored PR branch, once known. Test branches reuse
    /// numbers of unrelated PRs, so the branch part has to agree.
    pub fn label(&self, ref_: &str) -> Option<&str> {
        let (number, branch) = pr_ref(ref_)?;
        let label = self.labels.get(&number)?;
        (label.split_once(':')?.1 == branch).then_some(label.as_str())
    }

    /// A top-level pipeline as seen by the list poll. Returns whether anything changed.
    pub fn apply_parent(&mut self, a: Info) -> bool {
        match self.pipelines.get_mut(&a.id) {
            Some(p) => {
                if a.updated <= p.updated && a.status == p.status {
                    return false;
                }
                p.updated = p.updated.max(a.updated);
                set_parent_status(p, &a.status);
            }
            None => {
                let jobs_dirty = wants_jobs(&a.status);
                let counts_dirty = is_active(&a.status);
                self.pipelines.insert(
                    a.id,
                    Pipeline {
                        id: a.id,
                        ref_: a.ref_.clone(),
                        sha: a.sha,
                        status: a.status,
                        source: a.source,
                        created: a.created,
                        updated: a.updated,
                        stacks: Vec::new(),
                        failed: Vec::new(),
                        truncated: false,
                        head: None,
                        commit_dirty: pr_ref(&a.ref_).is_some(),
                        bridges_dirty: true,
                        jobs_dirty,
                        counts_dirty,
                        counted: false,
                        checked: 0,
                        active: Active::default(),
                        active_at: 0,
                    },
                );
            }
        }
        self.touch(&a.ref_);
        true
    }

    /// Updates state from a child pipeline list entry. If the child is unknown,
    /// marks matching parent pipelines to re-fetch their trigger jobs.
    pub fn apply_child(&mut self, a: Info) -> bool {
        if let Some((p, i)) = child_stack(&mut self.pipelines, &self.child_parent, a.id) {
            let Some(c) = p.stacks[i].child.as_mut() else { return false };
            if a.updated <= c.updated && a.status == c.status {
                return false;
            }
            c.updated = c.updated.max(a.updated);
            let ref_ = p.ref_.clone();
            set_stack_status(&mut self.durations, p, i, &a.status);
            self.touch(&ref_);
            return true;
        }
        let mut found = false;
        for p in self.pipelines.values_mut() {
            if p.id < a.id && p.sha == a.sha && p.ref_ == a.ref_ {
                p.bridges_dirty = true;
                found = true;
            }
        }
        if found {
            self.version += 1;
        }
        found
    }

    /// A pipeline webhook. Webhooks carry no usable `updated_at`, so only the
    /// status is taken and the detail fetch is scheduled.
    pub fn apply_pipeline_event(&mut self, a: Info, parent: Option<u64>) -> bool {
        if let Some(pid) = parent {
            if let Some((p, i)) = child_stack(&mut self.pipelines, &self.child_parent, a.id) {
                let ref_ = p.ref_.clone();
                set_stack_status(&mut self.durations, p, i, &a.status);
                self.touch(&ref_);
                return true;
            }
            return match self.pipelines.get_mut(&pid) {
                Some(p) => {
                    p.bridges_dirty = true;
                    self.version += 1;
                    true
                }
                None => false,
            };
        }
        if a.source == "parent_pipeline" {
            return false;
        }
        match self.pipelines.get_mut(&a.id) {
            Some(p) => set_parent_status(p, &a.status),
            None => {
                // `updated` stays at creation time so the next list poll wins.
                let mut a = a.clone();
                a.updated = a.created;
                return self.apply_parent(a);
            }
        }
        self.touch(&a.ref_);
        true
    }

    /// A job webhook: keeps the failed list current without any API request.
    pub fn apply_job_event(&mut self, pipeline: u64, job: Job, status: &str) -> bool {
        let (list, ref_) = if let Some(p) = self.pipelines.get_mut(&pipeline) {
            let ref_ = p.ref_.clone();
            (&mut p.failed, ref_)
        } else if let Some((c, ref_)) = self.child_mut(pipeline) {
            (&mut c.failed, ref_)
        } else {
            return false;
        };
        let before = list.len();
        match status {
            "failed" => {
                if list.contains(&job) {
                    return false;
                }
                // A newer attempt of the same job replaces older ones.
                if list.iter().any(|j| j.name == job.name && j.id > job.id) {
                    return false;
                }
                list.retain(|j| j.name != job.name);
                list.push(job);
                sort_jobs(list);
            }
            // A retry (new id, same name) or a late success supersedes the failure.
            "created" | "pending" | "running" | "success" => {
                list.retain(|j| !(j.name == job.name && j.id <= job.id));
                if list.len() == before {
                    return false;
                }
            }
            _ => return false,
        }
        self.touch(&ref_);
        true
    }

    /// Result of the commit lookup: the PR head a test merge was built from.
    pub fn apply_commit(&mut self, parent: u64, head: Option<String>) {
        if let Some(p) = self.pipelines.get_mut(&parent) {
            if p.head != head {
                p.head = head;
                let ref_ = p.ref_.clone();
                self.touch(&ref_);
            }
        }
    }

    /// Result of `GET pipelines/:id/bridges`.
    pub fn apply_bridges(&mut self, parent: u64, mut bridges: Vec<Bridge>) {
        let Some(p) = self.pipelines.get_mut(&parent) else {
            return;
        };
        // Retried trigger jobs show up twice; the newest one wins.
        bridges.sort_by(|a, b| (&a.name, b.id).cmp(&(&b.name, a.id)));
        bridges.dedup_by(|b, a| a.name == b.name);

        let mut old: HashMap<u64, Child> = p
            .stacks
            .drain(..)
            .filter_map(|s| s.child)
            .map(|c| (c.id, c))
            .collect();
        let mut added = Vec::new();
        let seen = p.active_at;
        for b in bridges {
            let name = b.name.strip_suffix("-build").unwrap_or(&b.name).to_string();
            let child = b.downstream.map(|(id, status, created, updated)| match old.remove(&id) {
                Some(mut c) => {
                    if updated > c.updated || (updated == c.updated && status != c.status) {
                        c.updated = updated;
                        let ended = set_child_status(&mut c, &status);
                        record(&mut self.durations, &name, &c.failed, ended.iter(), seen, updated.max(seen));
                    }
                    c
                }
                None => {
                    added.push(id);
                    Child {
                        id,
                        jobs_dirty: wants_jobs(&status),
                        status,
                        created,
                        updated,
                        failed: Vec::new(),
                        truncated: false,
                        checked: 0,
                        jobs_total: 0,
                        jobs_done: 0,
                        jobs_failed: 0,
                        active: Active::default(),
                    }
                }
            });
            p.stacks.push(Stack { name, status: b.status, child });
        }
        let ref_ = p.ref_.clone();
        for id in old.into_keys() {
            self.child_parent.remove(&id);
        }
        for id in added {
            self.child_parent.insert(id, parent);
        }
        self.touch(&ref_);
    }

    /// Applies GraphQL job counts for the parent and its children. Also marks
    /// failed-job lists dirty wherever the reported failure count differs from
    /// what we have cached.
    pub fn apply_counts(&mut self, parent: u64, own_failed: u32, counts: Vec<(u64, u32, u32, u32)>) {
        let Some(p) = self.pipelines.get_mut(&parent) else {
            return;
        };
        let mut changed = false;
        if !p.truncated && p.failed.len() as u32 != own_failed && wants_jobs(&p.status) {
            p.jobs_dirty = true;
        }
        for (id, total, done, failed) in counts {
            let Some(c) = p.stacks.iter_mut().filter_map(|s| s.child.as_mut()).find(|c| c.id == id) else {
                // A child we have not seen: the trigger jobs need re-reading.
                p.bridges_dirty = true;
                continue;
            };
            changed |= (c.jobs_total, c.jobs_done, c.jobs_failed) != (total, done, failed);
            (c.jobs_total, c.jobs_done, c.jobs_failed) = (total, done, failed);
            if !c.truncated && c.failed.len() as u32 != failed && wants_jobs(&c.status) {
                c.jobs_dirty = true;
            }
        }
        let ref_ = p.ref_.clone();
        if changed {
            self.touch(&ref_);
        }
    }

    /// Records running and pending jobs for a pipeline and its children as of `at`.
    pub fn apply_active(&mut self, parent: u64, at: i64, own: Active, children: Vec<(u64, Active)>) {
        let Some(p) = self.pipelines.get_mut(&parent) else {
            return;
        };
        if is_final(&p.status) {
            return;
        }
        // Mark dirty whenever active jobs exist, since displayed durations depend on `at`.
        let mut changed = p.active_at == 0 || p.active != own || !own.is_empty();
        // A job that is no longer listed has ended, unless the list is cut off
        // or the pipeline is being canceled.
        let seen = p.active_at;
        let mut ended = |stack: &str, failed: &[Job], status: &str, old: &Active, new: &Active| {
            let gone = old.running.iter().filter(|j| !new.running.iter().any(|n| n.id == j.id));
            !new.partial && status != "canceling" && record(&mut self.durations, stack, failed, gone, seen, at)
        };
        let mut timed = ended("", &p.failed, &p.status, &p.active, &own);
        p.active = own;
        p.active_at = at;
        for (id, active) in children {
            let stack = p.stacks.iter_mut().find(|s| s.child.as_ref().map_or(false, |c| c.id == id));
            let Some(Stack { name, child: Some(c), .. }) = stack else { continue };
            if !is_final(&c.status) {
                changed |= c.active != active || !active.is_empty();
                timed |= p.status != "canceling" && ended(name, &c.failed, &c.status, &c.active, &active);
                c.active = active;
            }
        }
        let ref_ = p.ref_.clone();
        self.note_peaks(at);
        if changed {
            self.touch(&ref_);
        } else if timed {
            self.version += 1;
        }
    }

    /// How many jobs are running on runners with each set of tags, in all
    /// running pipelines, as far as GitLab listed them. Each pipeline is read
    /// at its own time, so this is only roughly one moment.
    pub fn running_by_tags(&self) -> BTreeMap<&str, u32> {
        let mut out = BTreeMap::new();
        for p in self.pipelines.values() {
            for job in p.active().into_iter().flat_map(|(_, a)| &a.running) {
                *out.entry(job.tags.as_str()).or_default() += 1;
            }
        }
        out
    }

    /// Raises today's entry of `peaks` to what is running now.
    fn note_peaks(&mut self, now: i64) {
        let running: Vec<(String, u32)> = self.running_by_tags().into_iter().map(|(t, n)| (t.to_string(), n)).collect();
        for (tags, n) in running {
            let day = self.peaks.entry(tags).or_default().entry(now.div_euclid(86400)).or_default();
            *day = (*day).max(n);
        }
    }

    /// The most jobs seen running at once with each set of tags (see `peaks`).
    pub fn peak(&self, tags: &str) -> u32 {
        self.peaks.get(tags).and_then(|days| days.values().max()).copied().unwrap_or(0)
    }

    /// Result of `GET pipelines/:id/jobs?scope[]=failed` for a parent
    /// (`child == None`) or one of its children.
    pub fn apply_jobs(&mut self, parent: u64, child: Option<u64>, mut jobs: Vec<Job>, truncated: bool) {
        sort_jobs(&mut jobs);
        let Some(p) = self.pipelines.get_mut(&parent) else {
            return;
        };
        let ref_ = p.ref_.clone();
        let changed = match child {
            None => {
                let changed = p.failed != jobs || p.truncated != truncated;
                p.failed = jobs;
                p.truncated = truncated;
                changed
            }
            Some(id) => {
                let stack = p.stacks.iter_mut().find(|s| s.child.as_ref().map_or(false, |c| c.id == id));
                let Some(Stack { name, child: Some(c), .. }) = stack else {
                    return;
                };
                // A job that was timed before it was known to have failed.
                for job in &jobs {
                    if let Some(runs) = self.durations.get_mut(&kind(name, &job.name)) {
                        runs.took.retain(|(id, _)| *id != job.id);
                    }
                }
                let changed = c.failed != jobs || c.truncated != truncated;
                c.failed = jobs;
                c.truncated = truncated;
                changed
            }
        };
        if changed {
            self.touch(&ref_);
        }
    }

    /// Selects and claims the highest-priority pending task: dirty pipeline
    /// details first (newest pipeline first, parent before children), then the
    /// stalest running pipeline, then log excerpts and finished-pipeline counts.
    pub fn next_task(&mut self, now: i64, refresh: i64) -> Option<Task> {
        let task = self.pick(now, refresh);
        if task.is_some() {
            self.inflight = task;
            self.version += 1;
        }
        task
    }

    /// The task from `next_task` completed.
    pub fn done(&mut self) {
        self.inflight = None;
        self.version += 1;
    }

    fn pick(&mut self, now: i64, refresh: i64) -> Option<Task> {
        for p in self.pipelines.values_mut().rev() {
            if p.commit_dirty || p.bridges_dirty || p.jobs_dirty || p.counts_dirty {
                // `checked` is when the counts were last asked for. A task
                // without them leaves it alone, and takes them along if they
                // are due: while its stacks are being generated, a pipeline
                // has its trigger jobs read again for every new child, which
                // would otherwise put its counts off until all have come.
                let counts = p.counts_dirty || (is_active(&p.status) && p.checked + refresh <= now);
                let task = Task::Parent {
                    id: p.id,
                    commit: p.commit_dirty,
                    bridges: p.bridges_dirty,
                    jobs: p.jobs_dirty,
                    counts,
                };
                p.commit_dirty = false;
                p.bridges_dirty = false;
                p.jobs_dirty = false;
                p.counted |= counts;
                p.counts_dirty = false;
                if counts {
                    p.checked = now;
                }
                return Some(task);
            }
            let children = p.stacks.iter_mut().filter_map(|s| s.child.as_mut());
            if let Some(c) = children.filter(|c| c.jobs_dirty).max_by_key(|c| c.id) {
                c.jobs_dirty = false;
                c.checked = now;
                return Some(Task::Child { parent: p.id, id: c.id });
            }
        }

        let mut stale: Option<(i64, u64, Option<u64>)> = None;
        for p in self.pipelines.values() {
            if is_active(&p.status) && p.checked + refresh <= now && stale.map_or(true, |s| p.checked < s.0) {
                stale = Some((p.checked, p.id, None));
            }
            // Fallback refresh for active children (normally triggered via parent job counts).
            for c in p.stacks.iter().filter_map(|s| s.child.as_ref()) {
                if is_active(&c.status) && c.checked + 6 * refresh <= now && stale.map_or(true, |s| c.checked < s.0) {
                    stale = Some((c.checked, p.id, Some(c.id)));
                }
            }
        }
        let Some((_, parent, child)) = stale else {
            if let Some(job) = self.next_excerpt(now) {
                return Some(Task::Log { job });
            }
            // Idle backfill: fetch final job counts for already-finished pipelines
            // (newest first, rate-limited to one every 20 seconds).
            if now - self.trickled < 20 {
                return None;
            }
            let p = self.pipelines.values_mut().rev().find(|p| {
                !p.counted && is_final(&p.status) && p.stacks.iter().any(|s| s.child.is_some())
            })?;
            p.counted = true;
            self.trickled = now;
            return Some(Task::Parent { id: p.id, commit: false, bridges: false, jobs: false, counts: true });
        };
        let p = self.pipelines.get_mut(&parent)?;
        match child {
            Some(id) => {
                let c = p.stacks.iter_mut().filter_map(|s| s.child.as_mut()).find(|c| c.id == id)?;
                c.checked = now;
                Some(Task::Child { parent, id })
            }
            None => {
                p.checked = now;
                p.counted = true;
                // Trigger jobs only need re-reading while a stack may still spawn.
                // The parent's own failed jobs follow from the counts.
                let bridges = p.stacks.iter().any(|s| s.child.is_none() && !is_final(&s.status));
                Some(Task::Parent { id: parent, commit: false, bridges, jobs: false, counts: true })
            }
        }
    }

    /// All failed jobs with the pipeline they are listed under and their
    /// stack, newest pipeline first.
    fn failed_jobs(&self) -> impl Iterator<Item = (&Pipeline, Option<&str>, &Job)> {
        self.pipelines.values().rev().flat_map(|p| {
            let own = p.failed.iter().map(move |j| (p, None, j));
            let children = p.stacks.iter().flat_map(move |s| {
                let jobs = s.child.iter().flat_map(|c| c.failed.iter());
                jobs.map(move |j| (p, Some(s.name.as_str()), j))
            });
            own.chain(children)
        })
    }

    /// Returns the next failed job ID needing a log excerpt. Remains eligible
    /// until resolved by `set_excerpt` or deferred by `defer_excerpt`.
    fn next_excerpt(&self, now: i64) -> Option<u64> {
        if !self.want_excerpts {
            return None;
        }
        let waiting = |id: &u64| self.excerpt_retry.get(id).map_or(false, |(at, _)| *at > now);
        self.failed_jobs().map(|(_, _, j)| j.id).find(|id| !self.excerpts.contains_key(id) && !waiting(id))
    }

    /// Schedules a retry for an unarchived job log. Returns false and marks the
    /// excerpt unavailable once `EXCERPT_RETRIES` is exceeded.
    pub fn defer_excerpt(&mut self, job: u64, now: i64) -> bool {
        let tries = self.excerpt_retry.get(&job).map_or(0, |(_, tries)| *tries);
        self.version += 1;
        if tries >= EXCERPT_RETRIES {
            self.set_excerpt(job, false);
            return false;
        }
        self.excerpt_retry.insert(job, (now + (EXCERPT_RETRY_SECS << tries), tries + 1));
        true
    }

    /// A failed job and the name of its stack, if it is in a child pipeline.
    pub fn failed_job(&self, id: u64) -> Option<(&Job, Option<&str>)> {
        self.failed_jobs().find(|(_, _, j)| j.id == id).map(|(_, stack, j)| (j, stack))
    }

    /// Records whether an excerpt of the job's log is on the site.
    pub fn set_excerpt(&mut self, job: u64, have: bool) {
        let ref_ = self.failed_jobs().find(|(_, _, j)| j.id == job).map(|(p, _, _)| p.ref_.clone());
        self.excerpts.insert(job, have);
        self.excerpt_retry.remove(&job);
        self.version += 1;
        if let (Some(ref_), true) = (ref_, have) {
            self.touch(&ref_);
        }
    }

    pub fn has_excerpt(&self, job: u64) -> bool {
        self.excerpts.get(&job) == Some(&true)
    }

    pub fn failed_job_ids(&self) -> HashSet<u64> {
        self.failed_jobs().map(|(_, _, j)| j.id).collect()
    }

    /// Puts a failed task back in the queue.
    pub fn requeue(&mut self, task: Task) {
        self.inflight = None;
        self.version += 1;
        match task {
            Task::Parent { id, commit, bridges, jobs, counts } => {
                if let Some(p) = self.pipelines.get_mut(&id) {
                    p.counts_dirty |= counts;
                    p.commit_dirty |= commit;
                    p.bridges_dirty |= bridges;
                    p.jobs_dirty |= jobs;
                }
            }
            Task::Child { parent, id } => {
                if let Some(c) = self
                    .pipelines
                    .get_mut(&parent)
                    .and_then(|p| p.stacks.iter_mut().filter_map(|s| s.child.as_mut()).find(|c| c.id == id))
                {
                    c.jobs_dirty = true;
                }
            }
            // Remains eligible in next_excerpt without extra flags.
            Task::Log { .. } => {}
        }
    }

    pub fn remove(&mut self, parent: u64) {
        if let Some(p) = self.pipelines.remove(&parent) {
            for c in p.stacks.iter().filter_map(|s| s.child.as_ref()) {
                self.child_parent.remove(&c.id);
            }
            self.touch(&p.ref_);
        }
    }

    /// Drops everything not touched since `cutoff`.
    pub fn prune(&mut self, cutoff: i64) -> usize {
        let old: Vec<u64> = self
            .pipelines
            .values()
            .filter(|p| p.updated.max(p.created) < cutoff)
            .map(|p| p.id)
            .collect();
        for id in &old {
            self.remove(*id);
        }
        self.durations.retain(|_, runs| runs.last >= cutoff && !runs.took.is_empty());
        self.peaks.retain(|_, days| {
            days.retain(|day, _| (day + 1) * 86400 > cutoff);
            !days.is_empty()
        });
        if !old.is_empty() {
            let tracked: HashSet<u64> =
                self.pipelines.values().filter_map(|p| pr_ref(&p.ref_).map(|(n, _)| n)).collect();
            self.labels.retain(|n, _| tracked.contains(n));
        }
        old.len()
    }

    /// Number of pending detail requests (shown in sync status while backfilling).
    pub fn backlog(&self) -> usize {
        self.pipelines
            .values()
            .map(|p| {
                (p.commit_dirty || p.bridges_dirty || p.jobs_dirty || p.counts_dirty) as usize
                    + p.stacks
                        .iter()
                        .filter_map(|s| s.child.as_ref())
                        .filter(|c| c.jobs_dirty)
                        .count()
            })
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: u64, status: &str, updated: i64) -> Info {
        Info {
            id,
            ref_: "pr1_x".into(),
            sha: "abc".into(),
            status: status.into(),
            source: "push".into(),
            created: 100,
            updated,
        }
    }

    fn job(id: u64, name: &str) -> Job {
        Job { id, name: name.into(), stage: "s".into(), allow_failure: false, reason: "script_failure".into() }
    }

    fn bridge(id: u64, name: &str, status: &str, down: Option<(u64, &str)>) -> Bridge {
        Bridge {
            id,
            name: name.into(),
            status: status.into(),
            downstream: down.map(|(id, s)| (id, s.to_string(), 110, 120)),
        }
    }

    #[test]
    fn new_children_do_not_put_off_counts() {
        let mut s = State::default();
        s.apply_parent(info(10, "running", 100));
        let p = || Task::Parent { id: 10, commit: true, bridges: true, jobs: true, counts: true };
        assert_eq!(s.next_task(1000, 300), Some(p()));
        s.pipelines.get_mut(&10).unwrap().stacks.push(Stack { name: "e4s".into(), status: "created".into(), child: None });
        // A child every two minutes: its trigger jobs are read again each time,
        // and the counts go along once five minutes have passed since the last.
        let mut counted = Vec::new();
        for (i, at) in (1120..2000).step_by(120).enumerate() {
            s.apply_child(info(11 + i as u64, "running", at));
            match s.next_task(at, 300) {
                Some(Task::Parent { bridges: true, counts, .. }) => counted.push(counts),
                other => panic!("{other:?}"),
            }
            s.done();
        }
        assert_eq!(counted, [false, false, true, false, false, true, false, false]);
    }

    #[test]
    fn ungenerated_stacks() {
        let mut s = State::default();
        s.apply_parent(info(10, "running", 100));
        s.apply_bridges(
            10,
            vec![
                bridge(1, "e4s-build", "running", Some((11, "running"))),
                bridge(2, "hep-build", "created", None),
                bridge(3, "win-build", "created", None),
                bridge(4, "ml-build", "created", None),
                bridge(5, "old-build", "skipped", None),
            ],
        );
        let hep = Running { id: 7, name: "hep-generate".into(), started: 900, tags: String::new() };
        let win = Queued { id: 8, name: "win-generate".into(), since: 800 };
        let waiting = vec![Waiting { tags: "win".into(), jobs: 1, since: 800, listed: vec![win], ..Waiting::default() }];
        s.apply_active(10, 1000, Active { running: vec![hep], running_total: 1, pending: 1, waiting, ..Active::default() }, vec![]);
        let p = &s.pipelines[&10];
        assert_eq!(p.unstarted(), 3);
        assert_eq!(
            p.ungenerated(),
            [("hep", Generate::Running(900)), ("ml", Generate::Unknown), ("win", Generate::Waiting(800))]
        );
    }

    #[test]
    fn parent_child_flow() {
        let mut s = State::default();
        assert!(s.apply_parent(info(10, "running", 100)));
        assert!(!s.apply_parent(info(10, "running", 100)));
        // Unknown child with matching sha marks the parent's bridges dirty.
        s.pipelines.get_mut(&10).unwrap().bridges_dirty = false;
        s.pipelines.get_mut(&10).unwrap().jobs_dirty = false;
        assert!(s.apply_child(info(11, "running", 120)));
        assert_eq!(
            s.next_task(1000, 60),
            Some(Task::Parent { id: 10, commit: true, bridges: true, jobs: false, counts: true })
        );
        s.apply_commit(10, Some("def".into()));

        s.apply_bridges(
            10,
            vec![
                bridge(1, "e4s-build", "running", Some((11, "running"))),
                bridge(2, "hep-build", "skipped", None),
                bridge(3, "e4s-build", "failed", Some((9, "failed"))),
            ],
        );
        let p = &s.pipelines[&10];
        assert_eq!(p.stacks.len(), 2);
        assert_eq!(p.stacks[0].name, "e4s");
        assert_eq!(p.stacks[0].child.as_ref().unwrap().id, 9, "newest bridge wins");
        assert_eq!(s.child_parent.get(&9), Some(&10));

        // The failed child wants its jobs; then nothing is left until refresh is due.
        assert_eq!(s.next_task(1000, 60), Some(Task::Child { parent: 10, id: 9 }));
        s.apply_jobs(10, Some(9), vec![job(5, "zlib"), job(4, "hdf5")], false);
        assert_eq!(s.pipelines[&10].failed_count(), 2);
        assert_eq!(s.pipelines[&10].stacks[0].child.as_ref().unwrap().failed[0].name, "hdf5");
        assert_eq!(s.next_task(1000, 60), None);
        // The running parent becomes due for a refresh later.
        assert_eq!(
            s.next_task(1061, 60),
            Some(Task::Parent { id: 10, commit: false, bridges: false, jobs: false, counts: true })
        );
        assert_eq!(s.next_task(1061, 60), None);

        // Job counts: progress, and a mismatch with the failed list queues a re-read.
        s.apply_counts(10, 0, vec![(9, 40, 30, 2), (777, 5, 0, 0)]);
        assert_eq!(s.pipelines[&10].jobs_progress(), Some((30, 40)));
        assert_eq!(s.pipelines[&10].unstarted(), 0, "hep was skipped, nothing more to come");
        assert!(s.pipelines[&10].bridges_dirty, "unknown child");
        assert_eq!(s.pipelines[&10].loading(), Vec::<&str>::new(), "2 failed, 2 known");
        s.apply_counts(10, 1, vec![(9, 40, 31, 3)]);
        assert_eq!(s.pipelines[&10].loading(), ["the parent pipeline", "e4s"]);
        s.pipelines.get_mut(&10).unwrap().jobs_dirty = false;
        s.pipelines.get_mut(&10).unwrap().bridges_dirty = false;
        assert_eq!(s.next_task(1061, 60), Some(Task::Child { parent: 10, id: 9 }));

        // Child goes green: failures are dropped.
        assert!(s.apply_child(info(9, "success", 130)));
        assert_eq!(s.pipelines[&10].failed_count(), 0);

        assert_eq!(s.prune(50), 0);
        assert_eq!(s.prune(500), 1);
        assert!(s.child_parent.is_empty());
    }

    #[test]
    fn active_jobs() {
        let mut s = State::default();
        s.apply_parent(info(10, "running", 100));
        s.apply_bridges(10, vec![bridge(1, "e4s-build", "running", Some((11, "running")))]);
        let busy = Active {
            running: vec![Running { id: 5, name: "llvm".into(), started: 150, tags: "large x86_64".into() }],
            running_total: 1,
            partial: false,
            pending: 2,
            pending_since: 140,
            waiting: vec![Waiting { tags: "medium x86_64".into(), jobs: 2, since: 140, started: vec![10], listed: vec![] }],
        };
        s.dirty_refs.clear();
        s.apply_active(10, 200, Active::default(), vec![(11, busy.clone()), (99, busy.clone())]);
        let p = &s.pipelines[&10];
        assert_eq!((p.active_at, p.active()), (200, vec![("e4s", &busy)]));
        // How long a job has been running changes with the time alone.
        assert!(s.dirty_refs.remove("pr1_x"));
        s.apply_active(10, 500, Active::default(), vec![(11, busy.clone())]);
        assert!(s.dirty_refs.remove("pr1_x"));
        // When idle, repeated empty snapshots do not mark the ref dirty.
        s.apply_active(10, 800, Active::default(), vec![(11, Active::default())]);
        assert!(s.dirty_refs.remove("pr1_x"));
        s.apply_active(10, 1100, Active::default(), vec![(11, Active::default())]);
        assert!(s.dirty_refs.is_empty());

        // Finished pipelines clear active jobs regardless of previous snapshots.
        s.apply_active(10, 1400, busy.clone(), vec![(11, busy.clone())]);
        let mut child = info(11, "success", 300);
        child.source = "parent_pipeline".into();
        assert!(s.apply_child(child));
        assert_eq!(s.pipelines[&10].active(), vec![("", &busy)]);
        assert!(s.apply_parent(info(10, "failed", 400)));
        assert!(s.pipelines[&10].active().is_empty());
        s.apply_active(10, 1700, busy.clone(), vec![]);
        assert!(s.pipelines[&10].active.is_empty());
    }

    #[test]
    fn durations() {
        let mut s = State::default();
        s.apply_parent(info(10, "running", 100));
        s.apply_bridges(10, vec![bridge(1, "e4s-build", "running", Some((11, "running")))]);
        let run = |id, name: &str, started| Running { id, name: name.into(), started, tags: String::new() };
        let (llvm, zlib) = (run(5, "llvm@21.1.0 /abc E4S", 400), run(6, "zlib@1.3 /def E4S", 900));
        let (curl, hdf5) = (run(7, "curl@8 /ghi E4S", 950), run(8, "hdf5@1.14 /jkl E4S", 960));
        let listed = |jobs: &[&Running]| Active {
            running: jobs.iter().map(|j| (*j).clone()).collect(),
            running_total: jobs.len() as u32,
            ..Active::default()
        };
        s.apply_active(10, 1000, Active::default(), vec![(11, listed(&[&llvm, &zlib, &curl, &hdf5]))]);
        assert!(s.durations.is_empty());
        // zlib is no longer running at the next look: it ended in between.
        // curl failed, which is known by then; hdf5 is found to have failed later.
        s.apply_job_event(11, job(7, "curl@8 /ghi E4S"), "failed");
        s.apply_active(10, 1300, Active::default(), vec![(11, listed(&[&llvm]))]);
        let took = |s: &State, name: &str| s.usual("e4s", name).map(|u| (u.median, u.runs));
        assert_eq!(took(&s, "zlib@1.3 /def E4S"), Some((250, 1)));
        assert_eq!(took(&s, "zlib@1.4 /xyz E4S"), Some((250, 1)), "another version or hash of it");
        assert_eq!((s.usual("hep", "zlib@1.3 /def E4S"), took(&s, "curl@8 /ghi E4S")), (None, None));
        assert_eq!(took(&s, "hdf5@1.14 /jkl E4S"), Some((190, 1)));
        s.apply_jobs(10, Some(11), vec![job(7, "curl@8 /ghi E4S"), job(8, "hdf5@1.14 /jkl E4S")], false);
        assert_eq!(took(&s, "hdf5@1.14 /jkl E4S"), None);
        // A list that GitLab cut off does not say that a job ended.
        s.apply_active(10, 1600, Active::default(), vec![(11, Active { partial: true, running_total: 101, ..Active::default() })]);
        assert_eq!(took(&s, "llvm@21.1.0 /abc E4S"), None);
        // Nor does one read long after the last: the job ended at an unknown time.
        s.apply_active(10, 1900, Active::default(), vec![(11, listed(&[&llvm]))]);
        s.apply_active(10, 1900 + MAX_GAP + 1, Active::default(), vec![(11, listed(&[]))]);
        assert_eq!(took(&s, "llvm@21.1.0 /abc E4S"), None);
        // Jobs that ended together with their pipeline are timed up to then.
        let at = 1901 + MAX_GAP;
        s.apply_active(10, at, Active::default(), vec![(11, listed(&[&llvm]))]);
        assert!(s.apply_child(info(11, "failed", at + 100)));
        assert_eq!(took(&s, "llvm@21.1.0 /abc E4S"), Some((at + 50 - 400, 1)));
        // Those of a canceled pipeline were stopped.
        s.apply_parent(info(20, "running", 100));
        s.apply_bridges(20, vec![bridge(2, "hep-build", "running", Some((21, "running")))]);
        s.apply_active(20, 1000, Active::default(), vec![(21, listed(&[&llvm]))]);
        assert!(s.apply_child(info(21, "canceled", 1100)));
        assert_eq!(s.usual("hep", "llvm@21.1.0 /abc E4S"), None);

        // Only the last runs are kept, and their median is what counts.
        for (id, secs) in (100..).zip([9000, 3000, 3600, 3300, 7000, 3500, 3400, 3200, 3100, 3700]) {
            let job = run(id, "root@6 /mno E4S", 0);
            record(&mut s.durations, "e4s", &[], [&job].into_iter(), secs, secs);
        }
        let usual = s.usual("e4s", "root@6 /mno E4S").unwrap();
        assert_eq!((usual.median, usual.runs), (3400, MAX_RUNS));
        // Slow is more than twice the median, with a margin; one long run does not change that.
        assert!(!usual.exceeded(6800 + SLACK) && usual.exceeded(6801 + SLACK));
        let few = Usual { runs: MIN_RUNS - 1, ..usual };
        assert!(usual.enough() && !few.enough() && !few.exceeded(99999));
        s.durations.get_mut("e4s root").unwrap().took.remove(0);
        assert_eq!(s.usual("e4s", "root@6 /mno E4S").map(|u| (u.median, u.runs)), Some((3450, 8)));
        record(&mut s.durations, "e4s", &[], [&run(110, "root@6 /mno E4S", 0)].into_iter(), 3400, 3400);

        // They survive a restart, and are dropped when the last of them is too old.
        let mut s: State = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(s.usual("e4s", "root@6 /mno E4S"), Some(usual));
        s.prune(at + 100);
        assert_eq!(s.durations.keys().collect::<Vec<_>>(), ["e4s llvm", "e4s root"], "zlib ended at 1300");
        s.prune(at + 101);
        assert_eq!(s.durations.keys().collect::<Vec<_>>(), ["e4s root"]);
    }

    #[test]
    fn snapshot_requeues_inflight_task() {
        let mut s = State::default();
        s.apply_parent(info(10, "failed", 100));
        s.apply_parent(info(20, "success", 100));
        let first = s.next_task(1000, 60).unwrap();
        assert!(matches!(first, Task::Parent { id: 20, .. }), "newest first");
        // Snapshot taken while the request for 20 is in flight, then a restart.
        let mut s: State = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        s.reindex();
        assert_eq!(s.next_task(1000, 60), Some(first));
        s.done();
        assert!(matches!(s.next_task(1000, 60), Some(Task::Parent { id: 10, jobs: true, .. })));
        s.done();
        assert_eq!(s.next_task(1000, 60), None);
        assert_eq!(s.inflight, None);

        // Sizes of pipelines that were already finished trickle in, one per 20 s.
        for id in [10, 20] {
            s.apply_bridges(id, vec![bridge(id, "e4s-build", "success", Some((id + 1, "success")))]);
            s.pipelines.get_mut(&id).unwrap().counted = false;
        }
        let size = |id| Some(Task::Parent { id, commit: false, bridges: false, jobs: false, counts: true });
        assert_eq!(s.next_task(1000, 60), size(20));
        assert_eq!(s.next_task(1010, 60), None);
        assert_eq!(s.next_task(1020, 60), size(10));
        assert_eq!(s.next_task(1040, 60), None);

        // A size cut off at GitLab's counting limit is asked for again after a restart.
        s.apply_counts(10, 0, vec![(11, 1001, 1001, 0)]);
        s.apply_counts(20, 0, vec![(21, 40, 40, 0)]);
        s.reindex();
        assert_eq!(s.next_task(1060, 60), size(10));
        assert_eq!(s.next_task(1080, 60), None);
    }

    #[test]
    fn labels() {
        let mut s = State::default();
        s.apply_parent(info(10, "failed", 100));
        assert_eq!(s.missing_labels().into_iter().collect::<Vec<_>>(), [1]);
        s.dirty_refs.clear();
        s.set_label(1, "alice:x".into());
        assert_eq!(s.label("pr1_x"), Some("alice:x"));
        assert!(s.dirty_refs.contains("pr1_x") && s.missing_labels().is_empty());
        // A label for another branch (reused number) or "not found" is not shown.
        s.set_label(1, "bob:other".into());
        assert_eq!(s.label("pr1_x"), None);
        s.set_label(1, String::new());
        assert_eq!(s.label("pr1_x"), None);
        assert!(s.missing_labels().is_empty());
        s.prune(500);
        assert!(s.labels.is_empty());
    }

    #[test]
    fn excerpts() {
        let mut s = State::default();
        s.apply_parent(info(10, "failed", 100));
        s.apply_parent(info(20, "failed", 100));
        s.apply_bridges(10, vec![bridge(1, "e4s-build", "failed", Some((11, "failed")))]);
        s.apply_jobs(10, Some(11), vec![job(5, "zlib"), job(4, "hdf5")], false);
        s.apply_jobs(20, None, vec![job(7, "generate")], false);
        while s.next_task(1000, 60).is_some() {
            s.done();
        }
        // Off by default; when on, logs come last, newest pipeline first, and
        // a job stays next until an outcome is recorded.
        s.want_excerpts = true;
        assert_eq!(s.next_task(1000, 60), Some(Task::Log { job: 7 }));
        s.requeue(Task::Log { job: 7 });
        assert_eq!(s.next_task(1000, 60), Some(Task::Log { job: 7 }));
        s.dirty_refs.clear();
        s.set_excerpt(7, false);
        assert!(s.dirty_refs.is_empty() && !s.has_excerpt(7), "nothing to show");
        assert_eq!(s.next_task(1000, 60), Some(Task::Log { job: 4 }));
        assert_eq!(s.failed_job(4).map(|(j, stack)| (j.name.as_str(), stack)), Some(("hdf5", Some("e4s"))));
        s.set_excerpt(4, true);
        assert!(s.dirty_refs.contains("pr1_x") && s.has_excerpt(4));
        assert_eq!(s.next_task(1000, 60), Some(Task::Log { job: 5 }));
        s.set_excerpt(5, true);
        assert_eq!(s.next_task(1000, 60), None);
        // A pipeline with work to do goes before logs.
        s.apply_job_event(11, job(6, "curl"), "failed");
        s.pipelines.get_mut(&20).unwrap().jobs_dirty = true;
        assert!(matches!(s.next_task(1000, 60), Some(Task::Parent { id: 20, .. })));
        assert_eq!(s.next_task(1000, 60), Some(Task::Log { job: 6 }));
        assert!(s.apply_job_event(11, job(8, "zlib"), "running"));
        assert_eq!(s.failed_job_ids(), HashSet::from([4, 6, 7]));

        // Unarchived logs back off exponentially without blocking other work.
        assert!(s.defer_excerpt(6, 1000));
        assert_eq!(s.next_task(1599, 60), None);
        assert_eq!(s.next_task(1600, 60), Some(Task::Log { job: 6 }));
        assert!(s.defer_excerpt(6, 1600));
        assert_eq!(s.next_task(2799, 60), None);
        assert_eq!(s.next_task(2800, 60), Some(Task::Log { job: 6 }));
        // After max retries, mark the excerpt unavailable.
        let mut now = 2800;
        for _ in 2..EXCERPT_RETRIES {
            assert!(s.defer_excerpt(6, now));
            now = s.excerpt_retry[&6].0;
        }
        assert_eq!(now, 2800 + (4 + 8 + 16 + 32 + 64) * 600);
        assert!(!s.defer_excerpt(6, now) && s.excerpts[&6] == false && s.excerpt_retry.is_empty());
        assert_eq!(s.next_task(now, 60), None);
        // Restarting retries jobs that previously had no excerpt.
        s.reindex();
        assert_eq!(s.excerpts, BTreeMap::from([(4, true), (5, true)]));
        while matches!(s.next_task(now, 60), Some(Task::Parent { .. })) {
            s.done();
        }
        assert_eq!(s.inflight, Some(Task::Log { job: 7 }));
    }

    #[test]
    fn pr_refs() {
        assert_eq!(pr_ref("pr8031_hdf5_vol/cmake-defines"), Some((8031, "hdf5_vol/cmake-defines")));
        assert_eq!(pr_ref("develop"), None);
        assert_eq!(pr_ref("pr_x"), None);
        assert_eq!(pr_ref("prefix_1"), None);
    }

    #[test]
    fn job_events() {
        let mut s = State::default();
        s.apply_parent(info(10, "running", 100));
        s.apply_bridges(10, vec![bridge(1, "e4s-build", "running", Some((11, "running")))]);
        assert!(s.apply_job_event(11, job(5, "zlib"), "failed"));
        assert!(!s.apply_job_event(11, job(5, "zlib"), "failed"));
        assert!(!s.apply_job_event(99, job(5, "zlib"), "failed"));
        assert_eq!(s.pipelines[&10].failed_count(), 1);
        // Late event for an older attempt is ignored; a retry clears the failure.
        assert!(!s.apply_job_event(11, job(3, "zlib"), "failed"));
        assert!(s.apply_job_event(11, job(6, "zlib"), "pending"));
        assert_eq!(s.pipelines[&10].failed_count(), 0);
        // Parent-level job.
        assert!(s.apply_job_event(10, job(7, "e4s-generate"), "failed"));
        assert_eq!(s.pipelines[&10].failed.len(), 1);
    }

    #[test]
    fn pipeline_events() {
        let mut s = State::default();
        assert!(s.apply_pipeline_event(info(10, "running", 0), None));
        assert!(s.apply_pipeline_event(info(11, "running", 0), Some(10)));
        s.apply_bridges(10, vec![bridge(1, "e4s-build", "running", Some((11, "running")))]);
        assert!(s.apply_pipeline_event(info(11, "failed", 0), Some(10)));
        let c = s.pipelines[&10].stacks[0].child.as_ref().unwrap();
        assert_eq!((c.status.as_str(), c.jobs_dirty), ("failed", true));
        // The list poll later reports a real updated_at and still wins.
        assert!(s.apply_parent(info(10, "failed", 200)));
        assert_eq!(s.pipelines[&10].status, "failed");
    }
}
