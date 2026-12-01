//! GitLab REST client and the polling loop.
//!
//! Steady state costs two list requests per poll interval ("which pipelines
//! changed since the watermark"), plus one or two detail requests for each
//! pipeline that actually changed. Everything goes over one keep-alive
//! connection, strictly one request at a time.

use crate::state::{Bridge, Info, Job, Task};
use crate::{log, time, Shared};
use serde::Deserialize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Re-read this many seconds before the watermark on every poll: rows become
/// visible when their transaction commits, which can be after `updated_at`.
const OVERLAP: i64 = 60;
/// Failed jobs kept per pipeline: this many pages of 100.
const MAX_JOB_PAGES: u32 = 2;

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

/// The job-count query's answer: failed jobs of the pipeline itself, and
/// (child, all, finished, failed) for each child pipeline.
fn parse_counts(body: &str) -> Option<(u32, Vec<(u64, u32, u32, u32)>)> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let pipeline = &v["data"]["project"]["pipeline"];
    let nodes = pipeline["downstream"]["nodes"].as_array()?;
    let count = |n: &serde_json::Value, key: &str| n[key]["count"].as_u64().unwrap_or(0) as u32;
    let children = nodes
        .iter()
        .filter_map(|n| Some((gid(&n["id"])?, count(n, "total"), count(n, "done"), count(n, "failed"))))
        .collect();
    Some((count(pipeline, "failed"), children))
}

fn json<T: serde::de::DeserializeOwned>(body: &str) -> Result<T, Error> {
    serde_json::from_str(body).map_err(|e| Error::Other(format!("unexpected JSON: {e}")))
}

struct Client {
    agent: ureq::Agent,
    graphql: String,
    api: String,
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
    /// Job counts are an extra; if GraphQL is unavailable say so once.
    counts_warned: bool,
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
            token: cfg.token.clone(),
            gap: cfg.gap,
            last: Instant::now(),
        };
        Poller { shared, client, backoff: 0, counts_warned: false }
    }

    pub fn run(mut self) {
        let poll = Duration::from_secs(self.shared.cfg.poll);
        let mut next_list = Instant::now();
        loop {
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
                self.shared.backlog.store(st.backlog() + task.is_some() as usize, Ordering::Relaxed);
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
                let sha = match shared.state.lock().unwrap().pipelines.get(&id) {
                    Some(p) => p.sha.clone(),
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
                // Without counts nothing would say when to re-read the failed jobs.
                let jobs = jobs || (counts && !self.job_counts(id));
                if jobs {
                    let (list, truncated) = self.failed_jobs(id)?;
                    shared.state.lock().unwrap().apply_jobs(id, None, list, truncated);
                }
            }
            Task::Child { parent, id } => {
                let (list, truncated) = self.failed_jobs(id)?;
                shared.state.lock().unwrap().apply_jobs(parent, Some(id), list, truncated);
            }
        }
        Ok(())
    }

    /// Job counts of one pipeline and all its children, in a single request.
    /// Returns false if they could not be had; that is logged once and the
    /// caller falls back to reading the failed jobs directly.
    fn job_counts(&mut self, pipeline: u64) -> bool {
        let shared = self.shared.clone();
        let query = format!(
            "{{ project(fullPath: {}) {{ pipeline(id: \"gid://gitlab/Ci::Pipeline/{pipeline}\") {{ \
             failed: jobs(retried: false, statuses: [FAILED]) {{ count }} \
             downstream(first: 100) {{ nodes {{ id \
             total: jobs(retried: false) {{ count }} \
             done: jobs(retried: false, statuses: [SUCCESS, FAILED, CANCELED, SKIPPED]) {{ count }} \
             failed: jobs(retried: false, statuses: [FAILED]) {{ count }} }} }} }} }} }}",
            serde_json::Value::from(shared.cfg.project.as_str()),
        );
        let result = self.client.query(&shared, &query);
        match result.as_deref().map(parse_counts) {
            Ok(Some((own_failed, counts))) => {
                shared.state.lock().unwrap().apply_counts(pipeline, own_failed, counts);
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
            {"id":"gid://gitlab/Ci::Pipeline/1960383","total":{"count":151},"done":{"count":2},"failed":{"count":0}},
            {"id":"gid://gitlab/Ci::Pipeline/1960330","total":{"count":20},"done":{"count":20},"failed":{"count":3}}]}}}}}"#;
        assert_eq!(parse_counts(body), Some((1, vec![(1960383, 151, 2, 0), (1960330, 20, 20, 3)])));
        assert_eq!(parse_counts(r#"{"data":{"project":{"pipeline":null}}}"#), None);
        assert_eq!(parse_counts(r#"{"errors":[{"message":"nope"}]}"#), None);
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
