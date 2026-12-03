//! GitLab REST client and the polling loop.
//!
//! In steady state, each poll makes two list requests (parent and child
//! pipelines updated since the watermark) plus detail requests for changed
//! pipelines. All requests share one keep-alive connection, sequentially.
//!
//! When no higher-priority tasks are pending, the poller fetches the tail of
//! each failed job's log once and writes an excerpt to the output directory.

use crate::state::{Active, Bridge, Info, Job, Queued, Running, Task, Waiting};
use crate::{excerpt, log, render, time, Shared};
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Re-read this many seconds before the watermark on every poll: rows become
/// visible when their transaction commits, which can be after `updated_at`.
const OVERLAP: i64 = 60;
/// Failed jobs kept per pipeline: this many pages of 100.
const MAX_JOB_PAGES: u32 = 2;
/// Number of trailing bytes requested from a job log (large enough to include
/// both `after_script` output and the preceding script error).
const LOG_WINDOW: u64 = 64 << 10;
/// Minimum delay between log requests to avoid hammering GitLab object storage.
const LOG_GAP: Duration = Duration::from_secs(2);
/// Maximum consecutive failed attempts before skipping a job's log.
const LOG_TRIES: u8 = 3;
/// Interval in seconds for cleaning up obsolete excerpt files.
const SWEEP_SECS: u64 = 1800;

#[derive(Debug)]
pub enum Error {
    /// HTTP status and the `Retry-After` header, if any.
    Http(u16, Option<u64>),
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::Http(code, _) => write!(f, "HTTP {code}"),
            Error::Other(e) => f.write_str(e),
        }
    }
}

#[derive(Deserialize)]
struct ApiPipeline {
    id: u64,
    #[serde(rename = "ref")]
    ref_: Option<String>,
    sha: Option<String>,
    status: String,
    source: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
}

impl ApiPipeline {
    fn times(&self) -> (i64, i64) {
        let created = self.created_at.as_deref().and_then(time::parse).unwrap_or(0);
        let updated = self.updated_at.as_deref().and_then(time::parse).unwrap_or(created);
        (created, updated)
    }

    fn info(self) -> Info {
        let (created, updated) = self.times();
        Info {
            id: self.id,
            ref_: self.ref_.unwrap_or_default(),
            sha: self.sha.unwrap_or_default(),
            status: self.status,
            source: self.source.unwrap_or_default(),
            created,
            updated,
        }
    }
}

#[derive(Deserialize)]
struct ApiBridge {
    id: u64,
    name: String,
    status: String,
    downstream_pipeline: Option<ApiPipeline>,
}

#[derive(Deserialize)]
struct ApiJob {
    id: u64,
    name: String,
    stage: Option<String>,
    #[serde(default)]
    allow_failure: bool,
    failure_reason: Option<String>,
}

#[derive(Deserialize)]
struct ApiCommit {
    title: Option<String>,
    #[serde(default)]
    parent_ids: Vec<String>,
}

fn is_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

/// The mirror pushes GitHub's test merge: "Merge <head> into <base>".
fn merge_head(c: &ApiCommit) -> Option<String> {
    let mut words = c.title.as_deref()?.split(' ');
    let (merge, head, into, base) = (words.next()?, words.next()?, words.next()?, words.next()?);
    let ok = merge == "Merge"
        && into == "into"
        && is_sha(head)
        && is_sha(base)
        && c.parent_ids.len() == 2
        && c.parent_ids[1] == head;
    ok.then(|| head.to_string())
}

/// `gid://gitlab/Ci::Pipeline/1960232` -> 1960232
fn gid(v: &serde_json::Value) -> Option<u64> {
    v.as_str()?.rsplit('/').next()?.parse().ok()
}

/// GitLab counts the jobs of a connection up to this many, and answers one
/// more than this for any larger number.
pub const COUNT_LIMIT: u32 = 1000;

/// Parses the GraphQL job-count response: parent failed count and
/// `(child_id, total, done, failed)` for each child pipeline.
fn parse_counts(v: &serde_json::Value) -> Option<(u32, Vec<(u64, u32, u32, u32)>)> {
    let pipeline = &v["data"]["project"]["pipeline"];
    let nodes = pipeline["downstream"]["nodes"].as_array()?;
    let count = |n: &serde_json::Value, key: &str| n[key]["count"].as_u64().unwrap_or(0) as u32;
    let children = nodes
        .iter()
        .filter_map(|n| {
            // `totalJobs` is not limited, but includes retried attempts.
            let total = (n["totalJobs"].as_u64().unwrap_or(0) as u32).saturating_sub(count(n, "retried"));
            let done = match (count(n, "done"), count(n, "todo")) {
                (done, _) if done <= COUNT_LIMIT => done,
                (_, todo) if todo <= COUNT_LIMIT => total.saturating_sub(todo),
                // Over 1,000 jobs finished and over 1,000 to go: a lower bound.
                (done, _) => done,
            };
            Some((gid(&n["id"])?, total, done, count(n, "failed")))
        })
        .collect();
    Some((count(pipeline, "failed"), children))
}

/// Parses running and pending jobs from the GraphQL response for the parent
/// and each child pipeline. Bridge/trigger jobs are excluded since they stay
/// running for the entire duration of their child pipeline. The pending jobs
/// are put together by the tags they need a runner to have, and so is how long
/// the running jobs waited for theirs: those that got it in the last hour
/// before `now`, as an older one tells how long jobs waited back then.
fn parse_active(v: &serde_json::Value, now: i64) -> Option<(Active, Vec<(u64, Active)>)> {
    /// How far back a running job has started to count for how long jobs wait.
    const RECENT: i64 = 3600;
    let active = |n: &serde_json::Value| -> Active {
        let jobs = |key: &str| n[key]["nodes"].as_array().into_iter().flatten();
        let triggers = |key: &str| jobs(key).filter(|j| j["kind"] == "BRIDGE").count() as u64;
        let count = |key: &str| n[key]["count"].as_u64().unwrap_or(0).saturating_sub(triggers(key)) as u32;
        // The tags a job needs a runner to have, sorted, with a space in between.
        let tags_of = |j: &serde_json::Value| {
            let mut tags: Vec<&str> = j["tags"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).collect();
            tags.sort_unstable();
            tags.join(" ")
        };
        let mut running: Vec<Running> = jobs("running")
            .filter(|j| j["kind"] != "BRIDGE")
            .filter_map(|j| {
                let started = j["startedAt"].as_str().and_then(time::parse)?;
                Some(Running { id: gid(&j["id"])?, name: j["name"].as_str()?.to_string(), started, tags: tags_of(j) })
            })
            .collect();
        running.sort_by_key(|j| (j.started, j.id));
        let queued = jobs("pending").filter(|j| j["kind"] != "BRIDGE").filter_map(|j| j["queuedAt"].as_str());
        let mut waiting: Vec<Waiting> = Vec::new();
        let mut tagged = |j: &serde_json::Value| {
            let tags = tags_of(j);
            let at = waiting.iter().position(|w| w.tags == tags).unwrap_or(waiting.len());
            if at == waiting.len() {
                waiting.push(Waiting { tags, ..Waiting::default() });
            }
            at
        };
        let at = |j: &serde_json::Value, key: &str| j[key].as_str().and_then(time::parse).unwrap_or(0);
        let groups: Vec<(usize, &serde_json::Value, bool)> = ["pending", "running"]
            .into_iter()
            .flat_map(|key| jobs(key).filter(|j| j["kind"] != "BRIDGE").map(move |j| (key, j)))
            .map(|(key, j)| (tagged(j), j, key == "running"))
            .collect();
        for (i, j, running) in groups {
            let (w, queued, started) = (&mut waiting[i], at(j, "queuedAt"), at(j, "startedAt"));
            if !running {
                w.jobs += 1;
                w.since = [w.since, queued].into_iter().filter(|t| *t > 0).min().unwrap_or(0);
                if let (Some(id), Some(name)) = (gid(&j["id"]), j["name"].as_str()) {
                    w.listed.push(Queued { id, name: name.to_string(), since: queued });
                }
            } else if queued > 0 && started > 0 && started >= now - RECENT {
                w.started.push((started - queued).clamp(0, u32::MAX as i64) as u32);
            }
        }
        waiting.retain(|w| w.jobs > 0 || !w.started.is_empty());
        for w in &mut waiting {
            w.started.sort_unstable();
            w.listed.sort_by_key(|j| (j.since, j.id));
        }
        waiting.sort_by(|a, b| a.tags.cmp(&b.tags));
        Active {
            running,
            running_total: count("running"),
            partial: n["running"]["count"].as_u64().unwrap_or(0) > jobs("running").count() as u64,
            pending: count("pending"),
            pending_since: queued.filter_map(time::parse).min().unwrap_or(0),
            waiting,
        }
    };
    let pipeline = &v["data"]["project"]["pipeline"];
    let nodes = pipeline["downstream"]["nodes"].as_array()?;
    Some((active(pipeline), nodes.iter().filter_map(|n| Some((gid(&n["id"])?, active(n)))).collect()))
}

/// Result of requesting the tail of a job log.
#[derive(Debug, PartialEq)]
enum Tail {
    /// Log bytes and whether they represent a partial tail (not the start of the log).
    Read(Vec<u8>, bool),
    /// GitLab ignored the Range header and returned a full log larger than `LOG_WINDOW`.
    /// This happens until GitLab archives the log after job completion.
    NotYet,
    /// No usable log is available (e.g., 404 or non-text response).
    Nothing,
}

/// Classifies a range-request response for the last `LOG_WINDOW` bytes:
/// `Some(true)` to read now, `Some(false)` to retry later, or `None` to skip.
/// `text` indicates `text/plain` (private projects redirect to an HTML login page).
fn log_answer(status: u16, text: bool, length: Option<u64>) -> Option<bool> {
    match (status, text, length) {
        (200 | 206, true, Some(n)) if n <= LOG_WINDOW => Some(true),
        // The range was ignored, and the log is long or of unknown length.
        (200, true, _) => Some(false),
        _ => None,
    }
}

fn json<T: serde::de::DeserializeOwned>(body: &str) -> Result<T, Error> {
    serde_json::from_str(body).map_err(|e| Error::Other(format!("unexpected JSON: {e}")))
}

struct Client {
    agent: ureq::Agent,
    graphql: String,
    api: String,
    /// `<gitlab>/<project>/-/jobs`, the web address of a job.
    jobs: String,
    token: Option<String>,
    gap: Duration,
    last: Instant,
}

impl Client {
    /// Returns the body and whether there is a next page.
    fn get(&mut self, shared: &Shared, path: &str) -> Result<(String, bool), Error> {
        std::thread::sleep(self.gap.saturating_sub(self.last.elapsed()));
        let mut req = self.agent.get(format!("{}{}", self.api, path));
        if let Some(token) = &self.token {
            req = req.header("PRIVATE-TOKEN", token);
        }
        shared.requests.fetch_add(1, Ordering::Relaxed);
        let res = req.call();
        self.last = Instant::now();
        let mut resp = res.map_err(|e| Error::Other(e.to_string()))?;
        let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok());
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(Error::Http(status, header("retry-after").and_then(|v| v.parse().ok())));
        }
        let next = header("x-next-page").map_or(false, |v| !v.is_empty());
        let body = resp
            .body_mut()
            .with_config()
            .limit(64 << 20)
            .read_to_string()
            .map_err(|e| Error::Other(e.to_string()))?;
        Ok((body, next))
    }
}

impl Client {
    /// Fetches the last `LOG_WINDOW` bytes of a job's raw log. Unlike the API
    /// trace endpoint, the web raw-log URL requires no token on public projects
    /// and supports HTTP Range requests once archived.
    fn log_tail(&mut self, shared: &Shared, job: u64) -> Result<Tail, Error> {
        std::thread::sleep(self.gap.saturating_sub(self.last.elapsed()));
        let req = self.agent.get(format!("{}/{job}/raw", self.jobs)).header("Range", format!("bytes=-{LOG_WINDOW}"));
        shared.requests.fetch_add(1, Ordering::Relaxed);
        let res = req.call();
        self.last = Instant::now();
        let mut resp = res.map_err(|e| Error::Other(e.to_string()))?;
        let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok());
        let status = resp.status().as_u16();
        if status == 429 || status >= 500 {
            return Err(Error::Http(status, header("retry-after").and_then(|v| v.parse().ok())));
        }
        // Check headers before reading the body to avoid downloading huge unarchived logs.
        let text = header("content-type").map_or(false, |v| v.starts_with("text/plain"));
        let length = header("content-length").and_then(|v| v.parse::<u64>().ok());
        match log_answer(status, text, length) {
            Some(true) => {}
            Some(false) => return Ok(Tail::NotYet),
            None => return Ok(Tail::Nothing),
        }
        let partial = header("content-range").map_or(false, |v| !v.starts_with("bytes 0-"));
        let body = resp
            .body_mut()
            .with_config()
            .limit(LOG_WINDOW)
            .read_to_vec()
            .map_err(|e| Error::Other(e.to_string()))?;
        Ok(Tail::Read(body, partial))
    }

    fn query(&mut self, shared: &Shared, query: &str) -> Result<String, Error> {
        std::thread::sleep(self.gap.saturating_sub(self.last.elapsed()));
        let mut req = self.agent.post(&self.graphql).header("Content-Type", "application/json");
        if let Some(token) = &self.token {
            req = req.header("PRIVATE-TOKEN", token);
        }
        shared.requests.fetch_add(1, Ordering::Relaxed);
        let res = req.send(serde_json::json!({ "query": query }).to_string());
        self.last = Instant::now();
        let mut resp = res.map_err(|e| Error::Other(e.to_string()))?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(Error::Http(status, None));
        }
        resp.body_mut().with_config().limit(16 << 20).read_to_string().map_err(|e| Error::Other(e.to_string()))
    }
}

pub struct Poller {
    shared: Arc<Shared>,
    client: Client,
    backoff: u64,
    /// Tracks whether we have already logged a GraphQL unavailability warning.
    counts_warned: bool,
    last_log: Instant,
    /// Last job ID whose log fetch failed and its consecutive failure count.
    log_failures: (u64, u8),
}

impl Poller {
    pub fn new(shared: Arc<Shared>) -> Self {
        let cfg = &shared.cfg;
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            .user_agent("gitlab-status")
            .build()
            .into();
        // Project paths are plain `group/name`; only the slash needs encoding.
        let api = format!("{}/api/v4/projects/{}", cfg.gitlab_url, cfg.project.replace('/', "%2F"));
        let client = Client {
            agent,
            graphql: format!("{}/api/graphql", cfg.gitlab_url),
            api,
            jobs: format!("{}/{}/-/jobs", cfg.gitlab_url, cfg.project),
            token: cfg.token.clone(),
            gap: cfg.gap,
            last: Instant::now(),
        };
        Poller { shared, client, backoff: 0, counts_warned: false, last_log: Instant::now(), log_failures: (0, 0) }
    }

    pub fn run(mut self) {
        let poll = Duration::from_secs(self.shared.cfg.poll);
        let mut next_list = Instant::now();
        // Delay the first sweep on a cold start so existing excerpt files are not
        // deleted before pipelines have been loaded.
        let fresh = self.shared.state.lock().unwrap().pipelines.is_empty();
        let mut next_sweep = Instant::now() + Duration::from_secs(if fresh { SWEEP_SECS } else { 0 });
        loop {
            if Instant::now() >= next_sweep {
                self.sweep_excerpts();
                next_sweep = Instant::now() + Duration::from_secs(SWEEP_SECS);
            }
            if Instant::now() >= next_list {
                match self.lists() {
                    Ok(()) => {
                        self.backoff = 0;
                        self.shared.synced.store(time::now(), Ordering::Relaxed);
                        self.shared.render.notify();
                        next_list = Instant::now() + poll;
                    }
                    Err(e) => {
                        self.failed("list pipelines", e);
                        continue;
                    }
                }
            }
            let task = {
                let mut st = self.shared.state.lock().unwrap();
                let task = st.next_task(time::now(), self.shared.cfg.refresh);
                // Log excerpt fetches are low-priority and excluded from the detail backlog.
                let detail = !matches!(task, None | Some(Task::Log { .. }));
                self.shared.backlog.store(st.backlog() + detail as usize, Ordering::Relaxed);
                task
            };
            match task {
                Some(task) => match self.run_task(task) {
                    Ok(()) => {
                        self.shared.state.lock().unwrap().done();
                        self.backoff = 0;
                        self.shared.render.notify();
                    }
                    Err(e) => {
                        self.shared.state.lock().unwrap().requeue(task);
                        self.failed(&format!("{task:?}"), e);
                    }
                },
                None => {
                    self.shared.render.notify();
                    // Idle until the next poll, or until a webhook queues work.
                    self.shared.wake.wait(next_list.saturating_duration_since(Instant::now()));
                }
            }
        }
    }

    fn failed(&mut self, what: &str, e: Error) {
        let retry_after = match e {
            Error::Http(_, r) => r,
            Error::Other(_) => None,
        };
        self.backoff = retry_after.unwrap_or(self.backoff * 2).clamp(5, 300);
        let msg = format!("{what}: {e}; retrying in {}s", self.backoff);
        log(&msg);
        self.shared.errors.fetch_add(1, Ordering::Relaxed);
        *self.shared.last_error.lock().unwrap() = format!("{} {msg}", time::iso(time::now()));
        self.shared.render.notify();
        std::thread::sleep(Duration::from_secs(self.backoff));
    }

    fn lists(&mut self) -> Result<(), Error> {
        let parents = self.list(false)?;
        let children = self.list(true)?;
        let cutoff = time::now() - self.shared.cfg.retention;
        let mut st = self.shared.state.lock().unwrap();
        let pruned = st.prune(cutoff);
        if parents + children + pruned > 0 {
            log(&format!(
                "poll: {parents} pipelines and {children} child pipelines changed, {pruned} expired; \
                 tracking {} + {}, {} detail requests queued",
                st.pipelines.len(),
                st.child_parent.len(),
                st.backlog()
            ));
        }
        Ok(())
    }

    /// Incremental listing of top-level pipelines or of child pipelines, oldest
    /// change first. Instead of walking offset pages (which skips rows when
    /// earlier ones move to the end mid-walk) the window restarts from the last
    /// timestamp seen.
    fn list(&mut self, children: bool) -> Result<usize, Error> {
        let shared = self.shared.clone();
        let floor = time::now() - shared.cfg.retention;
        let wm = {
            let st = shared.state.lock().unwrap();
            if children { st.wm_children } else { st.wm_parents }
        };
        let mut after = (wm - OVERLAP).max(floor);
        let mut seen = wm;
        let mut page = 1;
        let mut changed = 0;
        loop {
            let path = format!(
                "/pipelines?{}updated_after={}&order_by=updated_at&sort=asc&per_page=100&page={page}",
                if children { "source=parent_pipeline&" } else { "" },
                time::iso(after),
            );
            let (body, next) = self.client.get(&shared, &path)?;
            let items: Vec<ApiPipeline> = json(&body)?;
            let empty = items.is_empty();
            let last = items.last().map_or(0, |p| p.times().1);
            {
                let mut st = shared.state.lock().unwrap();
                for item in items {
                    let info = item.info();
                    let is_child = info.source == "parent_pipeline";
                    changed += match (children, is_child) {
                        (true, true) => st.apply_child(info),
                        (false, false) => st.apply_parent(info),
                        _ => false,
                    } as usize;
                }
            }
            seen = seen.max(last);
            if !next || empty {
                break;
            }
            if last - 1 > after {
                after = last - 1;
                page = 1;
            } else {
                page += 1;
            }
            shared.render.notify();
        }
        let mut st = shared.state.lock().unwrap();
        if children {
            st.wm_children = st.wm_children.max(seen);
        } else {
            st.wm_parents = st.wm_parents.max(seen);
        }
        Ok(changed)
    }

    fn run_task(&mut self, task: Task) -> Result<(), Error> {
        let shared = self.shared.clone();
        match task {
            Task::Parent { id, commit, bridges, jobs, counts } => {
                let (sha, going) = match shared.state.lock().unwrap().pipelines.get(&id) {
                    Some(p) => (p.sha.clone(), !matches!(p.status.as_str(), "success" | "failed" | "canceled" | "skipped")),
                    None => return Ok(()),
                };
                if commit && is_sha(&sha) {
                    let head = match self.client.get(&shared, &format!("/repository/commits/{sha}")) {
                        Ok((body, _)) => merge_head(&json(&body)?),
                        Err(Error::Http(404, _)) => None,
                        Err(e) => return Err(e),
                    };
                    shared.state.lock().unwrap().apply_commit(id, head);
                }
                if bridges {
                    let path = format!("/pipelines/{id}/bridges?per_page=100");
                    let body = match self.client.get(&shared, &path) {
                        Ok((body, _)) => body,
                        Err(Error::Http(404, _)) => {
                            shared.state.lock().unwrap().remove(id);
                            return Ok(());
                        }
                        Err(e) => return Err(e),
                    };
                    let list: Vec<ApiBridge> = json(&body)?;
                    let list = list
                        .into_iter()
                        .map(|b| Bridge {
                            id: b.id,
                            name: b.name,
                            status: b.status,
                            downstream: b.downstream_pipeline.map(|d| {
                                let (created, updated) = d.times();
                                (d.id, d.status, created, updated)
                            }),
                        })
                        .collect();
                    shared.state.lock().unwrap().apply_bridges(id, list);
                }
                // If GraphQL counts failed, fall back to fetching failed jobs directly.
                let jobs = jobs || (counts && !self.job_counts(id, going));
                if jobs {
                    let (list, truncated) = self.failed_jobs(id)?;
                    shared.state.lock().unwrap().apply_jobs(id, None, list, truncated);
                }
            }
            Task::Child { parent, id } => {
                let (list, truncated) = self.failed_jobs(id)?;
                shared.state.lock().unwrap().apply_jobs(parent, Some(id), list, truncated);
            }
            Task::Log { job } => {
                let have = match self.excerpt(job) {
                    Ok(Some(have)) => have,
                    Ok(None) => {
                        if !shared.state.lock().unwrap().defer_excerpt(job, time::now()) {
                            log(&format!("no log excerpt for job {job}: GitLab keeps sending the whole log"));
                        }
                        return Ok(());
                    }
                    Err(e @ Error::Http(429, _)) => return Err(e),
                    Err(e) => {
                        let tries = if self.log_failures.0 == job { self.log_failures.1 + 1 } else { 1 };
                        self.log_failures = (job, tries);
                        if tries < LOG_TRIES {
                            return Err(e);
                        }
                        log(&format!("no log excerpt for job {job}: {e}"));
                        false
                    }
                };
                shared.state.lock().unwrap().set_excerpt(job, have);
            }
        }
        Ok(())
    }

    /// Fetches a failed job's log tail and writes the excerpt file.
    /// Returns `Ok(Some(true/false))` once resolved, or `Ok(None)` to retry later.
    fn excerpt(&mut self, job: u64) -> Result<Option<bool>, Error> {
        let shared = self.shared.clone();
        let cfg = &shared.cfg;
        let (name, stage, reason, stack) = match shared.state.lock().unwrap().failed_job(job) {
            Some((j, stack)) => (j.name.clone(), j.stage.clone(), j.reason.clone(), stack.map(str::to_string)),
            None => return Ok(Some(false)),
        };
        // Reuse an excerpt already written on disk by a previous run.
        let path = cfg.out_dir.join(render::excerpt_path(cfg, job));
        if path.exists() {
            return Ok(Some(true));
        }
        std::thread::sleep(LOG_GAP.saturating_sub(self.last_log.elapsed()));
        let result = self.client.log_tail(&shared, job);
        self.last_log = Instant::now();
        let (raw, partial) = match result? {
            Tail::Read(raw, partial) => (raw, partial),
            Tail::NotYet => return Ok(None),
            Tail::Nothing => return Ok(Some(false)),
        };
        let (kind, text) = excerpt::extract(&raw, partial, cfg.excerpt);
        if text.is_empty() {
            return Ok(Some(false));
        }
        let place = match stack {
            Some(stack) => format!("stack {stack}, stage {stage}"),
            None => format!("stage {stage}"),
        };
        let reason = if reason.is_empty() { String::new() } else { format!(", {reason}") };
        let what = match kind {
            excerpt::Kind::Script => "end of the output of the job's script",
            excerpt::Kind::Tail => "end of the log",
        };
        let body = format!(
            "job {job} {name} ({place}{reason})\n{what}; full log: {}/{job}/raw\n\n{text}",
            self.client.jobs
        );
        render::write(&path, &body)
            .map_err(|e| Error::Other(format!("cannot write the excerpt: {e}")))?;
        Ok(Some(true))
    }

    /// Reconciles excerpt files on disk with in-memory state, deleting obsolete
    /// files and dropping records for missing files.
    fn sweep_excerpts(&mut self) {
        let cfg = &self.shared.cfg;
        let on = cfg.excerpt > 0;
        let dir = cfg.out_dir.join(&cfg.github_repo).join(render::EXCERPT_DIR);
        let entries = std::fs::read_dir(dir).into_iter().flatten();
        let files: Vec<(std::path::PathBuf, Option<u64>)> = entries
            .flatten()
            .map(|e| {
                let name = e.file_name();
                let id = name.to_str().and_then(|n| n.strip_suffix(".gz").unwrap_or(n).strip_suffix(".txt")?.parse().ok());
                (e.path(), id)
            })
            .collect();
        let on_disk: HashSet<u64> = files.iter().filter_map(|f| f.1).collect();
        let failed = {
            let mut st = self.shared.state.lock().unwrap();
            let failed = st.failed_job_ids();
            st.excerpts.retain(|id, have| on && failed.contains(id) && (!*have || on_disk.contains(id)));
            st.excerpt_retry.retain(|id, _| on && failed.contains(id));
            failed
        };
        let mut removed = 0;
        for (path, id) in files {
            if !id.map_or(false, |id| on && failed.contains(&id)) {
                removed += std::fs::remove_file(path).is_ok() as usize;
            }
        }
        if removed > 0 {
            log(&format!("removed {removed} log excerpt files that are no longer needed"));
        }
    }

    /// Fetches job counts for a pipeline and all its children in one GraphQL query.
    /// A count of more than 1,000 jobs is not available as such, so the total is
    /// `totalJobs` less the retried attempts, and the finished jobs are counted
    /// directly or as the total less the unfinished ones, whichever GitLab counts
    /// in full.
    /// When `going` is true, also queries running and pending jobs (GitLab caps
    /// these at 100 per pipeline in arbitrary order, so very large stacks may
    /// omit the longest-running job, and the tags of some pending jobs). The
    /// tags, queue times and names of pending jobs cost nothing to speak of:
    /// the complexity of the query goes from 68 to 88 of 200, and it takes as
    /// long. Returns false on failure so the caller can
    /// fall back to fetching failed jobs directly.
    fn job_counts(&mut self, pipeline: u64, going: bool) -> bool {
        let shared = self.shared.clone();
        let active = if going {
            "running: jobs(retried: false, statuses: [RUNNING], first: 100) \
             { count nodes { id name kind startedAt queuedAt tags } } \
             pending: jobs(retried: false, statuses: [PENDING], first: 100) \
             { count nodes { id name kind queuedAt tags } } "
        } else {
            ""
        };
        let query = format!(
            "{{ project(fullPath: {}) {{ pipeline(id: \"gid://gitlab/Ci::Pipeline/{pipeline}\") {{ \
             failed: jobs(retried: false, statuses: [FAILED]) {{ count }} {active}\
             downstream(first: 100) {{ nodes {{ id totalJobs \
             retried: jobs(retried: true) {{ count }} \
             done: jobs(retried: false, statuses: [SUCCESS, FAILED, CANCELED, SKIPPED]) {{ count }} \
             todo: jobs(retried: false, statuses: [CREATED, WAITING_FOR_RESOURCE, WAITING_FOR_CALLBACK, \
             PREPARING, PENDING, RUNNING, CANCELING, MANUAL, SCHEDULED]) {{ count }} \
             failed: jobs(retried: false, statuses: [FAILED]) {{ count }} {active}}} }} }} }} }}",
            serde_json::Value::from(shared.cfg.project.as_str()),
        );
        let result = self.client.query(&shared, &query);
        let at = time::now();
        let answer = result.as_deref().map(|body| serde_json::from_str::<serde_json::Value>(body).ok());
        match answer.as_ref().map(|v| v.as_ref().and_then(parse_counts)) {
            Ok(Some((own_failed, counts))) => {
                let mut st = shared.state.lock().unwrap();
                st.apply_counts(pipeline, own_failed, counts);
                if let (true, Some((own, children))) = (going, answer.ok().flatten().as_ref().and_then(|v| parse_active(v, at))) {
                    st.apply_active(pipeline, at, own, children);
                }
                true
            }
            Ok(None) | Err(_) => {
                if !self.counts_warned {
                    self.counts_warned = true;
                    let why = result.err().map_or("unexpected answer".to_string(), |e| e.to_string());
                    log(&format!("job counts unavailable for pipeline {pipeline} ({why})"));
                }
                false
            }
        }
    }

    /// Current failed jobs of one pipeline; retried attempts are not included.
    fn failed_jobs(&mut self, pipeline: u64) -> Result<(Vec<Job>, bool), Error> {
        let shared = self.shared.clone();
        let mut out = Vec::new();
        for page in 1..=MAX_JOB_PAGES {
            let path = format!("/pipelines/{pipeline}/jobs?scope%5B%5D=failed&per_page=100&page={page}");
            let (body, next) = match self.client.get(&shared, &path) {
                Ok(r) => r,
                Err(Error::Http(404, _)) => return Ok((out, false)),
                Err(e) => return Err(e),
            };
            let list: Vec<ApiJob> = json(&body)?;
            out.extend(list.into_iter().map(|j| Job {
                id: j.id,
                name: j.name,
                stage: j.stage.unwrap_or_default(),
                allow_failure: j.allow_failure,
                reason: j.failure_reason.unwrap_or_default(),
            }));
            if !next {
                return Ok((out, false));
            }
        }
        Ok((out, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_counts() {
        let body = r#"{"data":{"project":{"pipeline":{"failed":{"count":1},"downstream":{"nodes":[
            {"id":"gid://gitlab/Ci::Pipeline/1960383","totalJobs":153,"retried":{"count":2},
             "done":{"count":2},"todo":{"count":149},"failed":{"count":0}},
            {"id":"gid://gitlab/Ci::Pipeline/1960330","totalJobs":20,"retried":{"count":0},
             "done":{"count":20},"todo":{"count":0},"failed":{"count":3}}]}}}}}"#;
        let v = |body: &str| serde_json::from_str::<serde_json::Value>(body).unwrap();
        assert_eq!(parse_counts(&v(body)), Some((1, vec![(1960383, 151, 2, 0), (1960330, 20, 20, 3)])));
        assert_eq!(parse_counts(&v(r#"{"data":{"project":{"pipeline":null}}}"#)), None);
        assert_eq!(parse_counts(&v(r#"{"errors":[{"message":"nope"}]}"#)), None);
        // Without the running and waiting jobs in the answer there are none.
        assert_eq!(parse_active(&v(body), 0).unwrap().1[0], (1960383, Active::default()));
    }

    #[test]
    fn job_counts_over_the_limit() {
        // GitLab answers 1001 for any count over 1,000.
        let counts = |total: u32, retried: u32, done: u32, todo: u32| {
            let body = format!(
                r#"{{"data":{{"project":{{"pipeline":{{"failed":{{"count":0}},"downstream":{{"nodes":[
                {{"id":"gid://gitlab/Ci::Pipeline/7","totalJobs":{total},"retried":{{"count":{retried}}},
                 "done":{{"count":{done}}},"todo":{{"count":{todo}}},"failed":{{"count":13}}}}]}}}}}}}}}}"#
            );
            let (_, children) = parse_counts(&serde_json::from_str(&body).unwrap()).unwrap();
            (children[0].1, children[0].2)
        };
        // Few finished: counted directly, however many are left.
        assert_eq!(counts(1252, 0, 1, 1001), (1252, 1));
        // Many finished: the total less what is left, with retried attempts in neither.
        assert_eq!(counts(1860, 3, 1001, 646), (1857, 1211));
        assert_eq!(counts(1857, 0, 1001, 0), (1857, 1857));
        // Exactly at the limit nothing is cut off.
        assert_eq!(counts(1000, 0, 1000, 0), (1000, 1000));
        // Both over the limit: at least this many are finished.
        assert_eq!(counts(2500, 0, 1001, 1001), (2500, 1001));
    }

    #[test]
    fn active_jobs() {
        let body = r#"{"data":{"project":{"pipeline":{"failed":{"count":0},
            "running":{"count":2,"nodes":[
                {"id":"gid://gitlab/Ci::Bridge/7","name":"e4s-build","kind":"BRIDGE","startedAt":"2026-12-01T10:00:00Z"},
                {"id":"gid://gitlab/Ci::Build/8","name":"hep-generate","kind":"BUILD","startedAt":"2026-12-01T11:27:10Z",
                 "queuedAt":"2026-12-01T11:27:00Z","tags":["spack","small"]}]},
            "pending":{"count":0,"nodes":[]},
            "downstream":{"nodes":[{"id":"gid://gitlab/Ci::Pipeline/30",
                "totalJobs":225,"retried":{"count":0},"done":{"count":0},"todo":{"count":225},"failed":{"count":0},
                "running":{"count":3,"nodes":[
                    {"id":"gid://gitlab/Ci::Build/12","name":"julia@1.12.7 /kyb E4S","kind":"BUILD","startedAt":"2026-12-01T11:38:22Z",
                     "queuedAt":"2026-12-01T11:36:22Z","tags":["x86_64_v3","spack","medium"]},
                    {"id":"gid://gitlab/Ci::Build/11","name":"llvm@21.1.0 /abc E4S","kind":"BUILD","startedAt":"2026-12-01T09:12:00Z",
                     "queuedAt":"2026-12-01T09:00:00Z","tags":["spack","x86_64_v3","medium"]},
                    {"id":"gid://gitlab/Ci::Build/13","name":"just picked up","kind":"BUILD","startedAt":null,
                     "queuedAt":"2026-12-01T11:39:00Z","tags":["spack","huge"]}]},
                "pending":{"count":34,"nodes":[
                    {"id":"gid://gitlab/Ci::Build/21","name":"zlib@1.3 /def E4S","kind":"BUILD",
                     "queuedAt":"2026-12-01T11:31:11Z","tags":["spack","x86_64_v3","medium"]},
                    {"id":"gid://gitlab/Ci::Build/22","name":"curl@8 /ghi E4S","kind":"BUILD",
                     "queuedAt":"2026-12-01T11:28:00Z","tags":["spack","aarch64","medium"]},
                    {"id":"gid://gitlab/Ci::Bridge/23","name":"child","kind":"BRIDGE","queuedAt":"2026-12-01T11:20:00Z","tags":[]},
                    {"id":"gid://gitlab/Ci::Build/24","name":"hdf5@1.14 /jkl E4S","kind":"BUILD",
                     "queuedAt":"2026-12-01T11:25:00Z","tags":["medium","spack","x86_64_v3"]}]}}]}}}}}"#;
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        let at = |s: &str| time::parse(s).unwrap();
        let (own, children) = parse_active(&v, at("2026-12-01T11:40:00Z")).unwrap();
        // The trigger job is neither listed nor counted.
        let generate = Running { id: 8, name: "hep-generate".into(), started: at("2026-12-01T11:27:10Z"), tags: "small spack".into() };
        let small = Waiting { tags: "small spack".into(), started: vec![10], ..Waiting::default() };
        assert_eq!(own, Active { running: vec![generate], running_total: 1, waiting: vec![small], ..Active::default() });
        assert!(!children[0].1.partial, "all three running jobs are listed");
        let (id, e4s) = &children[0];
        assert_eq!((*id, e4s.running_total, e4s.pending), (30, 3, 33));
        assert_eq!(e4s.pending_since, at("2026-12-01T11:25:00Z"));
        // The waiting jobs that are listed, by their tags in any order, with the first to be queued,
        // and how long the running jobs with those tags waited. One that started over an hour ago
        // tells nothing of the wait now, nor does one that has no start time yet.
        let job = |id, name: &str, since| Queued { id, name: name.into(), since: at(since) };
        let waiting = |tags: &str, since, started: &[u32], listed: Vec<Queued>| Waiting {
            tags: tags.into(),
            jobs: listed.len() as u32,
            since: at(since),
            started: started.to_vec(),
            listed,
        };
        // The jobs themselves are listed too, the one that has waited longest first.
        let curl = job(22, "curl@8 /ghi E4S", "2026-12-01T11:28:00Z");
        let (hdf5, zlib) = (job(24, "hdf5@1.14 /jkl E4S", "2026-12-01T11:25:00Z"), job(21, "zlib@1.3 /def E4S", "2026-12-01T11:31:11Z"));
        assert_eq!(
            e4s.waiting,
            [
                waiting("aarch64 medium spack", "2026-12-01T11:28:00Z", &[], vec![curl]),
                waiting("medium spack x86_64_v3", "2026-12-01T11:25:00Z", &[120], vec![hdf5, zlib])
            ]
        );
        let names: Vec<&str> = e4s.running.iter().map(|j| j.name.as_str()).collect();
        assert_eq!(names, ["llvm@21.1.0 /abc E4S", "julia@1.12.7 /kyb E4S"], "longest-running first");
        let tags: Vec<&str> = e4s.running.iter().map(|j| j.tags.as_str()).collect();
        assert_eq!(tags, ["medium spack x86_64_v3", "medium spack x86_64_v3"]);
    }

    #[test]
    fn log_answers() {
        // The end of an archived log, or a short log in full.
        assert_eq!(log_answer(206, true, Some(LOG_WINDOW)), Some(true));
        assert_eq!(log_answer(200, true, Some(60748)), Some(true));
        // Unarchived log: server ignored Range and returned the full log.
        assert_eq!(log_answer(200, true, Some(71249)), Some(false));
        assert_eq!(log_answer(200, true, None), Some(false));
        // HTML login page (private project), missing job, or missing content length.
        assert_eq!(log_answer(200, false, Some(9000)), None);
        assert_eq!(log_answer(404, true, Some(20)), None);
        assert_eq!(log_answer(206, true, None), None);
    }

    #[test]
    fn merge_commit_head() {
        let head = "127fcbdc450f5e2dc99762127da544af65729a7d";
        let base = "48d751cf6d34893ab84944c611bff17987a598ea";
        let c = |title: &str, parents: &[&str]| ApiCommit {
            title: Some(title.into()),
            parent_ids: parents.iter().map(|s| s.to_string()).collect(),
        };
        assert_eq!(merge_head(&c(&format!("Merge {head} into {base}"), &[base, head])).as_deref(), Some(head));
        assert_eq!(merge_head(&c("hdf5: fix cmake defines (#8031)", &[base])), None);
        assert_eq!(merge_head(&c(&format!("Merge {head} into {base}"), &[base])), None);
        assert_eq!(merge_head(&c("Merge branch 'x' into develop", &[base, head])), None);
    }
}
